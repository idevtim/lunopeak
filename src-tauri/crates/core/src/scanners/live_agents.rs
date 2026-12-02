//! Live activity and context fill for the agents whose logs have a reader in
//! their own scanner (Copilot, Grok Build CLI, Antigravity). Each recent
//! session's events (`read_events`) become the same `LiveEvent` /
//! `SessionLiveState` / `LiveContext` rows the Claude and Codex scanners make,
//! so the Live view, the dashboard and the tray treat them alike.
//!
//! A session counts as live when its log changed in the last 10 minutes, or
//! when a running process of that agent claims it: Copilot's session folder
//! names the pid holding it (`inuse.<pid>.lock`), the others are paired by
//! working folder, newest session first.

use super::{antigravity, copilot, grok};
use crate::agents::Agent;
use crate::models::{ActiveProcess, LiveActivity, LiveContext, LiveEvent, SessionEvent, SessionLiveState};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Logs touched within this count as live.
const LIVE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Older logs can't belong to a session a process still has open.
const CONTEXT_WINDOW_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_FEED: usize = 100;

/// One session's recent state, whatever the agent.
#[derive(Clone)]
struct Recent {
    id: String,
    cwd: Option<String>,
    name: Option<String>,
    model: Option<String>,
    events: Vec<SessionEvent>,
    modified: SystemTime,
    /// Tokens in the window as of the latest model call, and the window.
    used_tokens: Option<u64>,
    window_tokens: Option<u64>,
    /// The process that has it open, when the agent records one.
    pid: Option<u32>,
    busy: Option<bool>,
}

/// Parsed sessions by (agent, log), reused while the log's mtime and size
/// are unchanged: the Live view polls every few seconds and these logs grow
/// to megabytes.
type Stamp = Vec<(Option<SystemTime>, u64)>;
static MEMO: std::sync::Mutex<Option<HashMap<(Agent, PathBuf), (Stamp, Option<Recent>)>>> =
    std::sync::Mutex::new(None);

fn stamp(files: &[PathBuf]) -> Stamp {
    files
        .iter()
        .map(|f| {
            let m = f.metadata().ok();
            (m.as_ref().and_then(|m| m.modified().ok()), m.map_or(0, |m| m.len()))
        })
        .collect()
}

/// `build` for `key`, or the copy made when `files` last looked like this.
fn memo(agent: Agent, key: &Path, files: &[PathBuf], build: impl FnOnce() -> Option<Recent>) -> Option<Recent> {
    let st = stamp(files);
    let k = (agent, key.to_path_buf());
    if let Some((seen, r)) = MEMO.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(&k) {
        if *seen == st {
            return r.clone();
        }
    }
    let r = build();
    MEMO.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(k, (st, r.clone()));
    r
}

fn modified(p: &Path) -> Option<SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

fn since(age: Duration) -> SystemTime {
    SystemTime::now().checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH)
}

// ── Copilot ────────────────────────────────────────────────────────────

