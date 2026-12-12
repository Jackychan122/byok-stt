use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IsDialogMessageW,
    IsWindow, KillTimer, PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer,
    SetWindowsHookExW, TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx, HHOOK, HMENU,
    KBDLLHOOKSTRUCT, MENU_ITEM_FLAGS, MSG, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_KEYDOWN, WM_LBUTTONUP, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};

use crate::{audio, config, indicator, logging, settings, stt, winutil};

const WMAPP_TRAY: u32 = WM_APP;
const WMAPP_START: u32 = WM_APP + 1;
const WMAPP_STOP: u32 = WM_APP + 2;
const WMAPP_RESULT: u32 = WM_APP + 3;
const WMAPP_RELOAD: u32 = WM_APP + 4;
const WMAPP_PING: u32 = WM_APP + 5;
/// Toggle mode: Esc pressed during a recording session discards the take.
const WMAPP_CANCEL: u32 = WM_APP + 6;
/// The tray or bubble menu asked for the kept take to be transcribed again.
const WMAPP_RETRY: u32 = WM_APP + 7;
const TIMER_MAX_REC: usize = 1;
const MIN_REC: Duration = Duration::from_millis(300);
/// How long a failed take stays available to "Retry transcription".
const RETRY_KEEP_FOR: Duration = Duration::from_secs(600);
static MAX_REC_MS: AtomicUsize = AtomicUsize::new(120_000);

const ID_SETTINGS: i32 = 1001;
const ID_EXIT: i32 = 1002;
const ID_RETRY: i32 = 1003;

const IDLE_ICO: &[u8] = include_bytes!("../assets/idle.ico");
const REC_ICO: &[u8] = include_bytes!("../assets/rec.ico");
const BUSY_ICO: &[u8] = include_bytes!("../assets/busy.ico");
static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);
static MOD_ID: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(crate::hotkey::MOD_CTRL);
static KEY_VK: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(crate::hotkey::VK_LWIN);
static MOD_DOWN: AtomicBool = AtomicBool::new(false);
static KEY_DOWN: AtomicBool = AtomicBool::new(false);
static IN_SESSION: AtomicBool = AtomicBool::new(false);
static SWALLOW_WIN: AtomicBool = AtomicBool::new(false);
/// toggle_mode config: tap hotkey to start, tap again to stop, Esc cancels.
static TOGGLE_MODE: AtomicBool = AtomicBool::new(false);

enum Phase {
    Idle,
    Recording { recorder: audio::Recorder },
    Busy,
}

thread_local! {
    static PHASE: RefCell<Phase> = const { RefCell::new(Phase::Idle) };
}

/// A take whose transcription failed, kept so the user can retry it from the
/// tray or bubble menu instead of dictating again. Memory only — never
/// written to disk; dropped by a successful retry, the next recording, or
/// after `RETRY_KEEP_FOR`.
struct Retained {
    wav: Vec<u8>,
    at: Instant,
    in_flight: bool,
}

thread_local! {
    static RETAINED: RefCell<Option<Retained>> = const { RefCell::new(None) };
}

/// True while a failed take is kept and can be transcribed again.
pub fn can_retry() -> bool {
    RETAINED.with(|r| pruned(&mut r.borrow_mut()).is_some())
}

/// Ask the tray to transcribe the kept take again (bubble menu).
pub fn request_retry() {
    post_main(WMAPP_RETRY);
}

/// The kept take for a new attempt, marked in flight; None if there is none.
fn take_for_retry() -> Option<Vec<u8>> {
    RETAINED.with(|r| {
        let mut r = r.borrow_mut();
        let take = pruned(&mut r)?;
        take.in_flight = true;
        Some(take.wav.clone())
    })
}

/// Forget an expired or in-flight take and return the one that is left.
fn pruned(r: &mut Option<Retained>) -> Option<&mut Retained> {
    if r.as_ref()
        .is_some_and(|t| t.in_flight || t.at.elapsed() > RETRY_KEEP_FOR)
    {
        *r = None;
    }
    r.as_mut()
}

