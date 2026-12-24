//! Data synchronization (bookmarks, settings, history) through the Google Drive appDataFolder. There is one file,
//! `madify-sync.json`, on Drive. A newer version on Drive wins, but bookmarks and history that this device has not
//! sent yet are merged in first, not overwritten.
use super::*;
use crate::store::{self, Bookmark, Settings, Visit, ENGINES};
use crate::{engine, google, lang};

/// Files that are synced. Session, window, and downloads are not: they are specific to each device. Neither are
/// extensions: the list without the extension folders would be read as "removed".
const SYNC_FILES: &[&str] = &["bookmark.json", "pengaturan.json", "riwayat.json"];
const SYNC_NAME: &str = "madify-sync.json";

pub enum SyncMsg {
    /// Newer data is on Drive: (timestamp, file content). Applied on the main thread.
    Pulled(u64, serde_json::Value),
    /// Local data was pushed to Drive: (timestamp, fingerprint).
    Pushed(u64, u64),
    UpToDate,
    Failed(String),
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Marker {
    updated_at: u64,
    hash: u64,
}

/// Fingerprint of all synced files (to detect changes without tracking every save).
fn hash_files(dir: &std::path::Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for name in SYNC_FILES {
        name.hash(&mut h);
        std::fs::read(dir.join(name)).unwrap_or_default().hash(&mut h);
    }
    h.finish()
}

/// The bookmarks on Drive plus those on this device that are not there yet.
fn merge_marks(mut remote: Vec<Bookmark>, local: &[Bookmark]) -> Vec<Bookmark> {
    for b in local {
        if !remote.iter().any(|r| r.url == b.url) {
            remote.push(b.clone());
        }
    }
    remote
}

/// Both histories merged by time without duplicate visits, limited to the latest `HISTORY_MAX`.
pub(super) fn merge_history(mut remote: Vec<Visit>, local: &[Visit]) -> Vec<Visit> {
    remote.extend_from_slice(local);
    remote.sort_by(|a, b| (a.time, &a.url).cmp(&(b.time, &b.url)));
    remote.dedup_by(|a, b| a.time == b.time && a.url == b.url);
    let extra = remote.len().saturating_sub(HISTORY_MAX);
    remote.drain(..extra);
    remote
}

impl App {
    /// Load the encrypted refresh token and the sync marker from disk (at startup).
    pub(super) fn load_sync(&mut self) {
        if self.private {
            return;
        }
        self.refresh = std::fs::read(self.dir.join("akun-token"))
            .ok()
            .and_then(|b| store::unprotect(&b))
            .and_then(|b| String::from_utf8(b).ok());
        let m: Marker = store::load(&self.dir, "sync.json").unwrap_or_default();
        self.synced_at = m.updated_at;
        self.sync_hash = m.hash;
    }

    /// Save the encrypted refresh token (DPAPI). Called after a successful sign-in.
    pub(super) fn save_refresh(&mut self, refresh: &str) {
        if refresh.is_empty() || self.private {
            return;
        }
        if let Some(enc) = store::protect(refresh.as_bytes()) {
            let _ = std::fs::write(self.dir.join("akun-token"), enc);
            self.refresh = Some(refresh.into());
        }
    }

    /// Forget sync (on sign-out): the token and marker are deleted. The sync file on Drive is left alone.
    pub(super) fn forget_sync(&mut self) {
        self.refresh = None;
        self.synced_at = 0;
        self.sync_hash = 0;
        self.sync_state = 0;
        self.syncing = None; // the result of a sync still in progress belongs to the old account, do not use it
        self.last_sync = None;
        let _ = std::fs::remove_file(self.dir.join("akun-token"));
        let _ = std::fs::remove_file(self.dir.join("sync.json"));
    }

    fn save_marker(&mut self) {
        let m = Marker { updated_at: self.synced_at, hash: self.sync_hash };
        store::save(&self.dir, "sync.json", &m);
    }

