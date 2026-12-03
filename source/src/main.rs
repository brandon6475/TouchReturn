//! Touch Return
//!
//! Windows has one cursor, and touching a touchscreen moves it. This tray app
//! puts the cursor back where your mouse left it after each touch, and can
//! optionally send your typing back to the window you were using before.
//!
//! Design goals: zero work while you're only using the mouse and keyboard.
//! - Touches are detected with Raw Input from the touchscreen itself (async,
//!   never sits in the input path, only wakes the app while you're touching).
//! - The "where was the mouse" question is answered after the fact from the
//!   system's own mouse-move history (GetMouseMovePointsEx), so no mouse hook
//!   or mouse tracking runs during normal use.
//! - A keyboard hook only exists between a touch and your next keypress, and
//!   only if "send typing back" is turned on.

#![windows_subsystem = "windows"]

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Accessibility::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Input::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------------------
// Tuning
// ---------------------------------------------------------------------------

/// How long after the last touch report the cursor is sent home. Long enough
/// that double-taps and brief pauses in a drag count as one gesture.
const RELEASE_MS: u32 = 250;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const WM_TRAY: u32 = WM_APP + 1;
const WM_KEYBOARD_DONE: u32 = WM_APP + 2;

const TIMER_RELEASE: usize = 1;
const TIMER_TRAY_RETRY: usize = 2;

const ID_ENABLED: usize = 10;
const ID_FOCUS: usize = 11;
const ID_STARTUP: usize = 12;
const ID_EXIT: usize = 13;

/// dwExtraInfo marker Windows puts on mouse input it synthesizes from touch/pen.
const TOUCH_SIGNATURE_MASK: usize = 0xFFFF_FF00;
const TOUCH_SIGNATURE: usize = 0xFF51_5700;

const HID_PAGE_DIGITIZER: u16 = 0x0D;
const HID_USAGE_TOUCH_SCREEN: u16 = 0x04;
const HID_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_MOUSE: u16 = 0x02;

/// RI_MOUSE_{LEFT,RIGHT,MIDDLE,BUTTON_4,BUTTON_5}_DOWN
const ANY_BUTTON_DOWN: u16 = 0x0001 | 0x0004 | 0x0010 | 0x0040 | 0x0100;

const SETTINGS_KEY: &str = "Software\\TouchReturn";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "TouchReturn";

const FG_HISTORY: usize = 16;

// ---------------------------------------------------------------------------
// State (single UI thread, so plain Cells are enough)
// ---------------------------------------------------------------------------

struct State {
    hwnd: Cell<HWND>,
    enabled: Cell<bool>,
    focus_return: Cell<bool>,

    // Current touch gesture
    touching: Cell<bool>,
    session_home: Cell<Option<(i32, i32)>>,
    last_home: Cell<Option<(i32, i32)>>,

    // Fallback: only used if the mouse-history lookup ever fails on this PC
    fallback_tracking: Cell<bool>,
    tracked_pos: Cell<Option<(i32, i32)>>,
    mouse_raw_registered: Cell<bool>,

    // Keyboard focus return
    fg_hist: Cell<[(usize, u32); FG_HISTORY]>,
    fg_next: Cell<usize>,
    home_fg: Cell<HWND>,
    focus_pending: Cell<bool>,
    kb_hook: Cell<HHOOK>,

    // Tray
    taskbar_created: Cell<u32>,
    icon_on: Cell<HICON>,
    icon_off: Cell<HICON>,
    tray_added: Cell<bool>,

    // Stats shown in the menu
    touches: Cell<u32>,
    misses: Cell<u32>,
}

struct Global(State);
// SAFETY: every access happens on the single UI thread that owns the message loop.
unsafe impl Sync for Global {}

static G: Global = Global(State {
    hwnd: Cell::new(null_mut()),
    enabled: Cell::new(true),
    focus_return: Cell::new(false),
    touching: Cell::new(false),
    session_home: Cell::new(None),
    last_home: Cell::new(None),
    fallback_tracking: Cell::new(false),
    tracked_pos: Cell::new(None),
    mouse_raw_registered: Cell::new(false),
    fg_hist: Cell::new([(0, 0); FG_HISTORY]),
    fg_next: Cell::new(0),
    home_fg: Cell::new(null_mut()),
    focus_pending: Cell::new(false),
    kb_hook: Cell::new(null_mut()),
    taskbar_created: Cell::new(0),
    icon_on: Cell::new(null_mut()),
    icon_off: Cell::new(null_mut()),
    tray_added: Cell::new(false),
    touches: Cell::new(0),
    misses: Cell::new(0),
});