pub fn run() {
    if !winutil::single_instance() {
        // Another instance owns the tray. Wake it so the user gets feedback
        // (balloon) instead of a seemingly-dead click on the app icon.
        logging::log("another instance already running, showing its balloon");
        unsafe {
            let existing = FindWindowW(w!("BYOK_STT_MAIN"), PCWSTR::null());
            if let Ok(h) = existing {
                if !h.is_invalid() {
                    let _ = PostMessageW(h, WMAPP_PING, WPARAM(0), LPARAM(0));
                }
            }
        }
        return;
    }
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(hinstance.0),
            lpszClassName: w!("BYOK_STT_MAIN"),
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            let e = windows::Win32::Foundation::GetLastError();
            logging::log(&format!("RegisterClassW failed: {:?}", e));
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BYOK_STT_MAIN"),
            w!("byok-stt"),
            WINDOW_STYLE(WS_OVERLAPPED.0),
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            HINSTANCE(hinstance.0),
            None,
        )
        .map_err(|e| {
            format!(
                "CreateWindowExW failed: {e:?} + GetLastError={:?}",
                windows::Win32::Foundation::GetLastError()
            )
        })
        .expect("create main window");
        MAIN_HWND.store(hwnd.0 as usize, Ordering::Relaxed);

        add_tray_icon(hwnd, IDLE_ICO);
        indicator::init(hwnd);
        reload_settings();

        // First-run onboarding: without an API key the app cannot do its
        // one job, so surface Settings immediately instead of letting the
        // user discover the error only after their first failed dictation.
        if config::load().api_key.trim().is_empty() {
            settings::open(hwnd);
            balloon(
                hwnd,
                crate::ui::t().welcome_title,
                crate::ui::t().welcome_msg,
                false,
            );
        }

        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), HMODULE::default(), 0)
            .expect("install keyboard hook");

        // First-press responsiveness: pay the cold mic-enumeration cost now
        // and keep Windows from throttling this long-idle tray app (EcoQoS).
        crate::winutil::prevent_idle_throttling();
        crate::audio::prewarm();
        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                break;
            }
            // Settings window (when open) gets Tab/Enter dialog navigation.
            let handled = match crate::settings::dialog_hwnd() {
                Some(d) => IsDialogMessageW(d, &msg).as_bool(),
                None => false,
            };
            if !handled {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Exit (DestroyWindow) must end the loop: without this check
            // GetMessageW would block forever (the LL hook keeps the thread
            // alive) and the process would never exit.
            let h = HWND(MAIN_HWND.load(Ordering::Relaxed) as *mut core::ffi::c_void);
            if h.is_invalid() || !IsWindow(h).as_bool() {
                break;
            }
        }
        let _ = UnhookWindowsHookEx(hook);
        remove_tray_icon(hwnd);
    }
}

/// What the keyboard hook should do with an event, given the tracked combo
/// state. Kept pure so the edge-triggered session logic is unit-testable.
#[derive(Debug, PartialEq, Eq)]
enum HookAction {
    /// Fresh combo press while idle — start a session.
    Start,
    /// Toggle mode: fresh combo press mid-session — stop and paste.
    StopTap,
    /// Hold mode: a combo key was released — stop.
    StopRelease,
    None,
}

/// Windows auto-repeat re-sends WM_KEYDOWN for a held key (~30 Hz), so
/// session toggling must key off fresh down-transitions only — repeating
/// events would otherwise flap start/stop for as long as the combo is held.
fn hook_action(
    in_session: bool,
    toggle_mode: bool,
    fresh_press: bool,
    combo_down: bool,
    combo_release: bool,
) -> HookAction {
    if fresh_press && combo_down {
        if !in_session {
            HookAction::Start
        } else if toggle_mode {
            HookAction::StopTap
        } else {
            HookAction::None
        }
    } else if in_session && !toggle_mode && combo_release {
        HookAction::StopRelease
    } else {
        HookAction::None
    }
}

extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && lparam.0 != 0 {
            let st = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let vk = st.vkCode as u16;
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let mod_id = MOD_ID.load(Ordering::Relaxed);
            let key_vk = KEY_VK.load(Ordering::Relaxed);
            let is_mod = crate::hotkey::is_modifier_vk(mod_id, vk);
            let is_key = crate::hotkey::is_key_vk(key_vk, vk);

            // A fresh press is the first keydown of a combo key after it was
            // up. Windows auto-repeat re-sends WM_KEYDOWN (~30 Hz) while the
            // key stays physically held; repeats must never toggle a session.
            let fresh_press = (is_mod && down && !MOD_DOWN.load(Ordering::Relaxed))
                || (is_key && down && !KEY_DOWN.load(Ordering::Relaxed));
            if is_mod {
                MOD_DOWN.store(down, Ordering::Relaxed);
            }
            if is_key {
                KEY_DOWN.store(down, Ordering::Relaxed);
            }

            match hook_action(
                IN_SESSION.load(Ordering::Relaxed),
                TOGGLE_MODE.load(Ordering::Relaxed),
                fresh_press,
                MOD_DOWN.load(Ordering::Relaxed) && KEY_DOWN.load(Ordering::Relaxed),
                !down && (is_mod || is_key),
            ) {
                HookAction::Start => {
                    IN_SESSION.store(true, Ordering::Relaxed);
                    SWALLOW_WIN.store(crate::hotkey::uses_win(mod_id, key_vk), Ordering::Relaxed);
                    logging::log("hotkey: session start");
                    post_main(WMAPP_START);
                }
                // Toggle mode: tapping the hotkey combo again stops and
                // pastes. Key-ups do NOT end the session (unlike hold mode).
                HookAction::StopTap => {
                    IN_SESSION.store(false, Ordering::Relaxed);
                    SWALLOW_WIN.store(crate::hotkey::uses_win(mod_id, key_vk), Ordering::Relaxed);
                    logging::log("hotkey: session stop (toggle tap)");
                    post_main(WMAPP_STOP);
                }
                HookAction::StopRelease => {
                    IN_SESSION.store(false, Ordering::Relaxed);
                    logging::log("hotkey: session end (keys released)");
                    post_main(WMAPP_STOP);
                }
                HookAction::None => {}
            }

            // Toggle mode: Esc during a recording discards the take. Swallow
            // it completely so the focused app never sees the key.
            let esc = vk == 0x1B; // VK_ESCAPE
            if IN_SESSION.load(Ordering::Relaxed) && TOGGLE_MODE.load(Ordering::Relaxed) && esc {
                if down {
                    IN_SESSION.store(false, Ordering::Relaxed);
                    logging::log("hotkey: session cancelled (Esc)");
                    post_main(WMAPP_CANCEL);
                }
                return LRESULT(1);
            }

            // While a dictate session is active, hide the Win key from the OS
            // (when it is part of the hotkey) so releasing it never opens the
            // Start menu.
            let win_side = vk == crate::hotkey::VK_LWIN || vk == crate::hotkey::VK_RWIN;
            if SWALLOW_WIN.load(Ordering::Relaxed) && win_side {
                if !down {
                    SWALLOW_WIN.store(false, Ordering::Relaxed);
                }
                return LRESULT(1);
            }
        }
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }
}

