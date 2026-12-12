// The floating capsule: horizontal wheel scrolling with inertia, pointer drag-and-drop reordering
// with spring transitions (persisted to SQLite), vertical drag to snap between the top and bottom
// screen edges, fullscreen slide-away, liquid-glass backdrop, and the right-click menu.

import {
  Activity,
  FolderOpen,
  Languages,
  Layers,
  LayoutGrid,
  Maximize2,
  Palette,
  PanelBottom,
  PanelLeft,
  PanelRight,
  PanelTop,
  Power,
  Ruler,
  Settings as SettingsIcon,
  Trash2,
  Zap,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type CSSProperties, type PointerEvent as ReactPointerEvent } from "react";
import { ContextMenu, type MenuItem } from "./ContextMenu";
import { LiquidGlassCanvas } from "./LiquidGlassCanvas";
import { WindowsButton } from "./SystemMenu";
import { openSettings } from "./ui";
import { createPortal } from "react-dom";
import { getHub, useHub } from "../engine/DataHub";
import { GLASS_TINTS, SIZE_ORDER, SIZES, THEMES, THEME_ORDER, concentric, frostPreset } from "../engine/ThemeEngine";
import { LANGUAGES, useI18n } from "../i18n";
import { pushCapture, useHitRegion } from "../lib/hitRegions";
import { GLASS_BULGE, MAG_HEADROOM, attachMagnifier } from "../lib/magnify";
import { patchSettings, useSettings } from "../lib/hooks";
import { broadcast, ipc, subscribe } from "../lib/ipc";
import { setMiniPlayerSpot } from "../widgets/MediaController";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { clamp } from "../lib/format";
import { useAmbientColors } from "../lib/useAmbient";
import { getWidget, sanitizeLayout, widgetName } from "../widgets/WidgetRegistry";
import type { LayoutItem, Span } from "../types/winglass";

const SPRING = "transform 280ms cubic-bezier(0.2, 0.9, 0.3, 1.15)";

type Drag =
  | {
      kind: "reorder";
      id: string;
      from: number;
      to: number;
      dx: number;
      rects: DOMRect[];
      settling: boolean;
    }
  | { kind: "snap"; dy: number; screenY: number }
  /** The music tile pulled up out of the bar: released far enough, it becomes the floating player. */
  | { kind: "tear"; id: string; dx: number; dy: number; x: number; y: number };

/** How far the music tile must be pulled out of the bar to detach. */
const TEAR_DISTANCE = 50;
/** A left / right dock is this much thicker than the size preset's horizontal bar. */
const SIDE_SCALE = 1.25;

/** Preview of the floating player under the cursor while the music tile is pulled out (fixed: never clipped). */
function TearGhost(props: { x: number; y: number; out: boolean }) {
  const media = useHub((s) => s.media);
  return createPortal(
    <div
      aria-hidden
      className="pointer-events-none fixed z-[200] flex items-center gap-2.5 overflow-hidden rounded-[14px] pl-2.5 pr-3"
      style={{
        left: props.x - 165,
        top: props.y - 30,
        width: 330,
        height: 60,
        background: "rgb(22 22 26 / 0.94)",
        border: "1px solid rgb(255 255 255 / 0.1)",
        color: "#fff",
        opacity: props.out ? 0.95 : 0.6,
        transform: `scale(${props.out ? 1 : 0.9})`,
        transition: "opacity 140ms ease, transform 140ms ease",
        boxShadow: "0 10px 28px rgb(0 0 0 / 0.45)",
      }}
    >
      <div className="flex h-11 w-11 shrink-0 items-center justify-center overflow-hidden rounded-[8px]" style={{ background: "rgb(255 255 255 / 0.08)" }}>
        {media.thumbnail && <img src={media.thumbnail} alt="" className="h-full w-full object-cover" draggable={false} />}
      </div>
      <div className="min-w-0 flex-1 leading-tight">
        <div className="truncate text-[13px] font-semibold">{media.title}</div>
        <div className="truncate text-[11.5px]" style={{ color: "rgb(255 255 255 / 0.6)" }}>{media.artist}</div>
      </div>
    </div>,
    document.body,
  );
}

