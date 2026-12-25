//! Stored data (settings, bookmarks, history, session), the address parser, and the block list.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const HISTORY_MAX: usize = 5000;

pub const ENGINES: [(&str, &str); 5] = [
    ("Google", "https://www.google.com/search?q="),
    ("DuckDuckGo", "https://duckduckgo.com/?q="),
    ("Bing", "https://www.bing.com/search?q="),
    ("Brave", "https://search.brave.com/search?q="),
    ("Ecosia", "https://www.ecosia.org/search?q="),
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub engine: usize,
    pub adblock: bool,
    /// Seconds before an inactive tab is put to sleep.
    pub sleep_secs: u64,
    /// Minutes before a sleeping tab is dropped from memory entirely. 0 = never.
    pub discard_min: u64,
    pub restore: bool,
    pub bookmark_bar: bool,
    /// The bookmarks bar only shows on the start page.
    pub bar_home: bool,
    /// "tema:N" or "file:file-name" in the data folder.
    pub wallpaper: String,
    pub accent: usize,
    /// 0 = follow Windows, 1 = dark, 2 = light.
    pub mode: u8,
    /// The Crater wallpaper follows memory use and the time of day.
    pub live_wall: bool,
    /// MB; above this, other tabs are put to sleep at once. 0 = no limit.
    pub mem_limit: u64,
    /// Minutes until an Ember tab burns out.
    pub burn_min: u64,
    /// Index in `lang::LANGS`; 0 = English.
    pub lang: usize,
    /// Index in `ui::DNS`, and a DoH address typed by the user.
    pub dns: usize,
    pub dns_own: String,
    /// Ask GitHub whether there is a new version.
    pub updates: bool,
    /// The first-run welcome has been completed.
    pub welcomed: bool,
    /// Tabs line up downwards on the left side.
    pub side_tabs: bool,
    /// A shorter tab bar and toolbar.
    pub compact: bool,
    /// Visible toolbar buttons, one bit per button (in the order of `ui::TOOLS`).
    pub tools: u32,
    /// Visible parts of the start page, one bit per part (in the order of `ui::HOMES`).
    pub home: u32,
    /// Sites whose tabs are never put to sleep, including their subdomains.
    pub awake: Vec<String>,
    /// Vertical tabs show only icons, and widen when the cursor touches them.
    pub side_slim: bool,
    /// Target language for translation; empty = same as the interface.
    pub tr_lang: String,
    /// The translate button appears when text on a page is selected.
    pub tr_quick: bool,
    /// The web cache is not written to disk, which reduces writes to the SSD.
    pub ram_cache: bool,
    /// Copy bookmarks, history, and settings to the user's Google Drive. Off unless turned on.
    pub drive_sync: bool,
    /// The bookmarks bar shows only logos, without names. Folders keep their names.
    pub mark_icons: bool,
    /// Video and sound on a page wait until the user touches the page.
    pub no_autoplay: bool,
    /// Destination folder for downloads; empty = the Windows Downloads folder.
    pub downloads: String,
    /// Ask where to save each file.
    pub ask_dl: bool,
    /// The web engine draws without the graphics card.
    pub no_gpu: bool,
    /// Sites without a dark mode are darkened while Madify itself is dark.
    pub web_dark: bool,
    /// Menu icons use the theme color instead of one color each.
    pub plain_icons: bool,
    /// Size of Madify's own interface in percent; web pages have their own zoom.
    pub scale: u32,
}

/// Buttons visible from the start: forward through extensions. History, Bookmarks, and Downloads follow when
/// chosen.
pub const TOOLS_DEFAULT: u32 = 0x7f;

/// Every part of the start page except the 12-hour clock.
pub const HOME_DEFAULT: u32 = 0b11101;

