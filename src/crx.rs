//! Extensions from the Chrome Web Store: download the package, match its owner, unpack it, and read its manifest.
use crate::google::{http_max, sha256};
use crate::lang::{tr, trf};
use serde_json::Value;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

pub const STORE: &str = "https://chromewebstore.google.com/category/extensions";
const MAX: usize = 120_000_000;

#[derive(Clone, Default)]
pub struct Info {
    pub name: String,
    pub version: String,
    pub about: String,
    /// The button page and the options page, relative to the extension folder.
    pub popup: String,
    pub options: String,
    /// The page that replaces the new tab.
    pub newtab: String,
    pub icon: Option<PathBuf>,
    /// Has a button without a page: the click is passed on to the extension.
    pub click: bool,
    /// What this extension can do, in the user's language.
    pub access: Vec<String>,
    /// For user script managers: the names their isolated worlds may use.
    pub worlds: Vec<String>,
    /// Raw permissions, to find out whether an update asks for more.
    wants: Vec<String>,
}

impl Info {
    /// Captures a tab's sound or picture, such as a volume booster.
    pub fn captures(&self) -> bool {
        self.wants.iter().any(|w| w == "tabCapture")
    }
}

pub enum Msg {
    /// The old web engine has stopped; the new one may start.
    EngineOff,
    /// Bookmarks (None: unreadable) and history from another browser.
    Imported(Option<Vec<crate::store::Bookmark>>, Vec<crate::store::Visit>),
    /// The logo of a site (host name) was just saved.
    Icon(String),
    Ready(String, Info),
    /// A fresh copy of the developer folder was prepared in `<id>.baru`.
    Fresh(String),
    Failed(String),
}

fn valid(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// The extension id when this address is an extension page on the Chrome Web Store.
pub fn store_id(url: &str) -> Option<&str> {
    let path = url
        .strip_prefix("https://chromewebstore.google.com/")
        .or_else(|| url.strip_prefix("https://chrome.google.com/webstore/"))?;
    let path = path.split(['?', '#']).next()?;
    path.split('/').any(|p| p == "detail").then(|| path.split('/').find(|p| valid(p)))?
}

pub fn folder(dir: &Path, id: &str) -> PathBuf {
    dir.join("ekstensi").join(id)
}

/// The extension id when a download is really a CRX package from the Chrome Web Store. Recognized by the file name
/// `<id>_<version>.crx` or by the CRX service address, so that an extension is installed directly instead of being
/// downloaded as a file (and then failing).
pub fn download_id(uri: &str, file: &str) -> Option<String> {
    let name = file.rsplit(['\\', '/']).next().unwrap_or(file).to_ascii_lowercase();
    let crx = name.ends_with(".crx") || uri.contains("/service/update2/crx") || uri.contains("/crx/blobs/");
    if !crx {
        return None;
    }
    let from_name = name.split(['_', '.']).next().unwrap_or("").to_string();
    let from_uri = uri
        .rsplit_once("id%3D")
        .or_else(|| uri.rsplit_once("id="))
        .map(|(_, r)| r.chars().take(32).collect::<String>().to_ascii_lowercase())
        .unwrap_or_default();
    [from_name, from_uri].into_iter().find(|c| valid(c))
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut v = 0;
    for i in 0..10 {
        let (x, rest) = b.split_first()?;
        *b = rest;
        v |= ((x & 0x7f) as u64) << (7 * i);
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// The byte fields of one protobuf message: (number, content).
fn fields(mut b: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = vec![];
    while !b.is_empty() {
        let tag = varint(&mut b)?;
        if tag & 7 != 2 {
            return None;
        }
        let n = varint(&mut b)? as usize;
        out.push((tag >> 3, b.get(..n)?));
        b = &b[n..];
    }
    Some(out)
}

/// The extension id from its public key, computed as in Chrome.
fn id_of(key: &[u8]) -> String {
    sha256(key)[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect()
}

/// Split a CRX3 package into its owner's public key and its ZIP archive. Packages whose key does not belong to `id`
/// are rejected.
fn split<'a>(raw: &'a [u8], id: &str) -> Option<(&'a [u8], &'a [u8])> {
    let num = |at: usize| Some(u32::from_le_bytes(raw.get(at..at + 4)?.try_into().ok()?) as usize);
    if !raw.starts_with(b"Cr24") || num(4)? != 3 {
        return None;
    }
    let end = num(8)?.checked_add(12)?;
    let (head, zip) = (raw.get(12..end)?, raw.get(end..)?);
    let key = fields(head)?.into_iter().filter(|f| f.0 == 2 || f.0 == 3).find_map(|(_, proof)| {
        let key = fields(proof)?.into_iter().find(|f| f.0 == 1)?.1;
        (id_of(key) == id).then_some(key)
    })?;
    zip.starts_with(b"PK").then_some((key, zip))
}

fn b64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub(crate) fn unb64(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (vec![], 0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn json(file: &Path) -> Option<Value> {
    let raw = std::fs::read(file).ok()?;
    serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).ok()
}

/// Manifest text; `__MSG_name__` is taken from the extension's language folder.
fn text(dir: &Path, m: &Value, s: &str) -> String {
    let Some(key) = s.strip_prefix("__MSG_").and_then(|s| s.strip_suffix("__")) else { return s.into() };
    let code = crate::lang::code().replace('-', "_");
    let own = m["default_locale"].as_str().unwrap_or("en");
    for l in [code.as_str(), code.split('_').next().unwrap_or("en"), own, "en"] {
        let Some(v) = json(&dir.join("_locales").join(l).join("messages.json")) else { continue };
        let hit = v.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)));
        if let Some(t) = hit.and_then(|(_, v)| v["message"].as_str()) {
            return t.into();
        }
    }
    key.into()
}

/// Every name of the extension, in any language it provides. The web engine uses one of them.
fn names(dir: &Path, m: &Value) -> Vec<String> {
    let raw = m["name"].as_str().unwrap_or_default();
    let mut out = vec![text(dir, m, raw)];
    if let Some(key) = raw.strip_prefix("__MSG_").and_then(|s| s.strip_suffix("__")) {
        for l in std::fs::read_dir(dir.join("_locales")).into_iter().flatten().flatten() {
            let Some(v) = json(&l.path().join("messages.json")) else { continue };
            let hit = v.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)));
            out.extend(hit.and_then(|(_, v)| v["message"].as_str()).map(String::from));
        }
    }
    out.retain(|n| !n.is_empty());
    out.sort();
    out.dedup();
    out
}

