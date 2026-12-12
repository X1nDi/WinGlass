// Window router: ?window=dock | toast | picker | settings | setup
// `dock` lives for the whole session; `toast` (first toast .. last fade), `picker`, `settings` and `setup` are created on demand
// by the backend and destroyed when closed (see window_manager::open_modal).

import { lazy, Suspense, useEffect } from "react";
import { AutomationEngine } from "./engine/AutomationEngine";
import { startHub } from "./engine/DataHub";
import { applyTheme } from "./engine/ThemeEngine";
import { I18nProvider, normalizeLang } from "./i18n";
import { isMiniPlayerDetached, MiniPlayer } from "./widgets/MediaController";
import { useSettings } from "./lib/hooks";
import { setTimeFormat } from "./lib/format";
import { broadcast, ipc, secondaryDock, subscribe } from "./lib/ipc";

// One chunk per window: each WebView2 renderer parses and keeps only the code it shows (the toast
// window no longer carries Settings, the widget registry or the motion studio).
const DockContainer = lazy(() => import("./components/DockContainer").then((m) => ({ default: m.DockContainer })));
const MotionVideoStudio = lazy(() => import("./components/MotionVideoStudio").then((m) => ({ default: m.MotionVideoStudio })));
const SettingsModal = lazy(() => import("./components/SettingsModal").then((m) => ({ default: m.SettingsModal })));
const SetupWizard = lazy(() => import("./components/SetupWizard").then((m) => ({ default: m.SetupWizard })));
const ToastOverlay = lazy(() => import("./components/ToastOverlay").then((m) => ({ default: m.ToastOverlay })));
const WidgetPickerModal = lazy(() => import("./components/WidgetPickerModal").then((m) => ({ default: m.WidgetPickerModal })));

export type WindowKind = "dock" | "toast" | "picker" | "settings" | "setup" | "mini-player" | "motion";

export function currentWindow(): WindowKind {
  const w = new URLSearchParams(window.location.search).get("window");
  if (w?.startsWith("motio")) return "motion";
  if (w === "toast" || w === "picker" || w === "settings" || w === "setup" || w === "mini-player" || w === "motion") return w;
  const isTauri = typeof window !== "undefined" && ("__TAURI_INTERNALS__" in window || "__TAURI__" in window);
  if (!isTauri && w !== "dock") return "motion";
  return "dock";
}

function useThemeSync(): void {
  const settings = useSettings();
  useEffect(() => {
    if (settings) applyTheme(settings.theme, settings.size, settings.accent);
    // « Mode économie »: CSS holds looping decorations still (index.css `html[data-eco]`).
    if (settings) document.documentElement.dataset.eco = String(settings.ecoMode);
  }, [settings]);
}

function DockWindow() {
  // First launch: the Setup Wizard opens once settings say it was never finished.
  const needsSetup = useSettings()?.hasCompletedSetup === false;
  useEffect(() => {
    if (needsSetup) void ipc.openWindow("setup").catch(() => undefined);
  }, [needsSetup]);
  // The music player was left detached last session: bring its floating window back.
  useEffect(() => {
    if (isMiniPlayerDetached()) void ipc.openWindow("mini-player").catch(() => undefined);
  }, []);
  useEffect(() => {
    const stopHub = startHub({ calendarTicks: true });
    const stopEngine = AutomationEngine.start();
    const offTest = subscribe("automation:test", ({ rule }) => {
      const result = AutomationEngine.test(rule);
      void broadcast("automation:test-result", { rule, ...result });
    });
    const offReset = subscribe("automation:reset", () => AutomationEngine.resetHistory());
    return () => {
      offTest();
      offReset();
      stopEngine();
      stopHub();
    };
  }, []);
  return <DockContainer />;
}

function PlainWindow(props: { children: React.ReactNode }) {
  useEffect(() => startHub(), []);
  return <>{props.children}</>;
}

function WindowContent({ kind }: { kind: WindowKind }) {
  switch (kind) {
    case "toast":
      return (
        <PlainWindow>
          <ToastOverlay />
        </PlainWindow>
      );
    case "picker":
      return (
        <PlainWindow>
          <WidgetPickerModal />
        </PlainWindow>
      );
    case "settings":
      return (
        <PlainWindow>
          <SettingsModal />
        </PlainWindow>
      );
    case "setup":
      return (
        <PlainWindow>
          <SetupWizard />
        </PlainWindow>
      );
    case "mini-player":
      return (
        <PlainWindow>
          <MiniPlayer />
        </PlainWindow>
      );
    case "motion":
      return <MotionVideoStudio />;
    default:
      return secondaryDock ? <PlainWindow><DockContainer /></PlainWindow> : <DockWindow />;
  }
}

export default function App() {
  useThemeSync();
  const settings = useSettings();
  // Formatters are also used during render, so update their shared preference before children read it.
  setTimeFormat(settings?.timeFormat);
  const kind = currentWindow();
  useEffect(() => {
    document.documentElement.dataset.window = kind;
    // The backend keeps dock/toast hidden until the page is up (a cold WebView2 at boot would show
    // opaque rectangles). Not rAF: a hidden webview never draws a frame.
    if (kind === "dock" || kind === "toast") void ipc.overlayReady().catch(() => {});
    // Native context menu would look foreign in every winglass window.
    const block = (e: MouseEvent) => {
      if (!(e.target as HTMLElement).closest("input, textarea")) e.preventDefault();
    };
    window.addEventListener("contextmenu", block);
    return () => window.removeEventListener("contextmenu", block);
  }, [kind]);

  // French until settings arrive (it is the first-launch default); switches live afterwards.
  return (
    <I18nProvider lang={normalizeLang(settings?.language)}>
      <Suspense fallback={null}>
        <WindowContent kind={kind} />
      </Suspense>
    </I18nProvider>
  );
}