impl Default for Settings {
    fn default() -> Self {
        Self {
            engine: 0,
            adblock: true,
            sleep_secs: 30,
            discard_min: 0,
            restore: true,
            bookmark_bar: true,
            bar_home: false,
            wallpaper: "tema:0".into(),
            accent: 0,
            mode: 0,
            live_wall: true,
            mem_limit: 800,
            burn_min: 10,
            lang: 0,
            dns: 0,
            dns_own: String::new(),
            updates: true,
            welcomed: false,
            side_tabs: false,
            compact: false,
            tools: TOOLS_DEFAULT,
            home: HOME_DEFAULT,
            awake: Vec::new(),
            side_slim: false,
            tr_lang: String::new(),
            tr_quick: false,
            ram_cache: false,
            drive_sync: false,
            mark_icons: false,
            no_autoplay: false,
            downloads: String::new(),
            ask_dl: false,
            no_gpu: false,
            web_dark: false,
            plain_icons: false,
            scale: 100,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[derive(Default)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    /// Folder name, empty when outside any folder. A folder exists as long as it has content.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Visit {
    pub url: String,
    pub title: String,
    pub time: u64,
}

/// One tab saved for the session: address, title, and whether it is pinned or in a color group.
#[derive(Clone, Serialize, Deserialize)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub group: u8,
}

/// Tab group: color (1..=6), name, and whether it is collapsed.
#[derive(Clone, Serialize, Deserialize)]
pub struct Group {
    pub color: u8,
    pub name: String,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
    #[serde(default)]
    pub groups: Vec<Group>,
}

/// Last window position: left, top, right, bottom, and whether it was maximized.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Place(pub i32, pub i32, pub i32, pub i32, pub bool);

/// Package family name when Madify was installed from the Microsoft Store (MSIX), otherwise None.
pub fn package() -> Option<String> {
    let (mut b, mut n) = ([0u16; 128], 128u32);
    let r = unsafe {
        windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName(&mut n, Some(windows::core::PWSTR(b.as_mut_ptr())))
    };
    (r.0 == 0 && n > 1).then(|| String::from_utf16_lossy(&b[..n as usize - 1]))
}

/// The base data folder (the main profile). Named profiles are nested under `profiles/`.
fn base_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("MADIFY_DATA") {
        return d.into();
    }
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()));
    // Store package: Windows does not redirect LocalState, so Madify and WebView2 see the same files.
    if let Some(p) = package() {
        return local.join("Packages").join(p).join("LocalState");
    }
    // Portable mode: a "data" folder next to madify.exe.
    if let Some(d) = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("data"))) {
        if d.is_dir() {
            return d;
        }
    }
    local.join("Madify")
}

