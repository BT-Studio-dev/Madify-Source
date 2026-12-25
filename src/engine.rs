//! The web engine: Windows' built-in WebView2, controlled through COM. Callbacks here never touch the application
//! state directly; everything goes through `post`.
use crate::app::{key_to_cmd, post, Ev, ExtEv};
use crate::gfx::Image;
use crate::store::{is_blocked, BLOCKED};
use std::cell::Cell;
use std::path::PathBuf;
use std::path::Path;
use windows::Win32::System::Com::IStream;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, HWND, RECT};
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Threading::*;

thread_local! {
    pub static ADBLOCK: Cell<bool> = const { Cell::new(true) };
    /// Dark theme, and the background color before the first page appears.
    pub static LOOK: Cell<(bool, u32)> = const { Cell::new((true, 0)) };
    /// Media waits for the user to touch the page (see `STILL_JS`).
    pub static STILL: Cell<bool> = const { Cell::new(false) };
    /// Every download waits until the user has chosen where to save it.
    pub static ASK: Cell<bool> = const { Cell::new(false) };
    /// Sites without a dark mode are darkened.
    pub static NIGHT: Cell<bool> = const { Cell::new(false) };
    /// Target language for translation, and whether quick translation of selected text is on.
    static TR_CFG: std::cell::RefCell<(String, bool)> = const { std::cell::RefCell::new((String::new(), false)) };
    static DNS_ON: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    pub static BLOCK_COUNT: Cell<u64> = const { Cell::new(0) };
}

pub fn set_translate_cfg(lang: &str, quick: bool) {
    TR_CFG.with(|c| *c.borrow_mut() = (lang.into(), quick));
}

/// Tab number of an extension's small window, which is not a tab.
pub const POP_ID: u64 = u64::MAX;

pub type Env = ICoreWebView2Environment;
type Res<T> = windows::core::Result<T>;

fn read(f: impl FnOnce(*mut PWSTR) -> Res<()>) -> String {
    let mut p = PWSTR::null();
    if f(&mut p).is_ok() {
        take_pwstr(p)
    } else {
        String::new()
    }
}

fn flag(f: impl FnOnce(*mut BOOL) -> Res<()>) -> bool {
    let mut b = BOOL(0);
    f(&mut b).is_ok() && b.as_bool()
}

/// The entire content of an IStream, for saving site logos to disk.
pub fn stream_bytes(s: &IStream) -> Vec<u8> {
    let mut out = Vec::new();
    unsafe {
        let _ = s.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None);
        let mut buf = [0u8; 8192];
        loop {
            let mut got = 0u32;
            let _ = s.Read(buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, Some(&mut got));
            if got == 0 || out.len() > 2_000_000 {
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
        }
    }
    out
}

/// The engine reads the DNS choice from its "Local State" file at startup, so it is written before that. The file
/// is only touched when the choice really changed and the old engine has completely stopped.
fn write_dns(root: &Path, url: &str) -> bool {
    let file = root.join("Local State");
    let old: Option<serde_json::Value> = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if old.is_none() && url.is_empty() {
        return true;
    }
    let want = serde_json::json!({ "mode": if url.is_empty() { "automatic" } else { "secure" }, "templates": url });
    let now = old.as_ref().and_then(|v| v.get("dns_over_https"));
    if now == Some(&want) || now.is_none() && url.is_empty() {
        return true;
    }
    let end = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while root.join("lockfile").exists() {
        if std::time::Instant::now() > end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    // Read again: an engine that just stopped may have written its last state.
    let mut v: serde_json::Value =
        std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}));
    let Some(o) = v.as_object_mut() else { return false };
    o.insert("dns_over_https".into(), want);
    let tmp = root.join("Local State.madify");
    std::fs::create_dir_all(root).is_ok() && std::fs::write(&tmp, v.to_string()).is_ok() && std::fs::rename(&tmp, &file).is_ok()
}

/// The DoH address used by the running engine.
pub fn dns_active() -> String {
    DNS_ON.with(|d| d.borrow().clone())
}

/// Title and explanation for a page that could not be opened. None when the navigation was merely canceled (for
/// example because it became a download) or the site sent its own error page.
pub fn why_failed(code: i32) -> Option<(&'static str, &'static str)> {
    match COREWEBVIEW2_WEB_ERROR_STATUS(code) {
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => Some(("Alamat ini tidak ditemukan", "Periksa ejaannya, koneksi internet, atau pilihan DNS")),
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => Some(("Situs ini terlalu lama menjawab", "Coba lagi sebentar lagi")),
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => Some(("Koneksi ke situs ini tidak aman", "Sertifikatnya bermasalah, jadi Madify tidak membukanya")),
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        | COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED
        | COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR => Some(("Situs ini tidak bisa dihubungi", "Periksa koneksi internet, lalu coba lagi")),
        _ => None,
    }
}

/// `grab`: id of the extension allowed to capture tab audio, or empty. The engine accepts only one.
/// `lean`: do not store the web cache on disk. `soft`: draw without the graphics card.
pub fn create_env(dir: &Path, dns: &str, grab: &str, lean: bool, soft: bool) -> Res<()> {
    if write_dns(&dir.join("mesin").join("EBWebView"), dns) {
        DNS_ON.with(|d| *d.borrow_mut() = dns.into());
    }
    crate::inspeksi::prepare(&dir.join("mesin").join("EBWebView"));
    let opts = CoreWebView2EnvironmentOptions::default();
    unsafe {
        // The disk cache is limited to 100 MB; tabs from the same site share one process.
        // BackForwardCache: Back/Forward shows a page still intact in memory, without reloading. Limited to two
        // pages per tab for three minutes to keep RAM use low.
        // mse-*: at most 60 MB of already played video is kept, instead of 150 MB.
        let mut args = "--process-per-site --mse-video-buffer-size-limit-mb=60 --mse-audio-buffer-size-limit-mb=6 --disable-features=msWebOOUI,msPdfOOUI --enable-features=BackForwardCache,BackForwardCacheSize:cache_size/2/foreground_cache_size/2,BackForwardCacheTimeToLiveControl:time_to_live_seconds/180".to_string();
        if let Ok(extra) = std::env::var("MADIFY_ARGS") {
            args = extra; // for comparing engine settings
        }
        // A size of 1 byte: nothing fits, so only the memory cache remains.
        args.push_str(if lean { " --disk-cache-size=1 --media-cache-size=1 --disable-gpu-shader-disk-cache" } else { " --disk-cache-size=104857600" });
        if soft {
            args.push_str(" --disable-gpu");
        }
        if !grab.is_empty() {
            args.push_str(&format!(" --allowlisted-extension-id={grab}"));
        }
        opts.set_additional_browser_arguments(args);
        opts.set_language(crate::lang::code().into());
        opts.set_scroll_bar_style(COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY);
        opts.set_are_browser_extensions_enabled(true);
        let opts: ICoreWebView2EnvironmentOptions = opts.into();
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(dir.join("mesin").as_path()),
            &opts,
            &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|hr, env| {
                post(Ev::EnvReady(hr.and_then(|_| env.ok_or_else(|| E_POINTER.into()))));
                Ok(())
            })),
        )
    }
}

pub fn create_view(env: &Env, hwnd: HWND, id: u64, private: bool) -> Res<()> {
    let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, c| {
        post(Ev::ViewReady(id, hr.and_then(|_| c.ok_or_else(|| E_POINTER.into()))));
        Ok(())
    }));
    unsafe {
        let env10: ICoreWebView2Environment10 = env.cast()?;
        let opts = env10.CreateCoreWebView2ControllerOptions()?;
        opts.SetIsInPrivateModeEnabled(private)?;
        env10.CreateCoreWebView2ControllerWithOptions(hwnd, &opts, &done)
    }
}

/// A download held back until the user has chosen where to save it.
pub struct DlAsk {
    tab: u64,
    args: ICoreWebView2DownloadStartingEventArgs,
    hold: ICoreWebView2Deferral,
    op: ICoreWebView2DownloadOperation,
    /// The name and folder suggested by the engine.
    pub path: PathBuf,
}

