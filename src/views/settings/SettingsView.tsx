import { Fragment, useEffect, useLayoutEffect, useRef, useState, type CSSProperties } from "react";
import { createPortal } from "react-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { open, save } from "@tauri-apps/plugin-dialog";
import { useHashRoute } from "@/hooks/useHashRoute";
import {
  Bell,
  Bot,
  Bug,
  Code2,
  Coffee,
  FileText,
  Globe,
  Github,
  Heart,
  HelpCircle,
  Info,
  Lightbulb,
  Eye,
  EyeOff,
  MonitorUp,
  Palette,
  RefreshCw,
  Search,
  Settings as SettingsIcon,
  ShieldCheck,
  Sparkles,
  type LucideIcon,
} from "lucide-react";
import { api } from "@/lib/tauri";
import { dropRepoQueries, queries } from "@/lib/queries";
import {
  DEFAULT_MODEL_FOR,
  KEY_PLACEHOLDERS,
  PROVIDER_LABELS,
  PROVIDER_MODELS,
} from "@/lib/providers";
import {
  DEFAULT_OLLAMA_ENDPOINT,
  listOllamaModels,
  normalizeEndpoint,
  pingOllama,
  type OllamaModel,
} from "@/lib/providers/ollama";
import { useDelayedLoading } from "@/hooks/useDelayedLoading";
import { useInstalledAgents } from "@/hooks/useInstalledAgents";
import { useNumberDraft } from "@/hooks/useNumberDraft";
import { trayNoun, usePlatform, type Platform } from "@/hooks/usePlatform";
import { Page, PageHeader } from "@/components/ui/Page";
import { Bone, ErrorState, PageLoading } from "@/components/ui/PageStates";
import { Pill } from "@/components/ui/Pill";
import { Button } from "@/components/ui/Button";
import { Switch } from "@/components/ui/Switch";
import { ProviderIcon } from "@/components/ui/ProviderIcon";
import { cn, openExternal } from "@/lib/utils";
import { formatRelativeTime } from "@/lib/format";
import { filterEditorsForPlatform } from "@/lib/editors";
import { checkForUpdates, RELEASES_URL } from "@/lib/updates";
import { toast } from "@/stores/toastStore";
import { useUpdateStore } from "@/stores/updateStore";
import { sections } from "@/routes";
import type {
  AssistantProvider,
  Settings,
  MachineProbe,
  PairedMachine,
  ShareHub,
  SidebarPlanUsage,
  TrayHeadlineWindow,
  TrayPinnedProvider,
  TrayTitleStyle,
} from "@/types/api";
import { SidebarCustomizer } from "./SidebarCustomizer";
import { TerminalCards } from "./TerminalCards";
import {
  IconTile,
  LinkRow,
  OptionSet,
  PercentSlider,
  SettingBlock,
  SettingRow,
  SettingsSection,
  fieldClass,
  useSettingsSearch,
} from "./primitives";

const isTauri = () =>
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

const REPO_URL = "https://github.com/idevtim/lunopeak";

/** Patch the latest settings and save — no Save button anywhere on the page. */
type Update = (patch: (s: Settings) => Settings) => void;

function useAppVersion(): string {
  const [version, setVersion] = useState<string>(isTauri() ? "…" : "dev");
  useEffect(() => {
    if (!isTauri()) return;
    let cancelled = false;
    void import("@tauri-apps/api/app").then(({ getVersion }) =>
      getVersion()
        .then((v) => {
          if (!cancelled) setVersion(v);
        })
        .catch(() => {
          if (!cancelled) setVersion("?");
        }),
    );
    return () => {
      cancelled = true;
    };
  }, []);
  return version;
}

/** Capitalized "Menu bar" / "System tray". */
const trayTitle = (platform: Platform) => {
  const noun = trayNoun(platform);
  return noun[0].toUpperCase() + noun.slice(1);
};

type CategoryId =
  | "general"
  | "agents"
  | "menubar"
  | "alerts"
  | "appearance"
  | "editors"
  | "assistant"
  | "about";

const buildCategories = (
  platform: Platform,
): ReadonlyArray<{ id: CategoryId; label: string; icon: LucideIcon }> => [
  { id: "general", label: "General", icon: SettingsIcon },
  { id: "agents", label: "Agents & projects", icon: Bot },
  { id: "menubar", label: trayTitle(platform), icon: MonitorUp },
  { id: "alerts", label: "Alerts & budget", icon: Bell },
  { id: "appearance", label: "Appearance", icon: Palette },
  { id: "editors", label: "Editors & terminal", icon: Code2 },
  { id: "assistant", label: "Assistant", icon: Sparkles },
  { id: "about", label: "Help & about", icon: Info },
];

const CATEGORY_IDS = new Set<string>(buildCategories("macos").map((c) => c.id));

// Old tab ids from before the redesign — still honored for shared links.
const LEGACY_TABS: Record<string, CategoryId> = {
  workspace: "general",
  budget: "alerts",
  terminal: "editors",
};

const resolveTabParam = (v: string | null): CategoryId | null => {
  if (!v) return null;
  if (v in LEGACY_TABS) return LEGACY_TABS[v];
  return CATEGORY_IDS.has(v) ? (v as CategoryId) : null;
};

export function SettingsView() {
  const qc = useQueryClient();
  const settings = useQuery(queries.settings);
  const platform = usePlatform();
  const categories = buildCategories(platform);
  const { params } = useHashRoute();
  const paramTab = params.get("tab");
  const [tab, setTab] = useState<CategoryId>(() => resolveTabParam(paramTab) ?? "general");
  const query = useSettingsSearch((s) => s.query);
  const setQuery = useSettingsSearch((s) => s.setQuery);
  const searching = query.trim().length > 0;

  // Sync the category when the deep-link param changes (palette, other views).
  useEffect(() => {
    const resolved = resolveTabParam(paramTab);
    if (resolved) {
      setTab(resolved);
      setQuery("");
    }
  }, [paramTab, setQuery]);

  // The search query outlives the view in its store; start fresh next visit.
  useEffect(() => () => setQuery(""), [setQuery]);

  const mutation = useMutation({
    mutationFn: api.updateSettings,
    // Apply the change to the cache before the IPC round-trip so toggles
    // (especially the theme switcher) feel instant. Roll back on error.
    onMutate: async (next: Settings) => {
      await qc.cancelQueries({ queryKey: queries.settings.queryKey });
      const prev = qc.getQueryData<Settings>(queries.settings.queryKey);
      qc.setQueryData(queries.settings.queryKey, next);
      return { prev };
    },
    onError: (err, _next, ctx) => {
      if (ctx?.prev !== undefined) {
        qc.setQueryData(queries.settings.queryKey, ctx.prev);
      }
      toast.error("Couldn't save that setting", err instanceof Error ? err.message : String(err));
    },
    onSettled: (_data, _err, next, ctx) => {
      qc.invalidateQueries({ queryKey: queries.settings.queryKey });
      qc.invalidateQueries({ queryKey: queries.repos.queryKey });
      // Cheap to refetch (cached by mtime on the Rust side), and the folder
      // or the on/off switch may have changed.
      for (const q of [queries.remoteNodes, queries.pairedMachines, queries.remoteLive, queries.remoteSessions, queries.machineCosts]) {
        qc.invalidateQueries({ queryKey: q.queryKey });
      }

      const prevAgents = ctx?.prev?.agents;
      const nextAgents = next.agents;
      const agentsChanged =
        prevAgents == null ||
        prevAgents.claudeCode !== nextAgents.claudeCode ||
        prevAgents.codex !== nextAgents.codex ||
        prevAgents.cursor !== nextAgents.cursor ||
        prevAgents.cursorWeb !== nextAgents.cursorWeb ||
        prevAgents.copilot !== nextAgents.copilot ||
        prevAgents.grok !== nextAgents.grok ||
        prevAgents.antigravity !== nextAgents.antigravity ||
        prevAgents.antigravityLimits !== nextAgents.antigravityLimits;
      // Excluded folders drop sessions and spend the same way.
      const foldersChanged = (ctx?.prev?.excludeDirs ?? []).join("\n") !== next.excludeDirs.join("\n");
      if (foldersChanged || (ctx?.prev?.scanDirs ?? []).join("\n") !== next.scanDirs.join("\n")) {
        dropRepoQueries(qc);
      }

      if (agentsChanged || foldersChanged) {
        // Toggling an agent fundamentally changes which data sources feed
        // sessions / costs / activity / usage. The QueryClient runs with
        // `refetchOnMount: false` (see main.tsx), so plain `invalidateQueries`
        // won't refetch when the dashboard remounts — it just hands back the
        // stale cached payload. Wiping the entries forces the next mount to
        // fetch fresh.
        const agentDerivedKeys: ReadonlyArray<readonly unknown[]> = [
          queries.dashboardSummary.queryKey,
          queries.sessions.queryKey,
          queries.sessionStats.queryKey,
          queries.costs.queryKey,
          queries.activeProcesses.queryKey,
          queries.liveActivity.queryKey,
          queries.liveContexts.queryKey,
          queries.machineCosts.queryKey,
          queries.usageLimits.queryKey,
          ["tool-stats"],
        ];
        for (const queryKey of agentDerivedKeys) {
          qc.removeQueries({ queryKey });
        }
      } else {
        qc.invalidateQueries({ queryKey: queries.dashboardSummary.queryKey });
      }
    },
  });

  // Read the cache, not the render snapshot, so back-to-back changes compose.
  const update: Update = (patch) => {
    const current = qc.getQueryData<Settings>(queries.settings.queryKey) ?? settings.data;
    if (current) mutation.mutate(patch(current));
  };

  // While searching every category renders; the nav lists only those with
  // a visible row (rows hide themselves, so read it back from the DOM).
  const contentRef = useRef<HTMLDivElement>(null);
  const [matched, setMatched] = useState<Set<string> | null>(null);
  // Recompute after every render, and when a category's own data lands
  // (those re-render below this component, so watch the DOM too).
  const recompute = () => {
    const el = contentRef.current;
    let next: Set<string> | null = null;
    if (useSettingsSearch.getState().query.trim() && el) {
      next = new Set<string>();
      el.querySelectorAll<HTMLElement>("[data-category]").forEach((c) => {
        if (c.querySelector("[data-setting-row]")) next!.add(c.dataset.category!);
      });
    }
    const key = (v: Set<string> | null) => (v ? [...v].join(",") : "-");
    setMatched((prev) => (key(prev) === key(next) ? prev : next));
  };
  useLayoutEffect(recompute);
  useEffect(() => {
    const el = contentRef.current;
    if (!searching || !el) return;
    const observer = new MutationObserver(recompute);
    observer.observe(el, { childList: true, subtree: true });
    return () => observer.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [searching]);

  const showSkeleton = useDelayedLoading(settings.isLoading);

  const header = (
    <PageHeader
      title="Settings"
      lead="Changes save as you make them."
      actions={
        <label className={cn(fieldClass, "w-60 py-[5px] text-[12.5px]")}>
          <Search size={13} strokeWidth={2} className="shrink-0 text-zinc-400" />
          <input
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setQuery("");
            }}
            placeholder="Search settings"
            aria-label="Search settings"
            className="min-w-0 flex-1 bg-transparent text-zinc-900 outline-none placeholder:text-zinc-400 dark:text-zinc-100"
          />
        </label>
      }
    />
  );

  if (!settings.data) {
    return (
      <Page>
        {header}
        {settings.isError ? (
          <ErrorState
            title="Couldn't load your settings"
            body="LunoPeak couldn't read its settings file. Your choices are still on disk."
            onRetry={() => void settings.refetch()}
            error={settings.error}
          />
        ) : (
          showSkeleton && <SettingsSkeleton />
        )}
      </Page>
    );
  }

  const s = settings.data;
  const visible = searching ? categories : categories.filter((c) => c.id === tab);

  return (
    <Page>
      {header}
      <div className="grid grid-cols-[200px_minmax(0,1fr)] items-start gap-7">
        <nav aria-label="Settings categories" className="sticky top-0 flex flex-col gap-0.5">
          {categories.map(({ id, label, icon: Icon }) => {
            if (matched && !matched.has(id)) return null;
            const active = !searching && tab === id;
            return (
              <button
                key={id}
                type="button"
                aria-current={active ? "page" : undefined}
                onClick={() => {
                  setQuery("");
                  setTab(id);
                }}
                className={cn(
                  "flex items-center gap-2.5 rounded-lg px-2.5 py-[7px] text-left text-[13px] transition-colors",
                  active
                    ? "bg-black/[0.07] font-medium text-zinc-900 dark:bg-white/[0.08] dark:text-zinc-50"
                    : "text-zinc-700 hover:bg-black/[0.04] dark:text-zinc-300 dark:hover:bg-white/[0.05]",
                )}
              >
                <Icon
                  size={15}
                  strokeWidth={1.75}
                  className={active ? "text-blue-600 dark:text-blue-400" : "text-zinc-500 dark:text-zinc-400"}
                />
                {label}
              </button>
            );
          })}
        </nav>

        <div ref={contentRef} className="flex min-w-0 flex-col gap-8">
          {matched?.size === 0 && (
            <p className="m-0 px-0.5 text-[13px] text-zinc-500 dark:text-zinc-400">
              No settings match “{query.trim()}”.
            </p>
          )}
          {visible.map((c) => (
            <div
              key={c.id}
              data-category={c.id}
              className="flex flex-col gap-5 [&:not(:has([data-setting-row]))]:hidden"
            >
              <h2 className="m-0 text-lg font-semibold tracking-[-0.01em] text-zinc-900 dark:text-zinc-50">
                {c.label}
              </h2>
              <CategoryContent id={c.id} s={s} update={update} platform={platform} />
            </div>
          ))}
        </div>
      </div>
    </Page>
  );
}

