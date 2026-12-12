//! Hidden top-level "sentinel" window running its own message loop.
//!
//! It owns everything that must react even when the webviews are wedged:
//! * global emergency hotkey Ctrl+Alt+Shift+R (RegisterHotKey)
//! * WM_QUERYENDSESSION / WM_ENDSESSION (logoff / shutdown) -> restore taskbar
//! * "TaskbarCreated" broadcast (Explorer restart) -> re-apply taskbar mode
//! * EVENT_SYSTEM_FOREGROUND WinEvent hook -> last external foreground window

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use once_cell::sync::OnceCell;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, SendInput,
    UnregisterHotKey, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GetMessageW,
    MSG, SendMessageTimeoutW, SMTO_ABORTIFHUNG, RegisterClassW, RegisterWindowMessageW, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_ENDSESSION, WM_HOTKEY, WM_QUERYENDSESSION, WNDCLASSW,
    WM_CLOSE, WS_EX_TOOLWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_POPUP, LWA_ALPHA,
    SetLayeredWindowAttributes, ShowWindow, SW_SHOWNOACTIVATE, DestroyWindow, PostThreadMessageW, WM_QUIT, WM_DEVICECHANGE,
    CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// `dbt.h`: a device (here a volume, broadcast to every top-level window) arrived / was removed.
const DBT_DEVICEARRIVAL: u32 = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: u32 = 0x8004;
use windows::core::w;

use super::taskbar;

pub const HOTKEY_RESTORE_ID: i32 = 0x4C42; // "LB"
const WM_BIND_DOCK: u32 = WM_APP + 2;
const DOCK_KEY: i32 = HOTKEY_RESTORE_ID + 1;
static SENTINEL: AtomicIsize = AtomicIsize::new(0);

fn parse_shortcut(value: &str) -> Option<(u32, u32)> {
    if value.is_empty() { return Some((0, 0)); }
    let (keys, letter) = value.rsplit_once('+')?;
    let [key @ (b'A'..=b'Z' | b'0'..=b'9')] = letter.as_bytes() else { return None };
    let mut modifiers = MOD_NOREPEAT;
    for name in keys.split('+') {
        let flag = match name {
            "Ctrl" => MOD_CONTROL,
            "Alt" => MOD_ALT,
            "Shift" => MOD_SHIFT,
            _ => return None,
        };
        if modifiers.contains(flag) { return None; }
        modifiers |= flag;
    }
    if modifiers.0 & (MOD_CONTROL | MOD_ALT).0 == 0
        || (*key == b'R' && modifiers.contains(MOD_CONTROL | MOD_ALT | MOD_SHIFT)) {
        return None;
    }
    Some((modifiers.0, *key as u32))
}

pub fn bind_dock(value: &str) -> Result<(), String> {
    let (flags, key) = parse_shortcut(value).ok_or("Invalid shortcut")?;
    let hwnd = HWND(SENTINEL.load(Ordering::Acquire) as _);
    if hwnd.is_invalid() { return Err("Shortcut service unavailable".into()); }
    let mut accepted = 0;
    let sent = unsafe {
        SendMessageTimeoutW(hwnd, WM_BIND_DOCK, WPARAM(flags as usize), LPARAM(key as isize),
            SMTO_ABORTIFHUNG, 1000, Some(&mut accepted))
    };
    if sent.0 == 0 || accepted == 0 {
        return Err("Shortcut unavailable".into());
    }
    Ok(())
}

#[test]
fn dock_shortcuts_protect_the_emergency_chord() {
    assert_eq!(parse_shortcut(""), Some((0, 0)));
    assert!(parse_shortcut("Alt+Shift+D").is_some());
    for bad in ["Shift+A", "R", "Ctrl+Alt+Shift+R", "Ctrl+Ctrl+K", "Ctrl+AB"] {
        assert!(parse_shortcut(bad).is_none());
    }
}

const WM_OPEN_START: u32 = WM_APP + 1;
const START_KEY_INPUT: usize = 0x57474C53;
static START_READY: AtomicBool = AtomicBool::new(false);

pub fn enable_start_key() {
    START_READY.store(true, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy)]
pub enum SentinelEvent {
    EmergencyRestore,
    ToggleDock,
    ToggleStart,
    SessionEnding,
    /// WM_CLOSE (e.g. a graceful `taskkill`): restore and quit the whole app.
    CloseRequested,
    TaskbarRecreated,
    /// A volume arrived or left (WM_DEVICECHANGE): the USB widget re-lists its drives.
    DevicesChanged,
    ForegroundChanged(isize),
}

type Callback = Box<dyn Fn(SentinelEvent) + Send + Sync>;

static CALLBACK: OnceCell<Callback> = OnceCell::new();
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_EXTERNAL_FOREGROUND: AtomicIsize = AtomicIsize::new(0);
/// Sentinel thread id (0 = not running), for `stop`.
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
static KEYBOARD_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Last foreground window that does not belong to winglass.
pub fn last_external_foreground() -> isize {
    LAST_EXTERNAL_FOREGROUND.load(Ordering::SeqCst)
}

