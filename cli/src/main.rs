mod client;
mod commands;
mod config;
mod herdr;
mod machine;
mod name;
mod notify;
mod retry;
mod tui;
mod watch;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "lam",
    version,
    about = "Look At Me — queue a blocker for Carlos and wait for his answer"
)]
struct Cli {
    /// Print the usage guide written for AI agents (same content as the `lam` skill)
    #[arg(long)]
    llm: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

const SKILL: &str = include_str!("../../skill/lam/SKILL.md");

/// The skill's markdown body without its YAML frontmatter.
fn llm_guide() -> &'static str {
    SKILL
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(_, body)| body.trim_start())
        .unwrap_or(SKILL)
}

#[derive(Subcommand)]
enum Cmd {
    /// Write ~/.config/lam/config.toml
    Init {
        #[arg(long)]
        server: String,
        #[arg(long)]
        token: String,
        #[arg(long)]
        topic: String,
    },
    /// Queue an item; prints its id.
    /// Connect errors, timeouts, HTTP 408/429 and 5xx retry up to 4 attempts with jittered
    /// backoff within 30s; on final failure details go to ~/.cache/lam/last-error.json
    Push {
        title: String,
        /// Request an answer or publish an informational update
        #[arg(long, value_enum, default_value = "request")]
        kind: client::ItemKind,
        /// Who is asking; inferred from tmux/zellij/screen as session:window, or $LAM_NAME
        #[arg(short = 'n', long)]
        name: Option<String>,
        /// Where this lam comes from: mbp, mac, zapsign or carraes (aliases and hostnames
        /// accepted). Defaults to $LAM_MACHINE, then this hostname; push fails if neither maps
        #[arg(long)]
        machine: Option<String>,
        #[arg(short, long, default_value = "")]
        body: String,
        #[arg(short, long, default_value = "normal", value_parser = ["low", "normal", "warning", "critical"])]
        priority: String,
        /// Up to 3 choices shown as buttons
        #[arg(short, long = "choice")]
        choices: Vec<String>,
        /// Recommended action and rationale for a decision request
        #[arg(long)]
        recommendation: Option<String>,
        /// The exact recommended --choice value
        #[arg(long)]
        recommended_choice: Option<String>,
        /// Sub-item the human ticks off; the item resolves when all are done (exclusive with --choice)
        #[arg(long = "check")]
        checks: Vec<String>,
        /// http://, https:// or grokbot:// URL shown as an "Open" button on the phone
        #[arg(short, long)]
        link: Option<String>,
        /// Expire the item after this long (e.g. 2h); expired items leave the queue
        #[arg(long)]
        ttl: Option<String>,
        /// Unsupported: Carlos manages Pending from the TUI or Android
        #[arg(long, hide = true)]
        pending: bool,
        /// Stable dedupe key; silently update the matching open item and return the same id
        #[arg(long)]
        key: Option<String>,
        /// Block until answered (same as `lam wait`)
        #[arg(short, long)]
        wait: bool,
    },
    /// Block until an item changes (a check ticked) or closes.
    /// Transient connect/reset/timeout errors, HTTP 408/429 and 5xx retry with
    /// 1s, 2s, 4s backoff capped at 30s, within --timeout. Other 4xx fail immediately.
    /// Exit 0 resolved/changed, 1 hard error, 2 dismissed, 3 timeout, 4 expired, 5 retracted.
    Wait {
        /// One id, or several to return whichever closes first
        #[arg(required_unless_present = "any")]
        ids: Vec<String>,
        /// Wait on every open item pushed under this agent's name
        #[arg(long, conflicts_with = "ids")]
        any: bool,
        /// Name to scope --any to; defaults to this agent's inferred name
        #[arg(short = 'n', long)]
        name: Option<String>,
        /// e.g. 30m, 2h, 90s
        #[arg(long, default_value = "2h")]
        timeout: String,
        /// Print exactly one JSON object: the item for one id; for multiple ids,
        /// {"first":"ID","items":[ITEM]} containing only the first changed/closed item
        #[arg(long)]
        json: bool,
    },
    /// List Pending items or resolve your old trackers; Carlos manages the lane
    #[command(
        subcommand,
        long_about = concat!(
            "Pending items are silent (no ntfy/FCM/bell alerts) and hidden from lam list and Requests. ",
            "Use lam pending list for read-only inspection.\n\n",
            "Carlos parks items in Pending from the TUI (p) or the Android Pending screen. ",
            "pending is Carlos-only: send a request (default) or --kind fyi instead.\n\n",
            "When the world has resolved an old tracker you created, close it with lam pending resolve ID ",
            "or lam pending resolve --key KEY, adding an optional -m NOTE."
        )
    )]
    Pending(PendingCmd),
    /// List items (open by default)
    List {
        /// Include closed items
        #[arg(short, long, conflicts_with = "open")]
        all: bool,
        /// Only open items (the default)
        #[arg(long)]
        open: bool,
        /// Only items pushed under this agent name (case-insensitive exact match)
        #[arg(short = 'n', long)]
        name: Option<String>,
        #[arg(long, conflicts_with_all = ["ids", "count"])]
        json: bool,
        /// Print only the matching ids, one per line
        #[arg(long, conflicts_with = "count")]
        ids: bool,
        /// Print only the number of matching items
        #[arg(long)]
        count: bool,
    },
    /// Show one item as JSON
    Show { id: String },
    /// Resolve a request, or send an optional FYI reply with --message
    Done {
        id: String,
        choice: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Dismiss an item without answering
    Dismiss { id: String },
    /// Withdraw your own item because the world already resolved it
    Retract { id: String },
    /// Manage checks on an open checklist item
    #[command(subcommand)]
    Check(CheckCmd),
    /// Subscribe to ntfy and mirror pushes as desktop notifications
    Watch,
    /// Pair an Android device using a five-minute QR code
    Pair,
    /// List paired Android devices
    Devices,
    /// Manage a paired Android device
    #[command(subcommand)]
    Device(DeviceCmd),
    /// Interactive queue: answer items from the terminal (default when no command is given)
    Tui {
        /// No bell or desktop notification when new items arrive
        #[arg(long)]
        silent: bool,
    },
}