function CategoryContent({
  id,
  s,
  update,
  platform,
}: {
  id: CategoryId;
  s: Settings;
  update: Update;
  platform: Platform;
}) {
  switch (id) {
    case "general":
      return <GeneralCategory s={s} update={update} platform={platform} />;
    case "agents":
      return <AgentsCategory s={s} update={update} platform={platform} />;
    case "menubar":
      return <MenuBarCategory s={s} update={update} platform={platform} />;
    case "alerts":
      return <AlertsCategory s={s} update={update} />;
    case "appearance":
      return <AppearanceCategory s={s} update={update} />;
    case "editors":
      return <EditorsCategory s={s} update={update} />;
    case "assistant":
      return <AssistantCategory s={s} update={update} platform={platform} />;
    case "about":
      return <AboutCategory s={s} platform={platform} />;
  }
}

function SettingsSkeleton() {
  return (
    <PageLoading caption="Loading your settings…">
      <div className="grid grid-cols-[200px_minmax(0,1fr)] gap-7">
        <div className="flex flex-col gap-1.5">
          {Array.from({ length: 8 }, (_, i) => (
            <Bone key={i} className="h-8 rounded-lg" />
          ))}
        </div>
        <div className="flex flex-col gap-5">
          <Bone className="h-6 w-40 rounded-md" />
          <Bone className="h-28 rounded-xl" />
          <Bone className="h-40 rounded-xl" />
          <Bone className="h-20 rounded-xl" />
        </div>
      </div>
    </PageLoading>
  );
}

// ─── Updates ──────────────────────────────────────────────────────────────

function formatCheckedAt(ms: number): string {
  const d = new Date(ms);
  const time = d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  if (d.toDateString() === new Date().toDateString()) return `today at ${time}`;
  return `${d.toLocaleDateString([], { month: "short", day: "numeric" })} at ${time}`;
}

/** Shared by General › Updates and the Help & about version card. */
function useUpdateCheck(autoCheck: boolean) {
  const available = useUpdateStore((st) => st.update);
  const checkedAt = useUpdateStore((st) => st.checkedAt);
  const [checking, setChecking] = useState(false);
  const [justChecked, setJustChecked] = useState(false);

  const check = async () => {
    if (!isTauri()) {
      toast.info("Updates aren't available in browser mode");
      return;
    }
    setChecking(true);
    const before = useUpdateStore.getState().checkedAt;
    await checkForUpdates({ quiet: true });
    setChecking(false);
    if (useUpdateStore.getState().checkedAt === before) {
      toast.error("Couldn't check for updates", "LunoPeak couldn't reach GitHub. Try again in a minute.");
      return;
    }
    setJustChecked(true);
  };

  let text: string;
  let tone: "muted" | "green" | "blue" = "muted";
  if (checking) text = "Checking…";
  else if (available) {
    text = `Version ${available.version} is ready to install`;
    tone = "blue";
  } else if (justChecked) {
    text = "You're up to date";
    tone = "green";
  } else if (checkedAt) text = `Last checked ${formatCheckedAt(checkedAt)}`;
  else text = autoCheck ? "Checks automatically while LunoPeak is open" : "Automatic checks are off";

  const toneClass = {
    muted: "text-zinc-500 dark:text-zinc-400",
    green: "text-emerald-700 dark:text-emerald-400",
    blue: "text-blue-700 dark:text-blue-400",
  }[tone];

  return { text, toneClass, checking, check };
}

// ─── General ──────────────────────────────────────────────────────────────

function GeneralCategory({ s, update, platform }: { s: Settings; update: Update; platform: Platform }) {
  const updates = useUpdateCheck(s.general.checkUpdates);

  const setLaunchAtLogin = async (v: boolean) => {
    update((cur) => ({ ...cur, general: { ...cur.general, launchAtLogin: v } }));
    if (!isTauri()) return;
    try {
      const { enable, disable } = await import("@tauri-apps/plugin-autostart");
      if (v) await enable();
      else await disable();
    } catch (e) {
      toast.error("Couldn't change open at login", e instanceof Error ? e.message : String(e));
      // Revert the toggle if the OS rejected it.
      update((cur) => ({ ...cur, general: { ...cur.general, launchAtLogin: !v } }));
    }
  };

  return (
    <>
      <SettingsSection title="Startup">
        <SettingRow
          label="Open LunoPeak at login"
          keywords="launch startup autostart"
          control={
            <Switch
              checked={s.general.launchAtLogin}
              onChange={(v) => void setLaunchAtLogin(v)}
              ariaLabel="Open at login"
            />
          }
        />
        <SettingRow
          label="Keep running when the window closes"
          hint={
            s.tray.enabled
              ? `The ${trayNoun(platform)} keeps showing usage.`
              : `Needs LunoPeak in the ${trayNoun(platform)}. Turn that on under ${trayTitle(platform)}.`
          }
          keywords="close to tray quit hide"
          dimmed={!s.tray.enabled}
          control={
            <Switch
              checked={s.tray.closeToTray}
              disabled={!s.tray.enabled}
              onChange={(v) => update((cur) => ({ ...cur, tray: { ...cur.tray, closeToTray: v } }))}
              ariaLabel="Keep running"
            />
          }
        />
      </SettingsSection>

      <SettingsSection title="Updates">
        <SettingRow
          label="Check for updates automatically"
          control={
            <Switch
              checked={s.general.checkUpdates}
              onChange={(v) =>
                update((cur) => ({
                  ...cur,
                  general: {
                    ...cur.general,
                    checkUpdates: v,
                    // Auto-install only makes sense when checking is on.
                    autoInstallUpdates: v ? cur.general.autoInstallUpdates : false,
                  },
                }))
              }
              ariaLabel="Check for updates automatically"
            />
          }
        />
        <SettingRow
          label="Install updates automatically"
          hint="Downloads in the background and installs on next launch."
          dimmed={!s.general.checkUpdates}
          control={
            <Switch
              checked={s.general.autoInstallUpdates}
              disabled={!s.general.checkUpdates}
              onChange={(v) =>
                update((cur) => ({ ...cur, general: { ...cur.general, autoInstallUpdates: v } }))
              }
              ariaLabel="Install updates automatically"
            />
          }
        />
        <SettingRow
          label={<span className={updates.toneClass}>{updates.text}</span>}
          keywords="check for updates now version"
          control={
            <Button onClick={() => void updates.check()} disabled={updates.checking}>
              Check now
            </Button>
          }
        />
      </SettingsSection>

      <SettingsSection title="Scrolling">
        <SettingRow
          label="Always show scrollbars"
          hint="Otherwise they stay hidden."
          control={
            <Switch
              checked={s.general.showScrollbars}
              onChange={(v) =>
                update((cur) => ({ ...cur, general: { ...cur.general, showScrollbars: v } }))
              }
              ariaLabel="Always show scrollbars"
            />
          }
        />
      </SettingsSection>
    </>
  );
}