/** Same rule as the backend's snap_to_cursor: upper half of the monitor -> top edge. */
function edgeForScreenY(screenY: number): "top" | "bottom" {
  const scr = window.screen as Screen & { availTop?: number };
  const top = scr.availTop ?? 0;
  return screenY < top + scr.height / 2 ? "top" : "bottom";
}

interface Pending {
  x: number;
  y: number;
  pointerId: number;
  itemId: string | null;
  started: boolean;
  release: (() => void) | null;
}

function swallowNextClick(): void {
  const stop = (e: MouseEvent) => {
    e.stopPropagation();
    e.preventDefault();
  };
  window.addEventListener("click", stop, { capture: true, once: true });
  window.setTimeout(() => window.removeEventListener("click", stop, { capture: true }), 400);
}

export function DockContainer() {
  const settings = useSettings();
  const i18n = useI18n();
  const { t } = i18n;
  const position = useHub((s) => s.position);
  // Left / right: a column as thin as the bar is tall, square tiles, like a taskbar docked to a side.
  const vertical = position === "left" || position === "right";
  const fullscreen = useHub((s) => s.fullscreen);
  const [layout, setLayout] = useState<LayoutItem[] | null>(null);
  const [drag, setDrag] = useState<Drag | null>(null);
  const [instant, setInstant] = useState(false);
  const [menu, setMenu] = useState<{ x: number; y: number; instanceId: string | null } | null>(null);
  const [glassActive, setGlassActive] = useState(false);

  const pillRef = useRef<HTMLDivElement | null>(null);

  // The floating music player was dropped: any overlap with the bar (generous margin) takes it back, and so
  // does a drop anywhere along the docked screen edge (the bar may be slid away by auto-hide).
  useEffect(
    () =>
      subscribe("miniplayer:dropped", (drop) => {
        const pill = pillRef.current?.getBoundingClientRect();
        if (!pill) return;
        void getCurrentWindow()
          .innerPosition()
          .then((origin) => {
            const dpr = window.devicePixelRatio || 1;
            const m = { left: (drop.x - origin.x) / dpr, top: (drop.y - origin.y) / dpr, right: (drop.x + drop.width - origin.x) / dpr, bottom: (drop.y + drop.height - origin.y) / dpr };
            const slack = 80;
            const overlaps = (r: { left: number; top: number; right: number; bottom: number }) => m.left < r.right && m.right > r.left && m.top < r.bottom && m.bottom > r.top;
            const nearBar = overlaps({ left: pill.left - slack, top: pill.top - slack, right: pill.right + slack, bottom: pill.bottom + slack });
            // Dropped anywhere close to the docked screen edge (bar visible or slid away): back in the dock.
            const band = 220;
            const edge = positionRef.current;
            const atEdge =
              edge === "bottom" ? m.bottom > window.innerHeight - band
              : edge === "top" ? m.top < band
              : edge === "left" ? m.left < band
              : m.right > window.innerWidth - band;
            if (nearBar || atEdge) void broadcast("miniplayer:attach", null);
          })
          .catch(() => undefined);
      }),
    [],
  );
  const scrollRef = useRef<HTMLDivElement | null>(null);
  // Magnification: label pill + a hit region that also covers the headroom while icons are grown.
  const magLabelRef = useRef<HTMLDivElement | null>(null);
  const headroomRef = useRef<HTMLDivElement | null>(null);
  const [magnifying, setMagnifying] = useState(false);
  const itemRefs = useRef(new Map<string, HTMLDivElement>());
  const pending = useRef<Pending | null>(null);
  const scrollTarget = useRef<number | null>(null);
  const scrollAnim = useRef(0);

  useHitRegion(pillRef, !fullscreen);
  useHitRegion(headroomRef, !fullscreen && magnifying);

  const theme = THEMES[settings?.theme ?? "liquid-glass"] ?? THEMES["liquid-glass"];
  const size = SIZES[settings?.size ?? "medium"];
  // Mode Clear: no bar surface (and no glass capture), every widget floats in its own capsule.
  const clear = settings?.clearMode ?? false;
  const glassTheme = theme.usesGlassShader && !clear;
  const glass = glassTheme;
  const music = useAmbientColors(settings?.musicAmbiance ?? false);
  // Cover-art colours while music plays (Ambiance Musique), the chosen glass tint otherwise.
  const ambient = music.length > 0 ? music : (GLASS_TINTS[settings?.glassTint ?? "clear"] ?? GLASS_TINTS.clear);
  const refraction = settings?.glassRefraction ?? 1;
  const frost = useMemo(() => {
    const preset = frostPreset(settings?.theme, settings?.glassFrostLevel);
    return { ...preset, refraction: preset.refraction * refraction };
  }, [settings?.theme, settings?.glassFrostLevel, refraction]);
  // Settings › Apparence dial; cards stay concentric (radius − padding − 1, never below 8).
  // Never rounder than a full capsule: the SDF and the concentric cards both assume r <= height / 2.
  const dockRadius = Math.min(settings?.dockRadius ?? size.radius, size.height / 2);

  useEffect(() => {
    if (clear) setGlassActive(false);
  }, [clear]);

  // ------------------------------------------------------------ layout load / sync / persist

  useEffect(() => {
    void ipc.getLayout().then((stored) => {
      const clean = sanitizeLayout(stored);
      setLayout(clean);
      if (!stored) void ipc.saveLayout(clean);
    });
    return subscribe("layout:changed", ({ source, layout: next }) => {
      if (source !== getCurrentWindow().label) setLayout(sanitizeLayout(next));
    });
  }, []);

  const persist = useCallback((next: LayoutItem[]) => {
    setLayout(next);
    void ipc.saveLayout(next);
  }, []);

  // Animate the outer layer so the pill's auto-hide transform stays independent.
  useEffect(() => {
    if (settings?.monitor !== "active") return;
    let animation: Animation | undefined;
    let last = "";
    const off = getCurrentWindow().onMoved(({ payload }) => {
      const key = [payload.x, payload.y].join(",");
      if (key === last) return;
      last = key;
      const layer = pillRef.current?.parentElement;
      if (!layer || getHub().fullscreen || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
      animation?.cancel();
      const shift = { left: "-18px 0", right: "18px 0", top: "0 -18px", bottom: "0 18px" }[position];
      animation = layer.animate([{ opacity: 0, translate: shift }, { opacity: 1, translate: "0 0" }],
        { duration: 230, easing: "cubic-bezier(.2,.8,.2,1)" });
    });
    return () => { animation?.cancel(); void off.then(stop => stop()); };
  }, [settings?.monitor, position]);

  // ------------------------------------------------------------ liquid glass capture rect

  useEffect(() => {
    if (!glass || settings?.showInCapture) return;
    const pill = pillRef.current;
    if (!pill) return;
    const report = () => {
      const dpr = window.devicePixelRatio || 1;
      const r = pill.getBoundingClientRect();
      const layer = pill.parentElement!.getBoundingClientRect();
      // Nothing is captured while hidden behind a fullscreen app.
      if (getHub().fullscreen) return;
      void ipc.setGlassRect([(r.left - layer.left) * dpr, (r.top - layer.top) * dpr, r.width * dpr, r.height * dpr]).catch(() => undefined);
    };
    const ro = new ResizeObserver(report);
    ro.observe(pill);
    report();
    const off = subscribe("dock:layout", () => window.setTimeout(report, 50));
    const t = window.setInterval(report, 2000);
    return () => {
      ro.disconnect();
      off();
      window.clearInterval(t);
    };
  }, [glass, position, settings?.size, settings?.showInCapture]);

  // ------------------------------------------------------------ wheel -> horizontal scroll with inertia

  const onWheel = (e: React.WheelEvent) => {
    const el = scrollRef.current;
    if (!el) return;
    const axis = vertical ? "scrollTop" : "scrollLeft";
    const max = vertical ? el.scrollHeight - el.clientHeight : el.scrollWidth - el.clientWidth;
    if (max <= 1) return;
    const delta = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.deltaY;
    const base = scrollTarget.current ?? el[axis];
    scrollTarget.current = clamp(base + delta, 0, max);
    if (scrollAnim.current) return;
    const step = () => {
      const target = scrollTarget.current;
      if (target === null) {
        scrollAnim.current = 0;
        return;
      }
      const diff = target - el[axis];
      if (Math.abs(diff) < 0.5) {
        el[axis] = target;
        scrollTarget.current = null;
        scrollAnim.current = 0;
        return;
      }
      el[axis] += diff * 0.2;
      scrollAnim.current = requestAnimationFrame(step);
    };
    scrollAnim.current = requestAnimationFrame(step);
  };

  // ------------------------------------------------------------ pointer: reorder & edge snap

  const onPointerDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || drag) return;
    const target = e.target as HTMLElement;
    if (target.closest("input, textarea, [data-no-drag]")) return;
    const itemEl = target.closest<HTMLElement>("[data-instance]");
    pending.current = { x: e.clientX, y: e.clientY, pointerId: e.pointerId, itemId: itemEl?.dataset.instance ?? null, started: false, release: null };
  };

  const onPointerMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    const p = pending.current;
    // A side dock is placed from Settings / the menu: no reorder or edge-snap drags there.
    if (!p || !layout || vertical) return;
    const dx = e.clientX - p.x;
    const dy = e.clientY - p.y;

    if (!p.started) {
      const horizontal = Math.abs(dx) > 6 && Math.abs(dx) > Math.abs(dy) * 1.2;
      const vertical = Math.abs(dy) > 12 && Math.abs(dy) > Math.abs(dx);
      if (!horizontal && !vertical) return;
      p.started = true;
      p.release = pushCapture();
      pillRef.current?.setPointerCapture(e.pointerId);
      const tearable = vertical && p.itemId && layout.find((it) => it.instanceId === p.itemId)?.widgetId === "media";
      if (tearable && p.itemId) {
        setDrag({ kind: "tear", id: p.itemId, dx, dy, x: e.clientX, y: e.clientY });
      } else if (horizontal && p.itemId) {
        const rects = layout.map((it) => itemRefs.current.get(it.instanceId)?.getBoundingClientRect() ?? new DOMRect());
        const from = layout.findIndex((it) => it.instanceId === p.itemId);
        setDrag({ kind: "reorder", id: p.itemId, from, to: from, dx, rects, settling: false });
      } else if (vertical) {
        setDrag({ kind: "snap", dy, screenY: e.screenY });
      } else {
        // Horizontal drag on the pill background: nothing to reorder.
        p.release();
        pending.current = null;
      }
      return;
    }

    setDrag((d) => {
      if (!d) return d;
      if (d.kind === "snap") return { ...d, dy, screenY: e.screenY };
      if (d.kind === "tear") return { ...d, dx, dy, x: e.clientX, y: e.clientY };
      if (d.settling) return d;
      const dragged = d.rects[d.from];
      const center = dragged.left + dragged.width / 2 + dx;
      let to = 0;
      d.rects.forEach((r, i) => {
        if (i !== d.from && r.left + r.width / 2 < center) to += 1;
      });
      return { ...d, dx, to };
    });
  };

  const finishPointer = (e: ReactPointerEvent<HTMLDivElement>) => {
    const p = pending.current;
    pending.current = null;
    if (!p?.started) return;
    swallowNextClick();
    try {
      pillRef.current?.releasePointerCapture(e.pointerId);
    } catch {
      /* capture already released */
    }
    const current = drag;
    if (current?.kind === "tear") {
      setDrag(null);
      p.release?.();
      if (Math.abs(current.dy) > TEAR_DISTANCE) {
        // Open under the cursor, kept above the bottom drop zone so it does not dock straight back.
        const dpr = window.devicePixelRatio || 1;
        const y = Math.min(e.screenY - 30, window.screen.height - 320);
        setMiniPlayerSpot((e.screenX - 165) * dpr, y * dpr);
        void broadcast("miniplayer:detach", null);
      }
      return;
    }
    if (current?.kind === "snap") {
      setDrag(null);
      p.release?.();
      if (Math.abs(current.dy) > 40) void ipc.snapDockToCursor().catch(() => undefined);
      return;
    }
    if (current?.kind === "reorder" && layout) {
      const { from, to, rects } = current;
      const width = rects[from].width;
      const finalLeft = to > from ? rects[to].right - width : to < from ? rects[to].left : rects[from].left;
      setDrag({ ...current, dx: finalLeft - rects[from].left, settling: true });
      window.setTimeout(() => {
        const next = [...layout];
        const [moved] = next.splice(from, 1);
        next.splice(to, 0, moved);
        setInstant(true);
        setDrag(null);
        if (from !== to) persist(next);
        requestAnimationFrame(() => requestAnimationFrame(() => setInstant(false)));
        p.release?.();
      }, 190);
      return;
    }
    p.release?.();
    setDrag(null);
  };

  const itemStyle = (index: number, id: string): CSSProperties => {
    // The tile stays in place, faded: the bar's scroller would clip it once out; the ghost below follows the cursor.
    if (drag?.kind === "tear" && id === drag.id) return { opacity: 0.35, transition: "opacity 120ms ease" };
    if (!drag || drag.kind !== "reorder") return { transition: instant ? "none" : SPRING };
    if (id === drag.id) {
      return {
        transform: `translateX(${drag.dx}px) scale(${drag.settling ? 1 : 1.04})`,
        transition: drag.settling ? "transform 180ms cubic-bezier(0.2, 0.8, 0.2, 1)" : "none",
        zIndex: 10,
        filter: drag.settling ? undefined : "drop-shadow(0 6px 14px rgba(0,0,0,0.35))",
      };
    }
    const shift = drag.rects[drag.from].width + size.gap;
    let offset = 0;
    if (drag.from < drag.to && index > drag.from && index <= drag.to) offset = -shift;
    if (drag.from > drag.to && index >= drag.to && index < drag.from) offset = shift;
    return { transform: `translateX(${offset}px)`, transition: SPRING };
  };

  // ------------------------------------------------------------ context menu

  const menuItems = (instanceId: string | null): MenuItem[] => {
    const items: MenuItem[] = [];
    const inst = instanceId ? layout?.find((l) => l.instanceId === instanceId) : undefined;
    const def = inst ? getWidget(inst.widgetId) : undefined;
    if (inst && def && layout) {
      const name = widgetName(def, i18n);
      if (def.sizes.length > 1) {
        items.push({
          id: "size",
          label: t("menu.widgetSize", { name }),
          icon: Maximize2,
          submenu: def.sizes.map((s: Span) => ({
            id: `size-${s}`,
            label: s,
            checked: inst.span === s,
            onSelect: () => persist(layout.map((l) => (l.instanceId === inst.instanceId ? { ...l, span: s } : l))),
          })),
        });
      }
      items.push({
        id: "remove",
        label: t("menu.removeWidget", { name }),
        icon: Trash2,
        danger: true,
        onSelect: () => persist(layout.filter((l) => l.instanceId !== inst.instanceId)),
      });
    }
    items.push(
      { id: "add", label: t("menu.addWidgets"), icon: LayoutGrid, separatorBefore: items.length > 0, onSelect: () => void ipc.openWindow("picker") },
      {
        id: "style",
        label: t("menu.style"),
        icon: Palette,
        submenu: THEME_ORDER.map((id) => ({
          id: `theme-${id}`,
          label: t(`theme.${id}.name`),
          checked: settings?.theme === id,
          onSelect: () => void patchSettings((s) => ({ ...s, theme: id })),
        })),
      },
      {
        id: "dock-size",
        label: t("menu.size"),
        icon: Ruler,
        submenu: SIZE_ORDER.map((sz) => ({
          id: `dock-size-${sz}`,
          label: t(`size.${sz}`),
          checked: settings?.size === sz,
          onSelect: () => void patchSettings((s) => ({ ...s, size: sz })),
        })),
      },
      {
        id: "position",
        label: t("menu.position"),
        icon: Layers,
        submenu: [
          { id: "pos-bottom", label: t("menu.bottom"), icon: PanelBottom, checked: position === "bottom", onSelect: () => void ipc.setDockPosition("bottom") },
          { id: "pos-top", label: t("menu.top"), icon: PanelTop, checked: position === "top", onSelect: () => void ipc.setDockPosition("top") },
          { id: "pos-left", label: t("menu.left"), icon: PanelLeft, checked: position === "left", onSelect: () => void ipc.setDockPosition("left") },
          { id: "pos-right", label: t("menu.right"), icon: PanelRight, checked: position === "right", onSelect: () => void ipc.setDockPosition("right") },
        ],
      },
      {
        id: "language",
        label: t("menu.language"),
        icon: Languages,
        submenu: LANGUAGES.map((l) => ({
          id: `lang-${l.id}`,
          label: l.label,
          checked: i18n.lang === l.id,
          onSelect: () => void patchSettings((s) => ({ ...s, language: l.id })),
        })),
      },
      { id: "taskmgr", label: t("menu.taskManager"), icon: Activity, separatorBefore: true, onSelect: () => void ipc.openWinxItem("taskmgr") },
      { id: "explorer", label: t("menu.explorer"), icon: FolderOpen, onSelect: () => void ipc.openWinxItem("explorer") },
      { id: "automations", label: t("menu.automations"), icon: Zap, onSelect: () => openSettings("automations") },
      { id: "settings", label: t("menu.settings"), icon: SettingsIcon, onSelect: () => openSettings("general") },
      { id: "quit", label: t("menu.quit"), icon: Power, danger: true, separatorBefore: true, onSelect: () => void ipc.restoreTaskbarAndQuit() },
    );
    return items;
  };

  const positionRef = useRef(position);
  positionRef.current = position;
  // The glass capsule swells over the hovered icon only while the shader is live; elsewhere the
  // icons must fit the rigid capsule.
  const bulgeRef = useRef(0);
  bulgeRef.current = glass && glassActive ? GLASS_BULGE : 0;
  useEffect(() => {
    const pill = pillRef.current;
    if (!pill) return;
    return attachMagnifier(pill, {
      edge: () => positionRef.current,
      bulge: () => bulgeRef.current,
      label: magLabelRef.current,
      onActiveChange: setMagnifying,
    });
  }, []);

  const onContextMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    const itemEl = (e.target as HTMLElement).closest<HTMLElement>("[data-instance]");
    setMenu({ x: e.clientX, y: e.clientY, instanceId: itemEl?.dataset.instance ?? null });
  };

  // ------------------------------------------------------------ render

  const hidden = fullscreen;
  const snapDy = drag?.kind === "snap" ? drag.dy : 0;
  const ambientVars = Object.fromEntries([0, 1, 2].map((i) => [`--lb-amb-${i + 1}`, ambient[i] ?? ambient[0] ?? "transparent"]));
  const pillStyle: CSSProperties = {
    ...ambientVars,
    ["--lb-radius" as string]: `${dockRadius}px`,
    ["--lb-card-radius" as string]: `${concentric(dockRadius, size.padding)}px`,
    // Side dock: 25 % thicker than the preset (square tiles and icons grow with it; Large = 72.5 px, inside
    // the backend's 80 px VERTICAL_THICKNESS column).
    ...(vertical && { ["--lb-height" as string]: `${size.height * SIDE_SCALE}px`, ["--lb-icon" as string]: `${Math.round(size.icon * SIDE_SCALE)}px` }),
    height: vertical ? undefined : "var(--lb-height)",
    width: vertical ? "var(--lb-height)" : undefined,
    padding: vertical ? "var(--lb-padding-x) var(--lb-padding)" : "var(--lb-padding) var(--lb-padding-x)",
    maxWidth: "100%",
    maxHeight: "100%",
    // Exit: quick ease-in sink toward the edge with a soft blur (done before the backend's 300 ms
    // SW_HIDE). Entry: slightly longer rise with a small overshoot, scaled from the docked edge.
    transform: hidden
      ? vertical
        ? `translateX(${position === "right" ? 110 : -110}%) scale(0.94)`
        : `translateY(${position === "bottom" ? 110 : -110}%) scale(0.94)`
      : `translateY(${snapDy}px)`,
    transformOrigin: { bottom: "50% 100%", top: "50% 0%", left: "0% 50%", right: "100% 50%" }[position],
    opacity: hidden ? 0 : 1,
    filter: hidden ? "blur(6px)" : "none",
    transition:
      drag?.kind === "snap"
        ? "none"
        : `${
            hidden
              ? "transform 260ms cubic-bezier(0.4, 0, 1, 1), opacity 220ms ease-in, filter 220ms ease-in"
              : "transform 460ms cubic-bezier(0.22, 1.18, 0.36, 1), opacity 260ms ease-out, filter 320ms ease-out"
          }, background-color 220ms ease, border-color 220ms ease, box-shadow 220ms ease, --lb-amb-1 600ms ease, --lb-amb-2 600ms ease, --lb-amb-3 600ms ease`,
    background: glassTheme ? (glass && glassActive ? "transparent" : "rgba(22, 22, 26, 0.72)") : undefined,
    // The shader paints its own rim light; the CSS border is only for the fallback surface.
    borderColor: glass && glassActive ? "transparent" : undefined,
    backdropFilter: theme.usesGlassShader ? "none" : undefined,
  };

  const snapTarget = drag?.kind === "snap" && Math.abs(drag.dy) > 40 ? edgeForScreenY(drag.screenY) : null;

  return (
    <div
      className="flex h-full w-full justify-center"
      style={{
        alignItems: vertical ? "center" : position === "bottom" ? "flex-end" : "flex-start",
        justifyContent: vertical ? (position === "left" ? "flex-start" : "flex-end") : undefined,
        paddingBottom: position === "bottom" ? "10px" : 0,
        paddingTop: position === "top" ? "10px" : 0,
        paddingLeft: position === "left" ? "10px" : 0,
        paddingRight: position === "right" ? "10px" : 0,
      }}
    >
      <div
        ref={pillRef}
        className={`lb-pill relative flex items-center${vertical ? " flex-col" : ""}${clear ? " lb-clear" : ""}`}
        data-orient={vertical ? "vertical" : undefined}
        data-ambient={ambient.length > 0 ? "on" : "off"}
        data-glass={glass && glassActive ? "live" : undefined}
        style={pillStyle}
        onWheel={onWheel}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={finishPointer}
        onPointerCancel={finishPointer}
        onContextMenu={onContextMenu}
      >
        {glass && <LiquidGlassCanvas stream={settings?.showInCapture} radius={dockRadius} frost={frost} ambient={ambient} tintFill={music.length > 0 ? 0 : 1} onActiveChange={setGlassActive} />}
        {/* Ambiance Musique: diffuse cover-tinted light inside the bar (fades out with no music). */}
        <div aria-hidden className="lb-ambient" />
        <div
          ref={headroomRef}
          aria-hidden
          className={`pointer-events-none absolute ${vertical ? "inset-y-0" : "inset-x-0"}`}
          style={vertical ? { left: -MAG_HEADROOM, right: -MAG_HEADROOM } : { top: -MAG_HEADROOM, bottom: -MAG_HEADROOM }}
        />
        <WindowsButton />
        <div ref={magLabelRef} className="lb-mag-label" style={position === "bottom" ? { bottom: `calc(100% + ${MAG_HEADROOM}px)` } : { top: `calc(100% + ${MAG_HEADROOM}px)` }} />
        {/* Vertical headroom inside the horizontal scroller so magnified icons are not clipped. */}
        <div
          ref={scrollRef}
          className={`lb-noscroll relative flex items-center ${vertical ? "min-h-0 flex-col overflow-y-auto" : "min-w-0 overflow-x-auto"}`}
          style={
            vertical
              ? { gap: "var(--lb-gap)", width: `calc(100% + ${2 * MAG_HEADROOM}px)`, paddingInline: MAG_HEADROOM, marginInline: -MAG_HEADROOM }
              : { gap: "var(--lb-gap)", height: `calc(100% + ${2 * MAG_HEADROOM}px)`, paddingBlock: MAG_HEADROOM, marginBlock: -MAG_HEADROOM }
          }
        >
          {(layout ?? []).map((item, index) => {
            const def = getWidget(item.widgetId);
            if (!def) return null;
            // Side dock: every tile at 1x1; widgets that only exist wide stay in the layout but are not shown.
            const span = !vertical || item.span === "auto" ? item.span : def.sizes.includes("1x1") ? "1x1" : null;
            if (!span) return null;
            const Component = def.component;
            return (
              <div
                key={item.instanceId}
                data-instance={item.instanceId}
                data-widget={item.widgetId}
                ref={(el) => {
                  if (el) itemRefs.current.set(item.instanceId, el);
                  else itemRefs.current.delete(item.instanceId);
                }}
                className={`relative flex shrink-0 items-center ${vertical ? "w-full justify-center" : "h-full"}`}
                style={itemStyle(index, item.instanceId)}
              >
                <Component instance={item} span={span} />
              </div>
            );
          })}
          {layout && layout.length === 0 && (
            <button className="lb-card flex h-full items-center gap-2 border-none px-4" onClick={() => void ipc.openWindow("picker")}>
              <LayoutGrid size={15} /> {t("dock.addWidgets")}
            </button>
          )}
        </div>
        {/* Thin « show desktop » strip at the end of the bar (right / bottom), like Windows: Windows' own toggle, like Win+D. */}
        <button
          className="lb-desktop-strip lb-focus"
          onClick={() => void ipc.openWinxItem("desktop").catch(() => undefined)}
          aria-label={t("dock.showDesktop")}
          title={t("dock.showDesktop")}
        />
        {drag?.kind === "tear" && <TearGhost x={drag.x} y={drag.y} out={Math.abs(drag.dy) > TEAR_DISTANCE} />}
        {snapTarget && snapTarget !== position && (
          <div
            className="lb-menu pointer-events-none absolute left-1/2 -translate-x-1/2 whitespace-nowrap px-3 py-1.5"
            style={position === "bottom" ? { bottom: "calc(100% + 10px)" } : { top: "calc(100% + 10px)" }}
          >
            {snapTarget === "top" ? t("dock.releaseTop") : t("dock.releaseBottom")}
          </div>
        )}
      </div>
      {menu && (
        <ContextMenu
          x={menu.x}
          y={menu.y}
          items={menuItems(menu.instanceId)}
          preferUp={position === "bottom"}
          onClose={() => setMenu(null)}
        />
      )}
    </div>
  );
}