/// A file inside the extension folder; addresses that leave the folder are not used.
fn page(v: &Value) -> String {
    let p = v.as_str().unwrap_or("").trim_start_matches('/');
    if p.contains("..") || p.contains(':') || p.contains('\\') { String::new() } else { p.into() }
}

fn access(wants: &[String]) -> Vec<String> {
    let host = |w: &&String| w.contains("://") || *w == "<all_urls>";
    let every = |w: &String| w == "<all_urls>" || w.split_once("://").is_some_and(|(_, r)| r.starts_with("*/"));
    let mut out = vec![];
    if wants.iter().any(every) {
        out.push(tr("Membaca dan mengubah isi semua situs yang kamu buka").to_string());
    } else {
        let mut sites: Vec<&str> = wants.iter().filter(host).filter_map(|w| w.split("://").nth(1)?.split('/').next()).map(|h| h.trim_start_matches("*.")).collect();
        sites.sort();
        sites.dedup();
        if !sites.is_empty() {
            let more = if sites.len() > 3 { ", …" } else { "" };
            out.push(trf("Membaca dan mengubah isi {}", &[&format!("{}{more}", sites[..sites.len().min(3)].join(", "))]));
        }
    }
    let has = |n: &[&str]| wants.iter().any(|w| n.contains(&w.as_str()));
    for (names, line) in [
        (&["tabs", "webNavigation", "history"][..], "Melihat alamat yang kamu kunjungi"),
        (&["downloads"][..], "Mengatur unduhan"),
        (&["clipboardRead"][..], "Membaca papan klip"),
        (&["proxy", "debugger"][..], "Mengendalikan koneksi atau halaman"),
        (&["nativeMessaging"][..], "Berbicara dengan aplikasi lain di komputer ini"),
        (&["management"][..], "Mengatur ekstensi lain"),
        (&["userScripts"][..], "Menjalankan skrip tambahan yang kamu pasang di dalamnya"),
    ] {
        if has(names) {
            out.push(tr(line).into());
        }
    }
    out
}

