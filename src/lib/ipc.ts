// Typed wrappers around every Tauri command and cross-window event.

import { invoke } from "@tauri-apps/api/core";
import { emit, listen, type UnlistenFn } from "@tauri-apps/api/event";
import { t } from "../i18n";
import type {
  UsbDrive,
  AccountStatus,
  AppEntry,
  AppAudio,
  AppHit,
  StartPin,
  BrightnessDisplay,
  ClipItem,
  MicState,
  RecentItem,
  SunTimes,
  SystemDetails,
  TopProcesses,
  PathHit,
  TrayAction,
  TrayIcon,
  TrayOutcome,
  AudioState,
  DockLayout,
  DockPosition,
  LayoutItem,
  MediaState,
  ProviderId,
  ProviderResult,
  GeoPlace,
  Mosque,
  ScreenTimeDay,
  Settings,
  TaskbarMode,
  TelemetrySample,
  Todo,
  ToastSpec,
  WindowPreview,
} from "../types/winglass";

export type HitRect = [number, number, number, number];

export const secondaryDock = new URLSearchParams(globalThis.location?.search).has("secondary");

export function findStartPin(pins: StartPin[], target: string): StartPin | undefined {
  const path = target.toLowerCase();
  return pins.find((pin) => pin.target.toLowerCase() === path || pin.exe?.toLowerCase() === path);
}

const HIDDEN_START_PINS = "winglass:hidden-start-pins";

function hiddenStartPins(): string[] {
  try {
    const keys: unknown = JSON.parse(localStorage.getItem(HIDDEN_START_PINS) ?? "[]");
    return Array.isArray(keys) ? keys.filter(k => typeof k === "string") : [];
  } catch {
    return [];
  }
}

async function listStartPins(): Promise<StartPin[]> {
  const pins = await invoke<StartPin[]>("list_start_pins");
  const hidden = new Set(hiddenStartPins());
  return pins.filter(pin => !hidden.has(pin.target.toLowerCase()));
}

async function changeStartPin(command: "pin_app" | "unpin_app", target: string): Promise<void> {
  if (command === "pin_app" && hiddenStartPins().length) {
    const pin = findStartPin(await invoke<StartPin[]>("list_start_pins"), target);
    if (pin) {
      localStorage.setItem(HIDDEN_START_PINS, JSON.stringify(hiddenStartPins().filter(k => k !== pin.target.toLowerCase())));
      return;
    }
  }
  try {
    await invoke(command, { target });
  } catch (error) {
    if (command === "unpin_app" && errorMessage(error) === "start-unpin-local") {
      localStorage.setItem(HIDDEN_START_PINS, JSON.stringify([...new Set([...hiddenStartPins(), target.toLowerCase()])]));
      void ipc.pushToast({ id: "local-unpin", kind: "system", title: t("apps.localUnpin") }).catch(() => undefined);
      return;
    }
    if (errorMessage(error) !== "start-pin-manual") throw error;
    const title = t(command === "pin_app" ? "apps.pin" : "apps.unpin");
    const subtitle = t("apps.pinInExplorer");
    await ipc.pushToast({ id: "start-pin-manual", kind: "system", title, subtitle }).catch(() => undefined);
    throw new Error(subtitle);
  }
}