fn dispatch(event: SentinelEvent) {
    if let Some(cb) = CALLBACK.get() {
        cb(event);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_BIND_DOCK => {
            // Reserve the new combination before releasing the old one.
            thread_local! { static ACTIVE: Cell<i32> = const { Cell::new(0) }; }
            ACTIVE.with(|active| {
                let old = active.get();
                let next = if old == DOCK_KEY { DOCK_KEY + 1 } else { DOCK_KEY };
                if lparam.0 != 0 && unsafe { RegisterHotKey(Some(hwnd), next, HOT_KEY_MODIFIERS(wparam.0 as u32), lparam.0 as u32) }.is_err() {
                    return LRESULT(0);
                }
                if old != 0 { let _ = unsafe { UnregisterHotKey(Some(hwnd), old) }; }
                active.set(if lparam.0 == 0 { 0 } else { next });
                LRESULT(1)
            })
        }
        WM_HOTKEY if [DOCK_KEY, DOCK_KEY + 1].contains(&(wparam.0 as i32)) => {
            dispatch(SentinelEvent::ToggleDock);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_RESTORE_ID => {
            taskbar::restore();
            dispatch(SentinelEvent::EmergencyRestore);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            taskbar::restore();
            dispatch(SentinelEvent::SessionEnding);
            LRESULT(1)
        }
        WM_ENDSESSION => {
            taskbar::restore();
            LRESULT(0)
        }
        WM_DEVICECHANGE if matches!(wparam.0 as u32, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE) => {
            dispatch(SentinelEvent::DevicesChanged);
            LRESULT(1)
        }
        WM_CLOSE => {
            taskbar::restore();
            dispatch(SentinelEvent::CloseRequested);
            LRESULT(0)
        }
        _ => {
            let created = TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
            if created != 0 && msg == created {
                dispatch(SentinelEvent::TaskbarRecreated);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StartKeyAction {
    Forward,
    Swallow,
    Toggle,
    Replay(u16),
}

#[derive(Clone, Copy, Default)]
struct WindowsKeys {
    pending: u16,
    forwarded: u8,
}

fn win_bit(vk: u16) -> u8 {
    if vk == VK_LWIN.0 { 1 } else if vk == VK_RWIN.0 { 2 } else { 0 }
}

impl WindowsKeys {
    fn update(&mut self, vk: u16, down: bool, modified: bool) -> StartKeyAction {
        let bit = win_bit(vk);
        if self.pending != 0 {
            if vk == self.pending {
                if down {
                    return StartKeyAction::Swallow;
                }
                self.pending = 0;
                return StartKeyAction::Toggle;
            }
            if down {
                let win = std::mem::take(&mut self.pending);
                self.forwarded |= win_bit(win) | bit;
                return StartKeyAction::Replay(win);
            }
        }
        if bit == 0 {
            return StartKeyAction::Forward;
        }
        if down {
            if self.forwarded != 0 || modified {
                self.forwarded |= bit;
                return StartKeyAction::Forward;
            }
            self.pending = vk;
        } else if self.forwarded & bit != 0 {
            self.forwarded &= !bit;
            return StartKeyAction::Forward;
        }
        // Never send an unmatched Win release to the shell after swallowing its press.
        StartKeyAction::Swallow
    }
}

thread_local! {
    static WIN_KEYS: Cell<WindowsKeys> = const { Cell::new(WindowsKeys { pending: 0, forwarded: 0 }) };
}

unsafe extern "system" fn start_key_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && START_READY.load(Ordering::Relaxed) {
        let key = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
        let msg = message.0 as u32;
        if key.dwExtraInfo != START_KEY_INPUT && matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
            let vk = key.vkCode as u16;
            let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let modified = down && (vk == VK_LWIN.0 || vk == VK_RWIN.0)
                && [VK_CONTROL, VK_SHIFT, VK_MENU].iter().any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 });
            let action = WIN_KEYS.with(|state| {
                let mut keys = state.get();
                let action = keys.update(vk, down, modified);
                state.set(keys);
                action
            });
            match action {
                StartKeyAction::Forward => {}
                StartKeyAction::Swallow => return LRESULT(1),
                StartKeyAction::Toggle => {
                    let thread = THREAD_ID.load(Ordering::Relaxed);
                    let _ = unsafe { PostThreadMessageW(thread, WM_OPEN_START, WPARAM(0), LPARAM(0)) };
                    return LRESULT(1);
                }
                StartKeyAction::Replay(win) => {
                    // Replay both key-downs together and in order. Their physical key-ups
                    // pass through normally. A lone Win never reaches the system shell.
                    let input_key = |vk, scan, flags| INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 { ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: scan,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: START_KEY_INPUT,
                        } },
                    };
                    let flags = if key.flags.contains(LLKHF_EXTENDED) { KEYEVENTF_EXTENDEDKEY } else { Default::default() };
                    let input = [input_key(win, 0, KEYEVENTF_EXTENDEDKEY), input_key(vk, key.scanCode as u16, flags)];
                    if unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) } == input.len() as u32 {
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, message, data) }
}