/// Re-read the hotkey (and bubble visibility) from config.json.
pub fn reload_settings() {
    let cfg = config::load();
    if let Some(m) = crate::hotkey::parse_modifier(&cfg.hotkey_modifier) {
        MOD_ID.store(m, Ordering::Relaxed);
    }
    if let Some(k) = crate::hotkey::parse_key(&cfg.hotkey_key) {
        KEY_VK.store(k, Ordering::Relaxed);
    }
    MAX_REC_MS.store(
        cfg.max_recording_secs.clamp(5, 3600) as usize * 1000,
        Ordering::Relaxed,
    );
    indicator::set_always_visible(cfg.bubble_always_visible);
    TOGGLE_MODE.store(cfg.toggle_mode, Ordering::Relaxed);
    logging::log(&format!(
        "hotkey reloaded: {}+{} (toggle: {})",
        cfg.hotkey_modifier, cfg.hotkey_key, cfg.toggle_mode
    ));
}

/// Post WMAPP_RELOAD to the running tray process so hotkey/bubble changes
/// apply immediately. No-op when settings run standalone (separate process).
pub fn notify_reload() {
    post_main(WMAPP_RELOAD);
}

/// Balloon anchored to the tray icon; usable from other modules.
pub fn balloon_main(title: &str, msg: &str) {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd != 0 {
        balloon(HWND(hwnd as *mut core::ffi::c_void), title, msg, false);
    }
}