/// Strip unsafe characters from a profile name (prevents leaving the folder, limits the length).
pub fn clean_profile(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .take(40)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Data folder of a profile. `None`, empty, or "default" means the main profile (the base).
pub fn data_dir_for(profile: Option<&str>) -> PathBuf {
    let base = base_dir();
    if let Some(name) = profile {
        let clean = clean_profile(name);
        if !clean.is_empty() && clean != "default" {
            // Windows ignores letter case: "work" and "Work" are the same folder, so use the spelling that already
            // exists to keep two processes from opening the same data.
            let known = profiles().into_iter().find(|p| p.to_lowercase() == clean.to_lowercase());
            return base.join("profiles").join(known.unwrap_or(clean));
        }
    }
    base
}

/// Names of the existing named profiles (besides the main one), sorted alphabetically.
pub fn profiles() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(base_dir().join("profiles"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

pub fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    let path = dir.join(name);
    let raw = std::fs::read(&path).ok()?;
    match serde_json::from_slice(&raw) {
        Ok(v) => Some(v),
        Err(_) => {
            // Never overwrite a damaged file silently: keep a copy.
            let _ = std::fs::rename(&path, dir.join(format!("{name}.rusak")));
            None
        }
    }
}

/// Write to a temporary file and then swap, so that the old data is safe if this fails halfway.
pub fn save<T: Serialize + ?Sized>(dir: &Path, name: &str, value: &T) -> bool {
    let tmp = dir.join(format!("{name}.tmp"));
    serde_json::to_vec(value)
        .ok()
        .and_then(|raw| std::fs::write(&tmp, raw).ok())
        .and_then(|_| std::fs::rename(&tmp, dir.join(name)).ok())
        .is_some()
}

/// Encrypt data with DPAPI (only the same Windows account can open it). For the Google refresh token.
pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
    let mut input = data.to_vec();
    let indata = CRYPT_INTEGER_BLOB { cbData: input.len() as u32, pbData: input.as_mut_ptr() };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(&indata, windows::core::PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

/// Open data encrypted by `protect`.
pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
    let mut input = data.to_vec();
    let indata = CRYPT_INTEGER_BLOB { cbData: input.len() as u32, pbData: input.as_mut_ptr() };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&indata, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Turn what the user typed into a URL, or into a search when it is not an address. Pasted text becomes one line:
/// an address broken across lines is joined again, a sentence gets spaces.
pub fn one_line(t: &str) -> String {
    let t: String = t.trim().chars().take(32_000).collect();
    let lower = t.to_ascii_lowercase();
    let glue = if lower.starts_with("http://") || lower.starts_with("https://") { "" } else { " " };
    t.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(glue)
}

pub fn resolve(input: &str, engine: usize) -> String {
    let text = input.trim();
    let lower = text.to_ascii_lowercase();
    if ["http://", "https://", "file:///", "madify://", "view-source:", "chrome-extension://"].iter().any(|p| lower.starts_with(p))
        || lower == "about:blank"
    {
        return text.to_string();
    }
    let b = text.as_bytes();
    if b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        let path = text.replace('\\', "/").replace('%', "%25").replace(' ', "%20").replace('#', "%23");
        return format!("file:///{path}");
    }
    if !text.contains(char::is_whitespace) {
        let host_port = text.split(['/', '?', '#']).next().unwrap_or("");
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        };
        let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok());
        let local = host.eq_ignore_ascii_case("localhost");
        let ip = host.parse::<std::net::Ipv4Addr>().is_ok();
        let tld_ok = host.rsplit_once('.').is_some_and(|(name, tld)| {
            !name.is_empty() && tld.chars().count() >= 2 && tld.chars().all(|c| c.is_alphabetic() || c == '-')
                || tld.starts_with("xn--")
        });
        let chars_ok = !host.starts_with('.')
            && !host.contains("..")
            && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.' || c == '_');
        if port_ok && (local || ip) {
            return format!("http://{text}");
        }
        if port_ok && chars_ok && tld_ok {
            return format!("https://{text}");
        }
    }
    search(text, engine)
}

/// Search address for `text`, even when it looks like a site address.
pub fn search(text: &str, engine: usize) -> String {
    let base = ENGINES.get(engine).unwrap_or(&ENGINES[0]).1;
    format!("{base}{}", encode_query(text.trim()))
}

/// Ctrl+Enter in the address box: "site" becomes https://www.site.com. None when it is not one plain word.
pub fn dotcom(text: &str) -> Option<String> {
    let t = text.trim();
    let ok = !t.is_empty() && !t.starts_with('-') && !t.ends_with('-') && t.chars().all(|c| c.is_alphanumeric() || c == '-');
    ok.then(|| format!("https://www.{}.com", t.to_lowercase()))
}

pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |x| x.1);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.rsplit_once('@').map_or(auth, |x| x.1);
    host.split(':').next().unwrap_or("")
}

/// Site name from user input or a page address, without `www.`. None when it is not a site name.
pub fn site_of(text: &str) -> Option<String> {
    let t = text.trim().to_lowercase();
    let t = if t.contains("://") { t } else { format!("https://{t}") };
    let h = host_of(&t).trim_start_matches("*.").trim_start_matches("www.").trim_matches('.').to_string();
    let ok = (h.contains('.') || h == "localhost") && h.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'));
    ok.then_some(h)
}