/// Read the manifest of an unpacked extension.
pub fn read(dir: &Path) -> Result<Info, String> {
    let m = json(&dir.join("manifest.json")).ok_or_else(|| tr("Paket ekstensinya rusak.").to_string())?;
    if m.get("theme").is_some() || m.get("app").is_some() {
        return Err(tr("Ini tema atau aplikasi Chrome, bukan ekstensi.").into());
    }
    if m["manifest_version"].as_u64() != Some(3) {
        return Err(tr("Ekstensi ini memakai format lama (Manifest V2) yang sudah tidak didukung mesin Chromium.").into());
    }
    let list = |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(String::from).collect() };
    let mut wants = list(&m["permissions"]);
    wants.extend(list(&m["host_permissions"]));
    wants.extend(m["content_scripts"].as_array().into_iter().flatten().flat_map(|c| list(&c["matches"])));
    wants.sort();
    wants.dedup();
    let icon = m["icons"].as_object().and_then(|o| {
        let mut all: Vec<(i32, &Value)> = o.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect();
        all.sort_by_key(|(n, _)| if *n >= 48 { *n } else { 10_000 - n });
        let p = page(all.first()?.1);
        (!p.is_empty()).then(|| dir.join(p))
    });
    let options = page(&m["options_ui"]["page"]);
    let popup = page(&m["action"]["default_popup"]);
    let newtab = page(&m["chrome_url_overrides"]["newtab"]);
    let mut access = access(&wants);
    if !newtab.is_empty() {
        access.push(tr("Mengganti halaman tab baru").into());
    }
    Ok(Info {
        name: text(dir, &m, m["name"].as_str().unwrap_or("?")),
        version: m["version"].as_str().unwrap_or("0").into(),
        about: text(dir, &m, m["description"].as_str().unwrap_or("")),
        click: popup.is_empty() && m["action"].is_object() && m["background"]["service_worker"].is_string(),
        popup,
        options: if options.is_empty() { page(&m["options_page"]) } else { options },
        icon,
        newtab,
        access,
        worlds: if wants.iter().any(|w| w == "userScripts") { names(dir, &m) } else { Vec::new() },
        wants,
    })
}

fn address(id: &str, version: &str, response: &str) -> String {
    let engine = crate::engine::version().split(' ').next().unwrap_or("120.0.0.0");
    format!(
        "https://clients2.google.com/service/update2/crx?response={response}&os=win&arch=x64&os_arch=x86_64&prod=chromiumcrx\
         &prodchannel=&prodversion={engine}&lang={}&acceptformat=crx3&x=id%3D{id}{version}%26uc",
        crate::lang::code()
    )
}

/// The extension id from the CRX3 header (signed_header_data → crx_id), for any `.crx` file.
fn header_id(raw: &[u8]) -> Option<String> {
    let num = |at: usize| Some(u32::from_le_bytes(raw.get(at..at + 4)?.try_into().ok()?) as usize);
    if !raw.starts_with(b"Cr24") || num(4)? != 3 {
        return None;
    }
    let head = raw.get(12..num(8)?.checked_add(12)?)?;
    let signed = fields(head)?.into_iter().find(|f| f.0 == 10000)?.1;
    let cid = fields(signed)?.into_iter().find(|f| f.0 == 1)?.1;
    (cid.len() == 16).then(|| cid.iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect())
}

/// Prepare an extension from a `.crx` file chosen by the user (not from the store). The id is taken from the
/// package header, then its key is matched and the package is unpacked.
pub fn open_file(dir: &Path, file: &Path) -> Result<(String, Info), String> {
    let bad = || tr("Paket ekstensinya rusak.").to_string();
    // The size is checked first so that a giant file is not loaded into memory.
    if std::fs::metadata(file).map_err(|e| e.to_string())?.len() > MAX as u64 {
        return Err(bad());
    }
    let raw = std::fs::read(file).map_err(|e| e.to_string())?;
    let id = header_id(&raw).ok_or_else(bad)?;
    let (key, zip) = split(&raw, &id).ok_or_else(bad)?;
    let info = unpack(dir, &id, key, zip, true)?;
    Ok((id, info))
}

/// Record of a developer extension's source folder. It lives outside the extension folder, so that the package
/// content cannot forge it.
fn origin(dir: &Path, id: &str) -> PathBuf {
    dir.join("ekstensi").join(format!("{id}.asal"))
}