fn st() -> &'static State {
    &G.0
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// True if tick `a` happened strictly before tick `b` (wrap-safe).
fn before(a: u32, b: u32) -> bool {
    (b.wrapping_sub(a) as i32) > 0
}

/// GetMouseMovePointsEx returns 16-bit display coordinates.
fn fix16(v: i32) -> i32 {
    if v > 32767 {
        v - 65536
    } else {
        v
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    unsafe { run() }
}

unsafe fn run() {
    // One instance only.
    let mutex_name = wide("Local\\TouchReturn.SingleInstance");
    let _mutex = CreateMutexW(null(), 0, mutex_name.as_ptr());
    if GetLastError() == ERROR_ALREADY_EXISTS {
        return;
    }

    // Physical pixel coordinates everywhere, so mixed-DPI monitors line up.
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

    let s = st();
    load_settings();

    let hinst = GetModuleHandleW(null());
    let class = wide("TouchReturnHiddenWindow");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(wndproc);
    wc.hInstance = hinst;
    wc.lpszClassName = class.as_ptr();
    RegisterClassW(&wc);

    let title = wide("Touch Return");
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        hinst,
        null(),
    );
    if hwnd.is_null() {
        return;
    }
    s.hwnd.set(hwnd);

    let taskbar_msg = wide("TaskbarCreated");
    s.taskbar_created.set(RegisterWindowMessageW(taskbar_msg.as_ptr()));
    s.icon_on.set(make_icon(true));
    s.icon_off.set(make_icon(false));
    tray_add();

    if !register_touch_input(hwnd) {
        message_box("Touch Return couldn't register for touchscreen input, so it can't run.");
        tray_remove();
        return;
    }

    // Foreground-window history, used to know where "home" was before a touch.
    push_fg(GetForegroundWindow(), GetTickCount().wrapping_sub(1));
    SetWinEventHook(
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_FOREGROUND,
        null_mut(),
        Some(win_event_proc),
        0,
        0,
        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
    );

    let mut msg: MSG = zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    unhook_keyboard();
    tray_remove();
}

