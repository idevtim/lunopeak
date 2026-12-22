import { useEffect, useRef, useState } from "react";

/**
 * Props for a number input that saves once the user is done with it (blur,
 * Enter, or the field going away), not on every keystroke. A half-typed
 * budget would otherwise count as the real one and fire its alert.
 */
export function useNumberDraft(value: number, onCommit: (v: number) => void) {
  const [draft, setDraft] = useState<string | null>(null);

  const commit = () => {
    if (draft === null) return;
    setDraft(null);
    const next = Math.max(0, Number(draft) || 0);
    if (next !== value) onCommit(next);
  };

  const latest = useRef(commit);
  latest.current = commit;
  useEffect(() => () => latest.current(), []);

  return {
    value: draft ?? String(value),
    onChange: (e: React.ChangeEvent<HTMLInputElement>) => setDraft(e.target.value),
    onBlur: commit,
    onKeyDown: (e: React.KeyboardEvent<HTMLInputElement>) => {
      if (e.key === "Enter") commit();
    },
  };
}
