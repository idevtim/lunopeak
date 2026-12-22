//! Antigravity's plan limits. First from `agy usage --json`, the CLI's own
//! quota report through its own sign-in (as Copilot's go through `gh`): no
//! app needs to be open and LunoPeak never sees a Google credential. When
//! `agy` isn't installed or fails (offline, signed out, a 10 s stall), from
//! the language server the desktop app runs, if it's Antigravity's.
//! That server listens on random localhost ports and checks a CSRF token it
//! receives on its command line (`--csrf_token`), so this finds
//! `language_server*` processes, takes the token from their arguments, finds
//! their listening ports and asks `RetrieveUserQuotaSummary` /
//! `GetUserStatus`, only ever on 127.0.0.1. Never print or log that token.
//! Opt-in (`AgentSources::antigravity_limits`).
//!
//! The `agy` CLI's server needs a token that isn't on its command line, and
//! the Antigravity IDE (2.9, December 2026) no longer runs a server of its
//! own (its agent is `agy`), so limits show while the desktop app is open;
//! the last reading is kept (with a notice) after it closes, and before the
//! first one a row says to open the app.

use crate::models::{ModelLimit, ProviderUsage, UsageNotice, UsageWindow};
use crate::process_ext::NoWindow;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(2 * 60);
/// How long a reading stays on screen after the app closes.
const KEEP_STALE: Duration = Duration::from_secs(12 * 60 * 60);
const SERVICE: &str = "exa.language_server_pb.LanguageServerService";

struct Cached {
    checked: Instant,
    last_good: Option<(Instant, ProviderUsage)>,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

pub fn usage(force: bool) -> Option<ProviderUsage> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let due = force || cache.as_ref().is_none_or(|c| c.checked.elapsed() >= TTL);
    if due {
        let fresh = fetch();
        let last_good = match fresh {
            Some(p) => Some((Instant::now(), p)),
            None => cache.take().and_then(|c| c.last_good),
        };
        *cache = Some(Cached { checked: Instant::now(), last_good });
    }
    // Never read yet: a row saying where the numbers come from, so turning
    // the setting on doesn't look like it did nothing.
    let Some((at, p)) = cache.as_ref().and_then(|c| c.last_good.as_ref()) else {
        return Some(waiting());
    };
    if at.elapsed() < TTL + Duration::from_secs(5) {
        return Some(p.clone());
    }
    if at.elapsed() > KEEP_STALE {
        return None;
    }
    let mut stale = p.clone();
    clear_expired(&mut stale, chrono::Utc::now().timestamp());
    stale.notice = Some(UsageNotice {
        kind: "staleSource".into(),
        message: "Couldn't reach Antigravity, so this is the last reading".into(),
        retry_at: None,
    });
    Some(stale)
}

/// A window that has reset since the reading starts over at 0%.
fn clear_expired(p: &mut ProviderUsage, now_sec: i64) {
    let windows = [&mut p.five_hour, &mut p.weekly]
        .into_iter()
        .chain(p.model_limits.iter_mut().map(|l| &mut l.window));
    for w in windows {
        if w.used_percent.is_some() && w.resets_at.is_some_and(|t| t <= now_sec) {
            w.used_percent = Some(0.0);
            w.resets_at = None;
        }
    }
}

/// The row shown before the first reading: no meters, just how to get one.
/// Only the desktop app runs the server; the IDE (2.9+) and `agy` don't.
fn waiting() -> ProviderUsage {
    let empty = |secs: u32| UsageWindow {
        used_percent: None,
        tokens: 0,
        cost_usd: 0.0,
        message_count: 0,
        resets_at: None,
        window_seconds: secs,
        unlimited: false,
        label: None,
    };
    ProviderUsage {
        provider: crate::agents::Agent::Antigravity.id().into(),
        plan: None,
        five_hour: empty(5 * 60 * 60),
        weekly: empty(7 * 24 * 60 * 60),
        notice: Some(UsageNotice {
            kind: "staleSource".into(),
            message: "Install the agy CLI or open the Antigravity app to see its limits".into(),
            retry_at: None,
        }),
        model_limits: Vec::new(),
    }
}

