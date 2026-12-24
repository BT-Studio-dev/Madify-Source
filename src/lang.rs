//! Interface translations. The keys in the code are Indonesian; the dictionary is `assets/lang.txt`.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Language names and their regional codes. Settings store this order; 0 = default.
pub const LANGS: [(&str, &str); 6] =
    [("English", "en-US"), ("Indonesia", "id-ID"), ("Español", "es-ES"), ("中文", "zh-CN"), ("العربية", "ar-AE"), ("Tiếng Việt", "vi-VN")];

static LANG: AtomicUsize = AtomicUsize::new(0);

pub fn set(i: usize) {
    LANG.store(i.min(LANGS.len() - 1), Ordering::Relaxed);
}

pub fn code() -> &'static str {
    LANGS[LANG.load(Ordering::Relaxed)].1
}

/// A language written from right to left. The whole layout is mirrored for it.
pub fn rtl() -> bool {
    code().starts_with("ar")
}

fn table() -> &'static HashMap<&'static str, [&'static str; 6]> {
    static T: OnceLock<HashMap<&'static str, [&'static str; 6]>> = OnceLock::new();
    T.get_or_init(|| {
        include_str!("../assets/lang.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| {
                let mut p = l.split('|');
                let (id, en, es, zh, ar, vi) = (p.next()?, p.next()?, p.next()?, p.next()?, p.next()?, p.next()?);
                Some((id, [en, id, es, zh, ar, vi]))
            })
            .collect()
    })
}

/// Translate fixed text. Text missing from the dictionary is returned as is.
pub fn tr(s: &str) -> &str {
    table().get(s).map_or(s, |t| t[LANG.load(Ordering::Relaxed)])
}

/// Translate, then fill in every `{}` in order.
pub fn trf(s: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::new();
    let mut parts = tr(s).split("{}");
    out.push_str(parts.next().unwrap_or(""));
    for (i, p) in parts.enumerate() {
        if let Some(a) = args.get(i) {
            out.push_str(&a.to_string());
        }
        out.push_str(p);
    }
    out
}

/// Sizes such as "1.4 MB" inside right-to-left text. Without marks the number and its unit change places, and the unit
/// ends up next to the wrong number.
pub fn hold_units(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut rest = s;
    while let Some(at) = [" KB", " MB", " GB"].iter().filter_map(|u| rest.find(u)).min() {
        let num = rest[..at].trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').len();
        let end = at + 3;
        if num < at {
            // left-to-right embedding, its end, and a right-to-left mark that keeps the neighbors apart
            out.push_str(&rest[..num]);
            out.push('\u{202A}');
            out.push_str(&rest[num..end]);
            out.push_str("\u{202C}\u{200F}");
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn satuan_tidak_terbalik() {
        assert_eq!(hold_units("1.4 MB من 3.8 MB"), "\u{202A}1.4 MB\u{202C}\u{200F} من \u{202A}3.8 MB\u{202C}\u{200F}");
        assert_eq!(hold_units("حد MB"), "حد MB");
        assert_eq!(hold_units("بلا وحدات 12"), "بلا وحدات 12");
    }

    #[test]
    fn kamus_lengkap() {
        for (n, l) in include_str!("../assets/lang.txt").lines().enumerate().filter(|(_, l)| !l.starts_with('#')) {
            let p: Vec<&str> = l.split('|').collect();
            assert_eq!(p.len(), LANGS.len(), "baris {}: {l}", n + 1);
            let holes = p[0].matches("{}").count();
            assert!(p.iter().all(|t| !t.is_empty() && t.matches("{}").count() == holes), "baris {}: {l}", n + 1);
        }
    }

    /// Every text passed to tr/trf in the code must be in the dictionary.
    #[test]
    fn semua_kunci_ada() {
        for src in [include_str!("app.rs"), include_str!("ui.rs"), include_str!("dl.rs"), include_str!("intro.rs"), include_str!("media.rs"), include_str!("../setup/src/main.rs")] {
            for part in src.split("tr(\"").skip(1).chain(src.split("trf(\"").skip(1)) {
                let key = part.split('"').next().unwrap_or("").replace("\\u{", "");
                assert!(table().contains_key(key.as_str()), "belum diterjemahkan: {key}");
            }
        }
        assert_eq!(trf("{} mnt {} dtk", &[&1, &2]), "1 min 2 s");
        assert_eq!(tr("https://contoh.id"), "https://contoh.id");
        assert_eq!(table()["Pengaturan"][5], "Cài đặt");
    }
}
