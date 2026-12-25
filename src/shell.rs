//! Relations with Windows and other browsers: the default browser, and bookmarks that can be imported.
use crate::store::{entries, Bookmark, Entry, Visit, HISTORY_MAX};
use std::path::{Path, PathBuf};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const PROG: &str = "MadifyHTML";
const CLIENT: &str = "Software\\Clients\\StartMenuInternet\\Madify";

/// Madify is already the default browser for https addresses.
pub fn is_default() -> bool {
    unsafe {
        let Ok(r) = CoCreateInstance::<_, IApplicationAssociationRegistration>(&ApplicationAssociationRegistration, None, CLSCTX_INPROC_SERVER) else {
            return false;
        };
        let Ok(p) = r.QueryCurrentDefault(w!("https"), AT_URLPROTOCOL, AL_EFFECTIVE) else { return false };
        let id = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        id == PROG
    }
}

/// Register Madify as a browser, only for this user. The uninstaller removes the same keys.
fn register(exe: &Path) -> windows::core::Result<()> {
    let exe = exe.display();
    let (icon, open) = (format!("\"{exe}\",0"), format!("\"{exe}\" \"%1\""));
    let prog = format!("Software\\Classes\\{PROG}");
    let caps = format!("{CLIENT}\\Capabilities");
    let mut all: Vec<(String, &str, String)> = vec![
        (prog.clone(), "", "Madify Document".into()),
        (format!("{prog}\\DefaultIcon"), "", icon.clone()),
        (format!("{prog}\\shell\\open\\command"), "", open),
        (format!("{prog}\\Application"), "ApplicationName", "Madify".into()),
        (format!("{prog}\\Application"), "ApplicationIcon", icon.clone()),
        (CLIENT.into(), "", "Madify".into()),
        (format!("{CLIENT}\\DefaultIcon"), "", icon.clone()),
        (format!("{CLIENT}\\shell\\open\\command"), "", format!("\"{exe}\"")),
        (caps.clone(), "ApplicationName", "Madify".into()),
        (caps.clone(), "ApplicationDescription", "Lightweight web browser written in Rust".into()),
        (caps.clone(), "ApplicationIcon", icon),
        (format!("{caps}\\StartMenu"), "StartMenuInternet", "Madify".into()),
        ("Software\\RegisteredApplications".into(), "Madify", caps.clone()),
    ];
    all.extend(["http", "https"].map(|p| (format!("{caps}\\URLAssociations"), p, PROG.into())));
    all.extend([".htm", ".html", ".xhtml"].map(|p| (format!("{caps}\\FileAssociations"), p, PROG.into())));
    for (key, name, value) in all {
        let v: Vec<u16> = value.encode_utf16().chain([0]).collect();
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), REG_SZ.0, Some(v.as_ptr() as _), v.len() as u32 * 2) }.ok()?;
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

