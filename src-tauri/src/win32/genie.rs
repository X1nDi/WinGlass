//! macOS-style "genie" minimize / restore for dock clicks. The app's window is drawn as horizontal
//! DWM thumbnail strips (composited by DWM on the GPU: no pixel copy, live content) in a short-lived,
//! click-through, top-most overlay, each strip pinched toward the dock icon frame by frame. Windows'
//! own minimize / restore animation is turned off for that window meanwhile
//! (`DWMWA_TRANSITIONS_FORCEDISABLED`, restored afterwards). Geometry is pure (`strips`, tested).

use std::collections::HashSet;
use std::f32::consts::{PI, TAU};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY,
    DWM_TNP_VISIBLE, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmGetWindowAttribute,
    DwmRegisterThumbnail, DwmSetWindowAttribute, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowPlacement, GetWindowRect, HTTRANSPARENT,
    IsIconic, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_MINIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE, ShowWindow,
    TranslateMessage, WINDOWPLACEMENT, WM_NCHITTEST, WNDCLASSW, WPF_RESTORETOMAXIMIZED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, w};

const MINIMIZE_MS: u64 = 580;
const RESTORE_MS: u64 = 520;
/// Freeze frame after a restore: held while the app presents its first frames, then faded out.
const HOLD: Duration = Duration::from_millis(100);
const FADE: Duration = Duration::from_millis(120);
/// Instant style: Windows' transition stays off this long after the state change, then comes back.
const INSTANT_SETTLE: Duration = Duration::from_millis(250);

/// Settings › « Window Animation Style » (`windowAnimationStyle`), mirrored here by `set_style`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// macOS genie: strips pinched into the icon.
    Genie,
    /// « Liquid Glass Warp »: one elastic box between window and icon, rippled by a damped wave.
    Warp,
    /// « Spatial Pop »: depth scale 1 <-> 0.92 about the window centre with a fade.
    Pop,
    /// « Crystal Glide »: vertical slide toward the dock with a fade.
    Glide,
    /// « None (Instant) »: no overlay and no Windows transition.
    Instant,
}

static STYLE: AtomicU8 = AtomicU8::new(0);

impl Style {
    fn parse(s: &str) -> Style {
        match s {
            "warp" => Style::Warp,
            "pop" => Style::Pop,
            "glide" => Style::Glide,
            "none" => Style::Instant,
            _ => Style::Genie,
        }
    }
    fn ms(self, restoring: bool) -> u64 {
        match (self, restoring) {
            (Style::Warp, false) => 640,
            (Style::Warp, true) => 600,
            (Style::Pop, false) => 300,
            (Style::Pop, true) => 360,
            (Style::Glide, false) => 320,
            (Style::Glide, true) => 380,
            (_, false) => MINIMIZE_MS,
            (_, true) => RESTORE_MS,
        }
    }
}

pub fn set_style(s: &str) {
    STYLE.store(Style::parse(s) as u8, Ordering::Relaxed);
}

fn style() -> Style {
    match STYLE.load(Ordering::Relaxed) {
        1 => Style::Warp,
        2 => Style::Pop,
        3 => Style::Glide,
        4 => Style::Instant,
        _ => Style::Genie,
    }
}

/// Screen rectangle in physical pixels, as floats for the animation maths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rf {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl Rf {
    fn from_rect(r: RECT) -> Self {
        Rf { l: r.left as f32, t: r.top as f32, r: r.right as f32, b: r.bottom as f32 }
    }
    fn flip(self) -> Self {
        Rf { l: self.l, t: -self.b, r: self.r, b: -self.t }
    }
}

/// One strip: the source band `[v0, v1]` (fractions of the window height, top = 0) and where it goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Strip {
    pub v0: f32,
    pub v1: f32,
    pub dst: Rf,
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}
/// Smootherstep: zero velocity *and* acceleration at both ends, so the phases of the genie blend
/// without the small jolt smoothstep gives where one phase starts while another is still moving.
fn smooth(x: f32) -> f32 {
    let x = clamp01(x);
    x * x * x * (x * (6.0 * x - 15.0) + 10.0)
}
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Genie shape at progress `p` (0 = the window as it is, 1 = inside the icon). The sides bend into a
/// funnel first, the edge nearest the dock leads, the far edge follows into the icon.
pub fn strips(win: Rf, icon: Rf, p: f32, n: usize) -> Vec<Strip> {
    // Solve with the icon below the window; a dock on top is the mirror image.
    let flipped = (icon.t + icon.b) < (win.t + win.b);
    let (w, i) = if flipped { (win.flip(), icon.flip()) } else { (win, icon) };
    // Overlapping phases (funnel, near edge, far edge) read as one fluid pour rather than steps.
    let bend = smooth(p / 0.6);
    let near = lerp(w.b, i.b, smooth((p - 0.04) / 0.76));
    let far = lerp(w.t, i.t, smooth((p - 0.18) / 0.82));
    let span = (i.t - w.t).max(1.0);
    // Deeper S: the sides hold the window width a little longer, curve through a steeper waist,
    // then run as a long narrow neck into the icon (the macOS pour). `a` = source fraction, top = 0.
    let pinch_at = |a: f32| {
        let u = smooth(((lerp(far, near, a) - w.t) / span - 0.08) / 0.76);
        bend * u.max(smooth(p)) // at p = 1 every strip is icon-wide
    };
    let bounds = strip_bounds(n, pinch_at);
    (0..n)
        .map(|k| {
            let (a, b) = (bounds[k], bounds[k + 1]);
            let (y0, y1) = (lerp(far, near, a), lerp(far, near, b));
            let pinch = pinch_at(0.5 * (a + b));
            let dst = Rf { l: lerp(w.l, i.l, pinch), t: y0, r: lerp(w.r, i.r, pinch), b: y1 };
            if flipped { Strip { v0: 1.0 - b, v1: 1.0 - a, dst: dst.flip() } } else { Strip { v0: a, v1: b, dst } }
        })
        .collect()
}

