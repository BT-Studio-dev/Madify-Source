#![cfg_attr(not(test), windows_subsystem = "windows")]
//! Madify: a light browser for Windows 10 and 11. The window, tabs, and all built-in pages are drawn directly by
//! Rust; WebView2 only starts when a site is opened. Windows 7, 8, and 8.1 are not supported.
mod app;
mod crx;
mod engine;
mod gfx;
mod google;
mod icon;
mod inspeksi;
mod lang;
mod media;
mod passwords;
mod scene;
mod shell;
mod store;
mod translate;
mod update;
mod winshim;

use app::{dispatch, drain, key_to_cmd, App, Ev, APP, MAIN, SETTING_TEXT, WM_DRAIN};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData, COPYDATASTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("MadifyJendela");
const POPUP: PCWSTR = w!("MadifySaran");
const MENU: PCWSTR = w!("MadifyMenu");
pub const EXTWIN: PCWSTR = w!("MadifyEkstensi");
const COPY_ID: usize = 0x4d414459;

/// Madify needs Windows 10 or 11. Windows 7, 8, and 8.1 are not supported: WebView2 and the DPI APIs below need
/// Windows 10. `RtlGetVersion` (ntdll, since Windows 2000) tells the truth; `GetVersionEx` lies when the manifest
/// does not list the running Windows.
fn windows_10_or_later() -> bool {
    let mut v = windows::Win32::System::SystemInformation::OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<windows::Win32::System::SystemInformation::OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let _ = unsafe { windows::Wdk::System::SystemServices::RtlGetVersion(&mut v) };
    v.dwMajorVersion >= 10
}

/// Per-monitor DPI APIs were added in Windows 10 (1703). They are loaded at run time so the exe still starts on
/// older Windows and can show a friendly message instead of "Entry Point Not Found" (see `windows_10_or_later`).
/// On Windows 10/11 the real functions are used; the fallbacks only keep the loader happy.
mod dpi {
    use windows::core::{s, w};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SYSTEM_METRICS_INDEX};

    pub unsafe fn system() -> u32 {
        let Ok(lib) = GetModuleHandleW(w!("user32.dll")) else { return 96 };
        let Some(p) = GetProcAddress(lib, s!("GetDpiForSystem")) else { return 96 };
        let f: unsafe extern "system" fn() -> u32 = std::mem::transmute(p);
        f()
    }

    pub unsafe fn window(hwnd: HWND) -> u32 {
        let Ok(lib) = GetModuleHandleW(w!("user32.dll")) else { return system() };
        let Some(p) = GetProcAddress(lib, s!("GetDpiForWindow")) else { return system() };
        let f: unsafe extern "system" fn(HWND) -> u32 = std::mem::transmute(p);
        f(hwnd)
    }

    pub unsafe fn metrics(index: SYSTEM_METRICS_INDEX, dpi: u32) -> i32 {
        let Ok(lib) = GetModuleHandleW(w!("user32.dll")) else { return GetSystemMetrics(index) };
        let Some(p) = GetProcAddress(lib, s!("GetSystemMetricsForDpi")) else { return GetSystemMetrics(index) };
        let f: unsafe extern "system" fn(SYSTEM_METRICS_INDEX, u32) -> i32 = std::mem::transmute(p);
        f(index, dpi)
    }

    pub unsafe fn set_context() {
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 is -4.
        let Ok(lib) = GetModuleHandleW(w!("user32.dll")) else { return };
        let Some(p) = GetProcAddress(lib, s!("SetProcessDpiAwarenessContext")) else { return };
        let f: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(p);
        let _ = f(-4);
    }
}

