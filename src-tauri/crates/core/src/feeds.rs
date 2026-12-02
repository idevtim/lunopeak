//! The merged, cross-provider feeds: activity, context fill and running agent
//! processes behind the Live view, and the session history behind Costs. The
//! app's IPC commands and the node both call these, so an agent added here
//! (and to the exhaustive matches below) shows up in both places.

use crate::agents::Agent;
use crate::models::{
    ActiveProcess, AgentSources, LiveActivity, LiveContext, LiveEvent, Session, SessionLiveState,
};
use crate::scanners;

/// Which providers to read (the on/off half of `AgentSources`), and which
/// project folders' session history to leave out (`Settings::exclude_dirs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    pub claude: bool,
    pub codex: bool,
    pub cursor: bool,
    pub copilot: bool,
    pub grok: bool,
    pub antigravity: bool,
    /// Sessions whose project is inside one of these are skipped.
    pub exclude: Option<std::sync::Arc<[std::path::PathBuf]>>,
}

impl Sources {
    pub const ALL: Sources = Sources {
        claude: true,
        codex: true,
        cursor: true,
        copilot: true,
        grok: true,
        antigravity: true,
        exclude: None,
    };

    /// These sources, leaving out sessions inside `dirs`.
    pub fn excluding(mut self, dirs: &[String]) -> Self {
        // A blank entry would match every path, so it's ignored.
        let dirs: Vec<std::path::PathBuf> =
            dirs.iter().filter(|d| !d.trim().is_empty()).map(std::path::PathBuf::from).collect();
        self.exclude = (!dirs.is_empty()).then(|| dirs.into());
        self
    }

    /// Whether a session in `project` is left out.
    pub fn excludes(&self, project: Option<&str>) -> bool {
        let (Some(dirs), Some(p)) = (self.exclude.as_deref(), project) else { return false };
        let p = std::path::Path::new(p);
        dirs.iter().any(|d| p.starts_with(d))
    }

    pub fn on(&self, agent: Agent) -> bool {
        match agent {
            Agent::Claude => self.claude,
            Agent::Codex => self.codex,
            Agent::Cursor => self.cursor,
            Agent::Copilot => self.copilot,
            Agent::Grok => self.grok,
            Agent::Antigravity => self.antigravity,
        }
    }

    pub fn any(&self) -> bool {
        Agent::ALL.into_iter().any(|a| self.on(a))
    }

    /// The enabled agents, in `Agent::ALL` order.
    pub fn enabled(&self) -> impl Iterator<Item = Agent> + '_ {
        Agent::ALL.into_iter().filter(move |a| self.on(*a))
    }
}

impl From<&AgentSources> for Sources {
    fn from(a: &AgentSources) -> Self {
        Sources {
            claude: a.claude_code,
            codex: a.codex,
            cursor: a.cursor,
            copilot: a.copilot,
            grok: a.grok,
            antigravity: a.antigravity,
            exclude: None,
        }
    }
}

/// The enabled agents plus the excluded project folders.
impl From<&crate::models::Settings> for Sources {
    fn from(s: &crate::models::Settings) -> Self {
        Sources::from(&s.agents).excluding(&s.exclude_dirs)
    }
}

/// Tool-use feed (newest first, at most `limit`) plus per-session state from
/// every enabled provider.
pub fn live_activity(src: &Sources, limit: usize) -> LiveActivity {
    let mut feed: Vec<LiveEvent> = Vec::new();
    let mut sessions: Vec<SessionLiveState> = Vec::new();
    for agent in src.enabled() {
        let mut a = match agent {
            Agent::Claude => scanners::live::collect(limit),
            Agent::Codex => scanners::live_codex::collect(limit),
            Agent::Cursor => scanners::live_cursor::collect(limit),
            Agent::Copilot | Agent::Grok | Agent::Antigravity => scanners::live_agents::collect(agent, limit),
        };
        feed.append(&mut a.feed);
        sessions.append(&mut a.sessions);
    }
    feed.sort_by_key(|e| std::cmp::Reverse(e.ts));
    feed.truncate(limit);
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_ts));
    LiveActivity { feed, sessions }
}

