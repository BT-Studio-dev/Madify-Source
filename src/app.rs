//! Application state, event handling, and interface painting.
//!
//! The important rule: every event enters a queue and is handled one at a time in `drain`. Menus and dialogs (which
//! run their own message loop) run as a `Modal` after the borrow of `APP` is released, so it is never borrowed
//! twice.
use crate::engine::{self, Env, View};
use crate::gfx::*;
use crate::google::Account;
use crate::icon;
use crate::lang::{self, tr, trf};
use crate::update;
use crate::scene;
use crate::store::{self, *};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Controller, ICoreWebView2DownloadOperation};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[path = "dl.rs"]
pub(crate) mod dl;
#[path = "ext.rs"]
mod ext;
#[path = "intro.rs"]
mod intro;
#[path = "ui.rs"]
mod ui;
#[path = "sync.rs"]
mod sync;

thread_local! {
    pub static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<Ev>> = const { RefCell::new(VecDeque::new()) };
    pub static MAIN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// True while the address box text is changed by the program instead of the user.
    pub static SETTING_TEXT: Cell<bool> = const { Cell::new(false) };
    /// A menu or dialog is open.
    pub static POP_OPEN: Cell<bool> = const { Cell::new(false) };
    /// Full screen is active, so Esc means leaving it.
    static FULL: Cell<bool> = const { Cell::new(false) };
    /// Interface size in percent, for the smallest window size: Windows asks for it before `APP` exists.
    static PERCENT: Cell<i32> = const { Cell::new(100) };
    /// Text color, background, and brush of the address box. Kept apart from `APP` because Windows also asks for
    /// them while `APP` is borrowed (the box would turn white if that failed).
    pub static EDIT_COLORS: Cell<(COLORREF, COLORREF, HBRUSH)> =
        const { Cell::new((COLORREF(0), COLORREF(0), HBRUSH(std::ptr::null_mut()))) };
}

pub const WM_DRAIN: u32 = WM_APP + 1;
/// Sent by the painting thread when the wallpaper is finished.
pub const WM_SCENE: u32 = WM_APP + 2;
/// Sent by the Google sign-in thread when it is finished.
pub const WM_LOGIN: u32 = WM_APP + 3;
/// Sent by the update thread when it has news.
pub const WM_UPDATE: u32 = WM_APP + 4;
/// Sent by the extension thread when its download is finished.
pub const WM_EXT: u32 = WM_APP + 5;

pub const WM_SYNC: u32 = WM_APP + 6;
/// Sent by the translation thread when its answer is ready.
pub const WM_TRANSLATE: u32 = WM_APP + 7;
/// Sent by a media probe when its answer is ready.
pub const WM_MEDIA: u32 = WM_APP + 8;
/// Tab, the playlist that was read, and what it holds.
type MediaReply = (u64, String, Vec<crate::media::MediaItem>);
type Painted = (String, i32, i32, Vec<u32>);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmd {
    NewTab, CloseTab, Reopen, NextTab, PrevTab, TabN(usize), FocusUrl, Reload, Back, Forward, Home,
    Star, History, Bookmarks, Downloads, Settings, Memory, Private, ToggleBar, Fullscreen, Print,
    ZoomIn, ZoomOut, ZoomReset, Quit, Burn, Unfull,
    Pip, SideTabs, Extensions, Reader, Translate, Media,
}

pub enum ExtEv {
    /// The user agreed to install the extension that was prepared.
    Install(String),
    /// The engine finished loading it, or refused it.
    Added(String, windows::core::Result<bool>),
    /// An extension from a developer folder finished reloading.
    Reloaded(String, windows::core::Result<()>),
    Remove(String),
    Gone(String),
    Open(String),
    /// Pin an extension icon to the toolbar, or unpin it.
    Pin(String),
    /// Turn an extension on or off.
    Switch(String),
    /// Restart the web engine so that the tab audio permission takes effect.
    Restart,
    /// Ask for confirmation before removing an extension.
    Confirm(String),
    /// Its small window lost focus.
    Blur(isize),
    Size(i32, i32),
}

pub enum Ev {
    EnvReady(windows::core::Result<Env>),
    ViewReady(u64, windows::core::Result<ICoreWebView2Controller>),
    EngineDied,
    Title(u64, String),
    Source(u64, String, bool),
    Loading(u64),
    /// Finished loading: whether it worked, and the engine's error code.
    Loaded(u64, bool, i32),
    Nav(u64, bool, bool),
    Favicon(u64, Option<Image>, Vec<u8>),
    Audio(u64, bool),
    Download(u64, i32),
    PageFullscreen(u64, bool),
    OpenTab(u64, String),
    /// Open a link in a new tab without switching to it.
    OpenBack(u64, String),
    /// Search for the text selected on the page.
    Search(u64, String),
    Readable(u64, bool),
    /// This tab's startup scripts are registered, so its first page may open.
    First(u64),
    /// Ctrl+Enter in the address box.
    UrlCom,
    MarkRename(usize),
    CloseTab(u64),
    ForceClose(u64),
    CloseOthers(u64),
    Duplicate(u64),
    Mute(u64),
    Pin(u64),
    Group(u64, u8),
    GroupMenu(u64),
    NewGroup(u64),
    Recolor(u8, u8),
    RenameGroup(u8),
    Collapse(u8),
    /// Open the user profile submenu.
    ProfileMenu,
    /// Move (relaunch) to a named profile; "default" is the main one.
    SwitchProfile(String),
    /// Dialog for creating a new profile.
    NewProfile,
    DelBookmark(usize),
    OpenMark(String),
    /// Open the Bookmarks page at this folder.
    MarkDir(String),
    MoveMenu(usize),
    MoveMark(usize, String),
    FolderNew(usize),
    FolderRename(usize),
    FolderOpen(String),
    /// Move everything out of a folder.
    FolderFree(String),
    FolderAsk(String),
    FolderDel(String),
    DelHistory(usize),
    Wallpaper(String),
    PickedImage(PathBuf),
    ClearHistory,
    ClearData,
    Cmd(Cmd),
    Go(String),
    Size(bool),
    Moved,
    Dpi(u32),
    Focus,
    Save,
    Tick,
    SceneReady,
    MouseDown(i32, i32, u8),
    MouseUp(i32, i32),
    MouseMove(i32, i32, bool),
    MouseLeave,
    Wheel(i32),
    UrlTyped,
    UrlEnter,
    UrlEsc,
    UrlArrow(i32),
    UrlBlur,
    SuggestClick(i32),
    Anim,
    Theme,
    /// Put every other tab to sleep now.
    Douse,
    /// Open settings at a given section.
    Section(usize),
    /// Refill the time of an Ember tab.
    Refuel(u64),
    PickImage,
    ForceQuit,
    PopMove(i32, i32),
    PopClick(i32, i32),
    PopKey(u16),
    PopBlur,
    DlNew(u64, ICoreWebView2DownloadOperation),
    /// A download that waits for the user to choose where to save it.
    DlAsk(engine::DlAsk),
    /// The zoom of a page changed without Madify's buttons.
    Zoomed(u64),
    DlTick,
    /// The side tab bar should widen or shrink.
    SideTick,
    /// The mouse's "back" side button was pressed over a web page, at this point.
    WebBack(i32, i32),
    LoginDone,
    SyncDone,
    Update,
    /// The first page has content: the background returns to the web's default white.
    Dom(u64),
    /// Check whether the cursor touches the top edge in full screen.
    Peek,
    Key(u16),
    /// Picture-in-picture result: turned on, or turned off. Both false means it failed.
    Pip(u64, bool, bool),
    /// Import bookmarks from another browser's file.
    Import(PathBuf),
    /// Read passwords from an exported file, then add them once the user agrees.
    PassFile(PathBuf),
    PassGo(Vec<crate::passwords::Login>),
    /// Choose a bookmark file to import, and save the bookmarks to a file.
    ImportFile,
    ExportMarks(PathBuf),
    Ext(ExtEv),
    ExtMsg,
    /// A `.crx` package was caught among the downloads: install it as an extension.
    InstallCrx(String),
    /// Open the dialog for choosing a `.crx` file on the computer.
    LoadCrx,
    /// Choose the folder of an extension under development.
    LoadFolder,
    FolderPicked(PathBuf),
    DownloadDir(PathBuf),
    /// Right-click in the address box, and the choices there.
    EditMenu,
    EditDo(u32),
    /// Show or hide one toolbar button.
    Tool(u8),
    /// Show or hide one part of the start page.
    HomePart(u8),
    /// This site may or may not be put to sleep.
    Awake(String),
    PasteGo,
    /// A request or message from the translation script on a page, and the answer to it.
    TrReq(u64, String),
    TrMsg,
    TrPage,
    TrRestore,
    TrQuick,
    TrLang(String),
    /// A `.crx` file was chosen: read and install it.
    CrxPicked(PathBuf),
    /// The network delivered a video, a sound, or a playlist to this tab.
    MediaFound(u64, crate::media::MediaItem),
    /// The page's answer to `ask_media`.
    MediaPage(u64, serde_json::Value),
    /// Read this playlist, with the cookies for its address.
    MediaProbe(u64, crate::media::MediaItem, String),
    MediaMsg,
    MediaDl(crate::media::MediaItem),
    /// Start the download: cookies, and whether it may be listed on disk.
    MediaGo(crate::media::MediaItem, String, bool),
    /// The same, into a folder the user just chose.
    MediaTo(crate::media::MediaItem, String, bool, PathBuf),
}

/// A file the user is asked to place.
pub enum Save {
    File(engine::DlAsk),
    /// From the media menu, with its cookies and whether it may be listed on disk.
    Media(crate::media::MediaItem, String, bool),
}

/// What the running engine was started with: the extension that may capture audio, no disk cache, no graphics card.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct EngineSet(String, bool, #[serde(default)] bool);

pub enum Modal {
    MainMenu,
    TabMenu(u64, bool),
    GroupMenu(u64),
    ProfileMenu,
    MarkMenu(usize),
    /// Folder contents, folder options, and the choice of a destination folder.
    FolderList(usize),
    FolderMenu(usize),
    MoveMenu(usize),
    /// Bookmarks that do not fit on the bar, starting at this index.
    MoreMarks(usize),
    AskFolder(String),
    WallMenu,
    ImportMenu,
    ImportFile,
    ImportPass,
    AskPass(Vec<crate::passwords::Login>, usize),
    ExportMarks,
    AskEngineRestart,
    RowMenu(usize),
    ExtMenu,
    TranslateMenu,
    MediaMenu,
    /// Right-click menu of one extension icon on the toolbar.
    ExtOne(usize),
    AskExt(String, crate::crx::Info),
    AskExtRestart(String),
    AskExtGone(String),
    Meter,
    PickImage,
    LoadCrx,
    LoadFolder,
    DownloadDir,
    SaveAs(Save),
    LoadMenu,
    ToolMenu,
    HomeMenu,
    EditMenu,
    Msg(String),
    ConfirmClose(u64),
    ConfirmQuit,
    ConfirmClearHistory,
    ConfirmClearData,
    Private,
    Destroy,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Hit {
    Tab(u64), TabClose(u64), TabAudio(u64), NewTab, Back, Forward, Reload, Home, Star, Reader, Translate, Media, Menu, Omni, Tool(u8),
    Mark(usize), Folder(usize), MoreMarks(usize), Wall, Row(usize), RowDel(usize), ClearHistory, AddMark,
    Close, Max, Min, Meter, Burn, Shield, Nav(usize), Set(u8, u8), Group(u8),
    Downloads, PickDns, Upgrade, NoNews, Dl(usize, u8), Ext(usize, u8), Intro(u8), Login, Logout,
}

#[derive(Clone, Copy, PartialEq)]
enum Page { Web, Home, History, Bookmarks, Settings, Memory, Downloads, Extensions }

impl Page {
    const INTERNAL: [(Page, &'static str, &'static str); 7] = [
        (Page::Home, "madify://home", "Tab baru"),
        (Page::History, "madify://history", "Riwayat"),
        (Page::Bookmarks, "madify://bookmarks", "Bookmark"),
        (Page::Settings, "madify://settings", "Pengaturan"),
        (Page::Memory, "madify://memory", "Pemakaian memori"),
        (Page::Downloads, "madify://downloads", "Unduhan"),
        (Page::Extensions, "madify://extensions", "Ekstensi"),
    ];
    fn from_url(u: &str) -> Page {
        let u = u.trim_end_matches('/').to_ascii_lowercase();
        // Old names from pre-release versions, so that saved tabs still open.
        let u = match u.as_str() {
            "madify://riwayat" => "madify://history",
            "madify://bookmark" => "madify://bookmarks",
            "madify://pengaturan" => "madify://settings",
            "madify://memori" => "madify://memory",
            "madify://unduhan" => "madify://downloads",
            u => u,
        };
        Self::INTERNAL.iter().find(|p| p.1 == u).map_or(Page::Home, |p| p.0)
    }
    fn info(self) -> Option<&'static (Page, &'static str, &'static str)> {
        Self::INTERNAL.iter().find(|p| p.0 == self)
    }
}

struct Tab {
    id: u64,
    /// Address of an extension's new tab page. Not shown in the address box.
    blank: String,
    /// The tab that opened this one in the background.
    opener: u64,
    /// The page is suitable for Reader Mode.
    readable: bool,
    media: Vec<crate::media::MediaItem>,
    /// Answers still expected before the media menu opens.
    media_wait: u32,
    page: Page,
    url: String,
    title: String,
    icon: Option<Rc<Image>>,
    view: Option<View>,
    creating: bool,
    shown: bool,
    /// The page could not be opened: title and explanation.
    err: Option<(&'static str, &'static str)>,
    loading: bool,
    back: bool,
    fwd: bool,
    audio: bool,
    muted: bool,
    downloads: i32,
    seen: Instant,
    /// Its video is showing in a small window, so this tab is not put to sleep.
    pip: bool,
    /// Ember tab: when this tab burns out.
    burn: Option<Instant>,
    /// Pinned tab: shown compactly on the left and never put to sleep.
    pinned: bool,
    /// Color group, 0 = no group, 1..=6 = color.
    group: u8,
    /// The page is showing a translation, or is still being translated.
    translated: bool,
    translating: bool,
    /// Ticks left until the memory left over from loading the page is cleaned up; 0 = none.
    tidy: u8,
    /// A new page has just appeared, so a zoom change comes from the engine and not from the user.
    zoom_due: bool,
    tidied: Option<Instant>,
}

impl Tab {
    fn forget_media(&mut self) {
        self.media = Vec::new();
        self.media_wait = 0;
    }
    /// `awake`: sites that must not be put to sleep.
    fn can_sleep(&self, awake: &[String]) -> bool {
        !store::on_site(awake, &self.url) && !self.shown && !self.pinned && !self.audio && !self.pip && !self.loading && self.downloads == 0 && self.view.as_ref().is_some_and(|v| !v.suspended)
    }
    fn address(&self) -> &str {
        match self.page.info() {
            Some((Page::Home, ..)) => "",
            Some(p) => p.1,
            None if self.url == "about:blank" => "",
            None if !self.blank.is_empty() && self.url.starts_with(&self.blank) => "",
            None => &self.url,
        }
    }
    fn label(&self) -> &str {
        match self.page.info() {
            Some(p) => tr(p.2),
            None if self.title.is_empty() => &self.url,
            None => &self.title,
        }
    }
}

#[derive(Clone, Copy)]
struct Colors { bar: u32, field: u32, text: u32, dim: u32, hover: u32, page: u32 }