fn copilot_recent(max_age: Duration) -> Vec<Recent> {
    let Some(root) = copilot::session_state_dir() else { return Vec::new() };
    let cutoff = since(max_age);
    let db = copilot::home().map(|h| h.join("data.db")).filter(|p| p.is_file());
    let conn = db.as_ref().and_then(|p| super::live_cursor::open_readonly(p).ok());
    let windows = conn.as_ref().map(copilot_model_windows).unwrap_or_default();
    let mut out = Vec::new();
    for (log, mtime) in copilot::event_logs(&root) {
        if mtime < cutoff {
            continue;
        }
        let dir = log.parent().unwrap_or(&root).to_path_buf();
        let parsed = memo(Agent::Copilot, &log, &[log.clone(), dir.join("workspace.yaml")], || {
            let session = copilot::parse_session(&log)?;
            let (used, model, busy) = copilot_tail(&log);
            Some(Recent {
                id: session.id.clone(),
                cwd: session.project_path.clone(),
                name: copilot::workspace_yaml(&dir).remove("name"),
                model: model.or(session.model.clone()),
                events: copilot::read_events(&log),
                modified: mtime,
                used_tokens: used,
                window_tokens: None,
                pid: None,
                busy,
            })
        });
        let Some(mut r) = parsed else { continue };
        // The desktop app keeps the session's real limit; the CLI doesn't.
        let row: Option<(Option<String>, Option<i64>, Option<i64>)> = conn.as_ref().and_then(|c| {
            c.query_row(
                "SELECT title, context_current_tokens, context_input_token_limit FROM sessions WHERE id = ?1",
                [&r.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()
        });
        let (title, db_used, db_limit) = row.unwrap_or((None, None, None));
        r.window_tokens = db_limit
            .map(|l| l as u64)
            .or_else(|| r.model.as_deref().and_then(|m| windows.get(m).copied()));
        r.name = title.or(r.name);
        r.used_tokens = r.used_tokens.or(db_used.map(|u| u as u64));
        r.modified = mtime;
        // The holder changes without the log changing.
        r.pid = copilot_pid(&dir);
        out.push(r);
    }
    out
}

/// The latest call's prompt size, its model, and whether a turn is open.
fn copilot_tail(log: &Path) -> (Option<u64>, Option<String>, Option<bool>) {
    let Ok(text) = std::fs::read_to_string(log) else { return (None, None, None) };
    let (mut used, mut model, mut open) = (None, None, None);
    for line in text.lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else { continue };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "session.usage_record" => {
                if let Some(u) = ev.pointer("/data/usage") {
                    used = u.get("inputTokens").and_then(Value::as_u64).or(used);
                    model = u.get("model").and_then(Value::as_str).map(str::to_string).or(model);
                }
            }
            "assistant.turn_start" => open = Some(true),
            "assistant.turn_end" | "session.shutdown" | "abort" => open = Some(false),
            _ => {}
        }
    }
    (used, model, open)
}

/// `inuse.<pid>.lock` in a session folder names the process holding it.
fn copilot_pid(dir: &Path) -> Option<u32> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.strip_prefix("inuse.")?.strip_suffix(".lock")?.parse().ok()
    })
}

/// Model id → prompt limit, from the desktop app's cached model list.
fn copilot_model_windows(conn: &rusqlite::Connection) -> HashMap<String, u64> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM app_state WHERE key = 'copilot-available-models-v2'", [], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    let Some(v) = raw.and_then(|r| serde_json::from_str::<Value>(&r).ok()) else { return HashMap::new() };
    v.get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let limits = m.pointer("/capabilities/limits")?;
            let n = limits.get("max_prompt_tokens").or(limits.get("max_context_window_tokens"))?.as_u64()?;
            Some((id, n))
        })
        .collect()
}

// ── Grok Build CLI ─────────────────────────────────────────────────────

fn grok_recent(max_age: Duration) -> Vec<Recent> {
    let Some(root) = grok::agent_host_dir() else { return Vec::new() };
    let Ok(dirs) = std::fs::read_dir(root.join("sessions")) else { return Vec::new() };
    let cutoff = since(max_age);
    let transcripts = grok::transcripts(&root);
    let windows = grok_model_windows(&root);
    let mut out = Vec::new();
    for dir in dirs.flatten() {
        let path = dir.path();
        let id = dir.file_name().to_string_lossy().into_owned();
        let transcript = transcripts.get(&id);
        let mtime = [path.join("usage.json"), path.join("grok-last-active-at"), path.join("meta.json")]
            .iter()
            .filter_map(|p| modified(p))
            .chain(transcript.and_then(|t| modified(t)))
            .max();
        let Some(mtime) = mtime.filter(|m| *m >= cutoff) else { continue };
        let mut files = vec![path.join("usage.json"), path.join("meta.json")];
        files.extend(transcript.cloned());
        let parsed = memo(Agent::Grok, &path, &files, || {
            let session = grok::parse_session(&id, &path, transcript.map(PathBuf::as_path))?;
            let events = transcript
                .map(|t| grok::read_events(t, session.start_ts, session.end_ts))
                .unwrap_or_default();
            let meta: Value = std::fs::read(path.join("meta.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
            Some(Recent {
                id: id.clone(),
                cwd: session.project_path.clone(),
                name: meta.get("title").and_then(Value::as_str).map(str::to_string),
                window_tokens: session.model.as_deref().and_then(|m| windows.get(m).copied()),
                used_tokens: grok_last_prompt(&path),
                model: session.model,
                events,
                modified: mtime,
                pid: None,
                busy: None,
            })
        });
        if let Some(mut r) = parsed {
            r.modified = mtime;
            out.push(r);
        }
    }
    out
}

/// The last turn's average prompt per model call: a lower bound on the
/// window's fill, since prompts grow over an agentic turn.
fn grok_last_prompt(dir: &Path) -> Option<u64> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("usage.json")).ok()?).ok()?;
    let turn = v.get("turns")?.as_array()?.last()?;
    let input = turn.get("inputTokens")?.as_u64()?;
    let calls = turn.get("modelCalls").and_then(Value::as_u64).unwrap_or(1).max(1);
    Some(input / calls)
}

