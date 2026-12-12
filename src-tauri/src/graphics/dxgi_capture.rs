//! IDXGIOutputDuplication capture of the desktop region directly behind the dock.
//!
//! * Only the dock's bounding rectangle is copied (CopySubresourceRegion into a small staging
//!   texture), never the full desktop.
//! * Zero per-frame heap allocations: one staging `ID3D11Texture2D` and one pixel buffer are
//!   allocated up front and reused; they are only re-created when the dock rect changes size.
//!   Rows are copied as-is (BGRA) — the WebGL shader swizzles, so there is no per-pixel CPU work.
//! * Idle gating: frames whose `AccumulatedFrames` is zero, that only moved the cursor, or whose
//!   dirty/move rects do not intersect the dock rect are released without any readback, so a
//!   static desktop costs no GPU copies and no IPC.
//! * Full pause: while the theme is not liquid glass, or the dock is hidden behind a fullscreen
//!   app, the duplication and D3D device are released and the thread parks on a condition
//!   variable (0% CPU, 0% GPU) until something changes.
//! * The dock window is excluded from capture (WDA_EXCLUDEFROMCAPTURE) while liquid glass is on,
//!   so the shader sees what is *behind* the dock rather than the dock itself. Before Windows 10
//!   2004 (8.1, early 10) that flag acts as WDA_MONITOR (a black window in its own capture), so
//!   nothing is captured there: the dock and Settings keep their frosted fallback surfaces.
//! * Frames are served to WebGL through the `glass://capture?t=<seq>` URI scheme.
//! * Second region, the Settings window ("panel"): captured exactly behind it (it is excluded from
//!   capture too) so its clear glass can blur and refract the live desktop. Same thread and same
//!   duplication (one per output per process); served as `glass://capture?panel=1`, announced to the
//!   Settings window with `glass:panel`. Runs whenever Settings is open, whatever the theme. Half
//!   resolution RGBA, refreshed even under the cursor. Mask software pointers before publishing.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::{collections::HashMap, sync::Arc};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTPUT_DESC,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};
use windows::core::Interface;

use super::FrameBuffer;

/// Last logged AcquireNextFrame failure code (0 = none), so a failing loop logs once.
static LAST_ERROR: AtomicI32 = AtomicI32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);

struct DockSource {
    rect: Mutex<Option<RECT>>,
    latest: Mutex<FrameBuffer>,
    force: AtomicBool,
    stopped: AtomicBool,
    paused: AtomicBool,
    hwnd: AtomicIsize,
}

impl DockSource {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            rect: Mutex::new(None),
            latest: Mutex::new(FrameBuffer::empty()),
            force: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            hwnd: AtomicIsize::new(0),
        })
    }
}

static PRIMARY: Lazy<Arc<DockSource>> = Lazy::new(DockSource::new);
static EXTRAS: Lazy<Mutex<HashMap<String, Arc<DockSource>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn source(label: &str) -> Option<Arc<DockSource>> {
    if label == "dock" { Some(PRIMARY.clone()) } else { EXTRAS.lock().get(label).cloned() }
}

pub fn attach(app: &AppHandle, label: &str, hwnd: isize) {
    let extra = DockSource::new();
    extra.hwnd.store(hwnd, Ordering::SeqCst);
    EXTRAS.lock().insert(label.into(), extra.clone());
    apply_affinity(hwnd);
    start_worker(app.clone(), label.into(), extra);
}

pub fn detach(label: &str) {
    if let Some(extra) = EXTRAS.lock().remove(label) {
        extra.stopped.store(true, Ordering::SeqCst);
        wake();
    }
}

static STATUS: Lazy<Mutex<String>> = Lazy::new(|| Mutex::new("idle".into()));
/// Parks the capture thread while there is nothing to do.
static WAKE: Lazy<(Mutex<()>, Condvar)> = Lazy::new(|| (Mutex::new(()), Condvar::new()));