/// Windows only lets the user choose, so its settings page is opened.
pub fn ask_default() -> windows::core::Result<()> {
    register(&std::env::current_exe()?)?;
    unsafe { ShellExecuteW(None, w!("open"), w!("ms-settings:defaultapps?registeredAppUser=Madify"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    Ok(())
}

/// Chromium's bookmark files. Chrome stores the bookmarks of a Google account apart from those that exist only on
/// this computer.
const MARK_FILES: [&str; 2] = ["Bookmarks", "AccountBookmarks"];
/// The Firefox database: bookmarks and history in one.
const PLACES: &str = "places.sqlite";

/// Profiles of other browsers on this computer: the browser's name (and its profile) and the folder.
pub fn sources() -> Vec<(String, PathBuf)> {
    let env = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_default());
    find_sources(&env("LOCALAPPDATA"), &env("APPDATA"))
}

fn find_sources(local: &Path, roam: &Path) -> Vec<(String, PathBuf)> {
    let folders = |root: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort();
        v
    };
    let mut out = vec![];
    for (name, root) in [
        ("Chrome", local.join("Google\\Chrome\\User Data")),
        ("Edge", local.join("Microsoft\\Edge\\User Data")),
        ("Brave", local.join("BraveSoftware\\Brave-Browser\\User Data")),
        ("Vivaldi", local.join("Vivaldi\\User Data")),
        ("Chromium", local.join("Chromium\\User Data")),
        ("Yandex", local.join("Yandex\\YandexBrowser\\User Data")),
        ("Opera", roam.join("Opera Software\\Opera Stable")),
        ("Opera GX", roam.join("Opera Software\\Opera GX Stable")),
    ] {
        let mut dirs = folders(&root);
        dirs.insert(0, root.clone());
        let found: Vec<PathBuf> = dirs.into_iter().filter(|d| MARK_FILES.iter().chain(&["History"]).any(|f| d.join(f).is_file())).collect();
        // Name and Google account of each profile, as shown in the browser itself.
        let state: serde_json::Value = std::fs::read(root.join("Local State")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        for d in &found {
            let profile = d.file_name().unwrap_or_default().to_string_lossy();
            let info = &state["profile"]["info_cache"][profile.as_ref()];
            let who = [&info["user_name"], &info["name"]].into_iter().filter_map(|v| v.as_str()).find(|v| !v.is_empty()).unwrap_or(&profile);
            out.push((if found.len() > 1 || info["user_name"].as_str().is_some_and(|u| !u.is_empty()) { format!("{name} ({who})") } else { name.into() }, d.clone()));
        }
    }
    for (name, root) in [
        ("Firefox", roam.join("Mozilla\\Firefox\\Profiles")),
        // Firefox from the Microsoft Store.
        ("Firefox", local.join("Packages\\Mozilla.Firefox_n80bbvh6b1yt2\\LocalCache\\Roaming\\Mozilla\\Firefox\\Profiles")),
        ("LibreWolf", roam.join("librewolf\\Profiles")),
        ("Waterfox", roam.join("Waterfox\\Profiles")),
        ("Zen", roam.join("zen\\Profiles")),
    ] {
        let found: Vec<PathBuf> = folders(&root).into_iter().filter(|d| d.join(PLACES).is_file()).collect();
        for d in &found {
            // Profile folders have names like "ab12cd34.default-release".
            let who = d.file_name().unwrap_or_default().to_string_lossy();
            let who = who.split_once('.').map_or(who.as_ref(), |w| w.1);
            out.push((if found.len() > 1 { format!("{name} ({who})") } else { name.into() }, d.clone()));
        }
    }
    out
}

/// Bookmarks and history from one profile of another browser. None when there are no readable bookmarks. The
/// database is locked while that browser is open, so a copy in `tmp` is read instead.
pub fn profile(dir: &Path, tmp: &Path) -> (Option<Vec<Bookmark>>, Vec<Visit>) {
    let places = dir.join(PLACES);
    if places.is_file() {
        return with_copy(&places, tmp, |f| (fox_marks(f), fox_history(f))).unwrap_or_default();
    }
    let lists: Vec<Vec<Bookmark>> = MARK_FILES.iter().filter_map(|f| read_json(&std::fs::read(dir.join(f)).ok()?)).collect();
    let visits = with_copy(&dir.join("History"), tmp, |f| {
        // Chromium counts microseconds since 1601.
        visits(f, "SELECT url, title, last_visit_time / 1000000 - 11644473600 FROM urls WHERE hidden = 0 AND last_visit_time > 0 ORDER BY last_visit_time DESC")
    });
    ((!lists.is_empty()).then(|| lists.concat()), visits.unwrap_or_default())
}

/// Run `f` on a copy of the database, then delete the copy. The latest changes may still be in the `-wal` file.
fn with_copy<T>(file: &Path, tmp: &Path, f: impl FnOnce(&Path) -> T) -> Option<T> {
    let side = |p: &Path, end: &str| {
        let mut n = p.as_os_str().to_owned();
        n.push(end);
        PathBuf::from(n)
    };
    let clean = || ["", "-wal", "-shm", "-journal"].iter().for_each(|e| drop(std::fs::remove_file(side(tmp, e))));
    clean();
    let out = std::fs::copy(file, tmp).ok().map(|_| {
        let _ = std::fs::copy(side(file, "-wal"), side(tmp, "-wal"));
        f(tmp)
    });
    clean();
    out
}

fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Unique addresses with their last visit, at most `HISTORY_MAX`. Columns of `sql`: address, title, Unix seconds.
fn visits(file: &Path, sql: &str) -> Vec<Visit> {
    let rows = unsafe { rows(file, &format!("{sql} LIMIT {HISTORY_MAX}"), 3) }.unwrap_or_default();
    let mut rows = rows.into_iter().map(|r| <[String; 3]>::try_from(r).unwrap_or_default());
    let one = |[url, title, time]: [String; 3]| {
        let title = if title.is_empty() { crate::store::host_of(&url).to_string() } else { title };
        Visit { title, time: time.parse().unwrap_or(0), url }
    };
    rows.by_ref().filter(|r| is_web(&r[0])).map(one).collect()
}

fn fox_history(file: &Path) -> Vec<Visit> {
    visits(file, "SELECT url, title, last_visit_date / 1000000 FROM moz_places WHERE hidden = 0 AND last_visit_date > 0 ORDER BY last_visit_date DESC")
}

fn fox_marks(file: &Path) -> Option<Vec<Bookmark>> {
    let sql = "SELECT b.id, b.parent, b.type, b.guid, b.title, p.url FROM moz_bookmarks b LEFT JOIN moz_places p ON p.id = b.fk ORDER BY b.position";
    let rows = unsafe { rows(file, sql, 6) }?;
    fn walk(rows: &[Vec<String>], id: &str, path: &mut Vec<String>, out: &mut Vec<Bookmark>) {
        for r in rows.iter().filter(|r| r[1] == id && r[0] != id) {
            match r[2].as_str() {
                "1" if is_web(&r[5]) => {
                    let title = if r[4].is_empty() { crate::store::host_of(&r[5]).to_string() } else { r[4].clone() };
                    out.push(Bookmark { url: r[5].clone(), title, folder: join(path) });
                }
                "2" if path.len() < 64 => {
                    path.push(r[4].clone());
                    walk(rows, &r[0], path, out);
                    path.pop();
                }
                _ => {}
            }
        }
    }
    let mut out = vec![];
    // The bookmarks bar first, as with Chromium. The "tags" folder is not bookmarks.
    for root in ["toolbar_____", "menu________", "unfiled_____", "mobile______"] {
        if let Some(r) = rows.iter().find(|r| r[3] == root) {
            walk(&rows, &r[0], &mut vec![], &mut out);
        }
    }
    Some(out)
}

/// The result of `sql` as text, `n` columns per row. SQLite is the one built into Windows, so that Madify does not
/// have to bring its own library.
unsafe fn rows(file: &Path, sql: &str, n: i32) -> Option<Vec<Vec<String>>> {
    use std::ffi::{c_char, c_int, c_void, CString};
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    type Db = *mut c_void;
    let lib = LoadLibraryExW(w!("winsqlite3.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
    macro_rules! get {
        ($n:literal, $t:ty) => {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(GetProcAddress(lib, s!($n))?)
        };
    }
    let open = get!("sqlite3_open_v2", unsafe extern "system" fn(*const c_char, *mut Db, c_int, *const c_char) -> c_int);
    let close = get!("sqlite3_close", unsafe extern "system" fn(Db) -> c_int);
    let prepare = get!("sqlite3_prepare_v2", unsafe extern "system" fn(Db, *const c_char, c_int, *mut Db, *mut *const c_char) -> c_int);
    let step = get!("sqlite3_step", unsafe extern "system" fn(Db) -> c_int);
    let done = get!("sqlite3_finalize", unsafe extern "system" fn(Db) -> c_int);
    let text = get!("sqlite3_column_text", unsafe extern "system" fn(Db, c_int) -> *const u8);
    let size = get!("sqlite3_column_bytes", unsafe extern "system" fn(Db, c_int) -> c_int);

    let path = CString::new(file.to_str()?).ok()?;
    let sql = CString::new(sql).ok()?;
    let (mut db, mut q) = (std::ptr::null_mut(), std::ptr::null_mut());
    let mut out = None;
    // Read-write, because the `-wal` file can only be merged when the copy is writable.
    if open(path.as_ptr(), &mut db, 2, std::ptr::null()) == 0 && prepare(db, sql.as_ptr(), -1, &mut q, std::ptr::null_mut()) == 0 {
        let col = |i| {
            let p = text(q, i);
            if p.is_null() { String::new() } else { String::from_utf8_lossy(std::slice::from_raw_parts(p, size(q, i).max(0) as usize)).into_owned() }
        };
        let mut v = vec![];
        let end = loop {
            match step(q) {
                100 => v.push((0..n).map(col).collect()),
                r => break r,
            }
        };
        out = (end == 101).then_some(v); // anything else than "done" is an error, such as a locked file
        done(q);
    }
    close(db);
    out
}

/// `rows` for a database of our own. `n` = 0: a command without a result.
pub fn query(file: &Path, sql: &str, n: i32) -> Option<Vec<Vec<String>>> {
    unsafe { rows(file, sql, n) }
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let hit = rest.find(';').filter(|n| *n <= 10).and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                n => {
                    let n = n.strip_prefix('#')?;
                    let hex = n.strip_prefix(['x', 'X']);
                    char::from_u32(hex.map_or_else(|| n.parse().ok(), |h| u32::from_str_radix(h, 16).ok())?)?
                }
            };
            Some((c, end + 1))
        });
        let (c, n) = hit.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[n..];
    }
    out + rest
}