/// Colors of the bar, cards, and background for one theme: a neutral base mixed with the theme's own color. Light
/// mode is deliberately soft gray instead of white, so that it does not glare.
fn colors(theme: usize, dark: bool, black: bool) -> Colors {
    let tint = ui::THEMES[theme.min(ui::THEMES.len() - 1)].3;
    let m = |base: u32, t: f32| ui::lerp(base, tint, t);
    if black {
        // Pure black: OLED pixels are really off.
        Colors { bar: 0, field: m(0x121115, 0.10), text: 0xebe8f0, dim: m(0xb4b1ba, 0.12), hover: m(0x2a292f, 0.22), page: 0 }
    } else if dark {
        Colors { bar: m(0x141318, 0.08), field: m(0x232228, 0.13), text: 0xebe8f0, dim: m(0xb4b1ba, 0.12), hover: m(0x323138, 0.22), page: m(0x0f0e12, 0.045) }
    } else {
        Colors { bar: m(0xd3d1d7, 0.10), field: m(0xecebee, 0.05), text: 0x2f2b36, dim: m(0x48444f, 0.12), hover: m(0xc3c1c9, 0.18), page: m(0xdddbe0, 0.07) }
    }
}
/// Height of the notification card below the toolbar.
const NOTICE: i32 = 66;

struct Fonts { ui: Font, semi: Font, title: Font, hello: Font, big: Font, bold: Font, small: Font, icon: Font, clock: Font, head: Font, tiny: Font }

impl Fonts {
    fn new(d: i32) -> Self {
        let s = |v: i32| v * d / 96;
        Self {
            ui: Font::new(s(13), 400, false),
            semi: Font::new(s(13), 400, false),
            title: Font::new(s(18), 400, false),
            hello: Font::new(s(42), 300, false),
            big: Font::new(s(30), 400, true),
            bold: Font::new(s(14), 400, false),
            small: Font::new(s(12), 400, false),
            icon: Font::new(s(14), 400, true),
            clock: Font::new(s(88), 300, false),
            tiny: Font::new(s(10), 400, true),
            head: Font::new(s(26), 350, false),
        }
    }
}

pub struct App {
    hwnd: HWND,
    pub edit: HWND,
    popup: HWND,
    dir: PathBuf,
    private: bool,
    set: Settings,
    marks: Vec<Bookmark>,
    /// The folder open on the Bookmarks page; empty at the top level.
    mark_dir: String,
    /// The bookmark being moved, or whose folder is being renamed, through a dialog.
    mark_for: usize,
    /// The settings row drawn last: its bottom edge and its color. A row that starts right there joins its card.
    last_row: std::cell::Cell<(i32, u32)>,
    history: Vec<Visit>,
    history_dirty: bool,
    saved_session: String,
    save_warned: bool,
    env: Option<Env>,
    env_creating: bool,
    last_death: Option<Instant>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    closed: Vec<(String, String)>,
    icons: HashMap<String, Rc<Image>>,
    /// Hosts whose logo has been requested since Madify was opened.
    icons_asked: std::collections::HashSet<String>,
    /// Latest favicon PNG bytes per host, saved when the site is bookmarked.
    fav_bytes: HashMap<String, Vec<u8>>,
    /// List of tab groups (index = group id - 1).
    groups: Vec<store::Group>,
    modals: Vec<Modal>,
    /// The screen's DPI with the chosen interface size applied; everything Madify draws uses this one.
    dpi: i32,
    screen_dpi: i32,
    fonts: Fonts,
    pub dark: bool,
    edit_brush: HBRUSH,
    hits: Vec<(RECT, Hit)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    /// What is being pressed, and whether it has been dragged: releasing it is then no longer a click.
    held: RECT,
    dragged: bool,
    /// The address was just copied; the check mark goes away on the next click.
    pub(super) copied: bool,
    tab_w: i32,
    scroll: i32,
    typed: bool,
    shown_url: (u64, String),
    sugg: Vec<Bookmark>,
    sugg_sel: i32,
    minimized: bool,
    page_full: bool,
    user_full: bool,
    windowed: Option<(isize, WINDOWPLACEMENT)>,
    wall: Option<(String, Surface)>,
    painting: Option<std::sync::mpsc::Receiver<Painted>>,
    mem: Vec<(String, u64)>,
    minute: u16,
    content: RECT,
    menu: HWND,
    pop: Option<ui::Pop>,
    pop_closed: Option<(u8, Instant)>,
    anim: HashMap<Hit, f32>,
    /// Switch positions 0..1: ad blocking, bookmarks bar, tab restore, Living Crater.
    tog: [f32; ui::TOGGLES],
    /// The cursor is over the compact side tabs, and whether that bar is currently widened.
    side_hot: bool,
    side_open: bool,
    side_scroll: i32,
    /// Width of the "Install in Madify" button in the address box.
    offer_w: i32,
    /// The tab last made sure to be visible in the side bar.
    side_seen: u64,
    place: Option<Place>,
    is_default: bool,
    spin: f32,
    /// Interval of the running animation timer; 0 = off.
    anim_ms: u32,
    section: usize,
    scroll_max: i32,
    thumbs: Vec<Surface>,
    own_thumb: Option<(String, Surface)>,
    /// Memory before dousing, MB saved (once measured), and start time.
    doused: Option<(u64, Option<u64>, Instant)>,
    /// Lava level of the Living Crater, 0 to 4.
    lava: i32,
    /// The bar is shown temporarily in full screen because the cursor touched the top edge.
    peek: bool,
    timers: (bool, bool),
    dls: Vec<dl::Dl>,
    intro: Option<intro::Intro>,
    account: Option<Account>,
    photo: Option<Rc<Image>>,
    login: Option<intro::Login>,
    /// Google refresh token (for sync through Drive), loaded from its encrypted file.
    refresh: Option<String>,
    syncing: Option<std::sync::mpsc::Receiver<sync::SyncMsg>>,
    /// Timestamp of the last data version we know to be on Drive.
    synced_at: u64,
    /// Fingerprint of the synced files at the last push or pull (to detect changes).
    sync_hash: u64,
    /// 0 idle, 1 syncing, 2 finished, 3 failed.
    sync_state: u8,
    /// When the last periodic sync ran. None = run it on the next tick.
    last_sync: Option<Instant>,
    /// The new version on offer, and whether its installer is being downloaded.
    news: Option<update::News>,
    fetching: bool,
    upd: Option<std::sync::mpsc::Receiver<update::Msg>>,
    /// WebView2 fix after a failed engine start: 0 not tried, 1 installing now, 2 tried (no second try).
    runtime_fix: u8,
    asked: Option<Instant>,
    /// Passwords waiting for the engine to be off.
    pass_in: Option<Vec<crate::passwords::Login>>,
    /// Zoom chosen for each site; sites at 100% are not listed.
    zooms: std::collections::BTreeMap<String, f64>,
    exts: Vec<ext::Ext>,
    ext_pop: Option<ext::ExtPop>,
    /// The extension allowed to capture tab audio in the running engine.
    pub(super) grab: String,
    /// The running engine does not store its web cache on disk.
    pub(super) lean: bool,
    /// The running engine does not use the graphics card.
    pub(super) soft: bool,
    /// Extensions being downloaded.
    ext_busy: Option<String>,
    /// The extension list has been matched with the running engine.
    ext_synced: bool,
    ext_asked: Option<Instant>,
    ext_tx: std::sync::mpsc::Sender<crate::crx::Msg>,
    ext_rx: std::sync::mpsc::Receiver<crate::crx::Msg>,
    tr_tx: std::sync::mpsc::Sender<(u64, String)>,
    tr_rx: std::sync::mpsc::Receiver<(u64, String)>,
    media_tx: std::sync::mpsc::Sender<MediaReply>,
    media_rx: std::sync::mpsc::Receiver<MediaReply>,
}

pub fn post(ev: Ev) {
    QUEUE.with_borrow_mut(|q| q.push_back(ev));
    let _ = unsafe { PostMessageW(Some(MAIN.get()), WM_DRAIN, WPARAM(0), LPARAM(0)) };
}

/// DPI for the interface. The size is kept for `min_dpi`.
fn scaled(dpi: i32, percent: u32) -> i32 {
    let p = percent.clamp(90, 150) as i32;
    PERCENT.set(p);
    dpi * p / 100
}

/// DPI for the smallest window: a larger interface needs more room.
pub fn min_dpi(dpi: i32) -> i32 {
    dpi * PERCENT.get().max(100) / 100
}

pub fn dispatch(ev: Ev) {
    QUEUE.with_borrow_mut(|q| q.push_back(ev));
    drain();
}

pub fn drain() {
    loop {
        let modals = APP.with(|a| {
            let Ok(mut a) = a.try_borrow_mut() else { return None };
            let app = a.as_mut()?;
            let ev = QUEUE.with_borrow_mut(|q| q.pop_front())?;
            app.handle(ev);
            // While quitting, messages appear as Windows dialogs because the window is about to close.
            if !app.modals.iter().any(|m| matches!(m, Modal::Destroy)) {
                app.flush_modals();
            }
            Some(std::mem::take(&mut app.modals))
        });
        let Some(modals) = modals else { return };
        for m in modals {
            run_modal(m);
        }
    }
}

pub fn key_to_cmd(vk: u16) -> Option<Cmd> {
    if VIRTUAL_KEY(vk) == VK_ESCAPE && FULL.get() {
        return Some(Cmd::Unfull);
    }
    let down = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
    map_key(vk, down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU))
}

fn map_key(vk: u16, ctrl: bool, shift: bool, alt: bool) -> Option<Cmd> {
    use Cmd::*;
    let v = VIRTUAL_KEY(vk);
    Some(match (ctrl, shift, alt) {
        (true, false, false) => match v {
            VK_T | VK_N => NewTab,
            VK_W | VK_F4 => CloseTab,
            VK_L | VK_K => FocusUrl,
            VK_R => Reload,
            VK_D => Star,
            VK_H => History,
            VK_J => Downloads,
            VK_TAB | VK_NEXT => NextTab,
            VK_PRIOR => PrevTab,
            _ if (0x31..=0x39).contains(&vk) => TabN((vk - 0x31) as usize),
            _ => return None,
        },
        (true, true, false) => match v {
            VK_T => Reopen,
            VK_N => Private,
            VK_B => ToggleBar,
            VK_O => Bookmarks,
            VK_E => Burn,
            VK_OEM_COMMA => SideTabs,
            VK_TAB => PrevTab,
            _ => return None,
        },
        (false, false, true) => match v {
            VK_LEFT => Back,
            VK_RIGHT => Forward,
            VK_HOME => Home,
            VK_D => FocusUrl,
            VK_P => Pip,
            VK_T => Translate,
            _ => return None,
        },
        (false, false, false) => match v {
            VK_F5 => Reload,
            VK_F6 => FocusUrl,
            VK_F11 => Fullscreen,
            _ => return None,
        },
        _ => return None,
    })
}

impl App {
    pub fn new(hwnd: HWND, edit: HWND, popup: HWND, menu: HWND, dir: PathBuf, private: bool, dpi: u32) -> Self {
        let mut set: Settings = load(&dir, "pengaturan.json").unwrap_or_default();
        set.sleep_secs = set.sleep_secs.clamp(5, 3600);
        set.burn_min = set.burn_min.clamp(1, 240);
        set.engine = set.engine.min(ENGINES.len() - 1);
        engine::ADBLOCK.set(set.adblock);
        engine::STILL.set(set.no_autoplay);
        engine::ASK.set(set.ask_dl);
        let marks = load(&dir, "bookmark.json").unwrap_or_else(|| {
            [("Google", "https://www.google.com/"), ("YouTube", "https://www.youtube.com/"), ("Gmail", "https://mail.google.com/")]
                .map(|(t, u)| Bookmark { url: u.into(), title: t.into(), ..Default::default() })
                .to_vec()
        });
        let tog = ui::toggles(&set).map(|b| b as u8 as f32);
        let size = scaled(dpi as i32, set.scale);
        let (ext_tx, ext_rx) = std::sync::mpsc::channel();
        let (tr_tx, tr_rx) = std::sync::mpsc::channel();
        let (media_tx, media_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            hwnd, edit, popup, private, set, marks,
            mark_dir: String::new(),
            mark_for: 0,
            last_row: std::cell::Cell::new((i32::MIN, 0)),
            history: if private { vec![] } else { load(&dir, "riwayat.json").unwrap_or_default() },
            pass_in: None,
            zooms: load(&dir, "zoom.json").unwrap_or_default(),
            dir,
            history_dirty: false,
            saved_session: String::new(),
            save_warned: false,
            env: None,
            env_creating: false,
            last_death: None,
            tabs: vec![],
            active: 0,
            next_id: 1,
            closed: vec![],
            icons: HashMap::new(),
            icons_asked: Default::default(),
            fav_bytes: HashMap::new(),
            groups: Vec::new(),
            modals: vec![],
            dpi: size,
            screen_dpi: dpi as i32,
            fonts: Fonts::new(size),
            dark: true,
            edit_brush: HBRUSH::default(),
            hits: vec![],
            hover: None,
            pressed: None,
            held: RECT::default(),
            dragged: false,
            copied: false,
            tab_w: 1,
            scroll: 0,
            typed: false,
            shown_url: (0, "\0".into()),
            sugg: vec![],
            sugg_sel: -1,
            minimized: false,
            page_full: false,
            user_full: false,
            windowed: None,
            wall: None,
            painting: None,
            mem: vec![],
            minute: 99,
            content: RECT::default(),
            menu,
            pop: None,
            pop_closed: None,
            anim: HashMap::new(),
            tog,
            side_hot: false,
            side_open: false,
            side_scroll: 0,
            offer_w: 0,
            side_seen: 0,
            place: None,
            is_default: false,
            spin: 0.0,
            anim_ms: 0,
            section: 0,
            scroll_max: 0,
            thumbs: vec![],
            own_thumb: None,
            doused: None,
            lava: 0,
            peek: false,
            timers: (false, false),
            dls: vec![],
            intro: None,
            account: None,
            photo: None,
            login: None,
            refresh: None,
            syncing: None,
            synced_at: 0,
            sync_hash: 0,
            sync_state: 0,
            last_sync: None,
            news: None,
            fetching: false,
            upd: None,
            runtime_fix: 0,
            asked: None,
            exts: vec![],
            ext_pop: None, grab: String::new(), lean: false, soft: false,
            ext_busy: None,
            ext_synced: false,
            ext_asked: None,
            ext_tx,
            ext_rx,
            tr_tx,
            tr_rx,
            media_tx,
            media_rx,
        };
        lang::set(app.set.lang);
        engine::set_translate_cfg(&app.set.tr_lang, app.set.tr_quick);
        app.load_dls();
        app.load_exts();
        app.load_icons();
        app.load_account();
        app.load_sync();
        app.start_sync();
        app.mem = engine::memory_report(None);
        app.set_edit_font();
        app.apply_mode();
        app
    }

    pub fn start(&mut self, url: Option<String>) {
        let sess = if self.private || !self.set.restore { None } else { load::<Session>(&self.dir, "sesi.json") };
        if let Some(s) = sess {
            for t in &s.tabs {
                let i = self.add_tab(&t.url, &t.title);
                self.tabs[i].pinned = t.pinned;
                self.tabs[i].group = t.group;
            }
            self.groups = s.groups;
            self.active = s.active.min(self.tabs.len().saturating_sub(1));
        }
        if let Some(u) = url {
            self.add_tab(&store::resolve(&u, self.set.engine), "");
            self.active = self.tabs.len() - 1;
        }
        if self.tabs.is_empty() {
            let own = self.ext_newtab().filter(|_| self.set.welcomed);
            self.add_tab(own.as_deref().unwrap_or("madify://home"), "");
        }
        self.activate(self.active);
        if !self.private && !self.set.welcomed {
            self.intro_start();
        }
        self.sync();
        self.drive();
    }