impl DlAsk {
    /// Start the download at `to`, or cancel it.
    pub fn answer(self, to: Option<&Path>) {
        unsafe {
            let ok = match to {
                Some(p) => self.args.SetResultFilePath(&HSTRING::from(p)).and_then(|_| dl_begin(self.tab, &self.op)),
                None => self.args.SetCancel(true),
            };
            if ok.is_err() {
                let _ = self.args.SetCancel(true);
            }
            let _ = self.hold.Complete();
        }
    }
}

/// Report a new download, and later whether it is still running.
fn dl_begin(id: u64, op: &ICoreWebView2DownloadOperation) -> Res<()> {
    post(Ev::Download(id, 1));
    post(Ev::DlNew(id, op.clone()));
    let running = Cell::new(true);
    let changed = StateChangedEventHandler::create(Box::new(move |op, _| {
        let mut s = COREWEBVIEW2_DOWNLOAD_STATE::default();
        if let Some(op) = op {
            unsafe { op.State(&mut s)? };
        }
        let now = s == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
        if running.replace(now) != now {
            post(Ev::Download(id, if now { 1 } else { -1 }));
        }
        Ok(())
    }));
    unsafe { op.add_StateChanged(&changed, &mut 0) }
}

/// Call a DevTools command on the page, or in the frame `session` when it is not empty.
fn devtools(web: &ICoreWebView2, session: &str, method: &str, args: serde_json::Value, then: impl FnOnce(Option<serde_json::Value>) + 'static) {
    let then = Cell::new(Some(then));
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |hr, r| {
        if let Some(f) = then.take() {
            f(hr.ok().and_then(|_| serde_json::from_str(&r).ok()));
        }
        Ok(())
    }));
    let (method, args) = (HSTRING::from(method), HSTRING::from(args.to_string()));
    let _ = unsafe {
        match web.cast::<ICoreWebView2_11>() {
            Ok(w) if !session.is_empty() => w.CallDevToolsProtocolMethodForSession(&HSTRING::from(session), &method, &args, &done),
            _ => web.CallDevToolsProtocolMethod(&method, &args, &done),
        }
    };
}

/// Name of the function used by `assets/skrip.js`.
const RUN: &str = "madifyJalan";
const READY: &str = "https://madify.invalid/siap";

fn bind_scripts(web: &ICoreWebView2, session: &str, names: &[String]) {
    for n in names {
        devtools(web, session, "Runtime.addBinding", serde_json::json!({ "name": RUN, "executionContextName": n }), |_| ());
    }
}

/// Report frames from other sites that appear inside `session`.
fn watch_frames(web: &ICoreWebView2, session: &str) {
    let args = serde_json::json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true, "filter": [{ "type": "iframe" }] });
    devtools(web, session, "Target.setAutoAttach", args, |_| ());
}

/// Run script text sent by `assets/skrip.js`: in the sender's isolated world, or on the page in the same frame.
/// Everything is bound to the sender's context, so a script never strays into a page opened afterwards.
fn run_script(web: &ICoreWebView2, session: String, v: &serde_json::Value) {
    use serde_json::json;
    let (Some(ctx), Some(raw)) = (v["executionContextId"].as_i64().filter(|_| v["name"] == RUN), v["payload"].as_str()) else { return };
    let ask: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
    let (Some(id), Some(code)) = (ask["id"].as_i64(), ask["code"].as_str().map(String::from)) else { return };
    let (w, s) = (web.clone(), session.clone());
    let reply = move |r: Option<serde_json::Value>| {
        let bad = r.as_ref().map_or(Some("skrip gagal dijalankan"), |r| {
            let e = &r["exceptionDetails"];
            e["exception"]["description"].as_str().or(e["text"].as_str())
        });
        let js = format!("__madifySkrip.done({id},{})", json!(bad));
        devtools(&w, &s, "Runtime.evaluate", json!({ "expression": js, "contextId": ctx }), |_| ());
    };
    if ask["main"] != true {
        return devtools(web, &session, "Runtime.evaluate", json!({ "expression": code, "contextId": ctx }), reply);
    }
    // From `document` in the isolated world to the same `document` in the page's world.
    let (w, s) = (web.clone(), session.clone());
    devtools(web, &session, "Runtime.evaluate", json!({ "expression": "document", "contextId": ctx }), move |r| {
        let Some(o) = r.and_then(|r| r["result"]["objectId"].as_str().map(String::from)) else { return reply(None) };
        let (w2, s2) = (w.clone(), s.clone());
        devtools(&w, &s, "DOM.describeNode", json!({ "objectId": o }), move |r| {
            let Some(n) = r.and_then(|r| r["node"]["backendNodeId"].as_i64()) else { return reply(None) };
            let (w3, s3) = (w2.clone(), s2.clone());
            devtools(&w2, &s2, "DOM.resolveNode", json!({ "backendNodeId": n }), move |r| {
                let Some(o) = r.and_then(|r| r["object"]["objectId"].as_str().map(String::from)) else { return reply(None) };
                devtools(&w3, &s3, "Runtime.callFunctionOn", json!({ "objectId": o, "functionDeclaration": code }), reply);
            });
        });
    });
}

type Shared = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

pub struct View {
    ctl: ICoreWebView2Controller,
    web: ICoreWebView2,
    pub suspended: bool,
    /// Names of the extensions whose user scripts can already run in this tab.
    armed: Shared,
    /// DevTools sessions of frames from other sites, which live in their own process.
    frames: Shared,
    /// Number of the installed quick translation script, so that it can be removed.
    quick: Slot,
    /// The same, for the script that holds back autoplay.
    still: Slot,
}

type Slot = std::rc::Rc<std::cell::RefCell<String>>;

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ctl.Close();
        }
    }
}

impl View {
    pub fn new(ctl: ICoreWebView2Controller, env: &Env, id: u64) -> Res<Self> {
        let web = unsafe { ctl.CoreWebView2()? };
        let v = Self { ctl, web, suspended: false, armed: Default::default(), frames: Default::default(), quick: Default::default(), still: Default::default() };
        v.hook(env, id)?;
        let _ = v.identity();
        if id != POP_ID && TR_CFG.with(|c| c.borrow().1) {
            v.quick_script();
        }
        v.scheme();
        if id != POP_ID && NIGHT.get() {
            v.night();
        }
        v.paper(LOOK.get().1);
        Ok(v)
    }