/// HTML bookmark files (Netscape format), exported by every major browser.
fn read_html(raw: &[u8]) -> Option<Vec<Bookmark>> {
    let text = String::from_utf8_lossy(raw);
    let low = text.to_ascii_lowercase(); // same length, so positions apply to both
    if !low.contains("netscape-bookmark") && !low.contains("<dt>") {
        return None;
    }
    let mut out = vec![];
    let mut at = 0;
    // The open folder; `next` is the title whose content is about to begin.
    let (mut path, mut next): (Vec<String>, String) = Default::default();
    while let Some(n) = low[at..].find('<') {
        let tag = at + n;
        let t = &low[tag..];
        if t.starts_with("<h3") {
            let Some(open) = t.find('>').map(|n| tag + n) else { break };
            let end = low[open..].find("</h3").map_or(low.len(), |n| open + n);
            at = end.max(open + 1);
            // The other browser's bookmarks bar is the top level, not a folder.
            let bar = low[tag..open].contains("personal_toolbar_folder") || low[tag..open].contains("unfiled_bookmarks_folder");
            next = if bar { String::new() } else { unescape(text[open + 1..end].split('<').next().unwrap_or("").trim()) };
            continue;
        } else if t.starts_with("<dl") {
            path.push(std::mem::take(&mut next));
        } else if t.starts_with("</dl") {
            path.pop();
        }
        if !t.starts_with("<a ") {
            at = tag + 1;
            continue;
        }
        let Some(open) = low[tag..].find('>').map(|n| tag + n) else { break };
        let end = low[open..].find("</a>").map_or(low.len(), |n| open + n);
        at = open + 1;
        let Some(h) = low[tag..open].find("href=").map(|n| tag + n + 5) else { continue };
        let val = &text[h..open];
        let url = match val.chars().next() {
            Some(q @ ('"' | '\'')) => val[1..].split(q).next(),
            _ => val.split_ascii_whitespace().next(),
        };
        let url = unescape(url.unwrap_or("").trim());
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        let title = unescape(text[open + 1..end].split('<').next().unwrap_or("").trim());
        let title = if title.is_empty() { crate::store::host_of(&url).to_string() } else { title };
        out.push(Bookmark { url, title, folder: join(&path) });
    }
    Some(out)
}

