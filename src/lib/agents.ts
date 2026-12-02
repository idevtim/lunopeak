import type { ActiveProcess, AgentSources, LiveAgent } from "@/types/api";

/**
 * The coding agents LunoPeak tracks — the TS mirror of `agents::Agent`.
 * Anything that switches on an agent id should read from here so a new agent
 * is one entry, and `Record<LiveAgent, …>` makes the compiler point at every
 * table that still needs a row.
 */
export interface Accent {
  text: string;
  chip: string;
  bar: string;
}

export interface AgentInfo {
  id: LiveAgent;
  /** Full product name, for settings and alerts. */
  label: string;
  /** Compact name, for chips and tight rows. */
  short: string;
  /** `ProviderIcon` key. */
  icon: string;
  accent: Accent;
  /** Desaturated sibling of `accent`, for a second bar beside the first. */
  accentSecondary: Accent;
}

export const AGENTS: Record<LiveAgent, AgentInfo> = {
  claude: {
    id: "claude",
    label: "Claude Code",
    short: "Claude",
    icon: "claude",
    accent: {
      text: "text-amber-600 dark:text-amber-400",
      chip: "bg-amber-500/15 dark:bg-amber-500/20",
      bar: "bg-gradient-to-r from-amber-500 to-orange-500",
    },
    accentSecondary: {
      text: "text-orange-500/80",
      chip: "bg-orange-500/10",
      bar: "bg-gradient-to-r from-orange-400/80 to-orange-600/80",
    },
  },
  codex: {
    id: "codex",
    label: "Codex",
    short: "Codex",
    icon: "codex",
    // The Codex app's black and white knot. Its meters stay green, so they
    // don't read as Grok Build's black ones beside them.
    accent: {
      text: "text-zinc-950 dark:text-white",
      chip: "bg-zinc-900/10 dark:bg-white/15",
      bar: "bg-gradient-to-r from-emerald-500 to-teal-500",
    },
    accentSecondary: {
      text: "text-teal-500/80",
      chip: "bg-teal-500/10",
      bar: "bg-gradient-to-r from-teal-400/80 to-teal-600/80",
    },
  },
  cursor: {
    id: "cursor",
    // Cursor's desktop app, renamed on 2026-11-30. xAI's black and white:
    // solid black (white in dark mode), a step stronger than the CLI's grey.
    label: "Grok Build",
    short: "Grok Build",
    icon: "cursor",
    accent: {
      text: "text-zinc-950 dark:text-white",
      chip: "bg-zinc-900/10 dark:bg-white/15",
      bar: "bg-gradient-to-r from-zinc-800 to-black dark:from-zinc-200 dark:to-white",
    },
    accentSecondary: {
      text: "text-zinc-700/80 dark:text-zinc-300/80",
      chip: "bg-zinc-900/5 dark:bg-white/10",
      bar: "bg-gradient-to-r from-zinc-600/80 to-zinc-800/80 dark:from-zinc-300/70 dark:to-zinc-100/70",
    },
  },
  copilot: {
    id: "copilot",
    label: "GitHub Copilot",
    short: "Copilot",
    icon: "copilot",
    // GitHub's Octocat, in Copilot purple.
    accent: {
      text: "text-purple-600 dark:text-purple-400",
      chip: "bg-purple-500/15 dark:bg-purple-500/20",
      bar: "bg-gradient-to-r from-purple-500 to-violet-600",
    },
    accentSecondary: {
      text: "text-violet-500/80",
      chip: "bg-violet-500/10",
      bar: "bg-gradient-to-r from-violet-400/80 to-violet-600/80",
    },
  },
  grok: {
    id: "grok",
    // The same black and white family as Grok Build, in mid grey.
    label: "Grok Build CLI",
    short: "Grok CLI",
    icon: "grok",
    accent: {
      text: "text-zinc-500 dark:text-zinc-400",
      chip: "bg-zinc-500/15 dark:bg-zinc-400/20",
      bar: "bg-gradient-to-r from-zinc-400 to-zinc-500 dark:from-zinc-500 dark:to-zinc-400",
    },
    accentSecondary: {
      text: "text-zinc-400/80",
      chip: "bg-zinc-400/10",
      bar: "bg-gradient-to-r from-zinc-300/80 to-zinc-400/80 dark:from-zinc-600/80 dark:to-zinc-500/80",
    },
  },
  antigravity: {
    id: "antigravity",
    label: "Antigravity",
    short: "Antigravity",
    icon: "antigravity",
    // Google blue, with the logo's red/yellow/green crown on its mark
    // (`ProviderIcon` reads `--agy-fill`).
    accent: {
      text: "text-[#3186ff] dark:text-[#6aa5ff] [--agy-fill:linear-gradient(200deg,#fc413d_12%,#ffbb00_27%,#00b95c_40%,#3186ff_58%)]",
      chip: "bg-[#3186ff]/15 dark:bg-[#3186ff]/20",
      bar: "bg-gradient-to-r from-[#3186ff] to-[#1f6bea]",
    },
    accentSecondary: {
      text: "text-[#3186ff]/80",
      chip: "bg-[#3186ff]/10",
      bar: "bg-gradient-to-r from-[#3186ff]/60 to-[#1f6bea]/60",
    },
  },
};

export const AGENT_IDS = Object.keys(AGENTS) as LiveAgent[];

export function isAgent(id: string): id is LiveAgent {
  return id in AGENTS;
}

/** The entry for `id`, or Claude's for an id this build doesn't know (a
 *  newer node's agent), so callers always get colors and a label. */
export function agentInfo(id: string): AgentInfo {
  return isAgent(id) ? AGENTS[id] : { ...AGENTS.claude, id: id as LiveAgent, label: id, short: id };
}

/** Mirror of `Agent::of_process`: the agent a process name belongs to. Null
 *  for tracked processes with no scanner of their own (cline), whose rows
 *  show a process card but no session activity. */
export function agentOfProcessName(name: string): LiveAgent | null {
  const n = name.toLowerCase().replace(/\.exe$/, "");
  const is = (t: string) => n === t || n.startsWith(`${t} `);
  if (is("claude")) return "claude";
  if (is("codex")) return "codex";
  if (is("cursor")) return "cursor";
  if (is("copilot")) return "copilot";
  if (is("grok")) return "grok";
  if (is("agy") || is("antigravity")) return "antigravity";
  return null;
}

/** The agent a process row belongs to: its `agent` field, or for rows from
 *  nodes older than that field, its name. */
export function agentOfProcess(p: Pick<ActiveProcess, "name" | "agent">): LiveAgent | null {
  if (p.agent && isAgent(p.agent)) return p.agent;
  return agentOfProcessName(p.name);
}

/** The Settings switch that turns `agent` on, by id. */
export const AGENT_SETTING: Record<LiveAgent, keyof AgentSources> = {
  claude: "claudeCode",
  codex: "codex",
  cursor: "cursor",
  copilot: "copilot",
  grok: "grok",
  antigravity: "antigravity",
};

/** Whether the user tracks `agent`; unknown ids count as on. */
export function agentEnabled(sources: AgentSources | undefined, agent: string): boolean {
  if (!sources || !isAgent(agent)) return true;
  return sources[AGENT_SETTING[agent]] !== false;
}
