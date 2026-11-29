// True hardware "screen off, keep running" for Modern Standby (S0 low power idle) machines.
//
// Why not SC_MONITORPOWER?
// On this laptop SC_MONITORPOWER (and explicit screen-off requests) pushes Modern Standby directly
// into SleepEntered=true + DRIPS/DAM within <0.5 s, suspending desktop apps and cutting network.
//
// How true screen-off works here (verified via Kernel-Power 507 XML on Win11 26H2):
// Letting Windows' own VIDEOIDLE display-off timeout expire while holding ES_SYSTEM_REQUIRED only
// (no ES_DISPLAY_REQUIRED) enters Modern Standby's ScreenOff sub-state with SleepEntered=false,
// Drips=0, NonResiliency=100% — hardware eDP backlight powers completely off (DPMS, saving ~4 W on
// dGPU), while Tailscale, CLIProxy, agents and all Win32 processes keep running at full speed.
//
// State machine (owned solely by the dedicated `openrevo-screen` thread):
// 1. WaitingTrueOff: show black overlay + backlight 0 immediately, hide OpenRevo panel, switch to
//    Office mode, persist original backlight + VIDEOIDLE into the crash marker, hold
//    ES_SYSTEM_REQUIRED only, and temporarily set VIDEOIDLE to 5 s.
// 2. TrueOff: Windows delivers GUID_CONSOLE_DISPLAY_STATE=0 (panel physically powered off).
//    Moving the mouse or pressing any key wakes the panel (GUID_CONSOLE_DISPLAY_STATE=1) and
//    restores VIDEOIDLE, backlight, overlay, and performance mode.
// 3. FallbackOverlay: if another app holds ES_DISPLAY_REQUIRED (e.g. video playback) and the panel
//    does not power off within 18 s, restore VIDEOIDLE immediately, switch to
//    ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED, drop panel to 60 Hz, and stay on black overlay.
//
// Wake: mouse/keyboard wake (in TrueOff), key press (hook + GetAsyncKeyState poll), session lock,
// standby, `turn_on_screen` / `orv screen on`, or app exit.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::{w, GUID};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HLOCAL, HWND, LPARAM, LRESULT, LocalFree, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification, HPOWERNOTIFY, POWERBROADCAST_SETTING,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics,
    KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowPos, ShowWindow, TranslateMessage, HCURSOR, HWND_TOPMOST,
    MA_NOACTIVATEANDEAT, MSG, PM_NOREMOVE, PM_REMOVE, REGISTER_NOTIFICATION_FLAGS,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_SHOWWINDOW,
    SW_SHOW, WM_APP, WM_DISPLAYCHANGE, WM_KEYDOWN, WM_MOUSEACTIVATE, WM_POWERBROADCAST,
    WM_SETCURSOR, WM_SYSKEYDOWN, WM_TIMER, WM_USER, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// Keys are ignored this long after blanking, so the Enter/click that triggered it can't undo it.
const KEY_GRACE_MS: u64 = 800;
const BLANK_HZ: u32 = 60;
const BLANK_MODE: u8 = 1; // Office
/// Short temporary VIDEOIDLE timeout (seconds) used to let Windows DPMS power off the panel.
const TRUE_OFF_TIMEOUT_SECS: u32 = 5;
/// If the panel has not turned off after this long (e.g. another app blocks display off), fall back.
const TRUE_OFF_FALLBACK_MS: u32 = 18_000;

const KEY_POLL_TIMER: usize = 1;
const TRUE_OFF_FALLBACK_TIMER: usize = 2;
const WTS_SESSION_LOCK: usize = 0x7;
const PBT_POWERSETTINGCHANGE: u32 = 0x8013;

// Windows Power GUIDs
const GUID_VIDEO_SUBGROUP: GUID = GUID::from_u128(0x7516b95f_f776_4464_8c53_06167f40cc99);
const GUID_VIDEO_POWERDOWN_TIMEOUT: GUID = GUID::from_u128(0x3c0bc021_c8a8_4e07_a973_6b14cbcb2b7e);
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

