use anyhow::{bail, Context, Result};
use qrcode::{render::unicode, QrCode};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

use crate::client::{
    Client, DeviceSummary, Item, ItemKind, NewItem, PairingWait, Resolution, ServerError, Wait,
};
use crate::config::Config;

pub const EXIT_RESOLVED: i32 = 0;
pub const EXIT_DISMISSED: i32 = 2;
pub const EXIT_TIMEOUT: i32 = 3;
pub const EXIT_EXPIRED: i32 = 4;
pub const EXIT_RETRACTED: i32 = 5;

const PENDING_CARLOS_ONLY: &str =
    "pending is Carlos-only: send a request (default) or --kind fyi instead";

fn client() -> Result<Client> {
    Client::new(&Config::load()?)
}

fn print_json(v: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub fn init(server: String, token: String, topic: String) -> Result<i32> {
    let path = Config {
        server,
        token,
        topic,
        ntfy: None,
    }
    .save()?;
    eprintln!("wrote {}", path.display());
    Ok(0)
}

pub struct PushArgs {
    pub title: String,
    pub kind: ItemKind,
    pub name: Option<String>,
    pub machine: Option<String>,
    pub body: String,
    pub priority: String,
    pub choices: Vec<String>,
    pub recommendation: Option<String>,
    pub recommended_choice: Option<String>,
    pub checks: Vec<String>,
    pub link: Option<String>,
    pub ttl: Option<String>,
    pub pending: bool,
    pub key: Option<String>,
    pub wait: bool,
}

const MAX_TITLE_CHARACTERS: usize = 200;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_RECOMMENDATION_CHARACTERS: usize = 2_000;
const MAX_REPLY_BYTES: usize = 8 * 1024;
const MAX_CHOICE_CHARACTERS: usize = 200;
const MAX_CHECK_CHARACTERS: usize = 200;
const MAX_CHOICES: usize = 3;
const MAX_CHECKS: usize = 50;

fn validate_max_characters(flag: &str, value: &str, max: usize) -> Result<()> {
    if value.chars().count() > max {
        bail!("{flag} must be at most {max} characters");
    }
    Ok(())
}

fn validate_fyi_fields(a: &PushArgs) -> Result<()> {
    if a.wait {
        bail!("FYIs cannot wait for a decision");
    }
    if !a.choices.is_empty()
        || !a.checks.is_empty()
        || a.recommendation.is_some()
        || a.recommended_choice.is_some()
    {
        bail!("FYIs cannot have choices, checks, recommendations, or recommended choices");
    }
    Ok(())
}

fn validate_request_fields(a: &PushArgs) -> Result<()> {
    if a.priority == "low" {
        bail!("requests require --priority warning, normal, or critical");
    }
    if a.choices.len() > MAX_CHOICES {
        bail!("at most {MAX_CHOICES} choices");
    }
    if a.checks.len() > MAX_CHECKS {
        bail!("at most {MAX_CHECKS} checks");
    }
    if !a.choices.is_empty() && !a.checks.is_empty() {
        bail!("--choice and --check are mutually exclusive");
    }
    if !a.checks.is_empty() {
        if a.recommendation.is_some() {
            bail!("--recommendation is not allowed with --check");
        }
        if a.recommended_choice.is_some() {
            bail!("--recommended-choice is not allowed with --check");
        }
    } else {
        if a.recommendation
            .as_deref()
            .is_none_or(|recommendation| recommendation.trim().is_empty())
        {
            bail!("--recommendation is required for every non-checklist request. For informational updates about already-authorized work, use --kind fyi without --wait or decision fields. If approval is still needed, send a request with your recommendation and wait.");
        }
        if !a.choices.is_empty() {
            let recommended = a
                .recommended_choice
                .as_deref()
                .context("--recommended-choice is required when --choice is used")?;
            if !a.choices.iter().any(|choice| choice == recommended) {
                bail!("--recommended-choice must exactly match one --choice");
            }
        } else if a.recommended_choice.is_some() {
            bail!("--recommended-choice is only valid when --choice is used");
        }
    }

    Ok(())
}

pub(crate) fn is_supported_link(link: &str) -> bool {
    let Some((scheme, destination)) = link.split_once("://") else {
        return false;
    };
    ["http", "https", "grokbot"]
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        && !destination.is_empty()
        && !destination
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

fn validate_push(a: &PushArgs) -> Result<()> {
    match a.kind {
        ItemKind::Fyi => validate_fyi_fields(a)?,
        ItemKind::Request => validate_request_fields(a)?,
    }
    validate_max_characters("--title", &a.title, MAX_TITLE_CHARACTERS)?;
    if a.body.len() > MAX_BODY_BYTES {
        bail!("--body must be at most {MAX_BODY_BYTES} UTF-8 bytes");
    }
    if let Some(recommendation) = &a.recommendation {
        validate_max_characters(
            "--recommendation",
            recommendation,
            MAX_RECOMMENDATION_CHARACTERS,
        )?;
    }
    for choice in &a.choices {
        validate_max_characters("--choice", choice, MAX_CHOICE_CHARACTERS)?;
    }
    for check in &a.checks {
        validate_max_characters("--check", check, MAX_CHECK_CHARACTERS)?;
    }
    if let Some(link) = &a.link {
        if !is_supported_link(link) {
            bail!("--link must be an http://, https:// or grokbot:// URL");
        }
    }
    Ok(())
}

pub fn push(a: PushArgs) -> Result<i32> {
    if a.pending {
        bail!(PENDING_CARLOS_ONLY);
    }
    validate_push(&a)?;
    let name = crate::name::resolve(a.name)?;
    let machine = crate::machine::resolve(a.machine)?;
    let ttl = a
        .ttl
        .as_deref()
        .map(parse_duration)
        .transpose()?
        .map(|d| d.as_secs());
    let item = push_with_retry(&NewItem {
        kind: a.kind,
        name,
        title: a.title,
        body: a.body,
        source_host: machine.into(),
        source_project: project_name(),
        priority: if a.priority == "warning" {
            "normal".into()
        } else {
            a.priority
        },
        choices: a.choices,
        checks: a.checks,
        recommendation: a.recommendation,
        recommended_choice: a.recommended_choice,
        link: a.link,
        ttl,
        pending: a.pending.then_some(true),
        external_key: a.key,
    })?;
    if a.wait {
        eprintln!("pushed {} — waiting", item.id);
        return self::wait(&[item.id], false, None, "2h", false);
    }
    println!("{}", item.id);
    Ok(0)
}

const PUSH_ATTEMPTS: u32 = 4;

fn env_millis(name: &str, default: u64) -> Result<Duration> {
    let millis = match std::env::var(name) {
        Ok(raw) => raw
            .parse()
            .with_context(|| format!("{name} must be a whole number of milliseconds"))?,
        Err(_) => default,
    };
    Ok(Duration::from_millis(millis))
}

/// Retrying is safe: the server returns the existing open item for an identical push (or the
/// keyed item for --key), so a push whose response was lost never queues twice.
fn push_with_retry(item: &NewItem) -> Result<Item> {
    let started = Instant::now();
    let deadline = started + env_millis("LAM_PUSH_RETRY_BUDGET_MS", 30_000)?;
    let policy = crate::retry::Policy {
        deadline,
        max_attempts: PUSH_ATTEMPTS,
        base: env_millis("LAM_PUSH_RETRY_BASE_MS", 1_000)?,
        cap: Duration::from_secs(8),
        jitter: true,
    };
    let c = client()?.with_deadline(deadline);
    let gave_up = match crate::retry::run(&policy, || c.push(item)) {
        Ok(item) => return Ok(item),
        Err(gave_up) => gave_up,
    };
    let elapsed = started.elapsed();
    let error = gave_up
        .last
        .unwrap_or_else(|| anyhow::anyhow!("retry budget exhausted before the first attempt"));
    let status = error
        .downcast_ref::<ServerError>()
        .map(|error| error.status.as_u16());
    let record = serde_json::json!({
        "command": "push",
        "status": status,
        "error": crate::retry::one_line(&error),
        "retryable": gave_up.transient,
        "attempts": gave_up.attempts,
        "elapsed_ms": elapsed.as_millis() as u64,
        "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    let saved = match write_last_error(&record) {
        Ok(path) => format!("details in {}", path.display()),
        Err(write_error) => format!("could not save details: {write_error:#}"),
    };
    bail!(
        "push failed after {} attempt{} in {:.1}s: {}; {saved}",
        gave_up.attempts,
        if gave_up.attempts == 1 { "" } else { "s" },
        elapsed.as_secs_f64(),
        crate::retry::one_line(&error)
    )
}

/// `$XDG_CACHE_HOME/lam/last-error.json`, falling back to `~/.cache/lam/last-error.json`.
fn last_error_path() -> Result<std::path::PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".cache")))
        .context("neither XDG_CACHE_HOME nor HOME is set")?;
    Ok(cache.join("lam").join("last-error.json"))
}

