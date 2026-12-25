//! Finds video and audio on a page and downloads it: plain files and HLS playlists.
//! Nothing is requested from a site until the user opens the media menu. DRM is never touched, and
//! YouTube is left out on purpose: its terms do not allow downloads (see `refused`).
//! Based on work by PhamTriHien.
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

pub const RUN: u8 = 0;
pub const PAUSED: u8 = 1;
pub const DONE: u8 = 2;
pub const STOPPED: u8 = 3;

const MAX_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;
const MAX_ITEMS: usize = 24;

const FAILED: &str = "Unduhan media gagal";
const CANCELED: &str = "Dibatalkan";
const LOST: &str = "Koneksi terputus";
const REFUSED: &str = "Server menolak unduhan ini";
const LOCKED: &str = "Media ini terenkripsi atau dilindungi DRM";
const LIVE: &str = "Siaran langsung belum bisa diunduh";
const SEPARATE: &str = "Suara dan gambarnya terpisah dan belum bisa digabung";

type Fallible<T> = Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Video,
    Audio,
    Hls,
}

#[derive(Clone, Debug)]
pub struct MediaItem {
    pub url: String,
    /// Identifies the same media across requests that differ only in their range.
    pub canonical: String,
    pub kind: Kind,
    pub ext: String,
    pub title: String,
    pub quality: String,
    pub size: i64,
    pub duration: f64,
    pub referer: String,
    pub origin: String,
    pub ua: String,
    pub playing: bool,
    /// The playlist has been read, or there is nothing to read.
    pub probed: bool,
    pub audio_url: Option<String>,
}

impl MediaItem {
    pub fn display_label(&self) -> String {
        let mut meta = Vec::new();
        if !self.quality.is_empty() {
            meta.push(self.quality.clone());
        }
        if self.size > 0 {
            meta.push(crate::app::dl::size(self.size as f64));
        } else if self.duration > 0.0 {
            meta.push(fmt_dur(self.duration));
        }
        let name = if self.title.is_empty() {
            url_title(&self.url)
        } else {
            self.title.clone()
        };
        if meta.is_empty() {
            name
        } else {
            format!("{}  ·  {name}", meta.join(" · "))
        }
    }

    pub fn badge(&self) -> &'static str {
        if self.kind == Kind::Hls {
            return "HLS";
        }
        match self.ext.as_str() {
            "mp4" => "MP4",
            "webm" => "WEBM",
            "mkv" => "MKV",
            "mov" => "MOV",
            "m4v" => "M4V",
            "mp3" => "MP3",
            "m4a" => "M4A",
            "aac" => "AAC",
            "ogg" => "OGG",
            "flac" => "FLAC",
            "wav" => "WAV",
            "ts" => "TS",
            _ => "MEDIA",
        }
    }
}

/// A download in progress, shared with the thread that does the work.
pub struct Job {
    pub got: AtomicI64,
    pub total: AtomicI64,
    pub state: AtomicU8,
    pub paused: AtomicBool,
    pub canceled: AtomicBool,
    pub host: String,
    path: Mutex<PathBuf>,
    /// Unfinished files, removed when the download ends for any reason.
    parts: Mutex<Vec<PathBuf>>,
    why: Mutex<&'static str>,
}

impl Job {
    pub fn why(&self) -> &'static str {
        self.why.lock().map_or(LOST, |w| *w)
    }
    pub fn path(&self) -> PathBuf {
        self.path.lock().map(|p| p.clone()).unwrap_or_default()
    }
    pub fn cancel(&self) {
        self.canceled.store(true, Relaxed);
        self.paused.store(false, Relaxed);
    }
    /// Waits while paused. Fails once the download has been canceled.
    fn go_on(&self) -> Fallible<()> {
        if self.paused.load(Relaxed) {
            self.state.store(PAUSED, Relaxed);
            while self.paused.load(Relaxed) && !self.canceled.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(120));
            }
            self.state.store(RUN, Relaxed);
        }
        if self.canceled.load(Relaxed) { Err(CANCELED) } else { Ok(()) }
    }
    /// Another temporary file next to the first one.
    fn part(&self, tag: &str) -> Fallible<PathBuf> {
        let mut parts = self.parts.lock().map_err(|_| FAILED)?;
        let p = PathBuf::from(format!("{}.{tag}", parts.first().ok_or(FAILED)?.display()));
        parts.push(p.clone());
        Ok(p)
    }
    fn clean(&self) {
        if let Ok(parts) = self.parts.lock() {
            for p in parts.iter() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Downloads whose threads are still working.
static RUNNING: Mutex<Vec<Arc<Job>>> = Mutex::new(Vec::new());

/// Madify is closing: stop every download and remove the unfinished files.
pub fn abandon_all() {
    let jobs = RUNNING.lock().map(|r| r.clone()).unwrap_or_default();
    jobs.iter().for_each(|j| j.cancel());
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end && RUNNING.lock().is_ok_and(|r| !r.is_empty()) {
        std::thread::sleep(Duration::from_millis(20));
    }
    jobs.iter().filter(|j| j.state.load(Relaxed) != DONE).for_each(|j| j.clean());
}

/// A `<video>` or `<audio>` element on the page.
#[derive(Clone, Debug)]
pub struct DomMedia {
    pub src: String,
    pub kind: Kind,
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub playing: bool,
    pub title: String,
}

/// One piece of a playlist, and the bytes it occupies when several share one file.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub url: String,
    pub range: Option<(i64, i64)>,
}

#[derive(Debug, Default)]
pub struct HlsMedia {
    /// In playback order, initialization segments included.
    pub segments: Vec<Segment>,
    /// Fragmented MP4 instead of MPEG-TS.
    pub mp4: bool,
    pub duration: f64,
    pub encrypted: bool,
    pub live: bool,
}

#[derive(Debug)]
pub struct Variant {
    pub url: String,
    pub quality: String,
    pub bandwidth: u64,
    /// Separate audio playlist, when the video has none of its own.
    pub audio: Option<String>,
}

fn fmt_dur(secs: f64) -> String {
    let t = secs.round().max(0.0) as u64;
    let (h, m, s) = (t / 3600, (t % 3600) / 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn split_url_parts(url: &str) -> (&str, &str) {
    let no_frag = url.split('#').next().unwrap_or(url);
    match no_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (no_frag, ""),
    }
}

fn url_ext(url: &str) -> String {
    let (path, _) = split_url_parts(url);
    let seg = path.rsplit('/').next().unwrap_or("");
    match seg.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => String::new(),
    }
}

fn url_title(url: &str) -> String {
    let (path, _) = split_url_parts(url);
    let seg = path.rsplit('/').next().unwrap_or("").trim();
    let stem = seg.rsplit_once('.').map_or(seg, |(s, _)| s);
    let decoded = percent_decode(stem);
    let clean = decoded.trim();
    if clean.is_empty() || clean == "videoplayback" || clean.len() < 2 {
        crate::store::host_of(url).to_string()
    } else {
        clean.chars().take(72).collect()
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_host(url: &str) -> String {
    crate::store::host_of(url).to_ascii_lowercase()
}

/// YouTube's terms of service do not allow downloads, so Madify offers none there, nor for its videos embedded in
/// other sites.
pub fn refused(url: &str) -> bool {
    let host = extract_host(url);
    ["youtube.com", "youtube-nocookie.com", "youtu.be", "googlevideo.com"]
        .iter()
        .any(|d| host.strip_suffix(d).is_some_and(|sub| sub.is_empty() || sub.ends_with('.')))
}

fn without_fragment(url: &str) -> String {
    url.split('#').next().unwrap_or(url).into()
}

fn ext_for_mime(mime: &str, fallback_ext: &str, kind: Kind) -> String {
    let m = mime.to_ascii_lowercase();
    if kind == Kind::Hls {
        return "ts".into();
    }
    let from_mime = if m.contains("webm") {
        "webm"
    } else if m.contains("mp4") || m.contains("m4v") {
        if kind == Kind::Audio { "m4a" } else { "mp4" }
    } else if m.contains("quicktime") {
        "mov"
    } else if m.contains("matroska") {
        "mkv"
    } else if m.contains("mpeg") && kind == Kind::Audio {
        "mp3"
    } else if m.contains("aac") {
        "aac"
    } else if m.contains("ogg") {
        "ogg"
    } else if m.contains("flac") {
        "flac"
    } else if m.contains("wav") {
        "wav"
    } else {
        ""
    };
    if !from_mime.is_empty() {
        return from_mime.into();
    }
    match fallback_ext {
        "mp4" | "webm" | "mkv" | "mov" | "m4v" | "mp3" | "m4a" | "aac" | "ogg" | "flac" | "wav" => {
            fallback_ext.into()
        }
        _ if kind == Kind::Audio => "m4a".into(),
        _ => "mp4".into(),
    }
}

/// Turns a request the page makes into a media item. `media` when it comes from a `<video>` or `<audio>`;
/// otherwise only playlists count, because scripts fetch streams in pieces that are useless one by one.
pub fn classify_request(url: &str, media: bool, referer: &str, origin: &str, ua: &str) -> Option<MediaItem> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let path_ext = url_ext(url);
    if refused(url) || refused(referer) {
        return None;
    }
    let kind = match path_ext.as_str() {
        "m3u8" => Kind::Hls,
        _ if !media => return None,
        "vtt" | "srt" => return None,
        "mp3" | "m4a" | "aac" | "ogg" | "flac" | "wav" => Kind::Audio,
        _ => Kind::Video,
    };
    let url = without_fragment(url);
    Some(MediaItem {
        ext: ext_for_mime("", &path_ext, kind),
        title: url_title(&url),
        canonical: url.clone(),
        url,
        kind,
        quality: String::new(),
        size: 0,
        duration: 0.0,
        referer: referer.into(),
        origin: origin.into(),
        ua: ua.into(),
        playing: false,
        probed: false,
        audio_url: None,
    })
}

fn resolution_label(w: u32, h: u32) -> String {
    let dim = if w > 0 && h > 0 { w.min(h) } else { h };
    if dim > 0 { format!("{dim}p") } else { String::new() }
}

fn clean_page_title(t: &str) -> String {
    let mut s = t.trim();
    for suffix in [" | TikTok", " - TikTok", " — TikTok"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            if !stripped.trim().is_empty() {
                s = stripped.trim();
                break;
            }
        }
    }
    s.chars().take(72).collect()
}

fn is_generic_title(title: &str, url: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t == "Video" || t == "Audio" || t == crate::store::host_of(url)
}

fn quality_rank(q: &str) -> (u32, u32) {
    if let Some((res, fps)) = q.split_once('p') {
        let h = res.parse::<u32>().unwrap_or(0);
        let f = if fps.is_empty() { 30 } else { fps.parse::<u32>().unwrap_or(30) };
        (h, f)
    } else if let Some(k) = q.strip_suffix('k').or_else(|| q.strip_suffix('K')) {
        (k.parse::<u32>().unwrap_or(0), 0)
    } else {
        (0, 0)
    }
}

fn sort_items(list: &mut Vec<MediaItem>) {
    list.sort_by(|a, b| {
        b.playing
            .cmp(&a.playing)
            .then_with(|| {
                let ka = match a.kind { Kind::Video => 0, Kind::Hls => 1, Kind::Audio => 2 };
                let kb = match b.kind { Kind::Video => 0, Kind::Hls => 1, Kind::Audio => 2 };
                ka.cmp(&kb)
            })
            .then_with(|| quality_rank(&b.quality).cmp(&quality_rank(&a.quality)))
            .then_with(|| b.size.cmp(&a.size))
    });
    if list.len() > MAX_ITEMS {
        list.truncate(MAX_ITEMS);
    }
}

/// Adds an item, or fills the gaps of the one already listed.
pub fn merge_item(list: &mut Vec<MediaItem>, item: MediaItem) {
    if let Some(existing) = list.iter_mut().find(|m| m.canonical == item.canonical) {
        if item.size > existing.size {
            existing.size = item.size;
        }
        if existing.quality.is_empty() && !item.quality.is_empty() {
            existing.quality = item.quality;
        }
        if item.duration > existing.duration {
            existing.duration = item.duration;
        }
        if is_generic_title(&existing.title, &existing.url) && !is_generic_title(&item.title, &item.url) {
            existing.title = item.title;
        }
        if existing.referer.is_empty() && !item.referer.is_empty() {
            existing.referer = item.referer;
        }
        if existing.origin.is_empty() && !item.origin.is_empty() {
            existing.origin = item.origin;
        }
        if existing.ua.is_empty() && !item.ua.is_empty() {
            existing.ua = item.ua;
        }
        existing.playing |= item.playing;
        existing.probed |= item.probed;
        if existing.audio_url.is_none() && item.audio_url.is_some() {
            existing.audio_url = item.audio_url;
        }
        sort_items(list);
        return;
    }
    list.push(item);
    sort_items(list);
}

/// Lists the page's media elements. Runs only when the media menu is opened.
pub const PAGE_JS: &str = r#"(()=>{try{
const caption=el=>{
  const own=(el.getAttribute('aria-label')||el.title||'').trim();
  if(own.length>=4)return own;
  const card=el.closest('[data-e2e="recommend-list-item-container"],[data-e2e="explore-item"],article,figure');
  const node=card&&card.querySelector('[data-e2e="video-desc"],[data-e2e="browse-video-desc"],[data-e2e="explore-card-desc"],figcaption,h1,h2');
  return (node&&node.textContent||'').replace(/\s+/g,' ').trim();
};
const items=[];
for(const el of document.querySelectorAll('video,audio')){
  if(items.length>=20)break;
  const base={kind:el.tagName==='AUDIO'?'audio':'video',w:el.videoWidth||0,h:el.videoHeight||0,d:Number.isFinite(el.duration)?el.duration:0,p:!el.paused&&!el.ended&&el.readyState>=2,t:caption(el).slice(0,72)};
  const src=el.currentSrc||el.src||(el.querySelector('source[src]')||{}).src||'';
  if(src||base.h||base.d)items.push({src:src.slice(0,8000),...base});
}
return {title:(document.title||'').slice(0,200),ua:navigator.userAgent,items};
}catch(e){return null}})()"#;

