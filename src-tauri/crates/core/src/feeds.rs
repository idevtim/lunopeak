//! The merged, cross-provider feeds: activity, context fill and running agent
//! processes behind the Live view, and the session history behind Costs. The
//! app's IPC commands and the node both call these, so an agent added here
//! (and to the exhaustive matches below) shows up in both places.

use crate::agents::Agent;
use crate::models::{
    ActiveProcess, AgentSources, LiveActivity, LiveContext, LiveEvent, Session, SessionLiveState,
};
use crate::scanners;

/// Which providers to read. Mirrors the on/off half of `AgentSources`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sources {
    pub claude: bool,
    pub codex: bool,
    pub cursor: bool,
    pub copilot: bool,
    pub grok: bool,
    pub antigravity: bool,
}

impl Sources {
    pub const ALL: Sources = Sources {
        claude: true,
        codex: true,
        cursor: true,
        copilot: true,
        grok: true,
        antigravity: true,
    };

    pub fn on(self, agent: Agent) -> bool {
        match agent {
            Agent::Claude => self.claude,
            Agent::Codex => self.codex,
            Agent::Cursor => self.cursor,
            Agent::Copilot => self.copilot,
            Agent::Grok => self.grok,
            Agent::Antigravity => self.antigravity,
        }
    }

    pub fn any(self) -> bool {
        Agent::ALL.into_iter().any(|a| self.on(a))
    }

    /// The enabled agents, in `Agent::ALL` order.
    pub fn enabled(self) -> impl Iterator<Item = Agent> {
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
        }
    }
}

/// Tool-use feed (newest first, at most `limit`) plus per-session state from
/// every enabled provider.
pub fn live_activity(src: Sources, limit: usize) -> LiveActivity {
    let mut feed: Vec<LiveEvent> = Vec::new();
    let mut sessions: Vec<SessionLiveState> = Vec::new();
    for agent in src.enabled() {
        let mut a = match agent {
            Agent::Claude => scanners::live::collect(limit),
            Agent::Codex => scanners::live_codex::collect(limit),
            Agent::Cursor => scanners::live_cursor::collect(limit),
            Agent::Copilot | Agent::Grok | Agent::Antigravity => continue,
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
pub fn live_contexts(src: Sources) -> Vec<LiveContext> {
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
            Agent::Copilot | Agent::Grok | Agent::Antigravity => {}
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
pub fn active_processes(src: Sources) -> Vec<ActiveProcess> {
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
pub fn sessions(src: Sources, caches: &SessionCaches) -> anyhow::Result<Vec<Session>> {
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
    Ok(out)
}