/// Settings window ("panel"): its screen rect, its latest frame, and whether it needs a full frame.
static PANEL_RECT: Lazy<Mutex<Option<RECT>>> = Lazy::new(|| Mutex::new(None));
static PANEL: Lazy<Mutex<FrameBuffer>> = Lazy::new(|| Mutex::new(FrameBuffer::empty()));
static PANEL_FORCE: AtomicBool = AtomicBool::new(true);
/// Settings frames are downsampled by this factor (seen through blurred, distorted glass).
const PANEL_SCALE: usize = 2;
const PANEL_FPS: u64 = 60;
/// Box painted over a baked-in pointer, physical px from its hotspot (covers large accessibility cursors).
const POINTER_BOX: (i32, i32, i32, i32) = (-16, -16, 112, 112);

const MAX_FPS: u64 = 30;

fn frame_interval(panel: bool, eco: bool) -> Duration {
    let fps = if eco { ECO_MAX_FPS } else if panel { PANEL_FPS } else { MAX_FPS };
    Duration::from_secs_f64(1.0 / fps as f64)
}

/// « Mode économie » or Windows battery saver: the dock's glass refreshes at most this often.
const ECO_MAX_FPS: u64 = 15;
/// Extra desktop captured around the pill (physical px, clamped to the monitor) so the blur can
/// pull in colour from outside the pill instead of smearing its own edge pixels.
const BLUR_MARGIN: i32 = 64;
/// Safety net for the parked thread; every state change also notifies it explicitly.
const PARK_TIMEOUT: Duration = Duration::from_secs(5);
/// How long AcquireNextFrame blocks (in the kernel) waiting for the desktop to change.
const ACQUIRE_TIMEOUT_MS: u32 = 250;

/// Run `f` on the latest frame, if there is one.
pub fn with_latest<T>(label: &str, f: impl FnOnce(&FrameBuffer) -> T) -> Option<T> {
    let source = source(label)?;
    let frame = source.latest.lock();
    (frame.seq != 0).then(|| f(&frame))
}

/// Run `f` on the latest Settings-window frame, if there is one.
pub fn with_panel<T>(f: impl FnOnce(&FrameBuffer) -> T) -> Option<T> {
    let frame = PANEL.lock();
    (frame.seq != 0).then(|| f(&frame))
}

pub fn status() -> String {
    STATUS.lock().clone()
}

fn set_status(s: &str) {
    let mut status = STATUS.lock();
    if *status != s {
        *status = s.to_string();
    }
}

fn wake() {
    let _guard = WAKE.0.lock();
    WAKE.1.notify_all();
}

/// What to capture: the dock region (liquid-glass theme, known rect, visible dock) and the
/// Settings window region (while it is open).
fn targets(source: &DockSource, primary: bool) -> (Option<RECT>, Option<RECT>) {
    let dock = if !ENABLED.load(Ordering::SeqCst) || source.paused.load(Ordering::SeqCst) { None } else { *source.rect.lock() };
    (dock, if primary { *PANEL_RECT.lock() } else { None })
}