fn main() {
    if !windows_10_or_later() {
        // A literal, not lang::tr: the translation table is a HashMap whose random keys come from ProcessPrng
        // (bcryptprimitives.dll, Windows 10+), which would crash right here on the old Windows this is for. The
        // interface language is not loaded yet at this point, so this is the English text (see assets/lang.txt).
        fatal("Madify needs Windows 10 or 11. Windows 7, 8, and 8.1 are not supported.");
        return;
    }
    let mut private = false;
    let mut url = None;
    let mut profile: Option<String> = None;
    for a in std::env::args().skip(1) {
        if a == "--private" {
            private = true;
        } else if let Some(p) = a.strip_prefix("--profile=") {
            if !p.is_empty() {
                profile = Some(p.to_string());
            }
        } else if !a.starts_with("--") {
            url = Some(a);
        }
    }
    let dir = store::data_dir_for(profile.as_deref());
    unsafe {
        dpi::set_context();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            fatal(&format!("Folder data tidak bisa dibuat:\n{}\n\n{e}", dir.display()));
            return;
        }
        // One normal window per data folder, so that histories do not overwrite each other.
        let mut h = DefaultHasher::new();
        dir.hash(&mut h);
        let tag = HSTRING::from(format!("Madify-{:016x}", h.finish()));
        if !private {
            let _mutex = CreateMutexW(None, false, &tag); // deliberately kept alive until the process ends
            if GetLastError() == ERROR_ALREADY_EXISTS {
                hand_over(&tag, url);
                return;
            }
        }
        if let Err(e) = run(dir, private, url, &tag) {
            fatal(&format!("Madify gagal dibuka.\n\n{e}"));
        }
    }
}

fn fatal(t: &str) {
    // A plain wide buffer, not HSTRING: on a Windows without combase.dll this message must still show, and
    // allocating an HSTRING goes through combase.
    let wide: Vec<u16> = t.encode_utf16().chain([0]).collect();
    unsafe { MessageBoxW(None, PCWSTR(wide.as_ptr()), w!("Madify"), MB_OK | MB_ICONERROR) };
}

/// Hand the address over to the window that is already open.
unsafe fn hand_over(tag: &HSTRING, url: Option<String>) {
    let mut after = None;
    while let Ok(hwnd) = FindWindowExW(None, after, CLASS, PCWSTR::null()) {
        after = Some(hwnd);
        if GetPropW(hwnd, tag).is_invalid() {
            continue;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        if let Some(u) = &url {
            let c = COPYDATASTRUCT { dwData: COPY_ID, cbData: u.len() as u32, lpData: u.as_ptr() as *mut _ };
            SendMessageW(hwnd, WM_COPYDATA, None, Some(LPARAM(&c as *const _ as isize)));
        }
        return;
    }
}

/// True when Windows uses dark mode for applications.
pub fn system_dark() -> bool {
    let (mut v, mut n) = (1u32, 4u32);
    let _ = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut _ as *mut _),
            Some(&mut n),
        )
    };
    v == 0
}

/// Match the window frame with the application theme (title color: Windows 11 only).
pub unsafe fn frame_mode(hwnd: HWND, dark: bool, bar: u32) {
    let (on, cap) = (BOOL::from(dark), gfx::cr(bar));
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const _ as *const _, 4);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &cap as *const _ as *const _, 4);
    // Bezel-less look: remove the window border line (DWMWA_COLOR_NONE). The resize frame remains but is
    // invisible, so the window can still be resized.
    let none: u32 = 0xFFFF_FFFE;
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as *const _, 4);
}

/// Windows' own menu (right-click in an input box) turns dark or light like Madify. The functions only have
/// ordinals in uxtheme; when they are missing, the menu simply stays as usual.
pub fn menu_mode(dark: bool) {
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::GetProcAddress;
    unsafe {
        let Ok(lib) = GetModuleHandleW(w!("uxtheme.dll")) else { return };
        let (Some(set), Some(flush)) = (GetProcAddress(lib, PCSTR(135 as *const u8)), GetProcAddress(lib, PCSTR(136 as *const u8))) else { return };
        let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set);
        let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
        set(if dark { 2 } else { 3 }); // ForceDark, ForceLight
        flush();
    }
}

