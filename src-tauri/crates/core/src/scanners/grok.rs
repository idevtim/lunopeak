//! Grok Build terminal agent sessions (`grok`, also installed as `agent`).
//! Since the 2026-11-30 rename it runs Cursor's agent harness, `agent-host`,
//! which keeps everything under `~/.grok/agent-host/` (`$GROK_HOME` moves
//! `~/.grok`):
//!
//! - `sessions/<id>/usage.json`: per-turn token totals, split by model, with
//!   each turn's end time. Grok's `inputTokens` include the cache reads.
//! - `sessions/<id>/meta.json`: workspace folders, title, created/updated.
//! - `projects/<slug>/agent-transcripts/<id>/<id>.jsonl`: Cursor-style
//!   `{role, message: {content: [...]}}` lines, with no timestamps.
//!
//! No cost is recorded, so turns are priced with `pricing::xai_cost_of`.
//! (The desktop app formerly called Cursor is the `cursor` agent.)

use crate::models::{Session, SlotSpend, TokenUsage, SPEND_SLOT_MS};
use crate::pricing;
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// `~/.grok`, or `$GROK_HOME`.
pub fn home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("GROK_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    dirs::home_dir().map(|h| h.join(".grok"))
}

pub fn agent_host_dir() -> Option<PathBuf> {
    home().map(|h| h.join("agent-host"))
}

/// Session id → its transcript, from `projects/*/agent-transcripts/<id>/`.
pub fn transcripts(agent_host: &Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    let Ok(projects) = std::fs::read_dir(agent_host.join("projects")) else {
        return out;
    };
    for project in projects.flatten() {
        let Ok(runs) = std::fs::read_dir(project.path().join("agent-transcripts")) else {
            continue;
        };
        for run in runs.flatten() {
            let id = run.file_name().to_string_lossy().into_owned();
            let file = run.path().join(format!("{id}.jsonl"));
            if file.is_file() {
                out.insert(id, file);
            }
        }
    }
    out
}

/// Prompt text with the harness's `<timestamp>` / `<user_query>` wrapping
/// removed.
pub fn clean_prompt(text: &str) -> String {
    let mut t = text.trim();
    if t.starts_with("<timestamp>") {
        if let Some(end) = t.find("</timestamp>") {
            t = t[end + "</timestamp>".len()..].trim_start();
        }
    }
    if let Some(inner) = t.strip_prefix("<user_query>") {
        t = inner.strip_suffix("</user_query>").unwrap_or(inner);
    }
    t.trim().to_string()
}

#[derive(Default, Clone)]
pub struct Cache {
    entries: Arc<Mutex<HashMap<String, CacheEntry>>>,
}

struct CacheEntry {
    stamp: Vec<Option<SystemTime>>,
    session: Option<Session>,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

pub fn scan_all(cache: &Cache) -> Result<Vec<Session>> {
    let Some(root) = agent_host_dir().filter(|r| r.is_dir()) else {
        return Ok(Vec::new());
    };
    let Ok(dirs) = std::fs::read_dir(root.join("sessions")) else {
        return Ok(Vec::new());
    };
    let transcripts = transcripts(&root);
    let mut entries = cache.entries.lock().unwrap();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
        let id = dir.file_name().to_string_lossy().into_owned();
        let path = dir.path();
        let transcript = transcripts.get(&id);
        let stamp = vec![
            mtime(&path.join("usage.json")),
            mtime(&path.join("meta.json")),
            transcript.and_then(|t| mtime(t)),
        ];
        if entries.get(&id).is_none_or(|e| e.stamp != stamp) {
            let session = parse_session(&id, &path, transcript.map(PathBuf::as_path));
            entries.insert(id.clone(), CacheEntry { stamp, session });
        }
        if let Some(s) = entries.get(&id).and_then(|e| e.session.clone()) {
            out.push(s);
        }
        seen.insert(id);
    }
    entries.retain(|id, _| seen.contains(id));
    Ok(out)
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Tokens in one usage block. `inputTokens` include the cache reads.
fn tokens(u: &Value) -> (TokenUsage, u64) {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let read = n("cachedReadTokens");
    let usage = TokenUsage {
        input: n("inputTokens").saturating_sub(read),
        output: n("outputTokens"),
        cache_read: read,
        cache_creation: n("cacheCreationTokens"),
        cache_creation_1h: 0,
    };
    (usage, n("modelCalls"))
}

pub fn parse_session(id: &str, dir: &Path, transcript: Option<&Path>) -> Option<Session> {
    let meta = read_json(&dir.join("meta.json")).unwrap_or(Value::Null);
    let usage_doc = read_json(&dir.join("usage.json")).unwrap_or(Value::Null);
    let ms = |k: &str| meta.get(k).and_then(Value::as_i64);

    let mut usage = TokenUsage::default();
    let mut cost = 0.0;
    let mut cost_by_day: BTreeMap<chrono::NaiveDate, f64> = BTreeMap::new();
    let mut cost_by_slot = SlotSpend::new();
    let mut last_turn_ts = None;
    for turn in usage_doc.get("turns").and_then(Value::as_array).into_iter().flatten() {
        let ts = turn
            .get("endedAt")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis());
        // Price per model: a turn can switch models mid-way.
        let by_model = turn.get("modelUsage").and_then(Value::as_object);
        let parts: Vec<(String, Value)> = match by_model {
            Some(m) if !m.is_empty() => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => {
                let model = turn.get("primaryModelId").and_then(Value::as_str).unwrap_or("grok-4.7");
                vec![(model.to_string(), turn.clone())]
            }
        };
        let mut turn_cost = 0.0;
        for (model, u) in parts {
            let (t, calls) = tokens(&u);
            turn_cost += pricing::xai_cost_of(&model, &t, calls);
            usage.input += t.input;
            usage.output += t.output;
            usage.cache_read += t.cache_read;
            usage.cache_creation += t.cache_creation;
        }
        cost += turn_cost;
        if let Some(t) = ts.or(ms("updatedAtMs")) {
            last_turn_ts = Some(last_turn_ts.map_or(t, |l: i64| l.max(t)));
            if turn_cost > 0.0 {
                *cost_by_slot.entry(t.div_euclid(SPEND_SLOT_MS) * SPEND_SLOT_MS).or_insert(0.0) += turn_cost;
                if let Some(day) = DateTime::<Utc>::from_timestamp_millis(t).map(|d| d.with_timezone(&Local).date_naive()) {
                    *cost_by_day.entry(day).or_insert(0.0) += turn_cost;
                }
            }
        }
    }