/// Track the Settings window (`hwnd`, screen-space physical `rect`): exclude it from capture and
/// capture what is behind it. `None` (window destroyed) stops and frees the frame.
pub fn set_panel(hwnd: isize, rect: Option<RECT>) {
    let rect = rect.filter(|_| live_supported());
    if rect.is_some() && hwnd != 0 {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        unsafe {
            let mut current = 0u32;
            if GetWindowDisplayAffinity(hwnd, &mut current).is_err() || current != WDA_EXCLUDEFROMCAPTURE.0 {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
        }
    }
    let mut current = PANEL_RECT.lock();
    if *current == rect {
        return;
    }
    *current = rect;
    drop(current);
    if rect.is_none() {
        let mut frame = PANEL.lock();
        frame.seq = 0;
        frame.bgra = Vec::new();
    }
    PANEL_FORCE.store(true, Ordering::SeqCst);
    wake();
}

/// Screen-space physical rect behind the dock pill.
pub fn set_rect(label: &str, rect: RECT) {
    let Some(source) = source(label) else { return };
    let mut current = source.rect.lock();
    if *current != Some(rect) {
        *current = Some(rect);
        source.force.store(true, Ordering::SeqCst);
        drop(current);
        wake();
    }
}

/// Pause while the dock is hidden behind a fullscreen app; resume with a fresh full frame.
pub fn set_paused(paused: bool) {
    pause_source("dock", paused);
}

pub fn pause_source(label: &str, paused: bool) {
    let Some(source) = source(label) else { return };
    if source.paused.swap(paused, Ordering::SeqCst) != paused {
        source.force.store(true, Ordering::SeqCst);
        wake();
    }
}

/// Exclude the dock from capture while live glass is on (so the duplication sees what is behind
/// it, never the dock itself), and clear the exclusion otherwise. Idempotent.
fn apply_affinity(raw: isize) {
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    let wanted = if ENABLED.load(Ordering::SeqCst) { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    unsafe {
        let mut current = 0u32;
        if GetWindowDisplayAffinity(hwnd, &mut current).is_ok() && current == wanted.0 {
            return;
        }
        let _ = SetWindowDisplayAffinity(hwnd, wanted);
    }
}

/// Called from the 500 ms watcher: re-assert the exclusion if a style change dropped it.
pub fn verify_affinity() {
    if ENABLED.load(Ordering::SeqCst) {
        apply_affinity(PRIMARY.hwnd.load(Ordering::SeqCst));
        for source in EXTRAS.lock().values() {
            apply_affinity(source.hwnd.load(Ordering::SeqCst));
        }
    }
}

fn inflate(rect: &RECT, by: i32) -> RECT {
    RECT { left: rect.left - by, top: rect.top - by, right: rect.right + by, bottom: rect.bottom + by }
}

/// Where the pill sits inside the captured (padded, monitor-clamped) region: `[x, y, w, h]`.
fn inner_rect(captured: &RECT, pill: &RECT) -> [u32; 4] {
    let x = (pill.left - captured.left).max(0);
    let y = (pill.top - captured.top).max(0);
    let w = (pill.right.min(captured.right) - pill.left.max(captured.left)).max(1);
    let h = (pill.bottom.min(captured.bottom) - pill.top.max(captured.top)).max(1);
    [x as u32, y as u32, w as u32, h as u32]
}

/// The live backdrop needs WDA_EXCLUDEFROMCAPTURE (Windows 10 2004+).
pub fn live_supported() -> bool {
    crate::win32::os::version().capture_exclusion()
}

/// Toggle capture and the dock's capture exclusion together.
pub fn set_enabled(app: &AppHandle, enabled: bool) {
    let enabled = enabled && live_supported();
    let was = ENABLED.swap(enabled, Ordering::SeqCst);
    if was == enabled {
        return;
    }
    if let Some(dock) = app.get_webview_window("dock") {
        if let Ok(raw) = dock.hwnd() {
            PRIMARY.hwnd.store(raw.0 as isize, Ordering::SeqCst);
        }
    }
    let mut sources = vec![PRIMARY.clone()];
    sources.extend(EXTRAS.lock().values().cloned());
    for source in sources {
        apply_affinity(source.hwnd.load(Ordering::SeqCst));
        source.force.store(true, Ordering::SeqCst);
        if !enabled { *source.latest.lock() = FrameBuffer::empty(); }
    }
    wake();
}

struct Capture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    desktop: RECT,
    /// One reused staging texture per region (0 = dock, 1 = Settings window).
    staging: [Option<(ID3D11Texture2D, u32, u32)>; 2],
    metadata: Vec<u8>,
    /// Settings frame being built; swapped with the published buffer (no per-frame allocation).
    scratch: Vec<u8>,
}

fn contains_point(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn find_output(target: &RECT) -> Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> {
    let cx = (target.left + target.right) / 2;
    let cy = (target.top + target.bottom) / 2;
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() && contains_point(&desc.DesktopCoordinates, cx, cy) {
                        let output1: IDXGIOutput1 = output.cast().ok()?;
                        return Some((adapter, output1, desc));
                    }
                }
                o += 1;
            }
            a += 1;
        }
    }
    None
}