/// Whether this address belongs to one of the listed sites, or to a subdomain of one.
pub fn on_site(list: &[String], url: &str) -> bool {
    if list.is_empty() {
        return false;
    }
    let h = host_of(url).to_lowercase();
    list.iter().any(|d| h == *d || h.strip_suffix(d.as_str()).is_some_and(|r| r.ends_with('.')))
}

/// Third-party ad and tracker domains. Blocking them saves memory and data.
pub const BLOCKED: &[&str] = &[
    "doubleclick.net", "googlesyndication.com", "googleadservices.com", "google-analytics.com",
    "adservice.google.com", "amazon-adsystem.com", "adnxs.com", "adsrvr.org", "criteo.com",
    "criteo.net", "taboola.com", "outbrain.com", "rubiconproject.com", "pubmatic.com", "openx.net",
    "casalemedia.com", "scorecardresearch.com", "quantserve.com", "moatads.com", "adform.net",
    "smartadserver.com", "bidswitch.net", "yieldmo.com", "sharethrough.com", "3lift.com",
    "teads.tv", "mgid.com", "revcontent.com", "propellerads.com", "popads.net", "popcash.net",
    "adsterra.com", "exoclick.com", "hotjar.com", "mouseflow.com", "fullstory.com",
    "crazyegg.com", "chartbeat.com", "adcolony.com", "serving-sys.com", "media.net",
    "zedo.com", "adroll.com", "demdex.net", "bluekai.com", "innity.com", "innity.net",
    "googletagservices.com", "googletagmanager.com", "app-measurement.com", "branch.io", "amplitude.com",
    "mixpanel.com", "segment.io", "segment.com", "heapanalytics.com", "kissmetrics.com", "ads-twitter.com",
    "static.ads-twitter.com", "analytics.tiktok.com", "ads.tiktok.com", "pixel.spotify.com",
    "adeventtracker.spotify.com", "analytics.spotify.com", "ads.yahoo.com", "advertising.com",
    // Additional ad exchanges and networks (broader coverage, Brave style).
    "2mdn.net", "indexww.com", "contextweb.com", "lijit.com", "sonobi.com", "spotxchange.com",
    "spotx.tv", "adsafeprotected.com", "adsymptotic.com", "agkn.com", "rlcdn.com", "crwdcntrl.net",
    "everesttech.net", "gumgum.com", "districtm.io", "sharethrough.com", "yieldlab.net",
    "improvedigital.com", "onetag.com", "richaudience.com", "adyoulike.com", "connatix.com",
    "vidazoo.com", "aniview.com", "primis.tech", "smaato.net", "inmobi.com", "applovin.com",
    "vungle.com", "chartboost.com", "mopub.com", "tapad.com", "liadm.com", "id5-sync.com",
    "pubnative.net", "adkernel.com", "smartclip.net", "adtelligent.com", "yieldmo.com",
    // Additional trackers and analytics.
    "clarity.ms", "mc.yandex.ru", "matomo.cloud", "stats.wp.com", "quantcast.com",
    "cxense.com", "permutive.com", "tynt.com", "parsely.com", "nr-data.net", "bugsnag.com",
    // Popunders and aggressive ads.
    "juicyads.com", "trafficjunky.com", "hilltopads.net", "clickadu.com", "a-mo.net",
    "admaven.com", "mgid.net", "revcontent.net",
];

/// The file of a saved site logo (favicon), so that bookmarks keep their logo after reopening.
pub fn icon_file(dir: &Path, host: &str) -> PathBuf {
    let folder = dir.join("ikon");
    let _ = std::fs::create_dir_all(&folder);
    let safe: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    folder.join(format!("{safe}.png"))
}

pub fn is_blocked(url: &str) -> bool {
    let host = host_of(url).to_ascii_lowercase();
    BLOCKED.iter().any(|d| host == *d || host.strip_suffix(d).is_some_and(|p| p.ends_with('.')))
}

