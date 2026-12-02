//! GitHub Copilot session history, from `~/.copilot/session-state/<id>/`
//! (`COPILOT_HOME` moves `~/.copilot`). The Copilot CLI, the GitHub Copilot
//! desktop app and VS Code's agent host all write there: `workspace.yaml`
//! names the session's folder and client, `events.jsonl` is its event log.
//!
//! Cost is what GitHub billed, not a list-price estimate: every model call
//! writes a `session.usage_record` with `copilotUsage.totalNanoAiu`, and
//! 1e9 nano-AIU is one AI credit, $0.01 (usage-based billing, 2026-06-01).
//! Sessions without per-call records (older CLIs) fall back to the
//! per-model totals of `session.shutdown`, written on a clean exit.

use crate::models::{Session, SlotSpend, TokenUsage, SPEND_SLOT_MS};
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// USD per AI credit.
const USD_PER_CREDIT: f64 = 0.01;
const NANO_PER_CREDIT: f64 = 1e9;

/// `~/.copilot`, or `$COPILOT_HOME`.
pub fn home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("COPILOT_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    dirs::home_dir().map(|h| h.join(".copilot"))
}

pub fn session_state_dir() -> Option<PathBuf> {
    home().map(|h| h.join("session-state"))
}

/// A session's event log. Copilot CLI 1.0+ writes `<id>/events.jsonl`;
/// earlier versions wrote a single `<id>.jsonl` beside the folders.
pub fn event_logs(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(dir) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // `.session-operation-locks`, `pending-session:draft:…`
        if name.starts_with('.') || name.starts_with("pending-") {
            continue;
        }
        let log = if path.is_dir() {
            path.join("events.jsonl")
        } else if name.ends_with(".jsonl") {
            path
        } else {
            continue;
        };
        if let Ok(mtime) = log.metadata().and_then(|m| m.modified()) {
            out.push((log, mtime));
        }
    }
    out
}

/// The flat `key: value` lines of a session's `workspace.yaml`.
pub fn workspace_yaml(dir: &Path) -> HashMap<String, String> {
    let Ok(raw) = std::fs::read_to_string(dir.join("workspace.yaml")) else {
        return HashMap::new();
    };
    raw.lines()
        .filter(|l| !l.starts_with([' ', '\t', '-', '#']))
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            (k.trim().to_string(), v.to_string())
        })
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// Sessions Copilot runs for its own housekeeping (the desktop app's canvas
/// probe and plugin manager), which aren't the user's work.
pub fn is_internal(meta: &HashMap<String, String>, cwd: Option<&str>) -> bool {
    let client = meta.get("client_name").map(String::as_str).unwrap_or("");
    if client.contains("plugin-management") {
        return true;
    }
    match cwd {
        Some("/") => true,
        Some(c) => c.contains("/.copilot/canvas-catalog-probe") || c.contains("\\.copilot\\canvas-catalog-probe"),
        None => false,
    }
}

/// The desktop app's general chats run in `~/.copilot/chats/<date>/<slug>`,
/// a scratch folder rather than a project.
pub fn is_scratch_chat(cwd: &str) -> bool {
    cwd.contains("/.copilot/chats/") || cwd.contains("\\.copilot\\chats\\")
}

#[derive(Default, Clone)]
pub struct Cache {
    entries: Arc<Mutex<HashMap<PathBuf, CacheEntry>>>,
}