fn write_last_error(record: &serde_json::Value) -> Result<std::path::PathBuf> {
    let path = last_error_path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, serde_json::to_string_pretty(record)? + "\n")?;
    Ok(path)
}

/// Git repo dir name if inside one, else the cwd name.
fn project_name() -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = cwd
        .ancestors()
        .find(|p| p.join(".git").exists())
        .map(|p| p.to_path_buf())
        .unwrap_or(cwd);
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn parse_duration(s: &str) -> Result<Duration> {
    let (num, unit) = s.split_at(s.trim_end_matches(|c: char| c.is_ascii_alphabetic()).len());
    let n: u64 = num.parse().with_context(|| format!("bad duration {s:?}"))?;
    let mult = match unit {
        "s" | "" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!("bad duration unit {unit:?} (use s, m, h)"),
    };
    Ok(Duration::from_secs(n * mult))
}

fn exit_for(item: &Item) -> i32 {
    match item.status.as_str() {
        "dismissed" => EXIT_DISMISSED,
        "expired" => EXIT_EXPIRED,
        "retracted" => EXIT_RETRACTED,
        _ => EXIT_RESOLVED,
    }
}

/// Items this agent pushed, by name.
fn my_open_ids(c: &Client, name: &str) -> Result<Vec<String>> {
    Ok(c.list(Some("open"))?
        .into_iter()
        .filter(|i| i.name == name && i.is_actionable())
        .map(|i| i.id)
        .collect())
}

