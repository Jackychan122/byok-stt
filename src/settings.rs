use std::cell::RefCell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, GetSysColorBrush, SetBkMode, SetTextColor, CLIP_DEFAULT_PRECIS, COLOR_WINDOW,
    DEFAULT_CHARSET, DEFAULT_QUALITY, FONT_PITCH, FW_NORMAL, HBRUSH, HDC, HFONT,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem, GetMessageW,
    GetSystemMetrics, IsDialogMessageW, MessageBoxW, PostQuitMessage, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetWindowTextW, ShowWindow, TranslateMessage, BS_AUTOCHECKBOX,
    BS_DEFPUSHBUTTON, CBS_AUTOHSCROLL, CBS_DROPDOWN, CBS_DROPDOWNLIST, ES_AUTOHSCROLL,
    ES_AUTOVSCROLL, ES_MULTILINE, ES_PASSWORD, HMENU, MB_ICONWARNING, MB_OK, MSG, SHOW_WINDOW_CMD,
    SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_LONG_PTR_INDEX,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const IDC_PROMPT_WARN: i32 = 2013;
const IDC_AUTOSTART: i32 = 2014;
const IDC_S2T: i32 = 2015;
const IDC_LANG: i32 = 2016;
const IDC_FB_PROVIDER: i32 = 2017;
const IDC_FB_MODEL: i32 = 2018;
const IDC_FB_BASE: i32 = 2019;
const IDC_FB_KEY: i32 = 2020;
const IDC_TOGGLE: i32 = 2021;

use crate::{config, winutil};

const APP_ICO: &[u8] = include_bytes!("../assets/app.ico");

const IDC_PROVIDER: i32 = 2001;
const IDC_MAXREC: i32 = 2011;
const IDC_PROMPT: i32 = 2012;
const IDC_BASE: i32 = 2002;
const IDC_KEY: i32 = 2003;
const IDC_MODEL: i32 = 2004;
const IDC_SAVE: i32 = 2005;
const IDC_CANCEL: i32 = 2006;
const IDC_HINT: i32 = 2007;
const IDC_HK_MOD: i32 = 2008;
const IDC_HK_KEY: i32 = 2009;
const IDC_ALWAYS: i32 = 2010;

/// (display name, base URL, default model, model suggestions)
const PROVIDERS: &[(&str, &str, &str, &[&str])] = &[
    (
        "OpenRouter",
        "https://openrouter.ai/api/v1",
        "openai/whisper-large-v3-turbo",
        &[
            "openai/whisper-large-v3-turbo",
            "qwen/qwen3-asr-1.7b",
            "mistralai/voxtral-small-24b-2507",
            "google/gemini-2.5-flash-lite",
            "openai/gpt-4o-mini-transcribe",
        ],
    ),
    (
        "OpenAI",
        "https://api.openai.com/v1",
        "gpt-4o-mini-transcribe",
        &["gpt-4o-mini-transcribe", "gpt-4o-transcribe", "whisper-1"],
    ),
    (
        "Groq",
        "https://api.groq.com/openai/v1",
        "whisper-large-v3-turbo",
        &["whisper-large-v3-turbo", "whisper-large-v3"],
    ),
    (
        "Google Gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "gemini-2.5-flash-lite",
        &[
            "gemini-2.5-flash-lite",
            "gemini-2.5-flash",
            "gemini-2.5-pro",
        ],
    ),
    (
        "Mistral",
        "https://api.mistral.ai/v1",
        "voxtral-small-latest",
        &["voxtral-small-latest", "voxtral-mini-latest"],
    ),
    (
        "ElevenLabs",
        "https://api.elevenlabs.io/v1",
        "scribe_v2",
        &["scribe_v2", "scribe_v1"],
    ),
    // Direct CN endpoint — useful when the OpenRouter route is unreachable.
    (
        "SiliconFlow",
        "https://api.siliconflow.cn/v1",
        "FunAudioLLM/SenseVoiceSmall",
        &["FunAudioLLM/SenseVoiceSmall"],
    ),
    // Self-hosted speaches (faster-whisper server), OpenAI-compatible.
    (
        "Local (speaches)",
        "http://localhost:8000/v1",
        "Systran/faster-whisper-large-v3",
        &["Systran/faster-whisper-large-v3", "whisper-1"],
    ),
    ("Custom", "", "", &[]),
];