    let mut messages = 0u32;
    let mut first_prompt = None;
    let mut tool_uses: BTreeMap<String, u32> = BTreeMap::new();
    let mut files_edited: BTreeMap<String, u32> = BTreeMap::new();
    let mut bash_commands: BTreeMap<String, u32> = BTreeMap::new();
    if let Some(file) = transcript.and_then(|t| std::fs::File::open(t).ok()) {
        for line in BufReader::new(file).lines().map_while(std::result::Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let role = v.get("role").and_then(Value::as_str).unwrap_or("");
            let content = v.pointer("/message/content").and_then(Value::as_array);
            match role {
                "user" => {
                    messages += 1;
                    if first_prompt.is_none() {
                        first_prompt = content
                            .into_iter()
                            .flatten()
                            .find_map(|b| b.get("text").and_then(Value::as_str))
                            .map(clean_prompt)
                            .filter(|p| !p.is_empty());
                    }
                }
                "assistant" => {
                    messages += 1;
                    for block in content.into_iter().flatten() {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                            if let Some(name) = block.get("name").and_then(Value::as_str) {
                                let tool = super::tool_names::canonical(name);
                                // `Shell {command}`, `StrReplace` / `Write {path}`.
                                let args = block.get("input").or_else(|| block.get("arguments"));
                                let arg = |keys: &[&str]| {
                                    keys.iter().find_map(|k| args?.get(*k)?.as_str().map(str::to_string))
                                };
                                match tool.as_str() {
                                    "Edit" | "Write" => {
                                        if let Some(p) = arg(&["path", "file_path"]) {
                                            *files_edited.entry(p).or_insert(0) += 1;
                                        }
                                    }
                                    "Bash" => {
                                        if let Some(first) = arg(&["command"])
                                            .and_then(|c| c.split_whitespace().next().map(str::to_string))
                                        {
                                            *bash_commands.entry(first).or_insert(0) += 1;
                                        }
                                    }
                                    _ => {}
                                }
                                *tool_uses.entry(tool).or_insert(0) += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if messages == 0 && usage_doc.get("turns").is_none() {
        return None;
    }

    let cwd = meta
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_string);
    let model = usage_doc
        .pointer("/session/primaryModelId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            std::fs::read_to_string(dir.join("grok-session-model"))
                .ok()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
        });
    let start_ts = ms("createdAtMs").or(last_turn_ts).unwrap_or(0);
    let end_ts = ms("updatedAtMs").into_iter().chain(last_turn_ts).max().unwrap_or(start_ts);

    Some(Session {
        host: None,
        agent: crate::agents::Agent::Grok.id().to_string(),
        id: id.to_string(),
        project_name: cwd
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        project_path: cwd,
        branch: None,
        model,
        start_ts,
        end_ts,
        message_count: messages,
        first_prompt,
        usage,
        cost_usd: cost,
        cost_by_day,
        cost_by_slot,
        subagent_count: 0,
        subagent_cost_usd: 0.0,
        cost_by_branch: Default::default(),
        tool_uses,
        tool_errors: 0,
        tool_errors_by_name: Default::default(),
        tool_sequences: Default::default(),
        files_edited,
        bash_commands,
    })
}

/// A session's events for Session replay and Transcripts. The transcript
/// has no timestamps, so events are spread evenly over the session.
pub fn detail(id: &str) -> Option<crate::models::SessionDetail> {
    if !super::tool_names::safe_id(id) {
        return None;
    }
    let root = agent_host_dir()?;
    let dir = root.join("sessions").join(id);
    let transcript = transcripts(&root).remove(id);
    let session = parse_session(id, &dir, transcript.as_deref())?;
    let events = transcript
        .map(|t| read_events(&t, session.start_ts, session.end_ts))
        .unwrap_or_default();
    Some(super::tool_names::detail(session, events))
}

pub fn read_events(transcript: &Path, start: i64, end: i64) -> Vec<crate::models::SessionEvent> {
    use super::tool_names::{args_object, canonical, clip, summarize};
    use crate::models::SessionEvent;
    let Ok(f) = std::fs::File::open(transcript) else { return Vec::new() };
    let mut out: Vec<SessionEvent> = Vec::new();
    for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let role = v.get("role").and_then(Value::as_str).unwrap_or("");
        let blocks = v.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
        for b in blocks {
            let empty = |kind: &str| SessionEvent {
                ts: 0,
                kind: kind.into(),
                text: None,
                tool_name: None,
                tool_summary: None,
                tool_result: None,
                is_error: false,
            };
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    let raw = b.get("text").and_then(Value::as_str).unwrap_or("");
                    let text = if role == "user" { clean_prompt(raw) } else { raw.trim().to_string() };
                    if !text.is_empty() {
                        let kind = if role == "user" { "user" } else { "assistant" };
                        out.push(SessionEvent { text: Some(text), ..empty(kind) });
                    }
                }
                "tool_use" | "tool_call" => {
                    let tool = canonical(b.get("name").and_then(Value::as_str).unwrap_or(""));
                    let args = args_object(b.get("input").or_else(|| b.get("arguments")));
                    let summary = summarize(&tool, &args);
                    out.push(SessionEvent { tool_name: Some(tool), tool_summary: Some(summary), ..empty("tool_use") });
                }
                "tool_result" => {
                    let body = match b.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Array(parts)) => parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    out.push(SessionEvent {
                        tool_result: Some(clip(&body, 2000)),
                        is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                        ..empty("tool_result")
                    });
                }
                _ => {}
            }
        }
    }
    // First event at the start, last at the end, the rest evenly between.
    let gaps = (out.len() as i64 - 1).max(1);
    let span = (end - start).max(0);
    for (i, e) in out.iter_mut().enumerate() {
        e.ts = start + span * i as i64 / gaps;
    }
    out
}