    fn hook(&self, env: &Env, id: u64) -> Res<()> {
        let (web, ctl) = (&self.web, &self.ctl);
        let mut t = 0i64;
        let t = &mut t;
        unsafe {
            web.add_DocumentTitleChanged(
                &DocumentTitleChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::Title(id, read(|p| w.DocumentTitle(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        post(Ev::Source(id, read(|p| w.Source(p)), flag(|p| a.IsNewDocument(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, _| {
                    post(Ev::Loading(id));
                    Ok(())
                })),
                t,
            )?;
            web.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, a| {
                    let mut code = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    let ok = a.is_some_and(|a| {
                        let _ = a.WebErrorStatus(&mut code);
                        flag(|p| a.IsSuccess(p))
                    });
                    post(Ev::Loaded(id, ok, code.0));
                    Ok(())
                })),
                t,
            )?;
            web.add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::Nav(id, flag(|p| w.CanGoBack(p)), flag(|p| w.CanGoForward(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_WindowCloseRequested(
                &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                    post(Ev::CloseTab(id));
                    Ok(())
                })),
                t,
            )?;
            web.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::PageFullscreen(id, flag(|p| w.ContainsFullScreenElement(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, a| {
                    let Some(a) = a else { return Ok(()) };
                    if !flag(|p| a.IsUserInitiated(p)) {
                        return a.SetHandled(true); // pop-up without a click: block
                    }
                    // Windows with a specific size (such as Google sign-in) need window.opener, so let WebView2
                    // open them as real windows.
                    if a.WindowFeatures().is_ok_and(|f| flag(|p| f.HasSize(p))) {
                        return Ok(());
                    }
                    a.SetHandled(true)?;
                    post(Ev::OpenTab(id, read(|p| a.Uri(p))));
                    Ok(())
                })),
                t,
            )?;
            if let (Ok(w11), Ok(e9), true) = (web.cast::<ICoreWebView2_11>(), env.cast::<ICoreWebView2Environment9>(), id != POP_ID) {
                w11.add_ContextMenuRequested(
                    &ContextMenuRequestedEventHandler::create(Box::new(move |_, a| {
                        let Some(a) = a else { return Ok(()) };
                        let (on, items) = (a.ContextMenuTarget()?, a.MenuItems()?);
                        let add = |at: u32, label: String, ev: fn(u64, String) -> Ev, text: String| -> Res<()> {
                            let none = None::<&windows::Win32::System::Com::IStream>;
                            let it = e9.CreateContextMenuItem(&HSTRING::from(label.replace('&', "&&")), none, COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND)?;
                            let pick = CustomItemSelectedEventHandler::create(Box::new(move |_, _| {
                                post(ev(id, text.clone()));
                                Ok(())
                            }));
                            it.add_CustomItemSelected(&pick, &mut 0)?;
                            items.InsertValueAtIndex(at, &it)
                        };
                        let text: String = if flag(|p| on.HasSelection(p)) { read(|p| on.SelectionText(p)).into() } else { String::new() };
                        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                        if !text.is_empty() {
                            let mut short: String = text.chars().take(30).collect();
                            if text.chars().count() > 30 {
                                short.push('…');
                            }
                            add(0, crate::lang::trf("Cari “{}” di web", &[&short]), Ev::Search, text.chars().take(500).collect())?;
                        }
                        if flag(|p| on.HasLinkUri(p)) {
                            let url: String = read(|p| on.LinkUri(p)).into();
                            if url.starts_with("http") {
                                add(0, crate::lang::tr("Buka tautan di tab latar belakang").into(), Ev::OpenBack, url)?;
                            }
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            web.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, a| {
                    let mut k = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if let Some(a) = a {
                        a.ProcessFailedKind(&mut k)?;
                        if k == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                            post(Ev::EngineDied);
                        }
                    }
                    Ok(())
                })),
                t,
            )?;
            if let Ok(w2) = web.cast::<ICoreWebView2_2>() {
                let first = Cell::new(true);
                w2.add_DOMContentLoaded(
                    &DOMContentLoadedEventHandler::create(Box::new(move |_, _| {
                        if first.replace(false) {
                            post(Ev::Dom(id));
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            if let Ok(w4) = web.cast::<ICoreWebView2_4>() {
                w4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, a| {
                        let Some(a) = a else { return Ok(()) };
                        let op = a.DownloadOperation()?;
                        // Extension packages (.crx) are not downloaded as files (which often fails): they are
                        // installed directly.
                        let path: String = read(|p| a.ResultFilePath(p)).into();
                        if let Some(cid) = crate::crx::download_id(&dl_url(&op), &path) {
                            a.SetCancel(true)?;
                            post(Ev::InstallCrx(cid));
                            return Ok(());
                        }
                        a.SetHandled(true)?; // the built-in panel is replaced by the Downloads page
                        if ASK.get() {
                            let hold = a.GetDeferral()?;
                            post(Ev::DlAsk(DlAsk { tab: id, args: a, hold, op, path: path.into() }));
                            return Ok(());
                        }
                        dl_begin(id, &op)
                    })),
                    t,
                )?;
            }
            if let Ok(w8) = web.cast::<ICoreWebView2_8>() {
                w8.add_IsDocumentPlayingAudioChanged(
                    &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |w, _| {
                        if let Some(w) = w.and_then(|w| w.cast::<ICoreWebView2_8>().ok()) {
                            post(Ev::Audio(id, flag(|p| w.IsDocumentPlayingAudio(p))));
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            if let Ok(w15) = web.cast::<ICoreWebView2_15>() {
                w15.add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |w, _| {
                        let Some(w) = w.and_then(|w| w.cast::<ICoreWebView2_15>().ok()) else { return Ok(()) };
                        w.GetFavicon(
                            COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
                            &GetFaviconCompletedHandler::create(Box::new(move |_, s| {
                                let (img, bytes) = match s {
                                    Some(s) => (Image::from_stream(&s), stream_bytes(&s)),
                                    None => (None, Vec::new()),
                                };
                                post(Ev::Favicon(id, img, bytes));
                                Ok(())
                            })),
                        )
                    })),
                    t,
                )?;
            }
            // Per-domain filters are matched in the engine process, so ordinary requests are not slowed down.
            for d in BLOCKED {
                for p in [format!("*://{d}/*"), format!("*://*.{d}/*")] {
                    web.AddWebResourceRequestedFilter(&HSTRING::from(p), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
                }
            }
            // Frames from other sites are only covered by the newer kind of filter.
            let watch = |pattern: PCWSTR, what| match web.cast::<ICoreWebView2_22>() {
                Ok(w) => w.AddWebResourceRequestedFilterWithRequestSourceKinds(pattern, what, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL),
                Err(_) => web.AddWebResourceRequestedFilter(pattern, what),
            };
            watch(windows::core::w!("https://madify.invalid/*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            if id != POP_ID {
                // For the media menu: what `<video>` and `<audio>` load, and playlists loaded by scripts.
                watch(windows::core::w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA)?;
                watch(windows::core::w!("*.m3u8*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            }
            let env = env.clone();
            let (names, frames) = (self.armed.clone(), self.frames.clone());
            web.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |w, a| {
                    let Some(a) = a else { return Ok(()) };
                    let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                    a.ResourceContext(&mut ctx)?;
                    let req = a.Request()?;
                    let names = names.borrow();
                    // `assets/skrip.js` has just started in a frame and needs its functions.
                    if !names.is_empty() && read(|p| req.Uri(p)) == READY {
                        if let Some(w) = w {
                            bind_scripts(&w, "", &names);
                            frames.borrow().iter().for_each(|s| bind_scripts(&w, s, &names));
                        }
                        let r = env.CreateWebResourceResponse(None, 204, windows::core::w!("OK"), &HSTRING::from("Cache-Control: no-store"))?;
                        return a.SetResponse(&r);
                    }
                    if ADBLOCK.get()
                        && ctx != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                        && is_blocked(&read(|p| req.Uri(p)))
                    {
                        let r = env.CreateWebResourceResponse(
                            None,
                            403,
                            &HSTRING::from("Blocked"),
                            &HSTRING::new(),
                        )?;
                        a.SetResponse(&r)?;
                        BLOCK_COUNT.set(BLOCK_COUNT.get() + 1);
                        return Ok(());
                    }
                    let media = ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA;
                    if id != POP_ID && (media || read(|p| req.Uri(p)).contains(".m3u8")) {
                        let heads = req.Headers()?;
                        let head = |name| read(|p| heads.GetHeader(name, p));
                        let mut from = head(windows::core::w!("Referer"));
                        if from.is_empty() {
                            from = w.map(|w| read(|p| w.Source(p))).unwrap_or_default();
                        }
                        let (origin, ua) = (head(windows::core::w!("Origin")), head(windows::core::w!("User-Agent")));
                        if let Some(m) = crate::media::classify_request(&read(|p| req.Uri(p)), media, &from, &origin, &ua) {
                            post(Ev::MediaFound(id, m));
                        }
                    }
                    Ok(())
                })),
                t,
            )?;
            if id != POP_ID {
                web.add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |w, a| {
                        let Some(a) = a else { return Ok(()) };
                        let msg = read(|p| a.WebMessageAsJson(p));
                        if msg.contains("\"__madify_add\"") {
                            // The id comes from the tab's address, not from the message: only store pages are
                            // listened to.
                            let at = w.map(|w| read(|p| w.Source(p))).unwrap_or_default();
                            if let Some(ext) = crate::crx::store_id(&at) {
                                post(Ev::InstallCrx(ext.into()));
                            }
                        } else if msg.len() < 1_000_000 && msg.contains("\"__madify_tr\"") {
                            post(Ev::TrReq(id, msg));
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            // Ctrl+wheel and pinching on the page; also fires when the engine changes the zoom after a navigation.
            ctl.add_ZoomFactorChanged(
                &ZoomFactorChangedEventHandler::create(Box::new(move |_, _| {
                    post(Ev::Zoomed(id));
                    Ok(())
                })),
                t,
            )?;
            ctl.add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, a| {
                    let Some(a) = a else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    a.KeyEventKind(&mut kind)?;
                    if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                        && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                    {
                        return Ok(());
                    }
                    let mut vk = 0;
                    a.VirtualKey(&mut vk)?;
                    if let Some(cmd) = key_to_cmd(vk as u16) {
                        a.SetHandled(true)?;
                        post(Ev::Cmd(cmd));
                    }
                    Ok(())
                })),
                t,
            )?;
        }
        Ok(())
    }

    /// Madify introduces itself as Madify, not Edge: the Edg/ token is removed from the user agent and the brand
    /// list (Sec-CH-UA, navigator.userAgentData) is replaced.
    fn identity(&self) -> Res<()> {
        unsafe {
            let set: ICoreWebView2Settings2 = self.web.Settings()?.cast()?;
            set.SetIsBuiltInErrorPageEnabled(false)?; // replaced by Madify's error page
            // WebView2's built-in password manager: offer to save credentials and fill them in. Its storage is
            // encrypted by the web engine (DPAPI) in the profile; private windows still store nothing. if-let
            // keeps this safe on old WebView2 runtimes.
            if let Ok(s4) = self.web.Settings()?.cast::<ICoreWebView2Settings4>() {
                let _ = s4.SetIsPasswordAutosaveEnabled(true);
                let _ = s4.SetIsGeneralAutofillEnabled(true);
            }
            let ua = read(|p| set.UserAgent(p));
            let ua: Vec<&str> = ua.split(' ').filter(|w| !w.starts_with("Edg")).collect();
            let ua = ua.join(" ");
            set.SetUserAgent(&HSTRING::from(&ua))?;
            let full = version();
            let full = full.split(' ').next().unwrap_or("").to_string();
            let major = full.split('.').next().unwrap_or("");
            // "Google Chrome" is included so that sites (the Chrome Web Store among them) recognize Madify as an
            // ordinary Chromium browser, not as Edge or an unknown browser; "Madify" stays as its real identity.
            let list = |engine: &str, own: &str, other: &str| {
                serde_json::json!([
                    { "brand": "Chromium", "version": engine },
                    { "brand": "Google Chrome", "version": engine },
                    { "brand": "Madify", "version": own },
                    { "brand": "Not_A Brand", "version": other },
                ])
            };
            let me = env!("CARGO_PKG_VERSION");
            // Cross-site frames run in another process, out of reach of the replacement below.
            let fix = BRANDS_JS.replace("$FULL", me).replace("$MAJOR", me.split('.').next().unwrap_or("1"));
            let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
            self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(fix), &done)?;
            // Chrome Web Store: remove the "switch to Chrome" pitches so that Madify's own flow is what shows.
            let d3 = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
            self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(STOREFIX), &d3)?;
            // Ad cleanup for YouTube and Spotify, part of the ad blocker.
            if ADBLOCK.get() {
                let d2 = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
                self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(ADCLEAN), &d2)?;
            }
            let meta = serde_json::json!({
                "userAgent": ua,
                "userAgentMetadata": {
                    "brands": list(major, me.split('.').next().unwrap_or("1"), "99"),
                    "fullVersionList": list(&full, me, "99.0.0.0"),
                    "platform": "Windows",
                    "platformVersion": platform_version(),
                    "architecture": if cfg!(target_arch = "aarch64") { "arm" } else { "x86" },
                    "bitness": "64",
                    "model": "",
                    "mobile": false,
                },
            });
            self.web.CallDevToolsProtocolMethod(windows::core::w!("Emulation.setUserAgentOverride"), &HSTRING::from(meta.to_string()), None)
        }
    }
    /// Sites that support dark mode follow Madify's theme.
    pub fn post_msg(&self, json: &str) {
        let _ = unsafe { self.web.PostWebMessageAsJson(&HSTRING::from(json)) };
    }
    fn translate_js() -> String {
        TR_CFG.with(|c| crate::translate::init_js(&c.borrow().0, c.borrow().1, LOOK.get().0))
    }
    /// Install the translator on this page if it is not there yet, then translate.
    pub fn translate_page(&self, target: &str) {
        let msg = serde_json::json!({ "__madify_tr": true, "cmd": "translate", "tl": crate::translate::valid_target(target) }).to_string();
        let web = self.web.clone();
        let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| unsafe { web.PostWebMessageAsJson(&HSTRING::from(&msg)) }));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(Self::translate_js()), &done) };
    }
    pub fn translate_restore(&self) {
        self.post_msg(r#"{"__madify_tr":true,"cmd":"restore"}"#);
    }
    /// Reinstall the quick translation script for the next pages, or remove it when turned off.
    fn quick_script(&self) {
        self.swap_script(&self.quick, TR_CFG.with(|c| c.borrow().1).then(Self::translate_js), || {});
    }
    /// Hold back or release autoplay, starting with the next page.
    pub fn still_script(&self) {
        self.swap_script(&self.still, STILL.get().then(|| STILL_JS.to_string()), || {});
    }
    /// This tab's first page. When videos are held back, the page waits until the script is registered
    /// (`Ev::First`), because a page opened earlier would not be held.
    pub fn first(&self, id: u64, url: &str) {
        if !STILL.get() || !self.swap_script(&self.still, Some(STILL_JS.to_string()), move || post(Ev::First(id))) {
            self.go(url);
        }
    }
    /// Replace the startup script whose number is recorded in `slot`. `then` is called once the script is
    /// registered; returns false when there was nothing to register.
    fn swap_script(&self, slot: &Slot, js: Option<String>, then: impl Fn() + 'static) -> bool {
        let old = slot.take();
        if !old.is_empty() {
            let _ = unsafe { self.web.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(old)) };
        }
        let Some(js) = js else { return false };
        let slot = slot.clone();
        let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |_, id| {
            slot.replace(id);
            then();
            Ok(())
        }));
        unsafe { self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(js), &done) }.is_ok()
    }
    /// The target language, theme, or quick translation changed: apply it to the open page as well.
    pub fn translate_cfg(&self) {
        self.quick_script();
        let (tl, quick) = TR_CFG.with(|c| c.borrow().clone());
        if quick {
            let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
            let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(Self::translate_js()), &done) };
        }
        let msg = serde_json::json!({ "__madify_tr": true, "cmd": "config", "tl": crate::translate::valid_target(&tl), "quick": quick, "dark": LOOK.get().0 });
        self.post_msg(&msg.to_string());
    }
    pub fn scheme(&self) {
        let v = if LOOK.get().0 { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK } else { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT };
        if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }) {
            let _ = unsafe { p.SetPreferredColorScheme(v) };
        }
    }
    /// Darken sites that have no dark mode of their own, or stop doing so. The open page follows at once.
    pub fn night(&self) {
        let args = if NIGHT.get() { serde_json::json!({ "enabled": true }) } else { serde_json::json!({}) };
        devtools(&self.web, "", "Emulation.setAutoDarkModeOverride", args, |_| ());
    }
    /// Destination folder for downloads. When the folder no longer exists, fall back to Downloads.
    pub fn download_dir(&self, dir: &str) {
        let own = std::env::var("USERPROFILE").map(|p| p + "\\Downloads").unwrap_or_default();
        let dir = if std::path::Path::new(dir).is_dir() { dir } else { &own };
        if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }) {
            let _ = unsafe { p.SetDefaultDownloadFolderPath(&HSTRING::from(dir)) };
        }
    }
    /// Color behind a page that has not been painted yet.
    pub fn paper(&self, rgb: u32) {
        if let Ok(c) = self.ctl.cast::<ICoreWebView2Controller2>() {
            let v = COREWEBVIEW2_COLOR { A: 255, R: (rgb >> 16) as u8, G: (rgb >> 8) as u8, B: rgb as u8 };
            let _ = unsafe { c.SetDefaultBackgroundColor(v) };
        }
    }
    /// The web engine's main process, for waiting until the engine has really stopped.
    pub fn process(&self) -> u32 {
        let mut pid = 0;
        let _ = unsafe { self.web.BrowserProcessId(&mut pid) };
        pid
    }
    pub fn source(&self) -> String {
        read(|p| unsafe { self.web.Source(p) })
    }
    pub fn go(&self, url: &str) -> bool {
        unsafe { self.web.Navigate(&HSTRING::from(url)).is_ok() }
    }
    pub fn back(&self) {
        let _ = unsafe { self.web.GoBack() };
    }
    pub fn forward(&self) {
        let _ = unsafe { self.web.GoForward() };
    }
    pub fn reload(&self) {
        let _ = unsafe { self.web.Reload() };
    }
    pub fn stop(&self) {
        let _ = unsafe { self.web.Stop() };
    }
    pub fn bounds(&self, r: RECT) {
        let _ = unsafe { self.ctl.SetBounds(r) };
    }
    pub fn moved(&self) {
        let _ = unsafe { self.ctl.NotifyParentWindowPositionChanged() };
    }
    pub fn focus(&self) {
        let _ = unsafe { self.ctl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
    }
    pub fn show(&mut self, on: bool) {
        unsafe {
            if on && self.suspended {
                if let Ok(w) = self.web.cast::<ICoreWebView2_3>() {
                    let _ = w.Resume();
                }
                self.memory(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
                self.suspended = false;
            }
            let _ = self.ctl.SetIsVisible(on);
        }
    }
    unsafe fn memory(&self, level: COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_19>() {
            let _ = w.SetMemoryUsageTargetLevel(level);
        }
    }
    /// Freeze the page's scripts and timers, then ask the engine to release memory.
    pub fn suspend(&mut self) {
        unsafe {
            if let Ok(w) = self.web.cast::<ICoreWebView2_3>() {
                let h = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
                self.suspended = w.TrySuspend(&h).is_ok();
            }
            self.memory(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }
    }
    /// Discard script memory left over from loading the page. The web engine puts this off for quite a while; on
    /// YouTube the leftovers are about 60 MB.
    pub fn tidy(&self) {
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("HeapProfiler.collectGarbage"), windows::core::w!("{}"), &done) };
    }
    pub fn mute(&self, on: bool) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_8>() {
            let _ = unsafe { w.SetIsMuted(on) };
        }
    }
    pub fn downloads(&self) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_9>() {
            let _ = unsafe { w.OpenDefaultDownloadDialog() };
        }
    }
    pub fn clear_data(&self) {
        unsafe {
            if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) {
                let _ = p.ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(Box::new(|_| Ok(()))));
            }
        }
    }
    pub fn print(&self) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_16>() {
            let _ = unsafe { w.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER) };
        }
    }
    /// Match the extensions loaded in the engine with the list (id, folder, on, removed). Extensions that are not
    /// on the list are left alone: they belong to the engine.
    pub fn sync_exts(&self, want: Vec<(String, PathBuf, bool, bool)>) {
        let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).and_then(|p| p.cast::<ICoreWebView2Profile7>()) else {
            return;
        };
        let q = p.clone();
        let done = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |hr, list| {
            hr?;
            let Some(list) = list else { return Ok(()) };
            let mut n = 0;
            unsafe { list.Count(&mut n)? };
            let have: Vec<_> = (0..n).filter_map(|i| unsafe { list.GetValueAtIndex(i) }.ok()).map(|e| (read(|p| unsafe { e.Id(p) }), e)).collect();
            for (id, dir, on, gone) in want {
                let old = have.iter().find(|h| h.0 == id).map(|h| h.1.clone());
                match (old, gone) {
                    (Some(e), true) => {
                        let done = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |hr| {
                            if hr.is_ok() {
                                post(Ev::Ext(ExtEv::Gone(id)));
                            }
                            Ok(())
                        }));
                        let _ = unsafe { e.Remove(&done) };
                    }
                    (None, true) => post(Ev::Ext(ExtEv::Gone(id))),
                    (Some(e), false) => {
                        if flag(|p| unsafe { e.IsEnabled(p) }) != on {
                            let _ = unsafe { e.Enable(on, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                        }
                    }
                    (None, false) => {
                        let key = id.clone();
                        let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, e| {
                            let r = hr.and_then(|_| e.ok_or_else(|| E_POINTER.into())).map(|e| {
                                if !on {
                                    let _ = unsafe { e.Enable(false, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                                }
                                on
                            });
                            post(Ev::Ext(ExtEv::Added(id, r)));
                            Ok(())
                        }));
                        if let Err(e) = unsafe { q.AddBrowserExtension(&HSTRING::from(dir.as_path()), &done) } {
                            post(Ev::Ext(ExtEv::Added(key, Err(e))));
                        }
                    }
                }
            }
            Ok(())
        }));
        let _ = unsafe { p.GetBrowserExtensions(&done) };
    }
    /// Reload an extension whose folder content was just replaced. `quiet`: only report failures.
    pub fn reload_ext(&self, id: String, dir: &std::path::Path, on: bool, quiet: bool) {
        let r = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).and_then(|p| p.cast::<ICoreWebView2Profile7>()).and_then(|p| {
            let key = id.clone();
            let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, e| {
                if let (Some(e), false) = (e, on) {
                    let _ = unsafe { e.Enable(false, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                }
                if !quiet || hr.is_err() {
                    post(Ev::Ext(ExtEv::Reloaded(key, hr)));
                }
                Ok(())
            }));
            unsafe { p.AddBrowserExtension(&HSTRING::from(dir), &done) }
        });
        if let Err(e) = r {
            post(Ev::Ext(ExtEv::Reloaded(id, Err(e))));
        }
    }
    /// Give the isolated worlds of the extensions in `names` a function for running script text. Web pages and
    /// other extensions do not see this function.
    pub fn arm_scripts(&self, names: &[String]) {
        let first = self.armed.borrow().is_empty();
        let new: Vec<String> = names.iter().filter(|n| !self.armed.borrow().contains(n)).cloned().collect();
        if new.is_empty() {
            return;
        }
        self.armed.borrow_mut().extend(new.clone());
        if first {
            let _ = self.hear_scripts();
            watch_frames(&self.web, "");
        }
        bind_scripts(&self.web, "", &new);
    }

    fn hear_scripts(&self) -> Res<()> {
        let mut t = 0i64;
        unsafe {
            let run = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Runtime.bindingCalled"))?;
            run.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(|w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        let from = a.cast::<ICoreWebView2DevToolsProtocolEventReceivedEventArgs2>().map(|a| read(|p| a.SessionId(p))).unwrap_or_default();
                        run_script(&w, from, &v);
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            // Frames from other sites live in their own process, so they are prepared one by one as they appear.
            let (names, frames) = (self.armed.clone(), self.frames.clone());
            let sub = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.attachedToTarget"))?;
            sub.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        if let Some(s) = v["sessionId"].as_str() {
                            frames.borrow_mut().push(s.into());
                            watch_frames(&w, s);
                            bind_scripts(&w, s, &names.borrow());
                        }
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            let frames = self.frames.clone();
            let gone = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.detachedFromTarget"))?;
            gone.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, a| {
                    if let Some(a) = a {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        frames.borrow_mut().retain(|s| v["sessionId"] != s.as_str());
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }
        Ok(())
    }

    /// Measure an extension page's content after `wait` milliseconds.
    pub fn measure(&self, wait: u32) {
        let js = format!(
            "new Promise(r=>setTimeout(()=>{{const b=document.body,s=getComputedStyle(b),n=x=>parseFloat(x)||0;\
             r([Math.ceil(Math.max(b.offsetWidth,b.scrollWidth)+n(s.marginLeft)+n(s.marginRight)),\
             Math.ceil(Math.max(b.offsetHeight,b.scrollHeight)+n(s.marginTop)+n(s.marginBottom))])}},{wait}))"
        );
        let ask = serde_json::json!({ "expression": js, "awaitPromise": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap_or_default();
            let v = &v["result"]["value"];
            if let (Some(w), Some(h)) = (v[0].as_i64(), v[1].as_i64()) {
                post(Ev::Ext(ExtEv::Size(w as i32, h as i32)));
            }
            Ok(())
        }));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Move the page's video to a small always-on-top window, or bring it back.
    pub fn pip(&self, id: u64) {
        let ask = serde_json::json!({ "expression": PIP_JS, "userGesture": true, "awaitPromise": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap_or_default();
            post(Ev::Pip(id, v["result"]["value"].as_str() == Some("on"), v["result"]["value"].as_str() == Some("off")));
            Ok(())
        }));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Reader Mode: reduce the page to a clean article column, or restore it.
    pub fn reader(&self, dark: bool) {
        let js = READER_JS.replace("__DARK__", if dark { "1" } else { "0" });
        let ask = serde_json::json!({ "expression": js, "userGesture": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Ask whether this page is a long read that suits Reader Mode.
    pub fn ask_readable(&self, id: u64) {
        // Not ExecuteScript: WebView2 counts that as a user gesture, which would let the site play sound.
        let ask = serde_json::json!({ "expression": READABLE_JS, "returnByValue": true });
        devtools(&self.web, "", "Runtime.evaluate", ask, move |r| {
            post(Ev::Readable(id, r.is_some_and(|r| r["result"]["value"] == true)));
        });
    }
    /// Ask the page which videos and sounds it contains.
    pub fn ask_media(&self, id: u64) {
        let ask = serde_json::json!({ "expression": crate::media::PAGE_JS, "returnByValue": true });
        devtools(&self.web, "", "Runtime.evaluate", ask, move |r| {
            post(Ev::MediaPage(id, r.map(|mut r| r["result"]["value"].take()).unwrap_or_default()));
        });
    }
    /// Cookies this tab would send to `url`, as a `Cookie` header.
    pub fn cookies_for(&self, url: &str, done: impl FnOnce(String) + 'static) {
        let done = std::rc::Rc::new(Cell::new(Some(done)));
        let once = done.clone();
        let answer = GetCookiesCompletedHandler::create(Box::new(move |_, list| {
            let mut out = Vec::new();
            if let Some(list) = list {
                let mut n = 0;
                unsafe { list.Count(&mut n)? };
                for i in 0..n {
                    let c = unsafe { list.GetValueAtIndex(i)? };
                    out.push(format!("{}={}", read(|p| unsafe { c.Name(p) }), read(|p| unsafe { c.Value(p) })));
                }
            }
            if let Some(f) = once.take() {
                f(out.join("; "));
            }
            Ok(())
        }));
        let sent = self.web.cast::<ICoreWebView2_2>().and_then(|w| unsafe { w.CookieManager()?.GetCookies(&HSTRING::from(url), &answer) });
        if sent.is_err() {
            if let Some(f) = done.take() {
                f(String::new());
            }
        }
    }
    pub fn zoom_now(&self) -> f64 {
        let mut z = 1.0;
        let _ = unsafe { self.ctl.ZoomFactor(&mut z) };
        z
    }
    pub fn zoom(&self, step: f64) {
        self.zoom_to(if step == 0.0 { 1.0 } else { (self.zoom_now() + step).clamp(0.3, 4.0) });
    }
    pub fn zoom_to(&self, z: f64) {
        if (self.zoom_now() - z).abs() > 0.004 {
            let _ = unsafe { self.ctl.SetZoomFactor(z) };
        }
    }
}

/// A playing video comes first, then the largest one. Frames from other sites are out of reach.
const READABLE_JS: &str = r#"(()=>{let n=0;for(const p of document.querySelectorAll('p,pre')){const l=(p.textContent||'').trim().length;if(l<140||p.closest('li')||!p.offsetHeight)continue;n+=Math.sqrt(l-140);if(n>20)return true;}return false;})()"#;

/// Hold media until the user touches the page: `play()` is rejected, like Chrome's rule for video with sound, and
/// media started by the `autoplay` attribute is paused at once.
const STILL_JS: &str = r#"(()=>{let on=false;const ok=()=>on||(on=!!navigator.userActivation&&navigator.userActivation.isActive);
for(const n of ['pointerdown','pointerup','keydown'])addEventListener(n,e=>{if(e.isTrusted&&e.key!=='Escape')on=true;},true);
const P=HTMLMediaElement.prototype,real=P.play;
P.play=function play(){return ok()?real.apply(this,arguments):Promise.reject(new DOMException("play() failed because the user didn't interact with the document first.",'NotAllowedError'));};
document.addEventListener('play',e=>{if(!ok()&&e.target instanceof HTMLMediaElement)e.target.pause();},true);})()"#;

const READER_JS: &str = r#"(()=>{try{const ID='__madify_reader__';
const old=document.getElementById(ID);
if(old){old.remove();document.documentElement.style.overflow='';return 'off';}
const score=e=>{let n=0;for(const p of e.querySelectorAll('p')){const t=(p.innerText||'').trim();if(t.length>20)n+=t.length;}return n;};
let best=document.querySelector('article')||document.querySelector('main');
if(!best||score(best)<400){let b=null,s=0;for(const e of document.querySelectorAll('article,main,section,div')){const v=score(e);if(v>s){s=v;b=e;}}if(b&&s>=400)best=b;}
if(!best||score(best)<200)return 'none';
const title=(document.querySelector('h1')||{}).innerText||document.title||'';
const art=best.cloneNode(true);
art.querySelectorAll('script,style,noscript,iframe,form,button,input,nav,aside,footer,header,[role=navigation],[aria-hidden=true]').forEach(x=>x.remove());
const dark=__DARK__;const bg=dark?'#15110f':'#faf7f2',fg=dark?'#e8e3dc':'#20242c',lk=dark?'#ff9a5a':'#c23a2b';
const wrap=document.createElement('div');wrap.id=ID;
wrap.setAttribute('style',`position:fixed;inset:0;z-index:2147483647;overflow:auto;background:${bg};color:${fg};`);
const col=document.createElement('div');
col.setAttribute('style','max-width:720px;margin:0 auto;padding:64px 24px 120px;font:19px/1.7 Georgia,\'Times New Roman\',serif;');
const h=document.createElement('h1');h.textContent=title;h.setAttribute('style',`font:700 34px/1.25 Georgia,serif;margin:0 0 28px;color:${fg};`);
col.appendChild(h);
const body=document.createElement('div');body.innerHTML=art.innerHTML;
body.querySelectorAll('*').forEach(e=>{e.style.maxWidth='100%';e.removeAttribute('class');e.removeAttribute('width');e.removeAttribute('height');});
body.querySelectorAll('img').forEach(i=>i.setAttribute('style','max-width:100%;height:auto;border-radius:8px;margin:16px 0;display:block;'));
body.querySelectorAll('a').forEach(a=>a.style.color=lk);
col.appendChild(body);wrap.appendChild(col);
document.documentElement.style.overflow='hidden';document.body.appendChild(wrap);
wrap.addEventListener('keydown',e=>{if(e.key==='Escape'){wrap.remove();document.documentElement.style.overflow='';}});
return 'on';}catch(e){return String(e);}})()"#;