/// Reads the answer of `PAGE_JS`: page title, user agent, and elements. The page can forge all of it.
pub fn parse_page(v: &serde_json::Value) -> (String, String, Vec<DomMedia>) {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or("").trim().to_string();
    let items = v["items"].as_array().map_or(&[][..], |a| a).iter().take(MAX_ITEMS).map(|e| DomMedia {
        src: text(&e["src"]),
        kind: if e["kind"] == "audio" { Kind::Audio } else { Kind::Video },
        width: e["w"].as_u64().unwrap_or(0).min(100_000) as u32,
        height: e["h"].as_u64().unwrap_or(0).min(100_000) as u32,
        duration: json_f64(&e["d"]),
        playing: e["p"] == true,
        title: text(&e["t"]).chars().take(72).collect(),
    });
    (text(&v["title"]), text(&v["ua"]), items.collect())
}

/// Adds what the page knows (title, resolution, duration, playing) to what the network showed.
pub fn enrich_from_dom(list: &mut Vec<MediaItem>, page_title: &str, ua: &str, dom: &[DomMedia], page_url: &str) {
    let page = clean_page_title(page_title);
    for d in dom {
        let quality = if d.kind == Kind::Video { resolution_label(d.width, d.height) } else { String::new() };
        if !d.src.starts_with("http://") && !d.src.starts_with("https://") {
            // Played through a script (blob:). It can only be matched when a single playlist was seen.
            let mut hls = list.iter_mut().filter(|m| m.kind == Kind::Hls);
            if let (Some(m), None) = (hls.next(), hls.next()) {
                m.duration = m.duration.max(d.duration);
                m.playing |= d.playing;
            }
            continue;
        }
        if refused(&d.src) {
            continue;
        }
        let url = without_fragment(&d.src);
        let at = list.iter().position(|m| m.canonical == url).or_else(|| {
            let path = split_url_parts(&url).0;
            list.iter().position(|m| split_url_parts(&m.url).0 == path)
        });
        if let Some(m) = at.map(|i| &mut list[i]) {
            if m.quality.is_empty() && m.kind == Kind::Video {
                m.quality = quality;
            }
            if d.kind == Kind::Audio && m.kind == Kind::Video {
                m.kind = Kind::Audio;
                m.ext = ext_for_mime("", &url_ext(&m.url), Kind::Audio);
            }
            m.duration = m.duration.max(d.duration);
            m.playing |= d.playing;
            if !d.title.is_empty() && is_generic_title(&m.title, &m.url) {
                m.title = d.title.clone();
            }
            continue;
        }
        let ext = url_ext(&url);
        let kind = if ext == "m3u8" { Kind::Hls } else { d.kind };
        merge_item(list, MediaItem {
            ext: ext_for_mime("", &ext, kind),
            title: if d.title.is_empty() { url_title(&url) } else { d.title.clone() },
            canonical: url.clone(),
            url,
            kind,
            quality: if kind == Kind::Hls { String::new() } else { quality },
            size: 0,
            duration: d.duration,
            referer: page_url.into(),
            origin: String::new(),
            ua: ua.into(),
            playing: d.playing,
            probed: false,
            audio_url: None,
        });
    }
    for m in list.iter_mut() {
        if m.ua.is_empty() {
            m.ua = ua.into();
        }
        // Playlists are nearly always called "master" or "index", so the page title says more.
        if !page.is_empty() && (m.kind == Kind::Hls || is_generic_title(&m.title, &m.url)) {
            m.title = page.clone();
        }
    }
    sort_items(list);
}