// ---------------------------------------------------------------------------
// Window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let s = st();
    match msg {
        WM_INPUT => {
            handle_raw_input(lparam);
            // DefWindowProc must see WM_INPUT so the system can free the data.
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        WM_TIMER => {
            match wparam {
                TIMER_RELEASE => end_touch_session(),
                TIMER_TRAY_RETRY => tray_add(),
                _ => {}
            }
            return 0;
        }
        WM_TRAY => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_menu();
            }
            return 0;
        }
        WM_KEYBOARD_DONE => {
            unhook_keyboard();
            update_mouse_raw();
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    if msg != 0 && msg == s.taskbar_created.get() {
        // Explorer restarted: the tray icon is gone, put it back.
        s.tray_added.set(false);
        tray_add();
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

// ---------------------------------------------------------------------------
// Raw input
// ---------------------------------------------------------------------------

unsafe fn register_touch_input(hwnd: HWND) -> bool {
    let rid = RAWINPUTDEVICE {
        usUsagePage: HID_PAGE_DIGITIZER,
        usUsage: HID_USAGE_TOUCH_SCREEN,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0
}

/// Raw mouse input is only registered while it's actually needed: while a
/// "send typing back" is pending (to cancel it on a real click), or in
/// fallback mode on systems where the mouse-history lookup doesn't work.
unsafe fn update_mouse_raw() {
    let s = st();
    let want = s.fallback_tracking.get() || s.focus_pending.get();
    if want == s.mouse_raw_registered.get() {
        return;
    }
    let rid = RAWINPUTDEVICE {
        usUsagePage: HID_PAGE_GENERIC,
        usUsage: HID_USAGE_MOUSE,
        dwFlags: if want { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
        hwndTarget: if want { s.hwnd.get() } else { null_mut() },
    };
    if RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 {
        s.mouse_raw_registered.set(want);
    }
}

unsafe fn handle_raw_input(lparam: LPARAM) {
    let handle = lparam as HRAWINPUT;
    let mut header: RAWINPUTHEADER = zeroed();
    let mut size = size_of::<RAWINPUTHEADER>() as u32;
    if GetRawInputData(
        handle,
        RID_HEADER,
        &mut header as *mut _ as *mut c_void,
        &mut size,
        size_of::<RAWINPUTHEADER>() as u32,
    ) == u32::MAX
    {
        return;
    }

    if header.dwType == RIM_TYPEHID {
        on_touch_report(GetMessageTime() as u32);
    } else if header.dwType == RIM_TYPEMOUSE {
        // hDevice is null for synthesized/injected input; only real mice count.
        if header.hDevice.is_null() {
            return;
        }
        let mut raw: RAWINPUT = zeroed();
        let mut size = size_of::<RAWINPUT>() as u32;
        if GetRawInputData(
            handle,
            RID_INPUT,
            &mut raw as *mut _ as *mut c_void,
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        ) == u32::MAX
        {
            return;
        }
        let flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags;
        on_real_mouse(flags & ANY_BUTTON_DOWN != 0);
    }
}

// ---------------------------------------------------------------------------
// Touch sessions
// ---------------------------------------------------------------------------

unsafe fn on_touch_report(time: u32) {
    let s = st();
    if !s.enabled.get() {
        return;
    }
    if !s.touching.get() {
        s.touching.set(true);
        s.session_home.set(find_home_pos(time));
        if !s.focus_pending.get() {
            s.home_fg.set(fg_before(time));
        }
    }
    // Every report pushes the release back; the gesture ends when reports stop.
    SetTimer(s.hwnd.get(), TIMER_RELEASE, RELEASE_MS, None);
}

unsafe fn end_touch_session() {
    let s = st();
    KillTimer(s.hwnd.get(), TIMER_RELEASE);
    if !s.touching.get() {
        return;
    }
    s.touching.set(false);

    match s.session_home.take() {
        Some((x, y)) => {
            SetCursorPos(x, y);
            s.last_home.set(Some((x, y)));
            s.tracked_pos.set(Some((x, y)));
            s.touches.set(s.touches.get().wrapping_add(1));
        }
        None => s.misses.set(s.misses.get().wrapping_add(1)),
    }

    if s.focus_return.get() {
        let home = s.home_fg.get();
        if !home.is_null() && GetForegroundWindow() != home {
            s.focus_pending.set(true);
            hook_keyboard();
            update_mouse_raw();
        }
    }
}

/// Where was the real mouse just before the touch that started at `time`?
unsafe fn find_home_pos(time: u32) -> Option<(i32, i32)> {
    let s = st();
    if s.fallback_tracking.get() {
        return s.tracked_pos.get();
    }

    let mut cur: POINT = zeroed();
    if GetCursorPos(&mut cur) == 0 {
        return s.last_home.get();
    }
    let mut query: MOUSEMOVEPOINT = zeroed();
    query.x = cur.x & 0xFFFF;
    query.y = cur.y & 0xFFFF;
    let mut buf: [MOUSEMOVEPOINT; 64] = zeroed();
    let n = GetMouseMovePointsEx(
        size_of::<MOUSEMOVEPOINT>() as u32,
        &query,
        buf.as_mut_ptr(),
        64,
        GMMP_USE_DISPLAY_POINTS,
    );
    if n < 0 {
        // History lookup doesn't work here: switch to lightweight tracking of
        // real mouse moves from now on. This one touch can't be undone.
        s.fallback_tracking.set(true);
        update_mouse_raw();
        return s.last_home.get();
    }

    // Newest first. Skip anything synthesized from touch or stamped at/after
    // the touch began; the first remaining point is where the mouse was.
    for p in &buf[..n as usize] {
        let from_touch = (p.dwExtraInfo & TOUCH_SIGNATURE_MASK) == TOUCH_SIGNATURE;
        if !from_touch && before(p.time, time) {
            return Some((fix16(p.x), fix16(p.y)));
        }
    }
    // Only touch movement in recent history: the mouse hasn't moved since the
    // last time we put it back.
    s.last_home.get()
}

unsafe fn on_real_mouse(button_down: bool) {
    let s = st();
    if s.touching.get() {
        return;
    }
    if s.fallback_tracking.get() {
        let mut p: POINT = zeroed();
        if GetCursorPos(&mut p) != 0 {
            s.tracked_pos.set(Some((p.x, p.y)));
        }
    }
    // A real click means you picked a window yourself: don't override it.
    if button_down && s.focus_pending.get() {
        s.focus_pending.set(false);
        unhook_keyboard();
        update_mouse_raw();
    }
}

// ---------------------------------------------------------------------------
// Keyboard focus return
// ---------------------------------------------------------------------------

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND && id_object == OBJID_WINDOW && !hwnd.is_null() {
        push_fg(hwnd, time);
    }
}

fn push_fg(hwnd: HWND, time: u32) {
    let s = st();
    let mut hist = s.fg_hist.get();
    let i = s.fg_next.get();
    hist[i % FG_HISTORY] = (hwnd as usize, time);
    s.fg_hist.set(hist);
    s.fg_next.set(i + 1);
}

/// The window that was in the foreground just before tick `time`.
fn fg_before(time: u32) -> HWND {
    let s = st();
    let hist = s.fg_hist.get();
    let n = s.fg_next.get();
    for k in 1..=FG_HISTORY.min(n) {
        let (w, t) = hist[(n - k) % FG_HISTORY];
        if before(t, time) {
            return w as HWND;
        }
    }
    null_mut()
}

unsafe fn hook_keyboard() {
    let s = st();
    if !s.kb_hook.get().is_null() {
        return;
    }
    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), GetModuleHandleW(null()), 0);
    s.kb_hook.set(hook);
}

unsafe fn unhook_keyboard() {
    let hook = st().kb_hook.replace(null_mut());
    if !hook.is_null() {
        UnhookWindowsHookEx(hook);
    }
}

fn is_media_key(vk: u32) -> bool {
    // Browser, volume, media and launch keys shouldn't move focus.
    (0xA6..=0xB7).contains(&vk)
}

unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let s = st();
    if code == HC_ACTION as i32 && s.focus_pending.get() {
        let k = &*(lparam as *const KBDLLHOOKSTRUCT);
        let key_down = wparam == WM_KEYDOWN as WPARAM || wparam == WM_SYSKEYDOWN as WPARAM;
        let injected = k.flags & LLKHF_INJECTED != 0; // e.g. the on-screen touch keyboard
        if key_down && !injected && !is_media_key(k.vkCode) {
            s.focus_pending.set(false);
            if !foreground_is_shell_ui() {
                return_focus();
            }
            // Can't unhook from inside the hook; do it right after.
            PostMessageW(s.hwnd.get(), WM_KEYBOARD_DONE, 0, 0);
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

/// If you tapped Start or Search on the touch monitor and start typing, that
/// typing is meant for it.
unsafe fn foreground_is_shell_ui() -> bool {
    let fg = GetForegroundWindow();
    if fg.is_null() {
        return false;
    }
    let mut buf = [0u16; 128];
    let len = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        class.as_str(),
        "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow" | "TopLevelWindowForOverflowXamlIsland"
    )
}

unsafe fn return_focus() {
    let target = st().home_fg.get();
    if target.is_null() || IsWindow(target) == 0 || IsIconic(target) != 0 {
        return;
    }
    let fg = GetForegroundWindow();
    if fg == target {
        return;
    }

    // An empty input event lets a background app hand focus over
    // (the same approach PowerToys uses).
    let mut input: INPUT = zeroed();
    input.r#type = INPUT_MOUSE;
    SendInput(1, &input, size_of::<INPUT>() as i32);
    if SetForegroundWindow(target) != 0 && GetForegroundWindow() == target {
        return;
    }

    // Fallback: briefly share input state with the current foreground thread.
    let fg_thread = GetWindowThreadProcessId(fg, null_mut());
    let me = GetCurrentThreadId();
    if fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, 1) != 0 {
        SetForegroundWindow(target);
        AttachThreadInput(me, fg_thread, 0);
    }
}

// ---------------------------------------------------------------------------
// Tray icon and menu
// ---------------------------------------------------------------------------

unsafe fn tray_base() -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = st().hwnd.get();
    nid.uID = 1;
    nid
}