const PIP_JS: &str = r#"(async()=>{const all=[];const walk=d=>{all.push(...d.querySelectorAll('video'));
for(const f of d.querySelectorAll('iframe')){try{if(f.contentDocument)walk(f.contentDocument)}catch{}}};walk(document);
const on=all.map(v=>v.ownerDocument).find(d=>d.pictureInPictureElement);
if(on){await on.exitPictureInPicture();return 'off'}
const size=v=>v.clientWidth*v.clientHeight;
const v=all.filter(v=>v.readyState>0).sort((a,b)=>(a.paused-b.paused)||size(b)-size(a))[0];
if(!v)return 'none';v.disablePictureInPicture=false;
try{await v.requestPictureInPicture();return 'on'}catch(e){return String(e)}})()"#;

/// The page side of the ad blocker, Brave style: hide common ad units on EVERY site, and on YouTube remove video
/// ads from the player API response (adPlacements/adSlots/playerAds) before the player reads it, then skip any ad
/// that still slipped through. Spotify audio ads cannot be removed from here because they are mixed with the music
/// in the same channel; its ad slots are hidden.
const ADCLEAN: &str = r#"(()=>{try{
var h=location.hostname,yt=/(^|\.)youtube(-nocookie)?\.com$/.test(h),sp=/(^|\.)spotify\.com$/.test(h);
if(yt){
 var scrub=function(o){if(!o||typeof o!=="object")return o;delete o.adPlacements;delete o.adSlots;delete o.playerAds;delete o.adBreakHeartbeatParams;if(o.playerResponse)scrub(o.playerResponse);return o;};
 var has=function(r){return r&&typeof r==="object"&&(r.adPlacements||r.adSlots||r.playerAds||r.playerResponse);};
 try{var _y;Object.defineProperty(window,"ytInitialPlayerResponse",{configurable:true,get:function(){return _y;},set:function(v){try{scrub(v);}catch(e){}_y=v;}});}catch(e){}
 try{var JP=JSON.parse;JSON.parse=function(){var r=JP.apply(this,arguments);try{if(has(r))scrub(r);}catch(e){}return r;};}catch(e){}
 try{var RJ=Response.prototype.json;Response.prototype.json=function(){return RJ.apply(this,arguments).then(function(r){try{if(has(r))scrub(r);}catch(e){}return r;});};}catch(e){}
}
if(sp){
 try{var AD=/\/(ads|ad-logic|gabo-receiver-service|slots)\b/i,F=window.fetch;window.fetch=function(u){try{var s=typeof u==="string"?u:(u&&u.url)||"";if(AD.test(s))return Promise.resolve(new Response("{}",{status:200,headers:{"content-type":"application/json"}}));}catch(e){}return F.apply(this,arguments);};}catch(e){}
}
var css='ins.adsbygoogle,.adsbygoogle,[data-ad-client],[data-ad-slot],[id^="google_ads_"],[id^="div-gpt-ad"],[id^="gpt-"],iframe[src*="googlesyndication"],iframe[src*="doubleclick"],iframe[src*="adservice"],iframe[src*="/ads/"],.ad-banner,.ad-container,.ad-wrapper,.ad-slot,.adslot,.advertisement,[class*="sponsored-"]{display:none!important}';
if(yt)css+=' .video-ads,.ytp-ad-module,.ytp-ad-overlay-container,.ytp-ad-image-overlay,.ytp-ad-player-overlay,.ytp-ad-player-overlay-layout,ytd-ad-slot-renderer,ytd-in-feed-ad-layout-renderer,ytd-banner-promo-renderer,ytd-promoted-sparkles-web-renderer,ytd-display-ad-renderer,ytd-companion-slot-renderer,#masthead-ad,#player-ads,ytmusic-mealbar-promo-renderer,ytd-ad-inline-playback-meta-block{display:none!important}';
if(sp)css+=' [data-testid="ad-slot-container"],[data-testid="hpto-container"],.ad-container,[aria-label="Advertisement"]{display:none!important}';
// The style sheet is in place before the page is first painted, so the layout is not recomputed later.
var sheet=null;try{sheet=new CSSStyleSheet();sheet.replaceSync(css);}catch(e){sheet=null;}
var mount=function(){try{if(sheet){var l=document.adoptedStyleSheets;if(l.indexOf(sheet)<0)document.adoptedStyleSheets=[].concat(Array.from(l),sheet);return;}}catch(e){}
try{var root=document.head||document.documentElement;if(!root||document.getElementById("mad-ad-css"))return;var s=document.createElement("style");s.id="mad-ad-css";s.textContent=css;root.appendChild(s);}catch(e){}};
mount();try{document.addEventListener("DOMContentLoaded",mount);}catch(e){}
if(yt){
 var skip=function(){try{mount();var p=document.querySelector(".html5-video-player"),v=document.querySelector("video");
  if(p&&p.classList.contains("ad-showing")){if(v&&isFinite(v.duration)&&v.duration>0){try{v.currentTime=v.duration;v.muted=true;}catch(e){}}var b=document.querySelector(".ytp-ad-skip-button,.ytp-ad-skip-button-modern,.ytp-skip-ad-button,.ytp-ad-skip-button-container button");if(b)b.click();}
  var o=document.querySelector(".ytp-ad-overlay-close-button,.ytp-ad-overlay-close-container button");if(o)o.click();}catch(e){}};
 setInterval(skip,250);
}else{setInterval(mount,1500);}
}catch(e){}})()"#;