unsafe fn run(dir: PathBuf, private: bool, url: Option<String>, tag: &HSTRING) -> windows::core::Result<()> {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    gfx::startup();
    let inst: HINSTANCE = GetModuleHandleW(None)?.into();
    let base = WNDCLASSW {
        hInstance: inst,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        hIcon: LoadIconW(Some(inst), PCWSTR(1 as _)).unwrap_or_default(),
        lpszClassName: CLASS,
        lpfnWndProc: Some(main_proc),
        style: CS_DBLCLKS,
        ..Default::default()
    };
    RegisterClassW(&base);
    RegisterClassW(&WNDCLASSW { lpszClassName: POPUP, lpfnWndProc: Some(popup_proc), style: CS_DROPSHADOW, ..base });
    RegisterClassW(&WNDCLASSW { lpszClassName: MENU, lpfnWndProc: Some(menu_proc), style: CS_DROPSHADOW, ..base });
    RegisterClassW(&WNDCLASSW { lpszClassName: EXTWIN, lpfnWndProc: Some(ext_proc), style: CS_DROPSHADOW, ..base });

    let dpi = dpi::system() as i32;
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0), CLASS, w!("Madify"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        CW_USEDEFAULT, CW_USEDEFAULT, 1200 * dpi / 96, 780 * dpi / 96, None, None, Some(inst), None,
    )?;
    MAIN.set(hwnd);
    if !private {
        let _ = SetPropW(hwnd, tag, Some(HANDLE(1 as _)));
    }
    let edit = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("EDIT"), None, WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        0, 0, 10, 10, Some(hwnd), Some(HMENU(1 as _)), Some(inst), None,
    )?;
    let popup = CreateWindowExW(
        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, POPUP, None, WS_POPUP, 0, 0, 10, 10, Some(hwnd), None, Some(inst), None,
    )?;
    let menu = CreateWindowExW(
        WS_EX_TOOLWINDOW, MENU, None, WS_POPUP, 0, 0, 10, 10, Some(hwnd), None, Some(inst), None,
    )?;
    let round = DWMWCP_ROUND;
    for w in [popup, menu] {
        let _ = DwmSetWindowAttribute(w, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, 4);
    }
    let app = App::new(hwnd, edit, popup, menu, dir, private, dpi::window(hwnd));
    APP.set(Some(app));
    // A tab has to exist first: ShowWindow triggers WM_SIZE immediately.
    APP.with_borrow_mut(|a| a.as_mut().unwrap().start(url));
    let big = APP.with_borrow_mut(|a| a.as_mut().unwrap().saved_place()).is_some_and(|p| {
        let r = RECT { left: p.0, top: p.1, right: p.2, bottom: p.3 };
        // The monitor may have been unplugged: the title bar must stay reachable.
        let bar = RECT { bottom: r.top + 40, ..r };
        if r.right - r.left < 200 || r.bottom - r.top < 200 || MonitorFromRect(&bar, MONITOR_DEFAULTTONULL).is_invalid() {
            return false;
        }
        let wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, showCmd: SW_HIDE.0 as u32, rcNormalPosition: r, ..Default::default() };
        let _ = SetWindowPlacement(hwnd, &wp);
        p.4
    });
    // Apply WM_NCCALCSIZE: the default title bar disappears and the tab bar moves to the top.
    let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    let _ = ShowWindow(hwnd, if big { SW_SHOWMAXIMIZED } else { SW_SHOWDEFAULT });
    drain();
    SetTimer(Some(hwnd), 1, 5000, None);

    let mut m = MSG::default();
    while GetMessageW(&mut m, None, 0, 0).0 > 0 {
        if !pre_translate(&m, hwnd, edit) {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    app::release_downloads();
    Ok(())
}

/// Keyboard shortcuts and special keys of the address box. True when the message has been handled.
unsafe fn pre_translate(m: &MSG, hwnd: HWND, edit: HWND) -> bool {
    // Ctrl+Backspace deletes one word in every input box. The Win32 EDIT control would insert a box character
    // instead.
    let down = |k: VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
    if m.message == WM_KEYDOWN && m.wParam.0 == VK_BACK.0 as usize && down(VK_CONTROL) && !down(VK_MENU) && is_edit(m.hwnd) {
        delete_word(m.hwnd);
        return true;
    }
    // Enter and Esc in a dialog's input box apply to the dialog, not to the box.
    let key = VIRTUAL_KEY(m.wParam.0 as u16);
    if m.message == WM_KEYDOWN && m.hwnd != edit && matches!(key, VK_RETURN | VK_ESCAPE) && is_edit(m.hwnd) {
        dispatch(Ev::PopKey(key.0));
        return true;
    }
    if m.hwnd != hwnd && m.hwnd != edit {
        return false;
    }
    if m.message == WM_LBUTTONDOWN && m.hwnd == edit && GetFocus() != edit {
        dispatch(Ev::Cmd(app::Cmd::FocusUrl));
        return true;
    }
    // The address box's right-click menu is drawn by Madify itself.
    if m.hwnd == edit && (m.message == WM_RBUTTONDOWN || m.message == WM_RBUTTONUP) {
        if m.message == WM_RBUTTONUP {
            dispatch(Ev::EditMenu);
        }
        return true;
    }
    if m.message != WM_KEYDOWN && m.message != WM_SYSKEYDOWN {
        return false;
    }
    let vk = m.wParam.0 as u16;
    if let Some(c) = key_to_cmd(vk) {
        dispatch(Ev::Cmd(c));
        return true;
    }
    if m.hwnd == edit {
        // Ctrl+A: select all text in the address box. The Win32 EDIT control does not do this by itself, so we
        // send EM_SETSEL(0, -1) manually.
        if VIRTUAL_KEY(vk) == VK_A && GetKeyState(VK_CONTROL.0 as i32) < 0 {
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1)));
            return true;
        }
        if VIRTUAL_KEY(vk) == VK_V && GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_SHIFT.0 as i32) < 0 {
            dispatch(Ev::PasteGo);
            return true;
        }
        let ev = match VIRTUAL_KEY(vk) {
            VK_APPS => Ev::EditMenu,
            VK_RETURN if down(VK_CONTROL) => Ev::UrlCom,
            VK_RETURN => Ev::UrlEnter,
            VK_ESCAPE => Ev::UrlEsc,
            VK_DOWN => Ev::UrlArrow(1),
            VK_UP => Ev::UrlArrow(-1),
            _ => return false,
        };
        dispatch(ev);
        return true;
    }
    false
}