/// Nested folders become one name, because Madify's folders have only one level.
fn join(path: &[String]) -> String {
    path.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" / ")
}

/// Bookmarks as HTML that other browsers can import.
pub fn to_html(marks: &[Bookmark]) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\r\n<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\r\n\
         <TITLE>Bookmarks</TITLE>\r\n<H1>Bookmarks</H1>\r\n<DL><p>\r\n",
    );
    let line = |i: usize| format!("    <DT><A HREF=\"{}\">{}</A>\r\n", esc(&marks[i].url), esc(&marks[i].title));
    for e in entries(marks, "") {
        match e {
            Entry::Mark(i) => out.push_str(&line(i)),
            Entry::Folder(i, _) => {
                out.push_str(&format!("    <DT><H3>{}</H3>\r\n    <DL><p>\r\n", esc(&marks[i].folder)));
                (i..marks.len()).filter(|k| marks[*k].folder == marks[i].folder).for_each(|k| out.push_str(&line(k)));
                out.push_str("    </DL><p>\r\n");
            }
            Entry::Up => {}
        }
    }
    out + "</DL><p>\r\n"
}

/// The content of a bookmark file, whether Chromium's own (JSON) or an export (HTML).
pub fn read(raw: &[u8]) -> Option<Vec<Bookmark>> {
    read_json(raw).or_else(|| read_html(raw))
}

