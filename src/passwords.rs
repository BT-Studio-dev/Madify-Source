//! Import passwords from a CSV file exported by a browser or password manager.
//!
//! They go into the web engine's own password store, in Madify's profile, encrypted exactly as the engine does it,
//! so that filling them in keeps working as with passwords saved in Madify. The engine must be off while writing.
//! Madify never reads passwords out of other browsers: the user exports the file there.

use std::path::Path;

pub struct Login {
    /// Scheme, host, and port with a closing slash, for example `https://example.com/`.
    site: String,
    user: String,
    pass: String,
}

/// The rows of a CSV file (RFC 4180: fields may be quoted and may contain line breaks).
fn csv(text: &str) -> Vec<Vec<String>> {
    let (mut out, mut row, mut cell) = (vec![], vec![], String::new());
    let mut quoted = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' if quoted && it.peek() == Some(&'"') => {
                it.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            _ if quoted => cell.push(c),
            '"' if cell.is_empty() => quoted = true,
            ',' => row.push(std::mem::take(&mut cell)),
            '\r' if it.peek() == Some(&'\n') => {}
            '\n' => {
                row.push(std::mem::take(&mut cell));
                out.push(std::mem::take(&mut row));
            }
            _ => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        out.push(row);
    }
    out
}

/// The site a password belongs to. Only websites: entries for Android apps have no page to fill in.
fn site(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let port = match scheme.as_str() {
        "https" => ":443",
        "http" => ":80",
        _ => return None,
    };
    let host = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?.to_ascii_lowercase();
    let host = host.strip_suffix(port).unwrap_or(&host);
    // The engine stores international names in their ASCII form, which is also how browsers export them.
    let ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "-._:[]".contains(c));
    ok.then(|| format!("{scheme}://{host}/"))
}

/// Passwords in an exported file, and how many rows were skipped. None: not a password file.
pub fn read(raw: &[u8]) -> Option<(Vec<Login>, usize)> {
    let text = String::from_utf8_lossy(raw);
    let mut rows = csv(text.trim_start_matches('\u{FEFF}')).into_iter();
    let head: Vec<String> = rows.next()?.iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    let col = |names: &[&str]| names.iter().find_map(|n| head.iter().position(|h| h == n));
    // Chrome, Edge, Brave, Opera, Firefox, Safari, Bitwarden, LastPass, 1Password, KeePassXC.
    let u = col(&["url", "login_uri", "website", "web site"])?;
    let n = col(&["username", "login_username", "user name", "login name"])?;
    let p = col(&["password", "login_password"])?;
    let mut seen = std::collections::HashSet::new();
    let (mut out, mut skipped) = (vec![], 0);
    for r in rows.filter(|r| r.iter().any(|c| !c.is_empty())) {
        let get = |i: usize| r.get(i).map_or("", |s| s.as_str());
        match site(get(u)) {
            Some(site) if !get(p).is_empty() => {
                if seen.insert((site.clone(), get(n).to_string())) {
                    out.push(Login { site, user: get(n).into(), pass: get(p).into() });
                }
            }
            _ => skipped += 1,
        }
    }
    Some((out, skipped))
}

/// AES-256-GCM in the engine's format: "v10", nonce, encrypted text, tag.
fn seal(key: &[u8], text: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Security::Cryptography::*;
    let mut nonce = [0u8; 12];
    let mut tag = [0u8; 16];
    let mut out = vec![0u8; text.len()];
    unsafe {
        BCryptGenRandom(None, &mut nonce, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok().ok()?;
        let mut k = BCRYPT_KEY_HANDLE::default();
        BCryptGenerateSymmetricKey(BCRYPT_AES_GCM_ALG_HANDLE, &mut k, None, key, 0).ok().ok()?;
        let info = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: 1,
            pbNonce: nonce.as_mut_ptr(),
            cbNonce: 12,
            pbTag: tag.as_mut_ptr(),
            cbTag: 16,
            ..Default::default()
        };
        let mut n = 0;
        let r = BCryptEncrypt(k, Some(text), Some(&info as *const _ as *const _), None, Some(&mut out), &mut n, BCRYPT_FLAGS(0));
        let _ = BCryptDestroyKey(k);
        r.ok().ok()?;
    }
    Some([b"v10".as_slice(), &nonce, &out, &tag].concat())
}