const BRANDS_JS: &str = r#"(()=>{const d=navigator.userAgentData,P=self.NavigatorUAData&&NavigatorUAData.prototype;
if(!d||!P)return;
const need=l=>l.some(b=>/Edge/.test(b.brand))||!l.some(b=>/Google Chrome/.test(b.brand));
if(!need(d.brands))return;
const g=Object.getOwnPropertyDescriptor(P,'brands'),h=P.getHighEntropyValues,j=P.toJSON,
cv=l=>{const c=l.find(b=>/Chromium/.test(b.brand));return c?c.version:'$MAJOR'},
f=(l,v)=>{let o=l.filter(b=>!/Edge/.test(b.brand));
if(!o.some(b=>/Google Chrome/.test(b.brand)))o=o.concat({brand:'Google Chrome',version:cv(l)});
if(!o.some(b=>/Madify/.test(b.brand)))o=o.concat({brand:'Madify',version:v});return o},
w=o=>{if(o.brands)o.brands=f(o.brands,'$MAJOR');if(o.fullVersionList)o.fullVersionList=f(o.fullVersionList,'$FULL');return o};
Object.defineProperty(P,'brands',{...g,get(){return f(g.get.call(this),'$MAJOR')}});
P.getHighEntropyValues=function(x){return h.call(this,x).then(w)};P.toJSON=function(){return w(j.call(this))}})()"#;