    /// Start syncing in the background, when signed in and nothing else is running.
    pub(super) fn start_sync(&mut self) {
        let Some(refresh) = self.refresh.clone().filter(|_| self.set.drive_sync) else { return };
        if self.private || self.syncing.is_some() {
            return;
        }
        let Some(cfg) = google::config(&self.dir) else { return };
        let (tx, rx) = std::sync::mpsc::channel();
        self.syncing = Some(rx);
        self.sync_state = 1;
        let (dir, synced_at, sync_hash, hwnd) =
            (self.dir.clone(), self.synced_at, self.sync_hash, self.hwnd.0 as isize);
        std::thread::spawn(move || {
            let msg = run_sync(&cfg, &refresh, &dir, synced_at, sync_hash);
            let _ = tx.send(msg);
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_SYNC, WPARAM(0), LPARAM(0)) };
        });
    }

    /// Called regularly (from the tick): push changes or pull new data every few minutes.
    pub(super) fn maybe_sync(&mut self) {
        if !self.set.drive_sync || self.refresh.is_none() || self.syncing.is_some() {
            return;
        }
        if self.last_sync.is_none_or(|t| t.elapsed() > Duration::from_secs(180)) {
            self.last_sync = Some(Instant::now());
            self.start_sync();
        }
    }

    pub(super) fn sync_done(&mut self) {
        let Some(msg) = self.syncing.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.syncing = None;
        match msg {
            SyncMsg::Pulled(at, files) => {
                self.sync_state = if self.apply_remote(at, &files) { 2 } else { 3 };
            }
            SyncMsg::Pushed(at, h) => {
                self.synced_at = at;
                self.sync_hash = h;
                self.sync_state = 2;
                self.save_marker();
            }
            SyncMsg::UpToDate => self.sync_state = 2,
            SyncMsg::Failed(_e) => self.sync_state = 3,
        }
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// Apply data from Drive. Missing or unreadable parts are skipped instead of clearing the data.
    fn apply_remote(&mut self, at: u64, files: &serde_json::Value) -> bool {
        fn part<T: serde::de::DeserializeOwned>(files: &serde_json::Value, name: &str) -> Option<T> {
            serde_json::from_value(files.get(name)?.clone()).ok()
        }
        self.save_all(); // the latest history may still be only in memory
        let dirty = hash_files(&self.dir) != self.sync_hash;
        let mut ok = true;
        if let Some(v) = part::<Vec<Bookmark>>(files, "bookmark.json") {
            self.marks = if dirty { merge_marks(v, &self.marks) } else { v };
            ok &= store::save(&self.dir, "bookmark.json", &self.marks);
        }
        if let Some(v) = part::<Vec<Visit>>(files, "riwayat.json") {
            self.history = if dirty { merge_history(v, &self.history) } else { v };
            ok &= store::save(&self.dir, "riwayat.json", &self.history);
        }
        if let Some(mut set) = part::<Settings>(files, "pengaturan.json") {
            // A custom wallpaper image exists only on the device where it was set.
            if set.wallpaper.starts_with("file:") || self.set.wallpaper.starts_with("file:") {
                set.wallpaper = self.set.wallpaper.clone();
            }
            set.welcomed |= self.set.welcomed;
            // Choices that belong to each device and do not follow the others.
            (set.drive_sync, set.ram_cache) = (self.set.drive_sync, self.set.ram_cache);
            set.downloads = self.set.downloads.clone();
            self.use_settings(set);
            ok &= store::save(&self.dir, "pengaturan.json", &self.set);
        }
        self.load_icons();
        if !ok {
            return false; // the marker does not advance, so this pull is repeated later
        }
        self.synced_at = at;
        // The merged result is not on Drive yet: fingerprint 0 makes it pushed on the next tick.
        self.sync_hash = if dirty { 0 } else { hash_files(&self.dir) };
        if dirty {
            self.last_sync = None;
        }
        self.save_marker();
        true
    }

    /// Apply the new settings, mirroring the steps of App::new.
    fn use_settings(&mut self, mut set: Settings) {
        set.sleep_secs = set.sleep_secs.clamp(5, 3600);
        set.burn_min = set.burn_min.clamp(1, 240);
        set.engine = set.engine.min(ENGINES.len() - 1);
        engine::ADBLOCK.set(set.adblock);
        lang::set(set.lang);
        self.turn_around();
        engine::set_translate_cfg(&set.tr_lang, set.tr_quick);
        self.tog = [set.adblock, set.bookmark_bar, set.restore, set.live_wall, set.updates, set.side_tabs, set.ram_cache, set.drive_sync, set.bar_home, set.side_slim, set.compact, set.mark_icons, set.no_autoplay]
            .map(|b| b as u8 as f32);
        self.set = set;
        self.sync_still();
        self.set_edit_font();
        self.apply_mode();
    }
}