/// Modifier choices shown in the hotkey combo (index = value sent to hotkey.rs).
const HK_MODIFIERS: &[&str] = &["Ctrl", "Alt", "Shift", "Win"];
/// Trigger-key suggestions for the editable hotkey key combo.
const HK_KEYS: &[&str] = &[
    "Win", "Space", "A", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
    "S", "T", "U", "V", "X", "Y", "Z", "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9",
];

thread_local! {
    static OPEN: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static STANDALONE: RefCell<bool> = const { RefCell::new(false) };
}

/// The settings window handle, if open. The tray loop pumps messages through
/// `IsDialogMessageW` for this window so Tab/Enter work in the embedded case.
pub fn dialog_hwnd() -> Option<HWND> {
    OPEN.with(|o| *o.borrow())
}

/// Open the settings window with its own message loop (`byok-stt --settings`).
pub fn run_standalone() {
    STANDALONE.with(|s| *s.borrow_mut() = true);
    open(HWND::default());
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let handled = match dialog_hwnd() {
                Some(d) => IsDialogMessageW(d, &msg).as_bool(),
                None => false,
            };
            if !handled {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
}

pub fn open(parent: HWND) {
    crate::logging::log("settings window opening");
    if let Some(h) = dialog_hwnd() {
        unsafe {
            let _ = ShowWindow(h, SHOW_WINDOW_CMD(SW_SHOW.0));
            let _ = SetForegroundWindow(h);
        }
        return;
    }
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap();
        let class = w!("BYOK_STT_SETTINGS");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: HINSTANCE(hinstance.0),
            lpszClassName: class,
            hbrBackground: HBRUSH(GetSysColorBrush(COLOR_WINDOW).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        // Client layout needs 558 x 584; +~34px for the title bar and
        // borders (measured via GetClientRect) so the Save row is never
        // clipped. Wide, not the original 480: the 104 px label column fits
        // the longest label of either language (English "Fallback base URL:"
        // measures 97 px at 96 DPI), and the 420 px key field shows a masked
        // key of up to 83 characters (the mask bullet is a fixed 5 px
        // whatever the font).
        let (w, h) = (564, 618);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(winutil::to_wide(crate::ui::t().settings_title).as_ptr()),
            WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0),
            (sw - w) / 2,
            (sh - h) / 2,
            w,
            h,
            parent,
            HMENU::default(),
            HINSTANCE(hinstance.0),
            None,
        )
        .expect("settings window");
        OPEN.with(|o| *o.borrow_mut() = Some(hwnd));
        let _ = ShowWindow(hwnd, SHOW_WINDOW_CMD(SW_SHOW.0));
        if !STANDALONE.with(|s| *s.borrow()) {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[allow(clippy::too_many_arguments)] // Win32 CreateWindowExW parameter list
unsafe fn ctl(
    parent: HWND,
    class: PCWSTR,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    text: &str,
) -> HWND {
    // Convert here, inside the call, so the buffer outlives the
    // CreateWindowExW call that copies it. (A helper that returns a PCWSTR
    // into its own temporary Vec freed the buffer on return — the classic
    // source of the intermittent garbled labels.)
    let wide = winutil::to_wide(text);
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(wide.as_ptr()),
            WINDOW_STYLE(style.0 | WS_CHILD.0 | WS_VISIBLE.0),
            x,
            y,
            w,
            h,
            parent,
            HMENU(id as usize as *mut core::ffi::c_void),
            HINSTANCE::default(),
            None,
        )
        .expect("create control")
    }
}

fn read_ctl(parent: HWND, id: i32) -> String {
    unsafe {
        let h = match GetDlgItem(parent, id) {
            Ok(h) => h,
            Err(_) => return String::new(),
        };
        let mut buf = [0u16; 4096];
        let n = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())])
    }
}