/// Strip boundaries in source fractions (0 = top, 1 = bottom, `n + 1` values, increasing). Each flat
/// strip is a step in the curved side, so strips crowd where the width changes fastest (the waist)
/// and spread out where the sides are straight: the same count draws a much smoother curve. With
/// straight sides (p = 0) the split is even. The image is not distorted: every split maps the source
/// linearly onto the same span.
fn strip_bounds(n: usize, pinch_at: impl Fn(f32) -> f32) -> Vec<f32> {
    const GRID: usize = 512;
    // Weight per grid cell: an even share plus twice the change in width across it.
    let mut cum = Vec::with_capacity(GRID + 1);
    cum.push(0.0f32);
    let mut prev = pinch_at(0.0);
    for j in 1..=GRID {
        let next = pinch_at(j as f32 / GRID as f32);
        cum.push(cum[j - 1] + 1.0 / GRID as f32 + 2.0 * (next - prev).abs());
        prev = next;
    }
    let total = cum[GRID];
    let mut bounds = Vec::with_capacity(n + 1);
    let mut j = 0;
    for k in 0..=n {
        let target = total * k as f32 / n as f32;
        while j < GRID - 1 && cum[j + 1] < target {
            j += 1;
        }
        let f = ((target - cum[j]) / (cum[j + 1] - cum[j]).max(1e-9)).clamp(0.0, 1.0);
        bounds.push((j as f32 + f) / GRID as f32);
    }
    bounds[0] = 0.0;
    bounds[n] = 1.0;
    bounds
}

/// Fade into the icon over the last fifth so the hand-off to the dock icon is seamless.
fn opacity(p: f32) -> u8 {
    (255.0 * (1.0 - smooth((p - 0.76) / 0.24))).round() as u8
}

/// Frame of `style` at progress `p` (0 = the window as it is, 1 = gone): strips + their opacity.
/// `restoring` only shapes the Warp spring (overshoot on the way out of the icon). Pop / Glide are
/// eased on `p²`, which reads as an ease-in when minimizing and a soft deceleration when restoring.
pub fn layout(style: Style, win: Rf, icon: Rf, p: f32, n: usize, restoring: bool) -> (Vec<Strip>, u8) {
    let q = p * p;
    let fade = (255.0 * (1.0 - q)).round() as u8;
    let (cx, cy, w, h) = ((win.l + win.r) / 2.0, (win.t + win.b) / 2.0, win.r - win.l, win.b - win.t);
    match style {
        Style::Warp => (warp(win, icon, p, n, restoring), opacity(p)),
        Style::Pop => {
            let s = 1.0 - 0.08 * q;
            let dst = Rf { l: cx - 0.5 * w * s, t: cy - 0.5 * h * s, r: cx + 0.5 * w * s, b: cy + 0.5 * h * s };
            (vec![Strip { v0: 0.0, v1: 1.0, dst }], fade)
        }
        Style::Glide => {
            let toward = if (icon.t + icon.b) / 2.0 >= cy { 1.0 } else { -1.0 };
            let dy = toward * 0.18 * h * q;
            (vec![Strip { v0: 0.0, v1: 1.0, dst: Rf { t: win.t + dy, b: win.b + dy, ..win } }], fade)
        }
        Style::Genie | Style::Instant => (strips(win, icon, p, n), opacity(p)),
    }
}

/// « Liquid Glass Warp »: the window is one elastic box between itself and the icon. Its centre
/// eases without overshoot; its size springs. Restoring, a damped spring overshoots the window size
/// by ≈12 % and settles; minimizing, the box swells ≈5 % in place (ease-in-back) before it drops
/// into the icon. A damped wave runs down the strips and the middle bellies out like a drop, both zero at
/// either end so the first and last frames are exact.
fn warp(win: Rf, icon: Rf, p: f32, n: usize, restoring: bool) -> Vec<Strip> {
    let (size, pos) = if restoring {
        let w = 1.0 - p;
        (1.0 - (-6.0 * w).exp() * (2.5 * PI * w).cos(), 1.0 - (1.0 - (w / 0.4).min(1.0)).powi(3))
    } else {
        // Ease-in-back: negative (the swell) until p ≈ 0.55. The centre holds meanwhile, then box and
        // centre travel together, so no edge ever passes the icon.
        let e = p * p * (2.2 * p - 1.2);
        (1.0 - e, 1.0 - e.max(0.0))
    };
    let cx = lerp((icon.l + icon.r) / 2.0, (win.l + win.r) / 2.0, pos);
    let cy = lerp((icon.t + icon.b) / 2.0, (win.t + win.b) / 2.0, pos);
    let hw = 0.5 * lerp(icon.r - icon.l, win.r - win.l, size);
    let hh = 0.5 * lerp(icon.b - icon.t, win.b - win.t, size);
    let bx = Rf { l: cx - hw, t: cy - hh, r: cx + hw, b: cy + hh };
    let env = 4.0 * p * (1.0 - p);
    let (bw, bh) = (bx.r - bx.l, bx.b - bx.t);
    (0..n)
        .map(|k| {
            let (v0, v1) = (k as f32 / n as f32, (k + 1) as f32 / n as f32);
            let v = 0.5 * (v0 + v1);
            let shift = 0.03 * bw * (TAU * (1.4 * v - 1.8 * p)).sin() * env;
            let belly = 0.025 * bw * (PI * v).sin() * env;
            Strip { v0, v1, dst: Rf { l: bx.l - belly + shift, t: bx.t + v0 * bh, r: bx.r + belly + shift, b: bx.t + v1 * bh } }
        })
        .collect()
}

