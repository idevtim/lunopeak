//! The coding agents LunoPeak tracks, and the one place that maps between an
//! agent and its wire id, display name and process names. Everything that
//! used to compare strings like `"codex"` should go through [`Agent`] so that
//! adding an agent is a compile error everywhere it needs handling.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    /// Claude Code (`~/.claude`).
    Claude,
    /// OpenAI Codex CLI and Desktop (`~/.codex`).
    Codex,
    /// Cursor's desktop app, renamed Grok Build on 2026-11-30. The id stays
    /// `cursor` because settings, tray pins and older nodes use it.
    Cursor,
    /// GitHub Copilot CLI, desktop app and VS Code agent host (`~/.copilot`).
    Copilot,
    /// The Grok Build terminal agent (`~/.grok`), Cursor's agent harness.
    Grok,
    /// Google Antigravity's `agy` CLI and desktop app (`~/.gemini/antigravity*`).
    Antigravity,
}

impl Agent {
    pub const ALL: [Agent; 6] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Cursor,
        Agent::Copilot,
        Agent::Grok,
        Agent::Antigravity,
    ];

    /// The id used on the wire: `LiveEvent.agent`, `Session.agent`, …
    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Cursor => "cursor",
            Agent::Copilot => "copilot",
            Agent::Grok => "grok",
            Agent::Antigravity => "antigravity",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            // Cursor's desktop app has been Grok Build since 2026-11-30.
            Agent::Cursor => "Grok Build",
            Agent::Copilot => "Copilot",
            Agent::Grok => "Grok Build CLI",
            Agent::Antigravity => "Antigravity",
        }
    }

    pub fn from_id(id: &str) -> Option<Agent> {
        Agent::ALL.into_iter().find(|a| a.id() == id)
    }

    /// The agent a process row belongs to, from the display name
    /// `scanners::processes` gave it (case and `.exe` ignored). `None` for
    /// tracked processes with no scanner of their own (cline).
    pub fn of_process(name: &str) -> Option<Agent> {
        let lower = name.to_lowercase();
        let n = lower.strip_suffix(".exe").unwrap_or(&lower);
        let is = |t: &str| n == t || n.starts_with(&format!("{t} "));
        if is("claude") {
            Some(Agent::Claude)
        } else if is("codex") {
            Some(Agent::Codex)
        } else if is("cursor") {
            Some(Agent::Cursor)
        } else if is("copilot") {
            Some(Agent::Copilot)
        } else if is("grok") {
            Some(Agent::Grok)
        } else if is("agy") || is("antigravity") {
            Some(Agent::Antigravity)
        } else {
            None
        }
    }
}

impl std::fmt::Display for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        for a in Agent::ALL {
            assert_eq!(Agent::from_id(a.id()), Some(a));
            assert_eq!(serde_json::to_value(a).unwrap(), a.id());
        }
        assert_eq!(Agent::from_id("gemini"), None);
    }

    #[test]
    fn process_names_map_to_agents() {
        assert_eq!(Agent::of_process("claude"), Some(Agent::Claude));
        assert_eq!(Agent::of_process("cline"), None);
        assert_eq!(Agent::of_process("Codex Desktop"), Some(Agent::Codex));
        assert_eq!(Agent::of_process("codex.exe"), Some(Agent::Codex));
        assert_eq!(Agent::of_process("Cursor"), Some(Agent::Cursor));
        assert_eq!(Agent::of_process("copilot"), Some(Agent::Copilot));
        assert_eq!(Agent::of_process("grok"), Some(Agent::Grok));
        assert_eq!(Agent::of_process("agy"), Some(Agent::Antigravity));
        assert_eq!(Agent::of_process("node"), None);
        assert_eq!(Agent::of_process("codexy"), None);
    }
}