/// The direction of an input box follows its content: Arabic is read from the right, web addresses still from the
/// left. Right-aligned when the content is Arabic, or when the whole layout is mirrored.
pub fn edit_side(h: HWND) {
    let mut t = [0u16; 256];
    unsafe {
        let n = GetWindowTextW(h, &mut t).max(0) as usize;
        let text = String::from_utf16_lossy(&t[..n]);
        let read = gfx::starts_right(&text) || text.is_empty() && lang::rtl();
        let mut new = WINDOW_EX_STYLE(0);
        if read {
            new |= WS_EX_RTLREADING;
        }
        if read || lang::rtl() {
            new |= WS_EX_RIGHT;
        }
        let old = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let new = old & !((WS_EX_RIGHT | WS_EX_RTLREADING).0 as isize) | new.0 as isize;
        if new != old {
            SetWindowLongPtrW(h, GWL_EXSTYLE, new);
            let _ = InvalidateRect(Some(h), None, true);
        }
    }
}

unsafe fn is_edit(h: HWND) -> bool {
    let mut b = [0u16; 16];
    let n = GetClassNameW(h, &mut b).max(0) as usize;
    String::from_utf16_lossy(&b[..n]).eq_ignore_ascii_case("edit")
}

/// Delete the selected text, or one word to the left of the cursor. Can be undone with Ctrl+Z.
unsafe fn delete_word(h: HWND) {
    let (mut a, mut b) = (0u32, 0u32);
    SendMessageW(h, 0x00B0 /* EM_GETSEL */, Some(WPARAM(&mut a as *mut _ as usize)), Some(LPARAM(&mut b as *mut _ as isize)));
    if a == b {
        let mut t = vec![0u16; GetWindowTextLengthW(h).max(0) as usize + 1];
        let n = GetWindowTextW(h, &mut t).max(0) as usize;
        let from = word_start(&t[..n], b as usize);
        SendMessageW(h, 0x00B1 /* EM_SETSEL */, Some(WPARAM(from)), Some(LPARAM(b as isize)));
    }
    let none = [0u16];
    SendMessageW(h, 0x00C2 /* EM_REPLACESEL */, Some(WPARAM(1)), Some(LPARAM(none.as_ptr() as isize)));
}