fn post_main(msg: u32) {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd as *mut core::ffi::c_void),
                msg,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    crate::logging::log(&format!("main wnd_proc msg=0x{msg:04X}"));
    match msg {
        WM_TIMER => {
            on_timer(hwnd);
            LRESULT(0)
        }
        WMAPP_START => {
            on_start(hwnd);
            LRESULT(0)
        }
        WMAPP_STOP => {
            on_stop(hwnd);
            LRESULT(0)
        }
        WMAPP_TRAY => {
            on_tray(hwnd, lparam);
            LRESULT(0)
        }
        WMAPP_RELOAD => {
            reload_settings();
            crate::ui::reload();
            LRESULT(0)
        }
        WMAPP_CANCEL => {
            on_cancel(hwnd);
            LRESULT(0)
        }
        WMAPP_RETRY => {
            on_retry(hwnd);
            LRESULT(0)
        }
        WMAPP_PING => {
            balloon(
                hwnd,
                crate::ui::t().already_title,
                crate::ui::t().already_msg,
                false,
            );
            LRESULT(0)
        }
        WMAPP_RESULT => {
            on_result(hwnd, lparam);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
static SESSION_START_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Watchdog: hard-stop a session that exceeds MAX_REC (safety net).
fn on_timer(hwnd: HWND) {
    let started = SESSION_START_MS.load(Ordering::Relaxed);
    if started == 0 {
        return;
    }
    if now_millis().saturating_sub(started) >= MAX_REC_MS.load(Ordering::Relaxed) as u64 {
        logging::log("watchdog: max recording time reached, stopping");
        // The hook only clears IN_SESSION on key events; in toggle mode a
        // timer stop happens without one, so clear it here or the next tap
        // would be swallowed as a redundant stop.
        if TOGGLE_MODE.load(Ordering::Relaxed) {
            IN_SESSION.store(false, Ordering::Relaxed);
        }
        on_stop(hwnd);
    }
}

fn on_start(hwnd: HWND) {
    PHASE.with(|p| {
        let mut p = p.borrow_mut();
        if !matches!(*p, Phase::Idle) {
            return;
        }
        match audio::start() {
            Ok(rec) => {
                // A new dictation supersedes whatever was kept for a retry.
                RETAINED.with(|r| *r.borrow_mut() = None);
                SESSION_START_MS.store(now_millis(), Ordering::Relaxed);
                *p = Phase::Recording { recorder: rec };
                unsafe {
                    let _ = SetTimer(
                        hwnd,
                        TIMER_MAX_REC,
                        MAX_REC_MS.load(Ordering::Relaxed) as u32,
                        None,
                    );
                }
                set_icon(hwnd, REC_ICO, "listening");
                indicator::show_recording();
            }
            Err(e) => {
                logging::log(&format!("mic error: {e}"));
                balloon(hwnd, crate::ui::t().mic_error, &e, true);
            }
        }
    });
}

fn on_stop(hwnd: HWND) {
    let taken = PHASE.with(|p| std::mem::replace(&mut *p.borrow_mut(), Phase::Idle));
    match taken {
        Phase::Recording { recorder } => unsafe {
            let _ = KillTimer(hwnd, TIMER_MAX_REC);
            match recorder.stop() {
                Err(e) => {
                    logging::log(&format!("record stop error: {e}"));
                    set_icon(hwnd, IDLE_ICO, "idle");
                    indicator::hide();
                    balloon(hwnd, crate::ui::t().rec_error, &e, true);
                }
                Ok(take) if take.duration < MIN_REC => {
                    // Accidental tap — ignore even when nothing was captured
                    // yet (the stream may not have delivered its first
                    // callback).
                    set_icon(hwnd, IDLE_ICO, "idle");
                    indicator::hide();
                    winutil::clear_stuck_modifiers();
                }
                Ok(take) if take.samples.is_empty() => {
                    // Held long enough but the mic stream never delivered a
                    // sample — a device problem, unlike a short tap.
                    logging::log("record stop error: no audio captured");
                    set_icon(hwnd, IDLE_ICO, "idle");
                    indicator::hide();
                    balloon(hwnd, crate::ui::t().mic_error, "no audio captured", true);
                }
                Ok(take) => start_transcribing(hwnd, Source::Take(take), false),
            }
        },
        other => PHASE.with(|p| *p.borrow_mut() = other),
    }
}

/// Toggle mode: Esc was pressed — stop the recorder and throw the take away
/// without transcribing or pasting anything.
fn on_cancel(hwnd: HWND) {
    let taken = PHASE.with(|p| std::mem::replace(&mut *p.borrow_mut(), Phase::Idle));
    if let Phase::Recording { recorder } = taken {
        SESSION_START_MS.store(0, Ordering::Relaxed);
        unsafe {
            let _ = KillTimer(hwnd, TIMER_MAX_REC);
        }
        if let Err(e) = recorder.stop() {
            logging::log(&format!("record stop error on cancel: {e}"));
        }
        set_icon(hwnd, IDLE_ICO, "idle");
        indicator::hide();
        winutil::clear_stuck_modifiers();
        logging::log("recording cancelled (toggle Esc)");
    }
}

/// What a transcription worker posts back: the outcome and the upload WAV,
/// so that a failure can keep the take for a retry.
struct Done {
    result: Result<stt::Transcript, String>,
    wav: Vec<u8>,
    retry: bool,
}

/// What to transcribe: the take just recorded, or the WAV kept from a
/// failed one.
enum Source {
    Take(audio::Take),
    Wav(Vec<u8>),
}

/// Show the busy state and transcribe `src` on a worker thread. The UI
/// thread hosts the keyboard hook and must never block on the network.
fn start_transcribing(hwnd: HWND, src: Source, retry: bool) {
    set_icon(hwnd, BUSY_ICO, "transcribing");
    indicator::show_busy();
    let main = MAIN_HWND.load(Ordering::Relaxed);
    std::thread::spawn(move || {
        let (wav, result) = match src {
            Source::Take(take) => {
                let wav = take.to_wav();
                let result = stt::transcribe_wav(&wav);
                (wav, result)
            }
            Source::Wav(wav) => {
                let result = stt::transcribe_wav(&wav);
                (wav, result)
            }
        };
        let done = Box::into_raw(Box::new(Done { result, wav, retry }));
        unsafe {
            let _ = PostMessageW(
                HWND(main as *mut core::ffi::c_void),
                WMAPP_RESULT,
                WPARAM(0),
                LPARAM(done as isize),
            );
        }
    });
    PHASE.with(|p| *p.borrow_mut() = Phase::Busy);
}

fn on_result(hwnd: HWND, lparam: LPARAM) {
    if lparam.0 == 0 {
        return;
    }
    let Done { result, wav, retry } = unsafe { *Box::from_raw(lparam.0 as *mut Done) };
    set_icon(hwnd, IDLE_ICO, "idle");
    indicator::hide();
    PHASE.with(|p| *p.borrow_mut() = Phase::Idle);
    // The session keys were released a while ago; if anything swallowed the
    // physical key-up (flyout, focus switch), Win is still logically held.
    winutil::clear_stuck_modifiers();
    let texts = crate::ui::t();
    match result {
        Ok(t) if !t.text.is_empty() => {
            if retry {
                RETAINED.with(|r| *r.borrow_mut() = None);
            }
            // Tell the user a different model produced this text — quality
            // may differ.
            if let Some(model) = &t.fell_back_to {
                balloon(
                    hwnd,
                    texts.fell_back_title,
                    &texts.fell_back_msg.replace("{m}", model),
                    false,
                );
            }
            let backup = winutil::backup_clipboard();
            match winutil::set_clipboard_text(&t.text) {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(60));
                    winutil::send_paste();
                    winutil::restore_clipboard_later(winutil::clipboard_guard(t.text, backup));
                }
                Err(e) => {
                    logging::log(&format!("clipboard error: {e}"));
                    balloon(hwnd, texts.clip_error, &e, true);
                }
            }
        }
        failed => {
            let (title, msg) = match &failed {
                Ok(_) => {
                    logging::log("transcription error: empty text");
                    (texts.empty_title, texts.empty_msg.to_string())
                }
                Err(e) => {
                    logging::log(&format!("transcription error: {e}"));
                    if e.contains("401") {
                        (texts.key_invalid_title, texts.key_invalid_msg.to_string())
                    } else if stt::is_no_key_error(e) {
                        (texts.key_missing_title, texts.key_missing_msg.to_string())
                    } else {
                        (texts.failed_title, e.clone())
                    }
                }
            };
            // Keep the take so it can be retried instead of dictated again.
            let kept = !wav.is_empty();
            if kept {
                RETAINED.with(|r| {
                    *r.borrow_mut() = Some(Retained {
                        wav,
                        at: Instant::now(),
                        in_flight: false,
                    })
                });
            }
            let msg = if kept {
                format!("{msg}\n{}", texts.retry_hint)
            } else {
                msg
            };
            balloon(hwnd, title, &msg, true);
        }
    }
}