/// Resolves a playlist or redirect address against the address it came from.
pub fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let Some((scheme, rest)) = base.split_once("://") else { return rel.to_string() };
    if rel.starts_with("//") {
        return format!("{scheme}:{rel}");
    }
    let (auth, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].split(['?', '#']).next().unwrap_or("/")),
        None => (rest.split(['?', '#']).next().unwrap_or(rest), "/"),
    };
    let joined = if rel.starts_with('/') {
        rel.to_string()
    } else {
        let dir = match path.rfind('/') {
            Some(idx) => &path[..=idx],
            None => "/",
        };
        format!("{dir}{rel}")
    };
    let (jpath, jquery) = split_url_parts(&joined);
    let mut stack = Vec::new();
    for seg in jpath.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    let norm = format!("/{}", stack.join("/"));
    if jquery.is_empty() {
        format!("{scheme}://{auth}{norm}")
    } else {
        format!("{scheme}://{auth}{norm}?{jquery}")
    }
}

/// Value of one attribute in a playlist tag. Commas inside quotes do not end it.
fn attr_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = line;
    while !rest.is_empty() {
        let (name, tail) = rest.split_once('=')?;
        let (value, next) = match tail.strip_prefix('"') {
            Some(q) => {
                let (v, n) = q.split_once('"')?;
                (v, n.strip_prefix(',').unwrap_or(n))
            }
            None => tail.split_once(',').unwrap_or((tail, "")),
        };
        if name.trim() == key {
            return Some(value.trim());
        }
        rest = next;
    }
    None
}

/// The qualities offered by a master playlist, best first.
pub fn parse_hls_master(base_url: &str, text: &str) -> Vec<Variant> {
    let mut out: Vec<Variant> = Vec::new();
    // Audio groups: name, playlist (None = the sound is inside the video), and whether it is the default.
    let mut groups: Vec<(&str, Option<String>, bool)> = Vec::new();
    for info in text.lines().filter_map(|l| l.trim().strip_prefix("#EXT-X-MEDIA:")) {
        if attr_value(info, "TYPE") == Some("AUDIO") {
            if let Some(id) = attr_value(info, "GROUP-ID") {
                groups.push((id, attr_value(info, "URI").map(|u| resolve_url(base_url, u)), attr_value(info, "DEFAULT") == Some("YES")));
            }
        }
    }
    let audio = |id: &str| {
        let of = || groups.iter().filter(|g| g.0 == id);
        of().find(|g| g.2).or_else(|| of().next()).and_then(|g| g.1.clone())
    };
    let mut pending = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(info);
        } else if !line.starts_with('#') {
            if let Some(info) = pending.take() {
                let size = attr_value(info, "RESOLUTION").and_then(|r| r.split_once('x'));
                let quality = size.map_or(String::new(), |(w, h)| resolution_label(w.parse().unwrap_or(0), h.parse().unwrap_or(0)));
                let url = resolve_url(base_url, line);
                let audio = attr_value(info, "AUDIO").and_then(audio).filter(|a| *a != url);
                out.push(Variant { url, quality, bandwidth: attr_value(info, "BANDWIDTH").and_then(|v| v.parse().ok()).unwrap_or(0), audio });
            }
        }
    }
    out.sort_by(|a, b| quality_rank(&b.quality).cmp(&quality_rank(&a.quality)).then(b.bandwidth.cmp(&a.bandwidth)));
    out
}

/// `length[@start]`; without a start, the range continues where the previous one ended.
fn byte_range(v: &str, next: i64) -> Option<(i64, i64)> {
    let (len, at) = v.split_once('@').map_or((v, None), |(l, a)| (l, Some(a)));
    let len: i64 = len.trim().parse().ok().filter(|l| *l > 0)?;
    let at = at.map_or(Some(next), |a| a.trim().parse().ok()).filter(|a| *a >= 0)?;
    Some((at, at.checked_add(len)?))
}

pub fn parse_hls_media(base_url: &str, text: &str) -> HlsMedia {
    let mut out = HlsMedia { live: true, ..Default::default() };
    let mut map: Option<Segment> = None;
    let mut range = None;
    let mut last = (String::new(), 0i64);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            out.duration += info.split(',').next().and_then(|n| n.trim().parse::<f64>().ok()).filter(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0);
        } else if let Some(info) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = attr_value(info, "URI") {
                let seg = Segment { url: resolve_url(base_url, uri), range: attr_value(info, "BYTERANGE").and_then(|r| byte_range(r, 0)) };
                if map.as_ref() != Some(&seg) {
                    out.segments.push(seg.clone());
                    map = Some(seg);
                }
                out.mp4 = true;
            }
        } else if let Some(info) = line.strip_prefix("#EXT-X-KEY:") {
            out.encrypted |= attr_value(info, "METHOD") != Some("NONE");
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = Some(v);
        } else if line == "#EXT-X-ENDLIST" {
            out.live = false;
        } else if !line.starts_with('#') {
            let url = resolve_url(base_url, line);
            let range = range.take().and_then(|v| byte_range(v, if last.0 == url { last.1 } else { 0 }));
            last = (url.clone(), range.map_or(0, |r| r.1));
            out.segments.push(Segment { url, range });
        }
    }
    out
}

fn sanitize_hdr(v: &str) -> String {
    v.chars().filter(|c| !c.is_control()).collect()
}

fn json_f64(v: &serde_json::Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0)
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

/// Scheme, host, and port: cookies belong to exactly one of these.
type Site = (bool, String, u16);

fn split_address(url: &str) -> Fallible<(Site, String)> {
    let (scheme, rest) = url.split_once("://").ok_or(REFUSED)?;
    let tls = scheme.eq_ignore_ascii_case("https");
    if !tls && !scheme.eq_ignore_ascii_case("http") {
        return Err(REFUSED);
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (auth, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| REFUSED)?),
        None => (auth, if tls { 443 } else { 80 }),
    };
    if host.is_empty() || host.contains('@') {
        return Err(REFUSED);
    }
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    Ok(((tls, host.to_ascii_lowercase(), port), path))
}

/// Everything needed to ask for the media the way the page did.
struct Source {
    ua: String,
    referer: String,
    origin: String,
    dest: &'static str,
    /// Sent only to the site it was read for, never to another host on the way.
    cookie: Option<(Site, String)>,
}

impl Source {
    fn new(item: &MediaItem, cookie: &str) -> Self {
        let site = split_address(&item.url).ok().map(|s| s.0);
        Self {
            ua: sanitize_hdr(&item.ua),
            referer: sanitize_hdr(&item.referer),
            origin: sanitize_hdr(&item.origin),
            dest: match item.kind { Kind::Video => "video", Kind::Audio => "audio", Kind::Hls => "empty" },
            cookie: site.filter(|_| !cookie.is_empty()).map(|s| (s, sanitize_hdr(cookie))),
        }
    }

    fn headers(&self, to: &Site, range: Option<(i64, Option<i64>)>) -> String {
        let mut h = String::from("Accept: */*\r\nAccept-Encoding: identity\r\n");
        let cors = self.dest == "empty" && !self.origin.is_empty();
        h += &format!("Sec-Fetch-Dest: {}\r\nSec-Fetch-Mode: {}\r\n", self.dest, if cors { "cors" } else { "no-cors" });
        // Like a browser: the full address stays on its own site, others only learn the origin.
        if let Ok((from, _)) = split_address(&self.referer) {
            if from == *to {
                h += &format!("Referer: {}\r\n", self.referer);
            } else if to.0 || !from.0 {
                let end = self.referer.find("://").map_or(0, |i| i + 3);
                let end = self.referer[end..].find(['/', '?']).map_or(self.referer.len(), |i| end + i);
                h += &format!("Referer: {}/\r\n", &self.referer[..end]);
            }
        }
        if cors {
            h += &format!("Origin: {}\r\n", self.origin);
        }
        if let Some((_, c)) = self.cookie.as_ref().filter(|c| c.0 == *to) {
            h += &format!("Cookie: {c}\r\n");
        }
        match range {
            Some((a, Some(b))) => h += &format!("Range: bytes={a}-{}\r\n", b - 1),
            Some((a, None)) => h += &format!("Range: bytes={a}-\r\n"),
            None => {}
        }
        h
    }
}

/// An open response. Closing order matters: request, connection, session.
struct Response {
    req: Handle,
    _conn: Handle,
    _session: Handle,
    code: u32,
}