/// Start of the word to the left of `at`: skips spaces, then a run of letters and digits, or of punctuation.
fn word_start(t: &[u16], at: usize) -> usize {
    // 0 = space, 1 = letter or digit (also parts of an emoji), 2 = punctuation.
    let kind = |c: u16| match char::from_u32(c as u32) {
        Some(c) if c.is_whitespace() => 0,
        Some(c) if !c.is_alphanumeric() && c != '_' && c.is_ascii() => 2,
        _ => 1,
    };
    let mut i = at.min(t.len());
    while i > 0 && kind(t[i - 1]) == 0 {
        i -= 1;
    }
    if i > 0 {
        let k = kind(t[i - 1]);
        while i > 0 && kind(t[i - 1]) == k {
            i -= 1;
        }
    }
    i
}

#[cfg(test)]
mod kata {
    #[test]
    fn hapus_satu_kata() {
        let f = |s: &str| {
            let t: Vec<u16> = s.encode_utf16().collect();
            String::from_utf16(&t[..super::word_start(&t, t.len())]).unwrap()
        };
        assert_eq!(f("harga beras"), "harga ");
        assert_eq!(f("harga beras  "), "harga ");
        assert_eq!(f("https://situs.com"), "https://situs.");
        assert_eq!(f("https://"), "https");
        assert_eq!(f("مرحبا بك"), "مرحبا ");
        assert_eq!(f("a 😀"), "a ");
        assert_eq!(f(""), "");
    }
}

fn xy(l: LPARAM) -> (i32, i32) {
    (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32)
}

/// A point in the window, measured from the side where reading begins, like the whole layout.
fn point(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut r) };
    (gfx::side_x(x, 1, r.right), y)
}

fn at_xy(hwnd: HWND, l: LPARAM) -> (i32, i32) {
    let (x, y) = xy(l);
    point(hwnd, x, y)
}

/// Same as `at_xy`, from a screen point.
fn client_xy(hwnd: HWND, l: LPARAM) -> (i32, i32) {
    let (x, y) = xy(l);
    let mut p = POINT { x, y };
    let _ = unsafe { ScreenToClient(hwnd, &mut p) };
    point(hwnd, p.x, p.y)
}

/// Thickness of the invisible frame at the window edges.
unsafe fn frame_px(hwnd: HWND) -> i32 {
    let d = dpi::window(hwnd).max(96);
    dpi::metrics(SM_CYSIZEFRAME, d) + dpi::metrics(SM_CXPADDEDBORDER, d)
}

