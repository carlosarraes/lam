use anyhow::Result;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::client::{Check, Client, Item, Resolution};
use crate::config::Config;
use crate::watch;

mod draw;

const REFRESH: Duration = Duration::from_secs(30);
const HISTORY_PAGE: usize = 50;

/// What the UI asks the outside world to do; keeps `App` free of I/O so it is unit-testable.
#[derive(Debug, PartialEq)]
pub enum Action {
    Quit,
    Refresh,
    /// The history tab wants the page older than `before` (None asks for the newest page). The
    /// cursor rides along rather than being read back off `App`, so the loop stays dumb.
    LoadHistory {
        before: Option<String>,
    },
    /// The history tab became visible again: fetch the newest page and merge it in at the top.
    RefreshHistory,
    Resolve {
        id: String,
        choice: Option<String>,
        text: Option<String>,
    },
    Dismiss(String),
    SetPending {
        id: String,
        pending: bool,
    },
    Seen {
        id: String,
        version: u64,
    },
    OpenLink(String),
    SetCheck {
        id: String,
        index: usize,
        done: bool,
    },
}

impl Action {
    fn mutates(&self) -> bool {
        matches!(
            self,
            Action::Resolve { .. }
                | Action::Dismiss(_)
                | Action::SetPending { .. }
                | Action::Seen { .. }
                | Action::SetCheck { .. }
        )
    }
}

/// A lane move or check toggle shown before the server acknowledged it. Holds both sides so a
/// refresh can re-apply it and a rejection can undo it.
#[derive(Debug, Clone)]
enum Edit {
    Pending {
        id: String,
        before: Option<String>,
        after: Option<String>,
    },
    Check {
        id: String,
        index: usize,
        before: Check,
        after: Check,
    },
}

impl Edit {
    fn apply(&self, item: &mut Item, undo: bool) {
        match self {
            Edit::Pending { id, before, after } if *id == item.id => {
                item.pending_at = if undo { before } else { after }.clone();
            }
            Edit::Check {
                id,
                index,
                before,
                after,
            } if *id == item.id => {
                if let Some(check) = item.checks.get_mut(*index) {
                    *check = if undo { before } else { after }.clone();
                }
            }
            _ => {}
        }
    }
}

/// Which pane the arrow/vim keys drive.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Focus {
    List,
    Checks,
}

#[derive(Debug, PartialEq)]
enum Mode {
    Normal,
    Reply {
        id: String,
        text: String,
    },
    /// Live-filtering by title, agent display name, or body.
    Filter,
}

/// The queue you answer, and the record of what you already answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Requests,
    Pending,
    History,
}

/// One tab's list and its cursor. The tabs are independent views, so each keeps your place.
#[derive(Default)]
struct Pane {
    items: Vec<Item>,
    selected: usize,
}

pub struct App {
    tab: Tab,
    requests: Pane,
    pending: Pane,
    history: Pane,
    /// `created_at` of the last row the server returned, however few of them we kept. Paging from
    /// the last *displayed* item would stall whenever a page ended on an open row.
    history_cursor: Option<String>,
    /// The server has nothing older.
    history_end: bool,
    /// A page is in flight. The network thread is serial, so there is at most one.
    history_loading: bool,
    /// Items answered, dismissed, marked seen or replied to here whose server reply has not
    /// landed, as they were before, so a rejection can put them back.
    closing: Vec<Item>,
    /// Lane moves and check toggles awaiting the server, oldest first. The network thread runs
    /// jobs in order, so each result belongs to the front entry.
    inflight: VecDeque<Edit>,
    /// The terminal granted the kitty flags, so Ctrl+number jumps actually arrive.
    kitty: bool,
    filter: String,
    /// Cursor within the selected item's checks.
    check_sel: usize,
    focus: Focus,
    /// A request is in flight on the network thread.
    busy: bool,
    /// Side-by-side markdown reader for long bodies (`m`).
    reader: bool,
    /// An explicitly opened FYI stays readable after it leaves the queue.
    reader_item: Option<Item>,
    /// The last rejected action. It holds the status line until the next action, so a refresh
    /// reporting "live" cannot hide it.
    action_error: Option<String>,
    scroll: u16,
    /// Rendered length of the reader document, recorded while drawing so scrolling can clamp.
    doc_lines: Cell<u16>,
    mode: Mode,
    status: String,
    connection: String,
    host: String,
}

impl App {
    pub fn new(host: String) -> Self {
        Self {
            tab: Tab::Requests,
            requests: Pane::default(),
            pending: Pane::default(),
            history: Pane::default(),
            history_cursor: None,
            history_end: false,
            history_loading: false,
            closing: Vec::new(),
            inflight: VecDeque::new(),
            kitty: false,
            filter: String::new(),
            check_sel: 0,
            focus: Focus::List,
            busy: false,
            reader: false,
            reader_item: None,
            action_error: None,
            scroll: 0,
            doc_lines: Cell::new(0),
            mode: Mode::Normal,
            status: "connecting".into(),
            connection: "connecting".into(),
            host,
        }
    }

    pub fn set_kitty(&mut self, kitty: bool) {
        self.kitty = kitty;
    }

    fn pane(&self) -> &Pane {
        match self.tab {
            Tab::Requests => &self.requests,
            Tab::Pending => &self.pending,
            Tab::History => &self.history,
        }
    }

    fn pane_mut(&mut self) -> &mut Pane {
        match self.tab {
            Tab::Requests => &mut self.requests,
            Tab::Pending => &mut self.pending,
            Tab::History => &mut self.history,
        }
    }

    /// Refreshes never move you: the same item stays selected, keeping its scroll position and
    /// check cursor. Only when it is gone (resolved, filtered away) does the cursor reset. This
    /// feeds the open lanes only — a refresh landing while you read history must not move it.
    /// Edits still in flight are laid over the server's rows, which may predate them.
    pub fn set_items(&mut self, mut items: Vec<Item>) {
        for item in &mut items {
            for edit in &self.inflight {
                edit.apply(item, false);
            }
        }
        if let Some(item) = self
            .reader_item
            .as_ref()
            .and_then(|reader| items.iter().find(|item| item.id == reader.id).cloned())
        {
            self.reconcile_item(item);
        }
        let (pending, requests) = items
            .into_iter()
            .filter(|item| !self.closing.iter().any(|c| c.id == item.id))
            .partition(|item| item.pending_at.is_some());
        self.set_pane_items(Tab::Requests, requests);
        self.set_pane_items(Tab::Pending, pending);
    }

    fn set_pane_items(&mut self, tab: Tab, items: Vec<Item>) {
        let selected = match tab {
            Tab::Requests => self.requests.selected,
            Tab::Pending => self.pending.selected,
            _ => return,
        };
        let previous = self.visible_of(tab).get(selected).map(|i| i.id.clone());
        match tab {
            Tab::Requests => self.requests.items = items,
            Tab::Pending => self.pending.items = items,
            _ => return,
        }
        let same = previous.and_then(|id| self.visible_of(tab).iter().position(|i| i.id == id));
        match same {
            Some(pos) => {
                match tab {
                    Tab::Requests => self.requests.selected = pos,
                    Tab::Pending => self.pending.selected = pos,
                    _ => return,
                }
                if self.tab == tab {
                    let checks = self.current().map_or(0, |i| i.checks.len());
                    self.check_sel = self.check_sel.min(checks.saturating_sub(1));
                }
            }
            None => self.clamp_of(tab),
        }
    }

    /// Appends a page of closed items. Open rows are dropped — history is the closed side — and so
    /// are ids already held, because a worker that predates paging ignores the cursor and replays
    /// the whole table; a page that adds nothing is then how we learn there is nothing older.
    /// The server returns newest-first, so the last row of the page is the oldest.
    pub fn add_history(&mut self, page: Vec<Item>, end: bool, head: bool) {
        self.history_loading = false;
        if head && self.history_cursor.is_some() {
            let mut fresh = Vec::new();
            for i in page.into_iter().filter(|i| i.status != "open") {
                match self.history.items.iter_mut().find(|h| h.id == i.id) {
                    Some(row) if row.version <= i.version => *row = i,
                    Some(_) => {}
                    None => fresh.push(i),
                }
            }
            self.prepend_history(fresh);
            return;
        }
        if let Some(last) = page.last() {
            self.history_cursor = Some(last.created_at.clone());
        }
        let before = self.history.items.len();
        for i in page {
            if i.status == "open" || self.history.items.iter().any(|h| h.id == i.id) {
                continue;
            }
            self.history.items.push(i);
        }
        self.history_end = end || self.history.items.len() == before;
        self.clamp_of(Tab::History);
    }

    /// Puts closed items on top of history. Someone reading further down keeps the same row
    /// selected; someone at the top sees the newest.
    fn prepend_history(&mut self, rows: Vec<Item>) {
        let rows = rows
            .into_iter()
            .filter(|r| !self.history.items.iter().any(|h| h.id == r.id))
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        let keep = (self.history.selected > 0)
            .then(|| {
                self.visible_of(Tab::History)
                    .get(self.history.selected)
                    .map(|i| i.id.clone())
            })
            .flatten();
        self.history.items.splice(0..0, rows);
        if let Some(pos) = keep.and_then(|id| {
            self.visible_of(Tab::History)
                .iter()
                .position(|i| i.id == id)
        }) {
            self.history.selected = pos;
        }
    }

    /// Moves an answered, dismissed or seen item from the open lane to the top of history before
    /// the server confirms, or shows a reply to an already closed FYI in place; `close_failed`
    /// undoes it.
    fn begin_close(&mut self, action: &Action) {
        let (id, resolve, choice, text) = match action {
            Action::Resolve { id, choice, text } => (id, true, choice, text),
            Action::Dismiss(id) => (id, false, &None, &None),
            Action::Seen { id, .. } => (id, true, &None, &None),
            _ => return,
        };
        let Some(original) = self
            .requests
            .items
            .iter()
            .chain(&self.pending.items)
            .chain(&self.history.items)
            .chain(&self.reader_item)
            .find(|i| &i.id == id)
            .cloned()
        else {
            return;
        };
        let now = chrono::Utc::now().to_rfc3339();
        let mut closed = original.clone();
        if original.status == "open" {
            closed.status = if resolve && !original.is_fyi() {
                "resolved"
            } else {
                "dismissed"
            }
            .into();
            closed.resolved_at = Some(now.clone());
            if resolve && original.is_fyi() {
                closed.seen_at = Some(now);
            }
        }
        if resolve {
            closed.response_choice = choice.clone();
            closed.response_text = text.clone();
            closed.response_by = Some("cli".into());
        }
        if self.reader_item.as_ref().is_some_and(|r| &r.id == id) {
            self.reader_item = Some(closed.clone());
        }
        if original.status == "open" {
            self.requests.items.retain(|i| &i.id != id);
            self.clamp_of(Tab::Requests);
            self.pending.items.retain(|i| &i.id != id);
            self.clamp_of(Tab::Pending);
            self.prepend_history(vec![closed]);
        } else if let Some(row) = self.history.items.iter_mut().find(|i| &i.id == id) {
            *row = closed;
        }
        self.closing.push(original);
    }

