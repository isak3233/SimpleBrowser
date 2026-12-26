//! The saved Twitch login, `twitch_account.bin`, and the twitch.tv web session of the same user,
//! `twitch_web.bin`: JSON encrypted with DPAPI for the current Windows user. Written atomically; a
//! file that cannot be read is the same as no file.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_core::PCWSTR;

use crate::twitch_login::{Secret, wipe};

/// One kind of file. The entropy binds the encrypted data to this use of it, so that one file
/// cannot stand in for the other.
struct Format {
    magic: &'static [u8],
    entropy: &'static [u8],
}

const ACCOUNT: Format = Format {
    magic: b"SBTW1\n",
    entropy: b"SimpleBrowser:twitch-account:v1",
};
const WEB: Format = Format {
    magic: b"SBTWW1\n",
    entropy: b"SimpleBrowser:twitch-web:v1",
};
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// What is remembered about a login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The application the token was issued to.
    pub client_id: String,
    pub token: Secret,
    pub user_id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    /// 0 when unknown.
    pub expires_at_unix: i64,
}

/// The web session of twitch.tv: what the site's own cookies hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSaved {
    pub token: Secret,
    /// Whose it is; only ever the account's.
    pub user_id: String,
    /// A `Secret` only so that it is never printed.
    pub device_id: Option<Secret>,
}

#[derive(Serialize)]
struct WebOut<'a> {
    token: &'a str,
    user_id: &'a str,
    device_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct WebIn {
    token: String,
    user_id: String,
    device_id: Option<String>,
}

#[derive(Serialize)]
struct Out<'a> {
    client_id: &'a str,
    token: &'a str,
    user_id: &'a str,
    login: &'a str,
    display_name: &'a str,
    avatar_url: Option<&'a str>,
    expires_at_unix: i64,
}