export const ipc = {
  getSettings: () => invoke<Settings>("get_settings"),
  updateSettings: (settings: Settings) => invoke<Settings>("update_settings", { settings }),
  getDockLayout: () => invoke<DockLayout>("get_dock_layout"),
  geocodeCity: (query: string, language: string) => invoke<GeoPlace[]>("geocode_city", { query, language }),
  searchMawaqitMosques: (query: string) => invoke<Mosque[]>("search_mawaqit_mosques", { query }),
  notifyNative: (title: string, body: string) => invoke<void>("notify_native", { title, body }),
  addLocalEvent: (title: string, start: string, end: string) => invoke<void>("add_local_event", { title, start, end }),
  deleteLocalEvent: (uid: string) => invoke<void>("delete_local_event", { uid }),
  /** `rects` in CSS px; `cssWidth` = window.innerWidth (the backend derives the real scale from it). */
  setHitRegions: (rects: HitRect[], captureAll: boolean, hold: boolean, cssWidth: number) =>
    invoke<void>("set_hit_regions", { rects, captureAll, hold, cssWidth }),
  snapDockToCursor: () => invoke<DockPosition>("snap_dock_to_cursor"),
  setDockPosition: (position: DockPosition) => invoke<void>("set_dock_position", { position }),
  setTaskbarMode: (mode: TaskbarMode) => invoke<void>("set_taskbar_mode", { mode }),
  restoreTaskbarAndQuit: () => invoke<void>("restore_taskbar_and_quit"),
  openWindow: (label: "picker" | "settings" | "setup" | "mini-player", tab?: string) => invoke<void>("open_window", { label, tab: tab ?? null }),
  closeWindow: async (label: "picker" | "settings" | "setup" | "mini-player") => {
    // Closing our own window: play the CSS exit (index.css, data-closing) before it is destroyed.
    const root = document.documentElement;
    if (root.dataset.window === label && root.dataset.closing !== "true") {
      root.dataset.closing = "true";
      const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      await new Promise((r) => window.setTimeout(r, reduce ? 90 : 170));
    }
    return invoke<void>("close_window", { label });
  },

  setGlassRect: (rect: HitRect) => invoke<void>("set_glass_rect", { rect }),
  overlayReady: () => invoke<void>("overlay_ready"),
  /** Show a WinGlass toast; the backend creates the toast window on demand. */
  pushToast: (spec: ToastSpec) => invoke<void>("push_toast", { spec }),
  toastTakePending: () => invoke<ToastSpec[]>("toast_take_pending"),
  toastIdle: () => invoke<void>("toast_idle"),
  /** This window shows live telemetry (a hardware tile, Quick Toggles, the Windows menu) or no longer does. */
  setTelemetryDemand: (wanted: boolean) => invoke<void>("set_telemetry_demand", { wanted }),
  getGlassStatus: () => invoke<string>("get_glass_status"),
  /** The signed-in user's display name, as the Windows Start menu shows it. */
  userDisplayName: () => invoke<string>("user_display_name"),
  /** The Start menu card's rect (CSS px) while open, null once closed: the desktop behind it is captured. */
  setMenuBackdrop: (rect: [number, number, number, number] | null) => invoke<void>("set_menu_backdrop", { rect, cssWidth: window.innerWidth }),

  listApps: () => invoke<AppEntry[]>("list_apps"),
  listStartPins,
  nightLightState: () => invoke<boolean>("night_light_state"),
  setNightLight: (on: boolean) => invoke<boolean>("set_night_light", { on }),
  getAppIcon: (key: string) => invoke<string | null>("get_app_icon", { key }),
  /** `icon`: the dock icon's screen rect [l, t, r, b] in physical px, for the genie minimize / restore. */
  activateWindow: (hwnd: number, icon?: [number, number, number, number]) => invoke<void>("activate_window", { hwnd, icon: icon ?? null }),
  /** Each dock-listed window's icon rect (screen px): target of the title-bar minimize genie. */
  setDockIconRects: (icons: [number, [number, number, number, number]][]) => invoke<void>("set_dock_icon_rects", { icons }),
  getAppWindowPreviews: (appId: string) => invoke<WindowPreview[]>("get_app_window_previews", { appId }),
  focusAppWindow: (hwnd: number) => invoke<void>("focus_app_window", { hwnd }),
  closeAppWindow: (hwnd: number) => invoke<void>("close_app_window", { hwnd }),
  launchApp: (path: string) => invoke<void>("launch_app", { path }),
  openFilesWith: (path: string, files: string[]) => invoke<void>("open_files_with", { path, files }),
  pinApp: (target: string) => changeStartPin("pin_app", target),
  unpinApp: (target: string) => changeStartPin("unpin_app", target),
  canReveal: (path: string) => /^[a-z]:\\.*\.(exe|lnk|url)$/i.test(path),
  revealApp: (path: string) => invoke<void>("reveal_app", { path }),
  openTarget: (target: string) => invoke<void>("open_target", { target }),
  searchInstalledApps: (query: string) => invoke<AppHit[]>("search_installed_apps", { query }),

  audioState: () => invoke<AudioState>("audio_state"),
  audioSetVolume: (volume: number) => invoke<AudioState>("audio_set_volume", { volume: Math.round(Math.min(100, Math.max(0, volume))) }),
  audioStep: (delta: number) => invoke<AudioState>("audio_step", { delta }),
  /** null toggles. */
  audioSetMute: (muted: boolean | null) => invoke<AudioState>("audio_set_mute", { muted }),
  audioSetDevice: (id: string) => invoke<AudioState>("audio_set_device", { id }),
  getAudioSessions: () => invoke<AppAudio[]>("get_audio_sessions"),
  setAppVolume: (pid: number, volume: number) => invoke<AppAudio[]>("set_app_volume", { pid, volume: Math.round(Math.min(100, Math.max(0, volume))) }),
  setAppMute: (pid: number, muted: boolean) => invoke<AppAudio[]>("set_app_mute", { pid, muted }),

  completePath: (query: string) => invoke<PathHit[]>("complete_path", { query }),
  openPath: (path: string) => invoke<void>("open_path", { path }),
  getBrightness: () => invoke<BrightnessDisplay[]>("get_brightness"),
  setBrightness: (id: string, percent: number) => invoke<BrightnessDisplay>("set_brightness", { id, percent: Math.round(Math.min(100, Math.max(0, percent))) }),

  getTrayIcons: () => invoke<TrayIcon[]>("get_tray_icons"),
  trayIconAction: (id: string, action: TrayAction) => invoke<TrayOutcome>("tray_icon_action", { id, action }),

  mediaState: () => invoke<MediaState>("media_state"),
  mediaCommand: (action: "toggle" | "pause" | "play" | "next" | "previous") => invoke<void>("media_command", { action }),
  mediaPause: () => invoke<void>("media_pause"),
  mediaOpenSource: () => invoke<string>("media_open_source"),
  mediaSeek: (positionMs: number) => invoke<void>("media_seek", { positionMs: Math.max(0, Math.round(positionMs)) }),

  /** Starts the clipboard listener on first call. */
  clipboardList: () => invoke<ClipItem[]>("clipboard_list"),
  /** "pasted" into the last focused app, or "copied" when there was none. */
  clipboardPaste: (id: number) => invoke<"pasted" | "copied">("clipboard_paste", { id }),
  clipboardPin: (id: number, pinned: boolean) => invoke<ClipItem[]>("clipboard_pin", { id, pinned }),
  clipboardDelete: (id: number) => invoke<ClipItem[]>("clipboard_delete", { id }),
  clipboardClear: () => invoke<ClipItem[]>("clipboard_clear"),
  systemDetails: () => invoke<SystemDetails>("system_details"),
  micState: () => invoke<MicState>("mic_state"),
  micSetMute: (muted: boolean) => invoke<MicState>("mic_set_mute", { muted }),
  topProcesses: () => invoke<TopProcesses>("top_processes"),
  recentFiles: () => invoke<RecentItem[]>("recent_files"),
  /** Only paths from `recentFiles`; programs and scripts are revealed, never run. */
  openRecent: (path: string) => invoke<void>("open_recent", { path }),
  sunTimes: () => invoke<SunTimes>("sun_times"),

  getScreenTime: (day?: string) => invoke<ScreenTimeDay>("get_screen_time", { day: day ?? null }),
  setRadio: (kind: "wifi" | "bluetooth", on: boolean) => invoke<void>("set_radio", { kind, on }),
  setHotspot: (on: boolean) => invoke<void>("set_hotspot", { on }),
  cycleKeyboardLayout: () => invoke<void>("cycle_keyboard_layout"),
  /** Restart / shutdown must be confirmed in the UI first. */
  openWinxItem: (id: string) => invoke<void>("open_winx_item", { id }),
  powerAction: (action: "lock" | "sleep" | "hibernate" | "restart" | "shutdown") => invoke<void>("power_action", { action }),

  getProviders: () => invoke<ProviderResult[]>("get_providers"),
  refreshProvider: (id: ProviderId) => invoke<ProviderResult>("refresh_provider", { id }),
  setSecret: (name: string, value: string) => invoke<string[]>("set_secret", { name, value }),
  getSecretNames: () => invoke<string[]>("get_secret_names"),
  accountStatus: (provider: AccountStatus["provider"]) => invoke<AccountStatus>("account_status", { provider }),
  accountLogin: (provider: AccountStatus["provider"]) => invoke<void>("account_login", { provider }),

  getLayout: () => invoke<LayoutItem[] | null>("get_layout"),
  saveLayout: (layout: LayoutItem[]) => invoke<void>("save_layout", { layout }),
  getNote: (id: string) => invoke<string>("get_note", { id }),
  saveNote: (id: string, content: string) => invoke<void>("save_note", { id, content }),
  listTodos: (list: string) => invoke<Todo[]>("list_todos", { list }),
  addTodo: (list: string, text: string) => invoke<Todo[]>("add_todo", { list, text }),
  setTodoDone: (list: string, id: number, done: boolean) => invoke<Todo[]>("set_todo_done", { list, id, done }),
  deleteTodo: (list: string, id: number) => invoke<Todo[]>("delete_todo", { list, id }),
  clearDoneTodos: (list: string) => invoke<Todo[]>("clear_done_todos", { list }),
  usbDrives: () => invoke<UsbDrive[]>("usb_drives"),
  usbEject: (id: string) => invoke<void>("usb_eject", { id }),
  /** Raw bytes over IPC (no JSON number array); returns the stored file name. */
  mediaFrameSave: (bytes: Uint8Array, ext: string, replace: string | null) =>
    invoke<string>("media_frame_save", bytes, { headers: { "x-ext": ext, "x-replace": replace ?? "" } }),
  mediaFrameDelete: (name: string) => invoke<void>("media_frame_delete", { name }),
};