#[cfg(test)]
mod tests {
    use super::{StartKeyAction::*, VK_LWIN, VK_RWIN, WindowsKeys};

    #[test]
    fn only_a_lone_windows_key_release_toggles_start() {
        let mut keys = WindowsKeys::default();
        for win in [VK_LWIN.0, VK_RWIN.0] {
            assert_eq!(keys.update(win, true, false), Swallow);
            assert_eq!(keys.update(win, true, false), Swallow);
            assert_eq!(keys.update(win, false, false), Toggle);
            assert_eq!(keys.update(win, false, false), Swallow);

            assert_eq!(keys.update(win, true, false), Swallow);
            assert_eq!(keys.update(u16::from(b'E'), true, false), Replay(win));
            assert_eq!(keys.update(u16::from(b'E'), false, false), Forward);
            assert_eq!(keys.update(win, false, false), Forward);

            assert_eq!(keys.update(win, true, true), Forward);
            assert_eq!(keys.update(win, false, false), Forward);
        }
    }
}

unsafe extern "system" fn foreground_hook(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // OBJID_WINDOW == 0; WINEVENT_SKIPOWNPROCESS already filters winglass's own windows.
    if id_object == 0 && !hwnd.is_invalid() {
        LAST_EXTERNAL_FOREGROUND.store(hwnd.0 as isize, Ordering::SeqCst);
        dispatch(SentinelEvent::ForegroundChanged(hwnd.0 as isize));
    }
}

/// End the sentinel's message loop (app exit). Restoration never depends on it: every exit path
/// restores the taskbar itself.
pub fn stop() {
    let keyboard = KEYBOARD_THREAD_ID.swap(0, Ordering::SeqCst);
    if keyboard != 0 {
        unsafe {
            let _ = PostThreadMessageW(keyboard, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    let tid = THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn start_keyboard_hook() {
    let spawn = std::thread::Builder::new().name("winglass-start-key".into()).spawn(|| unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let handle = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(start_key_hook), Some(instance.into()), 0) {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("[winglass] could not register the Start key hook: {error}");
                return;
            }
        };
        let mut message = MSG::default();
        // Create the input queue before publishing its id. Keep this thread free of
        // webview work so slow focus changes can't exceed the low-level hook timeout.
        use windows::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, PeekMessageW};
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        KEYBOARD_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
        let _ = UnhookWindowsHookEx(handle);
    });
    if let Err(error) = spawn {
        eprintln!("[winglass] could not start the keyboard hook thread: {error}");
    }
}

/// Spawn the sentinel thread. If the hotkey is already owned by another program the failure is
/// logged and the rest of the sentinel (session-end + Explorer restart handling) still runs.
pub fn start(shortcut: String, callback: Callback) {
    let _ = CALLBACK.set(callback);
    std::thread::Builder::new()
        .name("winglass-sentinel".into())
        .spawn(move || unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("WinGlassSentinelWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);
            TASKBAR_CREATED_MSG.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::SeqCst);

            // A real top-level window: HWND_MESSAGE windows do not receive WM_QUERYENDSESSION or
            // broadcast messages such as TaskbarCreated. It is *visible* (1x1, fully transparent,
            // off-screen, click-through, never activated) so a graceful `taskkill` still has a
            // window to send WM_CLOSE to while the dock and toast are hidden behind a fullscreen app.
            let hwnd = match CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                class_name,
                w!("winglass sentinel"),
                WS_POPUP,
                -32000,
                -32000,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            ) {
                Ok(h) => h,
                Err(err) => {
                    eprintln!("[winglass] sentinel window creation failed: {err}");
                    return;
                }
            };

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            if let Err(err) = RegisterHotKey(
                Some(hwnd),
                HOTKEY_RESTORE_ID,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                u32::from(b'R'),
            ) {
                eprintln!("[winglass] could not register Ctrl+Alt+Shift+R: {err}");
            }

            // Out of context: Windows posts the event to this thread's queue, nothing is loaded
            // into other processes.
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_hook),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
            SENTINEL.store(hwnd.0 as isize, Ordering::Release);
            if !shortcut.is_empty() && bind_dock(&shortcut).is_err() {
                eprintln!("[winglass] dock shortcut unavailable");
            }
            start_keyboard_hook();

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message == WM_OPEN_START && msg.hwnd.is_invalid() {
                    dispatch(SentinelEvent::ToggleStart);
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // `stop` (app exit): the hook, the hotkey and the window are released on this thread.
            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_RESTORE_ID);
            let _ = DestroyWindow(hwnd);
        })
        .expect("spawn sentinel thread");
}