unsafe fn hit_test(hwnd: HWND, lp: LPARAM) -> u32 {
    let (x, y) = client_xy(hwnd, lp);
    let at = APP.with(|a| a.try_borrow().ok().and_then(|a| a.as_ref().map(|a| a.strip_at(x, y)))).unwrap_or(0);
    let mut r = RECT::default();
    let _ = GetClientRect(hwnd, &mut r);
    let edge = frame_px(hwnd);
    if at != 0 && y < edge * 2 / 3 && !IsZoomed(hwnd).as_bool() {
        let x = gfx::side_x(x, 1, r.right); // the window edges are not mirrored
        return if x < edge * 2 { HTTOPLEFT } else if x > r.right - edge * 2 { HTTOPRIGHT } else { HTTOP };
    }
    match at {
        1 => HTCAPTION,
        2 => HTMAXBUTTON, // makes Windows 11 show the Snap layouts
        _ => HTCLIENT,
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DRAIN => drain(),
        app::WM_SCENE => dispatch(Ev::SceneReady),
        app::WM_LOGIN => dispatch(Ev::LoginDone),
        app::WM_EXT => dispatch(Ev::ExtMsg),
        app::WM_TRANSLATE => dispatch(Ev::TrMsg),
        app::WM_MEDIA => dispatch(Ev::MediaMsg),
        app::WM_SYNC => dispatch(Ev::SyncDone),
        app::WM_UPDATE => dispatch(Ev::Update),
        WM_KEYDOWN => dispatch(Ev::Key(wp.0 as u16)),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            APP.with(|a| {
                if let Ok(mut a) = a.try_borrow_mut() {
                    if let Some(a) = a.as_mut() {
                        a.paint(dc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_CTLCOLOREDIT => return edit_colors(hwnd, msg, wp, lp),
        WM_COMMAND if lp.0 != 0 => {
            let code = (wp.0 >> 16) as u32;
            if code == EN_CHANGE {
                edit_side(HWND(lp.0 as _));
            }
            match code {
                EN_CHANGE if !SETTING_TEXT.get() => dispatch(Ev::UrlTyped),
                EN_KILLFOCUS => dispatch(Ev::UrlBlur),
                _ => {}
            }
        }
        WM_SIZE => dispatch(Ev::Size(wp.0 as u32 == SIZE_MINIMIZED)),
        WM_MOVE => dispatch(Ev::Moved),
        WM_SETFOCUS => dispatch(Ev::Focus),
        WM_TIMER => dispatch(match wp.0 {
            2 => Ev::Anim,
            3 => Ev::DlTick,
            4 => Ev::Peek,
            5 => Ev::SideTick,
            _ => Ev::Tick,
        }),
        WM_SETTINGCHANGE => dispatch(Ev::Theme),
        WM_NCCALCSIZE if wp.0 != 0 => {
            // The left, right, and bottom frame stay with Windows; the top is used by the tab bar.
            let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
            let top = p.rgrc[0].top;
            let r = DefWindowProcW(hwnd, msg, wp, lp);
            let framed = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
            p.rgrc[0].top = top + if framed && IsZoomed(hwnd).as_bool() { frame_px(hwnd) } else { 0 };
            return r;
        }
        WM_NCHITTEST => {
            let r = DefWindowProcW(hwnd, msg, wp, lp);
            return if r.0 as u32 == HTCLIENT { LRESULT(hit_test(hwnd, lp) as isize) } else { r };
        }
        WM_NCMOUSEMOVE => {
            let mut t = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: hwnd, dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut t);
            let (x, y) = client_xy(hwnd, lp);
            dispatch(Ev::MouseMove(x, y, false));
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_NCMOUSELEAVE => {
            dispatch(Ev::MouseLeave);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wp.0 as u32 == HTMAXBUTTON => {
            let (x, y) = client_xy(hwnd, lp);
            dispatch(Ev::MouseDown(x, y, 0));
        }
        WM_NCLBUTTONUP if wp.0 as u32 == HTMAXBUTTON => {
            let (x, y) = client_xy(hwnd, lp);
            dispatch(Ev::MouseUp(x, y));
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            SetCapture(hwnd);
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::MouseDown(x, y, 0));
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::MouseUp(x, y));
        }
        WM_MBUTTONDOWN => {
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::MouseDown(x, y, 1));
        }
        WM_RBUTTONUP => {
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::MouseDown(x, y, 2));
        }
        WM_MOUSEMOVE => {
            let mut t = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut t);
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::MouseMove(x, y, wp.0 & 1 != 0));
        }
        WM_MOUSELEAVE => dispatch(Ev::MouseLeave),
        WM_MOUSEWHEEL => dispatch(Ev::Wheel((wp.0 >> 16) as i16 as i32)),
        // Windows tells the parent window when a mouse button is pressed over a web page.
        WM_PARENTNOTIFY if wp.0 & 0xffff == WM_XBUTTONDOWN as usize && (wp.0 >> 16) & 1 != 0 => {
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::WebBack(x, y));
        }
        WM_XBUTTONUP => {
            dispatch(Ev::Cmd(if (wp.0 >> 16) & 1 != 0 { app::Cmd::Back } else { app::Cmd::Forward }));
            return LRESULT(1);
        }
        WM_DPICHANGED => {
            let r = *(lp.0 as *const RECT);
            dispatch(Ev::Dpi(wp.0 as u32 & 0xffff));
            let _ = SetWindowPos(
                hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        WM_GETMINMAXINFO => {
            let d = app::min_dpi(dpi::window(hwnd).max(96) as i32);
            (*(lp.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 480 * d / 96, y: 360 * d / 96 };
        }
        WM_COPYDATA => {
            let c = &*(lp.0 as *const COPYDATASTRUCT);
            if c.dwData == COPY_ID && !c.lpData.is_null() && c.cbData < 8192 {
                let b = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize);
                app::post(Ev::Go(String::from_utf8_lossy(b).into_owned()));
            }
            return LRESULT(1);
        }
        WM_ENDSESSION => dispatch(Ev::Save),
        WM_CLOSE => dispatch(Ev::Cmd(app::Cmd::Quit)),
        WM_DESTROY => {
            let app = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.take()));
            drop(app);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            APP.with(|a| {
                if let Ok(a) = a.try_borrow() {
                    if let Some(a) = a.as_ref() {
                        a.paint_suggest(dc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SHOWWINDOW if lp.0 == SW_PARENTOPENING.0 as isize => LRESULT(0), // suggestions do not come back
        WM_LBUTTONDOWN => {
            dispatch(Ev::SuggestClick(xy(lp).1));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// The window of our own menus and dialogs. Input boxes use Madify's theme colors, in the main window as well as in
/// dialogs.
unsafe fn edit_colors(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (fg, bg, brush) = app::EDIT_COLORS.get();
    if brush.is_invalid() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let dc = HDC(wp.0 as _);
    SetTextColor(dc, fg);
    SetBkColor(dc, bg);
    LRESULT(brush.0 as isize)
}

unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            APP.with(|a| {
                if let Ok(mut a) = a.try_borrow_mut() {
                    if let Some(a) = a.as_mut() {
                        a.paint_pop(dc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_CTLCOLOREDIT => return edit_colors(hwnd, msg, wp, lp),
        WM_MOUSEMOVE => {
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::PopMove(x, y));
        }
        WM_COMMAND if lp.0 != 0 && (wp.0 >> 16) as u32 == EN_CHANGE => edit_side(HWND(lp.0 as _)),
        WM_LBUTTONUP => {
            let (x, y) = at_xy(hwnd, lp);
            dispatch(Ev::PopClick(x, y));
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            // With the mouse captured, a click outside the menu closes it (like a native Windows menu).
            let (x, y) = at_xy(hwnd, lp);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            if x < 0 || y < 0 || x >= rc.right || y >= rc.bottom {
                dispatch(Ev::PopKey(VK_ESCAPE.0));
            }
        }
        WM_CAPTURECHANGED => dispatch(Ev::PopKey(VK_ESCAPE.0)),
        WM_KEYDOWN => dispatch(Ev::PopKey(wp.0 as u16)),
        WM_ACTIVATE if wp.0 & 0xffff == 0 => dispatch(Ev::PopBlur),
        WM_CLOSE => dispatch(Ev::PopKey(VK_ESCAPE.0)),
        // Windows hides this window together with a minimized Madify and shows it again afterwards, even when the
        // menu was closed in between. That left an empty window on top that took every click.
        WM_SHOWWINDOW if lp.0 == SW_PARENTOPENING.0 as isize && !app::POP_OPEN.get() => {}
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

/// An extension's small window: its content belongs to the web engine, and it closes when it loses focus.
unsafe extern "system" fn ext_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_ACTIVATE && wp.0 & 0xffff == 0 || msg == WM_CLOSE {
        app::post(Ev::Ext(app::ExtEv::Blur(hwnd.0 as isize)));
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// Dialog for choosing a wallpaper image.
pub fn pick_image(owner: HWND) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let title = HSTRING::from(lang::tr("Pilih wallpaper"));
    let filter: Vec<u16> = "JPG, PNG, BMP\0*.jpg;*.jpeg;*.png;*.bmp\0\0".encode_utf16().collect();
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut o) }.as_bool() {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&buf[..n]).into())
}

/// Dialog for HTML bookmark files, to open or save.
fn marks_dialog(owner: HWND, title: &str, save: bool) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    if save {
        for (d, c) in buf.iter_mut().zip("bookmarks.html".encode_utf16()) {
            *d = c;
        }
    }
    let title = HSTRING::from(title);
    let filter: Vec<u16> = "HTML\0*.html;*.htm\0\0".encode_utf16().collect();
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: w!("html"),
        Flags: OFN_NOCHANGEDIR | OFN_HIDEREADONLY | if save { OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    if !unsafe { if save { GetSaveFileNameW(&mut o) } else { GetOpenFileNameW(&mut o) } }.as_bool() {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&buf[..n]).into())
}

/// Dialog for where to save a download, starting from a suggested path. `over`: ask before replacing a file.
pub fn save_file_as(owner: HWND, start: &std::path::Path, over: bool) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    let mut buf = [0u16; 4096];
    for (d, c) in buf[..4095].iter_mut().zip(start.as_os_str().encode_wide()) {
        *d = c;
    }
    let ext = start.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    let all = lang::tr("Semua berkas");
    let kind = if ext.is_empty() { String::new() } else { format!("{}\0*.{ext}\0", ext.to_uppercase()) };
    let filter: Vec<u16> = format!("{kind}{all}\0*.*\0\0").encode_utf16().collect();
    let (title, ext) = (HSTRING::from(lang::tr("Simpan sebagai")), HSTRING::from(ext));
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(ext.as_ptr()),
        Flags: OFN_NOCHANGEDIR | OFN_HIDEREADONLY | OFN_PATHMUSTEXIST | if over { OFN_OVERWRITEPROMPT } else { OPEN_FILENAME_FLAGS(0) },
        ..Default::default()
    };
    if !unsafe { GetSaveFileNameW(&mut o) }.as_bool() {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&buf[..n]).into())
}

pub fn pick_marks(owner: HWND) -> Option<PathBuf> {
    marks_dialog(owner, lang::tr("Impor bookmark"), false)
}

pub fn save_marks_as(owner: HWND) -> Option<PathBuf> {
    marks_dialog(owner, lang::tr("Ekspor bookmark"), true)
}

// Written out here so that one more library feature does not have to be built.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, size: usize) -> *mut std::ffi::c_void;
    fn GlobalFree(h: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn GlobalLock(h: *mut std::ffi::c_void) -> *const u16;
    fn GlobalUnlock(h: *mut std::ffi::c_void) -> i32;
    fn GlobalSize(h: *mut std::ffi::c_void) -> usize;
}

const CF_TEXT16: u32 = 13; // CF_UNICODETEXT

pub fn clip_has_text() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_TEXT16) }.is_ok()
}

/// Text on the clipboard; empty when there is none or another application is using it.
pub fn clip_text(owner: HWND) -> String {
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return String::new();
        }
        let mut out = String::new();
        if let Ok(h) = GetClipboardData(CF_TEXT16) {
            let g = h.0;
            let p = GlobalLock(g);
            if !p.is_null() {
                // The length comes from the memory size: text from other applications does not always end with a
                // zero.
                let all = std::slice::from_raw_parts(p, GlobalSize(g) / 2);
                let n = all.iter().position(|c| *c == 0).unwrap_or(all.len());
                out = String::from_utf16_lossy(&all[..n]);
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

/// Put text on the clipboard.
pub fn set_clip(owner: HWND, text: &str) -> bool {
    let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return false;
        }
        let g = GlobalAlloc(2 /* GMEM_MOVEABLE */, t.len() * 2);
        let p = if g.is_null() { std::ptr::null() } else { GlobalLock(g) };
        let mut ok = false;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(t.as_ptr(), p as *mut u16, t.len());
            let _ = GlobalUnlock(g);
            // Once this succeeds, the memory belongs to Windows.
            ok = EmptyClipboard().is_ok() && SetClipboardData(CF_TEXT16, Some(HANDLE(g))).is_ok();
        }
        if !ok && !g.is_null() {
            GlobalFree(g);
        }
        let _ = CloseClipboard();
        ok
    }
}

/// Folder dialog. None when canceled.
pub fn pick_folder(owner: HWND, title: &str) -> windows::core::Result<Option<PathBuf>> {
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        d.SetTitle(&HSTRING::from(title))?;
        match d.Show(Some(owner)) {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            r => r?,
        }
        let p = d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        Ok(path.map(PathBuf::from))
    }
}

/// Dialog for choosing a `.crx` extension file to install manually.
pub fn pick_crx(owner: HWND) -> Option<PathBuf> {
    pick_file(owner, lang::tr("Pilih berkas ekstensi (.crx)"), "Ekstensi Chrome (.crx)\0*.crx\0\0")
}

pub fn pick_csv(owner: HWND) -> Option<PathBuf> {
    pick_file(owner, lang::tr("Impor kata sandi"), "CSV\0*.csv\0\0")
}

fn pick_file(owner: HWND, title: &str, filter: &str) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let title = HSTRING::from(title);
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut o) }.as_bool() {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&buf[..n]).into())
}