struct CacheEntry {
    stamp: (SystemTime, u64),
    /// `None` for logs that aren't a session worth listing.
    session: Option<Session>,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn scan_all(cache: &Cache) -> Result<Vec<Session>> {
    let Some(root) = session_state_dir().filter(|r| r.is_dir()) else {
        return Ok(Vec::new());
    };
    let logs = event_logs(&root);
    let mut entries = cache.entries.lock().unwrap();
    let live: HashSet<&PathBuf> = logs.iter().map(|(p, _)| p).collect();
    entries.retain(|p, _| live.contains(p));

    let mut out = Vec::new();
    for (path, mtime) in &logs {
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        let stamp = (*mtime, size);
        let fresh = entries.get(path).is_some_and(|e| e.stamp == stamp);
        if !fresh {
            let session = parse_session(path);
            entries.insert(path.clone(), CacheEntry { stamp, session });
        }
        if let Some(s) = entries.get(path).and_then(|e| e.session.clone()) {
            out.push(s);
        }
    }
    Ok(out)
}

/// One model's share of a clean shutdown's totals.
#[derive(Default)]
struct ModelTotals {
    usage: TokenUsage,
    nano_aiu: u64,
}

pub fn parse_session(log: &Path) -> Option<Session> {
    let dir = log.parent()?;
    let is_folder = log.file_name().is_some_and(|n| n == "events.jsonl");
    let meta = if is_folder { workspace_yaml(dir) } else { HashMap::new() };

    let reader = BufReader::new(File::open(log).ok()?);
    let mut id: Option<String> = meta.get("id").cloned();
    let mut cwd: Option<String> = meta.get("cwd").cloned();
    let mut model: Option<String> = None;
    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;
    let mut first_prompt: Option<String> = None;
    let mut messages = 0u32;
    let mut user_messages = 0u32;

    let mut usage = TokenUsage::default();
    let mut nano_total: u64 = 0;
    let mut spend: Vec<(i64, f64)> = Vec::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut shutdown: Option<(i64, Vec<ModelTotals>)> = None;

    let mut tool_uses: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_errors = 0u32;
    let mut tool_errors_by_name: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut tool_sequences: BTreeMap<String, u32> = BTreeMap::new();
    let mut last_tool: Option<String> = None;
    let mut files_edited: BTreeMap<String, u32> = BTreeMap::new();
    let mut bash_commands: BTreeMap<String, u32> = BTreeMap::new();

    for line in reader.lines().map_while(std::result::Result::ok) {
        let Ok(ev) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ts = ev.get("timestamp").and_then(Value::as_str).and_then(parse_ts);
        if let Some(t) = ts {
            start_ts = Some(start_ts.map_or(t, |s| s.min(t)));
            end_ts = Some(end_ts.map_or(t, |e| e.max(t)));
        }
        let data = ev.get("data").unwrap_or(&Value::Null);
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "session.start" => {
                if id.is_none() {
                    id = str_at(data, "sessionId");
                }
                if cwd.is_none() {
                    cwd = data.get("context").and_then(|c| str_at(c, "cwd"));
                }
                if let Some(t) = data.get("startTime").and_then(Value::as_str).and_then(parse_ts) {
                    start_ts = Some(start_ts.map_or(t, |s| s.min(t)));
                }
            }
            "session.model_change" => {
                if let Some(m) = str_at(data, "newModel") {
                    model = Some(m);
                }
            }
            "user.message" => {
                user_messages += 1;
                messages += 1;
                if first_prompt.is_none() {
                    first_prompt = str_at(data, "content").map(|c| c.trim().to_string());
                }
            }
            "assistant.message" => {
                messages += 1;
                if model.is_none() {
                    model = str_at(data, "model");
                }
            }
            "tool.execution_start" => {
                let Some(raw) = str_at(data, "toolName") else { continue };
                let tool = super::tool_names::canonical(&raw);
                if let Some(call) = str_at(data, "toolCallId") {
                    tool_names.insert(call, tool.clone());
                }
                *tool_uses.entry(tool.clone()).or_insert(0) += 1;
                if let Some(prev) = last_tool.replace(tool.clone()) {
                    *tool_sequences.entry(format!("{prev}→{tool}")).or_insert(0) += 1;
                }
                let args = data.get("arguments");
                match tool.as_str() {
                    "Edit" | "Write" => {
                        if let Some(p) = args.and_then(path_arg) {
                            *files_edited.entry(p).or_insert(0) += 1;
                        }
                    }
                    "Bash" => {
                        if let Some(first) = args
                            .and_then(|a| str_at(a, "command"))
                            .and_then(|c| c.split_whitespace().next().map(str::to_string))
                        {
                            *bash_commands.entry(first).or_insert(0) += 1;
                        }
                    }
                    _ => {}
                }
            }
            "tool.execution_complete" if failed(data) => {
                tool_errors += 1;
                if let Some(name) = str_at(data, "toolCallId").and_then(|c| tool_names.get(&c).cloned()) {
                    *tool_errors_by_name.entry(name).or_insert(0) += 1;
                }
            }
            "session.usage_record" => {
                let Some(u) = data.get("usage") else { continue };
                let accounting = u.get("accounting");
                // A fork replays its parent's records; bill them to the parent.
                let source = accounting.and_then(|a| str_at(a, "sourceSessionId"));
                if let (Some(src), Some(me)) = (source.as_deref(), id.as_deref()) {
                    if src != me {
                        continue;
                    }
                }
                let call = accounting
                    .and_then(|a| str_at(a, "usageId"))
                    .or_else(|| str_at(data, "apiCallId"));
                if let Some(call) = call {
                    if !seen_calls.insert(call) {
                        continue;
                    }
                }
                add_tokens(&mut usage, u);
                if model.is_none() {
                    model = str_at(u, "model");
                }
                let nano = u
                    .get("copilotUsage")
                    .and_then(|c| c.get("totalNanoAiu"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                nano_total += nano;
                if let Some(t) = ts {
                    spend.push((t, nano_to_usd(nano)));
                }
            }
            "session.shutdown" => {
                let totals = data
                    .get("modelMetrics")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.values()
                            .map(|v| {
                                let mut t = ModelTotals::default();
                                if let Some(u) = v.get("usage") {
                                    add_tokens(&mut t.usage, u);
                                }
                                t.nano_aiu = v.get("totalNanoAiu").and_then(Value::as_u64).unwrap_or(0);
                                t
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if model.is_none() {
                    model = str_at(data, "currentModel");
                }
                shutdown = ts.map(|t| (t, totals));
            }
            _ => {}
        }
    }

    if user_messages == 0 || is_internal(&meta, cwd.as_deref()) {
        return None;
    }
    // No per-call records (a CLI from before they were persisted): use the
    // clean-exit totals, all billed when the session ended.
    if seen_calls.is_empty() && nano_total == 0 {
        if let Some((t, totals)) = shutdown {
            for m in totals {
                usage.input += m.usage.input;
                usage.output += m.usage.output;
                usage.cache_read += m.usage.cache_read;
                usage.cache_creation += m.usage.cache_creation;
                nano_total += m.nano_aiu;
            }
            spend.push((t, nano_to_usd(nano_total)));
        }
    }

    let id = id.or_else(|| {
        let stem = if is_folder { dir.file_name() } else { log.file_stem() };
        stem.map(|s| s.to_string_lossy().into_owned())
    })?;
    let mut cost_by_day: BTreeMap<chrono::NaiveDate, f64> = BTreeMap::new();
    let mut cost_by_slot = SlotSpend::new();
    for (t, usd) in spend.into_iter().filter(|(_, usd)| *usd > 0.0) {
        *cost_by_slot.entry(t.div_euclid(SPEND_SLOT_MS) * SPEND_SLOT_MS).or_insert(0.0) += usd;
        if let Some(day) = DateTime::<Utc>::from_timestamp_millis(t).map(|d| d.with_timezone(&Local).date_naive()) {
            *cost_by_day.entry(day).or_insert(0.0) += usd;
        }
    }
    let project_path = cwd.filter(|c| !is_scratch_chat(c));
    let project_name = match &project_path {
        Some(p) => Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()),
        None => Some("Copilot chats".to_string()),
    };

    Some(Session {
        host: None,
        agent: crate::agents::Agent::Copilot.id().to_string(),
        id,
        project_path,
        project_name,
        branch: None,
        model,
        start_ts: start_ts.unwrap_or(0),
        end_ts: end_ts.unwrap_or(0),
        message_count: messages,
        first_prompt,
        usage,
        cost_usd: nano_to_usd(nano_total),
        cost_by_day,
        cost_by_slot,
        subagent_count: 0,
        subagent_cost_usd: 0.0,
        cost_by_branch: Default::default(),
        tool_uses,
        tool_errors,
        tool_errors_by_name,
        tool_sequences,
        files_edited,
        bash_commands,
    })
}

/// A session's events for Session replay and Transcripts.
pub fn detail(id: &str) -> Option<crate::models::SessionDetail> {
    if !super::tool_names::safe_id(id) {
        return None;
    }
    let root = session_state_dir()?;
    let log = [root.join(id).join("events.jsonl"), root.join(format!("{id}.jsonl"))]
        .into_iter()
        .find(|p| p.is_file())?;
    let session = parse_session(&log)?;
    Some(super::tool_names::detail(session, read_events(&log)))
}

pub fn read_events(log: &Path) -> Vec<crate::models::SessionEvent> {
    use crate::models::SessionEvent;
    use super::tool_names::{args_object, canonical, clip, summarize};
    let Ok(f) = File::open(log) else { return Vec::new() };
    let mut out = Vec::new();
    // Copilot runs tool calls in parallel and logs each result when it
    // finishes, so results can arrive out of order. Replay pairs a result
    // with the oldest unanswered call, so emit results in call order:
    // `open` holds unanswered call ids, `done` early results by call id.
    let mut open: std::collections::VecDeque<String> = Default::default();
    let mut done: HashMap<String, SessionEvent> = HashMap::new();
    // Emit answered calls from the front; with `all`, unanswered ones get an
    // empty result so later results still line up.
    let flush = |out: &mut Vec<SessionEvent>,
                 open: &mut std::collections::VecDeque<String>,
                 done: &mut HashMap<String, SessionEvent>,
                 all: bool| {
        while let Some(id) = open.front() {
            match done.remove(id) {
                Some(r) => out.push(r),
                None if all => out.push(SessionEvent {
                    ts: out.last().map_or(0, |e| e.ts),
                    kind: "tool_result".into(),
                    text: None,
                    tool_name: None,
                    tool_summary: None,
                    tool_result: None,
                    is_error: false,
                }),
                None => break,
            }
            open.pop_front();
        }
    };
    for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        let ts = ev.get("timestamp").and_then(Value::as_str).and_then(parse_ts).unwrap_or(0);
        let data = ev.get("data").unwrap_or(&Value::Null);
        let event = |kind: &str| SessionEvent {
            ts,
            kind: kind.into(),
            text: None,
            tool_name: None,
            tool_summary: None,
            tool_result: None,
            is_error: false,
        };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "user.message" => {
                if let Some(t) = str_at(data, "content") {
                    flush(&mut out, &mut open, &mut done, true);
                    out.push(SessionEvent { text: Some(t), ..event("user") });
                }
            }
            "assistant.message" => {
                if let Some(t) = str_at(data, "content").filter(|t| !t.trim().is_empty()) {
                    flush(&mut out, &mut open, &mut done, true);
                    out.push(SessionEvent { text: Some(t), ..event("assistant") });
                }
            }
            "tool.execution_start" => {
                let raw = str_at(data, "toolName").unwrap_or_default();
                let tool = canonical(&raw);
                let summary = summarize(&tool, &args_object(data.get("arguments")));
                if let Some(id) = str_at(data, "toolCallId") {
                    open.push_back(id);
                }
                out.push(SessionEvent { tool_name: Some(tool), tool_summary: Some(summary), ..event("tool_use") });
            }
            "tool.execution_complete" => {
                let result = data
                    .get("result")
                    .map(|r| match r {
                        Value::String(s) => s.clone(),
                        Value::Object(o) => o
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| r.to_string()),
                        other => other.to_string(),
                    })
                    .map(|r| clip(&r, 2000));
                let ev = SessionEvent {
                    tool_result: result,
                    is_error: failed(data),
                    ..event("tool_result")
                };
                match str_at(data, "toolCallId").filter(|id| open.contains(id)) {
                    Some(id) => {
                        done.insert(id, ev);
                        flush(&mut out, &mut open, &mut done, false);
                    }
                    None => out.push(ev),
                }
            }
            _ => {}
        }
    }
    flush(&mut out, &mut open, &mut done, true);
    out
}