/// Extra room round the overlay for the Warp overshoot, belly and ripple (fraction of the window).
const OVERSHOOT: f32 = 0.15;

static BUSY: Lazy<Mutex<HashSet<isize>>> = Lazy::new(|| Mutex::new(HashSet::new()));

/// Minimize `hwnd` into `icon` (screen px). Returns at once; the animation runs on its own thread.
pub fn minimize(hwnd: HWND, icon: RECT) {
    let style = style();
    if style == Style::Instant {
        return spawn(hwnd, |h| {
            set_transitions(h, false);
            minimize_window(h);
            let _ = wait_iconic(h);
            std::thread::sleep(INSTANT_SETTLE);
            set_transitions(h, true);
        });
    }
    let Some(win) = visible_bounds(hwnd) else {
        return minimize_window(hwnd);
    };
    spawn(hwnd, move |h| {
        // Refused for an elevated window (Task Manager); Windows shows no animation of its own for
        // those here (it would aim at the hidden taskbar), so the genie plays either way.
        set_transitions(h, false);
        let Some(overlay) = Overlay::new(h, win, Rf::from_rect(icon), style) else {
            minimize_window(h);
            set_transitions(h, true);
            return;
        };
        overlay.frame(0.0, false);
        overlay.show();
        minimize_window(h);
        // An elevated window gets a posted command: it minimizes a few ms later.
        if wait_iconic(h) {
            overlay.run(style.ms(false), false);
        }
        set_transitions(h, true);
    });
}

/// Waits up to 500 ms for `hwnd` to be minimized. False on timeout.
fn wait_iconic(hwnd: HWND) -> bool {
    let deadline = Instant::now() + Duration::from_millis(500);
    while unsafe { !IsIconic(hwnd).as_bool() } {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Minimize any window. `ShowWindow` is access-denied on an elevated window (Task Manager), but its
/// own system command still goes through (WM_SYSCOMMAND passes the UIPI filter).
pub fn minimize_window(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_MINIMIZE, WM_SYSCOMMAND};
    unsafe {
        let _ = ShowWindow(hwnd, SW_MINIMIZE);
        if !IsIconic(hwnd).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
        }
    }
}

/// Restore any window. On an elevated window `ShowWindow` is access-denied; `SwitchToThisWindow`
/// (the Alt+Tab path) is allowed and restores it.
pub fn restore_window(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::SwitchToThisWindow;
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        if IsIconic(hwnd).as_bool() {
            SwitchToThisWindow(hwnd, true);
        }
    }
}

/// Restore `hwnd` out of `icon`, then focus it with `focus`.
pub fn restore(hwnd: HWND, icon: RECT, focus: fn(HWND)) {
    let style = style();
    let bounds = if style == Style::Instant { None } else { restored_bounds(hwnd) };
    let Some(win) = bounds else {
        return spawn(hwnd, move |h| {
            set_transitions(h, false);
            restore_window(h);
            focus(h);
            std::thread::sleep(INSTANT_SETTLE);
            set_transitions(h, true);
        });
    };
    spawn(hwnd, move |h| {
        set_transitions(h, false); // refused for elevated windows, which Windows does not animate here
        let Some(overlay) = Overlay::new(h, win, Rf::from_rect(icon), style) else {
            restore_window(h);
            focus(h);
            set_transitions(h, true);
            return;
        };
        overlay.frame(1.0, true);
        overlay.show();
        overlay.run(style.ms(true), true);
        // Hand-off. The strips are live: once restored, many apps (Chromium, UWP, flip-model) present
        // nothing for a few frames, and the strips would go empty with them (the "gap"). So the
        // landed frame is frozen into a still picture, the window is restored under it, and the
        // picture fades out once the app has had time to present.
        let freeze = Freeze::capture(&win);
        drop(overlay);
        restore_window(h);
        focus(h);
        if let Some(freeze) = freeze {
            freeze.hold_and_fade(HOLD, FADE);
        }
        set_transitions(h, true);
    });
}

fn spawn(hwnd: HWND, job: impl FnOnce(HWND) + Send + 'static) {
    let key = hwnd.0 as isize;
    if !BUSY.lock().insert(key) {
        return; // a genie for this window is already running: a double click is ignored
    }
    let run = move || {
        // Frames must not wait behind the dock's own work (app list refresh, glass redraw).
        unsafe {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        job(HWND(key as *mut core::ffi::c_void));
        BUSY.lock().remove(&key);
    };
    if std::thread::Builder::new().name("winglass-genie".into()).spawn(run).is_err() {
        BUSY.lock().remove(&key);
    }
}

/// Turns Windows' own minimize / restore transition off (`false`) or back on for `hwnd`. Never
/// sleeps: it is re-enabled once the genie has finished, so the animation thread never stalls.
/// False when Windows refuses (an elevated window, from this non-elevated process).
fn set_transitions(hwnd: HWND, enabled: bool) -> bool {
    let v = BOOL::from(!enabled);
    unsafe { DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &v as *const BOOL as _, size_of::<BOOL>() as u32) }.is_ok()
}

/// Visible frame (no invisible resize borders) of a shown window.
fn visible_bounds(hwnd: HWND) -> Option<Rf> {
    let mut r = RECT::default();
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as _, size_of::<RECT>() as u32).ok()?;
    }
    sane(Rf::from_rect(r))
}