    /// The server refused to close `id`: it goes back to where it was before the keypress.
    pub fn close_failed(&mut self, id: &str, error: String) {
        if let Some(pos) = self.closing.iter().position(|c| c.id == id) {
            let original = self.closing.remove(pos);
            if self.reader_item.as_ref().is_some_and(|r| r.id == id) {
                self.reader_item = Some(original.clone());
            }
            if original.status != "open" {
                if let Some(row) = self
                    .history
                    .items
                    .iter_mut()
                    .find(|h| h.id == id && h.version <= original.version)
                {
                    *row = original;
                }
                self.fail(error);
                return;
            }
            self.history
                .items
                .retain(|h| h.id != id || h.version > original.version);
            self.clamp_of(Tab::History);
            let tab = if original.pending_at.is_some() {
                Tab::Pending
            } else {
                Tab::Requests
            };
            let pane = match tab {
                Tab::Pending => &mut self.pending,
                _ => &mut self.requests,
            };
            if !pane.items.iter().any(|i| i.id == id) {
                pane.items.insert(0, original);
                self.clamp_of(tab);
            }
        }
        self.fail(error);
    }

    /// Shows a lane move or check toggle at once and remembers it until the server answers.
    fn begin_edit(&mut self, action: &Action) {
        let find = |id: &str| {
            self.requests
                .items
                .iter()
                .chain(&self.pending.items)
                .chain(&self.reader_item)
                .find(|i| i.id == id)
        };
        let now = chrono::Utc::now().to_rfc3339();
        let edit = match action {
            Action::SetPending { id, pending } => {
                let Some(item) = find(id) else { return };
                Edit::Pending {
                    id: id.clone(),
                    before: item.pending_at.clone(),
                    after: pending.then_some(now),
                }
            }
            Action::SetCheck { id, index, done } => {
                let Some(check) = find(id).and_then(|i| i.checks.get(*index)) else {
                    return;
                };
                Edit::Check {
                    id: id.clone(),
                    index: *index,
                    before: check.clone(),
                    after: Check {
                        done: *done,
                        at: done.then_some(now),
                        ..check.clone()
                    },
                }
            }
            _ => return,
        };
        self.apply_edit(&edit, false);
        self.inflight.push_back(edit);
    }

    fn apply_edit(&mut self, edit: &Edit, undo: bool) {
        for item in self
            .requests
            .items
            .iter_mut()
            .chain(self.pending.items.iter_mut())
            .chain(self.reader_item.as_mut())
        {
            edit.apply(item, undo);
        }
        if matches!(edit, Edit::Pending { .. }) {
            let mut items: Vec<Item> = self
                .requests
                .items
                .iter()
                .chain(&self.pending.items)
                .cloned()
                .collect();
            // The server's order, so the moved item lands where the next poll would put it.
            items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            self.set_items(items);
        }
    }

    /// The server accepted the oldest in-flight edit.
    pub fn edit_done(&mut self) {
        self.inflight.pop_front();
    }

    /// The server refused the oldest in-flight edit: put the item back as it was.
    pub fn edit_failed(&mut self, error: String) {
        if let Some(edit) = self.inflight.pop_front() {
            self.apply_edit(&edit, true);
        }
        self.fail(error);
    }

    fn fail(&mut self, error: String) {
        self.status = error.clone();
        self.action_error = Some(error);
    }

    /// Throws away the history pane so the next load starts from the newest page again.
    fn reset_history(&mut self) {
        self.history = Pane::default();
        self.history_cursor = None;
        self.history_end = false;
        self.history_loading = false;
    }

    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// Clears the in-flight page without recording one, so a failed load can be retried.
    /// Deliberately not folded into `set_busy`: jobs queue, so an unrelated refresh can land
    /// while a page is still queued, and clearing the flag there would let a second request go
    /// out with the same cursor — whose duplicate rows would then look like the end of history.
    pub fn history_failed(&mut self) {
        self.history_loading = false;
    }

    /// Keeps a pane's cursor in range. The reader and check cursor follow the selected item, so
    /// they only reset when the pane being clamped is the one on screen.
    fn clamp_of(&mut self, tab: Tab) {
        let n = self.visible_of(tab).len();
        let pane = match tab {
            Tab::Requests => &mut self.requests,
            Tab::Pending => &mut self.pending,
            Tab::History => &mut self.history,
        };
        pane.selected = pane.selected.min(n.saturating_sub(1));
        if self.tab == tab && self.reader_item.is_none() {
            self.check_sel = 0;
            self.scroll = 0;
            self.focus = Focus::List;
        }
    }

    fn clamp(&mut self) {
        self.clamp_of(self.tab);
    }

    /// The next unticked check after `from`, wrapping — so repeated Space walks the whole list.
    fn next_unchecked(&self, from: usize) -> Option<usize> {
        let item = self.current()?;
        let n = item.checks.len();
        if n == 0 {
            return None;
        }
        (1..=n)
            .map(|step| (from + step) % n)
            .find(|&i| !item.checks[i].done)
    }

    fn move_check(&mut self, delta: isize) {
        let n = self.current().map_or(0, |i| i.checks.len());
        if n > 0 {
            self.check_sel = (self.check_sel as isize + delta).rem_euclid(n as isize) as usize;
        }
    }

    fn has_checks(&self) -> bool {
        self.actionable_current()
            .is_some_and(|i| !i.checks.is_empty())
    }

