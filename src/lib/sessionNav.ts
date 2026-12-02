import { agentInfo } from "@/lib/agents";
import { toast } from "@/stores/toastStore";
import type { Session } from "@/types/api";

/** Agents whose logs LunoPeak can replay. Codex and Cursor keep none yet. */
const REPLAYABLE = new Set<string>(["claude", "copilot", "grok", "antigravity"]);

/** Replay reads the transcript on this machine. */
export function canReplay(s: Pick<Session, "host" | "agent">): boolean {
  return !s.host && REPLAYABLE.has(s.agent ?? "claude");
}

/**
 * Open a session's replay, or say why it can't be: another machine's
 * transcript stays there, and other agents' logs aren't replayable yet.
 */
export function openSession(
  s: Pick<Session, "id" | "host" | "agent">,
  navigate: (id: string) => void,
): void {
  if (s.host) {
    toast.info(`This session ran on ${s.host}`, "Its transcript stays on that machine, so it can't be replayed here.");
    return;
  }
  if (!canReplay(s)) {
    const name = agentInfo(s.agent).label;
    toast.info(`${name} session`, `Its log can't be replayed yet. Its cost and activity still count everywhere else.`);
    return;
  }
  navigate(s.id);
}