/// Model → context limit, from agent-host's model cache.
fn grok_model_windows(root: &Path) -> HashMap<String, u64> {
    let Some(v) = std::fs::read(root.join("models_cache.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return HashMap::new();
    };
    let models: Vec<&Value> = match v.get("models") {
        Some(Value::Object(o)) => o.values().collect(),
        Some(Value::Array(a)) => a.iter().collect(),
        _ => Vec::new(),
    };
    models
        .into_iter()
        .filter_map(|m| {
            let name = m.get("serverModelName").or(m.get("name"))?.as_str()?.to_string();
            Some((name, m.get("contextTokenLimit")?.as_u64()?))
        })
        .collect()
}

// ── Antigravity ────────────────────────────────────────────────────────

fn antigravity_recent(max_age: Duration) -> Vec<Recent> {
    let roots = antigravity::roots();
    let cutoff = since(max_age);
    let mut workspaces: Option<HashMap<String, Vec<String>>> = None;
    let mut out = Vec::new();
    for (id, logs) in antigravity::log_dirs(&roots) {
        let Some(mtime) = antigravity::step_files(&logs).iter().filter_map(|f| modified(f)).max() else { continue };
        if mtime < cutoff {
            continue;
        }
        let files = antigravity::step_files(&logs);
        let parsed = memo(Agent::Antigravity, &logs, &files, || {
            let ws = workspaces.get_or_insert_with(|| antigravity::workspaces(&roots));
            let session =
                antigravity::parse_conversation(&id, &logs, ws.get(&id).map(Vec::as_slice).unwrap_or(&[]))?;
            // Fill as of the latest model step.
            let used = antigravity::read_steps(&logs).iter().rev().find_map(|s| {
                let u = antigravity::step_usage(s)?;
                Some(u.input + u.cache_read)
            });
            Some(Recent {
                id: id.clone(),
                cwd: session.project_path.clone(),
                name: None,
                window_tokens: session.model.as_deref().map(antigravity_window),
                model: session.model,
                events: antigravity::read_events(&logs),
                used_tokens: used,
                modified: mtime,
                pid: None,
                busy: None,
            })
        });
        if let Some(mut r) = parsed {
            r.modified = mtime;
            out.push(r);
        }
    }
    out
}

/// Antigravity doesn't record the window; these are the models' published ones.
fn antigravity_window(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();
    if m.contains("claude") {
        200_000
    } else if m.contains("gpt-oss") {
        131_072
    } else {
        1_048_576
    }
}

// ── Shared ─────────────────────────────────────────────────────────────

fn recent(agent: Agent, max_age: Duration) -> Vec<Recent> {
    match agent {
        Agent::Copilot => copilot_recent(max_age),
        Agent::Grok => grok_recent(max_age),
        Agent::Antigravity => antigravity_recent(max_age),
        Agent::Claude | Agent::Codex | Agent::Cursor => Vec::new(),
    }
}

/// Tool-use feed and per-session state for one of the agents above.
pub fn collect(agent: Agent, limit: usize) -> LiveActivity {
    let mut feed = Vec::new();
    let mut sessions = Vec::new();
    for r in recent(agent, LIVE_WINDOW) {
        let mut last: Option<(i64, String, String)> = None;
        for e in &r.events {
            match e.kind.as_str() {
                "tool_use" => {
                    let tool = e.tool_name.clone().unwrap_or_default();
                    let summary = e.tool_summary.clone().unwrap_or_default();
                    feed.push(LiveEvent {
                        host: None,
                        ts: e.ts,
                        session_id: r.id.clone(),
                        cwd: r.cwd.clone(),
                        tool: tool.clone(),
                        summary: summary.clone(),
                        agent: agent.id().into(),
                        subagent_id: None,
                        subagent: None,
                    });
                    last = Some((e.ts, tool, summary));
                }
                // A reply with no tool call still says the session moved.
                "assistant" | "user" => {
                    let text = e.text.as_deref().unwrap_or("").lines().next().unwrap_or("").to_string();
                    if last.as_ref().is_none_or(|(ts, _, _)| e.ts >= *ts) {
                        let tool = if e.kind == "user" { "User" } else { "Chat" };
                        last = Some((e.ts, tool.into(), super::tool_names::clip(&text, 120)));
                    }
                }
                _ => {}
            }
        }
        let last_ts = r.events.iter().map(|e| e.ts).max().unwrap_or(0);
        sessions.push(SessionLiveState {
            host: None,
            session_id: r.id,
            cwd: r.cwd,
            last_ts,
            last_tool: last.as_ref().map(|l| l.1.clone()),
            last_summary: last.map(|l| l.2),
            todos: Vec::new(),
            agent: agent.id().into(),
            subagents: Vec::new(),
        });
    }
    feed.sort_by_key(|e| std::cmp::Reverse(e.ts));
    feed.truncate(limit.min(MAX_FEED));
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_ts));
    LiveActivity { feed, sessions }
}