impl Capture {
    fn create(target: &RECT) -> Result<Capture, String> {
        let (adapter, output, desc) = find_output(target).ok_or("no DXGI output under the dock")?;
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
            return Err("rotated displays are not supported by liquid glass".into());
        }
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or("no D3D11 device")?;
            let context = context.ok_or("no D3D11 context")?;
            let duplication = output.DuplicateOutput(&device).map_err(|e| format!("DuplicateOutput: {e}"))?;
            Ok(Capture { device, context, duplication, desktop: desc.DesktopCoordinates, staging: [None, None], metadata: Vec::new(), scratch: Vec::new() })
        }
    }

    /// Dock rect clamped to this output, in output-relative coordinates.
    fn local_rect(&self, screen: &RECT) -> Option<RECT> {
        let left = screen.left.max(self.desktop.left) - self.desktop.left;
        let top = screen.top.max(self.desktop.top) - self.desktop.top;
        let right = screen.right.min(self.desktop.right) - self.desktop.left;
        let bottom = screen.bottom.min(self.desktop.bottom) - self.desktop.top;
        if right - left < 4 || bottom - top < 4 { None } else { Some(RECT { left, top, right, bottom }) }
    }

    /// True if any dirty or move rect of the current frame touches `local`.
    fn region_changed(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, local: &RECT) -> bool {
        let size = info.TotalMetadataBufferSize as usize;
        if size == 0 {
            return false;
        }
        if self.metadata.len() < size {
            self.metadata.resize(size, 0);
        }
        unsafe {
            let mut required = 0u32;
            if self
                .duplication
                .GetFrameMoveRects(size as u32, self.metadata.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT, &mut required)
                .is_ok()
            {
                let count = required as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                let moves = std::slice::from_raw_parts(self.metadata.as_ptr() as *const DXGI_OUTDUPL_MOVE_RECT, count);
                if moves.iter().any(|m| intersects(&m.DestinationRect, local)) {
                    return true;
                }
            }
            let mut required = 0u32;
            if self
                .duplication
                .GetFrameDirtyRects(size as u32, self.metadata.as_mut_ptr() as *mut RECT, &mut required)
                .is_ok()
            {
                let count = required as usize / std::mem::size_of::<RECT>();
                let dirty = std::slice::from_raw_parts(self.metadata.as_ptr() as *const RECT, count);
                return dirty.iter().any(|d| intersects(d, local));
            }
        }
        // Metadata unreadable: be safe and refresh.
        true
    }

    fn staging_for(&mut self, slot: usize, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
        if let Some((tex, sw, sh)) = &self.staging[slot] {
            if *sw == w && *sh == h {
                return Ok(tex.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| format!("CreateTexture2D: {e}"))?;
        let tex = tex.ok_or("no staging texture")?;
        self.staging[slot] = Some((tex.clone(), w, h));
        Ok(tex)
    }

    /// Copy the dock region into the shared, reused frame buffer. Returns the new sequence number,
    /// or `None` when the pixels are identical to the frame already published.
    ///
    /// The identity check is what keeps the capture idle: the dock repainting its own glass makes
    /// DWM report the dock rect as dirty even though the dock is excluded from the captured image,
    /// so without it every published frame would trigger a repaint, which triggers a "changed"
    /// frame, and so on at `MAX_FPS` forever.
    fn read_region(&mut self, frame_tex: &ID3D11Texture2D, local: &RECT, inner: [u32; 4], slot: usize, target: &Mutex<FrameBuffer>) -> Result<Option<u64>, String> {
        let w = (local.right - local.left) as u32;
        let h = (local.bottom - local.top) as u32;
        let staging = self.staging_for(slot, w, h)?;
        let region = D3D11_BOX {
            left: local.left as u32,
            top: local.top as u32,
            front: 0,
            right: local.right as u32,
            bottom: local.bottom as u32,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, frame_tex, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| format!("Map: {e}"))?;
            let row_bytes = w as usize * 4;
            let mut frame = target.lock();
            let src = mapped.pData as *const u8;
            let row = |y: usize| std::slice::from_raw_parts(src.add(y * mapped.RowPitch as usize), row_bytes);
            let same_size = frame.seq != 0 && frame.inner == inner && frame.width == w && frame.height == h && frame.bgra.len() == row_bytes * h as usize;
            if same_size && frame.bgra.chunks_exact(row_bytes).enumerate().all(|(y, old)| old == row(y)) {
                self.context.Unmap(&staging, 0);
                return Ok(None);
            }
            // No-op (no allocation) unless the dock rect changed size.
            frame.bgra.resize(row_bytes * h as usize, 0);
            for (y, out) in frame.bgra.chunks_exact_mut(row_bytes).enumerate() {
                out.copy_from_slice(row(y));
            }
            self.context.Unmap(&staging, 0);
            frame.width = w;
            frame.height = h;
            frame.inner = inner;
            frame.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(frame.seq))
        }
    }

    /// The Settings region, downsampled to RGBA into `PANEL` with its mean luminance. `pointer` (output-
    /// local px): a baked-in cursor to paint over. `inner` is in full-resolution window px. `None` when
    /// the pixels match the published frame.
    fn read_panel(&mut self, frame_tex: &ID3D11Texture2D, local: &RECT, inner: [u32; 4], pointer: Option<(i32, i32)>) -> Result<Option<u64>, String> {
        let w = (local.right - local.left) as u32;
        let h = (local.bottom - local.top) as u32;
        let staging = self.staging_for(1, w, h)?;
        let region = D3D11_BOX { left: local.left as u32, top: local.top as u32, front: 0, right: local.right as u32, bottom: local.bottom as u32, back: 1 };
        let (w2, h2) = (w as usize / PANEL_SCALE, h as usize / PANEL_SCALE);
        if w2 == 0 || h2 == 0 {
            return Ok(None);
        }
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, frame_tex, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| format!("Map: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (h as usize - 1) + w as usize * 4);
            downsample_bgra_to_rgba(src, pitch, w2, h2, &mut self.scratch);
            self.context.Unmap(&staging, 0);
        }
        if let Some((px, py)) = pointer {
            let (x0, y0, x1, y1) = POINTER_BOX;
            let s = PANEL_SCALE as i32;
            let (lx, ly) = (px - local.left, py - local.top);
            fill_from_above(&mut self.scratch, w2, h2, ((lx + x0) / s, (ly + y0) / s, (lx + x1) / s, (ly + y1) / s));
        }
        let inner = inner.map(|v| v / PANEL_SCALE as u32);
        let mut frame = PANEL.lock();
        if frame.seq != 0 && frame.width as usize == w2 && frame.height as usize == h2 && frame.inner == inner && frame.bgra == self.scratch {
            return Ok(None);
        }
        std::mem::swap(&mut frame.bgra, &mut self.scratch);
        frame.width = w2 as u32;
        frame.height = h2 as u32;
        frame.inner = inner;
        frame.lum = mean_luminance(&frame.bgra, w2, h2);
        frame.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Some(frame.seq))
    }
}