/// Context-window fill for each running session, busy first, then freshest.
pub fn live_contexts(src: &Sources) -> Vec<LiveContext> {
    let mut out = Vec::new();
    // Claude maps pids itself; the others pair against the process table, so
    // only pay for the full scan when one of them is on.
    let mut procs: Option<Vec<ActiveProcess>> = None;
    for agent in src.enabled() {
        if agent == Agent::Claude {
            out.extend(scanners::live::contexts());
            continue;
        }
        let procs = procs.get_or_insert_with(scanners::processes::scan);
        match agent {
            Agent::Claude => {}
            Agent::Codex => out.extend(scanners::live_codex::contexts(procs)),
            Agent::Cursor => out.extend(scanners::live_cursor::contexts(procs)),
            Agent::Copilot | Agent::Grok | Agent::Antigravity => {
                out.extend(scanners::live_agents::contexts(agent, procs))
            }
        }
    }
    out.sort_by(|a, b| {
        let busy = |c: &LiveContext| c.status.as_deref() == Some("busy");
        busy(b).cmp(&busy(a)).then(b.last_ts.cmp(&a.last_ts))
    });
    out
}

/// Running agent processes, minus providers the user switched off so the
/// Live view doesn't surface a PID for a source that's gated everywhere else.
pub fn active_processes(src: &Sources) -> Vec<ActiveProcess> {
    let mut procs = scanners::processes::scan();
    procs.retain(|p| process_agent(p).is_none_or(|a| src.on(a)));
    procs
}

/// The agent a process row belongs to: its `agent` field, or for rows from
/// nodes older than that field, its name.
pub fn process_agent(p: &ActiveProcess) -> Option<Agent> {
    p.agent
        .as_deref()
        .and_then(Agent::from_id)
        .or_else(|| Agent::of_process(&p.name))
}

/// Parse caches for every agent's session history. Each is an `Arc` inside,
/// so clones share state.
#[derive(Clone, Default)]
pub struct SessionCaches {
    pub claude: scanners::sessions::Cache,
    pub codex: scanners::codex::Cache,
    pub copilot: scanners::copilot::Cache,
    pub grok: scanners::grok::Cache,
    pub antigravity: scanners::antigravity::Cache,
}

/// This machine's sessions from every enabled agent, each stamped with its
/// `agent`. A failing Claude scan fails the call, as it always has; the
/// others log and are skipped so one unreadable store can't blank Costs.
pub fn sessions(src: &Sources, caches: &SessionCaches) -> anyhow::Result<Vec<Session>> {
    let mut out = Vec::new();
    for agent in src.enabled() {
        let scanned = match agent {
            Agent::Claude => {
                out.extend(scanners::sessions::scan_all(&caches.claude)?);
                continue;
            }
            Agent::Codex => scanners::codex::scan_all(&caches.codex),
            Agent::Copilot => scanners::copilot::scan_all(&caches.copilot),
            Agent::Grok => scanners::grok::scan_all(&caches.grok),
            Agent::Antigravity => scanners::antigravity::scan_all(&caches.antigravity),
            // No session history: Cursor keeps no token counts on disk.
            Agent::Cursor => continue,
        };
        match scanned {
            Ok(s) => out.extend(s),
            Err(e) => crate::elog!(error, "sessions", "{agent} session scan failed: {e:#}"),
        }
    }
    if src.exclude.is_some() {
        out.retain(|s| !src.excludes(s.project_path.as_deref()));
    }
    Ok(out)
}

/// A session's replay from whichever enabled agent has it. Codex and Cursor
/// keep no replayable log yet.
pub fn session_detail(src: &Sources, id: &str) -> Option<crate::models::SessionDetail> {
    src.enabled().find_map(|agent| match agent {
        Agent::Claude => scanners::sessions::scan_detail(id),
        Agent::Copilot => scanners::copilot::detail(id),
        Agent::Grok => scanners::grok::detail(id),
        Agent::Antigravity => scanners::antigravity::detail(id),
        Agent::Codex | Agent::Cursor => None,
    })
}