impl Response {
    fn header(&self, what: u32) -> String {
        let mut size = 0u32;
        unsafe {
            // The first call only reports the length; signed addresses in `Location` can be long.
            let _ = WinHttpQueryHeaders(self.req.0, what, PCWSTR::null(), None, &mut size, std::ptr::null_mut());
            if size == 0 || size > 65_536 {
                return String::new();
            }
            let mut buf = vec![0u16; size as usize / 2 + 1];
            if WinHttpQueryHeaders(self.req.0, what, PCWSTR::null(), Some(buf.as_mut_ptr() as *mut _), &mut size, std::ptr::null_mut()).is_err() {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..(size as usize / 2).min(buf.len())]).trim_end_matches('\0').trim().into()
        }
    }
    /// Zero at the end of the body.
    fn read(&self, buf: &mut [u8]) -> Fallible<usize> {
        let mut got = 0u32;
        unsafe { WinHttpReadData(self.req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got) }.map_err(|_| LOST)?;
        Ok(got as usize)
    }
    fn all(&self, max: usize) -> Fallible<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16_384];
        loop {
            match self.read(&mut buf)? {
                0 => return Ok(out),
                n if out.len() + n > max => return Err(FAILED),
                n => out.extend_from_slice(&buf[..n]),
            }
        }
    }
}

fn send(site: &Site, path: &str, ua: &str, headers: &str) -> Fallible<Response> {
    let lost = |_| LOST;
    unsafe {
        let agent = if ua.is_empty() { "Mozilla/5.0" } else { ua };
        let session = Handle(WinHttpOpen(&HSTRING::from(agent), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
        if session.0.is_null() {
            return Err(LOST);
        }
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 20_000);
        let conn = Handle(WinHttpConnect(session.0, &HSTRING::from(site.1.as_str()), site.2, 0));
        if conn.0.is_null() {
            return Err(LOST);
        }
        let flags = if site.0 { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = Handle(WinHttpOpenRequest(conn.0, w!("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), flags));
        if req.0.is_null() {
            return Err(LOST);
        }
        // Redirects are followed by `open`, which decides who gets the cookie. Windows sign-in is never offered.
        let off = (WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION).to_ne_bytes();
        WinHttpSetOption(Some(req.0 as *const c_void), WINHTTP_OPTION_DISABLE_FEATURE, Some(&off)).map_err(lost)?;
        let h: Vec<u16> = headers.encode_utf16().collect();
        WinHttpSendRequest(req.0, (!h.is_empty()).then_some(&h[..]), None, 0, 0, 0).map_err(lost)?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(lost)?;
        let (mut code, mut n) = (0u32, 4u32);
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut code as *mut _ as *mut _), &mut n, std::ptr::null_mut()).map_err(lost)?;
        Ok(Response { req, _conn: conn, _session: session, code })
    }
}

/// Requests an address and follows its redirects, building fresh headers for every host.
fn open(src: &Source, url: &str, range: Option<(i64, Option<i64>)>) -> Fallible<Response> {
    let mut url = url.to_string();
    for _ in 0..8 {
        if refused(&url) {
            return Err(REFUSED);
        }
        let (site, path) = split_address(&url)?;
        let r = send(&site, &path, &src.ua, &src.headers(&site, range))?;
        if !matches!(r.code, 301 | 302 | 303 | 307 | 308) {
            return Ok(r);
        }
        let next = resolve_url(&url, &r.header(WINHTTP_QUERY_LOCATION));
        if site.0 && !next.to_ascii_lowercase().starts_with("https://") {
            return Err(REFUSED);
        }
        url = next;
    }
    Err(REFUSED)
}

fn disk(e: std::io::Error) -> &'static str {
    // ERROR_HANDLE_DISK_FULL and ERROR_DISK_FULL.
    if matches!(e.raw_os_error(), Some(39 | 112)) { "Ruang disk tidak cukup" } else { "Berkas gagal ditulis" }
}

/// Downloads one address to the end of `file`, continuing after a pause or a dropped connection.
/// `whole` is given when this is the entire download: it sets the job's size and receives the content type.
fn fetch(src: &Source, url: &str, range: Option<(i64, i64)>, file: &mut File, job: &Job, whole: Option<&mut String>) -> Fallible<()> {
    let base = file.stream_position().map_err(disk)?;
    let start = range.map_or(0, |r| r.0);
    let mut total = range.map(|r| r.1 - r.0);
    let (mut done, mut fails) = (0i64, 0u32);
    // Some servers only answer requests that carry a range.
    let mut always = false;
    let mut whole = whole;
    let mut buf = vec![0u8; 65_536];
    let restart = |file: &mut File, done: &mut i64| {
        job.got.fetch_sub(*done, Relaxed);
        *done = 0;
        file.set_len(base).and_then(|_| file.seek(SeekFrom::Start(base))).map(|_| ()).map_err(disk)
    };
    loop {
        job.go_on()?;
        let ask = (range.is_some() || done > 0 || always).then_some((start + done, range.map(|r| r.1)));
        let before = done;
        let end = (|| {
            let r = open(src, url, ask)?;
            match r.code {
                206 => {
                    let cr = r.header(WINHTTP_QUERY_CONTENT_RANGE);
                    let (at, size) = cr.trim_start_matches("bytes").trim().split_once('/').ok_or(REFUSED)?;
                    if at.split('-').next().and_then(|a| a.trim().parse().ok()) != Some(start + done) {
                        return Err(REFUSED);
                    }
                    if range.is_none() {
                        total = size.trim().parse().ok().or(total);
                    }
                }
                200 if range.is_some() => return Err(REFUSED),
                200 => {
                    // The server ignored the range and starts over.
                    if done > 0 {
                        restart(file, &mut done)?;
                    }
                    total = r.header(WINHTTP_QUERY_CONTENT_LENGTH).parse().ok();
                }
                403 | 400 | 416 if ask.is_none() => {
                    always = true;
                    return Ok(false);
                }
                408 | 429 | 500.. => return Err(LOST),
                _ => return Err(REFUSED),
            }
            if let Some(mime) = &mut whole {
                **mime = r.header(WINHTTP_QUERY_CONTENT_TYPE).to_ascii_lowercase();
                if mime.starts_with("text/") || mime.contains("mpegurl") {
                    return Err(REFUSED); // an error page or a playlist instead of the file
                }
                job.total.store(total.unwrap_or(0), Relaxed);
            }
            loop {
                if job.paused.load(Relaxed) || job.canceled.load(Relaxed) {
                    return Ok(false); // the connection is not kept open while paused
                }
                let n = r.read(&mut buf)?;
                if n == 0 {
                    // An early end is a dropped connection, not a finished file.
                    return if total.is_none_or(|t| done >= t) { Ok(true) } else { Err(LOST) };
                }
                file.write_all(&buf[..n]).map_err(disk)?;
                done += n as i64;
                job.got.fetch_add(n as i64, Relaxed);
            }
        })();
        match end {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(LOST) => {
                fails = if done > before { 1 } else { fails + 1 };
                if fails > 5 {
                    return Err(LOST);
                }
                for _ in 0..fails * 5 {
                    job.go_on()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn playlist(src: &Source, url: &str) -> Fallible<String> {
    let r = open(src, url, None)?;
    if r.code != 200 {
        return Err(REFUSED);
    }
    let text = String::from_utf8_lossy(&r.all(MAX_PLAYLIST_BYTES)?).into_owned();
    if text.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") { Ok(text) } else { Err(FAILED) }
}

/// A playlist that can be saved as one file.
fn segments(url: &str, text: &str) -> Fallible<HlsMedia> {
    let m = parse_hls_media(url, text);
    match () {
        _ if m.encrypted => Err(LOCKED),
        _ if m.live => Err(LIVE),
        _ if m.segments.is_empty() => Err(FAILED),
        _ => Ok(m),
    }
}

/// Reads a playlist once, so the menu can offer its qualities or show its length.
pub fn probe_hls(item: &MediaItem, cookie: &str) -> Vec<MediaItem> {
    let known = MediaItem { probed: true, ..item.clone() };
    let Ok(text) = playlist(&Source::new(item, cookie), &item.url) else { return vec![known] };
    let variants = parse_hls_master(&item.url, &text);
    if variants.is_empty() {
        let m = parse_hls_media(&item.url, &text);
        return vec![MediaItem { duration: if m.live { 0.0 } else { m.duration }, ..known }];
    }
    let mut out: Vec<MediaItem> = Vec::new();
    for v in variants {
        // One entry per resolution is enough; the list is sorted by bandwidth, so the first one is the best.
        if out.len() < 6 && out.iter().all(|m| m.quality != v.quality) {
            out.push(MediaItem { canonical: v.url.clone(), url: v.url, quality: v.quality, audio_url: v.audio, ..known.clone() });
        }
    }
    out
}

fn download_hls(item: &MediaItem, src: &Source, file: &mut File, job: &Job) -> Fallible<(PathBuf, &'static str)> {
    let (mut url, mut audio) = (item.url.clone(), item.audio_url.clone());
    let mut text = playlist(src, &url)?;
    if let Some(best) = parse_hls_master(&url, &text).into_iter().next() {
        text = playlist(src, &best.url)?;
        (url, audio) = (best.url, best.audio);
    }
    let video = segments(&url, &text)?;
    let sound = match &audio {
        Some(a) => Some(segments(a, &playlist(src, a)?)?),
        None => None,
    };
    if sound.as_ref().is_some_and(|s| !s.mp4 || !video.mp4) {
        return Err(SEPARATE);
    }
    let count = (video.segments.len() + sound.as_ref().map_or(0, |s| s.segments.len())) as i64;
    let mut done = 0;
    let mut save = |list: &[Segment], file: &mut File| -> Fallible<()> {
        for s in list {
            fetch(src, &s.url, s.range, file, job, None)?;
            done += 1;
            // The full size is unknown until the end, so it is estimated from the pieces so far.
            job.total.store((job.got.load(Relaxed) as i128 * count as i128 / done as i128) as i64, Relaxed);
        }
        Ok(())
    };
    save(&video.segments, file)?;
    let first = job.parts.lock().ok().and_then(|p| p.first().cloned()).ok_or(FAILED)?;
    let Some(sound) = sound else {
        let raw = video.segments.iter().all(|s| url_ext(&s.url) == "aac");
        return Ok((first, if video.mp4 { "mp4" } else if raw { "aac" } else { "ts" }));
    };
    let (a, out) = (job.part("audio")?, job.part("mux")?);
    save(&sound.segments, &mut File::create(&a).map_err(disk)?)?;
    mux_fmp4(&first, &a, &out, job)?;
    Ok((out, "mp4"))
}

/// Does the whole download. Returns the finished temporary file and its extension.
fn work(item: &MediaItem, cookie: &str, mut file: File, job: &Job) -> Fallible<(PathBuf, String)> {
    let src = Source::new(item, cookie);
    if item.kind == Kind::Hls {
        return download_hls(item, &src, &mut file, job).map(|(p, e)| (p, e.into()));
    }
    let first = job.parts.lock().ok().and_then(|p| p.first().cloned()).ok_or(FAILED)?;
    let mut mime = String::new();
    fetch(&src, &item.url, None, &mut file, job, Some(&mut mime))?;
    let kind = if mime.starts_with("audio/") { Kind::Audio } else { item.kind };
    Ok((first, ext_for_mime(&mime, &item.ext, kind)))
}

/// The Windows Downloads folder.
pub fn downloads_dir() -> PathBuf {
    let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) }
        .ok()
        .map(|p| unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            PathBuf::from(s)
        })
        .filter(|p| !p.as_os_str().is_empty());
    known.unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_else(|| ".".into())).join("Downloads")
    })
}

/// A name Windows accepts: no reserved characters, and no reserved device names.
pub fn sanitize_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    let trimmed = out.trim_matches([' ', '.']);
    let capped: String = trimmed.chars().take(80).collect();
    let capped = capped.trim_end_matches([' ', '.']);
    let base = capped.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let device = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit();
    match capped {
        "" => "media".into(),
        c if device => format!("_{c}"),
        c => c.into(),
    }
}