/// 2×2 box downsample of BGRA rows (`pitch` bytes apart) into tightly packed opaque RGBA, `w2`×`h2`.
fn downsample_bgra_to_rgba(src: &[u8], pitch: usize, w2: usize, h2: usize, out: &mut Vec<u8>) {
    out.resize(w2 * h2 * 4, 0);
    for y in 0..h2 {
        let (r0, r1) = (&src[2 * y * pitch..], &src[(2 * y + 1) * pitch..]);
        let dst = &mut out[y * w2 * 4..(y + 1) * w2 * 4];
        for x in 0..w2 {
            let i = 8 * x;
            let avg = |c: usize| ((r0[i + c] as u16 + r0[i + 4 + c] as u16 + r1[i + c] as u16 + r1[i + 4 + c] as u16 + 2) / 4) as u8;
            dst[4 * x] = avg(2);
            dst[4 * x + 1] = avg(1);
            dst[4 * x + 2] = avg(0);
            dst[4 * x + 3] = 255;
        }
    }
}

/// Paint the box `(x0, y0, x1, y1)` (exclusive end, clamped) with the row just above it (below it at
/// the top edge): behind blurred, distorted glass a baked-in pointer simply disappears.
fn fill_from_above(px: &mut [u8], w: usize, h: usize, (x0, y0, x1, y1): (i32, i32, i32, i32)) {
    let clamp = |v: i32, max: usize| v.clamp(0, max as i32) as usize;
    let (x0, x1, y0, y1) = (clamp(x0, w), clamp(x1, w), clamp(y0, h), clamp(y1, h));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let source = if y0 > 0 { y0 - 1 } else if y1 < h { y1 } else { return };
    let row = px[(source * w + x0) * 4..(source * w + x1) * 4].to_vec();
    for y in y0..y1 {
        px[(y * w + x0) * 4..(y * w + x1) * 4].copy_from_slice(&row);
    }
}