    fn nav_hint(&self) -> &'static str {
        match (self.reader, self.kitty) {
            (true, _) => "j/k move · J/K scroll · g/G top/end · m close · / filter · q quit",
            (false, true) => {
                "h/l prev/next tab · ^1/^2/^3/^4 tabs · j/k move · m read · / filter · R refresh · q quit"
            }
            (false, false) => "h/l prev/next tab · j/k move · m read · / filter · R refresh · q quit",
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let max = self.doc_lines.get().saturating_sub(1) as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max.max(0)) as u16;
    }

    /// One tab's items matching the current filter on title, agent display name, or body. The
    /// filter is shared: it applies to whichever tab you are looking at.
    fn visible_of(&self, tab: Tab) -> Vec<&Item> {
        let items = match tab {
            Tab::Requests => &self.requests.items,
            Tab::Pending => &self.pending.items,
            Tab::History => &self.history.items,
        };
        if self.filter.is_empty() {
            return items.iter().collect();
        }
        let f = self.filter.to_lowercase();
        items
            .iter()
            .filter(|i| {
                draw::source(i).to_lowercase().contains(&f)
                    || i.title.to_lowercase().contains(&f)
                    || i.body.to_lowercase().contains(&f)
            })
            .collect()
    }

    fn visible(&self) -> Vec<&Item> {
        self.visible_of(self.tab)
    }

    pub fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
    }

    fn set_connection_status(&mut self, status: String) {
        self.connection = status;
        self.status = self
            .action_error
            .clone()
            .unwrap_or_else(|| self.connection.clone());
    }

    fn current(&self) -> Option<&Item> {
        self.reader_item
            .as_ref()
            .or_else(|| self.visible().get(self.pane().selected).copied())
    }

    fn leave_fyi_reader(&mut self) {
        if self.reader_item.take().is_some() {
            self.reader = false;
        }
    }

    fn open_reader(&mut self) -> Option<Action> {
        let item = self.current()?.clone();
        self.reader = true;
        self.scroll = 0;
        if !item.is_fyi() {
            return None;
        }
        let action = (item.status == "open").then(|| Action::Seen {
            id: item.id.clone(),
            version: item.version,
        });
        self.reader_item = Some(item);
        action
    }

    fn reconcile_item(&mut self, item: Item) {
        // Every mutation bumps the version, so a copy no newer than the one we are closing
        // predates our request and would undo the optimistic close.
        if self
            .closing
            .iter()
            .any(|c| c.id == item.id && item.version <= c.version)
        {
            return;
        }
        if item.status != "open" {
            self.closing.retain(|c| c.id != item.id);
            self.prepend_history(vec![item.clone()]);
        }
        if let Some(row) = self
            .history
            .items
            .iter_mut()
            .find(|row| row.id == item.id && row.version <= item.version)
        {
            *row = item.clone();
        }
        if self
            .reader_item
            .as_ref()
            .is_some_and(|reader| reader.id == item.id && reader.version <= item.version)
        {
            self.reader_item = Some(item.clone());
        }
        if let Some(row) = self
            .requests
            .items
            .iter_mut()
            .find(|row| row.id == item.id && row.version <= item.version)
        {
            *row = item.clone();
        }
        if let Some(row) = self
            .pending
            .items
            .iter_mut()
            .find(|row| row.id == item.id && row.version <= item.version)
        {
            *row = item.clone();
        }
        if item.status != "open" {
            self.requests
                .items
                .retain(|row| row.id != item.id || row.version > item.version);
            self.clamp_of(Tab::Requests);
            self.pending
                .items
                .retain(|row| row.id != item.id || row.version > item.version);
            self.clamp_of(Tab::Pending);
        }
    }

    /// Switching keeps each tab's cursor. The reader, check cursor and focus follow the newly
    /// selected item, so they reset exactly as a cursor move does.
    fn set_tab(&mut self, tab: Tab) -> Option<Action> {
        if self.tab == tab {
            return None;
        }
        self.leave_fyi_reader();
        self.tab = tab;
        self.check_sel = 0;
        self.scroll = 0;
        self.focus = Focus::List;
        self.refresh_history().or_else(|| self.load_more())
    }

    /// Re-reads the newest history page each time the tab is shown, so items closed elsewhere
    /// (the phone, another terminal) appear without Shift-R.
    fn refresh_history(&mut self) -> Option<Action> {
        if self.tab != Tab::History || self.history_loading || self.history_cursor.is_none() {
            return None;
        }
        self.history_loading = true;
        Some(Action::RefreshHistory)
    }

    /// Asks for the next history page when the tab is empty or the cursor nears the bottom.
    /// Prefetching three rows early means the list never visibly dead-ends.
    fn load_more(&mut self) -> Option<Action> {
        if self.tab != Tab::History || self.history_loading || self.history_end {
            return None;
        }
        let n = self.visible().len();
        if self.history_cursor.is_some() && n != 0 && self.pane().selected + 3 < n {
            return None;
        }
        self.history_loading = true;
        Some(Action::LoadHistory {
            before: self.history_cursor.clone(),
        })
    }

    /// Translates a key press into an Action. Returns None when only internal state changed.
    pub fn handle(&mut self, key: KeyEvent) -> Option<Action> {
        let action = self.handle_key(key);
        if let Some(action) = action.as_ref().filter(|a| a.mutates()) {
            if self.action_error.take().is_some() {
                self.status = self.connection.clone();
            }
            self.begin_close(action);
            self.begin_edit(action);
        }
        action
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        if matches!(self.mode, Mode::Filter) {
            match key.code {
                KeyCode::Esc => {
                    self.filter.clear();
                    self.mode = Mode::Normal;
                    self.clamp();
                }
                KeyCode::Enter => self.mode = Mode::Normal,
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.clamp();
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.clamp();
                }
                _ => {}
            }
            return None;
        }
        if let Mode::Reply { id, text } = &mut self.mode {
            match key.code {
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Enter if !text.trim().is_empty() => {
                    let text = std::mem::take(text);
                    let id = id.clone();
                    self.mode = Mode::Normal;
                    if !self
                        .current()
                        .is_some_and(|item| item.id == id && item.can_reply())
                    {
                        self.set_status(
                            "Item changed while composing. Refresh and review before replying.",
                        );
                        return None;
                    }
                    return Some(Action::Resolve {
                        id,
                        choice: None,
                        text: Some(text.trim().to_string()),
                    });
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            }
            return None;
        }
        match key.code {
            KeyCode::Esc if self.focus == Focus::Checks => {
                self.focus = Focus::List;
                None
            }
            KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
            // Above the choice arm below, or Ctrl+1 answers an item instead of switching tabs.
            // Only terminals speaking the kitty protocol report these at all; h/l is the fallback.
            KeyCode::Char('1') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.set_tab(Tab::Requests)
            }
            KeyCode::Char('2') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.set_tab(Tab::Pending)
            }
            KeyCode::Char('3') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.set_tab(Tab::History)
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(Action::Quit)
            }
            KeyCode::Char('j') | KeyCode::Down if self.focus == Focus::Checks => {
                self.move_check(1);
                None
            }
            KeyCode::Char('k') | KeyCode::Up if self.focus == Focus::Checks => {
                self.move_check(-1);
                None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.leave_fyi_reader();
                if self.pane().selected + 1 < self.visible().len() {
                    self.pane_mut().selected += 1;
                    self.check_sel = 0;
                    self.scroll = 0;
                }
                self.load_more()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.leave_fyi_reader();
                let up = self.pane().selected.saturating_sub(1);
                self.pane_mut().selected = up;
                self.check_sel = 0;
                self.scroll = 0;
                None
            }
            KeyCode::Tab => {
                if self.has_checks() {
                    self.focus = match self.focus {
                        Focus::List => Focus::Checks,
                        Focus::Checks => Focus::List,
                    };
                }
                None
            }
            KeyCode::Char(' ') | KeyCode::Enter if self.has_checks() => {
                let item = self.open_current()?;
                let check = item.checks.get(self.check_sel)?;
                let index = self.check_sel;
                let done = !check.done;
                let action = Action::SetCheck {
                    id: item.id.clone(),
                    index,
                    done,
                };
                // Ticking moves on to the next thing you still have to do; unticking stays put.
                if done {
                    if let Some(next) = self.next_unchecked(index) {
                        self.check_sel = next;
                    }
                }
                Some(action)
            }
            KeyCode::Char('h') => self.set_tab(match self.tab {
                Tab::Requests => Tab::History,
                Tab::Pending => Tab::Requests,
                Tab::History => Tab::Pending,
            }),
            KeyCode::Char('l') => self.set_tab(match self.tab {
                Tab::Requests => Tab::Pending,
                Tab::Pending => Tab::History,
                Tab::History => Tab::Requests,
            }),
            KeyCode::Char('m') => {
                if self.reader {
                    self.reader = false;
                    self.reader_item = None;
                    self.scroll = 0;
                    None
                } else {
                    self.open_reader()
                }
            }
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.scroll_by(if key.code == KeyCode::PageDown { 10 } else { 1 });
                None
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                self.scroll_by(if key.code == KeyCode::PageUp { -10 } else { -1 });
                None
            }
            KeyCode::Char('g') => {
                self.scroll = 0;
                None
            }
            KeyCode::Char('G') => {
                self.scroll_by(i32::MAX / 2);
                None
            }
            KeyCode::Char('/') => {
                self.leave_fyi_reader();
                self.mode = Mode::Filter;
                None
            }
            // On history this rewinds to the newest page, so items you just closed appear.
            KeyCode::Char('R') if self.tab == Tab::History => {
                self.reset_history();
                self.load_more()
            }
            KeyCode::Char('R') => Some(Action::Refresh),
            KeyCode::Char('p') => self.open_current().map(|item| Action::SetPending {
                id: item.id.clone(),
                pending: item.pending_at.is_none(),
            }),
            KeyCode::Char('d') => self.open_current().map(|i| Action::Dismiss(i.id.clone())),
            KeyCode::Char('o') => self
                .current()
                .filter(|i| !i.link.is_empty())
                .map(|i| Action::OpenLink(i.link.clone())),
            KeyCode::Char('r') => {
                if let Some(item) = self.current().filter(|item| item.can_reply()) {
                    self.mode = Mode::Reply {
                        id: item.id.clone(),
                        text: String::new(),
                    };
                }
                None
            }
            KeyCode::Enter if self.current().is_some_and(Item::is_fyi) => {
                self.open_current().map(|item| Action::Seen {
                    id: item.id.clone(),
                    version: item.version,
                })
            }
            KeyCode::Enter => self
                .actionable_current()
                .filter(|i| i.choices.is_empty() && i.checks.is_empty())
                .map(|i| Action::Resolve {
                    id: i.id.clone(),
                    choice: None,
                    text: None,
                }),
            KeyCode::Char(c @ '1'..='3') => {
                let item = self.actionable_current()?;
                let choice = item.choices.get(c as usize - '1' as usize)?.clone();
                Some(Action::Resolve {
                    id: item.id.clone(),
                    choice: Some(choice),
                    text: None,
                })
            }
            _ => None,
        }
    }

    fn open_current(&self) -> Option<&Item> {
        self.current().filter(|i| i.status == "open")
    }

    fn actionable_current(&self) -> Option<&Item> {
        self.current().filter(|i| i.is_actionable())
    }
}

/// Work handed to the network thread. Nothing in the UI thread ever calls the server, so a slow
/// or hung request cannot freeze the screen — and `q`/Ctrl-C keep working, which in raw mode they
/// only do if the loop is still reading keys.
enum Job {
    SetPending {
        id: String,
        pending: bool,
    },
    Refresh,
    ReloadItem(String),
    History {
        before: Option<String>,
        head: bool,
    },
    Resolve {
        id: String,
        choice: Option<String>,
        text: Option<String>,
    },
    Dismiss(String),
    Seen {
        id: String,
        version: u64,
    },
    SetCheck {
        id: String,
        index: usize,
        done: bool,
    },
}

enum Msg {
    Items(Vec<Item>),
    Item(Box<Item>),
    /// A page of items newest-first; `end` when the server returned fewer rows than we asked for.
    History {
        items: Vec<Item>,
        end: bool,
        head: bool,
    },
    Failed(String),
    /// Resolve, dismiss or seen was refused; the optimistic close is rolled back.
    CloseFailed {
        id: String,
        error: String,
    },
    /// The oldest in-flight lane move or check toggle was accepted.
    EditDone,
    /// The oldest in-flight lane move or check toggle was refused and is rolled back.
    EditFailed(String),
    /// A push arrived; `fresh` is true for new items (not closed/updated notices).
    Push {
        fresh: bool,
        title: String,
        body: String,
        critical: bool,
    },
    Status(String),
}

/// A refusal rolls the optimistic close back, then the canonical item (fetched because a
/// conflict usually means it changed elsewhere) reconciles over it.
fn mark_seen(client: &Client, id: &str, version: u64, tx: &mpsc::Sender<Msg>) {
    match client.mark_seen(id, version) {
        Ok(item) => {
            let _ = tx.send(Msg::Item(Box::new(item)));
        }
        Err(error) => {
            let _ = tx.send(Msg::CloseFailed {
                id: id.into(),
                error: format!("seen failed: {error}"),
            });
            if let Ok(item) = client.show(id) {
                let _ = tx.send(Msg::Item(Box::new(item)));
            }
        }
    }
}

fn send_edit(result: Result<Item>, tx: &mpsc::Sender<Msg>) {
    let _ = tx.send(match result {
        Ok(_) => Msg::EditDone,
        Err(error) => Msg::EditFailed(format!("{error}")),
    });
}

fn send_closed(id: String, result: Result<Item>, tx: &mpsc::Sender<Msg>) {
    let _ = tx.send(match result {
        Ok(item) => Msg::Item(Box::new(item)),
        Err(error) => Msg::CloseFailed {
            id,
            error: format!("{error}"),
        },
    });
}

fn refresh_items(app: &mut App, items: Vec<Item>, jobs: &mpsc::Sender<Job>) {
    app.set_items(items);
    if let Some(reader) = app.reader_item.as_ref().filter(|reader| {
        reader.status == "open" && !app.requests.items.iter().any(|item| item.id == reader.id)
    }) {
        let _ = jobs.send(Job::ReloadItem(reader.id.clone()));
    } else if let Some(item) = app
        .current()
        .filter(|item| item.is_fyi() && item.status != "open" && item.can_reply())
    {
        let _ = jobs.send(Job::ReloadItem(item.id.clone()));
    }
    app.set_busy(false);
    app.set_connection_status("live".into());
}

fn reload_item(client: &Client, id: &str, tx: &mpsc::Sender<Msg>) {
    let _ = tx.send(match client.show(id) {
        Ok(item) => Msg::Item(Box::new(item)),
        Err(error) => Msg::Failed(format!("reader refresh failed: {error}")),
    });
}