/// Context fill for each session a running process of `agent` holds, plus
/// any touched in the live window.
pub fn contexts(agent: Agent, procs: &[ActiveProcess]) -> Vec<LiveContext> {
    let mine: Vec<&ActiveProcess> = procs
        .iter()
        .filter(|p| crate::feeds::process_agent(p) == Some(agent))
        .collect();
    let mut sessions = recent(agent, CONTEXT_WINDOW_AGE);
    sessions.sort_by_key(|r| std::cmp::Reverse(r.modified));
    let live_cutoff = since(LIVE_WINDOW);
    let mut claimed: HashSet<u32> = HashSet::new();
    let mut out = Vec::new();
    for r in sessions {
        let pid = match r.pid {
            Some(pid) => mine.iter().any(|p| p.pid == pid).then_some(pid),
            // Newest session in a folder takes that folder's process.
            None => mine
                .iter()
                .find(|p| !claimed.contains(&p.pid) && p.cwd.is_some() && p.cwd == r.cwd)
                .map(|p| p.pid),
        };
        if pid.is_none() && r.modified < live_cutoff {
            continue;
        }
        if let Some(p) = pid {
            claimed.insert(p);
        }
        let used_percent = match (r.used_tokens, r.window_tokens) {
            (Some(u), Some(w)) if w > 0 => Some((u as f64 / w as f64 * 100.0).min(100.0)),
            _ => None,
        };
        out.push(LiveContext {
            host: None,
            agent: agent.id().into(),
            session_id: r.id,
            pid,
            name: r.name,
            cwd: r.cwd,
            model: r.model,
            used_tokens: r.used_tokens,
            window_tokens: r.window_tokens,
            used_percent,
            status: r.busy.map(|b| if b { "busy" } else { "idle" }.to_string()),
            last_ts: r.events.iter().map(|e| e.ts).max().unwrap_or(0),
            subagents_running: 0,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test -p lunopeak-core live_agents_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_agents_live() {
        let procs = crate::scanners::processes::scan();
        for agent in [Agent::Copilot, Agent::Grok, Agent::Antigravity] {
            let a = collect(agent, 20);
            println!("== {agent}: {} feed, {} sessions", a.feed.len(), a.sessions.len());
            for s in &a.sessions {
                println!("   session {} {:?} last={:?} {:?}", s.session_id, s.cwd, s.last_tool, s.last_summary);
            }
            for c in contexts(agent, &procs) {
                println!("   ctx {} pid={:?} {:?} used={:?}/{:?} {:?}%", c.session_id, c.pid, c.model, c.used_tokens, c.window_tokens, c.used_percent.map(|p| p.round()));
            }
        }
    }
}