fn numbered(dir: &Path, stem: &str, n: u32, ext: &str) -> PathBuf {
    dir.join(if n == 0 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") })
}

/// Claims a name no other file or download uses, by creating its temporary file.
fn claim(dir: &Path, stem: &str, ext: &str) -> Fallible<(PathBuf, PathBuf, File)> {
    for n in 0..1000 {
        let path = numbered(dir, stem, n, ext);
        let part = PathBuf::from(format!("{}.part", path.display()));
        if path.exists() {
            continue;
        }
        match OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(f) => return Ok((path, part, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(disk(e)),
        }
    }
    Err("Berkas gagal ditulis")
}

/// Moves the finished file to its final name, never over an existing one.
fn settle(from: &Path, dir: &Path, stem: &str, ext: &str) -> Fallible<PathBuf> {
    let to = (0..1000).map(|n| numbered(dir, stem, n, ext)).find(|p| !p.exists()).ok_or("Berkas gagal ditulis")?;
    std::fs::rename(from, &to).map_err(disk)?;
    Ok(to)
}

/// `dir`, or Downloads when that folder is not usable.
fn target_dir(dir: &str) -> PathBuf {
    Some(PathBuf::from(dir)).filter(|d| !dir.is_empty() && d.is_dir()).unwrap_or_else(downloads_dir)
}

fn stem_of(item: &MediaItem) -> String {
    let name = if item.title.is_empty() { url_title(&item.url) } else { item.title.clone() };
    sanitize_filename(&if item.quality.is_empty() { name } else { format!("{name} {}", item.quality) })
}

/// Where this item would be saved without asking.
pub fn suggested_path(item: &MediaItem, dir: &str) -> PathBuf {
    target_dir(dir).join(format!("{}.{}", stem_of(item), item.ext))
}

/// Starts a download into `dir`, or into Downloads when that folder is not usable.
pub fn start_download(item: MediaItem, cookie: String, dir: &str) -> Arc<Job> {
    let dir = target_dir(dir);
    let stem = stem_of(&item);
    let claimed = claim(&dir, &stem, &item.ext);
    let job = Arc::new(Job {
        got: AtomicI64::new(0),
        total: AtomicI64::new(item.size.max(0)),
        state: AtomicU8::new(RUN),
        paused: AtomicBool::new(false),
        canceled: AtomicBool::new(false),
        host: crate::store::host_of(&item.url).to_string(),
        path: Mutex::new(claimed.as_ref().map_or_else(|_| numbered(&dir, &stem, 0, &item.ext), |c| c.0.clone())),
        parts: Mutex::new(claimed.as_ref().map_or_else(|_| Vec::new(), |c| vec![c.1.clone()])),
        why: Mutex::new(""),
    });
    let stop = |job: &Job, why| {
        if let Ok(mut w) = job.why.lock() {
            *w = why;
        }
        job.state.store(STOPPED, Relaxed);
    };
    let file = match claimed {
        Ok(c) => c.2,
        Err(why) => {
            stop(&job, why);
            return job;
        }
    };
    if let Ok(mut r) = RUNNING.lock() {
        r.push(job.clone());
    }
    let mine = job.clone();
    std::thread::spawn(move || {
        let job = mine;
        let end = work(&item, &cookie, file, &job).and_then(|(from, ext)| {
            job.go_on()?;
            settle(&from, &dir, &stem, &ext)
        });
        match end {
            Ok(path) => {
                crate::app::dl::mark_web(&path, &job.host);
                let size = std::fs::metadata(&path).map_or(0, |m| m.len() as i64);
                job.got.store(size, Relaxed);
                job.total.store(size, Relaxed);
                if let Ok(mut p) = job.path.lock() {
                    *p = path;
                }
                job.state.store(DONE, Relaxed);
            }
            Err(why) => stop(&job, why),
        }
        job.clean();
        if let Ok(mut r) = RUNNING.lock() {
            r.retain(|j| !Arc::ptr_eq(j, &job));
        }
    });
    job
}

fn read_be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_be_u64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

fn write_be_u32(b: &mut [u8], off: usize, v: u32) {
    if off + 4 <= b.len() {
        b[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }
}

/// Next box in the file: start, type, header length, and full size.
#[allow(clippy::type_complexity)]
fn read_box_header(f: &mut File, file_len: u64) -> Result<Option<(u64, [u8; 4], u64, u64)>, &'static str> {
    let start = f.stream_position().map_err(|_| "Berkas gagal ditulis")?;
    if start >= file_len {
        return Ok(None);
    }
    if file_len - start < 8 {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    f.read_exact(&mut hdr).map_err(|_| "Berkas gagal ditulis")?;
    let sz32 = read_be_u32(&hdr, 0) as u64;
    let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (hdr_len, box_size) = if sz32 == 1 {
        if file_len - start < 16 {
            return Err(FAILED);
        }
        let mut ext = [0u8; 8];
        f.read_exact(&mut ext).map_err(|_| "Berkas gagal ditulis")?;
        (16u64, read_be_u64(&ext, 0))
    } else if sz32 == 0 {
        (8u64, file_len - start)
    } else {
        (8u64, sz32)
    };
    if box_size < hdr_len || start.saturating_add(box_size) > file_len {
        return Err(FAILED);
    }
    Ok(Some((start, typ, hdr_len, box_size)))
}

/// Splits MP4 data into its boxes: type, start, and end. Stops at the first malformed one.
fn find_child_boxes(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let sz32 = read_be_u32(data, pos) as u64;
        let typ = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (hdr_len, box_size) = if sz32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            (16usize, usize::try_from(read_be_u64(data, pos + 8)).unwrap_or(usize::MAX))
        } else if sz32 == 0 {
            (8usize, data.len() - pos)
        } else {
            (8usize, sz32 as usize)
        };
        if box_size < hdr_len || box_size > data.len() - pos {
            break;
        }
        out.push((typ, pos, pos + box_size));
        pos += box_size;
    }
    out
}

fn make_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
    out
}

fn patch_mvhd_next_track_id(mvhd: &mut [u8], next_id: u32) {
    if mvhd.len() < 108 {
        return;
    }
    let off = if mvhd[8] == 1 { 116 } else { 104 };
    write_be_u32(mvhd, off, next_id);
}