/** Events crossing window boundaries. */
export interface AppEvents {
  "settings:changed": Settings;
  "dock:position-changed": DockPosition;
  "dock:layout": DockLayout;
  "dock:fullscreen": boolean;
  /** Dock auto-hidden (pointer left); only the dock window slides away for it. */
  "dock:autohide": boolean;
  "layout:changed": { source: string; layout: LayoutItem[] };
  "provider:update": ProviderResult;
  "telemetry:sample": TelemetrySample;
  "media:state": MediaState;
  "clipboard:changed": ClipItem[];
  "audio:state": AudioState;
  "account:connected": AccountStatus;
  "glass:frame": number;
  "glass:panel": number;
  "apps:foreground": number;
  "start:toggle": null;
  /** A volume arrived or was removed (USB widget re-lists). */
  "usb:changed": null;
  /** The launcher index changed (app installed / removed); payload = app count. */
  "apps-index-updated": number;
  "toast:push": ToastSpec;
  "settings:navigate": string;
  "automation:test": { rule: "preMeetingPause" | "aiLimitWarning" | "revenueMilestone" | "renewalReminder" };
  "automation:test-result": { rule: string; ok: boolean; message: string };
  "automation:reset": null;
  /** The floating music player stopped moving: its outer rect, screen physical px (the dock checks for a drop). */
  "miniplayer:dropped": { x: number; y: number; width: number; height: number };
  /** The dock took the floating player back (it was dropped on the bar). */
  "miniplayer:attach": null;
  /** The music tile was pulled out of the bar: detach it into the floating player. */
  "miniplayer:detach": null;
}

export function on<K extends keyof AppEvents>(event: K, handler: (payload: AppEvents[K]) => void): Promise<UnlistenFn> {
  return listen<AppEvents[K]>(event, (e) => handler(e.payload));
}

export function broadcast<K extends keyof AppEvents>(event: K, payload: AppEvents[K]): Promise<void> {
  return emit(event, payload);
}

/** Subscribe inside a React effect: returns a cleanup that handles the async unlisten. */
export function subscribe<K extends keyof AppEvents>(event: K, handler: (payload: AppEvents[K]) => void): () => void {
  let disposed = false;
  let unlisten: UnlistenFn | null = null;
  void on(event, handler).then((fn) => {
    if (disposed) fn();
    else unlisten = fn;
  });
  return () => {
    disposed = true;
    if (unlisten) unlisten();
  };
}

export function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return JSON.stringify(err);
}