#[derive(Subcommand)]
enum PendingCmd {
    /// Unsupported: send a request or --kind fyi instead
    #[command(hide = true)]
    Add {
        /// Title of the pending FYI
        title: String,
        /// Stable dedupe key; update the matching open item and return its id
        #[arg(long)]
        key: String,
        /// Agent name; inferred when omitted
        #[arg(short = 'n', long)]
        name: Option<String>,
        /// Markdown body describing the tracked work
        #[arg(short, long, default_value = "")]
        body: String,
        /// Add a Recommendation: section to the FYI body
        #[arg(long)]
        recommendation: Option<String>,
        /// http://, https:// or grokbot:// URL to the tracked work
        #[arg(short, long)]
        link: Option<String>,
    },
    /// List open items in Pending
    List {
        /// Print pending items as JSON
        #[arg(long)]
        json: bool,
    },
    /// Resolve an item by id or stable external key
    Resolve {
        /// Item id to resolve; use either ID or --key
        #[arg(required_unless_present = "key", conflicts_with = "key")]
        id: Option<String>,
        /// Stable dedupe key of the open item to resolve
        #[arg(long)]
        key: Option<String>,
        /// Optional resolution note
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Unsupported: Carlos manages Pending from the TUI or Android
    #[command(hide = true)]
    Move {
        /// Open item id to move into Pending
        id: String,
    },
    /// Unsupported: Carlos manages Pending from the TUI or Android
    #[command(hide = true)]
    Unmove {
        /// Pending item id to return to Requests
        id: String,
    },
}

#[derive(Subcommand)]
enum CheckCmd {
    /// Append a check to an open item (agent side); re-notifies
    Add { id: String, label: String },
    /// Tick a check (1-based index) — Carlos's side
    Tick { id: String, n: usize },
    /// Untick a check (1-based index)
    Untick { id: String, n: usize },
}

#[derive(Subcommand)]
enum DeviceCmd {
    /// Rename a paired device
    Rename { id: String, name: String },
    /// Revoke a paired device
    Revoke { id: String },
}

fn main() {
    let cli = Cli::parse();
    if cli.llm {
        print!("{}", llm_guide());
        std::process::exit(0);
    }
    let code = match run(cli.cmd.unwrap_or(Cmd::Tui { silent: false })) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lam: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Init {
            server,
            token,
            topic,
        } => commands::init(server, token, topic),
        Cmd::Push {
            title,
            kind,
            name,
            machine,
            body,
            priority,
            choices,
            recommendation,
            recommended_choice,
            checks,
            link,
            ttl,
            pending,
            key,
            wait,
        } => commands::push(commands::PushArgs {
            title,
            kind,
            name,
            machine,
            body,
            priority,
            choices,
            recommendation,
            recommended_choice,
            checks,
            link,
            ttl,
            pending,
            key,
            wait,
        }),
        Cmd::Wait {
            ids,
            any,
            name,
            timeout,
            json,
        } => commands::wait(&ids, any, name, &timeout, json),
        Cmd::Pending(PendingCmd::Add {
            title,
            key,
            name,
            body,
            link,
            recommendation,
        }) => commands::pending_add(title, key, name, body, link, recommendation),
        Cmd::Pending(PendingCmd::List { json }) => commands::pending_list(json),
        Cmd::Pending(PendingCmd::Resolve { id, key, message }) => {
            commands::pending_resolve(id.as_deref(), key.as_deref(), message)
        }
        Cmd::Pending(PendingCmd::Move { id }) => commands::pending_move(&id, true),
        Cmd::Pending(PendingCmd::Unmove { id }) => commands::pending_move(&id, false),
        Cmd::List {
            all,
            open: _,
            name,
            json,
            ids,
            count,
        } => commands::list(commands::ListArgs {
            all,
            name,
            output: if json {
                commands::ListOutput::Json
            } else if ids {
                commands::ListOutput::Ids
            } else if count {
                commands::ListOutput::Count
            } else {
                commands::ListOutput::Table
            },
        }),
        Cmd::Show { id } => commands::show(&id),
        Cmd::Done {
            id,
            choice,
            message,
        } => commands::done(&id, choice, message),
        Cmd::Dismiss { id } => commands::dismiss(&id),
        Cmd::Retract { id } => commands::retract(&id),
        Cmd::Check(CheckCmd::Add { id, label }) => commands::check_add(&id, &label),
        Cmd::Check(CheckCmd::Tick { id, n }) => commands::check_set(&id, n, true),
        Cmd::Check(CheckCmd::Untick { id, n }) => commands::check_set(&id, n, false),
        Cmd::Watch => watch::run(),
        Cmd::Pair => commands::pair(),
        Cmd::Devices => commands::devices(),
        Cmd::Device(DeviceCmd::Rename { id, name }) => commands::device_rename(&id, &name),
        Cmd::Device(DeviceCmd::Revoke { id }) => commands::device_revoke(&id),
        Cmd::Tui { silent } => tui::run(silent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_guide_strips_frontmatter() {
        let g = llm_guide();
        assert!(g.starts_with("# lam"), "{g}");
        assert!(!g.contains("description:"));
        assert!(g.contains("lam push"));
    }
}