/// Sessions whose conversation mentions `query`, most hits first, across
/// every enabled agent with a readable log.
pub fn search_transcripts(src: &Sources, query: &str) -> Vec<crate::models::TranscriptMatch> {
    use crate::models::TranscriptMatch;
    let needle = query.trim().to_lowercase();
    if needle.chars().count() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let add = |out: &mut Vec<TranscriptMatch>, id: String, events: &[crate::models::SessionEvent]| {
        let matches = text_hits(events, &needle);
        if matches > 0 {
            out.push(TranscriptMatch { session_id: id, matches });
        }
    };
    for agent in src.enabled() {
        match agent {
            // Counts hits straight from its JSONL, and drops stale searches.
            Agent::Claude => out.extend(scanners::sessions::search_transcripts(query)),
            Agent::Copilot => {
                let Some(root) = scanners::copilot::session_state_dir() else { continue };
                for (log, _) in scanners::copilot::event_logs(&root) {
                    let id = if log.ends_with("events.jsonl") {
                        log.parent().and_then(|d| d.file_name())
                    } else {
                        log.file_stem()
                    };
                    if let Some(id) = id {
                        add(&mut out, id.to_string_lossy().into_owned(), &scanners::copilot::read_events(&log));
                    }
                }
            }
            Agent::Grok => {
                let Some(root) = scanners::grok::agent_host_dir() else { continue };
                for (id, t) in scanners::grok::transcripts(&root) {
                    add(&mut out, id, &scanners::grok::read_events(&t, 0, 0));
                }
            }
            Agent::Antigravity => {
                for (id, logs) in scanners::antigravity::log_dirs(&scanners::antigravity::roots()) {
                    add(&mut out, id, &scanners::antigravity::read_events(&logs));
                }
            }
            Agent::Codex | Agent::Cursor => {}
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.matches));
    out
}

/// Case-insensitive occurrences of `needle` (already lowercase) in the
/// user and assistant text of `events`.
fn text_hits(events: &[crate::models::SessionEvent], needle: &str) -> u32 {
    events
        .iter()
        .filter(|e| e.kind == "user" || e.kind == "assistant")
        .filter_map(|e| e.text.as_deref())
        .map(|t| t.to_lowercase().matches(needle).count() as u32)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::Sources;

    #[test]
    fn excluded_folders_drop_their_sessions() {
        let src = Sources::ALL.excluding(&["/me/Sites/old".into(), "/me/Sites/client/".into()]);
        assert!(src.excludes(Some("/me/Sites/old")));
        assert!(src.excludes(Some("/me/Sites/old/legacy")));
        assert!(src.excludes(Some("/me/Sites/client/site")));
        assert!(!src.excludes(Some("/me/Sites/older")));
        assert!(!src.excludes(Some("/me/Sites/app")));
        assert!(!src.excludes(None));
        assert!(!Sources::ALL.excludes(Some("/me/Sites/old")));
        assert_eq!(Sources::ALL.excluding(&[]).exclude, None);
        // A blank entry would match everything; it's dropped.
        assert_eq!(Sources::ALL.excluding(&["".into(), " ".into()]).exclude, None);
        // Settings carry them through.
        let mut settings = crate::models::Settings::default();
        settings.exclude_dirs = vec!["/me/Sites/old".into()];
        assert!(Sources::from(&settings).excludes(Some("/me/Sites/old/x")));
    }

    /// `LUNOPEAK_EXCLUDE=/path/a,/path/b cargo test -p lunopeak-core exclude_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn exclude_live() {
        let dirs: Vec<String> = std::env::var("LUNOPEAK_EXCLUDE").unwrap_or_default().split(',').map(String::from).collect();
        let caches = super::SessionCaches::default();
        let total = |src: &Sources| {
            let s = super::sessions(src, &caches).unwrap();
            (s.len(), s.iter().map(|x| x.cost_usd).sum::<f64>())
        };
        let (n, cost) = total(&Sources::ALL);
        let (m, kept) = total(&Sources::ALL.excluding(&dirs));
        println!("all: {n} sessions ${cost:.2}; excluding {dirs:?}: {m} sessions ${kept:.2}");
    }

    /// `cargo test -p lunopeak-core detail_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn detail_live() {
        let src = super::Sources::ALL;
        // `LUNOPEAK_DETAIL_IDS=id1,id2` replays those sessions instead.
        let ids = std::env::var("LUNOPEAK_DETAIL_IDS").unwrap_or_else(|_| {
            "a56755bc-d14f-4cd1-8927-f5e1af6d54b7,9aeffe68-7be1-41a7-abd9-a2ac9143f5c3,61f151db-723d-45ff-b929-c091e9b53cf5".into()
        });
        for id in ids.split(',') {
            let d = super::session_detail(&src, id).expect(id);
            println!("{id} {:?} ${:.4} events:", d.project_name, d.cost_usd);
            for e in &d.events {
                println!("  {} {} {:?} {:?} {:?} {:?}{}", e.ts, e.kind, e.tool_name, e.text.as_deref().map(|t| t.chars().take(50).collect::<String>()), e.tool_summary, e.tool_result.as_deref().map(|t| t.chars().take(60).collect::<String>()), if e.is_error { " ERROR" } else { "" });
            }
        }
        println!("search hello: {:?}", super::search_transcripts(&src, "hello").iter().take(6).collect::<Vec<_>>());
    }
}