// ── Plan usage ───────────────────────────────────────────────────────

/// The Grok Build plan's usage pool, which the desktop app and the CLI
/// share, from `grok usage --json` (the CLI's own sign-in, as Copilot's
/// comes through `gh`).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanUsage {
    pub plan: Option<String>,
    pub used_percent: Option<f64>,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

/// `grok usage --json`, cached for two minutes (the card and the menu bar
/// both poll). `None` when `grok` isn't installed or signed in.
pub fn plan_usage() -> Option<PlanUsage> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, Option<PlanUsage>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, hit)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(120) {
            return hit.clone();
        }
    }
    let fresh = crate::process_ext::output_within(
        std::process::Command::new("grok").args(["usage", "--json"]),
        Duration::from_secs(10),
    )
    .and_then(|out| parse_plan_usage(&String::from_utf8_lossy(&out)));
    *cache = Some((Instant::now(), fresh.clone()));
    fresh
}

pub fn parse_plan_usage(raw: &str) -> Option<PlanUsage> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.get("status").and_then(Value::as_str) != Some("ok") {
        return None;
    }
    let used_percent = v.get("usedPercent").and_then(Value::as_f64);
    let resets_at = v
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp());
    let plan = v.get("plan").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string);
    (used_percent.is_some() || plan.is_some()).then_some(PlanUsage { plan, used_percent, resets_at })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From a real session (agent-host 2.0.6).
    const USAGE: &str = r#"{"sessionId":"9aeffe68","updatedAt":"2026-12-01T22:22:12.322731+00:00",
      "session":{"inputTokens":48581,"outputTokens":47,"cachedReadTokens":2560,"primaryModelId":"grok-4.7"},
      "turns":[{"turnNumber":1,"endedAt":"2026-12-01T22:22:12.322731+00:00","inputTokens":48581,"outputTokens":47,
        "cachedReadTokens":2560,"cacheCreationTokens":0,"reasoningTokens":37,"modelCalls":1,"primaryModelId":"grok-4.7",
        "modelUsage":{"grok-4.7":{"inputTokens":48581,"outputTokens":47,"cachedReadTokens":2560,"cacheCreationTokens":0,"reasoningTokens":37,"modelCalls":1}}}]}"#;
    const META: &str = r#"{"schemaVersion":1,"sessionId":"9aeffe68","createdAtMs":1796163727954,"updatedAtMs":1796163732641,"title":"User greeting","workspacePaths":["/work/listergenius-site"]}"#;
    const TRANSCRIPT: &str = concat!(
        r#"{"role":"user","message":{"content":[{"type":"text","text":"<timestamp>Tuesday, Dec 1, 2026, 5:22 PM (UTC-5)</timestamp>\n<user_query>\nHello!\n</user_query>"}]}}"#, "\n",
        r#"{"role":"assistant","message":{"content":[{"type":"text","text":"Hello. What would you like to work on?"}]}}"#, "\n",
    );

    #[test]
    fn prices_each_turn_from_usage_json() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("9aeffe68");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("usage.json"), USAGE).unwrap();
        std::fs::write(dir.join("meta.json"), META).unwrap();
        let t = root.path().join("t.jsonl");
        std::fs::write(&t, TRANSCRIPT).unwrap();

        let s = parse_session("9aeffe68", &dir, Some(&t)).unwrap();
        assert_eq!(s.agent, "grok");
        assert_eq!(s.project_name.as_deref(), Some("listergenius-site"));
        assert_eq!(s.model.as_deref(), Some("grok-4.7"));
        assert_eq!((s.usage.input, s.usage.cache_read, s.usage.output), (46_021, 2_560, 47));
        assert!((s.cost_usd - 0.093604).abs() < 1e-9, "{}", s.cost_usd);
        assert!((s.cost_by_slot.values().sum::<f64>() - s.cost_usd).abs() < 1e-12);
        assert_eq!(s.message_count, 2);
        assert_eq!(s.first_prompt.as_deref(), Some("Hello!"));
        assert_eq!(s.start_ts, 1796163727954);
    }

    #[test]
    fn counts_commands_and_edited_files() {
        // Tool calls as a real agent-host 2.0.6 session wrote them.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("9aeffe68");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("usage.json"), USAGE).unwrap();
        std::fs::write(dir.join("meta.json"), META).unwrap();
        let t = root.path().join("t.jsonl");
        std::fs::write(&t, concat!(
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":{"command":"git status","description":"x"}},"#,
            r#"{"type":"tool_use","name":"Shell","input":{"command":"npm test"}},"#,
            r#"{"type":"tool_use","name":"StrReplace","input":{"path":"/w/test.js","old_string":"a","new_string":"b"}},"#,
            r#"{"type":"tool_use","name":"Read","input":{"path":"/w/README.md"}}]}}"#, "\n",
        )).unwrap();
        let s = parse_session("9aeffe68", &dir, Some(&t)).unwrap();
        assert_eq!(s.bash_commands.get("git"), Some(&1));
        assert_eq!(s.bash_commands.get("npm"), Some(&1));
        assert_eq!(s.files_edited.get("/w/test.js"), Some(&1));
        assert_eq!(s.files_edited.len(), 1);
        assert_eq!(s.tool_uses.get("Bash"), Some(&2));
    }

    #[test]
    fn reads_grok_usage() {
        // `grok usage --json`, 2026-12-02.
        let raw = r#"{"status":"ok","plan":"Free","period":null,"usedPercent":34.0,
          "resetsAt":"2026-12-21T05:23:11Z","payAsYouGo":{"mode":"disabled"},"partialFailure":null}"#;
        assert_eq!(
            parse_plan_usage(raw),
            Some(PlanUsage { plan: Some("Free".into()), used_percent: Some(34.0), resets_at: Some(1_797_830_591) })
        );
        assert_eq!(parse_plan_usage(r#"{"status":"error","message":"not signed in"}"#), None);
        assert_eq!(parse_plan_usage("nope"), None);
    }

    #[test]
    fn finds_transcripts_by_session_id() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("projects/Users-me-site/agent-transcripts/abc");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("abc.jsonl"), TRANSCRIPT).unwrap();
        assert_eq!(transcripts(root.path()).get("abc"), Some(&run.join("abc.jsonl")));
    }

    /// `cargo test -p lunopeak-core grok_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn grok_live() {
        for s in scan_all(&Cache::new()).unwrap() {
            println!(
                "{} {:?} {:?} ${:.6} in={} read={} out={} msgs={} tools={:?} prompt={:?}",
                s.id, s.project_name, s.model, s.cost_usd, s.usage.input, s.usage.cache_read,
                s.usage.output, s.message_count, s.tool_uses, s.first_prompt
            );
        }
    }
}