// ─── Agents & projects ────────────────────────────────────────────────────

function AgentsCategory({ s, update, platform }: { s: Settings; update: Update; platform: Platform }) {
  const [home, setHome] = useState<string>("");
  useEffect(() => {
    if (!isTauri()) return;
    void import("@tauri-apps/api/path").then(({ homeDir }) =>
      homeDir().then(setHome).catch(() => undefined),
    );
  }, []);

  // Only offer the newer agents as data sources when they're actually
  // installed. Optimistic while the probe is loading (undefined) — only
  // hidden once we know they're absent.
  const installed = useInstalledAgents();
  const showCursor = installed?.cursor !== false;
  const shown = (a: "copilot" | "grok" | "antigravity") => installed?.[a] !== false;
  const dir = (name: string) => (home ? `${home.replace(/\/$/, "")}/${name}` : `~/${name}`);

  const setAgent = (key: keyof Settings["agents"], v: boolean) =>
    update((cur) => ({ ...cur, agents: { ...cur.agents, [key]: v } }));

  const agent = (
    key: "claudeCode" | "codex" | "cursor" | "copilot" | "grok" | "antigravity",
    name: string,
    provider: string,
    path: string,
  ) => (
    <SettingRow
      label={name}
      hint={<span className="font-mono text-[11.5px]">{path}</span>}
      keywords={`${name} ${path} agent track`}
      leading={<ProviderIcon provider={provider} size={16} className="shrink-0 text-zinc-500 dark:text-zinc-400" />}
      control={<Switch checked={s.agents[key]} onChange={(v) => setAgent(key, v)} ariaLabel={`Track ${name}`} />}
    />
  );

  const addFolder = async () => {
    if (!isTauri()) {
      toast.info("Adding folders needs the desktop app");
      return;
    }
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") {
      update((cur) =>
        cur.scanDirs.includes(selected) ? cur : { ...cur, scanDirs: [...cur.scanDirs, selected] },
      );
    }
  };
  const removeFolder = (path: string) => {
    const index = s.scanDirs.indexOf(path);
    // Its exclusions go with it, and come back with Undo.
    const skipped = s.excludeDirs.filter((x) => isInside(x, path));
    update((cur) => ({
      ...cur,
      scanDirs: cur.scanDirs.filter((d) => d !== path),
      excludeDirs: cur.excludeDirs.filter((x) => !isInside(x, path)),
    }));
    toast.success("Folder removed", path, {
      action: {
        label: "Undo",
        onClick: () =>
          update((cur) => {
            if (cur.scanDirs.includes(path)) return cur;
            const next = [...cur.scanDirs];
            next.splice(Math.min(index, next.length), 0, path);
            const excludeDirs = [...cur.excludeDirs, ...skipped.filter((x) => !cur.excludeDirs.includes(x))];
            return { ...cur, scanDirs: next, excludeDirs };
          }),
      },
    });
  };

  const excludeIn = async (root: string) => {
    if (!isTauri()) {
      toast.info("Excluding folders needs the desktop app");
      return;
    }
    const selected = await open({ directory: true, multiple: false, defaultPath: root });
    if (typeof selected !== "string") return;
    if (!isInside(selected, root)) {
      toast.warning("Pick a folder inside this one", root);
      return;
    }
    update((cur) =>
      cur.excludeDirs.includes(selected) ? cur : { ...cur, excludeDirs: [...cur.excludeDirs, selected] },
    );
  };
  const includeAgain = (path: string) =>
    update((cur) => ({ ...cur, excludeDirs: cur.excludeDirs.filter((x) => x !== path) }));

  return (
    <>
      <SettingsSection
        title="Agents to track"
        caption={`Turned-off agents disappear from the dashboard, sidebar and ${trayNoun(platform)}.`}
      >
        {agent("claudeCode", "Claude Code", "claude", dir(".claude"))}
        {agent("codex", "Codex", "codex", dir(".codex"))}
        {showCursor && agent("cursor", "Cursor (Grok Build app)", "cursor", dir(".cursor"))}
        {showCursor && (
          <SettingRow
            className="pl-12"
            label="Read plan usage from cursor.com"
            hint={
              platform === "macos"
                ? "Only when the grok CLI can't report your plan. Uses your browser sign-in; macOS asks for Keychain access the first time."
                : "Only when the grok CLI can't report your plan. Uses your browser sign-in."
            }
            keywords="cursor web plan usage on-demand spend"
            dimmed={!s.agents.cursor}
            control={
              <Switch
                checked={s.agents.cursorWeb}
                disabled={!s.agents.cursor}
                onChange={(v) => setAgent("cursorWeb", v)}
                ariaLabel="Read plan usage from cursor.com"
              />
            }
          />
        )}
        {shown("grok") && agent("grok", "Grok Build CLI", "grok", dir(".grok"))}
        {shown("copilot") && agent("copilot", "GitHub Copilot", "copilot", dir(".copilot"))}
        {shown("antigravity") && agent("antigravity", "Antigravity", "antigravity", dir(".gemini/antigravity"))}
        {shown("antigravity") && (
          <SettingRow
            className="pl-12"
            label="Read plan limits from Antigravity"
            hint="Asks the agy CLI, through your own Antigravity sign-in. If agy can't answer, asks the Antigravity app while it's open."
            keywords="antigravity plan limits quota weekly gemini"
            dimmed={!s.agents.antigravity}
            control={
              <Switch
                checked={s.agents.antigravityLimits}
                disabled={!s.agents.antigravity}
                onChange={(v) => setAgent("antigravityLimits", v)}
                ariaLabel="Read plan limits from Antigravity"
              />
            }
          />
        )}
      </SettingsSection>

      <SettingsSection
        title="Project folders"
        caption="LunoPeak looks for git repos inside these folders. Exclude a folder inside one to leave out its repos, sessions and spend."
      >
        {s.scanDirs.length === 0 ? (
          <SettingBlock keywords="project folders scan directories repos">
            <p className="m-0 text-[13px] text-zinc-500 dark:text-zinc-400">
              No folders yet. Add one to start finding repos.
            </p>
          </SettingBlock>
        ) : (
          s.scanDirs.map((path) => (
            <Fragment key={path}>
              <SettingRow
                label={<span className="font-mono text-[12.5px]">{path}</span>}
                keywords={`${path} project folder scan directory exclude`}
                control={
                  <div className="flex items-center gap-1">
                    <Button variant="ghost" onClick={() => void excludeIn(path)}>
                      Exclude a folder…
                    </Button>
                    <Button variant="ghost" onClick={() => removeFolder(path)}>
                      Remove
                    </Button>
                  </div>
                }
              />
              {s.excludeDirs
                .filter((x) => isInside(x, path))
                .map((x) => (
                  <SettingRow
                    key={x}
                    className="pl-12"
                    label={<span className="font-mono text-[12.5px]">{relativeTo(x, path)}</span>}
                    hint="Skipped. Its repos, sessions and spend aren't counted."
                    keywords={`${x} exclude excluded skip folder`}
                    control={
                      <Button variant="ghost" onClick={() => includeAgain(x)}>
                        Include
                      </Button>
                    }
                  />
                ))}
            </Fragment>
          ))
        )}
        <SettingBlock keywords="add project folder scan directory repos" className="py-2.5">
          <Button onClick={() => void addFolder()}>Add folder…</Button>
        </SettingBlock>
      </SettingsSection>

      <OtherMachines s={s} update={update} />
      <ShareThisMachine s={s} update={update} />
    </>
  );
}