    fn s(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }
    fn col(&self) -> Colors {
        colors(self.set.accent, self.dark, self.black())
    }
    fn black(&self) -> bool {
        self.set.mode == 3
    }
    /// Apply the dark or light theme according to the settings or Windows.
    fn apply_mode(&mut self) {
        self.dark = match self.set.mode {
            1 | 3 => true,
            2 => false,
            _ => crate::system_dark(),
        };
        unsafe {
            let brush = CreateSolidBrush(cr(self.col().field));
            let old = std::mem::replace(&mut self.edit_brush, brush);
            EDIT_COLORS.set((cr(self.col().text), cr(self.col().field), self.edit_brush));
            let _ = DeleteObject(old.into());
            engine::LOOK.set((self.dark, self.col().page));
            crate::inspeksi::colors(self.dark, self.col().bar, self.col().text);
            let night = self.dark && self.set.web_dark;
            let turned = engine::NIGHT.replace(night) != night;
            for v in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
                v.scheme();
                if turned {
                    v.night();
                }
            }
            self.sync_translate_cfg();
            crate::frame_mode(self.hwnd, self.dark, self.col().bar);
            crate::menu_mode(self.dark);
            let _ = SetWindowTheme(self.edit, if self.dark { w!("DarkMode_Explorer") } else { w!("Explorer") }, None);
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
    }
    /// Memory of all processes, in MB.
    fn mem_total(&self) -> u64 {
        self.mem.iter().map(|m| m.1).sum::<u64>() / 1_048_576
    }
    /// Memory use relative to the limit, 0 to 1.
    fn heat(&self) -> f32 {
        let limit = if self.set.mem_limit == 0 { 800 } else { self.set.mem_limit };
        (self.mem_total() as f32 / limit as f32).clamp(0.0, 1.0)
    }
    /// Add a site to the list that is never put to sleep.
    fn keep_awake(&mut self, text: &str) {
        if let Some(d) = store::site_of(text) {
            if !self.set.awake.contains(&d) && self.set.awake.len() < ui::AWAKE_MAX {
                self.set.awake.push(d);
            }
        }
    }
    fn sleepable(&self) -> usize {
        self.tabs.iter().filter(|t| t.can_sleep(&self.set.awake)).count()
    }
    /// What is on the tab bar at a point: 0 = not the tab bar, 1 = empty (for moving the window), 2 = the maximize
    /// button, 3 = another button.
    pub fn strip_at(&self, x: i32, y: i32) -> u8 {
        // In full screen the window is not moved or resized; every click belongs to the application.
        if self.full() || y >= self.s(if self.set.side_tabs { 48 } else { 40 }) - self.trim() {
            return 0;
        }
        match self.find(x, y) {
            None => 1,
            Some(Hit::Max) => 2,
            Some(_) => 3,
        }
    }
    fn set_edit_font(&self) {
        unsafe {
            SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(self.fonts.bold.0 .0 as usize)), Some(LPARAM(1)));
        }
    }
    fn index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }
    fn cur(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
    fn full(&self) -> bool {
        self.page_full || self.user_full
    }
    /// The toolbar is hidden: full screen without peeking, or during the welcome screens.
    fn bar_hidden(&self) -> bool {
        self.intro.is_some() || self.full() && !self.peek
    }
    fn chrome_h(&self) -> i32 {
        if self.bar_hidden() {
            0
        } else {
            self.base_h() + if self.bar_on() { self.s(if self.set.compact { 29 } else { 32 }) } else { 0 } + if self.news.is_some() { self.s(NOTICE) } else { 0 }
        }
    }

    /// Apply the autoplay choice to every tab, starting with the next page.
    fn sync_still(&self) {
        engine::STILL.set(self.set.no_autoplay);
        self.tabs.iter().filter_map(|t| t.view.as_ref()).for_each(|v| v.still_script());
    }

    fn sync_translate_cfg(&self) {
        engine::set_translate_cfg(&self.set.tr_lang, self.set.tr_quick);
        for v in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
            v.translate_cfg();
        }
    }

    fn bar_on(&self) -> bool {
        self.set.bookmark_bar && !self.marks.is_empty() && (!self.set.bar_home || self.tabs[self.active].page == Page::Home)
    }

    /// With vertical tabs, the toolbar moves up into the place of the tab bar.
    fn lift(&self) -> i32 {
        if self.set.side_tabs { self.s(40) } else { 0 }
    }
    /// How much is trimmed above the toolbar in compact mode.
    fn trim(&self) -> i32 {
        match (self.set.compact, self.set.side_tabs) {
            (false, _) => 0,
            (true, false) => self.s(9),
            (true, true) => self.s(2),
        }
    }
    /// Top edge of the toolbar buttons.
    fn tool_y(&self) -> i32 {
        self.s(47) - self.lift() - self.trim()
    }
    /// Height of the tab bar and toolbar, without the bookmarks bar.
    fn base_h(&self) -> i32 {
        self.tool_y() + self.s(if self.set.compact { 38 } else { 41 })
    }
    /// Width of the side tab bar. In narrow windows only its icons.
    fn side_w(&self, w: i32) -> i32 {
        match self.set.side_tabs && !self.bar_hidden() {
            false => 0,
            true if self.set.side_slim || w < self.s(760) => self.s(60),
            true => self.s(224),
        }
    }

    /// The cursor entered or left the compact side tabs. Delayed briefly to avoid flicker.
    fn side_hover(&mut self, on: bool) {
        let on = on && self.set.side_slim && self.set.side_tabs;
        if on != self.side_hot {
            self.side_hot = on;
            unsafe { SetTimer(Some(self.hwnd), 5, if on { 140 } else { 260 }, None) };
        }
    }

    /// Apply the screen's DPI and the chosen interface size.
    fn rescale(&mut self) {
        let old = std::mem::replace(&mut self.dpi, scaled(self.screen_dpi, self.set.scale));
        self.scroll = self.scroll * self.dpi / old.max(1); // the same rows stay in view
        self.fonts = Fonts::new(self.dpi);
        self.set_edit_font();
    }

    /// Give the page in tab `i` the zoom chosen earlier for its site.
    fn fit_zoom(&self, i: usize) {
        let t = &self.tabs[i];
        if let Some(v) = &t.view {
            v.zoom_to(self.zooms.get(host_of(&t.url)).copied().unwrap_or(1.0));
        }
    }

    /// Remember the zoom of tab `i` for its site, and give it to other tabs of the same site.
    fn keep_zoom(&mut self, i: usize) {
        let t = &self.tabs[i];
        let Some(z) = t.view.as_ref().map(|v| v.zoom_now()).filter(|_| t.page == Page::Web && t.burn.is_none() && t.url.starts_with("http")) else { return };
        let host = host_of(&t.url).to_string();
        let old = if (z - 1.0).abs() < 0.004 { self.zooms.remove(&host) } else { self.zooms.insert(host.clone(), z) };
        if (old.unwrap_or(1.0) - z).abs() < 0.004 {
            return;
        }
        self.save_zooms();
        for j in (0..self.tabs.len()).filter(|j| *j != i && self.tabs[*j].burn.is_none() && host_of(&self.tabs[*j].url) == host) {
            self.fit_zoom(j);
        }
    }

    fn save_zooms(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "zoom.json", &self.zooms);
        }
    }

    /// Window position from the last session.
    pub fn saved_place(&mut self) -> Option<Place> {
        self.place = load(&self.dir, "jendela.json");
        self.place
    }
    fn save_place(&mut self) {
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        // In full screen, the position from before it is the one remembered.
        match &self.windowed {
            Some((_, w)) => wp = *w,
            None if unsafe { GetWindowPlacement(self.hwnd, &mut wp) }.is_err() => return,
            None => {}
        }
        let show = SHOW_WINDOW_CMD(wp.showCmd as i32);
        let big = show == SW_SHOWMAXIMIZED || show == SW_SHOWMINIMIZED && wp.flags.contains(WPF_RESTORETOMAXIMIZED);
        let r = wp.rcNormalPosition;
        let p = Some(Place(r.left, r.top, r.right, r.bottom, big));
        if p != self.place && Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "jendela.json", &p) {
            self.place = p;
        }
    }

    // ---- tabs ----

    fn add_tab(&mut self, url: &str, title: &str) -> usize {
        let internal = url.starts_with("madify://");
        let id = self.next_id;
        self.next_id += 1;
        let blank = self.ext_newtab().filter(|u| u == url).unwrap_or_default();
        let title = if blank.is_empty() { title } else { tr("Tab baru") };
        self.tabs.push(Tab {
            id, blank, opener: 0, readable: false, media: Vec::new(), media_wait: 0,
            page: if internal { Page::from_url(url) } else { Page::Web },
            url: if internal { String::new() } else { url.into() },
            title: if internal { String::new() } else if title.is_empty() { host_of(url).into() } else { title.into() },
            icon: self.icons.get(host_of(url)).cloned(),
            view: None, creating: false, shown: false, err: None, loading: false, back: false, fwd: false,
            audio: false, muted: false, downloads: 0, seen: Instant::now(), pip: false, burn: None, pinned: false, group: 0,
            translated: false, translating: false, tidy: 0, zoom_due: false, tidied: None,
        });
        self.tabs.len() - 1
    }

    fn activate(&mut self, i: usize) {
        let i = i.min(self.tabs.len() - 1);
        self.cur().seen = Instant::now();
        self.active = i;
        if self.tabs[i].group != 0 {
            if let Some(g) = self.groups.get_mut(self.tabs[i].group as usize - 1) {
                g.collapsed = false;
            }
        }
        self.scroll = 0;
        self.typed = false;
        self.page_full = false;
        self.hide_suggest();
        self.cur().seen = Instant::now();
        self.entered_page();
        self.focus_content();
    }

    fn entered_page(&mut self) {
        match self.cur().page {
            Page::Web => self.ensure_view(self.active),
            Page::Memory => self.mem = engine::memory_report(self.env.as_ref()),
            _ => {}
        }
    }

    fn focus_content(&mut self) {
        self.sync();
        match (self.cur().page, &self.tabs[self.active].view) {
            (Page::Web, Some(v)) => v.focus(),
            (Page::Home, _) => self.focus_url(),
            _ => unsafe {
                let _ = SetFocus(Some(self.hwnd));
            },
        }
    }

    fn focus_url(&mut self) {
        unsafe {
            let _ = SetFocus(Some(self.edit));
            SendMessageW(self.edit, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
    }

    fn ensure_view(&mut self, i: usize) {
        if self.tabs[i].view.is_some() || self.tabs[i].creating {
            return;
        }
        self.tabs[i].creating = true;
        self.tabs[i].loading = true;
        if let Some(env) = &self.env {
            if let Err(e) = engine::create_view(env, self.hwnd, self.tabs[i].id, self.private || self.tabs[i].burn.is_some()) {
                self.view_failed(i, &e);
            }
        } else if !self.env_creating {
            self.env_creating = true;
            if let Err(e) = self.start_env() {
                self.env_failed(&e);
            }
        }
    }

    /// Stop the web engine and start it again so that the DNS choice is used. Other tabs load when opened.
    fn restart_engine(&mut self) {
        if self.dl_running() {
            self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
            return;
        }
        self.dl_guard(None);
        let pid = self.tabs.iter().find_map(|t| t.view.as_ref()).map_or(0, |v| v.process());
        for t in &mut self.tabs {
            t.view = None;
            t.downloads = 0;
            t.creating = false;
            t.shown = false;
            t.loading = false;
            t.audio = false;
        }
        self.ext_pop = None;
        self.ext_synced = false;
        self.page_full = false;
        self.env = None;
        self.env_creating = true;
        // New settings are refused while the old engine process is still alive.
        self.ext_job(move || {
            engine::wait_exit(pid, 5000);
            Some(crate::crx::Msg::EngineOff)
        });
    }

    /// Write the passwords the user chose to import, now that the engine is off.
    fn add_passwords(&mut self, list: Vec<crate::passwords::Login>) {
        // A private window shares the engine, so it may still be running.
        let msg = if engine::running(&self.dir) {
            tr("Kata sandi belum diimpor karena mesin web masih dipakai. Tutup jendela privat, lalu coba lagi.").into()
        } else if let Some(n) = crate::passwords::add(&self.dir.join("mesin").join("EBWebView"), &list) {
            format!(
                "{}\n\n{}",
                trf("{} kata sandi ditambahkan. Yang sudah ada tidak diubah.", &[&n]),
                tr("Hapus berkas CSV itu sekarang, karena siapa pun yang membukanya bisa membaca semua kata sandimu.")
            )
        } else {
            tr("Kata sandi gagal disimpan. Buka satu situs dulu, lalu coba lagi.").into()
        };
        self.modals.push(Modal::Msg(msg));
    }

    pub(super) fn engine_off(&mut self) {
        if let Some(list) = self.pass_in.take() {
            self.add_passwords(list);
        }
        if let Err(e) = self.start_env() {
            self.env_failed(&e);
        } else if !self.private && (self.grab != self.want_grab() || self.engine_differs()) {
            self.modals.push(Modal::Msg(tr("Setelan mesin web belum berlaku karena jendela privat masih terbuka. Tutup jendela privat, lalu buka ulang Madify.").into()));
        }
    }

    /// Start the web engine. Private and normal windows share one engine, and WebView2 hangs without an error when
    /// their settings differ. So the old permissions stay in use for as long as that engine is alive.
    fn start_env(&mut self) -> windows::core::Result<()> {
        let used: EngineSet = load(&self.dir, "setelan-mesin.json").unwrap_or_default();
        let want = if self.private || engine::running(&self.dir) { used.clone() } else { EngineSet(self.want_grab(), self.set.ram_cache, self.set.no_gpu) };
        EngineSet(self.grab, self.lean, self.soft) = want.clone();
        if want != used {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "setelan-mesin.json", &want);
        }
        engine::create_env(&self.dir, &self.dns_url(), &self.grab, self.lean, self.soft)
    }

    /// A setting that needs a new engine was changed while the old one still runs.
    pub(super) fn engine_differs(&self) -> bool {
        self.lean != self.set.ram_cache || self.soft != self.set.no_gpu
    }

    // ---- updates ----

    /// Run update work on another thread; the result arrives through WM_UPDATE.
    fn update_job(&mut self, f: impl FnOnce() -> Option<update::Msg> + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.upd = Some(rx);
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            if let Some(m) = f() {
                let _ = tx.send(m);
                let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_UPDATE, WPARAM(0), LPARAM(0)) };
            }
        });
    }

    /// Ask for a new version shortly after opening, then every six hours.
    fn ask_update(&mut self) {
        let due = self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600));
        // The Store version is updated by the Microsoft Store.
        if self.private || !self.set.updates || !due || self.fetching || self.runtime_fix == 1 || crate::store::package().is_some() {
            return;
        }
        self.asked = Some(Instant::now());
        if let Some((api, trusted)) = update::source() {
            self.update_job(move || update::check(&api, &trusted).map(update::Msg::News));
        }
    }

    fn upgrade(&mut self) {
        let (Some(n), false) = (self.news.clone(), self.fetching) else { return };
        if self.dl_running() {
            self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
            return;
        }
        self.fetching = true;
        let dir = std::env::temp_dir().join("Madify-Update");
        self.update_job(move || {
            Some(match update::fetch(&n, &dir) {
                Ok(f) => update::Msg::Ready(f),
                Err(e) => update::Msg::Failed(e),
            })
        });
    }

    fn update_msg(&mut self) {
        let Some(m) = self.upd.as_ref().and_then(|r| r.try_recv().ok()) else { return };
        let fail = |e: String| Modal::Msg(format!("{}\n\n{e}", tr("Pembaruan gagal. Coba lagi nanti.")));
        match m {
            update::Msg::News(n) => self.news = Some(n),
            update::Msg::Ready(setup) => {
                // The installer waits for Madify to close, replaces this exe, then opens it again.
                self.fetching = false;
                let r = std::env::current_exe().and_then(|e| std::process::Command::new(setup).arg("--update").arg(e).spawn());
                match r {
                    Ok(_) => self.handle(Ev::ForceQuit),
                    Err(e) => self.modals.push(fail(e.to_string())),
                }
            }
            update::Msg::Failed(e) => {
                self.fetching = false;
                self.modals.push(fail(e));
            }
            update::Msg::Runtime(Ok(())) => {
                self.runtime_fix = 2;
                // The engine exists now: open the tabs that were waiting for it.
                for i in 0..self.tabs.len() {
                    if self.tabs[i].page == Page::Web {
                        self.ensure_view(i);
                    }
                }
            }
            update::Msg::Runtime(Err(e)) => {
                self.runtime_fix = 2;
                self.modals.push(Modal::Msg(format!(
                    "{}\n\n{e}\n\n{}",
                    tr("Madify tidak bisa memasang WebView2 sendiri. Pasang dari alamat ini, lalu buka Madify lagi:"),
                    engine::RUNTIME_URL
                )));
            }
        }
    }

    fn view_failed(&mut self, i: usize, e: &windows::core::Error) {
        self.tabs[i].creating = false;
        self.tabs[i].loading = false;
        self.modals.push(Modal::Msg(format!("{}\n\n{e}", tr("Halaman tidak bisa dibuka."))));
    }

    fn env_failed(&mut self, e: &windows::core::Error) {
        self.env_creating = false;
        for t in &mut self.tabs {
            t.creating = false;
            t.loading = false;
        }
        // 0x80070002 (file not found) usually means the WebView2 Runtime is not installed at all, common on a clean
        // Windows 10. Install it (once per run) instead of only reporting the error; the tabs open by themselves
        // when it succeeds (see Msg::Runtime).
        if self.runtime_fix == 0 && ((e.code().0 as u32) == 0x8007_0002 || engine::webview_missing()) {
            self.runtime_fix = 1;
            self.modals.push(Modal::Msg(tr("WebView2 Runtime belum terpasang di komputer ini. Madify akan mengunduh dan memasangnya dari Microsoft sekarang. Biarkan internet menyala, ini bisa beberapa menit. Tekan OK untuk mulai memasang.").into()));
            self.update_job(move || Some(update::Msg::Runtime(engine::ensure_runtime())));
            return;
        }
        if self.runtime_fix == 1 {
            // The installer is already downloading/installing in the background and the tabs open by themselves
            // when it finishes (see Msg::Runtime), so a retry that fails meanwhile needs no second popup.
            return;
        }
        self.modals.push(Modal::Msg(format!(
            "{}\n\n{e}",
            tr("Mesin web (WebView2 Runtime) tidak bisa dijalankan. Pastikan sudah terpasang dan disk tidak penuh.")
        )));
    }

    fn open_new(&mut self, url: &str) {
        self.open_with(url, None);
    }

    fn open_with(&mut self, url: &str, burn: Option<Instant>) {
        let i = self.add_tab(url, "");
        self.tabs[i].burn = burn;
        // Place it next to the active tab, like other browsers.
        let t = self.tabs.remove(i);
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.tabs.insert(at, t);
        self.activate(at);
    }

    /// Links from the same tab line up in the order they were opened.
    fn open_back(&mut self, from: u64, url: &str) {
        let Some(own) = self.index(from) else { return };
        let i = self.add_tab(url, "");
        let mut t = self.tabs.remove(i);
        (t.burn, t.opener) = (self.tabs[own].burn, from);
        let mut at = own + 1;
        while self.tabs.get(at).is_some_and(|t| t.opener == from) {
            at += 1;
        }
        self.tabs.insert(at, t);
        if at <= self.active {
            self.active += 1;
        }
        self.ensure_view(at);
    }

    fn navigate(&mut self, url: &str) {
        self.typed = false;
        self.hide_suggest();
        self.scroll = 0;
        if url.to_ascii_lowercase().starts_with("madify://") {
            self.cur().page = Page::from_url(url);
            self.entered_page();
        } else {
            let icon = self.icons.get(host_of(url)).cloned();
            let t = self.cur();
            t.page = Page::Web;
            t.url = url.into();
            t.title = host_of(url).into();
            t.icon = icon;
            t.loading = true;
            t.err = None;
            match &t.view {
                Some(v) => {
                    if !v.go(url) {
                        t.loading = false;
                        self.modals.push(Modal::Msg(format!("{}\n{url}", tr("Alamat tidak valid:"))));
                    }
                }
                None => self.ensure_view(self.active),
            }
        }
        self.focus_content();
    }

    fn open_page(&mut self, p: Page) {
        let url = p.info().map_or("madify://home", |x| x.1);
        if let Some(i) = self.tabs.iter().position(|t| t.page == p) {
            self.activate(i);
        } else if self.cur().page == Page::Home && self.cur().view.is_none() && self.cur().burn.is_none() {
            self.navigate(url);
        } else {
            self.open_new(url);
        }
    }

    /// The same button closes its page again when it is showing.
    fn toggle_page(&mut self, p: Page) {
        if self.cur().page == p && self.tabs.len() > 1 {
            self.close(self.active, false);
        } else {
            self.open_page(p);
        }
    }

    fn close(&mut self, i: usize, force: bool) {
        if !force && self.dl_busy(Some(self.tabs[i].id)) {
            self.modals.push(Modal::ConfirmClose(self.tabs[i].id));
            return;
        }
        if self.tabs.len() == 1 {
            self.quit();
            return;
        }
        self.dl_guard(Some(self.tabs[i].id));
        let t = self.tabs.remove(i);
        if t.page == Page::Web && t.burn.is_none() {
            self.closed.push((t.url.clone(), t.title.clone()));
            if self.closed.len() > 25 {
                self.closed.remove(0);
            }
        }
        drop(t);
        if i == self.active {
            self.active = i.min(self.tabs.len() - 1);
            self.activate(self.active);
        } else if i < self.active {
            self.active -= 1;
        }
    }

    /// Run a media lookup in the background; its answer arrives as `Ev::MediaMsg`.
    fn media_probe(&self, id: u64, of: String, look: impl FnOnce() -> Vec<crate::media::MediaItem> + Send + 'static) {
        let (tx, hwnd) = (self.media_tx.clone(), self.hwnd.0 as isize);
        std::thread::spawn(move || {
            let _ = tx.send((id, of, look()));
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_MEDIA, WPARAM(0), LPARAM(0)) };
        });
    }

    /// Open the media menu once every answer is in, if the user is still on that tab.
    fn media_ready(&mut self, id: u64) {
        let t = &self.tabs[self.active];
        if t.id == id && t.media_wait == 0 && t.page == Page::Web {
            self.modals.push(if t.media.is_empty() {
                Modal::Msg(tr("Tidak ada media yang terdeteksi di halaman ini.").into())
            } else {
                Modal::MediaMenu
            });
        }
    }

    fn quit(&mut self) {
        if self.dl_busy(None) {
            self.modals.push(Modal::ConfirmQuit);
        } else {
            self.dl_guard(None);
            self.save_all();
            self.modals.push(Modal::Destroy);
        }
    }

    // ---- storage ----

    fn store<T: serde::Serialize + ?Sized>(dir: &std::path::Path, warned: &mut bool, modals: &mut Vec<Modal>, name: &str, v: &T) -> bool {
        let ok = store::save(dir, name, v);
        if !ok && !*warned {
            *warned = true;
            modals.push(Modal::Msg(tr("Data Madify gagal disimpan. Periksa ruang kosong di disk.").into()));
        }
        ok
    }
    fn save_settings(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "pengaturan.json", &self.set);
        }
    }
    fn save_marks(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "bookmark.json", &self.marks);
        }
    }
    /// Rearrange the tabs: pinned ones to the left, then grouped by color, with the rest following. Drops empty
    /// groups and renumbers the ids by order of appearance.
    fn regroup(&mut self) {
        let mut map = [0u8; 256];
        let mut newg: Vec<store::Group> = Vec::new();
        for t in &self.tabs {
            let g = t.group as usize;
            if g != 0 && map[g] == 0 {
                if let Some(info) = self.groups.get(g - 1) {
                    newg.push(info.clone());
                    map[g] = newg.len() as u8;
                }
            }
        }
        for t in &mut self.tabs {
            if t.group != 0 {
                t.group = map[t.group as usize];
            }
        }
        self.groups = newg;
    }

    fn reorder(&mut self) {
        self.regroup();
        let aid = self.tabs[self.active].id;
        let mut order: Vec<usize> = (0..self.tabs.len()).collect();
        // A group gathers where its first tab is; tabs without a group keep their order.
        let first = |g: u8| self.tabs.iter().position(|t| t.group == g).unwrap_or(0);
        order.sort_by_key(|&i| (!self.tabs[i].pinned, if self.tabs[i].group == 0 { i } else { first(self.tabs[i].group) }));
        if order.iter().enumerate().all(|(n, &i)| n == i) {
            return;
        }
        let mut old: Vec<Option<Tab>> = self.tabs.drain(..).map(Some).collect();
        self.tabs = order.into_iter().map(|i| old[i].take().unwrap()).collect();
        self.active = self.index(aid).unwrap_or(0);
    }

    fn save_all(&mut self) {
        if self.private {
            return;
        }
        self.save_place();
        if self.history_dirty {
            self.history_dirty =
                !Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "riwayat.json", &self.history);
        }
        // Ember tabs are never written to disk.
        let s = Session {
            tabs: self
                .tabs
                .iter()
                .filter(|t| t.burn.is_none())
                .map(|t| store::SavedTab {
                    url: t.page.info().map_or(t.url.clone(), |p| p.1.into()),
                    title: t.title.clone(),
                    pinned: t.pinned,
                    group: t.group,
                })
                .collect(),
            active: self.tabs[..self.active].iter().filter(|t| t.burn.is_none()).count(),
            groups: self.groups.clone(),
        };
        let raw = serde_json::to_string(&s).unwrap_or_default();
        if raw != self.saved_session
            && Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "sesi.json", &s)
        {
            self.saved_session = raw;
        }
    }

    /// Load the saved bookmark logos, then fetch missing or outdated ones from their sites.
    pub(super) fn load_icons(&mut self) {
        if self.private {
            return;
        }
        self.read_icons();
        let mut want: Vec<String> = Vec::new();
        for b in self.marks.iter().filter(|b| b.url.starts_with("http")) {
            let host = host_of(&b.url);
            if icon::stale(&self.dir, host) && self.icons_asked.insert(host.to_string()) {
                want.push(b.url.clone());
            }
        }
        if want.is_empty() {
            return;
        }
        let (dir, tx, hwnd) = (self.dir.clone(), self.ext_tx.clone(), self.hwnd.0 as isize);
        let next = std::sync::Arc::new((want, std::sync::atomic::AtomicUsize::new(0)));
        for _ in 0..next.0.len().min(3) {
            let (dir, tx, next) = (dir.clone(), tx.clone(), next.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1)); // the first page goes first
                while let Some(url) = next.0.get(next.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    if icon::fetch(&dir, url) && tx.send(crate::crx::Msg::Icon(host_of(url).to_string())).is_ok() {
                        let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_EXT, WPARAM(0), LPARAM(0)) };
                    }
                }
            });
        }
    }

    pub(super) fn read_icons(&mut self) {
        let hosts: std::collections::HashSet<String> = self.marks.iter().map(|b| host_of(&b.url).to_string()).collect();
        for h in hosts {
            if !self.icons.contains_key(&h) {
                if let Some(img) = std::fs::read(store::icon_file(&self.dir, &h)).ok().and_then(|b| Image::from_bytes(&b)) {
                    self.icons.insert(h, Rc::new(img));
                }
            }
        }
    }

    fn visit(&mut self, i: usize) {
        let t = &self.tabs[i];
        if self.private || t.burn.is_some() || !t.url.starts_with("http") {
            return;
        }
        if self.history.last().is_some_and(|v| v.url == t.url) {
            return;
        }
        self.history.push(Visit { url: t.url.clone(), title: t.title.clone(), time: now() });
        if self.history.len() > HISTORY_MAX {
            let n = self.history.len() - HISTORY_MAX;
            self.history.drain(..n);
        }
        self.history_dirty = true;
    }

    // ---- events ----

    fn handle(&mut self, ev: Ev) {
        let mut paint = true;
        match ev {
            Ev::EnvReady(Ok(env)) => {
                self.env_creating = false;
                self.env = Some(env);
                for i in 0..self.tabs.len() {
                    if std::mem::take(&mut self.tabs[i].creating) {
                        self.ensure_view(i);
                    }
                }
            }
            Ev::EnvReady(Err(e)) => self.env_failed(&e),
            Ev::ViewReady(id, r) => self.view_ready(id, r),
            Ev::EngineDied => {
                if self.env.take().is_some() {
                    self.ext_pop = None;
                    self.ext_synced = false;
                    for t in &mut self.tabs {
                        t.view = None;
                        t.creating = false;
                        t.shown = false;
                        t.loading = false;
                        t.downloads = 0;
                        t.audio = false;
                        t.translated = false;
                        t.translating = false;
                    }
                    self.page_full = false;
                    let again = self.last_death.is_some_and(|d| d.elapsed() < Duration::from_secs(20));
                    self.last_death = Some(Instant::now());
                    if again {
                        self.cur().page = Page::Home;
                        self.modals.push(Modal::Msg(tr("Mesin web berhenti berulang kali. Tab dikembalikan ke home page.").into()));
                    } else {
                        self.entered_page();
                    }
                }
            }
            Ev::Title(id, t) => {
                if let Some(i) = self.index(id) {
                    let url = self.tabs[i].url.clone();
                    let burn = self.tabs[i].burn.is_some();
                    if let Some(v) = self.history.iter_mut().rev().take(20).find(|v| !burn && v.url == url) {
                        v.title = t.clone();
                        self.history_dirty = true;
                    }
                    self.tabs[i].title = t;
                }
            }
            Ev::Source(id, url, new_doc) => {
                if let Some(i) = self.index(id) {
                    let moved = host_of(&url) != host_of(&self.tabs[i].url);
                    if moved {
                        self.tabs[i].icon = self.icons.get(host_of(&url)).cloned();
                    }
                    // Sites such as YouTube change pages without reloading.
                    let t = &mut self.tabs[i];
                    if !new_doc && t.tidy == 0 && url != t.url && t.tidied.is_none_or(|a| a.elapsed() > Duration::from_secs(60)) {
                        t.tidy = 3;
                    }
                    self.tabs[i].url = url;
                    // Ember tabs keep whatever was set until they move to another site.
                    if moved || new_doc && self.tabs[i].burn.is_none() {
                        self.tabs[i].zoom_due = new_doc;
                        self.fit_zoom(i);
                    }
                    if !new_doc {
                        self.visit(i);
                    }
                }
            }
            Ev::Loading(id) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].loading = true;
                    self.tabs[i].err = None;
                    self.tabs[i].pip = false;
                    self.tabs[i].readable = false;
                    self.tabs[i].forget_media();
                }
            }
            Ev::First(id) => {
                if let Some(t) = self.index(id).map(|i| &self.tabs[i]) {
                    if let Some(v) = &t.view {
                        v.go(&t.url);
                    }
                }
            }
            Ev::Loaded(engine::POP_ID, ..) => self.ext_loaded(),
            Ev::Loaded(id, ok, code) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].loading = false;
                    self.tabs[i].zoom_due = false;
                    self.tabs[i].err = if ok { None } else { engine::why_failed(code) };
                    if ok {
                        self.tabs[i].tidy = 2;
                        self.visit(i);
                        if let Some(v) = self.tabs[i].view.as_ref().filter(|_| self.tabs[i].url.starts_with("http")) {
                            v.ask_readable(id);
                        }
                    }
                }
            }
            Ev::Nav(id, b, f) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].back = b;
                    self.tabs[i].fwd = f;
                }
            }
            Ev::Favicon(id, img, bytes) => {
                if let Some(i) = self.index(id) {
                    let host = host_of(&self.tabs[i].url).to_string();
                    let img = img.map(Rc::new);
                    let marked = self.marks.iter().any(|b| host_of(&b.url) == host);
                    // A sharper bookmark logo is not replaced by the small one from the page.
                    let sharper = marked && matches!((self.icons.get(&host), &img), (Some(a), Some(b)) if a.size().0 > b.size().0);
                    if let Some(m) = &img {
                        if self.icons.len() > 200 {
                            let marks = &self.marks;
                            self.icons.retain(|h, _| marks.iter().any(|b| host_of(&b.url) == h));
                        }
                        if !sharper {
                            self.icons.insert(host.clone(), m.clone());
                        }
                    }
                    // Save the site's logo so that bookmarks keep it after Madify is reopened.
                    if !self.private && !bytes.is_empty() {
                        if marked && !sharper {
                            let _ = std::fs::write(store::icon_file(&self.dir, &host), &bytes);
                        }
                        if self.fav_bytes.len() > 60 {
                            self.fav_bytes.clear();
                        }
                        self.fav_bytes.insert(host, bytes);
                    }
                    self.tabs[i].icon = img;
                }
            }
            Ev::Audio(id, on) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].audio = on;
                    self.tabs[i].seen = Instant::now();
                }
            }
            Ev::Download(id, d) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].downloads = (self.tabs[i].downloads + d).max(0);
                }
                self.dl_poll();
            }
            Ev::PageFullscreen(id, on) => {
                if self.tabs[self.active].id == id {
                    self.page_full = on;
                }
            }
            Ev::OpenTab(id, u) => {
                // Links from an Ember tab stay in one, with the same time left.
                let burn = self.index(id).and_then(|i| self.tabs[i].burn);
                self.open_with(&u, burn);
            }
            Ev::OpenBack(id, u) => self.open_back(id, &u),
            Ev::Search(id, t) => {
                let u = store::search(&t, self.set.engine);
                self.handle(Ev::OpenTab(id, u));
            }
            Ev::Readable(id, yes) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].readable = yes && self.tabs[i].page == Page::Web;
                }
            }
            Ev::UrlCom => match store::dotcom(&self.edit_text()) {
                Some(u) => self.navigate(&u),
                None => self.handle(Ev::UrlEnter),
            },
            Ev::MarkRename(i) => {
                if let Some(t) = self.marks.get(i).map(|m| m.title.clone()) {
                    self.mark_for = i;
                    self.open_name(ui::MARK_NAME, &t);
                }
            }
            Ev::CloseTab(engine::POP_ID) => self.ext_pop = None,
            Ev::CloseTab(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            Ev::ForceClose(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, true);
                }
            }
            Ev::CloseOthers(id) => {
                if let Some(i) = self.index(id) {
                    self.activate(i);
                    // Tabs that are downloading are not closed along with the others.
                    self.tabs.retain(|t| t.id == id || t.downloads > 0);
                    self.active = self.index(id).unwrap_or(0);
                }
            }
            Ev::Duplicate(id) => {
                if let Some(i) = self.index(id) {
                    let t = &self.tabs[i];
                    let u = t.page.info().map_or(t.url.clone(), |p| p.1.into());
                    let burn = t.burn;
                    self.open_with(&u, burn);
                }
            }
            Ev::Mute(id) => {
                if let Some(i) = self.index(id) {
                    let t = &mut self.tabs[i];
                    t.muted = !t.muted;
                    if let Some(v) = &t.view {
                        v.mute(t.muted);
                    }
                }
            }
            Ev::GroupMenu(id) => {
                if self.index(id).is_some() {
                    self.modals.push(Modal::GroupMenu(id));
                }
            }
            Ev::Pin(id) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].pinned = !self.tabs[i].pinned;
                    if self.tabs[i].pinned {
                        self.tabs[i].group = 0;
                    }
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::Group(id, g) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].group = if self.tabs[i].group == g { 0 } else { g };
                    if self.tabs[i].group != 0 {
                        self.tabs[i].pinned = false;
                    }
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::NewGroup(id) => {
                if let Some(i) = self.index(id) {
                    let color = (self.groups.len() % 6) as u8 + 1;
                    let name = trf("Grup {}", &[&(self.groups.len() + 1)]);
                    self.groups.push(store::Group { color, name, collapsed: false });
                    self.tabs[i].group = self.groups.len() as u8;
                    self.tabs[i].pinned = false;
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::Recolor(g, c) => {
                if let Some(info) = self.groups.get_mut(g as usize - 1) {
                    info.color = c;
                    self.save_all();
                }
            }
            Ev::Collapse(g) => {
                let collapsing = self.groups.get(g as usize - 1).is_some_and(|i| !i.collapsed);
                if collapsing && self.tabs[self.active].group == g {
                    match (0..self.tabs.len()).find(|&j| self.tabs[j].group != g) {
                        Some(j) => self.activate(j),
                        None => return,
                    }
                }
                if let Some(info) = self.groups.get_mut(g as usize - 1) {
                    info.collapsed = collapsing;
                    self.save_all();
                }
            }
            Ev::RenameGroup(g) => self.open_rename(g),
            Ev::ProfileMenu => self.modals.push(Modal::ProfileMenu),
            Ev::SwitchProfile(name) => self.switch_profile(&name),
            Ev::NewProfile => self.open_new_profile(),
            Ev::OpenMark(u) => self.navigate(&u),
            Ev::MarkDir(f) => {
                self.mark_dir = f;
                self.scroll = 0;
                self.open_page(Page::Bookmarks);
            }
            Ev::MoveMenu(i) => self.modals.push(Modal::MoveMenu(i)),
            Ev::MoveMark(i, f) => {
                if self.marks.get(i).is_some_and(|m| m.folder != f) {
                    store::move_mark(&mut self.marks, i, f);
                    self.save_marks();
                }
            }
            Ev::FolderNew(i) => {
                self.mark_for = i;
                self.open_name(ui::FOLDER_NEW, "");
            }
            Ev::FolderRename(i) => {
                if let Some(f) = self.marks.get(i).map(|m| m.folder.clone()) {
                    self.mark_for = i;
                    self.open_name(ui::FOLDER_NAME, &f);
                }
            }
            Ev::FolderOpen(f) => {
                // Limited so that a large folder does not open hundreds of tabs at once.
                let l: Vec<String> = self.marks.iter().filter(|m| m.folder == f).take(20).map(|m| m.url.clone()).collect();
                l.iter().for_each(|u| self.open_new(u));
            }
            Ev::FolderFree(f) => {
                self.marks.iter_mut().filter(|m| m.folder == f).for_each(|m| m.folder.clear());
                self.save_marks();
            }
            Ev::FolderAsk(f) => self.modals.push(Modal::AskFolder(f)),
            Ev::FolderDel(f) => {
                self.marks.retain(|m| m.folder != f);
                self.save_marks();
            }
            Ev::DelBookmark(i) => {
                if i < self.marks.len() {
                    self.marks.remove(i);
                    self.save_marks();
                }
            }
            Ev::DelHistory(i) => {
                let n = self.history.len();
                if i < n {
                    self.history.remove(n - 1 - i);
                    self.history_dirty = true;
                    self.save_all();
                }
            }
            Ev::Wallpaper(w) => {
                self.set.wallpaper = w;
                self.wall = None;
                self.save_settings();
            }
            Ev::PickedImage(p) => self.use_image(p),
            Ev::ClearHistory => {
                self.history.clear();
                self.history_dirty = true;
                // The zoom list names sites too.
                if !std::mem::take(&mut self.zooms).is_empty() {
                    self.save_zooms();
                }
                self.closed.clear();
                self.scroll = 0;
                self.save_all();
            }
            Ev::ClearData => match self.tabs.iter().filter(|t| t.burn.is_none()).find_map(|t| t.view.as_ref()) {
                Some(v) => {
                    v.clear_data();
                    self.modals.push(Modal::Msg(tr("Cookie, cache, dan data situs dihapus.").into()));
                }
                None => self.modals.push(Modal::Msg(tr("Buka satu situs dulu, lalu coba lagi. Mesin web sedang tidak menyala.").into())),
            },
            Ev::Cmd(c) => self.command(c),
            Ev::Go(t) => {
                let u = store::resolve(&t, self.set.engine);
                self.open_new(&u);
            }
            Ev::Size(min) => {
                self.minimized = min;
                if min && !self.asking() {
                    self.close_pop();
                }
                self.cur().seen = Instant::now();
                self.hide_suggest();
                // The window was minimized: nothing is visible, so put the tabs to sleep at once and release their
                // memory, which keeps Madify light while working in other applications. sync() first so that the
                // view is hidden (required by TrySuspend), only then suspend.
                if min {
                    self.sync();
                    self.sleep_all_now();
                } else {
                    self.ext_msg(); // installations that finished while the window was minimized
                }
            }
            Ev::Moved => {
                self.hide_suggest();
                if let Some(v) = &self.cur().view {
                    v.moved();
                }
                paint = false;
            }
            Ev::Dpi(d) => {
                self.screen_dpi = d as i32;
                self.rescale();
            }
            Ev::Focus => {
                // The user may have just returned from Windows settings.
                self.is_default = crate::shell::is_default();
                if self.cur().page == Page::Web && !self.minimized {
                    if let Some(v) = &self.cur().view {
                        v.focus();
                    }
                }
                paint = false;
            }
            Ev::Save => self.save_all(),
            Ev::Tick => {
                self.ask_update();
                self.refresh_exts();
                paint = self.tick();
            }
            Ev::Update => self.update_msg(),
            Ev::SceneReady => {
                if let Some((key, w, h, px)) = self.painting.take().and_then(|r| r.try_recv().ok()) {
                    let dc = unsafe { GetDC(Some(self.hwnd)) };
                    self.wall = Some((key, Surface::from_pixels(dc, &px, w, h)));
                    unsafe { ReleaseDC(Some(self.hwnd), dc) };
                }
            }
            Ev::MouseDown(x, y, b) => self.mouse_down(x, y, b),
            Ev::MouseUp(x, y) => self.mouse_up(x, y),
            Ev::MouseMove(x, y, left) => paint = self.mouse_move(x, y, left),
            Ev::MouseLeave => {
                self.side_hover(false);
                paint = self.hover.take().is_some();
            }
            Ev::Pip(id, on, off) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].pip = on;
                }
                if !on && !off {
                    self.modals.push(Modal::Msg(tr("Tidak ada video yang bisa dipindah di halaman ini. Putar videonya dulu, lalu coba lagi.").into()));
                }
            }
            Ev::Import(f) => self.import(&f),
            Ev::ImportFile => self.modals.push(Modal::ImportFile),
            Ev::PassFile(f) => match std::fs::read(&f).ok().and_then(|b| crate::passwords::read(&b)) {
                Some((v, skipped)) if !v.is_empty() => self.modals.push(Modal::AskPass(v, skipped)),
                _ => self.modals.push(Modal::Msg(tr("Tidak ada kata sandi situs di berkas itu. Pakai berkas CSV hasil ekspor kata sandi dari browser atau pengelola kata sandi.").into())),
            },
            Ev::PassGo(v) => {
                if self.dl_running() {
                    self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
                } else {
                    self.pass_in = Some(v);
                    self.restart_engine();
                }
            }
            Ev::ExportMarks(f) => {
                let m = match std::fs::write(&f, crate::shell::to_html(&self.marks)) {
                    Ok(_) => trf("{} bookmark disimpan ke berkas.", &[&self.marks.len()]),
                    Err(e) => format!("{}\n\n{e}", tr("Bookmark gagal disimpan ke berkas.")),
                };
                self.modals.push(Modal::Msg(m));
            }
            Ev::Ext(e) => self.ext_event(e),
            Ev::ExtMsg => self.ext_msg(),
            Ev::InstallCrx(id) => self.fetch_ext(id),
            Ev::TrReq(id, raw) => {
                let v = serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_default();
                if v["kind"] == "state" {
                    if let Some(i) = self.index(id) {
                        self.tabs[i].translated = v["on"] == true;
                        self.tabs[i].translating = v["busy"] == true;
                    }
                } else {
                    let (tx, hwnd) = (self.tr_tx.clone(), self.hwnd.0 as isize);
                    std::thread::spawn(move || {
                        if let Some(reply) = crate::translate::handle_req(&raw) {
                            let _ = tx.send((id, reply));
                            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_TRANSLATE, WPARAM(0), LPARAM(0)) };
                        }
                    });
                    paint = false;
                }
            }
            Ev::TrMsg => {
                while let Ok((id, reply)) = self.tr_rx.try_recv() {
                    if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
                        v.post_msg(&reply);
                    }
                }
                paint = false;
            }
            Ev::TrPage => {
                let t = &self.tabs[self.active];
                match &t.view {
                    Some(v) if t.page == Page::Web && t.url.starts_with("http") => v.translate_page(&self.set.tr_lang),
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
            }
            Ev::TrRestore => {
                if let Some(v) = self.cur().view.as_ref() {
                    v.translate_restore();
                }
            }
            Ev::TrQuick => {
                self.set.tr_quick = !self.set.tr_quick;
                self.save_settings();
                self.sync_translate_cfg();
            }
            Ev::TrLang(code) => {
                self.set.tr_lang = code;
                self.save_settings();
                self.sync_translate_cfg();
                self.handle(Ev::TrPage);
            }
            Ev::LoadCrx if !self.private => self.modals.push(Modal::LoadCrx),
            Ev::LoadCrx => {}
            Ev::LoadFolder if !self.private => self.modals.push(Modal::LoadFolder),
            Ev::LoadFolder => {}
            Ev::FolderPicked(path) => self.open_ext_folder(path),
            Ev::DownloadDir(path) => {
                self.set.downloads = path.display().to_string();
                self.save_settings();
                if let Some(v) = self.tabs.iter().find_map(|t| t.view.as_ref()) {
                    v.download_dir(&self.set.downloads); // applies to every tab
                }
            }
            Ev::CrxPicked(path) => self.open_crx(path),
            Ev::Wheel(d) if self.over_side() => self.side_scroll -= d * self.s(74) / 120,
            Ev::Wheel(d) => self.scroll = (self.scroll - d * self.s(90) / 120).clamp(0, self.scroll_max),
            Ev::UrlTyped => {
                self.typed = true;
                self.sugg = suggest(&self.edit_text(), &self.marks, &self.history, 7);
                self.sugg_sel = -1;
                self.show_suggest();
                paint = false;
            }
            Ev::UrlEnter => {
                let t = self.edit_text();
                if !t.trim().is_empty() {
                    if !self.typed_dns(&t) {
                        let u = store::resolve(&t, self.set.engine);
                        self.navigate(&u);
                    }
                }
            }
            Ev::EditMenu => {
                if unsafe { GetFocus() } != self.edit {
                    self.focus_url();
                }
                self.modals.push(Modal::EditMenu);
            }
            Ev::MediaFound(id, item) => {
                if let Some(i) = self.index(id) {
                    crate::media::merge_item(&mut self.tabs[i].media, item);
                }
            }
            Ev::MediaPage(id, v) => {
                let Some(i) = self.index(id) else { return };
                let t = &mut self.tabs[i];
                t.media_wait = t.media_wait.saturating_sub(1);
                let (title, ua, items) = crate::media::parse_page(&v);
                let url = t.url.clone();
                crate::media::enrich_from_dom(&mut t.media, if title.is_empty() { &t.title } else { &title }, &ua, &items, &url);
                for m in t.media.iter_mut().filter(|m| m.kind == crate::media::Kind::Hls && !m.probed).take(4) {
                    let Some(v) = &t.view else { break };
                    m.probed = true;
                    t.media_wait += 1;
                    let item = m.clone();
                    v.cookies_for(&m.url, move |cookie| post(Ev::MediaProbe(id, item, cookie)));
                }
                self.media_ready(id);
            }
            Ev::MediaProbe(id, item, cookie) => {
                self.media_probe(id, item.canonical.clone(), move || crate::media::probe_hls(&item, &cookie));
            }
            Ev::MediaMsg => {
                while let Ok((id, of, items)) = self.media_rx.try_recv() {
                    let Some(i) = self.index(id) else { continue };
                    let t = &mut self.tabs[i];
                    // The tab moved to another page while this was being read.
                    if t.media_wait == 0 {
                        continue;
                    }
                    t.media_wait -= 1;
                    let Some(at) = t.media.iter().position(|m| m.canonical == of) else { continue };
                    // The playlist makes room for the qualities it lists.
                    t.media.remove(at);
                    items.into_iter().for_each(|m| crate::media::merge_item(&mut t.media, m));
                    self.media_ready(id);
                }
            }
            Ev::MediaDl(item) => {
                let t = &self.tabs[self.active];
                let keep = !self.private && t.burn.is_none();
                match &t.view {
                    Some(v) => {
                        let url = item.url.clone();
                        v.cookies_for(&url, move |cookie| post(Ev::MediaGo(item, cookie, keep)));
                    }
                    None => post(Ev::MediaGo(item, String::new(), keep)),
                }
            }
            Ev::MediaGo(item, cookie, keep) if self.set.ask_dl => self.modals.push(Modal::SaveAs(Save::Media(item, cookie, keep))),
            Ev::MediaGo(item, cookie, keep) => self.dl_media(item, cookie, keep, None),
            Ev::MediaTo(item, cookie, keep, dir) => self.dl_media(item, cookie, keep, Some(dir)),
            Ev::Tool(i) => {
                self.set.tools = if i == ui::TOOL_RESET { store::TOOLS_DEFAULT } else { self.set.tools ^ 1 << i };
                self.save_settings();
            }
            Ev::HomePart(i) => {
                self.set.home = if i == ui::TOOL_RESET { store::HOME_DEFAULT } else { self.set.home ^ 1 << i };
                self.save_settings();
            }
            Ev::Awake(url) => {
                if store::on_site(&self.set.awake, &url) {
                    self.set.awake.retain(|d| !store::on_site(std::slice::from_ref(d), &url));
                } else {
                    self.keep_awake(&url);
                }
                self.save_settings();
            }
            Ev::EditDo(m) => unsafe {
                let _ = SetFocus(Some(self.edit));
                // Sent through the queue: the box answers with EN_CHANGE, which needs this App.
                let all = m == 0x00B1; // EM_SETSEL
                let _ = PostMessageW(Some(self.edit), m, WPARAM(0), LPARAM(if all { -1 } else { 0 }));
            },
            Ev::PasteGo => {
                let t = store::one_line(&crate::clip_text(self.hwnd));
                if !t.is_empty() {
                    self.set_edit(&t);
                    self.typed = true;
                    self.handle(Ev::UrlEnter);
                }
            }
            Ev::UrlEsc => {
                if self.sugg.is_empty() {
                    self.typed = false;
                    self.shown_url.1 = "\0".into();
                    self.sync();
                    if self.cur().page != Page::Home {
                        self.focus_content();
                    }
                }
                self.hide_suggest();
            }
            Ev::UrlArrow(d) => {
                if !self.sugg.is_empty() {
                    let n = self.sugg.len() as i32;
                    self.sugg_sel = if self.sugg_sel < 0 && d < 0 { n - 1 } else { (self.sugg_sel + d).rem_euclid(n) };
                    let u = self.sugg[self.sugg_sel as usize].url.clone();
                    self.set_edit(&u);
                    unsafe {
                        SendMessageW(self.edit, 0x00B1, Some(WPARAM(u.len())), Some(LPARAM(u.len() as isize)));
                        let _ = InvalidateRect(Some(self.popup), None, false);
                    }
                }
                paint = false;
            }
            Ev::UrlBlur => self.hide_suggest(),
            Ev::SuggestClick(y) => {
                let i = (y / self.s(40)).max(0) as usize;
                if let Some(b) = self.sugg.get(i) {
                    let u = b.url.clone();
                    self.navigate(&u);
                }
            }
            Ev::DlAsk(a) => self.modals.push(Modal::SaveAs(Save::File(a))),
            Ev::Zoomed(id) => {
                if let Some(i) = self.index(id) {
                    if self.tabs[i].zoom_due {
                        self.fit_zoom(i);
                    } else {
                        self.keep_zoom(i);
                    }
                }
                paint = false;
            }
            Ev::DlNew(id, op) => {
                self.dl_new(id, op);
                // A download link is not a page: the address returns to the page being shown.
                if let Some(i) = self.index(id) {
                    let src = self.tabs[i].view.as_ref().map(|v| v.source()).unwrap_or_default();
                    if src.starts_with("http") || src.starts_with("file") {
                        self.tabs[i].url = src;
                    } else {
                        self.tabs[i].page = Page::Downloads;
                    }
                }
            }
            Ev::SideTick => {
                let _ = unsafe { KillTimer(Some(self.hwnd), 5) };
                paint = self.side_open != self.side_hot;
                self.side_open = self.side_hot;
            }
            Ev::WebBack(x, y) => {
                // While the tab has history, the web engine goes back. Once it runs out, do the same as the Back
                // button.
                let a = self.content;
                let t = &self.tabs[self.active];
                let inside = x >= a.left && x < a.right && y >= a.top && y < a.bottom;
                if inside && t.page == Page::Web && !t.back && !t.creating {
                    self.command(Cmd::Back);
                }
            }
            Ev::DlTick => {
                self.dl_poll();
                paint = !self.minimized;
            }
            Ev::LoginDone => self.login_done(),
            Ev::SyncDone => self.sync_done(),
            Ev::Dom(id) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].translated = false;
                    self.tabs[i].translating = false;
                }
                if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
                    v.paper(0xffffff);
                }
                paint = false;
            }
            Ev::Peek => {
                let mut p = POINT::default();
                let mut r = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut p);
                    let _ = ScreenToClient(self.hwnd, &mut p);
                    let _ = GetClientRect(self.hwnd, &mut r);
                }
                let typing = unsafe { GetFocus() } == self.edit;
                let inside = p.x >= 0 && p.x < r.right;
                let want = inside && p.y >= 0 && (p.y <= 1 || self.peek && p.y < self.chrome_h() + self.s(24))
                    || self.peek && (typing || self.pop.is_some());
                paint = want != self.peek;
                self.peek = want;
            }
            Ev::Key(k) => match VIRTUAL_KEY(k) {
                VK_RIGHT if lang::rtl() => self.intro_go(1),
                VK_RETURN | VK_RIGHT => self.intro_go(0),
                VK_LEFT => self.intro_go(!lang::rtl() as _),
                _ => paint = false,
            },
            Ev::Anim => self.step(),
            Ev::Theme => {
                paint = self.set.mode == 0 && crate::system_dark() != self.dark;
                if paint {
                    self.apply_mode();
                }
            }
            Ev::Douse => {
                let mut n = 0;
                for t in self.tabs.iter_mut().filter(|t| t.can_sleep(&self.set.awake)) {
                    if let Some(v) = &mut t.view {
                        v.suspend();
                        n += 1;
                    }
                }
                self.doused = Some((self.mem_total(), if n == 0 { Some(0) } else { None }, Instant::now()));
            }
            Ev::Section(i) => {
                self.section = i;
                self.open_page(Page::Settings);
            }
            Ev::Refuel(id) => {
                let end = self.fuse();
                if let Some(i) = self.index(id) {
                    self.tabs[i].burn = Some(end);
                }
            }
            Ev::PickImage => self.modals.push(Modal::PickImage),
            Ev::ForceQuit => {
                self.dl_guard(None);
                self.save_all();
                self.modals.push(Modal::Destroy);
            }
            Ev::PopMove(x, y) => {
                self.pop_move(x, y);
                paint = false;
            }
            Ev::PopClick(x, y) => self.pop_click(x, y),
            Ev::PopKey(k) => {
                self.pop_key(k);
                paint = false;
            }
            Ev::PopBlur => {
                // Ignore stale news when another menu is already open. A question does not disappear just because
                // the user switched to another application.
                let fg = unsafe { GetForegroundWindow() };
                let mut pid = 0;
                unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
                let away = pid != std::process::id();
                if fg != self.menu && !(away && self.asking()) {
                    self.close_pop();
                }
                paint = false;
            }
        }
        self.sync();
        self.drive();
        if paint {
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        }
    }

    /// Turn the animation timer on or off as needed.
    fn drive(&mut self) {
        self.side_timers();
        let ms = match self.moving() {
            false => 0,
            true if self.easing() => 15,
            true => 33, // only the loading circle: 30 frames per second is enough
        };
        if ms != self.anim_ms {
            self.anim_ms = ms;
            unsafe {
                if ms == 0 {
                    let _ = KillTimer(Some(self.hwnd), 2);
                } else {
                    SetTimer(Some(self.hwnd), 2, ms, None);
                }
            }
        }
    }

    /// Timers that only run when needed: downloads (3) and peeking in full screen (4).
    fn side_timers(&mut self) {
        let want = (self.dl_running(), self.user_full);
        for (id, ms, on, was) in [(3, 250, want.0, self.timers.0), (4, 120, want.1, self.timers.1)] {
            unsafe {
                if on && !was {
                    SetTimer(Some(self.hwnd), id, ms, None);
                } else if was && !on {
                    let _ = KillTimer(Some(self.hwnd), id);
                }
            }
        }
        self.timers = want;
    }

    fn fuse(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.set.burn_min * 60)
    }

    fn view_ready(&mut self, id: u64, r: windows::core::Result<ICoreWebView2Controller>) {
        let i = self.index(id);
        let ctl = match r {
            Ok(c) if id == engine::POP_ID => return self.ext_view(c),
            Ok(c) => c,
            Err(e) => {
                if let Some(i) = i {
                    self.view_failed(i, &e);
                }
                return;
            }
        };
        let (Some(i), Some(env)) = (i, &self.env) else {
            let _ = unsafe { ctl.Close() }; // the tab was closed while the engine was still being prepared
            return;
        };
        match View::new(ctl, env, id) {
            Ok(mut v) => {
                let web = self.web_rect();
                crate::inspeksi::watch(v.process());
                if !self.set.downloads.is_empty() {
                    v.download_dir(&self.set.downloads);
                }
                v.bounds(web);
                v.show(false);
                let t = &mut self.tabs[i];
                v.mute(t.muted);
                let normal = t.burn.is_none();
                let url = t.url.clone();
                t.creating = false;
                t.shown = false;
                t.view = Some(v);
                // Extensions are prepared before the first page loads.
                if normal && (!std::mem::replace(&mut self.ext_synced, true) || self.has_stale()) {
                    self.sync_exts();
                }
                self.arm_scripts();
                let t = &mut self.tabs[i];
                if let Some(v) = &t.view {
                    v.first(id, &url);
                }
                if i == self.active && t.page == Page::Web && unsafe { GetFocus() } != self.edit {
                    self.focus_content();
                }
            }
            Err(e) => self.view_failed(i, &e),
        }
    }

    fn command(&mut self, c: Cmd) {
        if c == Cmd::Reload && self.cur().err.is_some() {
            let u = self.cur().url.clone();
            self.navigate(&u);
            return;
        }
        if self.intro.is_some() && !matches!(c, Cmd::Quit | Cmd::Fullscreen | Cmd::Unfull) {
            return;
        }
        let n = self.tabs.len();
        match c {
            Cmd::NewTab => {
                let own = self.ext_newtab();
                let i = self.add_tab(own.as_deref().unwrap_or("madify://home"), "");
                self.activate(i);
                if own.is_some() {
                    self.focus_url();
                }
            }
            Cmd::Burn => {
                let i = self.add_tab("madify://home", "");
                self.tabs[i].burn = Some(self.fuse());
                self.activate(i);
            }
            Cmd::CloseTab => self.close(self.active, false),
            Cmd::Reopen => {
                if let Some((u, _)) = self.closed.pop() {
                    self.open_new(&u);
                }
            }
            Cmd::NextTab => self.activate((self.active + 1) % n),
            Cmd::PrevTab => self.activate((self.active + n - 1) % n),
            Cmd::TabN(8) => self.activate(n - 1),
            Cmd::TabN(i) => {
                if i < n {
                    self.activate(i);
                }
            }
            Cmd::FocusUrl => {
                if self.user_full {
                    self.user_full = false;
                    self.sync();
                }
                self.focus_url();
            }
            Cmd::Reload => {
                let t = self.cur();
                match (t.page, &t.view) {
                    (Page::Web, Some(v)) if t.loading => v.stop(),
                    (Page::Web, Some(v)) => v.reload(),
                    _ => self.entered_page(),
                }
            }
            Cmd::Back => {
                let t = self.cur();
                if t.page == Page::Web {
                    match &t.view {
                        Some(v) if t.back => v.back(),
                        _ => {
                            t.page = Page::Home;
                            self.focus_content();
                        }
                    }
                } else if t.page != Page::Home {
                    t.page = Page::Home;
                    self.focus_content();
                }
            }
            Cmd::Forward => {
                let t = self.cur();
                if t.page != Page::Web && !t.url.is_empty() {
                    t.page = Page::Web;
                    self.entered_page();
                    self.focus_content();
                } else if let Some(v) = &t.view {
                    v.forward();
                }
            }
            Cmd::Translate => {
                let on = self.tabs[self.active].translated;
                self.handle(if on { Ev::TrRestore } else { Ev::TrPage });
            }
            Cmd::Media => {
                let t = &mut self.tabs[self.active];
                match &t.view {
                    Some(_) if t.media_wait > 0 => {}
                    Some(_) if t.page == Page::Web && crate::media::refused(&t.url) => {
                        self.modals.push(Modal::Msg(tr("YouTube tidak mengizinkan unduhan, jadi Madify tidak menyediakannya di sini.").into()));
                    }
                    Some(v) if t.page == Page::Web && t.url.starts_with("http") => {
                        t.media_wait = 1;
                        v.ask_media(t.id);
                    }
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
            }
            Cmd::Home => {
                self.cur().page = Page::Home;
                self.typed = false;
                self.focus_content();
            }
            Cmd::Star => {
                let t = &self.tabs[self.active];
                if t.page == Page::Web && !self.private {
                    let b = Bookmark { url: t.url.clone(), title: t.label().into(), ..Default::default() };
                    match self.marks.iter().position(|m| m.url == b.url) {
                        Some(i) => {
                            self.marks.remove(i);
                        }
                        None => {
                            if let Some(bytes) = self.fav_bytes.get(host_of(&b.url)) {
                                let _ = std::fs::write(store::icon_file(&self.dir, host_of(&b.url)), bytes);
                            }
                            self.marks.push(b);
                        }
                    }
                    self.save_marks();
                    self.load_icons();
                }
            }
            Cmd::History => self.open_page(Page::History),
            Cmd::Bookmarks => self.open_page(Page::Bookmarks),
            Cmd::Settings => self.open_page(Page::Settings),
            Cmd::Memory => self.open_page(Page::Memory),
            Cmd::Downloads => self.open_page(Page::Downloads),
            Cmd::Extensions => self.open_page(Page::Extensions),
            Cmd::SideTabs => {
                self.set.side_tabs = !self.set.side_tabs;
                self.save_settings();
            }
            Cmd::Pip | Cmd::Reader | Cmd::Print | Cmd::ZoomIn | Cmd::ZoomOut | Cmd::ZoomReset => {
                let dark = self.dark;
                let t = self.cur();
                match (t.page, &t.view) {
                    (Page::Web, Some(v)) => match c {
                        Cmd::Pip => v.pip(t.id),
                        Cmd::Reader => v.reader(dark),
                        Cmd::Print => v.print(),
                        Cmd::ZoomIn => v.zoom(0.1),
                        Cmd::ZoomOut => v.zoom(-0.1),
                        _ => v.zoom(0.0),
                    },
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
                if matches!(c, Cmd::ZoomIn | Cmd::ZoomOut | Cmd::ZoomReset) {
                    self.keep_zoom(self.active);
                }
            }
            Cmd::Private => self.modals.push(Modal::Private),
            Cmd::ToggleBar => {
                self.set.bookmark_bar = !self.set.bookmark_bar;
                self.save_settings();
            }
            Cmd::Fullscreen => {
                if self.page_full {
                    return;
                }
                self.set_full(!self.user_full);
            }
            Cmd::Unfull => self.set_full(false),
            Cmd::Quit => self.quit(),
        }
    }

    /// Enter or leave full screen. Focus leaves the address box, which gets hidden too, so that F11 and Esc are
    /// still read.
    fn set_full(&mut self, on: bool) {
        self.user_full = on;
        self.peek = false;
        self.sync();
        match (&self.tabs[self.active].view, self.tabs[self.active].page) {
            (Some(v), Page::Web) => v.focus(),
            _ => {
                let _ = unsafe { SetFocus(Some(self.hwnd)) };
            }
        }
    }

    /// Put every tab that may sleep to sleep now (used when the window is minimized). Same rules as `can_sleep`:
    /// tabs that are pinned, audible, in PiP, downloading, or loading keep running.
    fn sleep_all_now(&mut self) {
        for t in self.tabs.iter_mut().filter(|t| t.can_sleep(&self.set.awake)) {
            if let Some(v) = &mut t.view {
                v.suspend();
            }
        }
    }

    /// Memory saver: put tabs to sleep that are neither visible nor audible.
    fn tick(&mut self) -> bool {
        dl::release_old();
        self.save_all();
        self.maybe_sync();
        let mut changed = self.burn_out();
        if !self.minimized {
            let before = self.mem_total();
            self.mem = engine::memory_report(self.env.as_ref());
            changed |= before != self.mem_total();
        }
        // The lava only changes on a clear shift, so that the wallpaper is not repainted back and forth.
        let level = self.heat() * 4.0;
        if (level - self.lava as f32).abs() > 0.65 {
            self.lava = level.round() as i32;
        }
        let total = self.mem_total();
        if let Some((before, saved, at)) = &mut self.doused {
            if saved.is_none() && at.elapsed() > Duration::from_millis(2500) {
                *saved = Some(before.saturating_sub(total));
                changed = true;
            } else if at.elapsed() > Duration::from_secs(12) {
                self.doused = None;
                changed = true;
            }
        }
        let over = self.set.mem_limit > 0 && total > self.set.mem_limit;
        let sleep_secs = if over { self.set.sleep_secs.min(5) } else { self.set.sleep_secs };
        let (sleep, drop_after) = (Duration::from_secs(sleep_secs), Duration::from_secs(self.set.discard_min * 60));
        let quiet = crate::shell::idle_ms() >= 700;
        for t in self.tabs.iter_mut().filter(|t| t.tidy > 0 && !t.loading) {
            // Waits until the user is idle for a moment, because the cleanup briefly pauses the page's scripts.
            if t.tidy > 1 || !quiet {
                t.tidy = (t.tidy - 1).max(1);
                continue;
            }
            t.tidy = 0;
            if let Some(v) = t.view.as_ref().filter(|v| !v.suspended) {
                v.tidy();
                t.tidied = Some(Instant::now());
            }
        }
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if t.shown || t.pinned || t.audio || t.pip || t.downloads > 0 || t.loading || store::on_site(&self.set.awake, &t.url) {
                t.seen = Instant::now();
                continue;
            }
            let idle = t.seen.elapsed();
            let Some(v) = &mut t.view else { continue };
            if !v.suspended && idle >= sleep {
                v.suspend();
                changed = true;
            }
            if self.set.discard_min > 0 && idle >= drop_after && i != self.active {
                t.view = None;
                t.back = false;
                t.fwd = false;
                changed = true;
            }
        }
        if self.intro.is_none() && self.tabs[self.active].page != Page::Home || self.minimized {
            self.wall = None; // the wallpaper bitmap is only kept while the start page is in use
        }
        if self.intro.is_none() && self.tabs[self.active].page != Page::Settings || self.minimized {
            self.thumbs.clear();
            self.own_thumb = None;
        }
        let m = unsafe { GetLocalTime() }.wMinute;
        if m != std::mem::replace(&mut self.minute, m) && self.tabs[self.active].page == Page::Home {
            changed = true;
        }
        changed
    }

    /// Close Ember tabs whose time is up. A tab that is downloading waits for its download to finish.
    fn burn_out(&mut self) -> bool {
        while let Some(i) = self.tabs.iter().position(|t| t.downloads == 0 && t.burn.is_some_and(|b| b <= Instant::now())) {
            if self.tabs.len() == 1 {
                self.add_tab("madify://home", "");
            }
            self.close(i, true);
        }
        self.tabs.iter().any(|t| t.burn.is_some()) && !self.minimized
    }

    pub(super) fn client_w(&self) -> i32 {
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        r.right
    }

    /// Position of the web page in the window. `content` itself is always measured from the left.
    fn web_rect(&self) -> RECT {
        let a = self.content;
        let w = a.right - a.left;
        rect(side_x(a.left, w, self.client_w()), a.top, w, a.bottom - a.top)
    }

    /// The language changed: the layout direction may flip too, so all child windows are laid out again.
    pub(super) fn turn_around(&mut self) {
        self.content = RECT::default();
        crate::edit_side(self.edit);
    }

    /// The cursor is over the side tab bar.
    fn over_side(&self) -> bool {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
            let _ = ScreenToClient(self.hwnd, &mut p);
        }
        let x = side_x(p.x, 1, self.client_w());
        x >= 0 && x < self.content.left && p.y >= self.content.top
    }

    /// Take bookmarks from a file, or bookmarks and history from another browser's profile folder.
    fn import(&mut self, file: &std::path::Path) {
        let (file, tmp) = (file.to_path_buf(), self.dir.join("impor-sementara"));
        self.ext_job(move || {
            let (marks, visits) = if file.is_dir() {
                crate::shell::profile(&file, &tmp)
            } else {
                (std::fs::read(&file).ok().and_then(|b| crate::shell::read(&b)), vec![])
            };
            Some(crate::crx::Msg::Imported(marks, visits))
        });
    }

    pub(super) fn imported(&mut self, marks: Option<Vec<Bookmark>>, visits: Vec<Visit>) {
        if marks.is_none() && visits.is_empty() {
            self.modals.push(Modal::Msg(tr("Bookmark itu tidak bisa dibaca.").into()));
            return;
        }
        // The history was readable but the bookmarks were not: do not pretend that everything was moved.
        let none = marks.as_ref().is_none_or(|m| m.is_empty());
        let mut have: std::collections::HashSet<String> = self.marks.iter().map(|m| m.url.clone()).collect();
        let before = self.marks.len();
        self.marks.extend(marks.into_iter().flatten().filter(|b| have.insert(b.url.clone())));
        self.save_marks();
        self.load_icons();
        let marks = self.marks.len() - before;
        let mut msg = trf("{} bookmark ditambahkan. Yang sudah ada tidak digandakan.", &[&marks]);
        if !visits.is_empty() && !self.private {
            let n = self.history.len();
            self.history = sync::merge_history(visits, &self.history);
            self.history_dirty = true;
            msg = trf("{} bookmark dan {} riwayat ditambahkan. Yang sudah ada tidak digandakan.", &[&marks, &self.history.len().saturating_sub(n)]);
        }
        if none {
            msg = format!("{msg}\n\n{}", tr("Bookmark tidak ditemukan. Kalau di browser itu ada, ekspor ke berkas HTML dari sana, lalu pilih “Dari berkas HTML…”."));
        }
        self.modals.push(Modal::Msg(msg));
    }

    fn use_image(&mut self, src: PathBuf) {
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("jpg").to_ascii_lowercase();
        if Image::from_file(&src).is_none() {
            self.modals.push(Modal::Msg(tr("Gambar itu tidak bisa dibaca. Pakai berkas JPG, PNG, atau BMP.").into()));
            return;
        }
        // Copied so that the wallpaper survives when the original image is moved.
        let name = format!("wallpaper-{}.{ext}", now());
        match std::fs::copy(&src, self.dir.join(&name)) {
            Ok(_) => {
                let old = self.set.wallpaper.strip_prefix("file:").map(|n| self.dir.join(n));
                self.set.wallpaper = format!("file:{name}");
                self.wall = None;
                self.save_settings();
                if let (Some(old), false) = (old, self.private) {
                    let _ = std::fs::remove_file(old);
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(self.dir.join(&name));
                self.modals.push(Modal::Msg(format!("{}\n\n{e}", tr("Wallpaper gagal disimpan."))));
            }
        }
    }

    // ---- layout ----

    /// Match the child windows (address box, web page) with the state.
    fn sync(&mut self) {
        self.apply_fullscreen();
        FULL.set(self.user_full);
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        let top = self.chrome_h();
        let side = self.side_w(r.right);
        // Widened side tabs push the page aside instead of narrowing it, so its content is not laid out again.
        let wide = self.set.side_slim && self.side_open && side > 0;
        let left = if wide { self.s(224) } else { side };
        let content = rect(left, top, r.right - side, (r.bottom - top).max(0));
        let resized = content != self.content && !self.minimized;
        if resized {
            self.content = content;
        }
        let web = self.web_rect();
        let (active, min, intro) = (self.active, self.minimized, self.intro.is_some());
        for (i, t) in self.tabs.iter_mut().enumerate() {
            let on = i == active && t.page == Page::Web && !min && !intro && t.err.is_none();
            let Some(v) = &mut t.view else { continue };
            if on && (resized || !t.shown) {
                v.bounds(web);
            }
            if on != t.shown {
                v.show(on);
                t.shown = on;
                t.seen = Instant::now();
            }
        }
        let o = self.omni_rect(r.right);
        let h = self.s(19);
        let reserve = self.s(34) + self.omni_icons();
        let w = (o.right - o.left - reserve - self.offer_w).max(0);
        let x = side_x(o.left + self.s(34), w, r.right);
        unsafe {
            let _ = SetWindowPos(self.edit, None, x, o.top + (o.bottom - o.top - h) / 2, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            let want = !self.bar_hidden();
            if IsWindowVisible(self.edit).as_bool() != want && !min {
                let _ = ShowWindow(self.edit, if want { SW_SHOWNA } else { SW_HIDE });
            }
        }
        let t = &self.tabs[active];
        let now = (t.id, t.address().to_string());
        if now != self.shown_url && !(self.typed && now.0 == self.shown_url.0) {
            self.set_edit(&now.1);
            self.shown_url = now;
        }
        let title = format!("{} - Madify{}", self.tabs[active].label(), if self.private { " (Privat)" } else { "" });
        unsafe {
            let mut buf = [0u16; 512];
            let n = GetWindowTextW(self.hwnd, &mut buf) as usize;
            let new: Vec<u16> = title.encode_utf16().take(500).collect();
            if buf[..n] != new[..] {
                let _ = SetWindowTextW(self.hwnd, &HSTRING::from_wide(&new));
            }
        }
    }

    fn apply_fullscreen(&mut self) {
        unsafe {
            if self.full() && self.windowed.is_none() {
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(self.hwnd, &mut wp);
                self.windowed = Some((style, wp));
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
                let m = mi.rcMonitor;
                let _ = SetWindowPos(self.hwnd, None, m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_NOZORDER | SWP_FRAMECHANGED);
            } else if !self.full() {
                if let Some((style, wp)) = self.windowed.take() {
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                    let _ = SetWindowPlacement(self.hwnd, &wp);
                    let _ = SetWindowPos(self.hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                }
            }
        }
    }

    fn edit_text(&self) -> String {
        unsafe {
            let n = GetWindowTextLengthW(self.edit).max(0) as usize;
            let mut b = vec![0u16; n + 1];
            let n = GetWindowTextW(self.edit, &mut b) as usize;
            String::from_utf16_lossy(&b[..n])
        }
    }

    fn set_edit(&self, s: &str) {
        SETTING_TEXT.set(true);
        let _ = unsafe { SetWindowTextW(self.edit, &HSTRING::from(s)) };
        SETTING_TEXT.set(false);
    }

    fn show_suggest(&mut self) {
        if self.sugg.is_empty() {
            self.hide_suggest();
            return;
        }
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let o = self.omni_rect(r.right);
            let mut p = POINT { x: side_x(o.left, o.right - o.left, r.right), y: o.bottom + self.s(2) };
            let _ = ClientToScreen(self.hwnd, &mut p);
            let h = self.s(40) * self.sugg.len() as i32;
            let _ = SetWindowPos(self.popup, Some(HWND_TOP), p.x, p.y, o.right - o.left, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = InvalidateRect(Some(self.popup), None, false);
        }
    }

    fn hide_suggest(&mut self) {
        self.sugg.clear();
        self.sugg_sel = -1;
        let _ = unsafe { ShowWindow(self.popup, SW_HIDE) };
    }

    // ---- mouse ----

    fn find(&self, x: i32, y: i32) -> Option<Hit> {
        self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).map(|h| h.1)
    }

    /// Drag the pressed tab group, bookmark, or folder to the place under the cursor.
    fn drag(&mut self, p: Hit, x: i32, y: i32) -> bool {
        let Some((r, t)) = self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).copied() else { return false };
        // Only swap when the cursor ends up over the dragged item afterwards, so that it does not flip back and
        // forth.
        let clear = |after: bool, at: i32, lo: i32, hi: i32, len: i32| if after { at >= hi - len } else { at < lo + len };
        if let Hit::Group(g) = p {
            let to = match t {
                Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id) => self.index(id),
                Hit::Group(o) => self.tabs.iter().position(|t| t.group == o),
                _ => None,
            };
            let (Some(to), Some(from)) = (to, self.tabs.iter().position(|t| t.group == g)) else { return false };
            let o = self.tabs[to].group;
            if o == g || self.tabs[to].pinned {
                return false;
            }
            let side = self.set.side_tabs;
            // Extent of one group, or of one tab when `one` is given.
            let span = |g: u8, one: Option<u64>| {
                let mine = |h: Hit| match h {
                    Hit::Tab(id) if one.is_some() => one == Some(id),
                    Hit::Tab(id) => self.index(id).is_some_and(|i| self.tabs[i].group == g),
                    Hit::Group(o) => one.is_none() && o == g,
                    _ => false,
                };
                self.hits.iter().filter(|(_, h)| mine(*h)).fold((i32::MAX, i32::MIN), |(a, b), (r, _)| if side { (a.min(r.top), b.max(r.bottom)) } else { (a.min(r.left), b.max(r.right)) })
            };
            let (a, b) = span(g, None);
            let (lo, hi) = span(o, (o == 0).then_some(self.tabs[to].id));
            let after = to > from;
            if !clear(after, if side { y } else { x }, lo, hi, b - a) {
                return false;
            }
            let near = |t: &Tab| t.group == o && (o != 0 || t.id == self.tabs[to].id);
            let edge = if after { self.tabs.iter().rfind(|t| near(t)) } else { self.tabs.iter().find(|t| near(t)) }.map(|t| t.id);
            let now = self.tabs[self.active].id;
            let (block, mut rest): (Vec<Tab>, Vec<Tab>) = self.tabs.drain(..).partition(|t| t.group == g);
            let at = rest.iter().position(|t| Some(t.id) == edge).map_or(rest.len(), |i| i + after as usize);
            rest.splice(at..at, block);
            self.tabs = rest;
            self.active = self.index(now).unwrap_or(0);
        } else {
            let row = matches!(p, Hit::Row(_));
            let place = |h: Hit| match h {
                Hit::Mark(i) if !row => Some((i, false)),
                Hit::Folder(i) if !row => Some((i, true)),
                Hit::Row(i) | Hit::RowDel(i) if row && self.tabs[self.active].page == Page::Bookmarks => match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => Some((*i, false)),
                    Some(Entry::Folder(i, _)) => Some((*i, true)),
                    _ => None,
                },
                _ => None,
            };
            let (Some((from, whole)), Some((to, _))) = (place(p), place(t)) else { return false };
            let a = self.held;
            let ok = if row { clear(to > from, y, r.top, r.bottom, a.bottom - a.top) } else { clear(to > from, x, r.left, r.right, a.right - a.left) };
            if from == to || !ok {
                return false;
            }
            let n = store::shift_mark(&mut self.marks, from, to, whole);
            self.pressed = Some(match p {
                Hit::Mark(_) => Hit::Mark(n),
                Hit::Folder(_) => Hit::Folder(n),
                _ => Hit::Row(self.mark_rows().iter().position(|e| matches!(e, Entry::Mark(i) | Entry::Folder(i, _) if *i == n)).unwrap_or(0)),
            });
        }
        self.dragged = true;
        self.hover = None;
        self.hits.clear(); // the position has changed; filled in again while painting
        true
    }

    /// Save the new order once the drag is released.
    fn drop_drag(&mut self) -> bool {
        if !std::mem::take(&mut self.dragged) {
            return false;
        }
        if let Some(Hit::Group(_)) = self.pressed.take() {
            self.reorder();
            self.save_all();
        } else {
            self.save_marks();
        }
        true
    }

    fn mouse_down(&mut self, x: i32, y: i32, button: u8) {
        self.drop_drag();
        self.copied = false;
        let h = self.find(x, y);
        match (button, h) {
            (0, Some(Hit::Tab(id))) => {
                if let Some(i) = self.index(id) {
                    if i != self.active {
                        self.activate(i);
                    }
                }
            }
            (0, Some(Hit::Omni)) => self.focus_url(),
            (0, _) => {
                if self.cur().page != Page::Web {
                    let _ = unsafe { SetFocus(Some(self.hwnd)) };
                }
            }
            (1, Some(Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id))) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            (1, Some(Hit::Mark(i))) => {
                let u = self.marks[i].url.clone();
                self.open_new(&u);
            }
            (2, Some(Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id))) => {
                let m = self.index(id).is_some_and(|i| self.tabs[i].muted);
                self.modals.push(Modal::TabMenu(id, m));
            }
            (2, Some(Hit::Mark(i))) => self.modals.push(Modal::MarkMenu(i)),
            (2, Some(Hit::Folder(i))) => self.modals.push(Modal::FolderMenu(i)),
            (2, Some(Hit::Row(i) | Hit::RowDel(i))) if self.cur().page == Page::Bookmarks => match self.mark_rows().get(i) {
                Some(Entry::Mark(i)) => self.modals.push(Modal::MarkMenu(*i)),
                Some(Entry::Folder(i, _)) => self.modals.push(Modal::FolderMenu(*i)),
                _ => {}
            },
            (2, Some(Hit::Row(i) | Hit::RowDel(i))) => self.modals.push(Modal::RowMenu(i)),
            (2, Some(Hit::Ext(i, ext::OPEN))) => self.modals.push(Modal::ExtOne(i)),
            (2, Some(Hit::Back | Hit::Forward | Hit::Reload | Hit::Home | Hit::Star | Hit::Translate | Hit::Media | Hit::Menu | Hit::Meter | Hit::Tool(_) | Hit::Ext(0, ext::PUZZLE))) => self.modals.push(Modal::ToolMenu),
            (2, None) if (self.tool_y()..self.base_h()).contains(&y) && !self.bar_hidden() => self.modals.push(Modal::ToolMenu),
            (2, None) if y >= self.content.top && self.cur().page == Page::Home => self.modals.push(Modal::HomeMenu),
            _ => {}
        }
        if button == 0 {
            self.held = self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).map_or(RECT::default(), |h| h.0);
            self.pressed = h;
        }
    }

    fn mouse_up(&mut self, x: i32, y: i32) {
        if self.drop_drag() {
            return;
        }
        let p = self.pressed.take();
        let h = self.find(x, y);
        if p != h {
            return;
        }
        let Some(h) = h else { return };
        match h {
            Hit::Tab(_) | Hit::Omni => {}
            Hit::TabClose(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            Hit::TabAudio(id) => self.handle(Ev::Mute(id)),
            Hit::NewTab => self.command(Cmd::NewTab),
            Hit::Back => self.command(Cmd::Back),
            Hit::Forward => self.command(Cmd::Forward),
            Hit::Reload => self.command(Cmd::Reload),
            Hit::Home => self.command(Cmd::Home),
            Hit::Star => self.command(Cmd::Star),
            Hit::Reader => self.command(Cmd::Reader),
            Hit::Tool(i) => match i as usize {
                ui::LINK => self.copied = !self.cur().address().is_empty() && crate::set_clip(self.hwnd, self.cur().address()),
                ui::HISTORY => self.toggle_page(Page::History),
                ui::MARKS => self.toggle_page(Page::Bookmarks),
                _ => self.toggle_page(Page::Downloads),
            },
            Hit::Translate => self.modals.push(Modal::TranslateMenu),
            Hit::Media => self.command(Cmd::Media),
            Hit::Menu => self.modals.push(Modal::MainMenu),
            Hit::Wall => self.modals.push(Modal::WallMenu),
            Hit::ClearHistory => self.modals.push(Modal::ConfirmClearHistory),
            Hit::AddMark => self.open_add_mark(),
            Hit::Group(g) => self.handle(Ev::Collapse(g)),
            Hit::Close => self.command(Cmd::Quit),
            Hit::Max if self.user_full => self.set_full(false),
            Hit::Max | Hit::Min => unsafe {
                let how = match h {
                    Hit::Min => SW_MINIMIZE,
                    _ if IsZoomed(self.hwnd).as_bool() => SW_RESTORE,
                    _ => SW_MAXIMIZE,
                };
                let _ = ShowWindow(self.hwnd, how);
            },
            Hit::Meter => self.modals.push(Modal::Meter),
            Hit::Burn => self.command(Cmd::Burn),
            Hit::Shield => self.handle(Ev::Section(3)),
            Hit::Nav(i) => {
                self.section = i;
                self.scroll = 0;
            }
            Hit::Set(key, v) => self.set_option(key, v),
            Hit::Downloads => self.toggle_page(Page::Downloads),
            Hit::Upgrade => self.upgrade(),
            Hit::NoNews => self.news = None,
            Hit::PickDns => self.handle(Ev::Section(7)),
            Hit::Dl(i, what) => self.dl_act(i, what),
            Hit::Ext(i, what) => self.ext_act(i, what),
            Hit::Intro(how) => self.intro_go(how),
            Hit::Login => self.login(),
            Hit::Logout => {
                self.login = None;
                self.logout();
            }
            Hit::Mark(i) => {
                if let Some(b) = self.marks.get(i) {
                    let u = b.url.clone();
                    self.navigate(&u);
                }
            }
            Hit::Folder(i) => self.modals.push(Modal::FolderList(i)),
            Hit::MoreMarks(n) => self.modals.push(Modal::MoreMarks(n)),
            Hit::Row(i) => self.row_click(i),
            Hit::RowDel(i) => match self.cur().page {
                Page::History => {
                    let n = self.history.len();
                    if i < n {
                        self.history.remove(n - 1 - i);
                        self.history_dirty = true;
                    }
                }
                Page::Bookmarks => match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => self.handle(Ev::DelBookmark(*i)),
                    Some(Entry::Folder(i, _)) => self.handle(Ev::FolderAsk(self.marks[*i].folder.clone())),
                    _ => {}
                },
                _ => {}
            },
        }
    }

    fn mouse_move(&mut self, x: i32, y: i32, left: bool) -> bool {
        if let (true, Some(Hit::Tab(id))) = (left, self.pressed) {
            let at = if self.set.side_tabs { (y - self.content.top - self.s(46) + self.side_scroll).max(0) / self.s(37) } else { (x - self.s(10)) / self.tab_w.max(1) };
            let to = at.clamp(0, self.tabs.len() as i32 - 1) as usize;
            if let Some(from) = self.index(id).filter(|f| *f != to) {
                let t = self.tabs.remove(from);
                self.tabs.insert(to, t);
                self.active = to;
                return true;
            }
        }
        if let (true, Some(p @ (Hit::Group(_) | Hit::Mark(_) | Hit::Folder(_) | Hit::Row(_)))) = (left, self.pressed) {
            if self.drag(p, x, y) {
                return true;
            }
        } else if !left && self.drop_drag() {
            return true;
        }
        self.side_hover(x >= 0 && x < self.content.left && y >= self.content.top);
        let h = self.find(x, y);
        let changed = h != self.hover;
        self.hover = h;
        changed
    }

    // ---- list pages ----

    /// The open folder, or empty when nothing is left in it.
    pub(super) fn open_dir(&self) -> &str {
        if self.marks.iter().any(|m| m.folder == self.mark_dir) { &self.mark_dir } else { "" }
    }

    pub(super) fn mark_rows(&self) -> Vec<Entry> {
        entries(&self.marks, self.open_dir())
    }

    fn row_count(&self) -> usize {
        match self.tabs[self.active].page {
            Page::History => self.history.len(),
            Page::Bookmarks => self.mark_rows().len(),
            Page::Memory => self.mem.len(),
            _ => 0,
        }
    }

    /// Title, description, text on the right, removable.
    fn row(&self, i: usize) -> (String, String, String, bool) {
        match self.tabs[self.active].page {
            Page::History => {
                let v = &self.history[self.history.len() - 1 - i];
                (v.title.clone(), v.url.clone(), when(v.time), true)
            }
            Page::Bookmarks => match self.mark_rows()[i] {
                Entry::Up => (tr("Semua bookmark").into(), String::new(), String::new(), false),
                Entry::Folder(i, n) => (self.marks[i].folder.clone(), String::new(), trf("{} bookmark", &[&n]), true),
                Entry::Mark(i) => (self.marks[i].title.clone(), self.marks[i].url.clone(), String::new(), true),
            },
            _ => (tr(&self.mem[i].0).to_string(), String::new(), format!("{:.1} MB", self.mem[i].1 as f64 / 1048576.0), false),
        }
    }

    fn row_click(&mut self, i: usize) {
        match self.cur().page {
            Page::History => {
                if i < self.history.len() {
                    let u = self.history[self.history.len() - 1 - i].url.clone();
                    self.open_new(&u);
                }
            }
            Page::Bookmarks => {
                match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => {
                        let u = self.marks[*i].url.clone();
                        self.open_new(&u);
                    }
                    Some(Entry::Folder(i, _)) => self.handle(Ev::MarkDir(self.marks[*i].folder.clone())),
                    Some(Entry::Up) => self.handle(Ev::MarkDir(String::new())),
                    None => {}
                }
            }
            Page::Memory => self.entered_page(),
            _ => {}
        }
    }
}