/// On the Chrome Web Store, Google shows a "Switch to Chrome" banner, promo popups, and an "Add to Chrome" button
/// to non-Chrome browsers. Madify has its own "Install in Madify" button in the address box, so all of those are
/// hidden to keep the store page clean and the identity Madify's.
const STOREFIX: &str = r#"(()=>{try{
if(!/(^|\.)chromewebstore\.google\.com$/.test(location.hostname))return;
// The "Add to Chrome" button, in any language, opens Madify's installation. Without this the web engine
// shows its own dialog, which says Microsoft Edge.
addEventListener('click',e=>{
  const b=e.target.closest&&e.target.closest('button,[role=button]');
  if(!b||!/chrome/i.test(b.innerText||'')||!/\/detail\//.test(location.pathname)||!window.chrome||!chrome.webview)return;
  e.preventDefault();e.stopImmediatePropagation();chrome.webview.postMessage({__madify_add:true});
},true);
const BAD=['switch to chrome','get chrome','choose chrome','download chrome','install chrome','available on chrome','to add this extension','chuyển sang chrome','tải chrome','cài đặt chrome','beralih ke chrome','unduh chrome','cambiar a chrome','descargar chrome','切换到 chrome','下载 chrome'];
const bad=s=>{s=(s||'').toLowerCase();return BAD.some(b=>s.includes(b))};
const scrub=()=>{
  for(const d of document.querySelectorAll('[role=dialog],[role=alertdialog]')){ if(bad(d.innerText)) d.remove(); }
  for(const el of document.querySelectorAll('a,button,[role=button]')){
    const t=(el.innerText||el.getAttribute('aria-label')||'').trim();
    if(t && t.length<40 && bad(t)) el.style.display='none';
  }
  for(const el of document.querySelectorAll('div[role=alert],section,div')){
    const t=(el.innerText||'').trim();
    if(t && t.length<90 && /^(switch to chrome|chuyển sang chrome|beralih ke chrome|cambiar a chrome|切换到\s*chrome)/i.test(t)) el.style.display='none';
  }
};
const go=()=>{try{scrub()}catch(e){}};
go(); document.addEventListener('DOMContentLoaded',go);
let q=false; const run=()=>{q=false;go()};
new MutationObserver(()=>{if(!q){q=true;requestAnimationFrame(run)}}).observe(document.documentElement,{childList:true,subtree:true});
}catch(e){}})()"#;