/// Fold one usage block into `usage`. Copilot's `inputTokens` includes the
/// cache reads and writes, so the uncached part is what's left over.
fn add_tokens(usage: &mut TokenUsage, u: &Value) {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (input, read, write) = (n("inputTokens"), n("cacheReadTokens"), n("cacheWriteTokens"));
    usage.input += input.saturating_sub(read + write);
    usage.cache_read += read;
    usage.cache_creation += write;
    usage.output += n("outputTokens");
}

fn nano_to_usd(nano: u64) -> f64 {
    nano as f64 / NANO_PER_CREDIT * USD_PER_CREDIT
}

/// A tool call that failed: Copilot says `success: false` when the tool
/// couldn't run, but a shell command that exits non-zero still has
/// `success: true`, with the code in `shellExecution.exitCode`.
fn failed(data: &Value) -> bool {
    data.get("success").and_then(Value::as_bool) == Some(false)
        || data.pointer("/shellExecution/exitCode").and_then(Value::as_i64).is_some_and(|c| c != 0)
}

fn str_at(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn path_arg(args: &Value) -> Option<String> {
    ["path", "file_path", "filePath"].iter().find_map(|k| str_at(args, k))
}

pub fn parse_ts(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKSPACE: &str = "id: a56755bc\ncwd: /work/site\nclient_name: github/autopilot\nname: Greeting\n";

    /// Trimmed from a real desktop-app session (CLI 1.0.115).
    const EVENTS: &str = concat!(
        r#"{"type":"session.start","data":{"sessionId":"a56755bc","startTime":"2026-12-01T21:36:14.706Z","context":{"cwd":"/work/site"}},"timestamp":"2026-12-01T21:36:14.731Z"}"#, "\n",
        r#"{"type":"session.model_change","data":{"newModel":"claude-sonnet-5.5"},"timestamp":"2026-12-01T21:36:40.214Z"}"#, "\n",
        r#"{"type":"user.message","data":{"content":"Hello!"},"timestamp":"2026-12-01T21:36:40.526Z"}"#, "\n",
        r#"{"type":"tool.execution_start","data":{"toolCallId":"t1","toolName":"bash","arguments":{"command":"npm test"}},"timestamp":"2026-12-01T21:36:40.600Z"}"#, "\n",
        r#"{"type":"tool.execution_complete","data":{"toolCallId":"t1","success":false},"timestamp":"2026-12-01T21:36:40.700Z"}"#, "\n",
        r#"{"type":"session.usage_record","data":{"usage":{"accounting":{"sourceSessionId":"a56755bc","sequence":1,"usageId":"msg_1"},"model":"claude-sonnet-5.5","copilotUsage":{"totalNanoAiu":16838550000},"inputTokens":67299,"outputTokens":14,"cacheReadTokens":0,"cacheWriteTokens":67295,"reasoningTokens":0}},"timestamp":"2026-12-01T21:36:40.564Z"}"#, "\n",
        r#"{"type":"session.usage_record","data":{"usage":{"accounting":{"sourceSessionId":"a56755bc","sequence":1,"usageId":"msg_1"},"copilotUsage":{"totalNanoAiu":16838550000},"inputTokens":67299}},"timestamp":"2026-12-01T21:36:40.565Z"}"#, "\n",
        r#"{"type":"assistant.message","data":{"model":"claude-sonnet-5.5","content":"Hi!"},"timestamp":"2026-12-01T21:36:41.472Z"}"#, "\n",
        r#"{"type":"session.usage_checkpoint","data":{"totalNanoAiu":16838550000,"totalPremiumRequests":1},"timestamp":"2026-12-01T21:36:41.500Z"}"#, "\n",
    );

    fn write_session(root: &Path, id: &str, workspace: &str, events: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.yaml"), workspace).unwrap();
        std::fs::write(dir.join("events.jsonl"), events).unwrap();
        dir.join("events.jsonl")
    }

    #[test]
    fn bills_each_call_once_in_credits() {
        let root = tempfile::tempdir().unwrap();
        let s = parse_session(&write_session(root.path(), "a56755bc", WORKSPACE, EVENTS)).unwrap();
        assert_eq!(s.agent, "copilot");
        assert_eq!(s.id, "a56755bc");
        assert_eq!(s.project_name.as_deref(), Some("site"));
        assert_eq!(s.model.as_deref(), Some("claude-sonnet-5.5"));
        // 16.83855 credits, the repeated usageId not counted again.
        assert!((s.cost_usd - 0.1683855).abs() < 1e-9, "{}", s.cost_usd);
        assert!((s.cost_by_day.values().sum::<f64>() - s.cost_usd).abs() < 1e-12);
        // inputTokens includes the cache write.
        assert_eq!((s.usage.input, s.usage.cache_creation, s.usage.output), (4, 67_295, 14));
        assert_eq!(s.message_count, 2);
        assert_eq!(s.first_prompt.as_deref(), Some("Hello!"));
        assert_eq!(s.tool_uses.get("Bash"), Some(&1));
        assert_eq!(s.tool_errors_by_name.get("Bash"), Some(&1));
        assert_eq!(s.bash_commands.get("npm"), Some(&1));
    }

    #[test]
    fn forked_records_stay_with_their_source() {
        let root = tempfile::tempdir().unwrap();
        let ws = WORKSPACE.replace("a56755bc", "fork1");
        let ev = EVENTS.replace(r#""sessionId":"a56755bc""#, r#""sessionId":"fork1""#);
        let s = parse_session(&write_session(root.path(), "fork1", &ws, &ev)).unwrap();
        assert_eq!(s.cost_usd, 0.0);
    }

    #[test]
    fn falls_back_to_shutdown_totals() {
        let root = tempfile::tempdir().unwrap();
        let ev = concat!(
            r#"{"type":"user.message","data":{"content":"hi"},"timestamp":"2026-08-01T10:00:00Z"}"#, "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"gpt-6-sol","modelMetrics":{"gpt-6-sol":{"usage":{"inputTokens":1000,"outputTokens":50,"cacheReadTokens":600,"cacheWriteTokens":0},"totalNanoAiu":2000000000}}},"timestamp":"2026-08-01T10:05:00Z"}"#, "\n",
        );
        let s = parse_session(&write_session(root.path(), "old", "cwd: /work/api\n", ev)).unwrap();
        assert!((s.cost_usd - 0.02).abs() < 1e-12);
        assert_eq!((s.usage.input, s.usage.cache_read), (400, 600));
        assert_eq!(s.model.as_deref(), Some("gpt-6-sol"));
    }

    #[test]
    fn skips_housekeeping_and_empty_sessions() {
        let root = tempfile::tempdir().unwrap();
        let probe = WORKSPACE.replace("/work/site", "/Users/me/.copilot/canvas-catalog-probe");
        assert!(parse_session(&write_session(root.path(), "p", &probe, EVENTS)).is_none());
        let plugins = "cwd: /\nclient_name: github-copilot-app-plugin-management\n";
        assert!(parse_session(&write_session(root.path(), "q", plugins, EVENTS)).is_none());
        let start_only = EVENTS.lines().next().unwrap();
        assert!(parse_session(&write_session(root.path(), "r", WORKSPACE, start_only)).is_none());
    }

    #[test]
    fn scratch_chats_group_together() {
        let root = tempfile::tempdir().unwrap();
        let ws = WORKSPACE.replace("/work/site", "/Users/me/.copilot/chats/2026-12-01/upgraded-pancake");
        let s = parse_session(&write_session(root.path(), "c", &ws, EVENTS)).unwrap();
        assert_eq!(s.project_path, None);
        assert_eq!(s.project_name.as_deref(), Some("Copilot chats"));
    }

    /// `cargo test -p lunopeak-core copilot_live -- --ignored --nocapture`
    #[test]
    fn parallel_results_follow_their_calls() {
        // Shaped like real CLI runs (2026-12-02): bash started before grep,
        // grep finished first, one call never finished, and the command
        // exited 1, which Copilot logs as `success: true` plus the exit code.
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.jsonl");
        std::fs::write(&log, concat!(
            r#"{"type":"tool.execution_start","data":{"toolCallId":"a","toolName":"view","arguments":{"path":"/r/package.json"}},"timestamp":"2026-12-02T13:50:00Z"}"#, "\n",
            r#"{"type":"tool.execution_start","data":{"toolCallId":"b","toolName":"bash","arguments":{"command":"npm test"}},"timestamp":"2026-12-02T13:50:00Z"}"#, "\n",
            r#"{"type":"tool.execution_start","data":{"toolCallId":"c","toolName":"grep","arguments":{"pattern":"add"}},"timestamp":"2026-12-02T13:50:00Z"}"#, "\n",
            r#"{"type":"tool.execution_start","data":{"toolCallId":"d","toolName":"view","arguments":{"path":"/r/x"}},"timestamp":"2026-12-02T13:50:00Z"}"#, "\n",
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"a","success":true,"result":{"content":"pkg"}},"timestamp":"2026-12-02T13:50:01Z"}"#, "\n",
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"c","success":true,"result":{"content":"test.js:1"}},"timestamp":"2026-12-02T13:50:01Z"}"#, "\n",
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"b","success":true,"shellExecution":{"exitCode":1},"result":{"content":"fail"}},"timestamp":"2026-12-02T13:50:02Z"}"#, "\n",
            r#"{"type":"assistant.message","data":{"content":"Done."},"timestamp":"2026-12-02T13:50:03Z"}"#, "\n",
        )).unwrap();
        let ev = read_events(&log);
        let row = |e: &crate::models::SessionEvent| {
            (e.kind.clone(), e.tool_name.clone().or(e.tool_result.clone()).unwrap_or_default(), e.is_error)
        };
        let rows: Vec<_> = ev.iter().map(row).collect();
        let s = |k: &str, v: &str, err: bool| (k.to_string(), v.to_string(), err);
        assert_eq!(rows, [
            s("tool_use", "Read", false), s("tool_use", "Bash", false), s("tool_use", "Grep", false), s("tool_use", "Read", false),
            s("tool_result", "pkg", false), s("tool_result", "fail", true), s("tool_result", "test.js:1", false),
            s("tool_result", "", false),
            s("assistant", "", false),
        ]);
        assert_eq!(ev[1].tool_summary.as_deref(), Some("npm test"));
    }

    #[test]
    #[ignore]
    fn copilot_live() {
        for s in scan_all(&Cache::new()).unwrap() {
            println!(
                "{} {:?} {:?} ${:.4} in={} out={} read={} write={} msgs={} tools={:?}",
                s.id, s.project_name, s.model, s.cost_usd, s.usage.input, s.usage.output,
                s.usage.cache_read, s.usage.cache_creation, s.message_count, s.tool_uses
            );
        }
    }

    #[test]
    fn lists_both_log_layouts_and_skips_drafts() {
        let root = tempfile::tempdir().unwrap();
        write_session(root.path(), "a", WORKSPACE, EVENTS);
        std::fs::write(root.path().join("legacy.jsonl"), EVENTS).unwrap();
        std::fs::create_dir_all(root.path().join("pending-session:draft:x")).unwrap();
        std::fs::create_dir_all(root.path().join(".session-operation-locks")).unwrap();
        let mut names: Vec<_> = event_logs(root.path())
            .into_iter()
            .map(|(p, _)| p.strip_prefix(root.path()).unwrap().to_path_buf())
            .collect();
        names.sort();
        assert_eq!(names, [PathBuf::from("a/events.jsonl"), PathBuf::from("legacy.jsonl")]);
    }
}
