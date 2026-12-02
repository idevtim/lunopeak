import type { CSSProperties } from "react";
import { cn } from "@/lib/utils";

/// Brand mark for known agent providers. All marks render via CSS mask so
/// they inherit `currentColor` from the host element — keeps the visual
/// weight consistent across providers in the same row. Returns null for
/// unknown providers so callers can decide on a fallback.
export function ProviderIcon({
  provider,
  size = 14,
  className,
}: {
  provider: string;
  size?: number;
  className?: string;
}) {
  const key = provider.replace(/\.exe$/i, "").toLowerCase();
  const src =
    key === "claude" || key === "anthropic" ? "/icons/anthropic.png" :
    key === "codex" || key === "openai" ? "/icons/openai.png" :
    key === "gemini" ? "/icons/gemini.svg" :
    key === "antigravity" || key === "agy" ? "/icons/antigravity.svg" :
    key === "copilot" || key === "github copilot" || key === "github" ? "/icons/github.svg" :
    // xAI's X is for its API (Assistant settings). The Grok Build app and
    // CLI share Grok Build's cube, which is Cursor's old mark.
    key === "xai" ? "/icons/xai.svg" :
    key === "cursor" || key === "grok" || key === "grok build" ? "/icons/cursor.png" :
    key === "ollama" ? "/icons/ollama.svg" :
    null;
  if (!src) return null;

  const style: CSSProperties = {
    width: size,
    height: size,
    // Antigravity's arch is multicolored. Its accent class sets `--agy-fill`
    // to the brand gradient; under a neutral class it stays one color.
    ...(src === "/icons/antigravity.svg" ? { background: "var(--agy-fill, currentColor)" } : {}),
    WebkitMaskImage: `url("${src}")`,
    maskImage: `url("${src}")`,
    WebkitMaskRepeat: "no-repeat",
    maskRepeat: "no-repeat",
    WebkitMaskPosition: "center",
    maskPosition: "center",
    WebkitMaskSize: "contain",
    maskSize: "contain",
  };

  return (
    <span
      aria-hidden
      className={cn("inline-block shrink-0 bg-current", className)}
      style={style}
    />
  );
}
