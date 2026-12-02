/**
 * Model ids as people say them, for every agent: `claude-opus-5-5-20260901`
 * → "Opus 5.5", `gpt-5.6-luna` → "GPT-5.6 Luna", `gemini-4-hydrogen-high` →
 * "Gemini 4 Hydrogen (High)", `grok-4-1-fast` → "Grok 4.1 Fast". Ids that
 * don't look like a model id pass through unchanged.
 */

const CLAUDE_FAMILIES = ["opus", "sonnet", "haiku", "fable", "mythos"] as const;
const EFFORTS = ["minimal", "low", "medium", "high", "xhigh", "max"] as const;
const WORDS: Record<string, string> = { gpt: "GPT", oss: "OSS", xai: "xAI", ai: "AI", mini: "Mini", nano: "Nano" };

const cap = (w: string) => WORDS[w] ?? (/^\d/.test(w) ? w : w[0].toUpperCase() + w.slice(1));

export function modelName(model: string): string {
  const id = model
    .trim()
    .toLowerCase()
    .replace(/\[[^\]]*\]$/, "") // Claude Code's `opus[1m]`
    .replace(/^(models|anthropic|openai|google|x-ai|xai)\//, "")
    .replace(/^claude-/, "")
    .replace(/-(\d{8}|\d{4}-\d{2}-\d{2})$/, "");
  if (!/^[a-z0-9][a-z0-9.-]*$/.test(id)) return model;

  for (const fam of CLAUDE_FAMILIES) {
    // `opus-4-5`, Copilot's `opus-4.5` and the older `3-5-sonnet` orderings.
    const m =
      id.match(new RegExp(`${fam}-(\\d+)(?:[-.](\\d))?(?!\\d)`)) ??
      id.match(new RegExp(`(\\d+)(?:[-.](\\d))?-${fam}`));
    const name = cap(fam);
    if (m) return m[2] ? `${name} ${m[1]}.${m[2]}` : `${name} ${m[1]}`;
    if (id.includes(fam)) return name;
  }

  const effort = EFFORTS.find((e) => id.endsWith(`-${e}`));
  const words = (effort ? id.slice(0, -effort.length - 1) : id).split("-").filter(Boolean);
  // `grok-4-1-fast` → 4.1: a version written with dashes.
  for (let i = 0; i + 1 < words.length; i++) {
    if (/^\d+$/.test(words[i]) && /^\d$/.test(words[i + 1])) words.splice(i, 2, `${words[i]}.${words[i + 1]}`);
  }
  let name: string;
  if (words[0] === "gpt" && words.length > 1) {
    name = [`GPT-${/^\d/.test(words[1]) ? words[1] : cap(words[1])}`, ...words.slice(2).map(cap)].join(" ");
  } else if (/^o\d/.test(words[0])) {
    name = [words[0], ...words.slice(1).map(cap)].join(" "); // o3, o4 Mini
  } else {
    name = words.map(cap).join(" ");
  }
  return effort ? `${name} (${cap(effort === "xhigh" ? "extra high" : effort)})` : name;
}

/** The family a model belongs to, for grouping: "Opus", "GPT", "Gemini". */
export function modelFamily(model: string): string {
  return modelName(model).split(" ")[0].replace(/-.*$/, "");
}
