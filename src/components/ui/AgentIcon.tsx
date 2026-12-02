import { Users } from "lucide-react";
import { ProviderIcon } from "@/components/ui/ProviderIcon";
import { agentInfo } from "@/lib/agents";
import { cn } from "@/lib/utils";

/** An agent's mark in its own color, titled with its name. Unknown ids (a
 *  newer node's agent) fall back to Claude's colors and the raw id. */
export function AgentIcon({ agent, size = 14, className }: { agent: string | null | undefined; size?: number; className?: string }) {
  if (agent === "shared") {
    return (
      <span title="Shared by every agent that reads ~/.agents" className="inline-flex shrink-0">
        <Users aria-hidden size={size} strokeWidth={1.75} className={cn("text-zinc-500 dark:text-zinc-400", className)} />
      </span>
    );
  }
  const info = agentInfo(agent || "claude");
  return (
    <span title={info.label} className="inline-flex shrink-0">
      <ProviderIcon provider={info.icon} size={size} className={cn(info.accent.text, className)} />
    </span>
  );
}