const MSG_BLANK: u32 = WM_APP + 1;
const MSG_UNBLANK: u32 = WM_APP + 2;
/// Reasons travel as the message's WPARAM.
const REASONS: [&str; 7] = [
    "command",
    "key press",
    "key press (polled)",
    "session lock",
    "standby",
    "exit",
    "display wake",
];
const REASON_COMMAND: usize = 0;
const REASON_KEY: usize = 1;
const REASON_POLL: usize = 2;
const REASON_LOCK: usize = 3;
const REASON_EXIT: usize = 5;
const REASON_DISPLAY_WAKE: usize = 6;

/// Backlight levels as the display driver stores them: (on AC, on battery).
type Brightness = (u8, u8);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct SavedVideoIdle {
    scheme: GUID,
    ac: u32,
    dc: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ScreenPhase {
    WaitingTrueOff,
    TrueOff,
    FallbackOverlay,
}

impl Default for ScreenPhase {
    fn default() -> Self {
        ScreenPhase::FallbackOverlay
    }
}

/// Owned by the screen thread only.
#[derive(Default)]
struct Blank {
    hwnd: isize,
    power_notify: isize,
    phase: ScreenPhase,
    saved_brightness: Option<Brightness>,
    saved_video_idle: Option<SavedVideoIdle>,
    changed_refresh: bool,
    saved_mode: Option<u8>,
}

#[derive(Default, Debug)]
struct MarkerState {
    brightness: Option<Brightness>,
    video_idle: Option<SavedVideoIdle>,
}

thread_local! {
    static CURRENT: RefCell<Option<Blank>> = const { RefCell::new(None) };
}

/// Read by the keyboard hook and the rest of the app; written only by the screen thread.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static BLANKED_AT_TICK: AtomicU64 = AtomicU64::new(0);
static UNBLANKED_AT_TICK: AtomicU64 = AtomicU64::new(0);
static THREAD_ID: OnceLock<u32> = OnceLock::new();
/// Incremented by the screen thread after every restore (lets exit wait for it).
static RESTORES: AtomicU32 = AtomicU32::new(0);

fn tick_ms() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// True while the screen is blanked and for two seconds after a restore began. The chassis mode key
/// pressed to wake the screen also arrives as an ACPI event a few milliseconds later; it must only
/// wake, not switch the mode (it used to cycle on from the blank's Office mode and overwrite the
/// remembered mode for this power source).
pub fn swallows_mode_key() -> bool {
    if is_active() {
        return true;
    }
    let unblanked = UNBLANKED_AT_TICK.load(Ordering::SeqCst);
    unblanked != 0 && tick_ms().saturating_sub(unblanked) < 2000
}

// ---- GUID + marker persistence ----------------------------------------------------------------

fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn parse_guid(s: &str) -> Option<GUID> {
    let hex: String = s.trim().chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok().map(GUID::from_u128)
}

fn marker_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
        .join(r"OpenRevo\screen_blank.marker")
}

fn format_marker(brightness: Option<Brightness>, video_idle: Option<SavedVideoIdle>) -> String {
    let mut parts = vec!["v2".to_string()];
    if let Some((ac, dc)) = brightness {
        parts.push(format!("bl={},{}", ac, dc));
    }
    if let Some(vi) = video_idle {
        parts.push(format!("vi={},{},{}", format_guid(&vi.scheme), vi.ac, vi.dc));
    }
    parts.join(";")
}

fn parse_marker(text: &str) -> MarkerState {
    let trimmed = text.trim();
    let mut state = MarkerState::default();
    if trimmed.starts_with("v2") {
        for part in trimmed.split(';').skip(1) {
            if let Some(rest) = part.strip_prefix("bl=") {
                let mut it = rest.split(',').map(|v| v.trim().parse::<u8>());
                state.brightness = match (it.next(), it.next()) {
                    (Some(Ok(ac)), Some(Ok(dc))) => Some((ac, dc)),
                    (Some(Ok(both)), None) => Some((both, both)),
                    _ => None,
                };
            } else if let Some(rest) = part.strip_prefix("vi=") {
                let fields: Vec<&str> = rest.split(',').collect();
                if fields.len() == 3 {
                    if let (Some(scheme), Ok(ac), Ok(dc)) = (
                        parse_guid(fields[0]),
                        fields[1].trim().parse::<u32>(),
                        fields[2].trim().parse::<u32>(),
                    ) {
                        state.video_idle = Some(SavedVideoIdle { scheme, ac, dc });
                    }
                }
            }
        }
        return state;
    }
    // Legacy format: "ac,dc" or "level"
    let mut it = trimmed.split(',').map(|v| v.trim().parse::<u8>());
    state.brightness = match (it.next(), it.next()) {
        (Some(Ok(ac)), Some(Ok(dc))) => Some((ac, dc)),
        (Some(Ok(both)), None) => Some((both, both)),
        _ => None,
    };
    state
}