fn retry_until<T>(deadline: Instant, request: impl FnMut() -> Result<T>) -> Result<Option<T>> {
    let policy = crate::retry::Policy {
        deadline,
        max_attempts: u32::MAX,
        base: Duration::from_secs(1),
        cap: Duration::from_secs(30),
        jitter: false,
    };
    match crate::retry::run(&policy, request) {
        Ok(value) => Ok(Some(value)),
        Err(gave_up) => match gave_up.last {
            Some(error) if !gave_up.transient => Err(error),
            _ => Ok(None),
        },
    }
}

fn wait_timed_out(ids: &[String]) -> Result<i32> {
    eprintln!("lam: timed out waiting for {}", ids.join(","));
    Ok(EXIT_TIMEOUT)
}

pub fn wait(
    ids: &[String],
    any: bool,
    name: Option<String>,
    timeout: &str,
    json: bool,
) -> Result<i32> {
    let deadline = Instant::now() + parse_duration(timeout)?;
    let c = client()?.with_deadline(deadline);
    let ids: Vec<String> = if any {
        let name = crate::name::resolve(name)?;
        let Some(ids) = retry_until(deadline, || my_open_ids(&c, &name))? else {
            return wait_timed_out(&[name]);
        };
        ids
    } else {
        ids.to_vec()
    };
    if ids.is_empty() {
        bail!("no open items to wait on");
    }
    // Snapshot versions first so a check ticked from now on counts as a change.
    let mut since = Vec::with_capacity(ids.len());
    for id in &ids {
        let Some(item) = retry_until(deadline, || c.show(id))? else {
            return wait_timed_out(&ids);
        };
        if item.is_fyi() {
            bail!("FYIs cannot wait for a decision: {id}");
        }
        since.push(item.version);
    }
    loop {
        let round = retry_until(deadline, || {
            if ids.len() == 1 {
                c.wait_once(&ids[0], Some(since[0]))
            } else {
                c.wait_any_once(&ids, Some(&since))
            }
        })?;
        let Some(round) = round else {
            return wait_timed_out(&ids);
        };
        match round {
            Wait::Closed(item) => {
                if json && ids.len() > 1 {
                    print_json(&serde_json::json!({ "first": item.id, "items": [&item] }))?;
                } else {
                    if !json {
                        eprintln!(
                            "{} first: {}",
                            if item.status == "open" {
                                "changed"
                            } else {
                                "resolved"
                            },
                            item.id
                        );
                    }
                    print_json(&item)?;
                }
                return Ok(exit_for(&item));
            }
            Wait::Pending => {}
        }
    }
}

pub enum ListOutput {
    Table,
    Json,
    Ids,
    Count,
}

pub struct ListArgs {
    pub all: bool,
    pub name: Option<String>,
    pub output: ListOutput,
}