pub fn run(silent: bool) -> Result<i32> {
    let cfg = Config::load()?;
    let client = Client::new(&cfg)?;
    let mut app = App::new(hostname::get()?.to_string_lossy().into_owned());

    let (tx, rx) = mpsc::channel::<Msg>();
    let (jobs, work) = mpsc::channel::<Job>();

    let net_tx = tx.clone();
    std::thread::spawn(move || {
        while let Ok(job) = work.recv() {
            if let Job::ReloadItem(id) = job {
                reload_item(&client, &id, &net_tx);
                continue;
            }
            // History short-circuits: every other job ends by re-reading the open queue, and a
            // page of closed items has no reason to pay for that.
            if let Job::History { before, head } = job {
                let _ = net_tx.send(match client.page(HISTORY_PAGE, before.as_deref()) {
                    Ok(items) => Msg::History {
                        end: items.len() < HISTORY_PAGE,
                        items,
                        head,
                    },
                    Err(e) => Msg::Failed(format!("history failed: {e}")),
                });
                continue;
            }
            match job {
                Job::Refresh => {}
                Job::SetPending { id, pending } => {
                    send_edit(client.set_pending(&id, pending), &net_tx)
                }
                Job::Resolve { id, choice, text } => {
                    let result = client.resolve(&id, &Resolution { choice, text });
                    send_closed(id, result, &net_tx);
                }
                Job::Dismiss(id) => {
                    let result = client.dismiss(&id);
                    send_closed(id, result, &net_tx);
                }
                Job::Seen { id, version } => mark_seen(&client, &id, version, &net_tx),
                Job::SetCheck { id, index, done } => {
                    send_edit(client.set_check(&id, index, done), &net_tx)
                }
                Job::History { .. } | Job::ReloadItem(_) => unreachable!("handled above"),
            }
            // Every job ends by re-reading the queue, so the screen always catches up.
            let _ = net_tx.send(
                match client.list(Some("open")).and_then(|mut items| {
                    items.extend(client.pending_list()?);
                    Ok(items)
                }) {
                    Ok(items) => Msg::Items(items),
                    Err(e) => Msg::Failed(format!("refresh failed: {e}")),
                },
            );
        }
    });

    let stream_cfg = cfg.clone();
    std::thread::spawn(move || {
        watch::subscribe(
            &stream_cfg,
            |ev| {
                let fresh = ev.tags.iter().any(|t| t == "eyes" || t == "rotating_light");
                let _ = tx.send(Msg::Push {
                    fresh,
                    title: ev.title,
                    body: ev.message,
                    critical: ev.priority >= 5,
                });
            },
            |s| {
                let _ = tx.send(Msg::Status(s.to_string()));
            },
        )
    });

    let mut terminal = ratatui::init();
    // Ctrl+1/Ctrl+2 have no legacy encoding — only the kitty protocol reports them at all. Ask
    // after init() so the query runs with raw mode already on; h/l works either way, so this is
    // pure upside. ratatui's panic hook restores the screen but knows nothing about the flags,
    // so wrap it to pop first or a panic strands the terminal in kitty mode.
    let kitty = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if kitty {
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
            hook(info);
        }));
    }
    app.set_kitty(kitty);
    let mut herdr = crate::herdr::Herdr::detect();
    let result = event_loop(&mut terminal, &mut app, &jobs, &rx, silent, &mut herdr);
    if kitty {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    ratatui::restore();
    result.map(|_| 0)
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    jobs: &mpsc::Sender<Job>,
    rx: &mpsc::Receiver<Msg>,
    silent: bool,
    herdr: &mut Option<crate::herdr::Herdr>,
) -> Result<()> {
    let refresh = || {
        let _ = jobs.send(Job::Refresh);
    };
    refresh();
    let mut last_refresh = Instant::now();
    loop {
        terminal.draw(|f| app.draw(f))?;

        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Items(items) => refresh_items(app, items, jobs),
                Msg::Item(item) => {
                    app.reconcile_item(*item);
                    app.set_connection_status("live".into());
                }
                Msg::History { items, end, head } => {
                    app.add_history(items, end, head);
                    app.set_busy(false);
                }
                Msg::CloseFailed { id, error } => app.close_failed(&id, error),
                Msg::EditDone => app.edit_done(),
                Msg::EditFailed(error) => app.edit_failed(error),
                Msg::Failed(e) => {
                    app.set_busy(false);
                    app.history_failed();
                    app.set_status(e);
                }
                Msg::Push {
                    fresh,
                    title,
                    body,
                    critical,
                } => {
                    if fresh && !silent {
                        // The bell reaches you through ssh; the desktop popup is left to
                        // `lam watch` when it owns notifications here, so it never fires twice.
                        let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\x07");
                        if let Some(herdr) = herdr.as_mut() {
                            herdr.flag(&title);
                        }
                        if !crate::notify::watch_running() {
                            let _ = crate::notify::desktop(&title, &body, critical);
                        }
                    }
                    refresh();
                }
                Msg::Status(s) => app.set_connection_status(s),
            }
        }
        if last_refresh.elapsed() > REFRESH {
            refresh();
            last_refresh = Instant::now();
        }

        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != event::KeyEventKind::Press {
            continue;
        }
        if let Some(herdr) = herdr.as_mut() {
            herdr.clear();
        }
        let Some(action) = app.handle(key) else {
            continue;
        };
        let job = match action {
            Action::Quit => return Ok(()),
            Action::Refresh => Job::Refresh,
            Action::LoadHistory { before } => Job::History {
                before,
                head: false,
            },
            Action::RefreshHistory => Job::History {
                before: None,
                head: true,
            },
            Action::Resolve { id, choice, text } => Job::Resolve { id, choice, text },
            Action::Dismiss(id) => Job::Dismiss(id),
            Action::SetPending { id, pending } => Job::SetPending { id, pending },
            Action::Seen { id, version } => Job::Seen { id, version },
            Action::SetCheck { id, index, done } => Job::SetCheck { id, index, done },
            Action::OpenLink(url) => {
                if let Err(e) = open_link(&url) {
                    app.set_status(format!("open failed: {e}"));
                }
                continue;
            }
        };
        // Everything else already shows its result; only loads have nothing to show until the
        // server answers.
        if matches!(job, Job::Refresh | Job::History { .. }) {
            app.set_busy(true);
        }
        if jobs.send(job).is_err() {
            app.set_status("network thread stopped");
        }
        last_refresh = Instant::now();
    }
}