/// The content of a bookmark file, with the bookmarks bar first.
fn read_json(raw: &[u8]) -> Option<Vec<Bookmark>> {
    fn walk(v: &serde_json::Value, out: &mut Vec<Bookmark>, path: &mut Vec<String>) {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
        let url = text("url");
        if url.starts_with("http://") || url.starts_with("https://") {
            let title = if text("name").is_empty() { crate::store::host_of(url) } else { text("name") };
            out.push(Bookmark { url: url.into(), title: title.into(), folder: join(path) });
        }
        for c in v.get("children").and_then(|c| c.as_array()).into_iter().flatten() {
            if path.len() >= 64 {
                break;
            }
            let name = c.get("name").and_then(|n| n.as_str()).filter(|_| c.get("children").is_some());
            path.push(name.unwrap_or_default().into());
            walk(c, out, path);
            path.pop();
        }
    }
    let v: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let roots = v.get("roots")?;
    let mut out = vec![];
    for k in ["bookmark_bar", "other", "synced"] {
        if let Some(r) = roots.get(k) {
            walk(r, &mut out, &mut vec![]);
        }
    }
    Some(out)
}

/// How long the user has not touched the mouse or keyboard.
pub fn idle_ms() -> u32 {
    use windows::Win32::{System::SystemInformation::GetTickCount, UI::Input::KeyboardAndMouse::*};
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { if GetLastInputInfo(&mut l).as_bool() { GetTickCount().wrapping_sub(l.dwTime) } else { u32::MAX } }
}