/// Minimized windows keep their ordinary placement even when restoring maximized.
fn restored_bounds(hwnd: HWND) -> Option<Rf> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongPtrW, IsZoomed, WS_CAPTION, WS_THICKFRAME};
    let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    unsafe {
        GetWindowPlacement(hwnd, &mut wp).ok()?;
        let normal = wp.rcNormalPosition; // workspace coordinates
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let borderless = style & WS_CAPTION.0 != WS_CAPTION.0 && style & WS_THICKFRAME.0 == 0;
        let maximized = wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 || IsZoomed(hwnd).as_bool();
        let (dx, dy) = ((mi.rcWork.left - mi.rcMonitor.left) as f32, (mi.rcWork.top - mi.rcMonitor.top) as f32);
        let r = Rf::from_rect(normal);
        let screen = Rf::from_rect(mi.rcMonitor);
        let covers = r.l + dx <= screen.l && r.t + dy <= screen.t && r.r + dx >= screen.r && r.b + dy >= screen.b;
        if borderless && (covers || maximized) {
            return sane(screen);
        }
        if maximized {
            return sane(Rf::from_rect(mi.rcWork));
        }
        if borderless || covers {
            return sane(Rf { l: r.l + dx, t: r.t + dy, r: r.r + dx, b: r.b + dy });
        }
        // ≈7 px invisible resize border each side (left, right, bottom) on Windows 10/11.
        sane(Rf { l: r.l + dx + 7.0, t: r.t + dy, r: r.r + dx - 7.0, b: r.b + dy - 7.0 })
    }
}

fn sane(r: Rf) -> Option<Rf> {
    (r.r - r.l >= 40.0 && r.b - r.t >= 40.0 && r.r - r.l < 20_000.0 && r.b - r.t < 20_000.0).then_some(r)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

struct Overlay {
    hwnd: HWND,
    thumbs: Vec<isize>,
    origin: (f32, f32),
    win: Rf,
    icon: Rf,
    style: Style,
    /// Source size in thumbnail coordinates (the source window's rect, borders included).
    src_frame: (f32, f32, f32, f32),
}

/// Visible frame of a shown window inside its thumbnail source (the window rect, invisible borders
/// included): (x, y, w, h). None while minimized, where that rect is meaningless.
fn source_frame(source: HWND) -> Option<(f32, f32, f32, f32)> {
    let mut wr = RECT::default();
    let mut fr = RECT::default();
    unsafe {
        if IsIconic(source).as_bool() {
            return None;
        }
        GetWindowRect(source, &mut wr).ok()?;
        DwmGetWindowAttribute(source, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fr as *mut RECT as _, size_of::<RECT>() as u32).ok()?;
    }
    Some(((fr.left - wr.left) as f32, (fr.top - wr.top) as f32, (fr.right - fr.left) as f32, (fr.bottom - fr.top) as f32))
}

impl Overlay {
    fn new(source: HWND, win: Rf, icon: Rf, style: Style) -> Option<Self> {
        static CLASS: Lazy<bool> = Lazy::new(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: instance.into(), lpszClassName: w!("WinGlassGenie"), ..Default::default() }) != 0
        });
        if !*CLASS {
            return None;
        }
        let (mx, my) = (OVERSHOOT * (win.r - win.l), OVERSHOOT * (win.b - win.t));
        let (l, t) = ((win.l - mx).min(icon.l).floor(), (win.t - my).min(icon.t).floor());
        let (r, b) = ((win.r + mx).max(icon.r).ceil(), (win.b + my).max(icon.b).ceil());
        let frame = source_frame(source).unwrap_or((7.0, 0.0, win.r - win.l, win.b - win.t));
        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP,
                w!("WinGlassGenie"),
                w!(""),
                WS_POPUP,
                l as i32,
                t as i32,
                (r - l) as i32,
                (b - t) as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ok()?;
            // More strips = smoother curved sides (each strip is a flat band). Each costs one DWM call
            // per frame (~42 µs measured), so the count follows the refresh rate: 96 at 60 Hz, 82 at
            // 144 Hz, 49 at 240 Hz (≈ 50 % of a refresh), and strips stay ≥ 8 px of window each.
            // Pop and Glide move the window as one piece: a single thumbnail.
            let n = if matches!(style, Style::Pop | Style::Glide) { 1 } else { strip_budget().min(((win.b - win.t) / 8.0) as usize).clamp(24, 96) };
            let mut thumbs = Vec::with_capacity(n);
            for _ in 0..n {
                match DwmRegisterThumbnail(hwnd, source) {
                    Ok(id) => thumbs.push(id),
                    Err(_) => {
                        thumbs.into_iter().for_each(|id| { let _ = DwmUnregisterThumbnail(id); });
                        let _ = DestroyWindow(hwnd);
                        return None;
                    }
                }
            }
            Some(Overlay { hwnd, thumbs, origin: (l, t), win, icon, style, src_frame: frame })
        }
    }

    fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = DwmFlush();
        }
    }

    fn frame(&self, p: f32, restoring: bool) {
        let (fx, fy, fw, fh) = self.src_frame;
        let (ox, oy) = self.origin;
        let (list, alpha) = layout(self.style, self.win, self.icon, p, self.thumbs.len(), restoring);
        for (s, &id) in list.iter().zip(&self.thumbs) {
            // DWM filters each scaled thumbnail with a soft, partly transparent edge, so touching strips
            // left hairlines of desktop between them (most visible just before a restore lands). Every
            // strip but the last runs 1 px into the next one, source and destination alike.
            let seam = if s.v1 < 1.0 { 1 } else { 0 };
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: (s.dst.l - ox).round() as i32,
                    top: (s.dst.t - oy).round() as i32,
                    right: (s.dst.r - ox).round() as i32,
                    bottom: (s.dst.b - oy).round() as i32 + seam,
                },
                rcSource: RECT {
                    left: fx as i32,
                    top: (fy + s.v0 * fh).round() as i32,
                    right: (fx + fw) as i32,
                    bottom: ((fy + s.v1 * fh).round() as i32 + seam).min((fy + fh).round() as i32),
                },
                opacity: alpha,
                fVisible: BOOL::from(s.dst.b - s.dst.t >= 0.5),
                fSourceClientAreaOnly: BOOL::from(false),
            };
            unsafe {
                let _ = DwmUpdateThumbnailProperties(id, &props);
            }
        }
    }

    /// Runs the animation to its end, vsynced on DWM (`reverse`: icon -> window).
    fn run(&self, ms: u64, reverse: bool) {
        let start = Instant::now();
        let total = Duration::from_millis(ms);
        let mut last_cost = Duration::from_millis(2);
        loop {
            // Sample the animation at the vblank this frame will actually be shown on: the first one
            // after the updates are sent (last frame's cost + margin), not the moment the loop woke
            // up — that drifts by a few ms per frame and reads as micro-stutter.
            let lead = last_cost + Duration::from_micros(500);
            let shown_at = next_vblank(lead).map_or_else(|| start.elapsed(), |at| at.saturating_duration_since(start));
            let k = (shown_at.as_secs_f32() / total.as_secs_f32()).min(1.0);
            let t = Instant::now();
            self.frame(if reverse { 1.0 - k } else { k }, reverse);
            last_cost = t.elapsed();
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
            if k >= 1.0 {
                break;
            }
        }
    }
}