fn patch_trex_track_id(trex: &mut [u8], track_id: u32) {
    write_be_u32(trex, 12, track_id);
}

fn patch_tkhd_track_id(tkhd: &mut [u8], track_id: u32) {
    if tkhd.len() < 24 {
        return;
    }
    let off = if tkhd[8] == 1 { 28 } else { 20 };
    write_be_u32(tkhd, off, track_id);
}

/// Track number in a `trak` box.
fn track_id(trak: &[u8]) -> u32 {
    find_child_boxes(&trak[8..]).iter().find(|b| &b.0 == b"tkhd").map_or(1, |&(_, s, e)| {
        let b = &trak[8 + s..8 + e];
        let at = if b.get(8) == Some(&1) { 28 } else { 20 };
        if b.len() >= at + 4 { read_be_u32(b, at) } else { 1 }
    })
}

fn read_mdhd_timescale(trak: &[u8]) -> u32 {
    if trak.len() < 8 {
        return 1;
    }
    for (typ, s, e) in find_child_boxes(&trak[8..]) {
        if &typ == b"mdia" && e > s + 8 {
            for (mtyp, ms, me) in find_child_boxes(&trak[8 + s + 8..8 + e]) {
                if &mtyp == b"mdhd" {
                    let mdhd = &trak[8 + s + 8 + ms..8 + s + 8 + me];
                    if mdhd.len() >= 24 {
                        let off = if mdhd[8] == 1 { 28 } else { 20 };
                        if off + 4 <= mdhd.len() {
                            let ts = read_be_u32(mdhd, off);
                            if ts > 0 {
                                return ts;
                            }
                        }
                    }
                }
            }
        }
    }
    1
}

/// Renumbers a fragment and returns its decode time. None when its data offsets would break once moved.
fn patch_moof(moof: &mut [u8], seq: u32, new_track_id: Option<u32>) -> Option<u64> {
    if moof.len() < 8 {
        return None;
    }
    let mut decode_time = 0u64;
    let children = find_child_boxes(&moof[8..]);
    for (typ, s, e) in children {
        let bs = 8 + s;
        let be = 8 + e;
        if &typ == b"mfhd" {
            write_be_u32(&mut moof[bs..be], 12, seq);
        } else if &typ == b"traf" && be > bs + 8 {
            let tchildren = find_child_boxes(&moof[bs + 8..be]);
            for (ttyp, ts, te) in tchildren {
                let tbs = bs + 8 + ts;
                let tbe = bs + 8 + te;
                if &ttyp == b"tfhd" {
                    // base-data-offset-present: positions are absolute in the original file.
                    if tbe - tbs < 16 || moof[tbs + 11] & 1 != 0 {
                        return None;
                    }
                    if let Some(tid) = new_track_id {
                        write_be_u32(&mut moof[tbs..tbe], 12, tid);
                    }
                } else if &ttyp == b"tfdt" {
                    let tfdt = &moof[tbs..tbe];
                    if tfdt.len() >= 16 {
                        if tfdt[8] == 1 && tfdt.len() >= 20 {
                            decode_time = read_be_u64(tfdt, 12);
                        } else {
                            decode_time = read_be_u32(tfdt, 12) as u64;
                        }
                    }
                }
            }
        }
    }
    Some(decode_time)
}

/// One `moof` box and where its `mdat` sits in the file.
struct Frag {
    moof: Vec<u8>,
    mdat_pos: u64,
    mdat_len: u64,
    after_pos: u64,
    decode_secs: f64,
}

fn read_init_boxes(f: &mut File, file_len: u64) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let mut ftyp = Vec::new();
    let mut moov = Vec::new();
    f.seek(SeekFrom::Start(0)).map_err(|_| "Berkas gagal ditulis")?;
    while let Some((start, typ, hdr_len, box_size)) = read_box_header(f, file_len)? {
        if &typ == b"ftyp" || &typ == b"moov" {
            if box_size > 16 * 1024 * 1024 {
                return Err(FAILED);
            }
            f.seek(SeekFrom::Start(start)).map_err(|_| "Berkas gagal ditulis")?;
            let mut buf = vec![0u8; box_size as usize];
            f.read_exact(&mut buf).map_err(|_| "Berkas gagal ditulis")?;
            if &typ == b"ftyp" {
                ftyp = buf;
            } else {
                moov = buf;
                break;
            }
        } else {
            f.seek(SeekFrom::Start(start + box_size)).map_err(|_| "Berkas gagal ditulis")?;
        }
        let _ = hdr_len;
    }
    if moov.is_empty() {
        return Err(FAILED);
    }
    Ok((ftyp, moov))
}

fn next_frag(f: &mut File, file_len: u64, pos: u64, timescale: u32) -> Result<Option<Frag>, &'static str> {
    f.seek(SeekFrom::Start(pos)).map_err(|_| "Berkas gagal ditulis")?;
    while let Some((start, typ, _hdr_len, box_size)) = read_box_header(f, file_len)? {
        if &typ == b"moof" {
            if box_size > 16 * 1024 * 1024 {
                return Err(FAILED);
            }
            f.seek(SeekFrom::Start(start)).map_err(|_| "Berkas gagal ditulis")?;
            let mut moof = vec![0u8; box_size as usize];
            f.read_exact(&mut moof).map_err(|_| "Berkas gagal ditulis")?;
            let mut probe = moof.clone();
            let dts = patch_moof(&mut probe, 1, None).ok_or(SEPARATE)?;
            let decode_secs = dts as f64 / timescale.max(1) as f64;
            let mut mpos = start + box_size;
            while mpos < file_len {
                f.seek(SeekFrom::Start(mpos)).map_err(|_| "Berkas gagal ditulis")?;
                let Some((mstart, mtyp, _, msize)) = read_box_header(f, file_len)? else { break };
                if &mtyp == b"mdat" {
                    return Ok(Some(Frag {
                        moof,
                        mdat_pos: mstart,
                        mdat_len: msize,
                        after_pos: mstart + msize,
                        decode_secs,
                    }));
                }
                if &mtyp == b"moof" {
                    return Err(FAILED);
                }
                mpos = mstart + msize;
            }
            return Err(FAILED);
        }
        f.seek(SeekFrom::Start(start + box_size)).map_err(|_| "Berkas gagal ditulis")?;
    }
    Ok(None)
}

fn copy_exact(src: &mut File, start: u64, mut len: u64, dst: &mut BufWriter<File>) -> Result<(), &'static str> {
    src.seek(SeekFrom::Start(start)).map_err(|_| "Berkas gagal ditulis")?;
    let mut buf = [0u8; 65_536];
    while len > 0 {
        let want = (buf.len() as u64).min(len) as usize;
        src.read_exact(&mut buf[..want]).map_err(|_| "Berkas gagal ditulis")?;
        dst.write_all(&buf[..want]).map_err(disk)?;
        len -= want as u64;
    }
    Ok(())
}