/// Windows version number as reported by Chromium browsers.
fn platform_version() -> &'static str {
    let mut v = windows::Win32::System::SystemInformation::OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<windows::Win32::System::SystemInformation::OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let _ = unsafe { windows::Wdk::System::SystemServices::RtlGetVersion(&mut v) };
    match v.dwBuildNumber {
        26100.. => "19.0.0",
        22621.. => "15.0.0",
        22000.. => "14.0.0",
        _ => "10.0.0",
    }
}

pub const DL_HELD: &str = "Ditahan pemeriksaan keamanan";

pub enum DlEnd {
    Done,
    Paused,
    Stopped(&'static str),
}

pub struct DlRead {
    pub path: std::path::PathBuf,
    pub got: i64,
    pub total: i64,
    pub end: Option<DlEnd>,
}

/// Current state of a download, straight from the engine.
pub fn dl_read(op: &ICoreWebView2DownloadOperation) -> DlRead {
    let (mut got, mut total) = (0, 0);
    let (mut st, mut why) = (COREWEBVIEW2_DOWNLOAD_STATE::default(), COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default());
    unsafe {
        let _ = op.BytesReceived(&mut got);
        let _ = op.TotalBytesToReceive(&mut total);
        // The tab it came from is gone: do not read this as "still running".
        if op.State(&mut st).is_err() {
            st = COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED;
            why = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN;
        } else {
            let _ = op.InterruptReason(&mut why);
        }
    }
    let end = match st {
        COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS => None,
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => Some(DlEnd::Done),
        _ => Some(match why {
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED => DlEnd::Paused,
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => DlEnd::Stopped("Dibatalkan"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => DlEnd::Stopped(DL_HELD),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => DlEnd::Stopped("Ruang disk tidak cukup"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CONTENT_LENGTH_MISMATCH => DlEnd::Stopped("Koneksi terputus"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNEXPECTED_RESPONSE => DlEnd::Stopped("Server menolak unduhan ini"),
            _ => DlEnd::Stopped("Berkas gagal ditulis"),
        }),
    };
    DlRead { path: read(|p| unsafe { op.ResultFilePath(p) }).into(), got, total, end }
}

pub fn dl_url(op: &ICoreWebView2DownloadOperation) -> String {
    read(|p| unsafe { op.Uri(p) })
}

pub fn dl_can_resume(op: &ICoreWebView2DownloadOperation) -> bool {
    flag(|p| unsafe { op.CanResume(p) })
}

/// Microsoft's Evergreen bootstrapper for the WebView2 Runtime (x64): about 1 MB, and it downloads the runtime
/// itself. The address only redirects to the current bootstrapper.
pub const RUNTIME_URL: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
pub const RUNTIME_EXE: &str = "MicrosoftEdgeWebView2RuntimeInstallerX64.exe";

/// True when no WebView2 Runtime is installed. A clean Windows 10 often has none (Windows 11 does), and creating
/// the engine then fails with 0x80070002. Asked fresh every time, so an install during this run is seen at once.
pub fn webview_missing() -> bool {
    read(|p| unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), p) }).is_empty()
}

/// The installed WebView2 version. An empty answer (no runtime) is never stored, so the version appears as soon
/// as the runtime is installed without restarting Madify.
pub fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(v) = V.get() {
        if !v.is_empty() {
            return v;
        }
    }
    let now = read(|p| unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), p) });
    if now.is_empty() {
        return "";
    }
    // One thread stores the version; the others keep using the stored one.
    match V.set(now) {
        Ok(()) => V.get().unwrap(),
        Err(_) => V.get().filter(|v| !v.is_empty()).map_or("", |v| v.as_str()),
    }
}