/// A language server we can talk to: its token and listening ports.
struct Server {
    token: String,
    ports: Vec<u16>,
}

fn servers() -> Vec<Server> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
    let sys = System::new_with_specifics(
        RefreshKind::new().with_processes(ProcessRefreshKind::new().with_cmd(UpdateKind::Always)),
    );
    let mut out = Vec::new();
    for (pid, proc_) in sys.processes() {
        if !proc_.name().to_string_lossy().starts_with("language_server") {
            continue;
        }
        let args: Vec<String> = proc_.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect();
        // Other Codeium-based editors (Windsurf) run a `language_server` too;
        // only Antigravity's gets its token.
        if !is_antigravity(proc_.exe(), &args) {
            continue;
        }
        let Some(token) = flag(&args, "--csrf_token") else { continue };
        let ports = listening_ports(pid.as_u32());
        if !ports.is_empty() {
            out.push(Server { token, ports });
        }
    }
    out
}

/// Whether a `language_server` process is Antigravity's: it runs from an
/// Antigravity install, or was started with Antigravity's data folder.
fn is_antigravity(exe: Option<&std::path::Path>, args: &[String]) -> bool {
    let has = |s: &str| s.to_ascii_lowercase().contains("antigravity");
    exe.is_some_and(|p| has(&p.to_string_lossy())) || flag(args, "--app_data_dir").is_some_and(|d| has(&d))
}

/// `--name value` or `--name=value`.
fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == name {
            args.get(i + 1).cloned()
        } else {
            a.strip_prefix(name)?.strip_prefix('=').map(str::to_string)
        }
    })
}

/// TCP ports `pid` listens on, via `lsof` (macOS, Linux) or `netstat`
/// (Windows).
fn listening_ports(pid: u32) -> Vec<u16> {
    let mut ports: Vec<u16> = if cfg!(windows) {
        Command::new("netstat")
            .no_window()
            .args(["-ano", "-p", "TCP"])
            .output()
            .map(|o| parse_netstat(&String::from_utf8_lossy(&o.stdout), pid))
            .unwrap_or_default()
    } else {
        Command::new("lsof")
            .no_window()
            .args(["-a", "-p", &pid.to_string(), "-iTCP", "-sTCP:LISTEN", "-n", "-P", "-Fn"])
            .output()
            .map(|o| parse_lsof(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    };
    ports.sort();
    ports.dedup();
    ports
}

fn parse_lsof(out: &str) -> Vec<u16> {
    out.lines()
        .filter_map(|l| l.strip_prefix('n'))
        .filter(|a| a.starts_with("127.0.0.1:") || a.starts_with("[::1]:") || a.starts_with("localhost:"))
        .filter_map(|a| a.rsplit(':').next()?.parse().ok())
        .collect()
}

fn parse_netstat(out: &str, pid: u32) -> Vec<u16> {
    out.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            let [_, local, _, state, owner] = cols[..] else { return None };
            (state == "LISTENING" && owner == pid.to_string() && local.starts_with("127.0.0.1:"))
                .then(|| local.rsplit(':').next()?.parse().ok())
                .flatten()
        })
        .collect()
}

fn call(client: &reqwest::blocking::Client, server: &Server, port: u16, method: &str) -> Option<Value> {
    for scheme in ["https", "http"] {
        let url = format!("{scheme}://127.0.0.1:{port}/{SERVICE}/{method}");
        let resp = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Connect-Protocol-Version", "1")
            .header("X-Codeium-Csrf-Token", &server.token)
            .body("{}")
            .send();
        if let Ok(r) = resp {
            if r.status().is_success() {
                return r.json().ok();
            }
        }
    }
    None
}

fn fetch() -> Option<ProviderUsage> {
    from_cli().or_else(from_server)
}

/// `agy usage --json`, given 10 seconds (it asks Google, so it can stall
/// offline).
fn from_cli() -> Option<ProviderUsage> {
    let out = crate::process_ext::output_within(
        Command::new("agy").args(["usage", "--json"]),
        Duration::from_secs(10),
    )?;
    parse_cli(&String::from_utf8_lossy(&out))
}