/** Other computers' sessions: paired directly, or read from a synced folder. */
function OtherMachines({ s, update }: { s: Settings; update: Update }) {
  const r = s.remote;
  const qc = useQueryClient();
  const nodes = useQuery({ ...queries.remoteNodes, enabled: r.enabled, refetchInterval: 3_000 });
  // Poll faster while a machine has an error or hasn't connected yet, so the
  // row turns Online (and the error clears) within a couple of seconds.
  const paired = useQuery({
    ...queries.pairedMachines,
    enabled: r.enabled,
    refetchInterval: (q) => (q.state.data?.some((m) => m.error || m.lastOk == null) ? 1_500 : 5_000),
  });
  const setRemote = (patch: Partial<Settings["remote"]>) =>
    update((cur) => ({ ...cur, remote: { ...cur.remote, ...patch } }));

  const chooseFolder = async () => {
    if (!isTauri()) {
      toast.info("Choosing a folder needs the desktop app");
      return;
    }
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") setRemote({ folder: selected, enabled: true });
  };

  const refresh = () => {
    for (const q of [queries.pairedMachines, queries.remoteNodes, queries.remoteLive, queries.remoteSessions, queries.machineCosts]) {
      void qc.invalidateQueries({ queryKey: q.queryKey });
    }
  };
  const unpair = async (m: PairedMachine) => {
    try {
      await api.unpairMachine(m.machineId);
      toast.success(`Removed ${m.name}`);
    } catch (e) {
      toast.error(`Couldn't remove ${m.name}: ${String(e)}`);
    }
    refresh();
  };

  // One row per machine, whether it's paired, in the folder, or both.
  const pairedList = paired.data ?? [];
  const nodeList = nodes.data ?? [];
  const ids = [...new Set([...pairedList.map((p) => p.machineId), ...nodeList.map((n) => n.machineId)])];
  const rows = ids
    .map((id) => ({
      id,
      link: pairedList.find((p) => p.machineId === id),
      node: nodeList.find((n) => n.machineId === id),
    }))
    .sort((a, b) => (a.node?.host ?? a.link?.name ?? "").localeCompare(b.node?.host ?? b.link?.name ?? ""));
  const loading = nodes.isLoading || paired.isLoading;
  const folderCheck = useQuery({
    queryKey: ["shared-folder-check", r.folder] as const,
    queryFn: () => api.checkSharedFolder(r.folder ?? ""),
    enabled: r.enabled && !!r.folder,
    refetchInterval: 10_000,
  });
  const folderNote = !r.folder || !folderCheck.data
    ? null
    : !folderCheck.data.exists
      ? "Can't find this folder. If it's on an external drive or a network share, connect it; if it moved, choose it again."
      : folderCheck.data.machines === 0
        ? "Nothing here yet: no machine has written to this folder. Check the sync tool has finished, or point lunopeak-node --out here."
        : null;

  return (
    <SettingsSection
      title="Other machines"
      caption="See sessions from your other computers. Pair them over your network, or read a folder you sync with Syncthing, iCloud Drive or a network share."
    >
      <SettingRow
        label="Show other machines"
        hint="Adds their running agents to Live, their history to Sessions and their spend to Costs. The menu bar and budget alerts stay this machine only."
        keywords="remote machines node sync other computers hosts pair"
        control={
          <Switch
            checked={r.enabled}
            onChange={(v) => setRemote({ enabled: v })}
            ariaLabel="Show other machines"
          />
        }
      />
      {r.enabled && (
        <SettingBlock keywords="remote machines node hosts online paired" className="py-2.5">
          {loading ? (
            <Bone className="h-4 w-48" />
          ) : rows.length === 0 ? (
            <p className="m-0 text-[13px] text-zinc-500 dark:text-zinc-400">
              No other machines yet. Add one below.
            </p>
          ) : (
            <ul className="m-0 flex list-none flex-col gap-2.5 p-0">
              {rows.map(({ id, link, node }) => {
                const name = node?.host ?? link?.name ?? "Unnamed machine";
                // Once its data is fresh, an older connection error is moot.
                const problem = node?.online ? null : (link?.error ?? node?.problem);
                return (
                  <li key={id} className="flex items-start justify-between gap-3">
                    <span className="flex min-w-0 flex-col gap-0.5">
                      <span className="flex flex-wrap items-center gap-2 text-[13px] text-zinc-900 dark:text-zinc-100">
                        <span className="font-mono">{name}</span>
                        {node?.online ? (
                          <Pill tone="green">Online</Pill>
                        ) : link?.error ? (
                          <Pill tone="rose">Can't connect</Pill>
                        ) : link && !node ? (
                          <Pill>Connecting</Pill>
                        ) : (
                          <Pill>Offline</Pill>
                        )}
                        {node?.includesPrompts && <Pill tone="amber">Shares prompts</Pill>}
                      </span>
                      <span className="text-xs text-zinc-500 dark:text-zinc-400">
                        {[
                          link ? `Paired · ${link.addr}` : "Shared folder",
                          node?.os,
                          node?.nodeVersion && `LunoPeak ${node.nodeVersion}`,
                          node && `${node.sessions.toLocaleString()} sessions`,
                          node?.lastSeen != null && `seen ${formatRelativeTime(node.lastSeen)}`,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                      </span>
                      {problem && (
                        <span className="text-xs text-rose-600 dark:text-rose-400">{problem}</span>
                      )}
                    </span>
                    {link && (
                      <Button variant="ghost" onClick={() => void unpair(link)}>
                        Remove
                      </Button>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </SettingBlock>
      )}
      {r.enabled && <AddMachine paired={pairedList} onPaired={refresh} />}
      <SettingRow
        label="Shared folder"
        hint={
          r.folder ? (
            <span className="flex flex-col gap-0.5">
              <span className="font-mono text-[11.5px]">{r.folder}</span>
              {r.enabled && folderNote && (
                <span
                  className={cn(
                    "text-xs",
                    folderCheck.data?.exists ? "text-zinc-500 dark:text-zinc-400" : "text-rose-600 dark:text-rose-400",
                  )}
                >
                  {folderNote}
                </span>
              )}
            </span>
          ) : (
            "Optional. Machines that can't reach this one directly can write here with lunopeak-node --out."
          )
        }
        keywords="remote shared folder sync node out syncthing icloud"
        dimmed={!r.enabled}
        control={
          <span className="flex gap-2">
            {r.folder && (
              <Button variant="ghost" onClick={() => setRemote({ folder: null })}>
                Clear
              </Button>
            )}
            <Button onClick={() => void chooseFolder()}>{r.folder ? "Change…" : "Choose…"}</Button>
          </span>
        }
      />
    </SettingsSection>
  );
}

/** Letting LunoPeak on other computers show this one. */
function ShareThisMachine({ s, update }: { s: Settings; update: Update }) {
  const platform = usePlatform();
  const share = s.share;
  const qc = useQueryClient();
  const status = useQuery({ ...queries.shareStatus, refetchInterval: share.enabled ? 3_000 : false });
  const hubs = useQuery({ ...queries.shareHubs, enabled: share.enabled, refetchInterval: 3_000 });
  const [code, setCode] = useState<{ code: string; expires: number; before: string[] } | null>(null);
  const [name, setName] = useState(share.name ?? "");
  useEffect(() => setName(share.name ?? ""), [share.name]);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!code) return;
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [code]);

  const setShare = (patch: Partial<Settings["share"]>) =>
    update((cur) => ({ ...cur, share: { ...cur.share, ...patch } }));
  const st = status.data;
  const hubList = hubs.data ?? [];

  // A new app showed up while the code was on screen: pairing worked.
  useEffect(() => {
    if (!code) return;
    const fresh = hubList.find((h) => !code.before.includes(h.hubId));
    if (fresh) {
      toast.success(`Paired with ${fresh.hubName}`);
      setCode(null);
    } else if (now > code.expires) {
      setCode(null);
    }
  }, [hubList, code, now]);

  const startPairing = async () => {
    if (!isTauri()) {
      toast.info("Pairing needs the desktop app");
      return;
    }
    try {
      const c = await api.openSharePairing();
      setNow(Date.now());
      setCode({ code: c, expires: Date.now() + 10 * 60_000, before: hubList.map((h) => h.hubId) });
    } catch (e) {
      toast.error(String(e));
    }
  };
  const cancelPairing = async () => {
    setCode(null);
    if (isTauri()) await api.closeSharePairing().catch(() => {});
  };
  const remove = async (h: ShareHub) => {
    try {
      await api.removeShareHub(h.hubId);
      toast.success(`${h.hubName} can no longer see this machine`);
    } catch (e) {
      toast.error(String(e));
    }
    void qc.invalidateQueries({ queryKey: queries.shareHubs.queryKey });
  };

  const left = code ? Math.max(0, Math.round((code.expires - now) / 1000)) : 0;
  const statusText = !share.enabled
    ? null
    : st?.error
      ? null
      : st?.running
        ? `Sharing as ${st.name ?? "this machine"} on port ${st.port ?? "?"}${st.discoverable ? ", visible on this network" : ", not visible on this network (pair it by address)"}.`
        : st && st.updatedAt > 0
          ? "Sharing stopped responding. Quit LunoPeak from the menu bar and open it again."
          : "Starting…";

  return (
    <SettingsSection
      title="Share this machine"
      caption="Let LunoPeak on your other computers show this one's agents, history and spend."
    >
      <SettingRow
        label="Share this machine"
        hint={
          platform === "macos"
            ? "Only computers you pair can see it, over an encrypted connection. Keeps sharing from the menu bar when the window is closed."
            : "Only computers you pair can see it, over an encrypted connection. Keeps sharing with the window closed when Keep running when the window closes is on."
        }
        keywords="share this machine pair remote other computers listen"
        control={
          <Switch
            checked={share.enabled}
            onChange={(v) => setShare({ enabled: v })}
            ariaLabel="Share this machine"
          />
        }
        below={
          share.enabled && (statusText || st?.error) ? (
            <span className="flex flex-col gap-0.5">
              <span
                className={cn(
                  "text-xs",
                  st?.error ? "text-rose-600 dark:text-rose-400" : "text-zinc-500 dark:text-zinc-400",
                )}
              >
                {st?.error ?? statusText}
              </span>
              {st?.running && !st.error && st.addrs.length > 0 && (
                <span className="text-xs text-zinc-500 dark:text-zinc-400">
                  If it doesn't appear in another computer's Add a machine list, type{" "}
                  <span className="font-mono text-zinc-700 select-all dark:text-zinc-300">{st.addrs[0]}</span>
                  {st.addrs.length > 1 && (
                    <>
                      {" "}
                      (or{" "}
                      {st.addrs.slice(1, 3).map((a, i) => (
                        <span key={a}>
                          {i > 0 && ", "}
                          <span className="font-mono select-all">{a}</span>
                        </span>
                      ))}
                      )
                    </>
                  )}{" "}
                  there.
                </span>
              )}
            </span>
          ) : undefined
        }
      />
      <SettingRow
        label="Name"
        hint="What your other computers call this one."
        keywords="share machine name"
        dimmed={!share.enabled}
        control={
          <span className={cn(fieldClass, "w-[200px]")}>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              onBlur={() => {
                const next = name.trim() || null;
                if (next !== share.name) setShare({ name: next });
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") (e.target as HTMLInputElement).blur();
              }}
              placeholder={st?.name ?? "This computer's name"}
              maxLength={40}
              aria-label="Machine name"
              className="min-w-0 flex-1 bg-transparent text-[13px] text-zinc-900 outline-none dark:text-zinc-100"
            />
          </span>
        }
      />
      <SettingRow
        label="Share prompts"
        hint="Also send what you typed to the agents and their chat replies. Off by default: other computers see files, commands and spend, not your prompts."
        keywords="share prompts chat text privacy"
        dimmed={!share.enabled}
        control={
          <Switch
            checked={share.sharePrompts}
            onChange={(v) => setShare({ sharePrompts: v })}
            ariaLabel="Share prompts"
          />
        }
      />
      {share.enabled && (
        <SettingBlock keywords="pair computer code share hubs" className="flex flex-col gap-2.5">
          {code ? (
            <div className="flex flex-col gap-1.5">
              <span className="font-mono text-[22px] tracking-[0.2em] tabular-nums text-zinc-900 dark:text-zinc-100">
                {code.code.slice(0, 3)} {code.code.slice(3)}
              </span>
              <span className="text-xs text-zinc-500 dark:text-zinc-400">
                On your other computer, open Settings → Other machines, pick{" "}
                <span className="font-mono">{st?.name ?? "this machine"}</span> and enter this code. Works once, for{" "}
                {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")}.
              </span>
              <span>
                <Button variant="ghost" onClick={() => void cancelPairing()}>
                  Cancel
                </Button>
              </span>
            </div>
          ) : (
            <span className="flex items-center justify-between gap-3">
              <span className="text-[13px] text-zinc-900 dark:text-zinc-100">
                {hubList.length === 0 ? "No computers paired yet" : "Computers that can see this one"}
              </span>
              <Button disabled={!st?.running} onClick={() => void startPairing()}>
                Pair a computer…
              </Button>
            </span>
          )}
          {hubList.length > 0 && (
            <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
              {hubList.map((h) => (
                <li key={h.hubId} className="flex items-center justify-between gap-3">
                  <span className="text-[13px] text-zinc-900 dark:text-zinc-100">
                    <span className="font-mono">{h.hubName}</span>
                    <span className="ml-2 text-xs text-zinc-500 dark:text-zinc-400">
                      paired {formatRelativeTime(h.pairedAt)}
                    </span>
                  </span>
                  <Button variant="ghost" onClick={() => void remove(h)}>
                    Remove
                  </Button>
                </li>
              ))}
            </ul>
          )}
        </SettingBlock>
      )}
    </SettingsSection>
  );
}

const NODE_INSTALL_UNIX =
  "curl -fsSL https://github.com/idevtim/lunopeak/releases/latest/download/install-node.sh | sh";
const NODE_INSTALL_WINDOWS =
  "irm https://github.com/idevtim/lunopeak/releases/latest/download/install-node.ps1 | iex";

/** A one-line installer with a copy button. */
function InstallLine({ label, command }: { label: string; command: string }) {
  return (
    <span className="flex flex-col gap-1">
      <span className="text-[11.5px] text-zinc-500 dark:text-zinc-400">{label}</span>
      <span className="flex items-center gap-2">
        <code className="min-w-0 flex-1 truncate rounded-md bg-black/[0.04] px-2 py-1 font-mono text-[11.5px] text-zinc-800 dark:bg-white/[0.06] dark:text-zinc-200">
          {command}
        </code>
        <Button
          variant="ghost"
          onClick={() =>
            void navigator.clipboard
              ?.writeText(command)
              .then(() => toast.success("Copied"))
              .catch(() => toast.error("Couldn't copy"))
          }
        >
          Copy
        </Button>
      </span>
    </span>
  );
}

/** Find a machine by address, then pair with the code it shows. */
function AddMachine({ paired, onPaired }: { paired: PairedMachine[]; onPaired: () => void }) {
  const found = useQuery({ ...queries.discoveredMachines, refetchInterval: 3_000 });
  const nearby = (found.data ?? []).filter((d) => !paired.some((p) => p.machineId === d.machineId));
  // After a few seconds with nothing found, say how to add one by address.
  const [searchedLong, setSearchedLong] = useState(false);
  useEffect(() => {
    const t = setTimeout(() => setSearchedLong(true), 8_000);
    return () => clearTimeout(t);
  }, []);
  const [addr, setAddr] = useState("");
  const [code, setCode] = useState("");
  const [probe, setProbe] = useState<MachineProbe | null>(null);
  const [busy, setBusy] = useState<"find" | "pair" | null>(null);
  const [error, setError] = useState<string | null>(null);

  /** Ask each address in turn; the first that answers wins. */
  const find = async (targets: string[] = [addr]) => {
    if (!isTauri()) {
      toast.info("Pairing needs the desktop app");
      return;
    }
    setBusy("find");
    setError(null);
    setProbe(null);
    let lastError: string | null = null;
    for (const target of targets) {
      try {
        const p = await api.probeMachine(target);
        setAddr(p.addr);
        if (p.isSelf) setError("That's this machine.");
        else setProbe(p);
        lastError = null;
        break;
      } catch (e) {
        lastError = String(e);
      }
    }
    if (lastError) setError(lastError);
    setBusy(null);
  };

  const pair = async () => {
    if (!probe) return;
    setBusy("pair");
    setError(null);
    try {
      const name = await api.pairMachine(probe.addr, code);
      toast.success(`Paired with ${name}`);
      setAddr("");
      setCode("");
      setProbe(null);
      onPaired();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <SettingBlock keywords="add pair machine address code listen node" className="flex flex-col gap-2.5">
      <span className="text-[13px] font-medium text-zinc-900 dark:text-zinc-100">Add a machine</span>
      <p className="m-0 text-xs text-zinc-500 dark:text-zinc-400">
        If it has LunoPeak, turn on Share this machine there. Otherwise (a server, say), paste one line in its
        terminal: it installs the sharer, keeps it running and shows a pairing code. Then pick the machine below,
        or enter its address (a Tailscale address works too).
      </p>
      <InstallLine label="Mac or Linux" command={NODE_INSTALL_UNIX} />
      <InstallLine label="Windows (PowerShell)" command={NODE_INSTALL_WINDOWS} />
      {nearby.length > 0 ? (
        <ul className="m-0 flex list-none flex-wrap gap-2 p-0">
          {nearby.map((d) => (
            <li key={d.machineId}>
              <Button
                disabled={busy !== null}
                onClick={() => void find(d.addrs)}
              >
                <span className="font-mono">{d.name}</span>
              </Button>
            </li>
          ))}
        </ul>
      ) : (
        <span className="text-xs text-zinc-500 dark:text-zinc-400">
          {found.isError
            ? "Couldn't look for machines on this network."
            : searchedLong
              ? "Nothing found on this network. Type the address instead: a computer with LunoPeak shows it under Share this machine; on a server, lunopeak-node status or its IP address works."
              : "Looking for machines on this network…"}
        </span>
      )}
      <form
        className="flex flex-wrap items-center gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          void find();
        }}
      >
        <span className={cn(fieldClass, "w-[260px]")}>
          <input
            value={addr}
            onChange={(e) => {
              setAddr(e.target.value);
              setProbe(null);
            }}
            placeholder="192.168.1.20 or build-box.local"
            spellCheck={false}
            autoCapitalize="off"
            aria-label="Machine address"
            className="min-w-0 flex-1 bg-transparent font-mono text-[12.5px] text-zinc-900 outline-none dark:text-zinc-100"
          />
        </span>
        <Button type="submit" disabled={!addr.trim() || busy !== null}>
          {busy === "find" ? "Looking…" : "Find"}
        </Button>
      </form>
      {probe && (
        <form
          className="flex flex-col gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            void pair();
          }}
        >
          <span className="text-xs text-zinc-600 dark:text-zinc-300">
            Found <span className="font-mono">{probe.name}</span> (LunoPeak {probe.version})
            {probe.alreadyPaired && ", already paired. Pairing again replaces it."}
            {probe.problem && (
              <span className="block text-rose-600 dark:text-rose-400">{probe.problem}</span>
            )}
            {!probe.pairingOpen && (
              <>
                . Run <code className="font-mono text-[11.5px]">lunopeak-node pair</code> there to get a code.
              </>
            )}
          </span>
          <span className="flex items-center gap-2">
            <span className={cn(fieldClass, "w-[120px]")}>
              <input
                value={code}
                onChange={(e) => setCode(e.target.value.replace(/[^0-9 ]/g, "").slice(0, 7))}
                placeholder="123 456"
                inputMode="numeric"
                autoFocus
                aria-label="Pairing code"
                className="min-w-0 flex-1 bg-transparent font-mono text-[13px] tracking-wider tabular-nums text-zinc-900 outline-none dark:text-zinc-100"
              />
            </span>
            <Button
              type="submit"
              variant="primary"
              disabled={code.replace(/\D/g, "").length !== 6 || busy !== null || !!probe.problem}
            >
              {busy === "pair" ? "Pairing…" : "Pair"}
            </Button>
          </span>
        </form>
      )}
      {error && <span className="text-xs text-rose-600 dark:text-rose-400">{error}</span>}
    </SettingBlock>
  );
}

// ─── Menu bar (system tray) ───────────────────────────────────────────────

const TRAY_PROVIDER_OPTIONS: ReadonlyArray<{ id: TrayPinnedProvider; label: string }> = [
  { id: "auto", label: "Highest" },
  { id: "claude", label: "Claude" },
  { id: "codex", label: "Codex" },
  { id: "cursor", label: "Cursor" },
];

const TRAY_WINDOW_OPTIONS: ReadonlyArray<{ id: TrayHeadlineWindow; label: string }> = [
  { id: "5h", label: "This session" },
  { id: "weekly", label: "This week" },
  { id: "fable", label: "Fable" },
];

/** Short window name the tray appends, mirroring `tray::headline_windows`. */
const TRAY_WINDOW_SHORT: Record<TrayHeadlineWindow, string> = {
  "5h": "5h",
  weekly: "Wk",
  fable: "Fable",
};

function MenuBarCategory({ s, update, platform }: { s: Settings; update: Update; platform: Platform }) {
  const t = s.tray;
  const setTray = (patch: Partial<Settings["tray"]>) =>
    update((cur) => ({ ...cur, tray: { ...cur.tray, ...patch } }));
  const titleOptions: ReadonlyArray<{ id: TrayTitleStyle; label: string }> = [
    { id: "off", label: "Icon only" },
    { id: "percent", label: "72%" },
    { id: "percentWindow", label: `72% ${TRAY_WINDOW_SHORT[t.headlineWindow]}` },
  ];

  return (
    <>
      <SettingsSection title={trayTitle(platform)}>
        <SettingRow
          label={`Show LunoPeak in the ${trayNoun(platform)}`}
          hint="A status icon with live usage and quick navigation."
          keywords="tray status icon"
          control={
            <Switch checked={t.enabled} onChange={(v) => setTray({ enabled: v })} ariaLabel="Show in the menu bar" />
          }
        />
      </SettingsSection>

      <SettingsSection title="What it shows" caption={`You can change these from the ${trayNoun(platform)} panel too.`}>
        {/* Windows draws no text beside tray icons; its tooltip already
            names each provider and window. */}
        {platform !== "windows" && (
          <SettingRow
            label="Show"
            hint="What appears beside the LunoPeak icon."
            keywords="menu bar text title percent icon only"
            dimmed={!t.enabled}
            below={
              <OptionSet
                value={t.titleStyle}
                options={titleOptions}
                onChange={(v) => setTray({ titleStyle: v })}
                ariaLabel="Menu bar text"
              />
            }
          />
        )}
        <SettingRow
          label="Percent for"
          hint="“Highest” follows whichever agent is closest to its limit."
          keywords="headline provider pinned"
          dimmed={!t.enabled}
          below={
            <OptionSet
              value={t.pinnedProvider}
              options={TRAY_PROVIDER_OPTIONS}
              onChange={(v) => setTray({ pinnedProvider: v })}
              ariaLabel="Percent for"
            />
          }
        />
        <SettingRow
          label="Which limit"
          hint="Fable falls back to This week when there’s no Fable limit."
          keywords="headline window 5h weekly session"
          dimmed={!t.enabled}
          below={
            <OptionSet
              value={t.headlineWindow}
              options={TRAY_WINDOW_OPTIONS}
              onChange={(v) => setTray({ headlineWindow: v })}
              ariaLabel="Which limit"
            />
          }
        />
      </SettingsSection>
    </>
  );
}

// ─── Alerts & budget ──────────────────────────────────────────────────────

function AlertsCategory({ s, update }: { s: Settings; update: Update }) {
  const alerts = s.usageAlerts;
  const budget = s.costBudget;
  const setAlerts = (patch: Partial<Settings["usageAlerts"]>) =>
    update((cur) => ({ ...cur, usageAlerts: { ...cur.usageAlerts, ...patch } }));
  const setBudget = (patch: Partial<Settings["costBudget"]>) =>
    update((cur) => ({ ...cur, costBudget: { ...cur.costBudget, ...patch } }));

  return (
    <>
      <SettingsSection title="Limit alerts" caption="Get a notification before you run out.">
        <SettingRow
          label="Warn me when a limit is nearly used"
          hint="Covers each agent’s 5-hour and weekly limits."
          keywords="usage alerts notification threshold"
          control={
            <Switch checked={alerts.enabled} onChange={(v) => setAlerts({ enabled: v })} ariaLabel="Usage alerts" />
          }
        />
        <SettingBlock keywords="warn at limit alert threshold percent">
          <PercentSlider
            value={alerts.thresholdPct}
            disabled={!alerts.enabled}
            onChange={(v) => setAlerts({ thresholdPct: v })}
          />
        </SettingBlock>
      </SettingsSection>

      <SettingsSection title="Spending budget" caption="Leave at $0 for no budget.">
        <SettingBlock keywords="spending budget cost per day daily per month monthly">
          <div className="flex flex-wrap gap-4">
            <BudgetInput label="Per day" value={budget.dailyUsd} onChange={(v) => setBudget({ dailyUsd: v })} />
            <BudgetInput label="Per month" value={budget.monthlyUsd} onChange={(v) => setBudget({ monthlyUsd: v })} />
          </div>
        </SettingBlock>
        <SettingBlock keywords="budget warn at threshold percent">
          <PercentSlider
            value={budget.alertThresholdPct}
            onChange={(v) => setBudget({ alertThresholdPct: v })}
          />
        </SettingBlock>
      </SettingsSection>
    </>
  );
}

function BudgetInput({ label, value, onChange }: { label: string; value: number; onChange: (v: number) => void }) {
  const input = useNumberDraft(value, onChange);
  return (
    <label className="flex flex-col gap-[5px]">
      <span className="text-xs text-zinc-500 dark:text-zinc-400">{label}</span>
      <span className={cn(fieldClass, "w-[140px] gap-[3px]")}>
        <span className="text-zinc-500 dark:text-zinc-400">$</span>
        <input
          type="number"
          min={0}
          step="1"
          {...input}
          className="min-w-0 flex-1 bg-transparent tabular-nums text-zinc-900 outline-none dark:text-zinc-100"
        />
      </span>
    </label>
  );
}

// ─── Appearance ───────────────────────────────────────────────────────────

const THEME_OPTIONS: ReadonlyArray<{ id: Settings["theme"]; label: string }> = [
  { id: "light", label: "Light" },
  { id: "dark", label: "Dark" },
  { id: "system", label: "Match system" },
];

const PLAN_USAGE_OPTIONS: ReadonlyArray<{ id: SidebarPlanUsage; label: string }> = [
  { id: "always", label: "Always" },
  { id: "close", label: "Only when one is close" },
  { id: "off", label: "Hide" },
];

/** Sections "Fold rarely used sections" folds: Agent setup and Backups. */
const RARE_SECTIONS = ["setup", "backups"];
const DEFAULT_FOLDED = sections.filter((x) => x.foldedByDefault).map((x) => x.id);

function AppearanceCategory({ s, update }: { s: Settings; update: Update }) {
  const [customizing, setCustomizing] = useState(false);
  const sidebar = s.sidebar ?? { planUsage: "always", foldedSections: DEFAULT_FOLDED };
  const folded = sidebar.foldedSections ?? DEFAULT_FOLDED;
  const foldRare = RARE_SECTIONS.every((id) => folded.includes(id));
  const setSidebar = (patch: (sb: Settings["sidebar"]) => Partial<Settings["sidebar"]>) =>
    update((cur) => {
      const sb = cur.sidebar ?? { planUsage: "always", foldedSections: DEFAULT_FOLDED };
      return { ...cur, sidebar: { ...sb, ...patch(sb) } };
    });
  const hiddenCount = s.hiddenSidebarItems.length;
  const customized = hiddenCount > 0 || s.sidebarOrder.length > 0;

  return (
    <>
      <SettingsSection title="Theme">
        <SettingRow
          label="Appearance"
          keywords="theme light dark system mode"
          below={
            <OptionSet
              value={s.theme}
              options={THEME_OPTIONS}
              onChange={(v) => update((cur) => ({ ...cur, theme: v }))}
              ariaLabel="Appearance"
            />
          }
        />
      </SettingsSection>

      <SettingsSection title="Sidebar">
        <SettingRow
          label="Plan usage in the sidebar"
          hint="Appears above Settings on every page except Home, which already shows limits. “Only when one is close” shows the card once any agent passes 70%."
          keywords="limits card"
          below={
            <OptionSet
              value={sidebar.planUsage}
              options={PLAN_USAGE_OPTIONS}
              onChange={(v) => setSidebar(() => ({ planUsage: v }))}
              ariaLabel="Plan usage in the sidebar"
            />
          }
        />
        <SettingRow
          label="Fold rarely used sections"
          hint="Agent setup and Backups start folded."
          keywords="collapse"
          control={
            <Switch
              checked={foldRare}
              onChange={(v) =>
                setSidebar((sb) => {
                  const rest = (sb.foldedSections ?? DEFAULT_FOLDED).filter((id) => !RARE_SECTIONS.includes(id));
                  return { foldedSections: v ? [...rest, ...RARE_SECTIONS] : rest };
                })
              }
              ariaLabel="Fold rarely used sections"
            />
          }
        />
        <SettingRow
          label="Sidebar items"
          hint={
            hiddenCount > 0
              ? `Hide pages you don’t use and change their order. ${hiddenCount} hidden now.`
              : "Hide pages you don’t use and change their order."
          }
          keywords="customize reorder hide show pages"
          control={
            <>
              {customized && (
                <Button
                  variant="ghost"
                  onClick={() => update((cur) => ({ ...cur, hiddenSidebarItems: [], sidebarOrder: [] }))}
                >
                  Reset
                </Button>
              )}
              <Button onClick={() => setCustomizing(true)}>Customize…</Button>
            </>
          }
        />
      </SettingsSection>

      {/* Mounted only while open so each visit starts from the saved layout. */}
      {customizing && (
        <SidebarCustomizer
          open
          hidden={s.hiddenSidebarItems}
          order={s.sidebarOrder}
          onClose={() => setCustomizing(false)}
          onSave={(nextHidden, nextOrder) =>
            update((cur) => ({ ...cur, hiddenSidebarItems: nextHidden, sidebarOrder: nextOrder }))
          }
        />
      )}
    </>
  );
}

// ─── Editors & terminal ───────────────────────────────────────────────────

const ASK_EACH_TIME = "__ask__";

function EditorsCategory({ s, update }: { s: Settings; update: Update }) {
  const available = useQuery(queries.availableEditors);
  const editors = filterEditorsForPlatform(available.data);
  const options = [
    { id: ASK_EACH_TIME, label: "Ask each time" },
    ...editors.map((ed) => ({ id: ed.id, label: ed.label })),
  ];

  return (
    <>
      <SettingsSection title="Editor">
        <SettingRow
          label="Open files and folders in"
          hint="You can still pick another editor from any Open menu."
          keywords={`default editor ${editors.map((e) => e.label).join(" ")}`}
          below={
            <OptionSet
              value={s.editor.defaultEditor ?? ASK_EACH_TIME}
              options={options}
              onChange={(v) =>
                update((cur) => ({
                  ...cur,
                  editor: { ...cur.editor, defaultEditor: v === ASK_EACH_TIME ? null : v },
                }))
              }
              ariaLabel="Default editor"
            />
          }
        />
      </SettingsSection>
      <TerminalCards settings={s} update={update} />
    </>
  );
}

// ─── Assistant ────────────────────────────────────────────────────────────

const PROVIDER_IDS: AssistantProvider[] = ["anthropic", "openai", "gemini", "xai", "ollama"];

const PROVIDER_KEY_URLS: Record<Exclude<AssistantProvider, "ollama">, string> = {
  anthropic: "https://console.anthropic.com/settings/keys",
  openai: "https://platform.openai.com/api-keys",
  gemini: "https://aistudio.google.com/apikey",
  xai: "https://console.x.ai",
};

const keyStore = (platform: Platform) =>
  platform === "macos" ? "your Keychain" : platform === "windows" ? "Credential Manager" : "your system keyring";

function AssistantCategory({ s, update, platform }: { s: Settings; update: Update; platform: Platform }) {
  const activeId = s.provider;
  const isOllama = activeId === "ollama";
  const models = PROVIDER_MODELS[activeId];
  const activeModel = isOllama
    ? s.defaultModel || DEFAULT_MODEL_FOR.ollama
    : models.some((m) => m.id === s.defaultModel)
      ? s.defaultModel
      : DEFAULT_MODEL_FOR[activeId];

  const selectProvider = (id: AssistantProvider) =>
    update((cur) => {
      const defaultModel =
        id === "ollama"
          ? (cur.provider === "ollama" && cur.defaultModel) || DEFAULT_MODEL_FOR.ollama
          : PROVIDER_MODELS[id].some((m) => m.id === cur.defaultModel)
            ? cur.defaultModel
            : DEFAULT_MODEL_FOR[id];
      return { ...cur, provider: id, defaultModel };
    });
  const setModel = (model: string) => update((cur) => ({ ...cur, defaultModel: model }));

  return (
    <SettingsSection title="Assistant" caption="Chat with your dev environment from the Assistant page.">
      <SettingRow
        label="Provider"
        keywords="anthropic openai gemini xai ollama ai llm"
        below={
          <OptionSet
            value={activeId}
            options={PROVIDER_IDS.map((id) => ({
              id,
              label: (
                <>
                  <ProviderIcon provider={id} size={12} />
                  {id === "ollama" ? "Ollama (local)" : PROVIDER_LABELS[id]}
                </>
              ),
            }))}
            onChange={selectProvider}
            ariaLabel="Assistant provider"
          />
        }
      />
      {isOllama ? (
        <OllamaConfig
          endpoint={s.ollamaEndpoint || DEFAULT_OLLAMA_ENDPOINT}
          activeModel={activeModel}
          onEndpointChange={(v) =>
            update((cur) => ({ ...cur, ollamaEndpoint: v.trim() || DEFAULT_OLLAMA_ENDPOINT }))
          }
          onModelChange={(model) =>
            // The probe can answer after another provider was picked.
            update((cur) => (cur.provider === "ollama" ? { ...cur, defaultModel: model } : cur))
          }
        />
      ) : (
        <>
          <SettingRow
            label="API key"
            hint={`Stored in ${keyStore(platform)}, only on this computer. Keys in your shell environment are picked up automatically.`}
            keywords="secret token"
            control={
              <Button variant="link" onClick={() => openExternal(PROVIDER_KEY_URLS[activeId])}>
                Get an API key ↗
              </Button>
            }
            below={
              <ApiKeyInput
                key={activeId}
                value={s.apiKeys[activeId] ?? ""}
                placeholder={KEY_PLACEHOLDERS[activeId]}
                onChange={(v) =>
                  update((cur) => ({ ...cur, apiKeys: { ...cur.apiKeys, [activeId]: v || null } }))
                }
              />
            }
          />
          <SettingRow
            label="Model"
            keywords={models.map((m) => m.label).join(" ")}
            below={<OptionSet value={activeModel} options={models} onChange={setModel} ariaLabel="Model" />}
          />
        </>
      )}
    </SettingsSection>
  );
}

function ApiKeyInput({
  value,
  placeholder,
  onChange,
}: {
  value: string;
  placeholder: string;
  onChange: (v: string) => void;
}) {
  const [reveal, setReveal] = useState(false);
  const paste = async () => {
    try {
      const text = await navigator.clipboard.readText();
      if (text) onChange(text.trim());
    } catch {
      // clipboard read denied — silent no-op
    }
  };

  return (
    <div className={cn(fieldClass, "max-w-[420px]")}>
      <input
        type={reveal ? "text" : "password"}
        value={value}
        placeholder={placeholder}
        onChange={(e) => onChange(e.target.value)}
        aria-label="API key"
        className="min-w-0 flex-1 bg-transparent font-mono text-[12.5px] text-zinc-700 outline-none placeholder:text-zinc-400 dark:text-zinc-300"
      />
      {value.trim() && <Pill tone="green">Saved</Pill>}
      <button
        type="button"
        onClick={() => setReveal((r) => !r)}
        className="text-zinc-500 transition-colors hover:text-zinc-800 dark:text-zinc-400 dark:hover:text-zinc-200"
        aria-label={reveal ? "Hide key" : "Show key"}
      >
        {reveal ? <EyeOff size={14} /> : <Eye size={14} />}
      </button>
      {!value.trim() && (
        <button
          type="button"
          onClick={() => void paste()}
          className="text-xs font-medium text-blue-700 hover:underline dark:text-blue-400"
        >
          Paste
        </button>
      )}
    </div>
  );
}

type OllamaStatus =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "ok"; models: OllamaModel[] }
  | { kind: "error"; message: string };

function OllamaConfig({
  endpoint,
  activeModel,
  onEndpointChange,
  onModelChange,
}: {
  endpoint: string;
  activeModel: string;
  onEndpointChange: (value: string) => void;
  onModelChange: (id: string) => void;
}) {
  const [draft, setDraft] = useState(endpoint);
  const [status, setStatus] = useState<OllamaStatus>({ kind: "idle" });

  const runProbe = async (target: string) => {
    setStatus({ kind: "checking" });
    const normalized = normalizeEndpoint(target);
    if (!(await pingOllama(normalized))) {
      setStatus({
        kind: "error",
        message: `Couldn't reach Ollama at ${normalized}. Start it with \`ollama serve\` and test again.`,
      });
      return;
    }
    try {
      const models = await listOllamaModels(normalized);
      setStatus({ kind: "ok", models });
      // The saved model may not be installed here (the default is a guess).
      const names = models.map((m) => m.name);
      if (names.length > 0 && !names.includes(activeModel)) {
        const tagged = `${activeModel}:latest`;
        onModelChange(names.includes(tagged) ? tagged : names[0]);
      }
    } catch (e) {
      setStatus({ kind: "error", message: e instanceof Error ? e.message : "Couldn't list models." });
    }
  };

  // Refetch whenever the *committed* endpoint changes (not on every keystroke).
  useEffect(() => {
    setDraft(endpoint);
    void runProbe(endpoint);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [endpoint]);

  const commit = () => {
    if (draft !== endpoint) onEndpointChange(draft);
    else void runProbe(endpoint);
  };

  return (
    <>
      <SettingRow
        label="Endpoint"
        hint="Ollama runs on this computer, so there's no key. Change this if it listens on another port or host."
        keywords="ollama url host port local"
        control={
          <Button variant="link" onClick={() => openExternal("https://ollama.com/download")}>
            Install Ollama ↗
          </Button>
        }
        below={
          <div className={cn(fieldClass, "max-w-[420px]")}>
            <input
              type="text"
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onBlur={commit}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  commit();
                }
              }}
              placeholder={KEY_PLACEHOLDERS.ollama}
              aria-label="Ollama endpoint"
              className="min-w-0 flex-1 bg-transparent font-mono text-[12.5px] text-zinc-900 outline-none placeholder:text-zinc-400 dark:text-zinc-100"
            />
            <button
              type="button"
              onClick={() => void runProbe(draft || endpoint)}
              disabled={status.kind === "checking"}
              className="inline-flex items-center gap-1 text-xs font-medium text-blue-700 hover:underline disabled:opacity-50 dark:text-blue-400"
            >
              <RefreshCw size={11} className={cn(status.kind === "checking" && "animate-spin")} />
              {status.kind === "checking" ? "Testing…" : "Test"}
            </button>
          </div>
        }
      />
      <SettingRow
        label="Model"
        hint="Read live from your Ollama install."
        keywords="ollama model"
        control={
          status.kind === "ok" ? (
            <Pill tone="green">{status.models.length} installed</Pill>
          ) : status.kind === "error" ? (
            <Pill tone="rose">Not reachable</Pill>
          ) : null
        }
        below={<OllamaModelList status={status} activeModel={activeModel} onPick={onModelChange} />}
      />
    </>
  );
}

function OllamaModelList({
  status,
  activeModel,
  onPick,
}: {
  status: OllamaStatus;
  activeModel: string;
  onPick: (id: string) => void;
}) {
  const note = "m-0 text-xs text-zinc-500 dark:text-zinc-400";
  if (status.kind === "checking" || status.kind === "idle") {
    return <p className={note}>Loading installed models…</p>;
  }
  if (status.kind === "error") return <p className={note}>{status.message}</p>;
  if (status.models.length === 0) {
    return (
      <p className={note}>
        No models pulled yet. Try <span className="font-mono">ollama pull llama3.2</span>.
      </p>
    );
  }
  return (
    <OptionSet
      value={activeModel}
      options={status.models.map((m) => ({ id: m.name, label: m.name }))}
      onChange={onPick}
      ariaLabel="Ollama model"
    />
  );
}

// ─── Help & about ─────────────────────────────────────────────────────────

type Particle = {
  id: number;
  x: number;
  y: number;
  dx: number;
  dy: number;
  rotate: number;
  duration: number;
  kind: "burst" | "heart";
  // burst: solid-color confetti rectangle; heart: emoji glyph
  color?: string;
  width?: number;
  height?: number;
  emoji?: string;
};

const CONFETTI_COLORS = [
  "#ef4444",
  "#f59e0b",
  "#eab308",
  "#22c55e",
  "#06b6d4",
  "#3b82f6",
  "#8b5cf6",
  "#ec4899",
  "#00f5d4",
] as const;

function AboutCategory({ s, platform }: { s: Settings; platform: Platform }) {
  const year = new Date().getFullYear();
  const version = useAppVersion();
  const updates = useUpdateCheck(s.general.checkUpdates);
  const [particles, setParticles] = useState<Particle[]>([]);
  const idRef = useRef(0);
  const lastEmitRef = useRef(0);

  const burstFromLogo = (e: React.MouseEvent<HTMLButtonElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const cx = rect.left + rect.width / 2;
    const cy = rect.top + rect.height / 2;
    const count = 40;
    const items: Particle[] = Array.from({ length: count }, (_, i) => {
      const angle = (Math.PI * 2 * i) / count + Math.random() * 0.4;
      const dist = 80 + Math.random() * 100;
      const duration = 900 + Math.random() * 500;
      return {
        id: idRef.current++,
        x: cx,
        y: cy,
        dx: Math.cos(angle) * dist,
        dy: Math.sin(angle) * dist - 30,
        rotate: (Math.random() - 0.5) * 720,
        duration,
        kind: "burst",
        color: CONFETTI_COLORS[Math.floor(Math.random() * CONFETTI_COLORS.length)],
        width: 6 + Math.random() * 6,
        height: 3 + Math.random() * 3,
      };
    });
    setParticles((prev) => [...prev, ...items]);
    const ids = new Set(items.map((p) => p.id));
    window.setTimeout(() => setParticles((prev) => prev.filter((p) => !ids.has(p.id))), 1500);
  };

  const trailHeart = (clientX: number, clientY: number) => {
    const now = performance.now();
    if (now - lastEmitRef.current < 70) return;
    lastEmitRef.current = now;
    const id = idRef.current++;
    const item: Particle = {
      id,
      x: clientX,
      y: clientY,
      dx: (Math.random() - 0.5) * 30,
      dy: -50 - Math.random() * 30,
      rotate: (Math.random() - 0.5) * 60,
      duration: 900,
      emoji: "💗",
      kind: "heart",
    };
    setParticles((prev) => [...prev, item]);
    window.setTimeout(() => setParticles((prev) => prev.filter((p) => p.id !== id)), 1000);
  };

  const exportLog = async () => {
    const payload = {
      app: "LunoPeak",
      version,
      exportedAt: new Date().toISOString(),
      platform: typeof navigator !== "undefined" ? navigator.userAgent : "unknown",
      settings: {
        ...s,
        apiKeys: { anthropic: "***", openai: "***", gemini: "***", xai: "***" },
      },
    };
    const json = JSON.stringify(payload, null, 2);
    const stamp = new Date().toISOString().replace(/[:.]/g, "-");
    const defaultName = `lunopeak-diagnostics-${stamp}.json`;

    try {
      if (isTauri()) {
        const path = await save({
          title: "Export diagnostics log",
          defaultPath: defaultName,
          filters: [{ name: "JSON", extensions: ["json"] }],
        });
        if (!path) return;
        await api.writeDiagnosticsLog(path, json);
        toast.success("Diagnostics exported", path);
        return;
      }
      const blob = new Blob([json], { type: "application/json" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = defaultName;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      toast.success("Diagnostics exported", defaultName);
    } catch (e) {
      toast.error("Couldn't export diagnostics", e instanceof Error ? e.message : String(e));
    }
  };

  const machine = platform === "macos" ? "this Mac" : "this computer";

  return (
    <>
      <SettingBlock
        keywords="version about lunopeak check for updates what's new release"
        className="flex items-center gap-3.5 rounded-xl border border-black/[0.07] bg-white p-4 dark:border-white/[0.08] dark:bg-white/[0.035]"
      >
        <button
          type="button"
          onClick={burstFromLogo}
          aria-label="LunoPeak"
          className="shrink-0 rounded-[11px] transition-transform hover:scale-105 active:scale-95"
        >
          <img src="/app-icon.png" alt="" aria-hidden className="size-12 rounded-[11px]" />
        </button>
        <div className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="text-[15px] font-semibold text-zinc-900 dark:text-zinc-50">LunoPeak {version}</span>
          <span className={cn("text-[12.5px]", updates.toneClass)}>{updates.text}</span>
        </div>
        <Button onClick={() => void updates.check()} disabled={updates.checking}>
          Check for updates
        </Button>
        <Button onClick={() => useUpdateStore.getState().setWhatsNewOpen(true)}>What’s new</Button>
      </SettingBlock>

      <SettingsSection title="Help" caption="Stuck, or something isn’t working?">
        <LinkRow
          icon={HelpCircle}
          label="Questions and answers"
          hint="Common questions about limits, costs and setup"
          onClick={() => openExternal("https://lunopeak.com/#faq")}
        />
        <LinkRow
          icon={Bug}
          label="Report a problem"
          hint="Opens a new issue on GitHub"
          onClick={() => openExternal(`${REPO_URL}/issues/new`)}
        />
        <LinkRow
          icon={Lightbulb}
          label="Suggest a feature"
          hint="Share an idea with the developer"
          onClick={() => openExternal(`${REPO_URL}/issues/new?labels=idea`)}
        />
        <SettingRow
          label="Export diagnostics log"
          hint="Attach it to a bug report. API keys are removed."
          keywords="debug logs support"
          leading={<IconTile icon={FileText} />}
          control={<Button onClick={() => void exportLog()}>Export…</Button>}
        />
      </SettingsSection>

      <SettingsSection title="Privacy">
        <SettingBlock keywords="privacy telemetry account sync data" className="flex gap-3 py-3.5">
          <IconTile icon={ShieldCheck} tone="green" />
          <p className="m-0 flex-1 text-[13px] leading-[1.55] text-zinc-700 text-pretty dark:text-zinc-300">
            No account, no cloud sync and no telemetry. LunoPeak reads files on {machine} and only goes online
            to services you already use: Anthropic, ChatGPT and Cursor for plan limits, their public status pages,
            GitHub for pull requests and updates, and your AI provider if you use the Assistant. The privacy policy
            lists every connection.
          </p>
        </SettingBlock>
        <LinkRow
          icon={ShieldCheck}
          label="Privacy policy"
          hint="lunopeak.com/privacy"
          onClick={() => openExternal("https://lunopeak.com/privacy")}
        />
      </SettingsSection>

      <SettingsSection title="LunoPeak">
        <LinkRow icon={Globe} label="Website" hint="lunopeak.com" onClick={() => openExternal("https://lunopeak.com")} />
        <LinkRow
          icon={FileText}
          label="Release notes"
          hint="Every version and what changed"
          onClick={() => openExternal(RELEASES_URL)}
        />
        <LinkRow icon={Github} label="Source code" hint="github.com/idevtim/lunopeak" onClick={() => openExternal(REPO_URL)} />
      </SettingsSection>

      <SettingsSection
        title="Support development"
        caption="LunoPeak is free and will stay free. If it helps you, you can chip in."
      >
        <LinkRow
          icon={Heart}
          label="Sponsor on GitHub"
          hint="Monthly or one-time"
          onClick={() => openExternal("https://github.com/sponsors/idevtim")}
          onMouseMove={(e) => trailHeart(e.clientX, e.clientY)}
        />
        <LinkRow
          icon={Coffee}
          label="Buy Me a Coffee"
          hint="A one-time thank-you"
          onClick={() => openExternal("https://www.buymeacoffee.com/idevtim")}
        />
      </SettingsSection>

      <SettingBlock keywords="made by timothy murphy author copyright" className="px-0.5 py-0">
        <span className="text-xs text-zinc-400">
          Made by{" "}
          <button
            type="button"
            onClick={() => openExternal("https://www.idevtim.com")}
            className="text-zinc-500 underline-offset-2 hover:underline dark:text-zinc-400"
          >
            Timothy Murphy
          </button>{" "}
          · © {year} LunoPeak
        </span>
      </SettingBlock>

      {particles.length > 0 &&
        createPortal(
          <div className="pointer-events-none fixed inset-0 z-50">
            {particles.map((p) => (
              <span
                key={p.id}
                className={cn("lp-particle", p.kind === "burst" ? "lp-particle-burst" : "lp-particle-heart")}
                style={
                  {
                    left: p.x,
                    top: p.y,
                    animationDuration: `${p.duration}ms`,
                    "--lp-dx": `${p.dx}px`,
                    "--lp-dy": `${p.dy}px`,
                    "--lp-rot": `${p.rotate}deg`,
                    ...(p.kind === "burst"
                      ? {
                          width: p.width,
                          height: p.height,
                          background: p.color,
                          borderRadius: 1,
                          boxShadow: `0 0 4px ${p.color}80`,
                        }
                      : {}),
                  } as CSSProperties
                }
              >
                {p.kind === "heart" ? p.emoji : null}
              </span>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}

/** Strip trailing separators; Windows paths compare case-insensitively. */
function normPath(p: string): string {
  const t = p.replace(/[\\/]+$/, "");
  return /^[a-z]:|\\/i.test(t) ? t.toLowerCase() : t;
}

/** Whether `child` is a folder inside `parent` (not `parent` itself). */
function isInside(child: string, parent: string): boolean {
  const c = normPath(child);
  const p = normPath(parent);
  return c.startsWith(`${p}/`) || c.startsWith(`${p}\\`);
}

/** `child`'s path below `parent`: "/a/Sites/old" under "/a/Sites" → "old". */
function relativeTo(child: string, parent: string): string {
  return child.replace(/[\\/]+$/, "").slice(parent.replace(/[\\/]+$/, "").length + 1);
}