/// Date in the chosen language. `short` uses the compact pattern.
fn date(t: &SYSTEMTIME, short: bool) -> String {
    use windows::Win32::Globalization::{GetDateFormatEx, DATE_LONGDATE, ENUM_DATE_FORMATS_FLAGS};
    let mut b = [0u16; 128];
    let loc = HSTRING::from(lang::code());
    let n = unsafe {
        if short {
            GetDateFormatEx(&loc, ENUM_DATE_FORMATS_FLAGS(0), Some(t), w!("d MMM"), Some(&mut b), None)
        } else {
            GetDateFormatEx(&loc, DATE_LONGDATE, Some(t), None, Some(&mut b), None)
        }
    };
    String::from_utf16_lossy(&b[..(n - 1).max(0) as usize])
}

/// Text of a window control.
fn win_text(h: HWND) -> String {
    let mut buf = [0u16; 2048];
    let n = unsafe { GetWindowTextW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn when(unix: u64) -> String {
    let ticks = (unix + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let _ = FileTimeToSystemTime(&ft, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc);
    }
    format!("{} {:02}:{:02}", date(&loc, true), loc.wHour, loc.wMinute)
}

thread_local! {
    /// Files waiting for their turn, whether a dialog is already open, and the folder chosen last.
    static SAVES: std::cell::RefCell<(VecDeque<Save>, bool, Option<PathBuf>)> = const { std::cell::RefCell::new((VecDeque::new(), false, None)) };
}

/// Ask where to save, one file at a time: a page can start several downloads at once, and the dialog keeps
/// handling messages while it is open.
fn save_as(first: Save) {
    let busy = SAVES.with_borrow_mut(|s| {
        s.0.push_back(first);
        std::mem::replace(&mut s.1, true)
    });
    if busy {
        return;
    }
    while let Some(it) = SAVES.with_borrow_mut(|s| s.0.pop_front()) {
        let base = APP.with(|a| a.borrow().as_ref().map(|a| a.set.downloads.clone())).unwrap_or_default();
        let start = match &it {
            Save::File(a) => a.path.clone(),
            Save::Media(m, ..) => crate::media::suggested_path(m, &base),
        };
        let last = SAVES.with_borrow(|s| s.2.clone()).filter(|d| d.is_dir());
        let start = last.and_then(|d| Some(d.join(start.file_name()?))).unwrap_or(start);
        let to = crate::save_file_as(MAIN.get(), &start, matches!(it, Save::File(_)));
        if let Some(d) = to.as_ref().and_then(|p| p.parent()) {
            SAVES.with_borrow_mut(|s| s.2 = Some(d.into()));
        }
        match (it, to) {
            (Save::File(a), to) => a.answer(to.as_deref()),
            (Save::Media(mut m, cookie, keep), Some(p)) => {
                m.title = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                m.quality.clear();
                dispatch(Ev::MediaTo(m, cookie, keep, p.parent().map(PathBuf::from).unwrap_or_default()));
            }
            (Save::Media(..), None) => {}
        }
    }
    SAVES.with_borrow_mut(|s| s.1 = false);
}

/// Only what needs a Windows dialog or closes the window; the rest is drawn in `ui`.
fn run_modal(m: Modal) {
    match m {
        Modal::PickImage => {
            if let Some(p) = crate::pick_image(MAIN.get()) {
                dispatch(Ev::PickedImage(p));
            }
        }
        Modal::ImportFile => {
            if let Some(p) = crate::pick_marks(MAIN.get()) {
                dispatch(Ev::Import(p));
            }
        }
        Modal::ImportPass => {
            if let Some(p) = crate::pick_csv(MAIN.get()) {
                dispatch(Ev::PassFile(p));
            }
        }
        Modal::ExportMarks => {
            if let Some(p) = crate::save_marks_as(MAIN.get()) {
                dispatch(Ev::ExportMarks(p));
            }
        }
        Modal::SaveAs(s) => save_as(s),
        Modal::LoadCrx => {
            if let Some(p) = crate::pick_crx(MAIN.get()) {
                dispatch(Ev::CrxPicked(p));
            }
        }
        Modal::LoadFolder => {
            match crate::pick_folder(MAIN.get(), tr("Pilih folder ekstensi")) {
                Ok(Some(p)) => dispatch(Ev::FolderPicked(p)),
                Ok(None) => {}
                Err(e) => run_modal(Modal::Msg(format!("{}\n\n{e}", tr("Ekstensi tidak bisa dipasang.")))),
            }
        }
        Modal::DownloadDir => {
            if let Ok(Some(p)) = crate::pick_folder(MAIN.get(), tr("Pilih folder unduhan")) {
                dispatch(Ev::DownloadDir(p));
            }
        }
        Modal::Msg(t) => unsafe {
            MessageBoxW(Some(MAIN.get()), &HSTRING::from(t), w!("Madify"), MB_OK | MB_ICONINFORMATION);
        },
        Modal::Private => {
            let r = std::env::current_exe().and_then(|e| {
                // A private window uses the settings of the profile that opened it.
                let profile = APP.with(|a| a.borrow().as_ref().map(|a| a.current_profile())).unwrap_or_default();
                std::process::Command::new(e).arg("--private").arg(format!("--profile={profile}")).spawn()
            });
            if let Err(e) = r {
                run_modal(Modal::Msg(format!("{}\n\n{e}", tr("Jendela privat gagal dibuka."))));
            }
        }
        Modal::Destroy => {
            let _ = unsafe { DestroyWindow(MAIN.get()) };
        }
        _ => {}
    }
}

/// Called after the main window has closed.
pub fn release_downloads() {
    crate::media::abandon_all();
    dl::release_after_engine();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pintasan() {
        assert_eq!(map_key(VK_T.0, true, false, false), Some(Cmd::NewTab));
        assert_eq!(map_key(VK_T.0, true, true, false), Some(Cmd::Reopen));
        assert_eq!(map_key(VK_E.0, true, true, false), Some(Cmd::Burn));
        assert_eq!(map_key(VK_P.0, false, false, true), Some(Cmd::Pip));
        assert_eq!(map_key(VK_T.0, false, false, true), Some(Cmd::Translate));
        assert_eq!(map_key(0x39, true, false, false), Some(Cmd::TabN(8)));
        assert_eq!(map_key(VK_T.0, false, false, false), None);
        // AltGr (Ctrl+Alt) is used for typing, not for shortcuts.
        assert_eq!(map_key(VK_D.0, true, false, true), None);
    }

    #[test]
    fn halaman_internal() {
        assert!(Page::from_url("madify://HISTORY/") == Page::History);
        assert!(Page::from_url("madify://pengaturan") == Page::Settings);
        assert!(Page::from_url("madify://ngawur") == Page::Home);
        assert_eq!(cr(0x112233).0, 0x332211);
    }
}