/// Tray or bubble menu: transcribe the kept take again.
fn on_retry(hwnd: HWND) {
    let idle = PHASE.with(|p| matches!(&*p.borrow(), Phase::Idle));
    let wav = if idle { take_for_retry() } else { None };
    match wav {
        Some(wav) => {
            logging::log("retry: transcribing the kept take again");
            start_transcribing(hwnd, Source::Wav(wav), true);
        }
        None => balloon(
            hwnd,
            crate::ui::t().busy_title,
            crate::ui::t().busy_msg,
            false,
        ),
    }
}

fn on_tray(hwnd: HWND, lparam: LPARAM) {
    let m = lparam.0 as u32;
    if m == WM_LBUTTONUP {
        // Left click toggles recording: start when idle, stop when recording.
        let idle = PHASE.with(|p| matches!(&*p.borrow(), Phase::Idle));
        let recording = PHASE.with(|p| matches!(&*p.borrow(), Phase::Recording { .. }));
        if idle {
            on_start(hwnd);
        } else if recording {
            on_stop(hwnd);
        } else {
            balloon(
                hwnd,
                crate::ui::t().busy_title,
                crate::ui::t().busy_msg,
                false,
            );
        }
        return;
    }
    if m != WM_RBUTTONUP {
        return;
    }
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let hmenu = CreatePopupMenu().expect("CreatePopupMenu");
        if can_retry() {
            let _ = AppendMenuW(
                hmenu,
                MENU_ITEM_FLAGS(MF_STRING),
                ID_RETRY as usize,
                PCWSTR(winutil::to_wide(crate::ui::t().menu_retry).as_ptr()),
            );
        }
        let _ = AppendMenuW(
            hmenu,
            MENU_ITEM_FLAGS(MF_STRING),
            ID_SETTINGS as usize,
            PCWSTR(winutil::to_wide(crate::ui::t().menu_settings).as_ptr()),
        );
        let _ = AppendMenuW(hmenu, MENU_ITEM_FLAGS(MF_SEPARATOR), 0, PCWSTR::null());
        let _ = AppendMenuW(
            hmenu,
            MENU_ITEM_FLAGS(MF_STRING),
            ID_EXIT as usize,
            PCWSTR(winutil::to_wide(crate::ui::t().menu_exit).as_ptr()),
        );
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(hmenu);
        match cmd.0 {
            ID_RETRY => on_retry(hwnd),
            ID_SETTINGS => settings::open(hwnd),
            ID_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

const MF_STRING: u32 = 0x0000_0000;
const MF_SEPARATOR: u32 = 0x0000_0800;

fn add_tray_icon(hwnd: HWND, ico: &'static [u8]) {
    unsafe {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WMAPP_TRAY,
            hIcon: winutil::load_icon(ico),
            ..Default::default()
        };
        set_utf16(&mut nid.szTip, "byok-stt: hold the hotkey to dictate");
        let ok = Shell_NotifyIconW(NIM_ADD, &nid);
        logging::log(&format!("tray icon add: {}", ok.as_bool()));
    }
}

fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn set_icon(hwnd: HWND, ico: &'static [u8], state: &str) {
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON,
            hIcon: winutil::load_icon(ico),
            ..Default::default()
        };
        let ok = Shell_NotifyIconW(NIM_MODIFY, &nid);
        logging::log(&format!("tray icon state -> {state}: {}", ok.as_bool()));
    }
}