/// The source folder, when this extension was loaded from a folder.
pub fn source(dir: &Path, id: &str) -> Option<PathBuf> {
    std::fs::read_to_string(origin(dir, id)).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

pub fn forget(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(origin(dir, id));
}

/// Copy an extension folder. Links are skipped, and its size is limited like an ordinary package.
fn copy(from: &Path, to: &Path, depth: u32, left: &mut u64) -> Result<(), String> {
    let e = |e: std::io::Error| e.to_string();
    let big = || tr("Folder ekstensinya terlalu besar.").to_string();
    if depth > 24 {
        return Err(big());
    }
    std::fs::create_dir_all(to).map_err(e)?;
    for f in std::fs::read_dir(from).map_err(e)? {
        let f = f.map_err(e)?;
        let (kind, name) = (f.file_type().map_err(e)?, f.file_name());
        if kind.is_symlink() || name == ".git" || depth == 0 && name == "_metadata" {
            continue;
        }
        if kind.is_dir() {
            copy(&f.path(), &to.join(name), depth + 1, left)?;
        } else {
            *left = left.checked_sub(f.metadata().map_err(e)?.len() + 1).ok_or_else(big)?;
            std::fs::write(to.join(name), std::fs::read(f.path()).map_err(e)?).map_err(e)?;
        }
    }
    Ok(())
}

/// Load an extension under development from a folder. Madify works with a copy, so the developer's files are never
/// changed. `have`: ids that are already installed.
pub fn open_folder(dir: &Path, from: &Path, have: &[String]) -> Result<(String, Info), String> {
    let m = json(&from.join("manifest.json")).ok_or_else(|| tr("Folder ini tidak berisi manifest.json yang bisa dibaca.").to_string())?;
    // Without a key of its own, the id is derived from the folder's location so that it is always the same.
    let key = m["key"].as_str().and_then(unb64).unwrap_or_else(|| sha256(from.to_string_lossy().to_lowercase().as_bytes()).to_vec());
    let id = id_of(&key);
    if have.contains(&id) {
        return Err(tr("Ekstensi ini sudah terpasang.").into());
    }
    let info = take(dir, &id, from, &key)?;
    std::fs::write(origin(dir, &id), from.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    Ok((id, info))
}

/// Copy the developer folder to `<id>.baru` again.
pub fn reload(dir: &Path, id: &str) -> Result<(), String> {
    let from = source(dir, id).ok_or_else(|| tr("Paket ekstensinya rusak.").to_string())?;
    let key = json(&folder(dir, id).join("manifest.json")).and_then(|m| unb64(m["key"].as_str()?)).ok_or_else(|| tr("Paket ekstensinya rusak.").to_string())?;
    take(dir, id, &from, &key).map(|_| ())
}

fn take(dir: &Path, id: &str, from: &Path, key: &[u8]) -> Result<Info, String> {
    // The data folder must not be copied into itself.
    let full = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    if full(dir).starts_with(full(from)) {
        return Err(tr("Folder ekstensinya terlalu besar.").into());
    }
    let new = fresh(dir, id)?;
    let out = copy(from, &new, 0, &mut (MAX as u64)).and_then(|_| settle(&new, key, true));
    if out.is_err() {
        let _ = std::fs::remove_dir_all(&new);
    }
    out
}

/// Tab API adapter for extensions. WebView2 does not inject scripts into extension pages, so `adapt` puts it into
/// the extension's own files.
const SHIM: &str = include_str!("../assets/ekstensi.js");
const WORKER: &str = "madify-latar.js";
const TAG: &str = "<script src=\"/madify-ekstensi.js\"></script>";

/// Write only when the content changed; true when it did.
fn put(file: &Path, text: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(file).is_ok_and(|b| b == text) {
        return Ok(false);
    }
    std::fs::write(file, text)?;
    Ok(true)
}

/// The page with the adapter as its first script. None when nothing needs changing.
fn tagged(html: &[u8]) -> Option<Vec<u8>> {
    let low = html.to_ascii_lowercase();
    let find = |w: &str, from: usize| low[from..].windows(w.len()).position(|x| x == w.as_bytes()).map(|n| n + from);
    let script = find("<script", 0)?;
    if find("/madify-ekstensi.js", 0).is_some() {
        return None;
    }
    let mut from = 0;
    let head = loop {
        let Some(at) = find("<head", from) else { break None };
        if low.get(at + 5).is_some_and(|c| *c == b'>' || c.is_ascii_whitespace()) {
            break find(">", at).map(|n| n + 1);
        }
        from = at + 5; // <header>
    };
    let at = head.filter(|h| *h <= script).unwrap_or(script);
    Some([&html[..at], TAG.as_bytes(), &html[at..]].concat())
}

fn pages(dir: &Path, depth: u8, changed: &mut bool) -> std::io::Result<()> {
    for f in std::fs::read_dir(dir)?.flatten() {
        let (p, kind) = (f.path(), f.file_type()?);
        if kind.is_dir() && depth < 12 {
            pages(&p, depth + 1, changed)?;
        } else if kind.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm")) {
            if let Some(new) = tagged(&std::fs::read(&p)?) {
                *changed |= put(&p, &new)?;
            }
        }
    }
    Ok(())
}

/// A slightly higher version: the web engine only re-reads a service worker when its version changes.
fn bump(v: &str) -> String {
    let mut n: Vec<u32> = v.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let full = n.len() >= 4;
    match n.last_mut() {
        Some(l) if full => *l = if *l < 65535 { *l + 1 } else { 0 },
        _ => n.push(1),
    }
    n.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(".")
}

/// Raise the version slightly, so that a web engine started later does not use the old service worker.
pub fn nudge(dir: &Path) {
    let file = dir.join("manifest.json");
    if let Some(mut m) = json(&file) {
        m["version"] = bump(m["version"].as_str().unwrap_or("0")).into();
        let _ = std::fs::write(file, m.to_string());
    }
}

/// Install Madify's adapter in the extension folder. Safe to run repeatedly.
/// `known`: the web engine has loaded this extension before.
pub fn adapt(dir: &Path, known: bool) -> std::io::Result<()> {
    let file = dir.join("manifest.json");
    let Some(mut m) = json(&file) else { return Ok(()) };
    let mut changed = put(&dir.join("madify-ekstensi.js"), SHIM.as_bytes())?;
    changed |= put(&dir.join("madify-klik.html"), format!("<!doctype html><title>Madify</title>{TAG}").as_bytes())?;
    if m["permissions"].as_array().is_some_and(|l| l.iter().any(|x| x == "userScripts")) {
        changed |= put(&dir.join("madify-skrip.js"), include_bytes!("../assets/skrip.js"))?;
        changed |= put(&dir.join("madify-kode.js"), include_bytes!("../assets/kode.js"))?;
    }
    pages(dir, 0, &mut changed)?;
    let own = page(&m["background"]["service_worker"]);
    let (base, name) = own.rsplit_once('/').map_or(("", own.as_str()), |(b, n)| (b, n));
    if !own.is_empty() && name != WORKER {
        // The wrapper goes in the same folder, so that relative addresses in the extension's code do not change.
        let url = Value::from(format!("./{}", name.replace('%', "%25").replace('#', "%23").replace('?', "%3F")));
        let code = if m["background"]["type"] == "module" {
            format!("import \"/madify-ekstensi.js\";\nimport {url};\n")
        } else {
            format!("importScripts(\"/madify-ekstensi.js\", {url});\n")
        };
        put(&dir.join(base).join(WORKER), code.as_bytes())?;
        m["background"]["service_worker"] = if base.is_empty() { WORKER.into() } else { format!("{base}/{WORKER}").into() };
        changed = true;
    }
    if changed {
        if known {
            m["version"] = bump(m["version"].as_str().unwrap_or("0")).into();
        }
        put(&file, m.to_string().as_bytes())?;
    }
    Ok(())
}

/// The `activeTab` permission only takes effect after a click on the browser's native button, which WebView2 does
/// not have. It is replaced by ordinary site access, which is also shown in the question before installing. Site
/// access that is only requested at run time (`optional_host_permissions`) is moved here too, because WebView2 has
/// no dialog for granting it later.
fn widen(m: &mut Value) {
    let later: Vec<Value> = m["optional_host_permissions"].as_array().cloned().unwrap_or_default();
    if !later.is_empty() {
        if !m["host_permissions"].is_array() {
            m["host_permissions"] = serde_json::json!([]);
        }
        if let Some(l) = m["host_permissions"].as_array_mut() {
            for h in later {
                if !l.contains(&h) {
                    l.push(h);
                }
            }
        }
    }
    let has = |m: &Value, k: &str, w: &str| m[k].as_array().is_some_and(|l| l.iter().any(|x| x == w));
    if has(m, "permissions", "activeTab") && has(m, "permissions", "scripting") && !has(m, "host_permissions", "<all_urls>") {
        match m["host_permissions"].as_array_mut() {
            Some(l) => l.push("<all_urls>".into()),
            None => m["host_permissions"] = serde_json::json!(["<all_urls>"]),
        }
    }
}

/// The additional site access was already approved when this extension was installed.
fn agreed(m: &Value) -> bool {
    let list = |k: &str| m[k].as_array().cloned().unwrap_or_default();
    let (later, now) = (list("optional_host_permissions"), list("host_permissions"));
    !later.is_empty() && later.iter().all(|h| now.contains(h))
}

/// Permission `w` is already covered by the permissions held now.
fn covered(have: &[String], w: &String) -> bool {
    have.contains(w) || w.contains("://") && have.iter().any(|h| h == "<all_urls>")
}

/// Download an extension and prepare it in `<id>.baru`. It is not installed in the engine yet. The download comes
/// over HTTPS from Google, and the key in the package must match `id`.
pub fn fetch(dir: &Path, id: &str, wide: bool) -> Result<Info, String> {
    let bad = || tr("Paket ekstensinya rusak.").to_string();
    if !valid(id) {
        return Err(bad());
    }
    let raw = http_max("GET", &address(id, "%26installsource%3Dondemand", "redirect"), "", &[], MAX).map_err(|e| match e.as_str() {
        "HTTP 204" | "HTTP 404" => tr("Chrome Web Store tidak menyediakan ekstensi ini untuk Madify.").into(),
        _ => e,
    })?;
    let (key, zip) = split(&raw, id).ok_or_else(bad)?;
    unpack(dir, id, key, zip, wide)
}

/// An empty `<id>.baru` folder.
fn fresh(dir: &Path, id: &str) -> Result<PathBuf, String> {
    let e = |e: std::io::Error| e.to_string();
    let new = dir.join("ekstensi").join(format!("{id}.baru"));
    if new.exists() {
        std::fs::remove_dir_all(&new).map_err(e)?;
    }
    std::fs::create_dir_all(&new).map_err(e)?;
    Ok(new)
}

/// Adapt the content of a freshly written folder, then read its manifest.
fn settle(new: &Path, key: &[u8], wide: bool) -> Result<Info, String> {
    let e = |e: std::io::Error| e.to_string();
    read(new)?;
    // With its original key, the extension id is the same as in Chrome.
    let file = new.join("manifest.json");
    let mut m = json(&file).unwrap_or_default();
    m["key"] = b64(key).into();
    if let Some(o) = m.as_object_mut() {
        o.remove("update_url");
    }
    if wide {
        widen(&mut m);
    }
    std::fs::write(&file, m.to_string()).map_err(e)?;
    adapt(new, false).map_err(e)?;
    read(new)
}

fn unpack(dir: &Path, id: &str, key: &[u8], zip: &[u8], wide: bool) -> Result<Info, String> {
    let e = |e: std::io::Error| e.to_string();
    let new = fresh(dir, id)?;
    let out = (|| {
        let file = new.join("paket.zip");
        std::fs::write(&file, zip).map_err(e)?;
        // The tar built into Windows reads ZIP and refuses file names that leave the destination folder.
        let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("System32\\tar.exe");
        let run = std::process::Command::new(tar).arg("-xf").arg(&file).arg("-C").arg(&new).creation_flags(0x0800_0000).output().map_err(e)?;
        std::fs::remove_file(&file).map_err(e)?;
        if !run.status.success() {
            return Err(tr("Paket ekstensinya rusak.").to_string());
        }
        // The engine does not accept the store's signature folder in extensions loaded from a folder.
        let _ = std::fs::remove_dir_all(new.join("_metadata"));
        settle(&new, key, wide)
    })();
    if out.is_err() {
        let _ = std::fs::remove_dir_all(&new);
    } else {
        forget(dir, id); // from a package, no longer from a developer folder
    }
    out
}

/// Install a prepared folder. The old folder is only deleted once its replacement is in place.
pub fn swap(dir: &Path, id: &str) -> std::io::Result<()> {
    let base = dir.join("ekstensi");
    let (now, new, old) = (base.join(id), base.join(format!("{id}.baru")), base.join(format!("{id}.lama")));
    if new.join("manifest.json").is_file() {
        if now.exists() {
            if old.exists() {
                std::fs::remove_dir_all(&old)?;
            }
            std::fs::rename(&now, &old)?;
        }
        if let Err(e) = std::fs::rename(&new, &now) {
            let _ = std::fs::rename(&old, &now);
            return Err(e);
        }
    }
    let _ = std::fs::remove_dir_all(old);
    Ok(())
}

pub fn discard(dir: &Path, id: &str) {
    let _ = std::fs::remove_dir_all(dir.join("ekstensi").join(format!("{id}.baru")));
}

fn offered(xml: &str) -> Option<&str> {
    let t = &xml[xml.find("<updatecheck")?..];
    let t = &t[..t.find('>')?];
    let v = t.split(" version=\"").nth(1)?.split('"').next()?;
    (t.contains("status=\"ok\"") && !v.is_empty()).then_some(v)
}

/// Prepare a new version of an extension, used the next time Madify opens. Versions that ask for additional
/// permissions are not installed silently.
pub fn refresh(dir: &Path, id: &str, now: &Info) {
    let ask = address(id, &format!("%26v%3D{}", now.version), "updatecheck");
    let Ok(raw) = http_max("GET", &ask, "", &[], 1_000_000) else { return };
    let xml = String::from_utf8_lossy(&raw);
    if offered(&xml).is_none_or(|v| v == now.version) {
        return;
    }
    // Extensions from old Madify versions have not been approved for the access that replaces `activeTab`.
    let wide = now.wants.iter().any(|w| w == "<all_urls>") || json(&folder(dir, id).join("manifest.json")).is_some_and(|m| agreed(&m));
    if fetch(dir, id, wide).is_ok_and(|i| i.wants.iter().any(|w| !covered(&now.wants, w))) {
        discard(dir, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alamat_toko() {
        let id = "ddkjiahejlhfcafbddmgiahcphecmpfh";
        assert_eq!(store_id(&format!("https://chromewebstore.google.com/detail/ublock-origin-lite/{id}?hl=en")), Some(id));
        assert_eq!(store_id(&format!("https://chromewebstore.google.com/detail/{id}")), Some(id));
        assert_eq!(store_id(&format!("https://chromewebstore.google.com/u/0/detail/ublock-origin-lite/{id}")), Some(id));
        assert_eq!(store_id(&format!("https://chrome.google.com/webstore/detail/ublock-origin-lite/{id}")), Some(id));
        assert_eq!(store_id("https://chromewebstore.google.com/category/extensions"), None);
        assert_eq!(store_id(&format!("https://palsu.com/detail/x/{id}")), None);
    }

    #[test]
    fn paket_crx() {
        let key = b"kunci-publik";
        let id: String = sha256(key)[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect();
        let mut proof = vec![0x0a, key.len() as u8];
        proof.extend(key);
        let mut head = vec![0x12, proof.len() as u8];
        head.extend(&proof);
        let mut raw = b"Cr24\x03\0\0\0".to_vec();
        raw.extend((head.len() as u32).to_le_bytes());
        raw.extend(&head);
        raw.extend(b"PK isi");
        assert_eq!(split(&raw, &id), Some((&key[..], &b"PK isi"[..])));
        assert_eq!(split(&raw, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), None);
        for n in 0..raw.len() - 6 {
            assert_eq!(split(&raw[..n], &id), None);
        }
        assert_eq!((b64(b"abcd"), b64(b"abc")), ("YWJjZA==".into(), "YWJj".into()));
    }

    #[test]
    fn dari_folder() {
        for t in [&b"a"[..], b"ab", b"abc", b"\xff\x00\xfe\x3f"] {
            assert_eq!(unb64(&b64(t)).as_deref(), Some(t));
        }
        assert_eq!((unb64("a*b"), unb64("")), (None, None));
        let base = std::env::temp_dir().join(format!("madify-folder-{}", std::process::id()));
        let (from, dir) = (base.join("kode"), base.join("data"));
        std::fs::create_dir_all(from.join(".git")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(open_folder(&dir, &from, &[]).is_err());
        let raw = r#"{"manifest_version":3,"name":"Uji","version":"1.0","update_url":"https://a"}"#;
        std::fs::write(from.join("manifest.json"), raw).unwrap();
        let (id, info) = open_folder(&dir, &from, &[]).unwrap();
        assert!(valid(&id) && info.name == "Uji");
        assert_eq!(source(&dir, &id), Some(from.clone()));
        assert_eq!(std::fs::read_to_string(from.join("manifest.json")).unwrap(), raw); // the original is untouched
        assert!(!dir.join("ekstensi").join(format!("{id}.baru/.git")).exists());
        assert!(open_folder(&dir, &from, std::slice::from_ref(&id)).is_err());
        swap(&dir, &id).unwrap();
        std::fs::write(from.join("manifest.json"), raw.replace("Uji", "Baru")).unwrap();
        reload(&dir, &id).unwrap();
        swap(&dir, &id).unwrap();
        assert_eq!(read(&folder(&dir, &id)).unwrap().name, "Baru");
        assert!(open_folder(&dir, &base, &[]).is_err() && reload(&dir, "tidakada").is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn izin_dan_versi() {
        let w = |v: &[&str]| access(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).len();
        assert_eq!((w(&["storage"]), w(&["<all_urls>", "*://*/*", "tabs"]), w(&["https://a.com/*"])), (0, 2, 1));
        assert_eq!(offered("<app><updatecheck codebase=\"x\" version=\"1.2\" status=\"ok\"/></app>"), Some("1.2"));
        assert_eq!(offered("<app><updatecheck status=\"noupdate\"/></app>"), None);
        assert_eq!(page(&"../x.html".into()), "");
    }

    #[test]
    fn penyesuai() {
        let dir = std::env::temp_dir().join(format!("madify-adapt-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("js")).unwrap();
        let manifest = |s: &str| std::fs::write(dir.join("manifest.json"), s).unwrap();
        manifest(r#"{"manifest_version":3,"version":"1.2","action":{},"background":{"service_worker":"js/a.js"},"permissions":["tabCapture"]}"#);
        std::fs::write(dir.join("js/p.html"), "<!DOCTYPE html><html><HEAD lang=x><script src=a></script>").unwrap();
        adapt(&dir, false).unwrap();
        adapt(&dir, true).unwrap(); // nothing changes the second time, not even the version
        assert_eq!(json(&dir.join("manifest.json")).unwrap()["version"], "1.2");
        assert_eq!(std::fs::read_to_string(dir.join("js/p.html")).unwrap(), format!("<!DOCTYPE html><html><HEAD lang=x>{TAG}<script src=a></script>"));
        assert_eq!(json(&dir.join("manifest.json")).unwrap()["background"]["service_worker"], "js/madify-latar.js");
        assert_eq!(std::fs::read_to_string(dir.join("js/madify-latar.js")).unwrap(), "importScripts(\"/madify-ekstensi.js\", \"./a.js\");\n");
        let i = read(&dir).unwrap();
        assert!(i.click && i.captures());
        manifest(r#"{"manifest_version":3,"background":{"service_worker":"b.js","type":"module"}}"#);
        adapt(&dir, true).unwrap();
        assert_eq!(json(&dir.join("manifest.json")).unwrap()["version"], "0.1");
        assert_eq!(std::fs::read_to_string(dir.join("madify-latar.js")).unwrap(), "import \"/madify-ekstensi.js\";\nimport \"./b.js\";\n");
        assert!(!read(&dir).unwrap().click);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((bump("1.2").as_str(), bump("1.2.3.4").as_str()), ("1.2.1", "1.2.3.5"));
        assert_eq!(tagged(b"<header></header><script>1</script>").unwrap(), format!("<header></header>{TAG}<script>1</script>").into_bytes());
        assert!(tagged(b"<p>tanpa skrip").is_none());

        let mut m = serde_json::json!({"permissions": ["activeTab", "scripting"]});
        widen(&mut m);
        widen(&mut m);
        assert_eq!(m["host_permissions"], serde_json::json!(["<all_urls>"]));
        let mut m = serde_json::json!({"permissions": ["activeTab"]});
        widen(&mut m);
        assert!(m.get("host_permissions").is_none_or(|v| v.is_null()));
        let mut m = serde_json::json!({"host_permissions": ["https://a.com/*"], "optional_host_permissions": ["https://a.com/*", "<all_urls>"]});
        assert!(!agreed(&m));
        widen(&mut m);
        widen(&mut m);
        assert_eq!(m["host_permissions"], serde_json::json!(["https://a.com/*", "<all_urls>"]));
        assert!(agreed(&m) && !agreed(&serde_json::json!({})));
        let have = ["<all_urls>".to_string()];
        assert!(covered(&have, &"file:///*".into()) && !covered(&have, &"cookies".into()) && !covered(&[], &"https://a.com/*".into()));
    }

    #[test]
    fn unduhan_crx() {
        let id = "ddkjiahejlhfcafbddmgiahcphecmpfh";
        // File name <id>_<version>.crx from the download panel (address already removed).
        assert_eq!(
            download_id("permanently-removed.invalid", &format!("C:\\Users\\a\\Downloads\\{id}_62114.crx")),
            Some(id.to_string())
        );
        // Uppercase file name from the blob redirect.
        assert_eq!(download_id("", &format!("{}_2026.crx", id.to_uppercase())), Some(id.to_string()));
        // Directly from the CRX service address.
        assert_eq!(
            download_id(&format!("https://clients2.google.com/service/update2/crx?x=id%3D{id}%26uc"), "berkas"),
            Some(id.to_string())
        );
        // Ordinary downloads are left alone.
        assert_eq!(download_id("https://contoh.com/a.zip", "a.zip"), None);
        assert_eq!(download_id("https://contoh.com/report.pdf", "report.pdf"), None);
    }

    #[test]
    fn id_dari_berkas() {
        let cid: Vec<u8> = (0u8..16).collect();
        let mut signed = vec![0x0a, 16u8]; // SignedData: field 1 (crx_id), length 16
        signed.extend(&cid);
        let mut head = vec![0x82u8, 0xf1, 0x04]; // tag field 10000, wire type 2
        head.push(signed.len() as u8);
        head.extend(&signed);
        let mut raw = b"Cr24\x03\0\0\0".to_vec();
        raw.extend((head.len() as u32).to_le_bytes());
        raw.extend(&head);
        raw.extend(b"PK isi");
        let want: String = cid.iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect();
        assert_eq!(header_id(&raw), Some(want));
        assert_eq!(header_id(b"bukan crx sama sekali"), None);
    }
}