fn open_link(url: &str) -> Result<()> {
    if !crate::commands::is_supported_link(url) {
        anyhow::bail!("refusing to open link: expected an http://, https:// or grokbot:// URL");
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // Null stdio: a browser helper writing to stderr would corrupt the alternate screen.
    std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn p_toggles_pending_and_lanes_hide_each_others_items() {
        let mut a = App::new("host".into());
        let active = item("active", "open", &[], "");
        let mut pending = item("waiting", "open", &[], "https://example.com");
        pending.pending_at = Some("2026-10-29T12:00:00Z".into());
        a.set_items(vec![active, pending]);
        assert_eq!(
            a.visible()
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["active"]
        );
        assert_eq!(
            a.handle(key('p')),
            Some(Action::SetPending {
                id: "active".into(),
                pending: true
            })
        );
        a.set_busy(false);
        a.handle(key('l'));
        assert_eq!(a.tab, Tab::Pending);
        assert_eq!(a.current().unwrap().id, "waiting");
        assert_eq!(
            a.handle(key('p')),
            Some(Action::SetPending {
                id: "waiting".into(),
                pending: false
            })
        );
        a.tab = Tab::History;
        a.history.items = vec![item("closed", "resolved", &[], "")];
        assert_eq!(a.handle(key('p')), None);
    }

    #[test]
    fn hl_cycles_all_tabs_and_a_is_not_a_shortcut() {
        let mut a = App::new("host".into());
        assert_eq!(a.handle(key('a')), None);
        assert_eq!(a.tab, Tab::Requests);
        for expected in [Tab::Pending, Tab::History, Tab::Requests] {
            a.handle(key('l'));
            assert_eq!(a.tab, expected);
        }
        for expected in [Tab::History, Tab::Pending, Tab::Requests] {
            a.handle(key('h'));
            assert_eq!(a.tab, expected);
        }
    }

    #[test]
    fn hl_and_a_remain_text_when_editing() {
        for tab in [Tab::Requests, Tab::Pending, Tab::History] {
            let mut a = App::new("host".into());
            a.set_tab(tab);
            a.handle(key('/'));
            for c in ['h', 'l', 'a'] {
                a.handle(key(c));
            }
            assert_eq!(a.tab, tab);
            assert_eq!(&a.filter, "hla");
        }
        let mut a = app();
        a.handle(key('r'));
        for c in ['h', 'l', 'a'] {
            a.handle(key(c));
        }
        assert!(matches!(&a.mode, Mode::Reply { text, .. } if text == "hla"));
        assert_eq!(a.tab, Tab::Requests);
    }
    use super::*;

    pub(super) fn item(id: &str, status: &str, choices: &[&str], link: &str) -> Item {
        Item {
            id: id.into(),
            kind: crate::client::ItemKind::Request,
            seen_at: None,
            name: "0:lam".into(),
            title: "t".into(),
            body: String::new(),
            source_host: "h".into(),
            source_project: "p".into(),
            priority: "normal".into(),
            choices: choices.iter().map(|s| s.to_string()).collect(),
            recommendation: None,
            recommended_choice: None,
            link: link.into(),
            checks: vec![],
            version: 0,
            status: status.into(),
            response_choice: None,
            response_text: None,
            response_by: None,
            created_at: String::new(),
            resolved_at: None,
            expires_at: None,
            pending_at: None,
            external_key: None,
        }
    }

    pub(in crate::tui) fn key(c: char) -> KeyEvent {
        KeyEvent::from(KeyCode::Char(c))
    }

    fn app() -> App {
        let mut a = App::new("host".into());
        a.set_items(vec![
            item("aaa", "open", &["yes", "no"], "https://x"),
            item("bbb", "resolved", &[], ""),
            item("ccc", "open", &[], ""),
        ]);
        a
    }

    pub(super) fn fyi() -> Item {
        let mut i = item("news1", "open", &[], "");
        i.kind = crate::client::ItemKind::Fyi;
        i.title = "Release published".into();
        i.body = "The deployment completed successfully.".into();
        i.version = 7;
        i
    }

    #[test]
    fn fyi_reply_is_optional_and_available_after_seen() {
        for seen in [false, true] {
            let mut a = app();
            let mut i = fyi();
            if seen {
                i.status = "dismissed".into();
                i.seen_at = Some("2026-09-29T12:00:00Z".into());
                a.tab = Tab::History;
                a.add_history(vec![i.clone()], true, false);
            } else {
                a.set_items(vec![i.clone()]);
            }
            a.handle(key('r'));
            assert!(matches!(a.mode, Mode::Reply { .. }));
            a.handle(key('y'));
            assert_eq!(
                a.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Some(Action::Resolve {
                    id: i.id,
                    choice: None,
                    text: Some("y".into()),
                })
            );
        }
    }

    #[test]
    fn fyi_reply_never_moves_to_the_next_item_after_refresh() {
        let mut a = app();
        a.set_items(vec![fyi(), item("next", "open", &[], "")]);
        a.handle(key('r'));
        a.handle(key('y'));
        a.set_items(vec![item("next", "open", &[], "")]);
        assert_eq!(a.handle(KeyEvent::from(KeyCode::Enter)), None);
    }

    #[test]
    fn seen_fyi_in_history_refreshes_and_reconciles_a_remote_reply() {
        let mut a = app();
        let mut i = fyi();
        i.status = "dismissed".into();
        i.seen_at = Some("2026-09-29T12:00:00Z".into());
        a.tab = Tab::History;
        a.add_history(vec![i.clone()], true, false);
        let (tx, rx) = mpsc::channel();
        refresh_items(&mut a, vec![], &tx);
        assert!(matches!(rx.try_recv(), Ok(Job::ReloadItem(id)) if id == i.id));
        i.response_text = Some("Thanks".into());
        i.version += 1;
        a.reconcile_item(i);
        a.handle(key('r'));
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(
            a.current().unwrap().response_text.as_deref(),
            Some("Thanks")
        );
    }

    #[test]
    fn fyi_selection_is_inert_and_explicit_reader_open_marks_seen() {
        for open in [key('m'), KeyEvent::from(KeyCode::Enter)] {
            let mut a = App::new("host".into());
            a.set_items(vec![item("first", "open", &[], ""), fyi()]);
            assert_eq!(a.handle_key(key('j')), None);
            for c in ['1', '2', '3', ' '] {
                assert_eq!(a.handle_key(key(c)), None);
                assert_eq!(a.mode, Mode::Normal);
            }
            assert_eq!(
                a.handle_key(key('d')),
                Some(Action::Dismiss("news1".into()))
            );
            assert_eq!(
                a.handle_key(open),
                Some(Action::Seen {
                    id: "news1".into(),
                    version: 7
                })
            );
            assert_eq!(a.reader, open.code == KeyCode::Char('m'));
            assert_eq!(
                a.current().unwrap().body,
                "The deployment completed successfully."
            );
        }
    }

    #[test]
    fn fyi_reader_survives_queue_removal_until_closed() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi(), item("next1", "open", &[], "")]);
        a.handle(key('m'));
        a.doc_lines.set(40);
        a.handle(key('J'));
        a.set_items(vec![item("next1", "open", &[], "")]);
        assert!(a.reader);
        assert_eq!(a.current().unwrap().id, "news1");
        assert_eq!(a.scroll, 1);
        a.handle(key('m'));
        assert!(!a.reader);
        assert_eq!(a.current().unwrap().id, "next1");
    }

    #[test]
    fn fyi_seen_failure_keeps_item_open_and_reader_available() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('m'));
        a.close_failed("news1", "seen failed: conflict".into());
        a.set_items(vec![fyi()]);
        assert_eq!(a.requests.items[0].status, "open");
        assert!(a.requests.items[0].seen_at.is_none());
        assert!(a.reader);
        assert_eq!(a.current().unwrap().id, "news1");
        a.handle(key('m'));
        assert_eq!(
            a.handle(key('m')),
            Some(Action::Seen {
                id: "news1".into(),
                version: 7
            })
        );
    }

    #[test]
    fn fyi_seen_error_survives_connection_status() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('m'));
        a.close_failed("news1", "seen failed: offline".into());
        a.set_connection_status("live".into());
        assert_eq!(a.status, "seen failed: offline");
    }

    #[test]
    fn fyi_reader_reconciles_canonical_queue_updates() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('m'));
        let mut canonical = fyi();
        canonical.version = 8;
        canonical.body = "Updated canonical content".into();
        a.set_items(vec![canonical]);
        assert_eq!(a.current().unwrap().version, 8);
        assert_eq!(a.current().unwrap().body, "Updated canonical content");
    }

    #[tokio::test]
    async fn fyi_remote_close_requests_canonical_reader_after_queue_removal() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut canonical = fyi();
        canonical.status = "retracted".into();
        canonical.version = 10;
        Mock::given(method("GET"))
            .and(path("/items/news1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&canonical))
            .expect(1)
            .mount(&server)
            .await;
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('m'));
        a.close_failed("news1", "seen failed: offline".into());
        a.reconcile_item(fyi());
        let (tx, rx) = mpsc::channel();
        refresh_items(&mut a, vec![], &tx);
        let Job::ReloadItem(id) = rx.try_recv().expect("missing open reader must be reloaded")
        else {
            panic!("expected reader reload");
        };
        assert_eq!(a.current().unwrap().status, "open", "never invent closure");
        assert!(a.reader);
        let cfg = Config {
            server: server.uri(),
            token: "tok".into(),
            topic: "top".into(),
            ntfy: None,
        };
        let (result_tx, result_rx) = mpsc::channel();
        std::thread::spawn(move || {
            reload_item(&Client::new(&cfg).unwrap(), &id, &result_tx);
        })
        .join()
        .unwrap();
        let Msg::Item(item) = result_rx.recv().unwrap() else {
            panic!("expected canonical item");
        };
        a.reconcile_item(*item);
        assert_eq!(a.current().unwrap().status, "retracted");
        assert_eq!(a.current().unwrap().version, 10);
        assert!(a.current().unwrap().seen_at.is_none());
        assert_eq!(a.handle(key('d')), None);
        assert!(a.reader);
        refresh_items(&mut a, vec![], &tx);
        assert!(
            rx.try_recv().is_err(),
            "closed reader does not reload again"
        );
    }

    #[tokio::test]
    async fn fyi_dismiss_preserves_canonical_response_for_pinned_reader() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut canonical = fyi();
        canonical.status = "dismissed".into();
        canonical.version = 9;
        canonical.response_by = Some("pc".into());
        Mock::given(method("POST"))
            .and(path("/items/news1/dismiss"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&canonical))
            .expect(1)
            .mount(&server)
            .await;
        let cfg = Config {
            server: server.uri(),
            token: "tok".into(),
            topic: "top".into(),
            ntfy: None,
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let client = Client::new(&cfg).unwrap();
            send_closed("news1".into(), client.dismiss("news1"), &tx);
        })
        .join()
        .unwrap();
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('m'));
        a.close_failed("news1", "seen failed: offline".into());
        a.reconcile_item(fyi());
        assert_eq!(a.handle(key('d')), Some(Action::Dismiss("news1".into())));
        let Msg::Item(item) = rx
            .try_recv()
            .expect("dismiss must deliver its canonical item to the UI")
        else {
            panic!("expected canonical item");
        };
        a.reconcile_item(*item);
        a.set_items(vec![]);
        assert_eq!(a.current().unwrap().status, "dismissed");
        assert_eq!(a.current().unwrap().version, 9);
        assert_eq!(a.current().unwrap().response_by.as_deref(), Some("pc"));
        assert!(a.current().unwrap().seen_at.is_none());
        assert_eq!(a.handle(key('d')), None);
        assert!(a.reader);
        assert!(a.action_error.is_none());
    }

    #[test]
    fn fyi_enter_acknowledges_without_pinning_after_a_request_reader() {
        let mut a = App::new("host".into());
        a.set_items(vec![item("req01", "open", &[], ""), fyi()]);
        a.handle(key('m'));
        assert_eq!(a.handle(key('j')), None);
        assert_eq!(
            a.handle(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Seen {
                id: "news1".into(),
                version: 7
            })
        );
        assert!(a.reader_item.is_none());
        let mut seen = fyi();
        seen.status = "dismissed".into();
        seen.seen_at = Some("2026-09-08T12:00:00Z".into());
        seen.version = 8;
        a.reconcile_item(seen);
        assert_eq!(a.current().unwrap().id, "req01");
    }

    #[test]
    fn fyi_enter_failure_keeps_queue_and_reader_closed() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        assert_eq!(
            a.handle(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Seen {
                id: "news1".into(),
                version: 7,
            })
        );
        a.close_failed("news1", "seen failed".into());
        assert!(!a.reader);
        assert_eq!(a.current().unwrap().status, "open");
        assert_eq!(a.status, "seen failed");
    }

    #[test]
    fn fyi_history_enter_is_inert_but_m_opens_reader() {
        let mut a = App::new("host".into());
        a.handle(ctrl('3'));
        let mut seen = fyi();
        seen.status = "dismissed".into();
        seen.seen_at = Some("2026-09-08T12:00:00Z".into());
        a.add_history(vec![seen], true, false);
        assert_eq!(a.handle(KeyEvent::from(KeyCode::Enter)), None);
        assert!(!a.reader);
        assert_eq!(a.handle(key('m')), None);
        assert!(a.reader);
    }

    #[tokio::test]
    async fn fyi_seen_job_uses_canonical_response_and_refreshes_conflicts() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for conflict in [false, true] {
            let server = MockServer::start().await;
            let mut canonical = fyi();
            canonical.version = 8;
            if !conflict {
                canonical.status = "dismissed".into();
                canonical.seen_at = Some("2026-09-07T12:00:00Z".into());
            }
            let response = if conflict {
                ResponseTemplate::new(409)
            } else {
                ResponseTemplate::new(200).set_body_json(&canonical)
            };
            Mock::given(method("POST"))
                .and(path("/v2/items/news1/seen"))
                .and(header("authorization", "Bearer tok"))
                .and(body_json(serde_json::json!({"version": 7})))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/items/news1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&canonical))
                .expect(if conflict { 1 } else { 0 })
                .mount(&server)
                .await;
            let cfg = Config {
                server: server.uri(),
                token: "tok".into(),
                topic: "top".into(),
                ntfy: None,
            };
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let client = Client::new(&cfg).unwrap();
                mark_seen(&client, "news1", 7, &tx);
            })
            .join()
            .unwrap();
            let mut a = App::new("host".into());
            a.set_items(vec![fyi()]);
            a.handle(key('m'));
            for msg in rx.try_iter() {
                match msg {
                    Msg::Item(item) => a.reconcile_item(*item),
                    Msg::CloseFailed { id, error } => a.close_failed(&id, error),
                    _ => panic!("expected a seen result"),
                }
            }
            assert_eq!(a.current().unwrap().version, 8);
            if conflict {
                assert_eq!(a.requests.items[0].status, "open");
                assert!(a.current().unwrap().seen_at.is_none());
                assert!(a.status.contains("409"));
            } else {
                assert!(a.requests.items.is_empty());
                assert_eq!(a.current().unwrap().status, "dismissed");
                assert!(a.current().unwrap().seen_at.is_some());
                assert!(a.current().unwrap().response_choice.is_none());
                assert!(a.current().unwrap().response_text.is_none());
            }
        }
    }

    #[test]
    fn number_keys_pick_choices_on_open_items_only() {
        let mut a = app();
        assert_eq!(
            a.handle_key(key('2')),
            Some(Action::Resolve {
                id: "aaa".into(),
                choice: Some("no".into()),
                text: None
            })
        );
        assert_eq!(a.handle_key(key('3')), None, "no third choice");
        a.handle_key(key('j'));
        assert_eq!(a.handle_key(key('1')), None, "closed item is inert");
        assert_eq!(a.handle_key(key('d')), None);
    }

    #[test]
    fn enter_marks_done_when_no_choices_and_reply_mode_collects_text() {
        let mut a = app();
        a.handle_key(key('j'));
        a.handle_key(key('j'));
        assert_eq!(
            a.handle_key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Resolve {
                id: "ccc".into(),
                choice: None,
                text: None
            })
        );
        assert_eq!(a.handle_key(key('r')), None);
        for c in "go B ".chars() {
            a.handle_key(key(c));
        }
        assert_eq!(a.handle_key(KeyEvent::from(KeyCode::Backspace)), None);
        assert_eq!(
            a.handle_key(key('q')),
            None,
            "typing q in reply mode must not quit"
        );
        assert_eq!(
            a.handle_key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Resolve {
                id: "ccc".into(),
                choice: None,
                text: Some("go Bq".into())
            })
        );
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn navigation_clamps_and_link_only_when_present() {
        let mut a = app();
        a.handle(key('k'));
        assert_eq!(
            a.handle(key('o')),
            Some(Action::OpenLink("https://x".into()))
        );
        for _ in 0..5 {
            a.handle(key('j'));
        }
        assert_eq!(a.requests.selected, 2);
        assert_eq!(a.handle(key('o')), None);
        assert_eq!(a.handle(ctrl('4')), None);
        assert_eq!(a.handle(key('q')), Some(Action::Quit));
    }

    fn checklist(done: [bool; 3]) -> App {
        let mut a = App::new("host".into());
        let mut i = item("chk", "open", &[], "");
        i.checks = done
            .iter()
            .enumerate()
            .map(|(n, &d)| crate::client::Check {
                label: format!("part {n}"),
                done: d,
                at: None,
            })
            .collect();
        a.set_items(vec![i]);
        a
    }

    #[test]
    fn space_ticks_and_walks_to_the_next_thing_left_to_do() {
        let mut a = checklist([false, false, false]);
        assert_eq!(
            a.handle(key(' ')),
            Some(Action::SetCheck {
                id: "chk".into(),
                index: 0,
                done: true
            })
        );
        assert_eq!(a.check_sel, 1, "Space alone advances — no Tab dance");
        assert_eq!(
            a.handle(key(' ')),
            Some(Action::SetCheck {
                id: "chk".into(),
                index: 1,
                done: true
            })
        );
        assert_eq!(a.check_sel, 2);
    }

    #[test]
    fn space_skips_checks_already_done_and_unticking_stays_put() {
        let mut a = checklist([false, true, false]);
        a.handle(key(' '));
        assert_eq!(a.check_sel, 2, "index 1 is already done, so it is skipped");

        let mut a = checklist([false, true, true]);
        a.handle(key(' '));
        assert_eq!(a.check_sel, 0, "nothing left to do: the cursor stays");

        let mut a = checklist([true, false, false]);
        assert_eq!(
            a.handle(key(' ')),
            Some(Action::SetCheck {
                id: "chk".into(),
                index: 0,
                done: false
            }),
            "Space on a ticked check unticks it"
        );
        assert_eq!(a.check_sel, 0, "unticking does not move the cursor");
    }

    #[test]
    fn tab_focuses_the_checklist_where_jk_picks_and_esc_returns() {
        let mut a = checklist([false, false, false]);
        assert_eq!(a.focus, Focus::List);
        a.handle(KeyEvent::from(KeyCode::Tab));
        assert_eq!(a.focus, Focus::Checks);

        a.handle(key('j'));
        a.handle(key('j'));
        assert_eq!(
            a.check_sel, 2,
            "j/k move between checks while they have focus"
        );
        a.handle(key('k'));
        assert_eq!(a.check_sel, 1);
        a.handle(key('j'));
        a.handle(key('j'));
        assert_eq!(a.check_sel, 0, "and they wrap");

        assert_eq!(
            a.handle(KeyEvent::from(KeyCode::Esc)),
            None,
            "Esc leaves the checks, it does not quit"
        );
        assert_eq!(a.focus, Focus::List);
        assert_eq!(a.handle(KeyEvent::from(KeyCode::Esc)), Some(Action::Quit));
    }

    #[test]
    fn an_item_without_checks_keeps_the_old_keys() {
        let mut a = app();
        a.handle(KeyEvent::from(KeyCode::Tab));
        assert_eq!(a.focus, Focus::List, "nothing to focus without checks");
        a.handle(key('j'));
        a.handle(key('j'));
        assert_eq!(a.requests.selected, 2, "j/k still move items");
        assert_eq!(
            a.handle(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Resolve {
                id: "ccc".into(),
                choice: None,
                text: None
            })
        );
    }

    #[test]
    fn a_refresh_does_not_move_the_cursor_or_lose_your_place() {
        let mut a = checklist([false, false, false]);
        a.set_items(vec![
            item("other", "open", &[], ""),
            a.requests.items[0].clone(),
        ]);
        a.handle(key('j'));
        let selected = a.current().unwrap().id.clone();
        a.handle(KeyEvent::from(KeyCode::Tab));
        a.handle(key('j'));
        a.doc_lines.set(50);
        a.handle(key('m'));
        a.handle(key('J'));
        let (check_sel, scroll) = (a.check_sel, a.scroll);

        // the same items arrive again in a different order, as a refresh may deliver them
        let mut items = a.requests.items.clone();
        items.reverse();
        a.set_items(items);

        assert_eq!(a.current().unwrap().id, selected, "still on the same item");
        assert_eq!(a.check_sel, check_sel, "check cursor survives a refresh");
        assert_eq!(a.scroll, scroll, "reading position survives a refresh");
    }

    #[test]
    fn slash_searches_body_and_display_name_without_losing_selection_clamping() {
        for query in ["release", "agent", "rationale", "h:p"] {
            let mut a = App::new("host".into());
            let mut target = item("match", "open", &["yes"], "");
            target.title = "Release approval".into();
            target.name = if query == "h:p" { "" } else { "Agent" }.into();
            target.body = "RATIONALE only in the body".into();
            let mut other = item("other", "open", &[], "");
            other.source_host = "elsewhere".into();
            a.set_items(vec![target, other]);
            a.handle_key(key('j'));
            a.handle_key(key('/'));
            for c in query.chars() {
                a.handle_key(key(c));
            }
            assert_eq!(a.visible().len(), 1, "query: {query}");
            assert_eq!(a.current().unwrap().id, "match", "query: {query}");
            a.handle_key(KeyEvent::from(KeyCode::Enter));
            assert_eq!(
                a.handle_key(key('1')),
                Some(Action::Resolve {
                    id: "match".into(),
                    choice: Some("yes".into()),
                    text: None,
                })
            );
            a.handle_key(key('/'));
            a.handle_key(key('z'));
            assert!(a.current().is_none());
            a.handle_key(KeyEvent::from(KeyCode::Esc));
            assert_eq!(a.visible().len(), 2);
        }
    }

    #[test]
    fn slash_filters_by_name_and_esc_restores() {
        let mut a = App::new("host".into());
        let mut alpha = item("aaa", "open", &[], "");
        alpha.name = "0:alpha".into();
        let mut beta = item("bbb", "open", &[], "");
        beta.name = "1:beta".into();
        a.set_items(vec![alpha, beta]);

        assert_eq!(a.handle_key(key('/')), None);
        for c in "beta".chars() {
            a.handle_key(key(c));
        }
        assert_eq!(a.visible().len(), 1);
        assert_eq!(a.current().unwrap().id, "bbb");
        assert_eq!(
            a.handle_key(key('q')),
            None,
            "typing q while filtering must not quit"
        );
        a.handle_key(KeyEvent::from(KeyCode::Backspace));

        a.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(a.visible().len(), 1, "Enter keeps the filter");
        assert_eq!(
            a.handle_key(key('d')),
            Some(Action::Dismiss("bbb".into())),
            "actions target the filtered item"
        );

        a.handle_key(key('/'));
        a.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(
            a.visible().len(),
            2,
            "Esc clears back to the previous filter"
        );
    }

    #[test]
    fn reader_toggles_and_scrolls_within_the_document() {
        let mut a = app();
        assert_eq!(a.handle(key('m')), None);
        assert!(a.reader);
        a.doc_lines.set(30);

        a.handle(key('J'));
        a.handle(key('J'));
        assert_eq!(a.scroll, 2);
        a.handle(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(a.scroll, 12);
        a.handle(key('G'));
        assert_eq!(a.scroll, 29, "G stops at the last line, never past it");
        a.handle(key('K'));
        assert_eq!(a.scroll, 28);
        a.handle(key('g'));
        assert_eq!(a.scroll, 0);
        a.handle(key('K'));
        assert_eq!(a.scroll, 0, "scrolling up at the top is a no-op");

        a.handle(key('J'));
        a.handle(key('j'));
        assert_eq!(a.scroll, 0, "a new item starts at the top of its document");

        a.handle(key('m'));
        assert!(!a.reader);
    }

    #[test]
    fn set_items_keeps_selection_in_bounds() {
        let mut a = app();
        a.handle(key('j'));
        a.handle(key('j'));
        a.set_items(vec![item("aaa", "open", &[], "")]);
        assert_eq!(a.requests.selected, 0);
        a.set_items(vec![]);
        assert_eq!(a.handle(key('1')), None);
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// A closed item `n` minutes back, titled after its id so a filter can tell it from the queue.
    fn closed(id: &str, status: &str, minutes: i64) -> Item {
        let mut i = item(id, status, &[], "");
        i.title = id.into();
        i.created_at = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        i
    }

    fn history_ids(a: &App) -> Vec<&str> {
        a.history.items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn answering_moves_the_item_to_the_top_of_history_before_the_server_replies() {
        let mut a = app();
        a.handle(ctrl('3'));
        a.add_history(vec![closed("old", "resolved", 60)], true, false);
        a.handle(ctrl('1'));
        assert!(matches!(a.handle(key('2')), Some(Action::Resolve { .. })));
        assert!(a.requests.items.iter().all(|i| i.id != "aaa"));
        assert_eq!(history_ids(&a), ["aaa", "old"]);
        let top = &a.history.items[0];
        assert_eq!(top.status, "resolved");
        assert_eq!(top.response_choice.as_deref(), Some("no"));

        a.set_items(vec![
            item("aaa", "open", &["yes", "no"], ""),
            item("ccc", "open", &[], ""),
        ]);
        assert!(
            a.requests.items.iter().all(|i| i.id != "aaa"),
            "a poll that raced the answer must not bring it back"
        );

        let mut canonical = item("aaa", "resolved", &["yes", "no"], "");
        canonical.response_choice = Some("no".into());
        canonical.response_by = Some("cli".into());
        canonical.version = 1;
        a.reconcile_item(canonical);
        assert_eq!(history_ids(&a), ["aaa", "old"]);
        assert_eq!(a.history.items[0].version, 1);
        a.set_items(vec![item("aaa", "open", &["yes", "no"], "")]);
        assert!(
            a.requests.items.iter().any(|i| i.id == "aaa"),
            "once confirmed the server is the source of truth again"
        );
    }

    #[test]
    fn a_rejected_answer_returns_to_the_queue_and_leaves_history() {
        let mut a = app();
        assert_eq!(a.handle(key('d')), Some(Action::Dismiss("aaa".into())));
        assert_eq!(history_ids(&a), ["aaa"]);
        a.close_failed("aaa", "409 conflict".into());
        assert!(history_ids(&a).is_empty());
        assert_eq!(a.requests.items[0].id, "aaa");
        assert_eq!(a.requests.items[0].status, "open");
        assert_eq!(a.status, "409 conflict");
    }

    #[test]
    fn a_reply_to_an_fyi_shows_as_replied_in_history() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi()]);
        a.handle(key('r'));
        for c in "ok".chars() {
            a.handle(key(c));
        }
        a.handle(KeyEvent::from(KeyCode::Enter));
        assert_eq!(a.history.items[0].status_label(), "Replied");
        assert_eq!(a.history.items[0].response_text.as_deref(), Some("ok"));
    }

    #[test]
    fn showing_history_again_merges_the_newest_page_without_moving_the_reader() {
        let mut a = app();
        a.handle(ctrl('3'));
        let page: Vec<Item> = (0..10)
            .map(|n| closed(&format!("h{n}"), "resolved", 10 + n))
            .collect();
        a.add_history(page, false, false);
        for _ in 0..4 {
            a.handle(key('j'));
        }
        assert_eq!(a.current().unwrap().id, "h4");
        a.handle(ctrl('1'));
        assert_eq!(a.handle(ctrl('3')), Some(Action::RefreshHistory));
        assert_eq!(a.handle(ctrl('3')), None, "already on history");
        let mut updated = closed("h0", "resolved", 10);
        updated.version = 5;
        a.add_history(
            vec![
                closed("phone", "dismissed", 1),
                updated,
                closed("h1", "resolved", 11),
            ],
            false,
            true,
        );
        assert_eq!(&history_ids(&a)[..3], ["phone", "h0", "h1"]);
        assert_eq!(
            a.history.items.len(),
            11,
            "merged by id, nothing duplicated"
        );
        assert_eq!(a.history.items[1].version, 5);
        assert_eq!(a.current().unwrap().id, "h4", "the selected row stays put");
        assert_eq!(
            a.history_cursor.as_deref(),
            Some(a.history.items.last().unwrap().created_at.as_str()),
            "paging still continues from the oldest row"
        );
    }

    #[test]
    fn showing_history_at_the_top_reveals_the_newest_item() {
        let mut a = app();
        a.handle(ctrl('3'));
        a.add_history(vec![closed("h0", "resolved", 10)], false, false);
        a.handle(ctrl('1'));
        assert_eq!(a.handle(ctrl('3')), Some(Action::RefreshHistory));
        a.add_history(vec![closed("phone", "dismissed", 1)], false, true);
        assert_eq!(a.current().unwrap().id, "phone");
    }

    #[test]
    fn the_open_queue_poll_never_reorders_history() {
        let mut a = app();
        a.handle(ctrl('3'));
        a.add_history(
            vec![closed("r1", "resolved", 2), closed("r2", "dismissed", 3)],
            true,
            false,
        );
        a.handle(key('j'));
        a.set_items(vec![
            item("new", "open", &[], ""),
            closed("r1", "resolved", 2),
        ]);
        assert_eq!(history_ids(&a), ["r1", "r2"]);
        assert_eq!(a.history.selected, 1);
    }

    #[test]
    fn tabs_switch_with_h_l_and_ctrl_digits() {
        let mut a = app();
        assert_eq!(a.handle(ctrl('2')), None);
        assert_eq!(a.tab, Tab::Pending);
        assert_eq!(
            a.handle(key('l')),
            Some(Action::LoadHistory { before: None }),
            "the first visit loads the newest page"
        );
        assert_eq!(a.tab, Tab::History);
        assert_eq!(a.handle(ctrl('3')), None, "already there");
        assert_eq!(a.handle(ctrl('1')), None);
        assert_eq!(a.tab, Tab::Requests);

        assert!(a.handle(ctrl('3')).is_none(), "the page is already loading");
        assert_eq!(a.tab, Tab::History);
        a.handle(ctrl('1'));
        assert_eq!(a.tab, Tab::Requests);
    }

    #[test]
    fn ctrl_digits_do_not_pick_choices() {
        let mut a = app();
        assert_eq!(
            a.handle(ctrl('1')),
            None,
            "Ctrl+1 switches tabs; it must not answer the item"
        );
        assert_eq!(
            a.tab,
            Tab::Requests,
            "already on requests, so nothing moved"
        );
        // and the bare digit still answers
        assert_eq!(
            a.handle(key('1')),
            Some(Action::Resolve {
                id: "aaa".into(),
                choice: Some("yes".into()),
                text: None
            })
        );
    }

    #[test]
    fn history_holds_only_closed_items() {
        let mut a = app();
        a.add_history(
            vec![
                closed("op1", "open", 1),
                closed("res", "resolved", 2),
                closed("dis", "dismissed", 3),
                closed("ret", "retracted", 4),
                closed("exp", "expired", 5),
            ],
            true,
            false,
        );
        let ids: Vec<&str> = a.history.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["res", "dis", "ret", "exp"], "the open row is dropped");
    }

    #[test]
    fn history_pages_from_the_oldest_row_returned() {
        let mut a = app();
        // The page ends on an open row, which history drops. The cursor must still advance past
        // it, or the next request asks for the same page forever.
        let tail = closed("op1", "open", 9);
        a.add_history(
            vec![closed("res", "resolved", 2), tail.clone()],
            false,
            false,
        );
        assert_eq!(a.history.items.len(), 1, "the open tail is not kept");
        assert_eq!(
            a.history_cursor.as_deref(),
            Some(tail.created_at.as_str()),
            "the cursor is the last raw row, not the last kept one"
        );
    }

    #[test]
    fn a_refresh_landing_mid_page_does_not_release_the_paging_guard() {
        let mut a = app();
        assert!(a.handle(ctrl('3')).is_some());
        // an unrelated refresh completes while the history page is still queued
        a.set_items(vec![item("new", "open", &[], "")]);
        a.set_busy(false);
        assert!(a.history_loading, "the page is still in flight");
        assert_eq!(
            a.handle(key('j')),
            None,
            "a second request with the same cursor would look like the end of history"
        );
    }

    #[test]
    fn history_stops_when_a_page_adds_nothing() {
        let mut a = app();
        a.handle(ctrl('3'));
        let page = vec![closed("res", "resolved", 2)];
        a.add_history(page.clone(), false, false);
        assert!(!a.history_end);
        // a worker that predates paging ignores the cursor and replays the same rows
        a.add_history(page, false, false);
        assert!(
            a.history_end,
            "a page that adds nothing means nothing older"
        );
        assert_eq!(a.handle(key('j')), None, "and paging stops asking");
    }

    #[test]
    fn history_pages_when_the_cursor_nears_the_bottom() {
        let mut a = app();
        a.handle(ctrl('3'));
        let page: Vec<Item> = (0..HISTORY_PAGE)
            .map(|n| closed(&format!("i{n:03}"), "resolved", n as i64 + 1))
            .collect();
        a.add_history(page, false, false);
        for _ in 0..46 {
            assert_eq!(a.handle(key('j')), None, "still far from the bottom");
        }
        assert_eq!(a.pane().selected, 46);
        assert!(
            matches!(a.handle(key('j')), Some(Action::LoadHistory { .. })),
            "three rows from the end it fetches the next page"
        );
        assert_eq!(a.handle(key('j')), None, "and does not ask twice at once");
    }

    #[test]
    fn history_items_are_inert() {
        let mut a = app();
        a.handle(ctrl('3'));
        a.add_history(vec![closed("res", "resolved", 2)], true, false);
        for k in ['1', 'd', 'r', ' '] {
            assert_eq!(
                a.handle(key(k)),
                None,
                "{k} must do nothing to a closed item"
            );
        }
        assert_eq!(a.handle(KeyEvent::from(KeyCode::Enter)), None);
    }

    #[test]
    fn each_tab_keeps_its_own_cursor() {
        let mut a = app();
        a.handle(key('j'));
        assert_eq!(a.requests.selected, 1);
        a.handle(ctrl('3'));
        a.add_history(
            vec![closed("r1", "resolved", 2), closed("r2", "dismissed", 3)],
            true,
            false,
        );
        a.handle(key('j'));
        assert_eq!(a.history.selected, 1);
        a.handle(ctrl('1'));
        assert_eq!(a.requests.selected, 1, "requests kept its place");
        a.handle(ctrl('3'));
        assert_eq!(a.history.selected, 1, "and so did history");
    }

    #[test]
    fn a_refresh_does_not_move_the_history_cursor() {
        let mut a = app();
        a.handle(ctrl('3'));
        a.add_history(
            vec![closed("r1", "resolved", 2), closed("r2", "dismissed", 3)],
            true,
            false,
        );
        a.handle(key('j'));
        a.set_items(vec![item("new", "open", &[], "")]);
        assert_eq!(a.history.selected, 1, "history stays where you left it");
        assert_eq!(a.tab, Tab::History);
    }

    #[test]
    fn the_filter_applies_to_the_active_tab_only() {
        let mut a = app();
        a.add_history(vec![closed("r1", "resolved", 2)], true, false);
        a.handle(key('/'));
        a.handle(key('t'));
        assert_eq!(
            a.visible_of(Tab::Requests).len(),
            3,
            "every queued item is titled t"
        );
        a.handle(ctrl('3'));
        assert_eq!(
            a.visible().len(),
            0,
            "the history row is titled r1, so it hides"
        );
    }

    fn enter() -> KeyEvent {
        KeyEvent::from(KeyCode::Enter)
    }

    fn json(i: &Item) -> serde_json::Value {
        serde_json::to_value(i).unwrap()
    }

    fn lane_ids(a: &App, tab: Tab) -> Vec<&str> {
        a.visible_of(tab).iter().map(|i| i.id.as_str()).collect()
    }

    /// A queue refresh, as the loop applies one, so the "live" status it reports is covered.
    fn refreshed(a: &mut App, items: Vec<Item>) {
        let (jobs, _work) = mpsc::channel();
        refresh_items(a, items, &jobs);
    }

    #[test]
    fn enter_on_an_fyi_closes_it_before_the_server_replies_and_a_refusal_restores_it() {
        let mut a = App::new("host".into());
        refreshed(&mut a, vec![fyi(), item("next1", "open", &[], "")]);
        assert_eq!(
            a.handle(enter()),
            Some(Action::Seen {
                id: "news1".into(),
                version: 7
            })
        );
        assert_eq!(lane_ids(&a, Tab::Requests), ["next1"]);
        assert_eq!(history_ids(&a), ["news1"]);
        assert_eq!(a.history.items[0].status, "dismissed");
        assert!(a.history.items[0].seen_at.is_some());
        assert_eq!(a.history.items[0].status_label(), "Seen");
        assert!(!a.busy);
        assert_eq!(a.status, "live");

        refreshed(&mut a, vec![fyi(), item("next1", "open", &[], "")]);
        assert_eq!(
            lane_ids(&a, Tab::Requests),
            ["next1"],
            "a poll that raced the request must not bring it back"
        );

        a.close_failed("news1", "seen failed: offline".into());
        assert_eq!(lane_ids(&a, Tab::Requests), ["news1", "next1"]);
        assert_eq!(json(&a.requests.items[0]), json(&fyi()));
        assert!(history_ids(&a).is_empty());
        refreshed(&mut a, vec![fyi(), item("next1", "open", &[], "")]);
        assert_eq!(a.status, "seen failed: offline");

        a.handle(enter());
        assert_eq!(a.status, "live", "the next action clears the error");
        assert!(a.action_error.is_none());
    }

    #[test]
    fn m_on_an_open_fyi_shows_it_seen_at_once_and_a_refusal_reopens_it() {
        let mut a = App::new("host".into());
        a.set_items(vec![fyi(), item("next1", "open", &[], "")]);
        assert!(matches!(a.handle(key('m')), Some(Action::Seen { .. })));
        assert!(a.reader);
        assert_eq!(a.current().unwrap().id, "news1");
        assert_eq!(a.current().unwrap().status_label(), "Seen");
        assert_eq!(lane_ids(&a, Tab::Requests), ["next1"]);
        assert_eq!(history_ids(&a), ["news1"]);
        assert!(!a.busy);
        assert_eq!(
            a.handle(key('d')),
            None,
            "a seen FYI has nothing left to do"
        );

        a.close_failed("news1", "seen failed: 500".into());
        assert!(a.reader);
        assert_eq!(json(a.current().unwrap()), json(&fyi()));
        assert_eq!(lane_ids(&a, Tab::Requests), ["news1", "next1"]);
        assert!(history_ids(&a).is_empty());
        refreshed(&mut a, vec![fyi(), item("next1", "open", &[], "")]);
        assert_eq!(a.status, "seen failed: 500");
    }

    #[test]
    fn replying_to_a_seen_fyi_shows_the_reply_in_history_at_once() {
        let mut a = App::new("host".into());
        let mut seen = fyi();
        seen.status = "dismissed".into();
        seen.seen_at = Some("2026-09-29T12:00:00Z".into());
        a.handle(ctrl('3'));
        a.add_history(vec![seen.clone()], true, false);
        a.handle(key('m'));
        a.handle(key('r'));
        for c in "ok".chars() {
            a.handle(key(c));
        }
        assert!(matches!(a.handle(enter()), Some(Action::Resolve { .. })));
        assert_eq!(a.history.items[0].response_text.as_deref(), Some("ok"));
        assert_eq!(a.history.items[0].status_label(), "Replied");
        assert_eq!(a.current().unwrap().response_text.as_deref(), Some("ok"));
        assert!(!a.busy);

        a.close_failed("news1", "reply failed".into());
        assert_eq!(history_ids(&a), ["news1"]);
        assert_eq!(json(&a.history.items[0]), json(&seen));
        assert_eq!(json(a.current().unwrap()), json(&seen));
        refreshed(&mut a, vec![]);
        assert_eq!(a.status, "reply failed");
    }

    #[test]
    fn p_moves_lanes_at_once_survives_a_stale_poll_and_a_refusal_moves_it_back() {
        let mut a = App::new("host".into());
        let mut server = vec![item("aaa", "open", &[], ""), item("bbb", "open", &[], "")];
        server[0].created_at = "2026-12-02T10:00:00Z".into();
        server[1].created_at = "2026-12-02T09:00:00Z".into();
        refreshed(&mut a, server.clone());
        assert!(matches!(
            a.handle(key('p')),
            Some(Action::SetPending { pending: true, .. })
        ));
        assert_eq!(lane_ids(&a, Tab::Requests), ["bbb"]);
        assert_eq!(lane_ids(&a, Tab::Pending), ["aaa"]);
        assert!(a.pending.items[0].pending_at.is_some());
        assert_eq!(a.current().unwrap().id, "bbb");
        assert!(!a.busy);

        refreshed(&mut a, server.clone());
        assert_eq!(
            lane_ids(&a, Tab::Pending),
            ["aaa"],
            "stale poll is overlaid"
        );

        a.edit_failed("409 conflict".into());
        assert_eq!(lane_ids(&a, Tab::Requests), ["aaa", "bbb"]);
        assert!(a.pending.items.is_empty());
        assert!(a.requests.items[0].pending_at.is_none());
        refreshed(&mut a, server);
        assert_eq!(a.status, "409 conflict");
        assert!(a.inflight.is_empty());
    }

    #[test]
    fn p_on_a_pending_item_moves_it_back_and_an_ack_hands_over_to_the_server() {
        let mut a = App::new("host".into());
        let mut waiting = item("aaa", "open", &[], "");
        waiting.pending_at = Some("2026-10-29T12:00:00Z".into());
        let server = vec![waiting.clone(), item("bbb", "open", &[], "")];
        a.set_items(server.clone());
        a.handle(key('l'));
        assert!(matches!(
            a.handle(key('p')),
            Some(Action::SetPending { pending: false, .. })
        ));
        assert!(a.pending.items.is_empty());
        assert_eq!(a.pending.selected, 0);
        assert_eq!(lane_ids(&a, Tab::Requests), ["bbb", "aaa"]);
        assert!(!a.busy);
        a.set_items(server.clone());
        assert!(a.pending.items.is_empty(), "stale poll is overlaid");

        a.edit_done();
        assert!(a.inflight.is_empty());
        a.set_items(server);
        assert_eq!(
            lane_ids(&a, Tab::Pending),
            ["aaa"],
            "once acknowledged the server is the source of truth again"
        );

        a.edit_failed("late".into());
        assert_eq!(lane_ids(&a, Tab::Pending), ["aaa"], "nothing left to undo");
    }

    #[test]
    fn space_ticks_and_unticks_at_once_and_a_refusal_restores_the_check() {
        for done in [false, true] {
            let mut a = checklist([done, false, false]);
            let server = a.requests.items.clone();
            let before = server[0].checks[0].clone();
            a.handle(KeyEvent::from(KeyCode::Tab));
            assert!(matches!(
                a.handle(key(' ')),
                Some(Action::SetCheck { index: 0, .. })
            ));
            let check = &a.requests.items[0].checks[0];
            assert_eq!(check.done, !done);
            assert_eq!(check.at.is_some(), !done);
            assert_eq!(a.check_sel, if done { 0 } else { 1 });
            assert!(!a.busy);

            refreshed(&mut a, server.clone());
            assert_eq!(a.requests.items[0].checks[0].done, !done, "stale poll");

            a.edit_failed("check failed".into());
            assert_eq!(a.requests.items[0].checks[0], before);
            refreshed(&mut a, server);
            assert_eq!(a.status, "check failed");
            assert_eq!(a.requests.items[0].checks[0], before);
        }
    }

    #[test]
    fn a_check_ack_drops_its_overlay_but_keeps_later_ones() {
        let mut a = checklist([false, false, false]);
        let server = a.requests.items.clone();
        a.handle(KeyEvent::from(KeyCode::Tab));
        a.handle(key(' '));
        a.handle(key(' '));
        assert_eq!(a.inflight.len(), 2);
        a.edit_done();
        a.set_items(server);
        let done: Vec<bool> = a.requests.items[0].checks.iter().map(|c| c.done).collect();
        assert_eq!(
            done,
            [false, true, false],
            "only the unacknowledged tick stays"
        );
    }
}
