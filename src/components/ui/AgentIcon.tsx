import { ProviderIcon } from "@/components/ui/ProviderIcon";
import { agentInfo } from "@/lib/agents";
import { cn } from "@/lib/utils";

/** An agent's mark in its own color, titled with its name. Unknown ids (a
 *  newer node's agent) fall back to Claude's colors and the raw id. */
export function AgentIcon({ agent, size = 14, className }: { agent: string | null | undefined; size?: number; className?: string }) {
  const info = agentInfo(agent || "claude");
  return (
    <span title={info.label} className="inline-flex shrink-0">
      <ProviderIcon provider={info.icon} size={size} className={cn(info.accent.text, className)} />
    </span>
  );
}