/// One row in the bookmark list. The number is the bookmark's index; for a folder, that of its first bookmark.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Entry {
    Up,
    Folder(usize, usize),
    Mark(usize),
}

/// The content of folder `dir`, or the top level when empty: a folder appears where its first bookmark is.
pub fn entries(marks: &[Bookmark], dir: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    if !dir.is_empty() {
        out.push(Entry::Up);
        out.extend((0..marks.len()).filter(|i| marks[*i].folder == dir).map(Entry::Mark));
        return out;
    }
    let mut at: std::collections::HashMap<&str, usize> = Default::default();
    for (i, m) in marks.iter().enumerate() {
        if m.folder.is_empty() {
            out.push(Entry::Mark(i));
        } else if let Some(Entry::Folder(_, n)) = at.get(m.folder.as_str()).and_then(|k| out.get_mut(*k)) {
            *n += 1;
        } else {
            at.insert(&m.folder, out.len());
            out.push(Entry::Folder(i, 1));
        }
    }
    out
}

/// Move a bookmark to the end of folder `to`, without moving the folder itself. Empty: take it out of its folder.
pub fn move_mark(marks: &mut Vec<Bookmark>, i: usize, to: String) {
    let mut m = marks.remove(i);
    let near = if to.is_empty() { &m.folder } else { &to };
    let at = marks.iter().rposition(|b| b.folder == *near).map_or(i, |k| k + 1);
    m.folder = to;
    marks.insert(at, m);
}

/// Drag bookmark `from` to the place of bookmark `to`; `whole`: its whole folder moves along. Returns the new
/// position.
pub fn shift_mark(marks: &mut Vec<Bookmark>, from: usize, to: usize, whole: bool) -> usize {
    let folder = marks[from].folder.clone();
    if !whole && !folder.is_empty() {
        // Inside a folder: its content trades places, the folder itself stays put.
        let at: Vec<usize> = (0..marks.len()).filter(|i| marks[*i].folder == folder).collect();
        let (Some(a), Some(b)) = (at.iter().position(|i| *i == from), at.iter().position(|i| *i == to)) else { return from };
        let mut k = a;
        while k != b {
            let n = if b > k { k + 1 } else { k - 1 };
            marks.swap(at[k], at[n]);
            k = n;
        }
        return to;
    }
    let mine = |i: usize, m: &Bookmark| if whole { m.folder == folder } else { i == from };
    if mine(to, &marks[to]) {
        return from;
    }
    let before = (0..to).filter(|i| !mine(*i, &marks[*i])).count();
    let at = before + (to > from) as usize;
    let (mut block, mut rest) = (Vec::new(), Vec::new());
    for (i, m) in std::mem::take(marks).into_iter().enumerate() {
        if if whole { m.folder == folder } else { i == from } { block.push(m) } else { rest.push(m) }
    }
    rest.splice(at..at, block);
    *marks = rest;
    at
}

/// Find suggestions for the address box: bookmarks first, then recent history.
pub fn suggest(q: &str, marks: &[Bookmark], history: &[Visit], max: usize) -> Vec<Bookmark> {
    let q = q.trim().to_lowercase();
    let mut out: Vec<Bookmark> = Vec::new();
    if q.is_empty() {
        return out;
    }
    let all = marks
        .iter()
        .map(|b| (&b.url, &b.title))
        .chain(history.iter().rev().map(|v| (&v.url, &v.title)));
    for (url, title) in all {
        if (url.to_lowercase().contains(&q) || title.to_lowercase().contains(&q))
            && !out.iter().any(|o| o.url == *url)
        {
            out.push(Bookmark { url: url.clone(), title: title.clone(), ..Default::default() });
            if out.len() == max {
                break;
            }
        }
    }
    out
}