/// `agy usage --json`'s groups are the language server's quota summary in
/// snake_case; rename the fields and reuse `parse_summary`.
pub fn parse_cli(raw: &str) -> Option<ProviderUsage> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let groups: Vec<Value> = v
        .pointer("/command/data/groups")?
        .as_array()?
        .iter()
        .map(|g| {
            let buckets: Vec<Value> = g
                .get("buckets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|b| {
                    json!({
                        "window": b.get("window"),
                        "remainingFraction": b.get("remaining_fraction"),
                        "resetTime": b.get("reset_time"),
                    })
                })
                .collect();
            json!({ "displayName": g.get("name"), "buckets": buckets })
        })
        .collect();
    parse_summary(&json!({ "response": { "groups": groups } }), None)
}

fn from_server() -> Option<ProviderUsage> {
    // The server's certificate is self-signed; only ever used for 127.0.0.1.
    let client = reqwest::blocking::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .ok()?;
    for server in servers() {
        for &port in &server.ports {
            let Some(summary) = call(&client, &server, port, "RetrieveUserQuotaSummary") else { continue };
            let status = call(&client, &server, port, "GetUserStatus");
            let plan = status
                .as_ref()
                .and_then(|s| s.pointer("/userStatus/planStatus/planInfo/planName"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(p) = parse_summary(&summary, plan) {
                return Some(p);
            }
        }
    }
    None
}

fn window_seconds(window: &str) -> u32 {
    match window {
        "weekly" | "week" => 7 * 24 * 60 * 60,
        "daily" | "day" => 24 * 60 * 60,
        "monthly" | "month" => 30 * 24 * 60 * 60,
        w if w.contains('5') => 5 * 60 * 60,
        _ => 7 * 24 * 60 * 60,
    }
}

fn window_word(window: &str) -> &'static str {
    match window_seconds(window) {
        s if s <= 5 * 60 * 60 => "This session",
        s if s <= 24 * 60 * 60 => "Today",
        s if s <= 7 * 24 * 60 * 60 => "This week",
        _ => "This month",
    }
}

/// Every bucket of every quota group, as labelled windows: the first two
/// fill the card's two slots, the rest follow as extra meters.
pub fn parse_summary(summary: &Value, plan: Option<String>) -> Option<ProviderUsage> {
    let groups = summary.pointer("/response/groups").and_then(Value::as_array)?;
    let mut windows: Vec<(String, UsageWindow)> = Vec::new();
    for g in groups {
        let group = g.get("displayName").and_then(Value::as_str).unwrap_or("All models");
        for b in g.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let window = b.get("window").and_then(Value::as_str).unwrap_or("weekly");
            let left = b.get("remainingFraction").and_then(Value::as_f64).unwrap_or(1.0);
            let resets_at = b
                .get("resetTime")
                .and_then(Value::as_str)
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.timestamp());
            windows.push((
                group.to_string(),
                UsageWindow {
                    used_percent: Some(((1.0 - left) * 100.0).clamp(0.0, 100.0)),
                    tokens: 0,
                    cost_usd: 0.0,
                    message_count: 0,
                    resets_at,
                    window_seconds: window_seconds(window),
                    unlimited: false,
                    label: Some(format!("{} · {group}", window_word(window))),
                },
            ));
        }
    }
    if windows.is_empty() {
        return None;
    }
    // Shortest window first, so a 5-hour bucket lands in the first slot.
    windows.sort_by_key(|(_, w)| w.window_seconds);
    let mut it = windows.into_iter();
    let (_, first) = it.next()?;
    let second = it.next().map(|(_, w)| w).unwrap_or(UsageWindow {
        used_percent: None,
        tokens: 0,
        cost_usd: 0.0,
        message_count: 0,
        resets_at: None,
        window_seconds: 7 * 24 * 60 * 60,
        unlimited: false,
        label: None,
    });
    let model_limits = it
        .map(|(group, window)| ModelLimit { model: group, window, is_active: false })
        .collect();
    Some(ProviderUsage {
        provider: crate::agents::Agent::Antigravity.id().into(),
        plan,
        five_hour: first,
        weekly: second,
        notice: None,
        model_limits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_become_labelled_windows() {
        // From a real IDE language server, plus a Gemini group.
        let summary: Value = serde_json::from_str(r#"{"response":{"groups":[
          {"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-weekly","window":"weekly","remainingFraction":1,"resetTime":"2026-12-09T00:38:56Z"}]},
          {"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.75,"resetTime":"2026-12-02T03:00:00Z"},
                                                    {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.9}]}]}}"#).unwrap();
        let p = parse_summary(&summary, Some("Pro".into())).unwrap();
        assert_eq!(p.provider, "antigravity");
        assert_eq!(p.five_hour.label.as_deref(), Some("This session · Gemini Models"));
        assert_eq!(p.five_hour.used_percent, Some(25.0));
        assert_eq!(p.weekly.label.as_deref(), Some("This week · Claude and GPT models"));
        assert_eq!(p.weekly.used_percent, Some(0.0));
        assert_eq!(p.model_limits.len(), 1);
        assert!((p.model_limits[0].window.used_percent.unwrap() - 10.0).abs() < 1e-9);
        assert!(parse_summary(&serde_json::json!({"response":{"groups":[]}}), None).is_none());
    }

    #[test]
    fn reads_agy_usage() {
        // `agy usage --json`, trimmed from a real run (agy, 2026-12-02).
        let raw = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t91%",
          "command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit.","groups":[
            {"name":"Gemini Models","description":"Models within this group: Gemini 4 Hydrogen","buckets":[
              {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly",
               "remaining_fraction":0.905348002910614,"reset_time":"2026-12-08T22:19:31Z"}]}]}}}"#;
        let p = parse_cli(raw).unwrap();
        assert_eq!(p.provider, "antigravity");
        assert_eq!(p.five_hour.label.as_deref(), Some("This week · Gemini Models"));
        assert!((p.five_hour.used_percent.unwrap() - 9.4652).abs() < 1e-3);
        assert_eq!(p.five_hour.resets_at, Some(1_796_768_371));
        let mut stale = p.clone();
        clear_expired(&mut stale, 1_796_768_370);
        assert_eq!(stale.five_hour.used_percent, p.five_hour.used_percent);
        clear_expired(&mut stale, 1_796_768_371);
        assert_eq!((stale.five_hour.used_percent, stale.five_hour.resets_at), (Some(0.0), None));
        assert!(parse_cli(r#"{"status":"ERROR"}"#).is_none());
        assert!(parse_cli("not json").is_none());
    }

    #[test]
    fn only_antigravitys_language_server() {
        use std::path::Path;
        let args = |dir: &str| -> Vec<String> {
            ["language_server_macos_arm", "--csrf_token", "t", &format!("--app_data_dir={dir}")].map(String::from).to_vec()
        };
        let agy = Path::new("/Applications/Antigravity.app/Contents/Resources/bin/language_server");
        let windsurf = Path::new("/Applications/Windsurf.app/Contents/Resources/app/extensions/windsurf/bin/language_server_macos_arm");
        assert!(is_antigravity(Some(agy), &args("antigravity")));
        // Moved or renamed install, still Antigravity's data folder.
        assert!(is_antigravity(Some(Path::new("/opt/x/language_server")), &args("antigravity")));
        assert!(!is_antigravity(Some(windsurf), &args("windsurf")));
        assert!(!is_antigravity(None, &args("codeium")));
    }

    #[test]
    fn finds_tokens_and_ports() {
        let args: Vec<String> = ["ls", "--csrf_token", "abc", "--app_data_dir=antigravity"].map(String::from).to_vec();
        assert_eq!(flag(&args, "--csrf_token").as_deref(), Some("abc"));
        assert_eq!(flag(&args, "--app_data_dir").as_deref(), Some("antigravity"));
        assert_eq!(parse_lsof("p84105\nf12\nn127.0.0.1:56069\nf13\nn127.0.0.1:56070\nn*:9\n"), [56069, 56070]);
        let netstat = "  TCP    127.0.0.1:56069        0.0.0.0:0              LISTENING       4242\n  TCP    127.0.0.1:1        0.0.0.0:0              LISTENING       7\n";
        assert_eq!(parse_netstat(netstat, 4242), [56069]);
    }

    /// `cargo test -p lunopeak-core antigravity_quota_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn antigravity_quota_live() {
        println!("{:#?}", fetch());
    }
}