/// Joins a video-only and an audio-only fragmented MP4 into one file, without re-encoding.
pub fn mux_fmp4(video_path: &Path, audio_path: &Path, out_path: &Path, job: &Job) -> Result<(), &'static str> {
    let mut vf = File::open(video_path).map_err(disk)?;
    let mut af = File::open(audio_path).map_err(disk)?;
    let vlen = vf.metadata().map_err(disk)?.len();
    let alen = af.metadata().map_err(disk)?.len();

    let (v_ftyp, v_moov) = read_init_boxes(&mut vf, vlen)?;
    let mut v_pos = vf.stream_position().map_err(disk)?;
    let (_a_ftyp, a_moov) = read_init_boxes(&mut af, alen)?;
    let mut a_pos = af.stream_position().map_err(disk)?;

    let mut mvhd = Vec::new();
    let mut v_mvex_children = Vec::new();
    let mut v_trak = Vec::new();
    for (typ, s, e) in find_child_boxes(&v_moov[8..]) {
        let slice = &v_moov[8 + s..8 + e];
        if &typ == b"mvhd" {
            mvhd = slice.to_vec();
        } else if &typ == b"mvex" && slice.len() >= 8 {
            v_mvex_children = slice[8..].to_vec();
        } else if &typ == b"trak" {
            v_trak = slice.to_vec();
        }
    }

    let audio_id = if track_id(&v_trak) == 2 { 3 } else { 2 };
    let mut a_trex_boxes = Vec::new();
    let mut a_trak = Vec::new();
    for (typ, s, e) in find_child_boxes(&a_moov[8..]) {
        let slice = &a_moov[8 + s..8 + e];
        if &typ == b"mvex" && slice.len() >= 8 {
            for (mtyp, ms, me) in find_child_boxes(&slice[8..]) {
                if &mtyp == b"trex" {
                    let mut trex = slice[8 + ms..8 + me].to_vec();
                    patch_trex_track_id(&mut trex, audio_id);
                    a_trex_boxes.extend_from_slice(&trex);
                }
            }
        } else if &typ == b"trak" {
            a_trak = slice.to_vec();
        }
    }

    if mvhd.is_empty() || v_trak.is_empty() || a_trak.is_empty() || v_mvex_children.is_empty() || a_trex_boxes.is_empty() {
        return Err(FAILED);
    }

    patch_mvhd_next_track_id(&mut mvhd, audio_id + 1);
    let v_timescale = read_mdhd_timescale(&v_trak);
    let a_timescale = read_mdhd_timescale(&a_trak);
    for (typ, s, e) in find_child_boxes(&a_trak[8..]) {
        if &typ == b"tkhd" {
            patch_tkhd_track_id(&mut a_trak[8 + s..8 + e], audio_id);
        }
    }

    let mut mvex_payload = v_mvex_children;
    mvex_payload.extend_from_slice(&a_trex_boxes);
    let merged_mvex = make_box(b"mvex", &mvex_payload);

    let mut moov_payload = Vec::with_capacity(mvhd.len() + merged_mvex.len() + v_trak.len() + a_trak.len());
    moov_payload.extend_from_slice(&mvhd);
    moov_payload.extend_from_slice(&merged_mvex);
    moov_payload.extend_from_slice(&v_trak);
    moov_payload.extend_from_slice(&a_trak);
    let merged_moov = make_box(b"moov", &moov_payload);

    let out_file = File::create(out_path).map_err(disk)?;
    let mut writer = BufWriter::with_capacity(65_536, out_file);
    writer.write_all(&v_ftyp).map_err(disk)?;
    writer.write_all(&merged_moov).map_err(disk)?;

    let mut v_frag = next_frag(&mut vf, vlen, v_pos, v_timescale)?;
    let mut a_frag = next_frag(&mut af, alen, a_pos, a_timescale)?;
    let mut seq = 1u32;

    loop {
        job.go_on()?;
        let take_video = match (&v_frag, &a_frag) {
            (Some(v), Some(a)) => v.decode_secs <= a.decode_secs,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_video {
            let mut f = v_frag.take().unwrap();
            v_pos = f.after_pos;
            patch_moof(&mut f.moof, seq, None);
            writer.write_all(&f.moof).map_err(disk)?;
            copy_exact(&mut vf, f.mdat_pos, f.mdat_len, &mut writer)?;
            v_frag = next_frag(&mut vf, vlen, v_pos, v_timescale)?;
        } else {
            let mut f = a_frag.take().unwrap();
            a_pos = f.after_pos;
            patch_moof(&mut f.moof, seq, Some(audio_id));
            writer.write_all(&f.moof).map_err(disk)?;
            copy_exact(&mut af, f.mdat_pos, f.mdat_len, &mut writer)?;
            a_frag = next_frag(&mut af, alen, a_pos, a_timescale)?;
        }
        seq += 1;
    }

    writer.flush().map_err(disk)?;
    let _ = writer.get_ref().sync_data();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_requests() {
        let get = |url, media| classify_request(url, media, "https://site.test/watch", "", "UA");
        let mp4 = get("https://cdn.test/clip/My%20movie.mp4?t=1", true).unwrap();
        assert_eq!((mp4.kind, mp4.ext.as_str(), mp4.title.as_str()), (Kind::Video, "mp4", "My movie"));
        assert_eq!(get("https://cdn.test/a.mp3", true).unwrap().kind, Kind::Audio);
        assert_eq!(get("https://cdn.test/play?id=5", true).unwrap().kind, Kind::Video);
        assert_eq!(get("https://cdn.test/live/master.m3u8?token=1", false).unwrap().kind, Kind::Hls);
        assert!(get("https://cdn.test/part.mp4", false).is_none());
        assert!(get("blob:https://cdn.test/1", true).is_none() && get("https://cdn.test/s.vtt", true).is_none());
    }

    #[test]
    fn youtube_is_left_out() {
        for u in ["https://www.youtube.com/watch?v=1", "https://m.youtube.com/", "https://youtu.be/1", "https://www.youtube-nocookie.com/embed/1", "https://rr1.googlevideo.com/videoplayback?id=1", "https://manifest.googlevideo.com/a.m3u8"] {
            assert!(refused(u) && classify_request(u, true, "https://blog.test/", "", "UA").is_none(), "{u}");
        }
        assert!(classify_request("https://cdn.test/a.mp4", true, "https://www.youtube.com/", "", "UA").is_none());
        assert!(!refused("https://notyoutube.com/a.mp4") && !refused("https://youtube.com.test/a.mp4"));
        let mut list = Vec::new();
        let dom = DomMedia { src: "https://rr1.googlevideo.com/videoplayback?id=1".into(), kind: Kind::Video, title: String::new(), width: 0, height: 0, duration: 0.0, playing: true };
        enrich_from_dom(&mut list, "Blog", "UA", &[dom], "https://blog.test/");
        assert!(list.is_empty());
        let src = Source { ua: String::new(), cookie: None, referer: String::new(), origin: String::new(), dest: "video" };
        assert!(open(&src, "https://rr1.googlevideo.com/videoplayback", None).is_err());
    }

    #[test]
    fn resolves_relative_hls_urls() {
        assert_eq!(
            resolve_url("https://cdn.example.com/a/b/master.m3u8?x=1", "../720/index.m3u8"),
            "https://cdn.example.com/a/720/index.m3u8"
        );
        assert_eq!(
            resolve_url("https://cdn.example.com/a/b/master.m3u8", "/root/seg.ts"),
            "https://cdn.example.com/root/seg.ts"
        );
        assert_eq!(
            resolve_url("https://cdn.example.com/a/b/master.m3u8", "https://other.test/v.ts"),
            "https://other.test/v.ts"
        );
    }

    #[test]
    fn parses_hls_master_and_media_playlists() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\n360/list.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720\n720/list.m3u8\n";
        let vars = parse_hls_master("https://cdn.example.com/v/master.m3u8", master);
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0].quality, "720p");
        assert_eq!(vars[0].url, "https://cdn.example.com/v/720/list.m3u8");

        let media = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.5,\nseg1.m4s\n#EXTINF:5.5,\nseg2.m4s\n";
        let parsed = parse_hls_media("https://cdn.example.com/v/720/list.m3u8", media);
        assert!(!parsed.encrypted);
        assert!(parsed.mp4 && parsed.live && parsed.segments[0].url == "https://cdn.example.com/v/720/init.mp4");
        assert_eq!(parsed.segments.len(), 3);
        assert!((parsed.duration - 10.0).abs() < 0.01);

        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg1.ts\n";
        assert!(parse_hls_media("https://cdn.example.com/list.m3u8", drm).encrypted);
    }

    #[test]
    fn sanitizes_media_filenames() {
        assert_eq!(sanitize_filename("My:Video/Name*Test?.mp4"), "My_Video_Name_Test_.mp4");
        assert_eq!(sanitize_filename("   ...  "), "media");
    }

    fn make_synth_fmp4(timescale: u32, frags: &[(u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&make_box(b"ftyp", b"isom\x00\x00\x02\x00isom"));
        let mut mvhd = vec![0u8; 100];
        write_be_u32(&mut mvhd, 96, 2);
        let mvhd_box = make_box(b"mvhd", &mvhd);
        let mut trex = vec![0u8; 24];
        write_be_u32(&mut trex, 4, 1);
        let mvex_box = make_box(b"mvex", &make_box(b"trex", &trex));
        let mut tkhd = vec![0u8; 84];
        write_be_u32(&mut tkhd, 12, 1);
        let tkhd_box = make_box(b"tkhd", &tkhd);
        let mut mdhd = vec![0u8; 24];
        write_be_u32(&mut mdhd, 12, timescale);
        let mdia_box = make_box(b"mdia", &make_box(b"mdhd", &mdhd));
        let mut trak_payload = tkhd_box;
        trak_payload.extend_from_slice(&mdia_box);
        let trak_box = make_box(b"trak", &trak_payload);
        let mut moov_payload = mvhd_box;
        moov_payload.extend_from_slice(&mvex_box);
        moov_payload.extend_from_slice(&trak_box);
        out.extend_from_slice(&make_box(b"moov", &moov_payload));
        out.extend_from_slice(&make_box(b"sidx", &[0u8; 16]));
        for (idx, (dts, payload)) in frags.iter().enumerate() {
            let mut mfhd = vec![0u8; 8];
            write_be_u32(&mut mfhd, 4, (idx + 1) as u32);
            let mut tfhd = vec![0u8; 8];
            write_be_u32(&mut tfhd, 4, 1);
            let mut tfdt = vec![0u8; 8];
            write_be_u32(&mut tfdt, 4, *dts);
            let mut traf_payload = make_box(b"tfhd", &tfhd);
            traf_payload.extend_from_slice(&make_box(b"tfdt", &tfdt));
            let mut moof_payload = make_box(b"mfhd", &mfhd);
            moof_payload.extend_from_slice(&make_box(b"traf", &traf_payload));
            out.extend_from_slice(&make_box(b"moof", &moof_payload));
            out.extend_from_slice(&make_box(b"mdat", payload));
        }
        out
    }

    #[test]
    fn muxes_two_fmp4_streams_into_dual_track_mp4() {
        let base = std::env::temp_dir().join(format!("madify-mux-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let vp = base.join("v.mp4");
        let ap = base.join("a.mp4");
        let op = base.join("out.mp4");
        std::fs::write(&vp, make_synth_fmp4(1000, &[(0, b"V0"), (2000, b"V2")])).unwrap();
        std::fs::write(&ap, make_synth_fmp4(1000, &[(500, b"A1"), (3000, b"A3")])).unwrap();

        mux_fmp4(&vp, &ap, &op, &idle()).unwrap();
        let merged = std::fs::read(&op).unwrap();
        let _ = std::fs::remove_dir_all(&base);

        let top = find_child_boxes(&merged);
        assert_eq!(&top[0].0, b"ftyp");
        assert_eq!(&top[1].0, b"moov");
        let moov = &merged[top[1].1..top[1].2];
        let mc = find_child_boxes(&moov[8..]);
        let mvhd = &moov[8 + mc[0].1..8 + mc[0].2];
        assert_eq!(read_be_u32(mvhd, 104), 3);
        let mvex = &moov[8 + mc[1].1..8 + mc[1].2];
        let trexs = find_child_boxes(&mvex[8..]);
        assert_eq!(trexs.len(), 2);
        assert_eq!(read_be_u32(&mvex[8 + trexs[0].1..8 + trexs[0].2], 12), 1);
        assert_eq!(read_be_u32(&mvex[8 + trexs[1].1..8 + trexs[1].2], 12), 2);
        let t1 = &moov[8 + mc[2].1..8 + mc[2].2];
        let t2 = &moov[8 + mc[3].1..8 + mc[3].2];
        assert_eq!(read_be_u32(&t1[8..], 20), 1);
        assert_eq!(read_be_u32(&t2[8..], 20), 2);

        let frags: Vec<_> = top[2..].chunks(2).collect();
        assert_eq!(frags.len(), 4);
        let expected: [(u32, u32, &[u8]); 4] = [
            (1, 1, b"V0"),
            (2, 2, b"A1"),
            (3, 1, b"V2"),
            (4, 2, b"A3"),
        ];
        for (pair, (eseq, etid, epay)) in frags.iter().zip(expected.iter()) {
            assert_eq!(&pair[0].0, b"moof");
            assert_eq!(&pair[1].0, b"mdat");
            let mut moof = merged[pair[0].1..pair[0].2].to_vec();
            let moof_c = find_child_boxes(&moof[8..]);
            assert_eq!(read_be_u32(&moof[8 + moof_c[0].1..8 + moof_c[0].2], 12), *eseq);
            let traf = &mut moof[8 + moof_c[1].1..8 + moof_c[1].2];
            let traf_c = find_child_boxes(&traf[8..]);
            assert_eq!(read_be_u32(&traf[8 + traf_c[0].1..8 + traf_c[0].2], 12), *etid);
            let mdat_payload = &merged[pair[1].1 + 8..pair[1].2];
            assert_eq!(mdat_payload, *epay);
        }
    }

    #[test]
    fn computes_portrait_and_landscape_resolutions() {
        assert_eq!(resolution_label(1080, 1920), "1080p");
        assert_eq!(resolution_label(1920, 1080), "1080p");
        assert_eq!(resolution_label(720, 1280), "720p");
        assert_eq!(resolution_label(576, 1024), "576p");
        assert_eq!(resolution_label(0, 720), "720p");
        assert_eq!(resolution_label(0, 0), "");
    }

    #[test]
    fn preserves_signed_non_youtube_urls_and_prioritizes_playing() {
        let tt_url = "https://v16-webapp-prime.tiktok.com/video/tos/clip123456/?expire=1&signature=abc&rn=99&range=0-500";
        let clean = without_fragment(tt_url);
        assert_eq!(clean, tt_url);

        let mut list = vec![
            classify_request("https://v16-webapp-prime.tiktok.com/video/tos/other999999/?sig=x", true, "https://www.tiktok.com/", "", "").unwrap(),
            classify_request(tt_url, true, "https://www.tiktok.com/", "", "").unwrap(),
        ];
        list[1].title = "Video".into();
        let dom = vec![DomMedia {
            src: tt_url.into(),
            kind: Kind::Video,
            width: 1080,
            height: 1920,
            duration: 15.0,
            playing: true,
            title: "Cute Cat Clip".into(),
        }];
        enrich_from_dom(&mut list, "Explore | TikTok", "ChromeUA", &dom, "https://www.tiktok.com/explore");
        assert_eq!(list[0].url, tt_url);
        assert!(list[0].playing);
        assert_eq!(list[0].quality, "1080p");
        assert_eq!(list[0].title, "Cute Cat Clip");
        assert_eq!(list[0].ua, "ChromeUA");
        assert_eq!(list[1].quality, "");
        assert!(!list[1].playing);
    }

    fn idle() -> Job {
        Job {
            got: AtomicI64::new(0),
            total: AtomicI64::new(0),
            state: AtomicU8::new(RUN),
            paused: AtomicBool::new(false),
            canceled: AtomicBool::new(false),
            host: String::new(),
            path: Mutex::default(),
            parts: Mutex::default(),
            why: Mutex::new(""),
        }
    }

    #[test]
    fn cookies_stay_on_their_site() {
        let item = |url: &str| MediaItem {
            url: url.into(), canonical: String::new(), kind: Kind::Hls, ext: "ts".into(), title: String::new(), quality: String::new(), size: 0, duration: 0.0,
            referer: "https://site.test/watch?id=secret".into(), origin: "https://site.test".into(), ua: "UA\r\nX: 1".into(), playing: false, probed: false, audio_url: None,
        };
        let s = Source::new(&item("https://cdn.test/a.m3u8"), "sid=1\r\nEvil: 1");
        let to = |u: &str| s.headers(&split_address(u).unwrap().0, Some((5, None)));
        assert!(to("https://cdn.test/b.ts").contains("Cookie: sid=1Evil: 1\r\n"));
        assert!(to("https://cdn.test/b.ts").contains("Range: bytes=5-\r\n"));
        for other in ["https://evil.test/b.ts", "http://cdn.test/b.ts", "https://cdn.test:444/b.ts", "https://sub.cdn.test/"] {
            assert!(!to(other).contains("Cookie"), "{other}");
        }
        assert!(to("https://cdn.test/").contains("Referer: https://site.test/\r\n") && !to("https://cdn.test/").contains("secret"));
        assert!(to("https://site.test/x").contains("?id=secret"));
        assert!(!to("http://cdn.test/").contains("Referer"));
        assert_eq!(s.ua, "UAX: 1");
        assert!(split_address("https://good.test@evil.test/").is_err() && split_address("file:///c:/x").is_err());
    }

    #[test]
    fn separate_audio_and_byte_ranges() {
        let m = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"x, y\",DEFAULT=YES,URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1,BANDWIDTH=9,CODECS=\"avc1,mp4a\",RESOLUTION=1280x720,AUDIO=\"a\"\nv.m3u8\n";
        let v = parse_hls_master("https://c.test/m.m3u8", m);
        assert_eq!((v[0].bandwidth, v[0].quality.as_str(), v[0].audio.as_deref()), (9, "720p", Some("https://c.test/a.m3u8")));
        let p = parse_hls_media("https://c.test/v.m3u8", "#EXTM3U\n#EXT-X-MAP:URI=\"f.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:50@100\nf.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:70\nf.mp4\n#EXT-X-ENDLIST\n");
        assert!(!p.live && p.mp4);
        assert_eq!(p.segments.iter().map(|s| s.range).collect::<Vec<_>>(), [Some((0, 100)), Some((100, 150)), Some((150, 220))]);
    }

    #[test]
    fn malformed_boxes_do_not_panic() {
        let mut huge = 1u32.to_be_bytes().to_vec();
        huge.extend_from_slice(b"moof");
        huge.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(find_child_boxes(&huge).is_empty());
        let mut two = make_box(b"free", b"x");
        two.extend_from_slice(&huge);
        assert_eq!(find_child_boxes(&two).len(), 1);
        for n in 8..60 {
            let b = make_box(b"trak", &vec![0; n]);
            let _ = (track_id(&b), read_mdhd_timescale(&b), patch_moof(&mut b.clone(), 1, Some(2)));
        }
    }

    #[test]
    fn device_names_are_avoided() {
        assert_eq!(sanitize_filename("con"), "_con");
        assert_eq!(sanitize_filename("COM1.x"), "_COM1.x");
        assert_eq!(sanitize_filename("Concert"), "Concert");
    }
}