#[derive(Deserialize)]
struct In {
    client_id: String,
    token: String,
    user_id: String,
    login: String,
    display_name: String,
    avatar_url: Option<String>,
    expires_at_unix: i64,
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copies a DPAPI result out, zeroes the system's copy and frees it.
///
/// # Safety
/// `out` must be a blob that DPAPI has just filled in.
unsafe fn take_blob(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if out.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: DPAPI says these many bytes are there, and they are ours until `LocalFree`.
    unsafe {
        let data = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let copy = data.to_vec();
        wipe(data);
        LocalFree(Some(HLOCAL(out.pbData.cast())));
        copy
    }
}

fn protect(plain: &[u8], entropy: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the input blobs only point into slices that outlive the call, which reads them.
    unsafe {
        CryptProtectData(
            &blob(plain),
            PCWSTR::null(),
            Some(&blob(entropy)),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .ok()?;
        Some(take_blob(out))
    }
}

fn unprotect(cipher: &[u8], entropy: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`.
    unsafe {
        CryptUnprotectData(
            &blob(cipher),
            None,
            Some(&blob(entropy)),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .ok()?;
        Some(take_blob(out))
    }
}

/// Writes through a temporary file, so the old content stays until the new one is complete.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    let result = fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_sealed(path: &Path, format: &Format, value: &impl Serialize) -> Result<(), String> {
    // Large enough not to grow, which would leave a copy of the token behind.
    let mut plain = Vec::with_capacity(8 * 1024);
    serde_json::to_writer(&mut plain, value).map_err(|_| "serialisering".to_string())?;
    let cipher = protect(&plain, format.entropy);
    wipe(&mut plain);
    let mut file = format.magic.to_vec();
    file.extend(cipher.ok_or_else(|| "kryptering".to_string())?);
    write_atomically(path, &file).map_err(|e| e.to_string())
}

fn read_sealed<T: DeserializeOwned>(path: &Path, format: &Format) -> Option<T> {
    let mut file = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES)
        .read_to_end(&mut file)
        .ok()?;
    let mut plain = unprotect(file.strip_prefix(format.magic)?, format.entropy)?;
    let parsed: Option<T> = serde_json::from_slice(&plain).ok();
    wipe(&mut plain);
    parsed
}

pub fn save(path: &Path, saved: &Saved) -> Result<(), String> {
    write_sealed(
        path,
        &ACCOUNT,
        &Out {
            client_id: &saved.client_id,
            token: saved.token.expose(),
            user_id: &saved.user_id,
            login: &saved.login,
            display_name: &saved.display_name,
            avatar_url: saved.avatar_url.as_deref(),
            expires_at_unix: saved.expires_at_unix,
        },
    )
}

pub fn load(path: &Path) -> Option<Saved> {
    let p: In = read_sealed(path, &ACCOUNT)?;
    let token = Secret::new(p.token);
    if token.expose().is_empty() || p.client_id.is_empty() || p.user_id.is_empty() {
        return None;
    }
    Some(Saved {
        client_id: p.client_id,
        token,
        user_id: p.user_id,
        login: p.login,
        display_name: p.display_name,
        avatar_url: p.avatar_url,
        expires_at_unix: p.expires_at_unix,
    })
}

pub fn save_web(path: &Path, web: &WebSaved) -> Result<(), String> {
    write_sealed(
        path,
        &WEB,
        &WebOut {
            token: web.token.expose(),
            user_id: &web.user_id,
            device_id: web.device_id.as_ref().map(Secret::expose),
        },
    )
}

pub fn load_web(path: &Path) -> Option<WebSaved> {
    let p: WebIn = read_sealed(path, &WEB)?;
    let token = Secret::new(p.token);
    if token.expose().is_empty() || p.user_id.is_empty() {
        return None;
    }
    Some(WebSaved {
        token,
        user_id: p.user_id,
        device_id: p.device_id.map(Secret::new),
    })
}

/// The web session if it belongs to `user_id`. One that belongs to someone else, or to no login at
/// all, is a token nobody should keep: it is deleted unless `read_only`.
pub fn load_web_for(path: &Path, user_id: Option<&str>, read_only: bool) -> Option<WebSaved> {
    let web = load_web(path)?;
    if user_id == Some(web.user_id.as_str()) {
        return Some(web);
    }
    if !read_only {
        let _ = fs::remove_file(path);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sb-vault-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("twitch_account.bin")
    }

    fn sample() -> Saved {
        Saved {
            client_id: "abcdefghij1234567890".into(),
            token: Secret::new("s3cr3ttoken0123456789".into()),
            user_id: "42".into(),
            login: "tester".into(),
            display_name: "Tester".into(),
            avatar_url: None,
            expires_at_unix: 1_900_000_000,
        }
    }

    #[test]
    fn round_trip_is_encrypted_and_leaves_no_temporary_file() {
        let path = temp_file("round");
        save(&path, &sample()).unwrap();
        let raw = fs::read(&path).unwrap();
        let contains = |needle: &[u8]| raw.windows(needle.len()).any(|w| w == needle);
        assert!(!contains(b"s3cr3ttoken"));
        assert!(!contains(b"tester"));
        assert_eq!(load(&path), Some(sample()));
        // Replacing works, and nothing but the file itself is left.
        save(&path, &sample()).unwrap();
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn web_session_round_trip_and_other_users() {
        let path = temp_file("web");
        let web = WebSaved {
            token: Secret::new("webs3cr3t0123456789012".into()),
            user_id: "42".into(),
            device_id: Some(Secret::new("device123".into())),
        };
        save_web(&path, &web).unwrap();
        let raw = fs::read(&path).unwrap();
        for needle in [&b"webs3cr3t"[..], b"device123"] {
            assert!(!raw.windows(needle.len()).any(|w| w == needle));
        }
        assert_eq!(load_web(&path), Some(web.clone()));
        // Neither kind of file is read as the other.
        assert_eq!(load(&path), None);
        assert_eq!(load_web_for(&path, Some("42"), false), Some(web.clone()));
        // Read-only mode ignores another user's session but leaves the file.
        assert_eq!(load_web_for(&path, Some("43"), true), None);
        assert!(path.exists());
        assert_eq!(load_web_for(&path, Some("43"), false), None);
        assert!(!path.exists());
        save_web(&path, &web).unwrap();
        assert_eq!(load_web_for(&path, None, false), None);
        assert!(!path.exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn damaged_files_are_no_login() {
        let path = temp_file("damaged");
        assert_eq!(load(&path), None);
        save(&path, &sample()).unwrap();
        let good = fs::read(&path).unwrap();
        let mut flipped = good.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0xff;
        for bad in [
            Vec::new(),
            b"SBTW1\n".to_vec(),
            b"{\"token\":\"plain\"}".to_vec(),
            good[..good.len() - 7].to_vec(),
            good[ACCOUNT.magic.len()..].to_vec(),
            flipped,
            vec![0x41; 200_000],
        ] {
            fs::write(&path, &bad).unwrap();
            assert_eq!(load(&path), None, "{} bytes", bad.len());
        }
        // Well encrypted, but not an account.
        let mut file = ACCOUNT.magic.to_vec();
        file.extend(protect(b"[1,2,3]", ACCOUNT.entropy).unwrap());
        fs::write(&path, &file).unwrap();
        assert_eq!(load(&path), None);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn other_entropy_cannot_open_it() {
        let cipher = protect(b"hello", ACCOUNT.entropy).unwrap();
        assert_eq!(
            unprotect(&cipher, ACCOUNT.entropy).as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(unprotect(&cipher, WEB.entropy), None);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        let without = unsafe {
            CryptUnprotectData(
                &blob(&cipher),
                None,
                Some(&blob(b"other")),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        assert!(without.is_err());
    }
}