/// Add the passwords to the profile in `engine` (the `EBWebView` folder). A login that is already there keeps its
/// password. Returns how many were added; None when the store cannot be used.
pub fn add(engine: &Path, list: &[Login]) -> Option<usize> {
    let file = engine.join("Default").join("Login Data");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(engine.join("Local State")).ok()?).ok()?;
    let key = crate::crx::unb64(state["os_crypt"]["encrypted_key"].as_str()?)?;
    let key = crate::store::unprotect(key.strip_prefix(b"DPAPI")?)?;
    if key.len() != 32 || !file.exists() {
        return None;
    }
    // Everything is passed as hexadecimal, so no text from the file can end up as part of the command.
    let hex = |b: &[u8]| b.iter().fold(String::from("x'"), |s, b| s + &format!("{b:02x}")) + "'";
    let count = || crate::shell::query(&file, "SELECT count(*) FROM logins", 1)?.first()?.first()?.parse::<usize>().ok();
    let before = count()?;
    let now = (crate::store::now() + 11_644_473_600) * 1_000_000; // microseconds since 1601
    for part in list.chunks(200) {
        let rows: Option<Vec<String>> = part
            .iter()
            .map(|l| Some(format!("({},{},{})", hex(l.site.as_bytes()), hex(l.user.as_bytes()), hex(&seal(&key, l.pass.as_bytes())?))))
            .collect();
        let sql = format!(
            "WITH v(s,u,p) AS (VALUES {}) INSERT OR IGNORE INTO logins (origin_url, action_url, username_element, \
             username_value, password_element, password_value, submit_element, signon_realm, date_created, \
             blacklisted_by_user, scheme, password_type, times_used, form_data, display_name, icon_url, \
             federation_url, skip_zero_click, generation_upload_status, possible_username_pairs, \
             date_password_modified) SELECT CAST(s AS TEXT), '', '', CAST(u AS TEXT), '', p, '', CAST(s AS TEXT), \
             {now}, 0, 0, 0, 0, x'', '', '', '', 0, 0, x'', {now} FROM v WHERE NOT EXISTS (SELECT 1 FROM logins l \
             WHERE l.signon_realm = CAST(s AS TEXT) AND l.username_value = CAST(u AS TEXT) AND l.blacklisted_by_user = 0)",
            rows?.join(",")
        );
        crate::shell::query(&file, &sql, 0)?;
    }
    count()?.checked_sub(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_exports() {
        let chrome = b"\xEF\xBB\xBFname,url,username,password,note\r\na,https://Contoh.test:443/login?x=1,budi,\"a,\"\"b\",\r\n\
            b,android://x@com.app/,budi,z,\r\nc,http://localhost:8080,,\"dua\nbaris\",\r\nd,https://contoh.test/lain,budi,ganda,\r\n";
        let (v, skipped) = read(chrome).unwrap();
        let got: Vec<_> = v.iter().map(|l| (l.site.as_str(), l.user.as_str(), l.pass.as_str())).collect();
        assert_eq!(got, [("https://contoh.test/", "budi", "a,\"b"), ("http://localhost:8080/", "", "dua\nbaris")]);
        assert_eq!(skipped, 1);
        assert_eq!(read(b"folder,login_uri,login_username,login_password\n,https://a.b,u,p").unwrap().0.len(), 1);
        assert!(read(b"<html></html>").is_none() && read(b"").is_none() && read(b"url,title\nhttps://a.b,x").is_none());
        assert_eq!(site("https://user:x@a.b/"), Some("https://a.b/".into()));
        assert_eq!(site("https://a'b.c/"), None);
    }

    #[test]
    fn seals_like_the_engine() {
        let a = seal(&[7; 32], b"rahasia").unwrap();
        assert!(a.starts_with(b"v10") && a.len() == 3 + 12 + 7 + 16);
        assert_ne!(a, seal(&[7; 32], b"rahasia").unwrap());
    }
}