/// The sync logic; it runs on a separate thread and does not touch the App state.
fn run_sync(cfg: &google::Config, refresh: &str, dir: &std::path::Path, synced_at: u64, sync_hash: u64) -> SyncMsg {
    let token = match google::access_from_refresh(cfg, refresh) {
        Ok(t) => t,
        Err(e) => return SyncMsg::Failed(e),
    };
    let remote = match google::drive_download(&token, SYNC_NAME) {
        Ok(r) => r,
        Err(e) => return SyncMsg::Failed(e),
    };
    let remote_val: Option<serde_json::Value> = remote.as_deref().and_then(|b| serde_json::from_slice(b).ok());
    let remote_at = remote_val.as_ref().and_then(|v| v.get("updated_at")?.as_u64()).unwrap_or(0);

    // Pull: the version on Drive is newer than the one we know.
    if remote_at > synced_at {
        let files = remote_val.and_then(|mut v| Some(v.get_mut("files")?.take())).unwrap_or_default();
        return SyncMsg::Pulled(remote_at, files);
    }

    // Push: the local content changed since the last push, or Drive is still empty.
    let local_hash = hash_files(dir);
    if local_hash != sync_hash || remote.is_none() {
        let now = store::now().max(remote_at + 1);
        let mut files = serde_json::Map::new();
        for name in SYNC_FILES {
            if let Ok(raw) = std::fs::read(dir.join(name)) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    files.insert((*name).into(), v);
                }
            }
        }
        let blob = serde_json::json!({ "updated_at": now, "files": files });
        let Ok(bytes) = serde_json::to_vec(&blob) else { return SyncMsg::Failed("serialisasi".into()) };
        return match google::drive_upload(&token, SYNC_NAME, &bytes) {
            Ok(()) => SyncMsg::Pushed(now, local_hash),
            Err(e) => SyncMsg::Failed(e),
        };
    }
    SyncMsg::UpToDate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gabung_tanpa_kehilangan() {
        let b = |u: &str| Bookmark { url: u.into(), title: u.into(), ..Default::default() };
        let m = merge_marks(vec![b("https://a"), b("https://b")], &[b("https://b"), b("https://c")]);
        assert_eq!(m.iter().map(|x| x.url.as_str()).collect::<Vec<_>>(), ["https://a", "https://b", "https://c"]);

        let v = |u: &str, time| Visit { url: u.into(), title: String::new(), time };
        let h = merge_history(vec![v("x", 1), v("y", 5)], &[v("y", 5), v("z", 3)]);
        assert_eq!(h.iter().map(|x| (x.url.as_str(), x.time)).collect::<Vec<_>>(), [("x", 1), ("z", 3), ("y", 5)]);

        let many: Vec<Visit> = (0..HISTORY_MAX as u64 + 10).map(|t| v("q", t)).collect();
        let h = merge_history(many, &[]);
        assert_eq!((h.len(), h[0].time), (HISTORY_MAX, 10));
    }
}