fn balloon(hwnd: HWND, title: &str, msg: &str, error: bool) {
    unsafe {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: if error { NIIF_ERROR } else { NIIF_INFO },
            ..Default::default()
        };
        set_utf16(&mut nid.szInfoTitle, title);
        set_utf16(&mut nid.szInfo, msg);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn set_utf16(arr: &mut [u16], s: &str) {
    for (i, c) in s.encode_utf16().take(arr.len() - 1).enumerate() {
        arr[i] = c;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_combo_press_starts_when_idle() {
        assert_eq!(
            hook_action(false, true, true, true, false),
            HookAction::Start
        );
        assert_eq!(
            hook_action(false, false, true, true, false),
            HookAction::Start
        );
    }

    #[test]
    fn auto_repeat_never_toggles_a_session() {
        // Held combo, repeat events (not fresh): the pre-fix storm bug.
        assert_eq!(
            hook_action(false, true, false, true, false),
            HookAction::None
        );
        assert_eq!(
            hook_action(true, true, false, true, false),
            HookAction::None
        );
    }

    #[test]
    fn fresh_tap_mid_session_stops_only_in_toggle_mode() {
        assert_eq!(
            hook_action(true, true, true, true, false),
            HookAction::StopTap
        );
        // Hold mode ignores a re-press mid-session.
        assert_eq!(
            hook_action(true, false, true, true, false),
            HookAction::None
        );
    }

    #[test]
    fn hold_mode_stops_on_release_only() {
        assert_eq!(
            hook_action(true, false, false, false, true),
            HookAction::StopRelease
        );
        // Toggle mode ignores key release; idle ignores it too.
        assert_eq!(
            hook_action(true, true, false, false, true),
            HookAction::None
        );
        assert_eq!(
            hook_action(false, false, false, false, true),
            HookAction::None
        );
    }

    #[test]
    fn incomplete_combo_press_does_nothing() {
        // Fresh trigger keydown while the modifier is no longer held must
        // not start a session.
        assert_eq!(
            hook_action(false, true, true, false, false),
            HookAction::None
        );
    }
}