/// Download Microsoft's bootstrapper and install the WebView2 Runtime with it, so a computer without the runtime
/// fixes itself instead of only showing an error. The bootstrapper may ask for admin rights and downloads the
/// runtime (over 100 MB) itself, so this needs the internet and can take a few minutes.
pub fn ensure_runtime() -> std::result::Result<(), String> {
    if !webview_missing() {
        return Ok(());
    }
    let raw = crate::google::http_max("GET", RUNTIME_URL, "", &[], 20_000_000)?;
    if raw.len() < 100_000 || !raw.starts_with(b"MZ") {
        return Err("unduhan pemasang WebView2 tidak masuk akal".into());
    }
    let dir = std::env::temp_dir().join("Madify-WebView2");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let exe = dir.join(RUNTIME_EXE);
    std::fs::write(&exe, &raw).map_err(|e| e.to_string())?;
    let status = std::process::Command::new(&exe).arg("/silent").arg("/install").status().map_err(|e| e.to_string())?;
    // The bootstrapper hands the work to the Edge updater and can return before the runtime appears (it still has
    // to download it, over a hundred MB), so wait up to five minutes - the same "a few minutes" the popup promises.
    for _ in 0..600 {
        if !webview_missing() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(format!("pemasang WebView2 berhenti dengan kode {:?}", status.code()))
}

/// Whether the web engine for this data folder is running, in any window. Its lock file is opened exclusively and
/// disappears by itself when the engine stops.
pub fn running(dir: &Path) -> bool {
    let lock = dir.join("mesin").join("EBWebView").join("lockfile");
    lock.exists() && std::fs::OpenOptions::new().write(true).open(lock).is_err()
}

/// Wait for a process to finish, for at most `ms` milliseconds.
pub fn wait_exit(pid: u32, ms: u32) {
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    if pid == 0 {
        return;
    }
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, ms);
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
    }
}

fn private_bytes(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        let n = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        m.cb = n;
        let ok = GetProcessMemoryInfo(h, &mut m as *mut _ as *mut _, n);
        let _ = CloseHandle(h);
        ok.ok()?;
        Some(m.PrivateWorkingSetSize as u64)
    }
}

/// Process names and their private memory (the same number as the Memory column in Task Manager).
pub fn memory_report(env: Option<&Env>) -> Vec<(String, u64)> {
    let mut out = vec![("Aplikasi Madify (Rust)".to_string(), private_bytes(std::process::id()).unwrap_or(0))];
    let Some(list) = env
        .and_then(|e| e.cast::<ICoreWebView2Environment8>().ok())
        .and_then(|e| unsafe { e.GetProcessInfos().ok() })
    else {
        return out;
    };
    let mut n = 0;
    let _ = unsafe { list.Count(&mut n) };
    for i in 0..n {
        let Ok(p) = (unsafe { list.GetValueAtIndex(i) }) else { continue };
        let (mut pid, mut kind) = (0, COREWEBVIEW2_PROCESS_KIND::default());
        let _ = unsafe { p.ProcessId(&mut pid) };
        let _ = unsafe { p.Kind(&mut kind) };
        let name = match kind {
            COREWEBVIEW2_PROCESS_KIND_BROWSER => "Mesin web: induk",
            COREWEBVIEW2_PROCESS_KIND_RENDERER => "Mesin web: halaman",
            COREWEBVIEW2_PROCESS_KIND_GPU => "Mesin web: grafis (GPU)",
            COREWEBVIEW2_PROCESS_KIND_UTILITY => "Mesin web: jaringan/audio/penyimpanan",
            _ => "Mesin web: lainnya",
        };
        if let Some(b) = private_bytes(pid as u32) {
            out.push((name.to_string(), b));
        }
    }
    out[1..].sort_by_key(|x| std::cmp::Reverse(x.1));
    out
}