fn set_tip(nid: &mut NOTIFYICONDATAW) {
    let text = if st().enabled.get() {
        "Touch Return"
    } else {
        "Touch Return (paused)"
    };
    let w: Vec<u16> = text.encode_utf16().collect();
    let n = w.len().min(nid.szTip.len() - 1);
    nid.szTip[..n].copy_from_slice(&w[..n]);
    nid.szTip[n] = 0;
}

fn current_icon() -> HICON {
    let s = st();
    if s.enabled.get() {
        s.icon_on.get()
    } else {
        s.icon_off.get()
    }
}

unsafe fn tray_add() {
    let s = st();
    if s.tray_added.get() {
        return;
    }
    let mut nid = tray_base();
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = current_icon();
    set_tip(&mut nid);
    if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
        s.tray_added.set(true);
        KillTimer(s.hwnd.get(), TIMER_TRAY_RETRY);
    } else {
        // Explorer may not be ready yet right after sign-in.
        SetTimer(s.hwnd.get(), TIMER_TRAY_RETRY, 3000, None);
    }
}

unsafe fn tray_update() {
    let mut nid = tray_base();
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = current_icon();
    set_tip(&mut nid);
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn tray_remove() {
    let nid = tray_base();
    Shell_NotifyIconW(NIM_DELETE, &nid);
    st().tray_added.set(false);
}

fn checked(on: bool) -> u32 {
    if on {
        MF_CHECKED
    } else {
        MF_UNCHECKED
    }
}

unsafe fn show_menu() {
    let s = st();
    let hwnd = s.hwnd.get();
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }

    let status = if !touchscreen_present() {
        "No touchscreen detected".to_string()
    } else if s.misses.get() > 0 {
        format!("Touches handled: {}  (missed: {})", s.touches.get(), s.misses.get())
    } else {
        format!("Touches handled: {}", s.touches.get())
    };
    let status_w = wide(&status);
    let enabled_w = wide("Enabled");
    let focus_w = wide("Send typing back to my previous window");
    let startup_w = wide("Start with Windows");
    let exit_w = wide("Exit");

    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, status_w.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING | checked(s.enabled.get()), ID_ENABLED, enabled_w.as_ptr());
    AppendMenuW(menu, MF_STRING | checked(s.focus_return.get()), ID_FOCUS, focus_w.as_ptr());
    AppendMenuW(menu, MF_STRING | checked(startup_enabled()), ID_STARTUP, startup_w.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, ID_EXIT, exit_w.as_ptr());

    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    match cmd as usize {
        ID_ENABLED => {
            s.enabled.set(!s.enabled.get());
            if !s.enabled.get() {
                KillTimer(hwnd, TIMER_RELEASE);
                s.touching.set(false);
                s.session_home.set(None);
                cancel_focus_pending();
            }
            save_settings();
            tray_update();
        }
        ID_FOCUS => {
            s.focus_return.set(!s.focus_return.get());
            if !s.focus_return.get() {
                cancel_focus_pending();
            }
            save_settings();
        }
        ID_STARTUP => set_startup(!startup_enabled()),
        ID_EXIT => {
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe fn cancel_focus_pending() {
    st().focus_pending.set(false);
    unhook_keyboard();
    update_mouse_raw();
}

unsafe fn touchscreen_present() -> bool {
    let entry = size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut count = 0u32;
    if GetRawInputDeviceList(null_mut(), &mut count, entry) == u32::MAX || count == 0 {
        return false;
    }
    let mut list: Vec<RAWINPUTDEVICELIST> = vec![zeroed(); count as usize];
    let got = GetRawInputDeviceList(list.as_mut_ptr(), &mut count, entry);
    if got == u32::MAX {
        return false;
    }
    for dev in &list[..got as usize] {
        if dev.dwType != RIM_TYPEHID {
            continue;
        }
        let mut info: RID_DEVICE_INFO = zeroed();
        info.cbSize = size_of::<RID_DEVICE_INFO>() as u32;
        let mut size = info.cbSize;
        if GetRawInputDeviceInfoW(dev.hDevice, RIDI_DEVICEINFO, &mut info as *mut _ as *mut c_void, &mut size)
            == u32::MAX
        {
            continue;
        }
        let hid = info.Anonymous.hid;
        if hid.usUsagePage == HID_PAGE_DIGITIZER && hid.usUsage == HID_USAGE_TOUCH_SCREEN {
            return true;
        }
    }
    false
}

/// A small round "touch point" icon, drawn at runtime so there are no
/// resource files to build.
unsafe fn make_icon(on: bool) -> HICON {
    const N: i32 = 32;
    let mut bmi: BITMAPINFO = zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = N;
    bmi.bmiHeader.biHeight = -N; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut c_void = null_mut();
    let color = CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if color.is_null() || bits.is_null() {
        return LoadIconW(null_mut(), IDI_APPLICATION);
    }
    let px = std::slice::from_raw_parts_mut(bits as *mut u32, (N * N) as usize);
    let (r, g, b) = if on { (59.0, 130.0, 246.0) } else { (140.0, 140.0, 140.0) };
    let c = N as f32 / 2.0;
    for y in 0..N {
        for x in 0..N {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let disc = (14.5 - d).clamp(0.0, 1.0); // outer filled circle
            let ring = ((10.0 - d).clamp(0.0, 1.0)) * ((d - 7.5).clamp(0.0, 1.0)); // white ring
            let dot = (4.5 - d).clamp(0.0, 1.0); // white center dot
            let white = (ring + dot).min(1.0);
            let rr = r * (1.0 - white) + 255.0 * white;
            let gg = g * (1.0 - white) + 255.0 * white;
            let bb = b * (1.0 - white) + 255.0 * white;
            let a = (disc * 255.0) as u32;
            px[(y * N + x) as usize] = (a << 24) | ((rr as u32) << 16) | ((gg as u32) << 8) | (bb as u32);
        }
    }

    let mask_bits = [0u8; (N * N / 8) as usize];
    let mask = CreateBitmap(N, N, 1, 1, mask_bits.as_ptr() as *const c_void);
    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = CreateIconIndirect(&info);
    DeleteObject(color);
    DeleteObject(mask);
    if icon.is_null() {
        LoadIconW(null_mut(), IDI_APPLICATION)
    } else {
        icon
    }
}

unsafe fn message_box(text: &str) {
    let t = wide(text);
    let c = wide("Touch Return");
    MessageBoxW(null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONWARNING);
}

// ---------------------------------------------------------------------------
// Settings (HKCU\Software\TouchReturn) and startup (HKCU Run key)
// ---------------------------------------------------------------------------

unsafe fn reg_get_dword(subkey: &str, name: &str) -> Option<u32> {
    let sk = wide(subkey);
    let nm = wide(name);
    let mut value = 0u32;
    let mut size = 4u32;
    let r = RegGetValueW(
        HKEY_CURRENT_USER,
        sk.as_ptr(),
        nm.as_ptr(),
        RRF_RT_REG_DWORD,
        null_mut(),
        &mut value as *mut _ as *mut c_void,
        &mut size,
    );
    (r == ERROR_SUCCESS).then_some(value)
}

unsafe fn reg_set(subkey: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) {
    let sk = wide(subkey);
    let nm = wide(name);
    let mut key: HKEY = null_mut();
    if RegCreateKeyExW(
        HKEY_CURRENT_USER,
        sk.as_ptr(),
        0,
        null(),
        REG_OPTION_NON_VOLATILE,
        KEY_SET_VALUE,
        null(),
        &mut key,
        null_mut(),
    ) != ERROR_SUCCESS
    {
        return;
    }
    RegSetValueExW(key, nm.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32);
    RegCloseKey(key);
}

unsafe fn load_settings() {
    let s = st();
    let stored_enabled = reg_get_dword(SETTINGS_KEY, "Enabled");
    let first_run = stored_enabled.is_none();
    s.enabled.set(stored_enabled.unwrap_or(1) != 0);
    s.focus_return.set(reg_get_dword(SETTINGS_KEY, "ReturnFocus").unwrap_or(0) != 0);

    if first_run {
        save_settings();
        set_startup(true);
    } else if startup_enabled() {
        set_startup(true); // refresh the path in case the exe was moved
    }
}

unsafe fn save_settings() {
    let s = st();
    reg_set(SETTINGS_KEY, "Enabled", REG_DWORD, &(s.enabled.get() as u32).to_le_bytes());
    reg_set(SETTINGS_KEY, "ReturnFocus", REG_DWORD, &(s.focus_return.get() as u32).to_le_bytes());
}

unsafe fn startup_enabled() -> bool {
    let sk = wide(RUN_KEY);
    let nm = wide(RUN_VALUE);
    let mut size = 0u32;
    RegGetValueW(
        HKEY_CURRENT_USER,
        sk.as_ptr(),
        nm.as_ptr(),
        RRF_RT_REG_SZ,
        null_mut(),
        null_mut(),
        &mut size,
    ) == ERROR_SUCCESS
}

unsafe fn set_startup(on: bool) {
    if on {
        let mut buf = vec![0u16; 32768];
        let len = GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) as usize;
        if len == 0 {
            return;
        }
        let path = String::from_utf16_lossy(&buf[..len]);
        let cmd = wide(&format!("\"{}\"", path));
        let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
        reg_set(RUN_KEY, RUN_VALUE, REG_SZ, bytes);
    } else {
        let sk = wide(RUN_KEY);
        let nm = wide(RUN_VALUE);
        RegDeleteKeyValueW(HKEY_CURRENT_USER, sk.as_ptr(), nm.as_ptr());
    }
}