fn write_marker(brightness: Option<Brightness>, video_idle: Option<SavedVideoIdle>) {
    if brightness.is_none() && video_idle.is_none() {
        let _ = std::fs::remove_file(marker_path());
        return;
    }
    let content = format_marker(brightness, video_idle);
    if let Err(e) = std::fs::write(marker_path(), content) {
        crate::log_warn!("SCREEN", "Could not write the blank marker: {}", e);
    }
}

// ---- Windows VIDEOIDLE power scheme helpers ---------------------------------------------------

fn get_active_power_scheme() -> Option<GUID> {
    unsafe {
        let mut ptr: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut ptr) != ERROR_SUCCESS || ptr.is_null() {
            return None;
        }
        let scheme = *ptr;
        let _ = LocalFree(HLOCAL(ptr as _));
        Some(scheme)
    }
}

fn read_video_idle() -> Option<SavedVideoIdle> {
    let scheme = get_active_power_scheme()?;
    unsafe {
        let mut ac: u32 = 0;
        let mut dc: u32 = 0;
        let r_ac = PowerReadACValueIndex(
            None,
            Some(&scheme),
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            &mut ac,
        );
        let r_dc = PowerReadDCValueIndex(
            None,
            Some(&scheme),
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            &mut dc,
        );
        if r_ac == ERROR_SUCCESS && r_dc == ERROR_SUCCESS.0 {
            Some(SavedVideoIdle { scheme, ac, dc })
        } else {
            None
        }
    }
}

fn write_video_idle(scheme: &GUID, ac: u32, dc: u32, reactivate_if_current: bool) -> bool {
    unsafe {
        let r_ac = PowerWriteACValueIndex(
            None,
            scheme,
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            ac,
        );
        let r_dc = PowerWriteDCValueIndex(
            None,
            scheme,
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            dc,
        );
        if r_ac != ERROR_SUCCESS || r_dc != ERROR_SUCCESS.0 {
            return false;
        }
        if reactivate_if_current {
            if let Some(cur) = get_active_power_scheme() {
                if cur == *scheme {
                    return PowerSetActiveScheme(None, Some(scheme)) == ERROR_SUCCESS;
                }
            }
            true
        } else {
            PowerSetActiveScheme(None, Some(scheme)) == ERROR_SUCCESS
        }
    }
}

