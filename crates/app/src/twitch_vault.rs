//! The saved twitch.tv web session, `twitch_web.bin`: JSON encrypted with DPAPI for the current
//! Windows user. Written atomically; a file that cannot be read is the same as no file.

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

const WEB: Format = Format {
    magic: b"SBTWW1\n",
    entropy: b"SimpleBrowser:twitch-web:v1",
};
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// The web session of twitch.tv: what the site's own cookies hold plus cached profile info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSaved {
    pub token: Secret,
    /// Whose it is; only ever the account's.
    pub user_id: String,
    /// A `Secret` only so that it is never printed.
    pub device_id: Option<Secret>,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

#[derive(Serialize)]
struct WebOut<'a> {
    token: &'a str,
    user_id: &'a str,
    device_id: Option<&'a str>,
    login: &'a str,
    display_name: &'a str,
    avatar_url: Option<&'a str>,
}

#[derive(Deserialize)]
struct WebIn {
    token: String,
    user_id: String,
    device_id: Option<String>,
    #[serde(default)]
    login: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    avatar_url: Option<String>,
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

pub fn save_web(path: &Path, web: &WebSaved) -> Result<(), String> {
    write_sealed(
        path,
        &WEB,
        &WebOut {
            token: web.token.expose(),
            user_id: &web.user_id,
            device_id: web.device_id.as_ref().map(Secret::expose),
            login: &web.login,
            display_name: &web.display_name,
            avatar_url: web.avatar_url.as_deref(),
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
        login: p.login,
        display_name: p.display_name,
        avatar_url: p.avatar_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sb-vault-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("twitch_web.bin")
    }

    fn sample_web() -> WebSaved {
        WebSaved {
            token: Secret::new("webs3cr3t0123456789012".into()),
            user_id: "42".into(),
            device_id: Some(Secret::new("device123".into())),
            login: "tester".into(),
            display_name: "Tester".into(),
            avatar_url: Some("https://static-cdn.jtvnw.net/t.png".into()),
        }
    }

    #[test]
    fn round_trip_is_encrypted_and_leaves_no_temporary_file() {
        let path = temp_file("web-round");
        let web = sample_web();
        save_web(&path, &web).unwrap();
        let raw = fs::read(&path).unwrap();
        for needle in [&b"webs3cr3t"[..], b"device123", b"tester"] {
            assert!(!raw.windows(needle.len()).any(|w| w == needle));
        }
        assert_eq!(load_web(&path), Some(web.clone()));
        // Replacing works, and nothing but the file itself is left.
        save_web(&path, &web).unwrap();
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn damaged_files_are_no_login() {
        let path = temp_file("web-damaged");
        assert_eq!(load_web(&path), None);
        save_web(&path, &sample_web()).unwrap();
        let good = fs::read(&path).unwrap();
        let mut flipped = good.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0xff;
        for bad in [
            Vec::new(),
            b"SBTWW1\n".to_vec(),
            b"SBTW1\n".to_vec(),
            b"{\"token\":\"plain\"}".to_vec(),
            good[..good.len() - 7].to_vec(),
            good[WEB.magic.len()..].to_vec(),
            flipped,
            vec![0x41; 200_000],
        ] {
            fs::write(&path, &bad).unwrap();
            assert_eq!(load_web(&path), None, "{} bytes", bad.len());
        }
        // Well encrypted, but not a web session.
        let mut file = WEB.magic.to_vec();
        file.extend(protect(b"[1,2,3]", WEB.entropy).unwrap());
        fs::write(&path, &file).unwrap();
        assert_eq!(load_web(&path), None);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn other_entropy_cannot_open_it() {
        let cipher = protect(b"hello", WEB.entropy).unwrap();
        assert_eq!(
            unprotect(&cipher, WEB.entropy).as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(unprotect(&cipher, b"SimpleBrowser:other:v1"), None);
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