fn set_ctl(parent: HWND, id: i32, text: &str) {
    unsafe {
        if let Ok(h) = GetDlgItem(parent, id) {
            let wide = winutil::to_wide(text);
            let _ = SetWindowTextW(h, PCWSTR(wide.as_ptr()));
        }
    }
}

/// Fill the base URL edit and the model combo from a provider preset.
fn apply_provider(hwnd: HWND, idx: i32) {
    let (_, base, default_model, models) =
        PROVIDERS.get(idx as usize).copied().unwrap_or(PROVIDERS[0]);
    if !base.is_empty() {
        set_ctl(hwnd, IDC_BASE, base);
    }
    unsafe {
        if let Ok(cb) = GetDlgItem(hwnd, IDC_MODEL) {
            let _ = SendMessageW(cb, 0x014B, WPARAM(0), LPARAM(0)); // CB_RESETCONTENT
            for m in models {
                let wide = winutil::to_wide(m);
                let _ = SendMessageW(cb, 0x0143, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                // CB_ADDSTRING
            }
        }
    }
    set_ctl(hwnd, IDC_MODEL, default_model);
}

/// Mirror of `apply_provider` for the fallback row: preset base into the
/// fallback endpoint edit, preset model list into the fallback model combo.
fn apply_fb_provider(hwnd: HWND, idx: i32) {
    let (_, base, default_model, models) =
        PROVIDERS.get(idx as usize).copied().unwrap_or(PROVIDERS[0]);
    if !base.is_empty() {
        set_ctl(hwnd, IDC_FB_BASE, base);
    }
    unsafe {
        if let Ok(cb) = GetDlgItem(hwnd, IDC_FB_MODEL) {
            let _ = SendMessageW(cb, 0x014B, WPARAM(0), LPARAM(0)); // CB_RESETCONTENT
            for m in models {
                let wide = winutil::to_wide(m);
                let _ = SendMessageW(cb, 0x0143, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                // CB_ADDSTRING
            }
        }
    }
    set_ctl(hwnd, IDC_FB_MODEL, default_model);
}

/// Combo helper: fill with strings and select `sel` (or set editable text).
unsafe fn fill_combo(hwnd: HWND, id: i32, items: &[&str], sel_text: &str) {
    unsafe {
        if let Ok(cb) = GetDlgItem(hwnd, id) {
            let _ = SendMessageW(cb, 0x014B, WPARAM(0), LPARAM(0)); // CB_RESETCONTENT
            let mut sel = -1i32;
            for (i, it) in items.iter().enumerate() {
                let wide = winutil::to_wide(it);
                let _ = SendMessageW(cb, 0x0143, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                if it.eq_ignore_ascii_case(sel_text) {
                    sel = i as i32;
                }
            }
            if sel >= 0 {
                let _ = SendMessageW(cb, 0x014E, WPARAM(sel as usize), LPARAM(0));
            // CB_SETCURSEL
            } else if !sel_text.is_empty() {
                set_ctl(hwnd, id, sel_text);
            }
        }
    }
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => unsafe {
            let dpi = GetDpiForWindow(hwnd).max(96);
            let s: f32 = dpi as f32 / 96.0;
            let px = |v: i32| -> i32 { (v as f32 * s).round() as i32 };
            // Segoe UI 9pt, negative height = character height.
            let font_height: i32 = -((9.0 * (dpi as f32) / 72.0).round() as i32);
            let font: HFONT = CreateFontW(
                font_height,
                0, // width
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                DEFAULT_QUALITY.0 as u32,
                FONT_PITCH(0).0 as u32,
                PCWSTR(winutil::to_wide("Segoe UI").as_ptr()),
            );
            let apply = |h: HWND| {
                let _ = SendMessageW(h, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            };
            let label = WINDOW_STYLE(0);
            let edit = WINDOW_STYLE(ES_AUTOHSCROLL as u32 | WS_TABSTOP.0 | WS_BORDER.0);
            let combo_list = WINDOW_STYLE(CBS_DROPDOWNLIST as u32 | WS_TABSTOP.0);
            let combo_edit =
                WINDOW_STYLE(CBS_DROPDOWN as u32 | CBS_AUTOHSCROLL as u32 | WS_TABSTOP.0);
            let check = WINDOW_STYLE(BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0);

            let l1 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(19),
                px(104),
                px(16),
                0,
                crate::ui::t().provider,
            );
            let prov = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_list,
                px(124),
                px(16),
                px(420),
                px(180),
                IDC_PROVIDER,
                "",
            );
            let l2 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(51),
                px(104),
                px(16),
                0,
                crate::ui::t().api_base,
            );
            let base = ctl(
                hwnd,
                w!("EDIT"),
                edit,
                px(124),
                px(48),
                px(420),
                px(22),
                IDC_BASE,
                "",
            );
            let l3 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(83),
                px(104),
                px(16),
                0,
                crate::ui::t().api_key,
            );
            let key = ctl(
                hwnd,
                w!("EDIT"),
                WINDOW_STYLE(edit.0 | ES_PASSWORD as u32),
                px(124),
                px(80),
                px(420),
                px(22),
                IDC_KEY,
                "",
            );
            let l4 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(115),
                px(104),
                px(16),
                0,
                crate::ui::t().model,
            );
            let model = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_edit,
                px(124),
                px(112),
                px(420),
                px(180),
                IDC_MODEL,
                "",
            );
            let l_prompt = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(272),
                px(104),
                px(16),
                0,
                crate::ui::t().prompt,
            );
            let prompt = ctl(
                hwnd,
                w!("EDIT"),
                WINDOW_STYLE(
                    (ES_MULTILINE | ES_AUTOVSCROLL) as u32
                        | WS_VSCROLL.0
                        | WS_TABSTOP.0
                        | WS_BORDER.0,
                ),
                px(124),
                px(272),
                px(420),
                px(44),
                IDC_PROMPT,
                "",
            );
            let prompt_warn = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(124),
                px(319),
                px(420),
                px(30),
                IDC_PROMPT_WARN,
                crate::ui::t().prompt_warn,
            );
            let hint = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(353),
                px(444),
                px(30),
                IDC_HINT,
                crate::ui::t().hint,
            );

            let l5 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(389),
                px(104),
                px(16),
                0,
                crate::ui::t().hotkey,
            );
            let hk_mod = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_list,
                px(124),
                px(386),
                px(90),
                px(180),
                IDC_HK_MOD,
                "",
            );
            let plus = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(218),
                px(389),
                px(16),
                px(16),
                0,
                "+",
            );
            let hk_key = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_edit,
                px(234),
                px(386),
                px(110),
                px(180),
                IDC_HK_KEY,
                "",
            );
            let always = ctl(
                hwnd,
                w!("BUTTON"),
                check,
                px(124),
                px(415),
                px(216),
                px(18),
                IDC_ALWAYS,
                crate::ui::t().always_visible,
            );
            let lmr = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(364),
                px(415),
                px(118),
                px(16),
                0,
                crate::ui::t().max_rec,
            );
            let maxrec = ctl(
                hwnd,
                w!("EDIT"),
                edit,
                px(484),
                px(415),
                px(60),
                px(20),
                IDC_MAXREC,
                "",
            );
            let autostart = ctl(
                hwnd,
                w!("BUTTON"),
                check,
                px(124),
                px(439),
                px(300),
                px(18),
                IDC_AUTOSTART,
                crate::ui::t().autostart,
            );
            let s2t = ctl(
                hwnd,
                w!("BUTTON"),
                check,
                px(124),
                px(463),
                px(300),
                px(18),
                IDC_S2T,
                crate::ui::t().s2t,
            );
            let toggle = ctl(
                hwnd,
                w!("BUTTON"),
                check,
                px(124),
                px(487),
                px(420),
                px(18),
                IDC_TOGGLE,
                crate::ui::t().toggle,
            );
            let l_lang = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(515),
                px(104),
                px(16),
                0,
                crate::ui::t().lang_label,
            );
            let lang = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_list,
                px(124),
                px(512),
                px(180),
                px(120),
                IDC_LANG,
                "",
            );

            // Fallback model: tried once when the primary model fails with a
            // retryable error (network / 429 / 5xx). All three optional —
            // empty base/key inherits the primary's.
            let l_fb0 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(147),
                px(104),
                px(16),
                0,
                crate::ui::t().fb_provider,
            );
            let fb_prov = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_list,
                px(124),
                px(144),
                px(420),
                px(180),
                IDC_FB_PROVIDER,
                "",
            );
            let l_fb1 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(179),
                px(104),
                px(16),
                0,
                crate::ui::t().fb_model,
            );
            let fb_model = ctl(
                hwnd,
                w!("COMBOBOX"),
                combo_edit,
                px(124),
                px(176),
                px(420),
                px(180),
                IDC_FB_MODEL,
                "",
            );
            let l_fb2 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(211),
                px(104),
                px(16),
                0,
                crate::ui::t().fb_base,
            );
            let fb_base = ctl(
                hwnd,
                w!("EDIT"),
                edit,
                px(124),
                px(208),
                px(420),
                px(22),
                IDC_FB_BASE,
                "",
            );
            let l_fb3 = ctl(
                hwnd,
                w!("STATIC"),
                label,
                px(16),
                px(243),
                px(104),
                px(16),
                0,
                crate::ui::t().fb_key,
            );
            let fb_key = ctl(
                hwnd,
                w!("EDIT"),
                WINDOW_STYLE(edit.0 | ES_PASSWORD as u32),
                px(124),
                px(240),
                px(420),
                px(22),
                IDC_FB_KEY,
                "",
            );

            let save = ctl(
                hwnd,
                w!("BUTTON"),
                WINDOW_STYLE(BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0),
                px(376),
                px(540),
                px(80),
                px(28),
                IDC_SAVE,
                crate::ui::t().save,
            );
            let cancel = ctl(
                hwnd,
                w!("BUTTON"),
                WINDOW_STYLE(WS_TABSTOP.0),
                px(464),
                px(540),
                px(80),
                px(28),
                IDC_CANCEL,
                crate::ui::t().cancel,
            );
            for h in [
                l1,
                prov,
                l2,
                base,
                l3,
                key,
                l4,
                model,
                l_fb0,
                fb_prov,
                l_fb1,
                fb_model,
                l_fb2,
                fb_base,
                l_fb3,
                fb_key,
                l_prompt,
                prompt,
                prompt_warn,
                hint,
                l5,
                hk_mod,
                plus,
                hk_key,
                always,
                lmr,
                maxrec,
                autostart,
                s2t,
                toggle,
                l_lang,
                lang,
                save,
                cancel,
            ] {
                apply(h);
            }

            // Load current config; match api_base to a preset when possible.
            let cfg = config::load();
            let cur_base = cfg.api_base.trim_end_matches('/').to_lowercase();
            let idx = PROVIDERS
                .iter()
                .position(|(_, b, _, _)| !b.is_empty() && b.to_lowercase() == cur_base)
                .unwrap_or(PROVIDERS.len() - 1) as i32;
            for (name, _, _, _) in PROVIDERS {
                let wide = winutil::to_wide(name);
                let _ = SendMessageW(prov, 0x0143, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                // CB_ADDSTRING
            }
            let _ = SendMessageW(prov, 0x014E, WPARAM(idx as usize), LPARAM(0)); // CB_SETCURSEL
            apply_provider(hwnd, idx);
            if !cfg.api_base.trim().is_empty() {
                set_ctl(hwnd, IDC_BASE, &cfg.api_base);
            }
            if !cfg.model.trim().is_empty() {
                set_ctl(hwnd, IDC_MODEL, cfg.model.trim());
            }
            if !cfg.api_key.trim().is_empty() {
                set_ctl(hwnd, IDC_KEY, &cfg.api_key);
            }
            // Fallback provider: preset list, selected by matching the saved
            // fallback endpoint; then restore any user-typed values.
            let fb_base_saved = cfg.fallback_api_base.trim_end_matches('/').to_lowercase();
            let fb_idx = PROVIDERS
                .iter()
                .position(|(_, b, _, _)| !b.is_empty() && b.to_lowercase() == fb_base_saved)
                .unwrap_or(PROVIDERS.len() - 1) as i32;
            for (name, _, _, _) in PROVIDERS {
                let wide = winutil::to_wide(name);
                let _ = SendMessageW(fb_prov, 0x0143, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                // CB_ADDSTRING
            }
            let _ = SendMessageW(fb_prov, 0x014E, WPARAM(fb_idx as usize), LPARAM(0)); // CB_SETCURSEL
            apply_fb_provider(hwnd, fb_idx);
            if !cfg.fallback_model.trim().is_empty() {
                set_ctl(hwnd, IDC_FB_MODEL, cfg.fallback_model.trim());
            }
            if !cfg.fallback_api_base.trim().is_empty() {
                set_ctl(hwnd, IDC_FB_BASE, &cfg.fallback_api_base);
            }
            if !cfg.fallback_api_key.trim().is_empty() {
                set_ctl(hwnd, IDC_FB_KEY, &cfg.fallback_api_key);
            }
            set_ctl(hwnd, IDC_PROMPT, cfg.stt_prompt.trim());
            let _ = SendMessageW(
                GetDlgItem(hwnd, IDC_TOGGLE).unwrap_or_default(),
                0x00F1,
                WPARAM(cfg.toggle_mode as usize * 2),
                LPARAM(0),
            );

            // Hotkey combos (macOS "cmd" shows as Win; parser maps them together).
            let mod_disp = if cfg.hotkey_modifier.eq_ignore_ascii_case("cmd") {
                "Win"
            } else {
                &cfg.hotkey_modifier
            };
            fill_combo(hwnd, IDC_HK_MOD, HK_MODIFIERS, mod_disp);
            fill_combo(hwnd, IDC_HK_KEY, HK_KEYS, &cfg.hotkey_key);
            let lang_idx = match cfg.ui_lang.as_str() {
                "en" => 1,
                "zh-hk" => 2,
                _ => 0,
            };
            fill_combo(hwnd, IDC_LANG, crate::ui::t().lang_opts, "");
            let _ = SendMessageW(
                GetDlgItem(hwnd, IDC_LANG).unwrap_or_default(),
                0x014E, // CB_SETCURSEL
                WPARAM(lang_idx as usize),
                LPARAM(0),
            );
            set_ctl(hwnd, IDC_MAXREC, &cfg.max_recording_secs.to_string());
            let _ = SendMessageW(
                GetDlgItem(hwnd, IDC_ALWAYS).unwrap_or_default(),
                0x00F1,                                         // BM_SETCHECK
                WPARAM(cfg.bubble_always_visible as usize * 2), // BST_CHECKED
                LPARAM(0),
            );
            let _ = SendMessageW(
                GetDlgItem(hwnd, IDC_AUTOSTART).unwrap_or_default(),
                0x00F1,
                WPARAM(winutil::autostart_command().is_some() as usize * 2),
                LPARAM(0),
            );
            let _ = SendMessageW(
                GetDlgItem(hwnd, IDC_S2T).unwrap_or_default(),
                0x00F1,
                WPARAM(cfg.convert_to_traditional as usize * 2),
                LPARAM(0),
            );
            update_prompt_warn(hwnd);
            // App icon: small = title bar, big = Alt-Tab.
            let icon_big = winutil::load_icon_sized(APP_ICO, 32);
            let icon_small = winutil::load_icon_sized(APP_ICO, 16);
            let _ = SendMessageW(hwnd, 0x0080, WPARAM(0), LPARAM(icon_small.0 as isize)); // WM_SETICON ICON_SMALL
            let _ = SendMessageW(hwnd, 0x0080, WPARAM(1), LPARAM(icon_big.0 as isize)); // WM_SETICON ICON_BIG
            let _ = SetFocus(key);
            LRESULT(0)
        },
        // WM_CTLCOLORSTATIC (0x0138): gray text for hint + prompt warning.
        0x0138 => unsafe {
            let ctl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
            let id = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                ctl_hwnd,
                WINDOW_LONG_PTR_INDEX(-12), // GWL_ID
            ) as i32;
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            if id == IDC_HINT || id == IDC_PROMPT_WARN {
                let _ = SetTextColor(hdc, COLORREF(0x006E6E6E));
                let _ = SetBkMode(hdc, TRANSPARENT);
            }
            LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
        },
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as i32;
            match (id, code) {
                (IDC_PROVIDER, 1) => {
                    // CBN_SELCHANGE: load the chosen provider preset.
                    unsafe {
                        if let Ok(cb) = GetDlgItem(hwnd, IDC_PROVIDER) {
                            let sel = SendMessageW(cb, 0x0147, WPARAM(0), LPARAM(0)).0; // CB_GETCURSEL
                            if sel >= 0 {
                                apply_provider(hwnd, sel as i32);
                            }
                        }
                    }
                    update_prompt_warn(hwnd);
                    LRESULT(0)
                }
                (IDC_FB_PROVIDER, 1) => {
                    // CBN_SELCHANGE: load the preset into the fallback
                    // endpoint and model rows.
                    unsafe {
                        if let Ok(cb) = GetDlgItem(hwnd, IDC_FB_PROVIDER) {
                            let sel = SendMessageW(cb, 0x0147, WPARAM(0), LPARAM(0)).0; // CB_GETCURSEL
                            if sel >= 0 {
                                apply_fb_provider(hwnd, sel as i32);
                            }
                        }
                    }
                    LRESULT(0)
                }
                // Model selected or typed, base URL edited: the warning
                // depends on both (OpenRouter + file model ⇒ prompt ignored).
                (IDC_MODEL, 1) | (IDC_MODEL, 5) | (IDC_BASE, 768) => {
                    update_prompt_warn(hwnd);
                    LRESULT(0)
                }
                (IDC_SAVE, 0) => {
                    on_save(hwnd);
                    LRESULT(0)
                }
                (IDC_CANCEL, 0) => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    LRESULT(0)
                }
                _ => LRESULT(0),
            }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            OPEN.with(|o| *o.borrow_mut() = None);
            if STANDALONE.with(|s| *s.borrow()) {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn checkbox_checked(hwnd: HWND, id: i32) -> bool {
    unsafe {
        match GetDlgItem(hwnd, id) {
            Ok(h) => {
                let r = SendMessageW(h, 0x00F0, WPARAM(0), LPARAM(0)); // BM_GETCHECK
                r.0 == 1 // BST_CHECKED
            }
            Err(_) => false,
        }
    }
}

fn on_save(hwnd: HWND) {
    // First-time setup? (key was empty before this save) — afterwards we
    // nudge the user to try the hotkey right away.
    let first_setup = config::load().api_key.trim().is_empty();
    let key = read_ctl(hwnd, IDC_KEY);
    let model = read_ctl(hwnd, IDC_MODEL);
    let base = read_ctl(hwnd, IDC_BASE).trim().to_string();
    let prompt = read_ctl(hwnd, IDC_PROMPT);
    let hk_mod = read_ctl(hwnd, IDC_HK_MOD);
    let hk_key = read_ctl(hwnd, IDC_HK_KEY);
    let always = checkbox_checked(hwnd, IDC_ALWAYS);
    let autostart = checkbox_checked(hwnd, IDC_AUTOSTART);
    let s2t = checkbox_checked(hwnd, IDC_S2T);
    let toggle = checkbox_checked(hwnd, IDC_TOGGLE);
    let fb_model = read_ctl(hwnd, IDC_FB_MODEL);
    let fb_base = read_ctl(hwnd, IDC_FB_BASE).trim().to_string();
    let fb_key = read_ctl(hwnd, IDC_FB_KEY);
    let max_secs = read_ctl(hwnd, IDC_MAXREC).trim().parse::<u32>();
    let lang_idx = unsafe {
        SendMessageW(
            GetDlgItem(hwnd, IDC_LANG).unwrap_or_default(),
            0x0147, // CB_GETCURSEL
            WPARAM(0),
            LPARAM(0),
        )
        .0
    };
    let ui_lang = crate::ui::LANG_VALUES
        .get(lang_idx as usize)
        .copied()
        .unwrap_or("auto");
    let max_secs = match max_secs {
        Ok(v) if (5..=3600).contains(&v) => v,
        _ => {
            unsafe {
                let _ = MessageBoxW(
                    hwnd,
                    PCWSTR(winutil::to_wide(crate::ui::t().err_maxrec).as_ptr()),
                    w!("byok-stt"),
                    MB_OK | MB_ICONWARNING,
                );
            }
            return;
        }
    };
    if key.trim().is_empty() {
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(winutil::to_wide(crate::ui::t().err_key_empty).as_ptr()),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    if base.is_empty() || !base.to_lowercase().starts_with("http") {
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(winutil::to_wide(crate::ui::t().err_base).as_ptr()),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    if crate::hotkey::parse_modifier(&hk_mod).is_none() {
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(winutil::to_wide(crate::ui::t().err_hkmod).as_ptr()),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    if crate::hotkey::parse_key(&hk_key).is_none() {
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(winutil::to_wide(crate::ui::t().err_hkkey).as_ptr()),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    let cfg = config::Config {
        api_key: key.trim().to_string(),
        model: {
            let m = model.trim();
            if m.is_empty() {
                config::Config::default().model
            } else {
                m.to_string()
            }
        },
        ui_lang: ui_lang.into(),
        api_base: base,
        stt_prompt: prompt,
        bubble_always_visible: always,
        hotkey_modifier: hk_mod.trim().to_lowercase(),
        hotkey_key: hk_key.trim().to_lowercase(),
        max_recording_secs: max_secs,
        convert_to_traditional: s2t,
        start_with_windows: autostart,
        toggle_mode: toggle,
        fallback_model: fb_model.trim().to_string(),
        fallback_api_base: fb_base,
        fallback_api_key: fb_key,
    };
    if let Err(e) = winutil::set_autostart(autostart) {
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(winutil::to_wide(&crate::ui::t().err_autostart.replace("{e}", &e)).as_ptr()),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    match config::save(&cfg) {
        Ok(()) => unsafe {
            // Live-apply hotkey + bubble changes in the running tray process.
            crate::tray::notify_reload();
            if first_setup && !STANDALONE.with(|st| *st.borrow()) {
                let key_disp = match hk_key.trim().to_lowercase().as_str() {
                    "win" => "Win".to_string(),
                    "space" => "Space".to_string(),
                    other => other.to_uppercase(),
                };
                let mod_disp = match hk_mod.trim().to_lowercase().as_str() {
                    "cmd" => "Win".to_string(),
                    other => {
                        let mut c = other.chars();
                        match c.next() {
                            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                            None => other.to_string(),
                        }
                    }
                };
                crate::tray::balloon_main(
                    crate::ui::t().all_set_title,
                    &crate::ui::t()
                        .all_set_msg
                        .replace("{m}", &mod_disp)
                        .replace("{k}", &key_disp),
                );
            }
            let _ = DestroyWindow(hwnd);
        },
        Err(e) => unsafe {
            let _ = MessageBoxW(
                hwnd,
                PCWSTR(
                    winutil::to_wide(&crate::ui::t().err_save_cfg.replace("{e}", &e.to_string()))
                        .as_ptr(),
                ),
                w!("byok-stt"),
                MB_OK | MB_ICONWARNING,
            );
        },
    }
}

/// Show the "prompt is ignored" warning only when the current
/// provider + model combination cannot honor it (OpenRouter
/// transcription models).
fn update_prompt_warn(hwnd: HWND) {
    let base = read_ctl(hwnd, IDC_BASE);
    let model = read_ctl(hwnd, IDC_MODEL);
    let ignored = base.to_lowercase().contains("openrouter.ai")
        && crate::stt::uses_transcriptions_endpoint(&model);
    unsafe {
        if let Ok(h) = GetDlgItem(hwnd, IDC_PROMPT_WARN) {
            let _ = ShowWindow(h, if ignored { SW_SHOW } else { SW_HIDE });
        }
    }
}