pub fn list(a: ListArgs) -> Result<i32> {
    let mut items = client()?.list(if a.all { None } else { Some("open") })?;
    if let Some(name) = &a.name {
        let name = name.to_lowercase();
        items.retain(|item| item.name.to_lowercase() == name);
    }
    match a.output {
        ListOutput::Table => print_items(&items, false),
        ListOutput::Json => print_items(&items, true),
        ListOutput::Ids => {
            items.iter().for_each(|item| println!("{}", item.id));
            Ok(0)
        }
        ListOutput::Count => {
            println!("{}", items.len());
            Ok(0)
        }
    }
}

fn print_items(items: &[Item], json: bool) -> Result<i32> {
    if json {
        print_json(&items)?;
        return Ok(0);
    }
    for i in items {
        let src = [i.name.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(":");
        let progress = if i.checks.is_empty() {
            String::new()
        } else {
            format!(" [{}/{}]", i.checks_done(), i.checks.len())
        };
        let title = format!(
            "{}{}{progress}",
            if i.is_fyi() { "FYI · " } else { "" },
            i.title
        );
        let answer = i
            .response_choice
            .as_deref()
            .or(i.response_text.as_deref())
            .unwrap_or("");
        println!(
            "{:<6} {:<9} {:<8} {}{:<24} {:<14} {}{}",
            i.id,
            i.status_label(),
            i.priority_label(),
            if i.pending_at.is_some() {
                format!("{:<24} ", i.external_key.as_deref().unwrap_or("-"))
            } else {
                String::new()
            },
            src,
            crate::machine::label(&i.source_host),
            title,
            if answer.is_empty() {
                String::new()
            } else {
                format!(" → {answer}")
            }
        );
    }
    Ok(0)
}

pub fn pending_add(
    title: String,
    key: String,
    name: Option<String>,
    body: String,
    link: Option<String>,
    recommendation: Option<String>,
) -> Result<i32> {
    let body = match recommendation {
        Some(recommendation) => {
            validate_max_characters(
                "--recommendation",
                &recommendation,
                MAX_RECOMMENDATION_CHARACTERS,
            )?;
            let section = format!("Recommendation:\n{recommendation}");
            if body.is_empty() {
                section
            } else {
                format!("{body}\n\n{section}")
            }
        }
        None => body,
    };
    push(PushArgs {
        title,
        kind: ItemKind::Fyi,
        name,
        machine: None,
        body,
        priority: "normal".into(),
        choices: Vec::new(),
        recommendation: None,
        recommended_choice: None,
        checks: Vec::new(),
        link,
        ttl: None,
        pending: true,
        key: Some(key),
        wait: false,
    })
}

pub fn pending_list(json: bool) -> Result<i32> {
    print_items(&client()?.pending_list()?, json)
}

pub fn pending_move(_id: &str, _pending: bool) -> Result<i32> {
    bail!(PENDING_CARLOS_ONLY)
}

pub fn pending_resolve(
    id: Option<&str>,
    key: Option<&str>,
    message: Option<String>,
) -> Result<i32> {
    if let Some(key) = key {
        validate_reply(&message)?;
        let c = client()?;
        let item = c.resolve_key(key, message).map_err(|error| {
            if !error
                .downcast_ref::<ServerError>()
                .is_some_and(|error| error.status == reqwest::StatusCode::NOT_FOUND)
            {
                return error;
            }
            let mut message = format!("no open item with key {key}\n");
            match c.pending_list() {
                Ok(items) if items.is_empty() => message.push_str("no open pending items\n"),
                Ok(items) => {
                    for item in items.iter().take(5) {
                        message.push_str(&format!(
                            "{}  {}  {}\n",
                            item.id,
                            item.external_key.as_deref().unwrap_or("-"),
                            item.title
                        ));
                    }
                }
                Err(error) => {
                    message.push_str(&format!("could not list open pending items: {error}\n"))
                }
            }
            message.push_str("resolve by id: lam pending resolve ID");
            anyhow::anyhow!(message)
        })?;
        print_json(&item)?;
        Ok(0)
    } else {
        done(id.context("an id or --key is required")?, None, message)
    }
}

pub fn show(id: &str) -> Result<i32> {
    print_json(&client()?.show(id)?)?;
    Ok(0)
}

fn validate_reply(message: &Option<String>) -> Result<()> {
    if message
        .as_deref()
        .is_some_and(|text| text.len() > MAX_REPLY_BYTES)
    {
        bail!("--message must be at most {MAX_REPLY_BYTES} UTF-8 bytes");
    }
    Ok(())
}

pub fn done(id: &str, choice: Option<String>, message: Option<String>) -> Result<i32> {
    validate_reply(&message)?;
    let item = client()?.resolve(
        id,
        &Resolution {
            choice,
            text: message,
        },
    )?;
    print_json(&item)?;
    Ok(0)
}

pub fn check_add(id: &str, label: &str) -> Result<i32> {
    validate_max_characters("label", label, MAX_CHECK_CHARACTERS)?;
    print_json(&client()?.add_check(id, label)?)?;
    Ok(0)
}

pub fn check_set(id: &str, n: usize, done: bool) -> Result<i32> {
    if n == 0 {
        bail!("checks are numbered from 1");
    }
    print_json(&client()?.set_check(id, n - 1, done)?)?;
    Ok(0)
}

pub fn retract(id: &str) -> Result<i32> {
    print_json(&client()?.retract(id)?)?;
    Ok(0)
}

pub fn dismiss(id: &str) -> Result<i32> {
    print_json(&client()?.dismiss(id)?)?;
    Ok(0)
}

fn print_device(device: &DeviceSummary) {
    println!("ID: {}", device.id);
    println!("Name: {}", device.name);
    println!("Android: {}", device.android_version);
    println!("App: {}", device.app_version);
    println!("Created: {}", device.created_at);
    println!(
        "Last contact: {}",
        device.last_seen_at.as_deref().unwrap_or("never")
    );
    println!(
        "Push registered: {}",
        if device.push_registered { "yes" } else { "no" }
    );
    println!("Revoked: {}", device.revoked_at.as_deref().unwrap_or("no"));
}

fn report_pairing_cancellation(status: Result<PairingWait>) {
    match status {
        Ok(PairingWait::Claimed { device }) => {
            println!("Paired {} ({})", device.name, device.id);
        }
        Ok(PairingWait::Expired) => println!("Pairing expired."),
        Ok(PairingWait::Cancelled) => println!("Pairing cancelled."),
        Ok(PairingWait::Pending) | Err(_) => {
            println!(
                "Pairing wait stopped. Cancellation is unconfirmed. Run `lam devices` to check for a paired device."
            );
        }
    }
}

pub fn pair() -> Result<i32> {
    let cfg = Config::load()?;
    let c = Client::new(&cfg)?;
    let interrupted = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&interrupted);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))?;

    let pairing = c.create_pairing()?;
    if interrupted.load(Ordering::SeqCst) {
        report_pairing_cancellation(c.cancel_pairing(&pairing.session));
        return Ok(130);
    }
    let qr = QrCode::new(pairing.qr.as_bytes()).context("server returned an invalid QR payload")?;
    let rendered = qr.render::<unicode::Dense1x2>().quiet_zone(true).build();

    println!("Scan this code with the LAM Android app:");
    println!("{rendered}");
    println!("Server: {}", cfg.server);
    println!("Expires: {} (five minutes)", pairing.expires_at);

    loop {
        let wait_client = c.clone();
        let wait_session = pairing.session.clone();
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = send.send(wait_client.wait_pairing(&wait_session));
        });
        let status = loop {
            if interrupted.load(Ordering::SeqCst) {
                report_pairing_cancellation(c.cancel_pairing(&pairing.session));
                return Ok(130);
            }
            match receive.recv_timeout(Duration::from_millis(50)) {
                Ok(status) => break status?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("pairing wait stopped unexpectedly")
                }
            }
        };
        match status {
            PairingWait::Pending => {}
            PairingWait::Claimed { device } => {
                println!("Paired {} ({})", device.name, device.id);
                return Ok(0);
            }
            PairingWait::Expired => {
                println!("Pairing expired.");
                return Ok(1);
            }
            PairingWait::Cancelled => {
                println!("Pairing cancelled.");
                return Ok(1);
            }
        }
    }
}

pub fn devices() -> Result<i32> {
    let devices = client()?.devices()?;
    for (index, device) in devices.iter().enumerate() {
        if index > 0 {
            println!();
        }
        print_device(device);
    }
    Ok(0)
}

pub fn device_rename(id: &str, name: &str) -> Result<i32> {
    print_device(&client()?.rename_device(id, name)?);
    Ok(0)
}

pub fn device_revoke(id: &str) -> Result<i32> {
    print_device(&client()?.revoke_device(id)?);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("15").unwrap(), Duration::from_secs(15));
        assert!(parse_duration("2d").is_err());
        assert!(parse_duration("abc").is_err());
    }
}