#[cfg(test)]
mod tests {
    #[test]
    fn berkas_html() {
        let raw = "<!DOCTYPE NETSCAPE-Bookmark-file-1><DL><p><DT><H3>Folder</H3><DL><p>\n<DT><A HREF=\"https://a.com/?x=1&amp;y=2\" ADD_DATE=\"1\" ICON=\"data:image/png;base64,AA\">A &lt;b&gt; &#39;é&#39; &x</A>\n<DT><a href='http://b.com/'></a><DT><A HREF=\"javascript:alert(1)\">js</A><DT><A HREF=\"place:x\">p</A>";
        let l = super::read(raw.as_bytes()).unwrap();
        let v: Vec<_> = l.iter().map(|b| (b.url.as_str(), b.title.as_str())).collect();
        assert_eq!(v, [("https://a.com/?x=1&y=2", "A <b> 'é' &x"), ("http://b.com/", "b.com")]);
        assert_eq!(l.iter().map(|b| b.folder.as_str()).collect::<Vec<_>>(), ["Folder", "Folder"]);
        let deep = "<DL><p><DT><H3 PERSONAL_TOOLBAR_FOLDER=\"true\">Bar</H3><DL><p><DT><A HREF=\"http://a\">a</A><DT><H3>K &amp; L</H3><DL><p><DT><H3>M</H3>\n<DL><p><DT><A HREF=\"http://b\">b</A></DL><p><DT><A HREF=\"http://c\">c</A></DL><p><DT><A HREF=\"http://d\">d</A></DL></DL>";
        let d = super::read(deep.as_bytes()).unwrap();
        let f: Vec<_> = d.iter().map(|b| (b.title.as_str(), b.folder.as_str())).collect();
        assert_eq!(f, [("a", ""), ("b", "K & L / M"), ("c", "K & L"), ("d", "")]);
        let r = super::read(super::to_html(&d).as_bytes()).unwrap();
        assert_eq!(r.iter().map(|b| (b.title.as_str(), b.folder.as_str())).collect::<Vec<_>>(), f);
        // An export reads back exactly the same.
        let again = super::read(super::to_html(&l).as_bytes()).unwrap();
        assert_eq!(again.iter().map(|b| (b.url.as_str(), b.title.as_str())).collect::<Vec<_>>(), v);
        assert!(super::read(b"bukan bookmark").is_none());
        assert!(super::read(b"<dt><a href=\"http://x").unwrap().is_empty());
    }

    #[test]
    fn profil_chrome_dengan_akun() {
        let base = std::env::temp_dir().join(format!("madify-uji-impor-{}", std::process::id()));
        let dir = base.join("Google\\Chrome\\User Data\\Default");
        std::fs::create_dir_all(&dir).unwrap();
        let file = |n: &str, u: &str| std::fs::write(dir.join(n), format!(r#"{{"roots":{{"bookmark_bar":{{"children":[{{"name":"F","children":[{{"name":"{n}","url":"{u}"}}]}}]}}}}}}"#)).unwrap();
        // Chrome signed in to a Google account: there is no "Bookmarks" file.
        file("AccountBookmarks", "https://akun.id/");
        let list = super::find_sources(&base, &base);
        assert_eq!(list, [("Chrome".to_string(), dir.clone())]);
        let read = || super::profile(&dir, &base.join("tmp")).0.map(|l| l.into_iter().map(|b| (b.url, b.folder)).collect::<Vec<_>>());
        assert_eq!(read().unwrap(), [("https://akun.id/".to_string(), "F".to_string())]);
        file("Bookmarks", "https://lokal.id/");
        assert_eq!(read().unwrap().len(), 2);
        std::fs::remove_file(dir.join("Bookmarks")).unwrap();
        std::fs::remove_file(dir.join("AccountBookmarks")).unwrap();
        assert!(read().is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn bookmark_chrome() {
        let raw = br#"{"roots":{"other":{"children":[{"name":"C","url":"https://c.id/"}]},
            "bookmark_bar":{"children":[{"name":"A","url":"https://a.id/"},{"name":"F","children":[{"name":"","url":"http://b.id/x"},
            {"name":"js","url":"javascript:alert(1)"}]}]}}}"#;
        let b = super::read(raw).unwrap();
        assert_eq!(b.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(), ["A", "b.id", "C"]);
        assert_eq!(b.iter().map(|b| b.folder.as_str()).collect::<Vec<_>>(), ["", "F", ""]);
        assert!(super::read(b"{}").is_none() && super::read(b"rusak").is_none());
    }
}
