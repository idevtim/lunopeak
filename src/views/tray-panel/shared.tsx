import { agentInfo, type Accent } from "@/lib/agents";
import { useEffect, useState } from "react";
import { cn } from "@/lib/utils";
import { formatUsd } from "@/lib/format";
import type { UsageWindow } from "@/types/api";

/**
 * Wraps a section in a div that plays the `lp-tray-item-rise` keyframe with
 * a per-section delay. The panel's `<div key={cycle}>` remounts this on every
 * open so the animation replays from frame 0 without any imperative reset.
 */
export function StaggerItem({
  delay,
  className,
  children,
}: {
  delay: number;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div
      className={cn("lp-tray-item", className)}
      style={{ ["--lp-tray-delay" as string]: `${delay}ms` }}
    >
      {children}
    </div>
  );
}

/** Sentence-case section label ("Plan limits", "Alerts"). */
export function GroupLabel({
  children,
  caption,
}: {
  children: React.ReactNode;
  caption?: string;
}) {
  return (
    <div className="flex flex-col gap-px px-0.5">
      <span className="text-[12px] font-semibold text-zinc-600 dark:text-zinc-400">
        {children}
      </span>
      {caption && (
        <span className="text-[11px] text-zinc-500 dark:text-zinc-400">{caption}</span>
      )}
    </div>
  );
}

/** The panel's card surface — provider cards and settings groups share it. */
export const cardSurface =
  "rounded-xl border border-black/[0.05] bg-white/60 dark:border-white/[0.06] dark:bg-white/[0.02]";

/** Re-render every `ms` so relative times ("Updated 2m ago") stay current. */
export function useNow(ms = 30_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setNow(Date.now()), ms);
    return () => window.clearInterval(id);
  }, [ms]);
  return now;
}

// ── Palette ──────────────────────────────────────────────────────────

export type { Accent } from "@/lib/agents";

export function providerAccent(p: string): Accent {
  return agentInfo(p).accent;
}

/**
 * Weekly bars share the provider's color family but desaturate so they read
 * as the second beat beside the session bar.
 */
export function providerAccentSecondary(p: string): Accent {
  return agentInfo(p).accentSecondary;
}

export function providerLabel(p: string): string {
  return agentInfo(p).short;
}

/** A window worth a meter: it has a percent, tokens, a cap-free plan or its own name. */
export function hasData(w: UsageWindow): boolean {
  return w.usedPercent != null || w.tokens > 0 || !!w.unlimited || !!w.label;
}

/** Tooltip for a window that names itself (Copilot's month, an Antigravity
 *  quota group); `undefined` for the usual 5-hour / weekly slots. */
export function windowTooltip(w: UsageWindow, name: string): string | undefined {
  if (!w.label) return undefined;
  if (w.windowSeconds >= 28 * 24 * 60 * 60) {
    return `Your ${name} plan's monthly allowance${w.costUsd > 0 ? ` — ${formatUsd(w.costUsd, true)} of credits used so far` : ""}.`;
  }
  return `${w.label}: one of your ${name} plan's limits.`;
}