/// Tidy up a DoH server address. "1.1.1.1" or just a server name is completed into a full address.
pub fn doh_url(t: &str) -> Option<String> {
    let t = t.trim().trim_end_matches('/');
    let rest = t.strip_prefix("https://").unwrap_or(t);
    let (host, path) = rest.split_once('/').map_or((rest, "dns-query"), |(h, p)| (h, p));
    let good = host.contains('.')
        && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c))
        && path.chars().all(|c| c.is_ascii_graphic());
    good.then(|| format!("https://{host}/{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geser_bookmark() {
        let buat = |t: &str| t.split(' ').map(|w| {
            let (f, n) = w.split_once('/').unwrap_or(("", w));
            Bookmark { url: n.into(), title: n.into(), folder: f.into() }
        }).collect::<Vec<_>>();
        let geser = |t: &str, a, b, whole| {
            let mut m = buat(t);
            let at = shift_mark(&mut m, a, b, whole);
            (m.iter().map(|m| m.title.as_str()).collect::<Vec<_>>().join(""), at)
        };
        assert_eq!(geser("a b c d", 0, 2, false), ("bcad".into(), 2));
        assert_eq!(geser("a b c d", 3, 1, false), ("adbc".into(), 1));
        assert_eq!(geser("a F/x b F/y c", 1, 4, true), ("abcxy".into(), 3));
        assert_eq!(geser("a F/x b F/y c", 1, 0, true), ("xyabc".into(), 0));
        assert_eq!(geser("a F/x b F/y F/z", 1, 4, false), ("aybzx".into(), 4));
        assert_eq!(geser("a F/x b F/y F/z", 4, 1, false), ("azbxy".into(), 1));
        assert_eq!(geser("a F/x F/y b", 0, 1, false), ("xayb".into(), 1));
        assert_eq!(geser("F/x F/y", 0, 1, true), ("xy".into(), 0));
    }

    #[test]
    fn situs_anti_tidur() {
        let s = |t: &str| site_of(t).unwrap_or_default();
        assert_eq!((s(" https://WWW.Spotify.com/x?y "), s("*.discord.com"), s("web.whatsapp.com:443/a")), ("spotify.com".into(), "discord.com".into(), "web.whatsapp.com".into()));
        assert_eq!((s(""), s("musik saya"), s("spotify"), s("localhost:80")), ("".into(), "".into(), "".into(), "localhost".into()));
        let l = ["spotify.com".to_string()];
        assert!(on_site(&l, "https://open.spotify.com/a") && on_site(&l, "https://www.spotify.com") && on_site(&l, "https://spotify.com/"));
        assert!(!on_site(&l, "https://notspotify.com/") && !on_site(&l, "https://spotify.com.evil.net/") && !on_site(&[], "https://spotify.com"));
    }

    #[test]
    fn folder_bookmark() {
        let b = |u: &str, f: &str| Bookmark { url: u.into(), title: u.into(), folder: f.into() };
        let m = [b("1", ""), b("2", "A"), b("3", "B"), b("4", "A"), b("5", "")];
        assert_eq!(entries(&m, ""), [Entry::Mark(0), Entry::Folder(1, 2), Entry::Folder(2, 1), Entry::Mark(4)]);
        assert_eq!(entries(&m, "A"), [Entry::Up, Entry::Mark(1), Entry::Mark(3)]);
        let mut l = m.to_vec();
        move_mark(&mut l, 0, "B".into());
        assert_eq!(l.iter().map(|b| b.url.as_str()).collect::<String>(), "23145");
        assert_eq!(entries(&l, ""), [Entry::Folder(0, 2), Entry::Folder(1, 2), Entry::Mark(4)]);
        move_mark(&mut l, 0, String::new());
        assert_eq!(l.iter().map(|b| b.url.as_str()).collect::<String>(), "31425");
        // Files from old versions without folders still load, and bookmarks without one are written as before.
        let old: Bookmark = serde_json::from_str(r#"{"url":"u","title":"t"}"#).unwrap();
        assert!(old.folder.is_empty() && !serde_json::to_string(&old).unwrap().contains("folder"));
    }

    #[test]
    fn alamat_dns() {
        assert_eq!(doh_url(" 1.1.1.1 ").as_deref(), Some("https://1.1.1.1/dns-query"));
        assert_eq!(doh_url("https://dns.nextdns.io/abc12").as_deref(), Some("https://dns.nextdns.io/abc12"));
        assert_eq!(doh_url("http://dns.google/dns-query"), None);
        assert_eq!(doh_url("https://"), None);
        assert_eq!(doh_url("bukan alamat"), None);
    }

    #[test]
    fn alamat_dan_pencarian() {
        assert_eq!(resolve("youtube.com", 0), "https://youtube.com");
        assert_eq!(resolve(" https://a.b/c ", 0), "https://a.b/c");
        assert_eq!(resolve("localhost:3000/x", 0), "http://localhost:3000/x");
        assert_eq!(resolve("192.168.1.1", 0), "http://192.168.1.1");
        assert_eq!(resolve("tokopedia.com/cari?q=a", 0), "https://tokopedia.com/cari?q=a");
        assert_eq!(resolve("C:\\a b\\x.html", 0), "file:///C:/a%20b/x.html");
        assert_eq!(dotcom(" Madify ").as_deref(), Some("https://www.madify.com"));
        assert!(dotcom("dua kata").is_none() && dotcom("situs.id").is_none() && dotcom("").is_none());
        assert_eq!(search("situs.com & b", 0), "https://www.google.com/search?q=situs.com+%26+b");
        assert_eq!(resolve("harga beras", 0), "https://www.google.com/search?q=harga+beras");
        assert_eq!(resolve("1+1=2 & é", 1), "https://duckduckgo.com/?q=1%2B1%3D2+%26+%C3%A9");
        assert!(resolve("javascript:alert(1)", 0).starts_with("https://www.google.com/search"));
        assert!(resolve("3.14", 0).starts_with("https://www.google.com/search"));
        assert!(resolve("node.js:abc", 0).starts_with("https://www.google.com/search"));
        assert!(resolve("x", 99).starts_with("https://www.google.com/"));
    }

    #[test]
    fn blokir_hanya_domain_yang_tepat() {
        assert!(is_blocked("https://ad.doubleclick.net/x"));
        assert!(is_blocked("https://doubleclick.net"));
        assert!(!is_blocked("https://notdoubleclick.net/"));
        assert!(!is_blocked("https://example.com/?u=https://ad.doubleclick.net/"));
        assert!(!is_blocked("https://www.youtube.com/watch?v=1"));
        assert!(!is_blocked("https://doubleclick.net@example.com/"));
    }

    #[test]
    fn saran_tanpa_duplikat() {
        let m = vec![Bookmark { url: "https://y.com/".into(), title: "YouTube".into(), ..Default::default() }];
        let h = vec![
            Visit { url: "https://y.com/".into(), title: "YouTube".into(), time: 1 },
            Visit { url: "https://z.com/you".into(), title: "Z".into(), time: 2 },
        ];
        assert_eq!(suggest("YOU", &m, &h, 7).len(), 2);
        assert_eq!(suggest("you", &m, &h, 1).len(), 1);
        assert!(suggest("  ", &m, &h, 7).is_empty());
    }

    #[test]
    fn simpan_muat_dan_berkas_rusak() {
        let d = std::env::temp_dir().join(format!("madify-uji-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let s = Settings { engine: 2, ..Default::default() };
        assert!(save(&d, "a.json", &s) && save(&d, "a.json", &s));
        assert_eq!(load::<Settings>(&d, "a.json").unwrap().engine, 2);
        std::fs::write(d.join("a.json"), b"{rusak").unwrap();
        assert!(load::<Settings>(&d, "a.json").is_none());
        assert!(d.join("a.json.rusak").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