/// Mean relative luminance (WCAG, linearised sRGB) of an RGBA image, sampled every 4th pixel each way.
fn mean_luminance(rgba: &[u8], w: usize, h: usize) -> f32 {
    static LINEAR: Lazy<[f32; 256]> = Lazy::new(|| {
        std::array::from_fn(|v| {
            let c = v as f32 / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        })
    });
    let (mut sum, mut n) = (0.0f32, 0u32);
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            let i = (y * w + x) * 4;
            sum += 0.2126 * LINEAR[rgba[i] as usize] + 0.7152 * LINEAR[rgba[i + 1] as usize] + 0.0722 * LINEAR[rgba[i + 2] as usize];
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { sum / n as f32 }
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok().map(|_| (p.x, p.y))
}

pub fn start(app: AppHandle) {
    start_worker(app, "dock".into(), PRIMARY.clone());
}

fn start_worker(app: AppHandle, label: String, source: Arc<DockSource>) {
    let primary = label == "dock";
    std::thread::Builder::new()
        .name("winglass-dxgi".into())
        .spawn(move || {
            let mut capture: Option<Capture> = None;
            while !source.stopped.load(Ordering::SeqCst) {
                let (dock, panel) = targets(&source, primary);
                let Some(anchor) = dock.or(panel) else {
                    // Fully paused: release the duplication + device and park until woken.
                    capture = None;
                    set_status(if source.paused.load(Ordering::SeqCst) && ENABLED.load(Ordering::SeqCst) { "paused (fullscreen)" } else { "idle" });
                    let mut guard = WAKE.0.lock();
                    if targets(&source, primary) == (None, None) && !source.stopped.load(Ordering::SeqCst) {
                        WAKE.1.wait_for(&mut guard, PARK_TIMEOUT);
                    }
                    continue;
                };

                // (Re)create when missing or when the dock (or, without it, Settings) moved to another
                // output. A Settings window on another output than the dock gets no frames: its page
                // falls back to frosted glass.
                let stale = capture.as_ref().is_some_and(|c| {
                    let cx = (anchor.left + anchor.right) / 2;
                    let cy = (anchor.top + anchor.bottom) / 2;
                    !contains_point(&c.desktop, cx, cy)
                });
                if stale {
                    // Release the previous output before acquiring a new one.
                    capture = None;
                }
                if capture.is_none() {
                    match Capture::create(&anchor) {
                        Ok(c) => {
                            capture = Some(c);
                            source.force.store(true, Ordering::SeqCst);
                            if primary { PANEL_FORCE.store(true, Ordering::SeqCst); }
                            set_status("running");
                        }
                        Err(err) => {
                            set_status(&format!("error: {err}"));
                            capture = None;
                            std::thread::sleep(Duration::from_millis(1000));
                            continue;
                        }
                    }
                }
                let Some(cap) = capture.as_mut() else { continue };
                // Dock: a margin around the pill; `inner` tells the shader where the pill is.
                let dock_region = dock.and_then(|rect| Some((cap.local_rect(&inflate(&rect, BLUR_MARGIN))?, cap.local_rect(&rect)?)));
                // Settings: exactly its own rect (clamped to this output).
                let panel_region = panel.and_then(|rect| cap.local_rect(&rect).map(|local| (local, rect)));
                if dock_region.is_none() && panel_region.is_none() {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }

                let started = Instant::now();
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                // A forced refresh (new rect, resume) cannot wait for the desktop to change: a static
                // desktop never presents again, so the duplication is re-created below — its first
                // AcquireNextFrame always returns the complete current image.
                let dock_force = dock_region.is_some() && source.force.load(Ordering::SeqCst);
                let panel_force = panel_region.is_some() && PANEL_FORCE.load(Ordering::SeqCst);
                let forced = dock_force || panel_force;
                let timeout = if forced { 100 } else { ACQUIRE_TIMEOUT_MS };
                match unsafe { cap.duplication.AcquireNextFrame(timeout, &mut info, &mut resource) } {
                    Ok(()) => {}
                    Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        if forced {
                            capture = None;
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        continue;
                    }
                    Err(err) => {
                        // DXGI_ERROR_ACCESS_LOST (mode change, secure desktop, UAC) or similar.
                        // Logged once per distinct code: a GPU reset or device removal leaves a trace in exit.log.
                        let code = err.code().0;
                        if LAST_ERROR.swap(code, Ordering::Relaxed) != code {
                            crate::win32::exit_log(&format!("dxgi: AcquireNextFrame failed 0x{:08X}", code as u32));
                        }
                        capture = None;
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }

                let presented = info.AccumulatedFrames > 0 && info.LastPresentTime != 0;
                let texture = resource.as_ref().and_then(|r| r.cast::<ID3D11Texture2D>().ok());
                if let (Some(texture), Some((local, pill))) = (texture.as_ref(), dock_region) {
                    if dock_force || (presented && cap.region_changed(&info, &local)) {
                        match cap.read_region(texture, &local, inner_rect(&local, &pill), 0, &source.latest) {
                            Ok(seq) => {
                                let current = source.rect.lock();
                                if *current == dock {
                                    source.force.store(false, Ordering::SeqCst);
                                }
                                drop(current);
                                if let Some(seq) = seq {
                                    let _ = app.emit_to(label.as_str(), "glass:frame", seq);
                                }
                            }
                            Err(err) => set_status(&format!("error: {err}")),
                        }
                    }
                }
                // AcquireNextFrame can block while the user moves Settings.
                let current_panel = if primary { *PANEL_RECT.lock() } else { None };
                let panel_region = current_panel.and_then(|rect| cap.local_rect(&rect).map(|local| (local, rect)));
                let panel_force = panel_force || current_panel != panel;
                if let (Some(texture), Some((local, rect))) = (texture.as_ref(), panel_region) {
                    if panel_force || (presented && cap.region_changed(&info, &local)) {
                        let pointer = cursor_pos().filter(|&(x, y)| contains_point(&rect, x, y));
                        // `inner` = where the captured (output-clamped) area sits inside the window.
                        let screen = RECT { left: local.left + cap.desktop.left, top: local.top + cap.desktop.top, right: local.right + cap.desktop.left, bottom: local.bottom + cap.desktop.top };
                        let baked = pointer.map(|(x, y)| (x - cap.desktop.left, y - cap.desktop.top));
                        match cap.read_panel(texture, &local, inner_rect(&rect, &screen), baked) {
                            Ok(seq) => {
                                // A move during readback still needs a frame at its new coordinates.
                                let current = PANEL_RECT.lock();
                                if *current == Some(rect) {
                                    PANEL_FORCE.store(false, Ordering::SeqCst);
                                }
                                drop(current);
                                if let Some(seq) = seq {
                                    let _ = app.emit_to("settings", "glass:panel", seq);
                                }
                            }
                            Err(err) => set_status(&format!("error: {err}")),
                        }
                    }
                }
                drop(texture);
                drop(resource);
                unsafe {
                    let _ = cap.duplication.ReleaseFrame();
                }
                // Cap the loop at the active capture rate whether or not a region changed: changes elsewhere on screen
                // (video, scrolling) would otherwise wake this thread at the refresh rate. DXGI
                // accumulates dirty rects across the frames skipped meanwhile.
                let frame_budget = frame_interval(panel_region.is_some(), crate::win32::os::eco());
                let spent = started.elapsed();
                if spent < frame_budget {
                    std::thread::sleep(frame_budget - spent);
                }
            }
        })
        .expect("spawn DXGI capture thread");
}

#[cfg(test)]
mod tests {
    #[test]
    fn secondary_dock_frames_are_isolated_and_removed_on_detach() {
        let label = "dock-extra-test";
        let extra = DockSource::new();
        EXTRAS.lock().insert(label.into(), extra.clone());
        extra.latest.lock().seq = 17;
        assert_eq!(with_latest(label, |f| f.seq), Some(17));
        assert_eq!(with_latest("dock-extra-missing", |f| f.seq), None);
        assert!(!Arc::ptr_eq(&source("dock").unwrap(), &extra));
        pause_source(label, true);
        assert!(extra.paused.load(Ordering::SeqCst));
        extra.force.store(false, Ordering::SeqCst);
        pause_source(label, false);
        assert!(!extra.paused.load(Ordering::SeqCst));
        assert!(extra.force.load(Ordering::SeqCst));
        detach(label);
        assert!(extra.stopped.load(Ordering::SeqCst));
        assert!(source(label).is_none());
    }

    #[test]
    fn settings_get_a_shorter_frame_budget_except_in_eco_mode() {
        assert!(frame_interval(true, false) <= Duration::from_millis(17));
        assert!(frame_interval(true, false) < frame_interval(false, false));
        assert_eq!(frame_interval(true, true), frame_interval(false, true));
    }

    use super::*;

    #[test]
    fn inner_rect_locates_the_pill_inside_the_padded_capture() {
        // Margin fully available on every side.
        let pill = RECT { left: 400, top: 700, right: 2157, bottom: 758 };
        assert_eq!(inner_rect(&inflate(&pill, 48), &pill), [48, 48, 1757, 58]);
        // Dock near the bottom of a 1440px monitor: the margin below is clamped to 10px.
        let pill = RECT { left: 401, top: 1372, right: 2158, bottom: 1430 };
        let captured = RECT { left: 353, top: 1324, right: 2206, bottom: 1440 };
        assert_eq!(inner_rect(&captured, &pill), [48, 48, 1757, 58]);
        assert_eq!(captured.bottom - captured.top, 116);
        // Dock flush with the top-left corner: no margin above or to the left.
        let pill = RECT { left: 0, top: 0, right: 800, bottom: 58 };
        assert_eq!(inner_rect(&RECT { left: 0, top: 0, right: 848, bottom: 106 }, &pill), [0, 0, 800, 58]);
    }

    #[test]
    fn panel_frames_are_half_resolution_rgba() {
        // 4×2 BGRA, pitch 20 (4 bytes of row padding): two 2×2 blocks, solid blue and mid grey.
        let mut src = vec![0u8; 40];
        for y in 0..2 {
            for x in 0..4 {
                let px = if x < 2 { [255, 0, 0, 255] } else { [100, 100, 100, 255] };
                src[y * 20 + x * 4..y * 20 + x * 4 + 4].copy_from_slice(&px);
            }
        }
        let mut out = Vec::new();
        downsample_bgra_to_rgba(&src, 20, 2, 1, &mut out);
        assert_eq!(out, vec![0, 0, 255, 255, 100, 100, 100, 255]);
        assert!(mean_luminance(&[255; 16], 2, 2) > 0.999);
        assert_eq!(mean_luminance(&[0, 0, 0, 255], 1, 1), 0.0);
    }

    #[test]
    fn a_baked_pointer_is_painted_over_from_the_row_above() {
        // 3×3 image, rows 10, 20, 30 (all channels); a pointer box over the centre pixel.
        let mut px: Vec<u8> = [10u8, 20, 30].iter().flat_map(|&v| [v; 12]).collect();
        fill_from_above(&mut px, 3, 3, (1, 1, 2, 2));
        assert_eq!(&px[16..20], &[10, 10, 10, 10]);
        assert_eq!(&px[12..16], &[20, 20, 20, 20]);
        // Box at the top edge: filled from the row below; out-of-range boxes are clamped or ignored.
        fill_from_above(&mut px, 3, 3, (0, -5, 3, 1));
        assert_eq!(&px[0..12], &px[12..24]);
        assert_eq!(&px[0..4], &[20, 20, 20, 20]);
        fill_from_above(&mut px, 3, 3, (5, 5, 9, 9));
    }

    #[test]
    fn panel_capture_offset_is_the_captured_area_inside_the_window() {
        // Settings fully on the output: the capture is the whole window.
        let window = RECT { left: 780, top: 380, right: 1780, bottom: 1060 };
        assert_eq!(inner_rect(&window, &window), [0, 0, 1000, 680]);
        // Hanging 200 px off the left edge of an output starting at x = 0: the capture starts 200 px in.
        let window = RECT { left: -200, top: 100, right: 800, bottom: 780 };
        let captured = RECT { left: 0, top: 100, right: 800, bottom: 780 };
        assert_eq!(inner_rect(&window, &captured), [200, 0, 800, 680]);
    }
}