fn restore_video_idle(vi: SavedVideoIdle) -> bool {
    for _ in 0..3 {
        if write_video_idle(&vi.scheme, vi.ac, vi.dc, true) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Nudge Windows input subsystem with a zero-pixel mouse move so a physically powered-off panel
/// lights back up even when awakened programmatically (`orv screen on`) or by a swallowed key.
fn poke_display_wake() {
    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// Set both backlight levels (falls back to the single-level call) and confirm by reading back.
fn set_backlight(level: Brightness) -> bool {
    for _ in 0..4 {
        let set = crate::system::display::set_brightness_levels(level.0, level.1).is_ok()
            || crate::system::display::set_brightness(level.0.max(level.1)).is_ok();
        if set {
            for _ in 0..3 {
                if let Ok(cur) = crate::system::display::get_brightness_levels() {
                    // Drivers that ignore the AC/DC split report one value for both.
                    if cur == level || (cur.0 == cur.1 && cur.0 == level.0.max(level.1)) {
                        return true;
                    }
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    false
}

/// Startup: if the previous process died while blanked, put VIDEOIDLE, backlight, and display mode back.
pub fn recover_after_crash() {
    let path = marker_path();
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let state = parse_marker(&text);
    let vi_ok = state.video_idle.map_or(true, restore_video_idle);
    let _ = crate::system::display::reset_display_mode_to_registry();
    let bl_ok = state.brightness.map_or(true, set_backlight);
    crate::log_warn!(
        "SCREEN",
        "Previous run ended while screen-off was active; restored video_idle={:?} (ok={}), backlight={:?} (ok={})",
        state.video_idle.map(|v| (v.ac, v.dc)),
        vi_ok,
        state.brightness,
        bl_ok
    );
    if vi_ok && bl_ok {
        let _ = std::fs::remove_file(path);
    }
}

// ---- requests from other threads (never block) -------------------------------------------------

fn post(msg: u32, reason: usize) -> bool {
    let tid = *THREAD_ID.get_or_init(start_thread);
    tid != 0 && unsafe { PostThreadMessageW(tid, msg, WPARAM(reason), LPARAM(0)) }.is_ok()
}

/// Turn off the screen without entering sleep. Returns as soon as the request is queued.
pub fn blank() -> Result<(), String> {
    if post(MSG_BLANK, 0) {
        Ok(())
    } else {
        Err("screen-blank thread is not available".into())
    }
}

pub fn unblank(reason: &str) {
    let r = REASONS.iter().position(|x| *x == reason).unwrap_or(REASON_COMMAND);
    post(MSG_UNBLANK, r);
}

/// App exit (main thread): ask the screen thread to restore and wait briefly. If it can't finish in
/// time (it may be inside a display-mode broadcast that needs this very thread), restore VIDEOIDLE
/// and backlight directly from the marker; the next start resets refresh rate and mode.
pub fn unblank_on_exit() {
    if !is_active() {
        return;
    }
    let before = RESTORES.load(Ordering::SeqCst);
    post(MSG_UNBLANK, REASON_EXIT);
    for _ in 0..30 {
        if RESTORES.load(Ordering::SeqCst) != before {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Ok(text) = std::fs::read_to_string(marker_path()) {
        let state = parse_marker(&text);
        if let Some(vi) = state.video_idle {
            let _ = restore_video_idle(vi);
        }
        if let Some(level) = state.brightness {
            let _ = set_backlight(level);
        }
    }
    crate::log_warn!(
        "SCREEN",
        "Exit before screen restore finished; VIDEOIDLE and backlight restored directly (marker kept)"
    );
}

/// Called by the low-level keyboard hook for every key-down. Returns true if the key should be
/// swallowed (it never reaches the app underneath). Never blocks.
pub fn on_key_down() -> bool {
    if !is_active() {
        return false;
    }
    if grace_over() {
        post(MSG_UNBLANK, REASON_KEY);
    }
    true
}

fn grace_over() -> bool {
    tick_ms().saturating_sub(BLANKED_AT_TICK.load(Ordering::SeqCst)) >= KEY_GRACE_MS
}

// ---- the screen thread ----------------------------------------------------------------------------

fn start_thread() -> u32 {
    let (tx, rx) = std::sync::mpsc::channel::<u32>();
    let spawned = std::thread::Builder::new().name("openrevo-screen".into()).spawn(move || unsafe {
        // Create this thread's message queue before announcing the id, so no posted request is lost.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = tx.send(GetCurrentThreadId());
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0).0;
            if r == 0 || r == -1 {
                break;
            }
            match msg.message {
                MSG_BLANK | MSG_UNBLANK => {
                    // Coalesce a burst of requests (e.g. repeated toggles): only the last one counts.
                    let mut last = msg;
                    let mut next = MSG::default();
                    while PeekMessageW(&mut next, None, MSG_BLANK, MSG_UNBLANK, PM_REMOVE).as_bool() {
                        last = next;
                    }
                    if last.message == MSG_BLANK {
                        do_blank();
                    } else {
                        do_unblank(REASONS.get(last.wParam.0).copied().unwrap_or("command"));
                    }
                }
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    });
    if spawned.is_err() {
        crate::log_error!("SCREEN", "Could not start the screen-blank thread");
        return 0;
    }
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            SetCursor(HCURSOR::default()); // hide the cursor over the overlay
            LRESULT(1)
        }
        // Clicks land on the overlay and are discarded without activating anything.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATEANDEAT as isize),
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if grace_over() {
                do_unblank(REASONS[REASON_KEY]);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if (wparam.0 as u32) == PBT_POWERSETTINGCHANGE && lparam.0 != 0 {
                let setting = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 4 {
                    let val = *(setting.Data.as_ptr() as *const u32);
                    handle_display_state_change(hwnd, val);
                }
            }
            LRESULT(1)
        }
        // Independent of the hook: Windows silently removes a low-level hook that ever times out, and
        // a key swallowed by a live hook never reaches the async key state.
        WM_TIMER if wparam.0 == KEY_POLL_TIMER => {
            if grace_over() && any_key_down() {
                do_unblank(REASONS[REASON_POLL]);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TRUE_OFF_FALLBACK_TIMER => {
            transition_to_fallback("panel did not power off within timeout (another app may hold ES_DISPLAY_REQUIRED)");
            LRESULT(0)
        }
        // The lock screen is a separate desktop the hook cannot see; never leave the user at 0 % or short VIDEOIDLE.
        WM_WTSSESSION_CHANGE if wparam.0 == WTS_SESSION_LOCK => {
            do_unblank(REASONS[REASON_LOCK]);
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            let (x, y, cx, cy) = virtual_screen();
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, cx, cy, SWP_SHOWWINDOW);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn handle_display_state_change(hwnd: HWND, val: u32) {
    let mut should_unblank = false;
    CURRENT.with(|c| {
        if let Some(b) = c.borrow_mut().as_mut() {
            match (b.phase, val) {
                (ScreenPhase::WaitingTrueOff, 0) => {
                    b.phase = ScreenPhase::TrueOff;
                    unsafe {
                        let _ = KillTimer(hwnd, TRUE_OFF_FALLBACK_TIMER);
                    }
                    crate::log_info!(
                        "SCREEN",
                        "Hardware display powered OFF (GUID_CONSOLE_DISPLAY_STATE=0); system stays active (no sleep). Move mouse or press any key to wake."
                    );
                }
                (ScreenPhase::TrueOff, 1) => {
                    should_unblank = true;
                }
                _ => {}
            }
        }
    });
    if should_unblank {
        do_unblank(REASONS[REASON_DISPLAY_WAKE]);
    }
}

fn transition_to_fallback(reason: &str) {
    let (hwnd_raw, vi_to_restore, saved_bl) = CURRENT.with(|c| {
        let mut borrow = c.borrow_mut();
        let Some(b) = borrow.as_mut() else {
            return (0isize, None, None);
        };
        if b.phase != ScreenPhase::WaitingTrueOff {
            return (0isize, None, None);
        }
        b.phase = ScreenPhase::FallbackOverlay;
        (b.hwnd, b.saved_video_idle.take(), b.saved_brightness)
    });
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let _ = KillTimer(HWND(hwnd_raw as _), TRUE_OFF_FALLBACK_TIMER);
    }
    if let Some(vi) = vi_to_restore {
        let ok = restore_video_idle(vi);
        crate::log_info!(
            "SCREEN",
            "Fallback triggered ({}); restored VIDEOIDLE AC={}s DC={}s (ok={})",
            reason,
            vi.ac,
            vi.dc,
            ok
        );
    } else {
        crate::log_info!("SCREEN", "Fallback triggered ({})", reason);
    }
    // Update marker to remove VIDEOIDLE now that it has been restored.
    write_marker(saved_bl, None);

    // Switch watcher lock to keep display awake (classic black overlay mode).
    crate::system::switches::set_screen_off_mode(crate::system::switches::SCREEN_OFF_LOCK_KEEP_DISPLAY);

    // Drop panel to 60 Hz to save power while on fallback black overlay.
    let hz = crate::system::display::get_registry_refresh_rate();
    if hz != BLANK_HZ {
        match crate::system::display::set_refresh_rate_temporary(BLANK_HZ) {
            Ok(()) => {
                CURRENT.with(|c| {
                    if let Some(b) = c.borrow_mut().as_mut() {
                        b.changed_refresh = true;
                    }
                });
                crate::log_info!("SCREEN", "Fallback black overlay active: refresh {} Hz -> {} Hz", hz, BLANK_HZ);
            }
            Err(e) => crate::log_warn!("SCREEN", "Fallback could not switch to {} Hz: {}", BLANK_HZ, e),
        }
    }
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn any_key_down() -> bool {
    // 0x08..=0xFE covers every keyboard VK; 0x01..0x06 are mouse buttons and are skipped on purpose.
    (0x08..=0xFEi32).any(|vk| unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 })
}

fn do_blank() {
    if CURRENT.with(|c| c.borrow().is_some()) {
        return;
    }
    unsafe {
        static REGISTERED: AtomicBool = AtomicBool::new(false);
        if !REGISTERED.load(Ordering::SeqCst) {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_proc),
                lpszClassName: w!("OpenRevoScreenBlank"),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            REGISTERED.store(RegisterClassW(&wc) != 0, Ordering::SeqCst);
        }
        let (x, y, cx, cy) = virtual_screen();
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("OpenRevoScreenBlank"),
            w!("OpenRevo screen off"),
            WS_POPUP,
            x,
            y,
            cx,
            cy,
            None,
            None,
            None,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                crate::log_error!("SCREEN", "Black overlay could not be created: {}", e);
                return;
            }
        };
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, cx, cy, SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(hwnd);
        if SetTimer(hwnd, KEY_POLL_TIMER, 250, None) == 0 {
            crate::log_warn!("SCREEN", "Key poll timer could not be started; wake relies on the keyboard hook");
        }
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);

        let power_notify = match RegisterPowerSettingNotification(
            HANDLE(hwnd.0 as _),
            &GUID_CONSOLE_DISPLAY_STATE,
            REGISTER_NOTIFICATION_FLAGS(0),
        ) {
            Ok(h) => h.0 as isize,
            Err(e) => {
                crate::log_warn!("SCREEN", "Could not register GUID_CONSOLE_DISPLAY_STATE notification: {}", e);
                0
            }
        };

        let saved_brightness = match crate::system::display::get_brightness_levels() {
            Ok(level) => Some(level),
            Err(e) => {
                crate::log_warn!("SCREEN", "Could not read brightness ({}); overlay only", e);
                None
            }
        };

        let saved_video_idle = if power_notify != 0 { read_video_idle() } else { None };
        let try_true_off = saved_video_idle.is_some();

        // Persist marker BEFORE changing VIDEOIDLE or backlight so crash recovery always restores both.
        write_marker(saved_brightness, saved_video_idle);

        if saved_brightness.is_some() {
            let _ = crate::system::display::set_brightness_levels(0, 0)
                .or_else(|_| crate::system::display::set_brightness(0));
        }

        let b = Blank {
            hwnd: hwnd.0 as isize,
            power_notify,
            phase: if try_true_off {
                ScreenPhase::WaitingTrueOff
            } else {
                ScreenPhase::FallbackOverlay
            },
            saved_brightness,
            saved_video_idle,
            changed_refresh: false,
            saved_mode: Some(crate::system::mode::effective()),
        };

        BLANKED_AT_TICK.store(tick_ms(), Ordering::SeqCst);
        ACTIVE.store(true, Ordering::SeqCst);

        // Tuck the main panel back into the tray if it was open (e.g. blanked via the UI button),
        // so panel=1 does not stay stuck behind the black overlay keeping telemetry active.
        if let Some(app) = crate::system::mode::app_handle() {
            let app_clone = app.clone();
            let _ = app.run_on_main_thread(move || {
                use tauri::Manager;
                if let Some(w) = app_clone.get_webview_window("main") {
                    if w.is_visible().unwrap_or(false) {
                        let _ = w.hide();
                    }
                }
                crate::system::telemetry::set_main_window_visible(false);
            });
        }

        crate::system::mode::begin_override(crate::system::mode::Override::ScreenBlank, BLANK_MODE);

        let saved_mode = b.saved_mode;
        CURRENT.with(|c| *c.borrow_mut() = Some(b));

        if let Some(vi) = saved_video_idle {
            // Release ES_DISPLAY_REQUIRED and keep ES_SYSTEM_REQUIRED so VIDEOIDLE can power off panel.
            crate::system::switches::set_screen_off_mode(
                crate::system::switches::SCREEN_OFF_LOCK_SYSTEM_ONLY,
            );
            let _ = SetTimer(hwnd, TRUE_OFF_FALLBACK_TIMER, TRUE_OFF_FALLBACK_MS, None);
            if write_video_idle(&vi.scheme, TRUE_OFF_TIMEOUT_SECS, TRUE_OFF_TIMEOUT_SECS, false) {
                crate::log_info!(
                    "SCREEN",
                    "True screen-off armed: overlay {}x{}, backlight {:?} -> 0, VIDEOIDLE AC={}s/DC={}s -> {}s, mode {:?} -> {}; waiting up to {}s for DPMS off.",
                    cx,
                    cy,
                    saved_brightness,
                    vi.ac,
                    vi.dc,
                    TRUE_OFF_TIMEOUT_SECS,
                    saved_mode,
                    BLANK_MODE,
                    TRUE_OFF_FALLBACK_MS / 1000
                );
            } else {
                transition_to_fallback("PowerWrite/PowerSetActiveScheme failed for VIDEOIDLE");
            }
        } else {
            // Could not read VIDEOIDLE or register display-state notification; use classic overlay directly.
            crate::system::switches::set_screen_off_mode(
                crate::system::switches::SCREEN_OFF_LOCK_KEEP_DISPLAY,
            );
            let hz = crate::system::display::get_registry_refresh_rate();
            if hz != BLANK_HZ && crate::system::display::set_refresh_rate_temporary(BLANK_HZ).is_ok() {
                CURRENT.with(|c| {
                    if let Some(cur) = c.borrow_mut().as_mut() {
                        cur.changed_refresh = true;
                    }
                });
            }
            crate::log_info!(
                "SCREEN",
                "Screen blanked (overlay fallback): {}x{}, backlight {:?} -> 0, mode {:?} -> {}; system stays awake.",
                cx,
                cy,
                saved_brightness,
                saved_mode,
                BLANK_MODE
            );
        }
    }
}

fn do_unblank(reason: &str) {
    let Some(b) = CURRENT.with(|c| c.borrow_mut().take()) else { return };
    UNBLANKED_AT_TICK.store(tick_ms(), Ordering::SeqCst);
    ACTIVE.store(false, Ordering::SeqCst);

    // 1. Restore VIDEOIDLE immediately so the system does not turn the panel off again in 5 s.
    let video_idle_ok = b.saved_video_idle.map_or(true, restore_video_idle);

    // 2. If awakened programmatically or by a swallowed key while panel was physically off, wake DPMS.
    // Never nudge the display on standby/exit so we don't wake a sleeping/shutting-down machine.
    if b.phase == ScreenPhase::TrueOff
        && reason != REASONS[REASON_DISPLAY_WAKE]
        && reason != "standby"
        && reason != REASONS[REASON_EXIT]
    {
        poke_display_wake();
    }

    // 3. Refresh rate first, still behind the black overlay, so mode-switch flicker is hidden.
    if b.changed_refresh {
        if let Err(e) = crate::system::display::reset_display_mode_to_registry() {
            crate::log_warn!("SCREEN", "Could not restore the display mode: {}", e);
        }
    }

    let brightness_ok = b.saved_brightness.map_or(true, set_backlight);

    unsafe {
        let hwnd = HWND(b.hwnd as _);
        let _ = KillTimer(hwnd, KEY_POLL_TIMER);
        let _ = KillTimer(hwnd, TRUE_OFF_FALLBACK_TIMER);
        if b.power_notify != 0 {
            let _ = UnregisterPowerSettingNotification(HPOWERNOTIFY(b.power_notify as _));
        }
        let _ = WTSUnRegisterSessionNotification(hwnd);
        let _ = DestroyWindow(hwnd);
    }

    crate::system::switches::set_screen_off_mode(crate::system::switches::SCREEN_OFF_LOCK_NONE);

    // Power mode last. The mode centre goes back to the selected mode unless it was changed
    // meanwhile, and never to Beast/Custom on battery.
    if b.saved_mode.is_some() {
        crate::system::mode::end_override(crate::system::mode::Override::ScreenBlank);
    }

    if video_idle_ok && brightness_ok {
        let _ = std::fs::remove_file(marker_path());
    } else {
        write_marker(
            if brightness_ok { None } else { b.saved_brightness },
            if video_idle_ok { None } else { b.saved_video_idle },
        );
        crate::log_error!(
            "SCREEN",
            "Partial screen restore (video_idle_ok={}, brightness_ok={}); marker kept for next start",
            video_idle_ok,
            brightness_ok
        );
    }
    RESTORES.fetch_add(1, Ordering::SeqCst);
    crate::log_info!(
        "SCREEN",
        "Screen restored ({}, phase={:?}); video_idle={:?} (ok={}), brightness={:?} (ok={})",
        reason,
        b.phase,
        b.saved_video_idle.map(|v| (v.ac, v.dc)),
        video_idle_ok,
        b.saved_brightness,
        brightness_ok
    );
}