/// Strips that fit in ~50 % of one refresh at ~42 µs per DWM call (40 when DWM timing is unavailable).
/// Updates start right after a composition (`DwmFlush`), so half a refresh leaves a safe margin.
fn strip_budget() -> usize {
    use windows::Win32::System::Performance::QueryPerformanceFrequency;
    let mut freq = 0i64;
    let period_us = timing().and_then(|info| {
        unsafe { QueryPerformanceFrequency(&mut freq).ok()? };
        (freq > 0 && info.qpcRefreshPeriod > 0).then(|| info.qpcRefreshPeriod as f64 * 1e6 / freq as f64)
    });
    period_us.map_or(40, |us| strips_for_period(us))
}

fn strips_for_period(period_us: f64) -> usize {
    ((period_us * 0.5 / 42.0) as usize).clamp(40, 96)
}

fn timing() -> Option<windows::Win32::Graphics::Dwm::DWM_TIMING_INFO> {
    use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    let mut info = DWM_TIMING_INFO { cbSize: size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok().map(|_| info)
}

/// The first vblank at least `lead` from now, as an `Instant` (DWM reports QPC ticks).
fn next_vblank(lead: Duration) -> Option<Instant> {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let info = timing()?;
    let (mut now, mut freq) = (0i64, 0i64);
    unsafe {
        QueryPerformanceCounter(&mut now).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
    }
    let period = info.qpcRefreshPeriod as i64;
    if freq <= 0 || period <= 0 {
        return None;
    }
    let ready = now + (lead.as_nanos() as i128 * freq as i128 / 1_000_000_000) as i64;
    let mut vblank = info.qpcVBlank as i64;
    while vblank <= ready {
        vblank += period;
    }
    Some(Instant::now() + Duration::from_nanos(((vblank - now) as i128 * 1_000_000_000 / freq as i128) as u64))
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            for &id in &self.thumbs {
                let _ = DwmUnregisterThumbnail(id);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Title-bar minimize button
// ---------------------------------------------------------------------------------------------

/// Dock icon of every window the dock lists, in screen px (pushed by the dock: `set_dock_icon_rects`).
static ICONS: Lazy<Mutex<std::collections::HashMap<isize, RECT>>> = Lazy::new(|| Mutex::new(std::collections::HashMap::new()));
/// Window whose minimize button is being pressed (set on button down, checked on button up).
static PRESSED: Lazy<Mutex<Option<isize>>> = Lazy::new(|| Mutex::new(None));

/// How sure the hook is that a press is on a minimize button.
#[derive(Clone, Copy, PartialEq, Debug)]
enum MinButton {
    /// The window said so (`HTMINBUTTON`): the overlay can go up before the app even minimizes.
    Reported,
    /// The window draws its own buttons and answers "client" (Windows Terminal, Task Manager,
    /// Electron apps): the press is in the usual minimize slot, so only a real minimize counts.
    Slot,
}

/// Is `(x, y)` in the usual minimize slot of a window whose visible frame is `frame`: the third
/// caption button from the right (46 px wide at 100 %), in the top 40 px?
fn in_min_slot(frame: RECT, x: i32, y: i32, scale: f32) -> bool {
    let button = (46.0 * scale).round() as i32;
    let top = (40.0 * scale).round() as i32;
    y >= frame.top && y < frame.top + top && x >= frame.right - 3 * button && x < frame.right - 2 * button
}

pub fn set_icon_rects(rects: impl IntoIterator<Item = (isize, RECT)>) {
    *ICONS.lock() = rects.into_iter().collect();
}

/// `WM_NCHITTEST` answer for a click on a window's own minimize button.
const HTMINBUTTON: usize = 8;

/// Hook thread id: 0 = no hook, `HOOK_STARTING` = spawned, not running yet.
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
const HOOK_STARTING: u32 = u32::MAX;

/// Low-level mouse hook on its own thread: a click on a dock-listed window's minimize button turns
/// Windows' transition off for that window *before* the app gets the click, so the genie replaces it.
/// The hook only reads: every event is passed on unchanged, and it never blocks (`try_lock`, a 25 ms
/// abort-if-hung hit test, and only for presses near a listed window's top-right corner).
/// It exists only while `macosWindowAnimation` is on (with it off nothing global is installed), and
/// `false` (setting turned off, app exit) unhooks it on its own thread. Idempotent.
pub fn set_title_bar_hook(enabled: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
    if !enabled {
        let tid = HOOK_THREAD.swap(0, Ordering::SeqCst);
        if tid != 0 && tid != HOOK_STARTING {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        *PRESSED.lock() = None;
        return;
    }
    if HOOK_THREAD.compare_exchange(0, HOOK_STARTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("winglass-minbutton".into()).spawn(|| unsafe {
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, PM_NOREMOVE, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_USER};
        // A message queue must exist before anyone can post WM_QUIT to this thread.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        if HOOK_THREAD.compare_exchange(HOOK_STARTING, tid, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return; // turned off before it started
        }
        let instance = GetModuleHandleW(None).unwrap_or_default();
        if let Ok(hook) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(instance.into()), 0) {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(hook);
        }
        let _ = HOOK_THREAD.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
    });
    if spawned.is_err() {
        HOOK_THREAD.store(0, Ordering::SeqCst);
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{CallNextHookEx, HC_ACTION, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_LBUTTONUP};
    if code == HC_ACTION as i32 && (wp.0 as u32 == WM_LBUTTONDOWN || wp.0 as u32 == WM_LBUTTONUP) {
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        let target = min_button_under(info.pt);
        if wp.0 as u32 == WM_LBUTTONDOWN {
            *PRESSED.lock() = target.map(|(h, _, _)| h.0 as isize);
        } else if let Some(pressed) = PRESSED.lock().take() {
            // A real click: pressed and released on the same window's minimize button.
            if let Some((hwnd, icon, kind)) = target.filter(|(h, _, _)| h.0 as isize == pressed) {
                on_minimize_click(hwnd, icon, kind);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// The dock-listed top-level window whose minimize button is under `pt`, with its dock icon.
fn min_button_under(pt: windows::Win32::Foundation::POINT) -> Option<(HWND, RECT, MinButton)> {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NCHITTEST, WindowFromPoint};
    unsafe {
        let under = WindowFromPoint(pt);
        let root = GetAncestor(under, GA_ROOT);
        let icon = *ICONS.try_lock()?.get(&(root.0 as isize))?;
        // Caption buttons sit in the top-right corner: skip the hit test for every other click.
        let mut frame = RECT::default();
        DwmGetWindowAttribute(root, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as _, size_of::<RECT>() as u32).ok()?;
        if pt.y - frame.top > 96 || frame.right - pt.x > 480 {
            return None;
        }
        let xy = ((pt.y as u16 as u32) << 16 | pt.x as u16 as u32) as isize;
        let hit = |h: HWND| {
            let mut out = 0usize;
            let sent = SendMessageTimeoutW(h, WM_NCHITTEST, WPARAM(0), LPARAM(xy), SMTO_ABORTIFHUNG, 25, Some(&mut out));
            sent.0 != 0 && out == HTMINBUTTON
        };
        // The window right under the cursor first: WinUI / UWP title bars answer from a child window.
        if (under != root && hit(under)) || hit(root) {
            return Some((root, icon, MinButton::Reported));
        }
        let scale = super::os::dpi_for_window(root).max(96) as f32 / 96.0;
        in_min_slot(frame, pt.x, pt.y, scale).then_some((root, icon, MinButton::Slot))
    }
}

/// Called from the hook, before the app sees the button release: transition off now (synchronous),
/// and the genie starts once the window is minimized. If it is not minimized within 500 ms (the app
/// cancelled, or a `Slot` guess was wrong), the transition is turned back on and nothing else happens.
fn on_minimize_click(hwnd: HWND, icon: RECT, kind: MinButton) {
    let Some(win) = visible_bounds(hwnd) else { return };
    let style = style();
    set_transitions(hwnd, false); // refused for elevated windows, which Windows does not animate here
    spawn(hwnd, move |h| {
        if style == Style::Instant {
            if wait_iconic(h) {
                std::thread::sleep(INSTANT_SETTLE);
            }
            set_transitions(h, true);
            return;
        }
        let Some(overlay) = Overlay::new(h, win, Rf::from_rect(icon), style) else {
            set_transitions(h, true);
            return;
        };
        // A reported button: the overlay goes up at once as an exact live copy, so the window never
        // leaves a gap. A slot guess: only once it is really minimized (the overlay is not
        // click-through for other apps, and a wrong guess must not eat the next clicks).
        if kind == MinButton::Reported {
            overlay.frame(0.0, false);
            overlay.show();
        }
        if !wait_iconic(h) {
            set_transitions(h, true);
            return;
        }
        if kind == MinButton::Slot {
            overlay.frame(0.0, false);
            overlay.show();
        }
        overlay.run(style.ms(false), false);
        set_transitions(h, true);
    });
}

/// A still picture of a screen rectangle in a click-through, top-most layered window: bridges the
/// frames between the last strip and the restored app's first present.
struct Freeze {
    hwnd: HWND,
}

impl Freeze {
    fn capture(area: &Rf) -> Option<Self> {
        use windows::Win32::Foundation::{POINT, SIZE};
        use windows::Win32::Graphics::Gdi::{
            AC_SRC_OVER, BLENDFUNCTION, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
            GetDC, ReleaseDC, SRCCOPY, SelectObject,
        };
        use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow, WS_EX_LAYERED};
        let (l, t) = (area.l.round() as i32, area.t.round() as i32);
        let (w, h) = ((area.r - area.l).round() as i32, (area.b - area.t).round() as i32);
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            // Same class as the strip overlay (registered by Overlay::new, which always runs first).
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("WinGlassGenie"),
                w!(""),
                WS_POPUP,
                l,
                t,
                w,
                h,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ok()?;
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp.into());
            // The composed screen there is the landed strips: the window's last picture where it returns.
            let copied = BitBlt(mem, 0, 0, w, h, Some(screen), l, t, SRCCOPY | CAPTUREBLT).is_ok();
            // Constant alpha only (AlphaFormat 0): BitBlt leaves the alpha channel at 0.
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 0 };
            let shown = copied
                && UpdateLayeredWindow(
                    hwnd,
                    Some(screen),
                    Some(&POINT { x: l, y: t }),
                    Some(&SIZE { cx: w, cy: h }),
                    Some(mem),
                    Some(&POINT::default()),
                    Default::default(),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_ok();
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            if !shown {
                let _ = DestroyWindow(hwnd);
                return None;
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = DwmFlush();
            Some(Freeze { hwnd })
        }
    }

    fn hold_and_fade(&self, hold: Duration, fade: Duration) {
        use windows::Win32::Graphics::Gdi::{AC_SRC_OVER, BLENDFUNCTION};
        use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};
        let start = Instant::now();
        while start.elapsed() < hold + fade {
            let k = start.elapsed().saturating_sub(hold).as_secs_f32() / fade.as_secs_f32();
            let alpha = (255.0 * (1.0 - smooth(k))).round() as u8;
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 0 };
            unsafe {
                let _ = UpdateLayeredWindow(self.hwnd, None, None, None, None, None, Default::default(), Some(&blend), ULW_ALPHA);
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
        }
    }
}

impl Drop for Freeze {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: Rf = Rf { l: 200.0, t: 100.0, r: 1400.0, b: 900.0 };
    const ICON_BELOW: Rf = Rf { l: 900.0, t: 1380.0, r: 940.0, b: 1420.0 };
    const ICON_ABOVE: Rf = Rf { l: 900.0, t: 10.0, r: 940.0, b: 50.0 };

    fn close(a: Rf, b: Rf) -> bool {
        (a.l - b.l).abs() < 0.01 && (a.t - b.t).abs() < 0.01 && (a.r - b.r).abs() < 0.01 && (a.b - b.b).abs() < 0.01
    }

    #[test]
    fn starts_as_the_window_and_ends_in_the_icon() {
        for icon in [ICON_BELOW, ICON_ABOVE] {
            let s0 = strips(WIN, icon, 0.0, 40);
            assert!(close(Rf { t: s0.iter().map(|s| s.dst.t).fold(f32::MAX, f32::min), b: s0.iter().map(|s| s.dst.b).fold(f32::MIN, f32::max), ..s0[0].dst }, WIN));
            assert!(s0.iter().all(|s| s.dst.l == WIN.l && s.dst.r == WIN.r));
            let s1 = strips(WIN, icon, 1.0, 40);
            assert!(s1.iter().all(|s| s.dst.l >= icon.l - 0.01 && s.dst.r <= icon.r + 0.01 && s.dst.t >= icon.t - 0.01 && s.dst.b <= icon.b + 0.01));
        }
    }

    #[test]
    fn strips_tile_the_source_and_stay_contiguous() {
        for icon in [ICON_BELOW, ICON_ABOVE] {
            for p in [0.0, 0.3, 0.6, 0.9] {
                let mut s = strips(WIN, icon, p, 32);
                s.sort_by(|a, b| a.v0.total_cmp(&b.v0));
                assert_eq!(s[0].v0, 0.0);
                assert!((s[31].v1 - 1.0).abs() < 1e-6);
                for pair in s.windows(2) {
                    assert!((pair[0].v1 - pair[1].v0).abs() < 1e-6);
                    assert!((pair[0].dst.b - pair[1].dst.t).abs() < 0.01, "gap at p={p}");
                }
            }
        }
    }

    fn union(s: &[Strip]) -> Rf {
        s.iter().fold(Rf { l: f32::MAX, t: f32::MAX, r: f32::MIN, b: f32::MIN }, |u, s| Rf { l: u.l.min(s.dst.l), t: u.t.min(s.dst.t), r: u.r.max(s.dst.r), b: u.b.max(s.dst.b) })
    }

    #[test]
    fn every_style_starts_as_the_window_opaque_and_ends_invisible() {
        for style in [Style::Genie, Style::Warp, Style::Pop, Style::Glide] {
            for restoring in [false, true] {
                for icon in [ICON_BELOW, ICON_ABOVE] {
                    let (s0, a0) = layout(style, WIN, icon, 0.0, 24, restoring);
                    assert!(close(union(&s0), WIN), "{style:?} p=0 is not the window");
                    assert_eq!(a0, 255);
                    assert_eq!(layout(style, WIN, icon, 1.0, 24, restoring).1, 0, "{style:?} p=1 still visible");
                }
            }
        }
    }

    #[test]
    fn warp_stays_inside_the_overlay_and_lands_in_the_icon() {
        let (mx, my) = (OVERSHOOT * (WIN.r - WIN.l), OVERSHOOT * (WIN.b - WIN.t));
        for restoring in [false, true] {
            for i in 0..=200 {
                let u = union(&layout(Style::Warp, WIN, ICON_BELOW, i as f32 / 200.0, 32, restoring).0);
                assert!(u.l >= WIN.l - mx && u.r <= WIN.r + mx && u.t >= WIN.t - my && u.b <= ICON_BELOW.b + 0.01, "out of the overlay at {i}");
            }
            assert!(close(union(&layout(Style::Warp, WIN, ICON_BELOW, 1.0, 32, restoring).0), ICON_BELOW));
        }
    }

    #[test]
    fn styles_parse_with_genie_as_the_fallback() {
        assert_eq!(Style::parse("warp"), Style::Warp);
        assert_eq!(Style::parse("none"), Style::Instant);
        assert_eq!(Style::parse("glide"), Style::Glide);
        assert_eq!(Style::parse("bogus"), Style::Genie);
    }

    #[test]
    fn the_minimize_slot_is_the_third_caption_button() {
        let frame = RECT { left: 100, top: 50, right: 1100, bottom: 800 };
        // 100 %: buttons are 46 px, minimize spans 962..1008.
        assert!(in_min_slot(frame, 980, 60, 1.0));
        assert!(!in_min_slot(frame, 1050, 60, 1.0)); // close
        assert!(!in_min_slot(frame, 1020, 60, 1.0)); // maximize
        assert!(!in_min_slot(frame, 950, 60, 1.0)); // left of the buttons
        assert!(!in_min_slot(frame, 980, 95, 1.0)); // below the title bar
        // 150 %: 69 px buttons, minimize spans 893..962.
        assert!(in_min_slot(frame, 900, 100, 1.5));
        assert!(!in_min_slot(frame, 980, 60, 1.5));
    }

    #[test]
    fn the_edge_nearest_the_dock_pinches_first() {
        let s = strips(WIN, ICON_BELOW, 0.3, 32);
        let width = |x: &Strip| x.dst.r - x.dst.l;
        assert!(width(&s[31]) < width(&s[0]));
        let s = strips(WIN, ICON_ABOVE, 0.3, 32);
        let top = s.iter().min_by(|a, b| a.dst.t.total_cmp(&b.dst.t)).unwrap();
        let bottom = s.iter().max_by(|a, b| a.dst.b.total_cmp(&b.dst.b)).unwrap();
        assert!(width(top) < width(bottom));
        assert_eq!(opacity(0.0), 255);
        assert_eq!(opacity(1.0), 0);
    }

    #[test]
    fn strip_count_follows_the_refresh_rate() {
        assert_eq!(strips_for_period(1e6 / 60.0), 96);
        assert_eq!(strips_for_period(1e6 / 144.0), 82);
        assert_eq!(strips_for_period(1e6 / 240.0), 49);
        assert_eq!(strips_for_period(1e6 / 500.0), 40);
        // The densest count still tiles the window with no gaps at any progress.
        for p in [0.0, 0.35, 0.7, 1.0] {
            let s = strips(WIN, ICON_BELOW, p, 96);
            assert!(s.windows(2).all(|w| (w[0].dst.b - w[1].dst.t).abs() < 0.01), "gap at p={p}");
        }
    }

    #[test]
    fn strips_crowd_into_the_waist() {
        let height = |s: &Strip| s.v1 - s.v0;
        // Straight sides: an even split.
        let s = strips(WIN, ICON_BELOW, 0.0, 40);
        assert!(s.iter().all(|x| (height(x) - 1.0 / 40.0).abs() < 1e-3));
        // Mid-pour: the thinnest strips (the waist) are much thinner than the widest (straight sides),
        // the steps in width between neighbours are smaller than with an even split, and the
        // bands still tile the source in order.
        let s = strips(WIN, ICON_BELOW, 0.4, 40);
        let (lo, hi) = s.iter().fold((f32::MAX, 0.0f32), |(lo, hi), x| (lo.min(height(x)), hi.max(height(x))));
        assert!(hi > 2.0 * lo, "{lo} .. {hi}");
        assert!(s.windows(2).all(|w| w[0].v1 == w[1].v0 && w[0].v0 < w[0].v1));
        let step = |s: &[Strip]| s.windows(2).map(|w| ((w[0].dst.r - w[0].dst.l) - (w[1].dst.r - w[1].dst.l)).abs()).fold(0.0f32, f32::max);
        let even: Vec<Strip> = {
            // Same shape, even split, for comparison.
            let mut v = Vec::new();
            for k in 0..40 {
                let (a, b) = (k as f32 / 40.0, (k + 1) as f32 / 40.0);
                let one = strips(WIN, ICON_BELOW, 0.4, 4000);
                let pick = |x: f32| one.iter().find(|st| st.v0 <= x && x < st.v1).copied().unwrap_or(one[3999]);
                v.push(Strip { v0: a, v1: b, dst: pick(0.5 * (a + b)).dst });
            }
            v
        };
        assert!(step(&s) < step(&even), "crowded {} vs even {}", step(&s), step(&even));
    }

    /// Slow (4 s each way) genie on a throw-away window of this process, into a fake icon at the
    /// bottom centre of the primary screen. Run by hand and watch / screenshot:
    /// `cargo test --lib live_genie -- --ignored --nocapture`.
    unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    #[test]
    #[ignore = "draws on the real desktop"]
    fn live_genie() {
        use windows::Win32::Graphics::Gdi::{COLOR_HIGHLIGHT, HBRUSH};
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WINDOW_EX_STYLE};
        let pump = |ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(test_proc),
                hInstance: instance.into(),
                lpszClassName: w!("WinGlassGenieTest"),
                hbrBackground: HBRUSH((COLOR_HIGHLIGHT.0 + 1) as usize as *mut core::ffi::c_void),
                ..Default::default()
            });
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("WinGlassGenieTest"), w!("Genie test"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, sw / 4, sh / 6, sw / 2, sh / 2, None, None, Some(instance.into()), None).unwrap();
            pump(800);
            let icon = RECT { left: sw / 2 - 24, top: sh - 60, right: sw / 2 + 24, bottom: sh - 12 };
            println!("GENIE minimize start");
            let o = Overlay::new(hwnd, visible_bounds(hwnd).unwrap(), Rf::from_rect(icon), Style::Genie).unwrap();
            o.frame(0.0, false);
            o.show();
            set_transitions(hwnd, false);
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            o.run(4000, false);
            set_transitions(hwnd, true);
            drop(o);
            assert!(IsIconic(hwnd).as_bool());
            pump(500);
            println!("GENIE restore start");
            let o = Overlay::new(hwnd, restored_bounds(hwnd).unwrap(), Rf::from_rect(icon), Style::Genie).unwrap();
            o.frame(1.0, true);
            o.show();
            o.run(4000, true);
            let freeze = Freeze::capture(&restored_bounds(hwnd).unwrap());
            drop(o);
            set_transitions(hwnd, false);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            if let Some(f) = freeze {
                f.hold_and_fade(HOLD, FADE);
            }
            set_transitions(hwnd, true);
            pump(600);
            let _ = DestroyWindow(hwnd);
        }
    }
}
