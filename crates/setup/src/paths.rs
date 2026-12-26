//! Which folders may be installed into.

use std::ffi::OsString;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use crate::manifest::{Manifest, is_temp_name};
use crate::{Error, Result, exit, win};

/// The system folders that decide what is allowed.
pub struct Folders {
    pub windows: PathBuf,
    pub program_files: Vec<PathBuf>,
    pub profile: PathBuf,
    /// `%LOCALAPPDATA%\SimpleBrowser`.
    pub user_data: PathBuf,
}

impl Folders {
    pub fn current() -> Result<Self> {
        use windows::Win32::UI::Shell::{
            FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_ProgramFiles,
            FOLDERID_ProgramFilesX86, FOLDERID_Windows,
        };
        Ok(Self {
            windows: win::known_folder(&FOLDERID_Windows)?,
            program_files: vec![
                win::known_folder(&FOLDERID_ProgramFiles)?,
                win::known_folder(&FOLDERID_ProgramFilesX86)?,
            ],
            profile: win::known_folder(&FOLDERID_Profile)?,
            user_data: win::known_folder(&FOLDERID_LocalAppData)?.join(crate::APP_NAME),
        })
    }
}

pub fn is_reparse_point(path: &Path) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

/// Lower-case components, so that two spellings of a Windows path compare equal.
fn key(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", d as char),
                _ => p.as_os_str().to_string_lossy().into_owned(),
            }
            .to_lowercase(),
            other => other.as_os_str().to_string_lossy().to_lowercase(),
        })
        .collect()
}

/// True if `path` is `base` or lies below it.
pub fn is_within(path: &Path, base: &Path) -> bool {
    let (path, base) = (key(path), key(base));
    path.len() >= base.len() && path[..base.len()] == base[..]
}

pub fn same(a: &Path, b: &Path) -> bool {
    key(a) == key(b)
}

/// Resolves short names and links in the part of the path that exists.
pub fn resolve(path: &Path) -> PathBuf {
    let mut rest: Vec<OsString> = Vec::new();
    let mut base = path.to_path_buf();
    loop {
        if let Ok(full) = fs::canonicalize(&base) {
            let mut out = strip_verbatim(full);
            out.extend(rest.iter().rev());
            return out;
        }
        let Some(name) = base.file_name().map(OsString::from) else {
            return path.to_path_buf();
        };
        rest.push(name);
        if !base.pop() {
            return path.to_path_buf();
        }
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(t) if t.as_bytes().get(1) == Some(&b':') => PathBuf::from(t),
        _ => path,
    }
}

fn syntax_ok(text: &str) -> bool {
    let b = text.as_bytes();
    // Only `X:\...`: no UNC, device or relative paths.
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return false;
    }
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    text[3..].trim_end_matches('\\').split('\\').all(|part| {
        let stem = part.split('.').next().unwrap_or("").to_ascii_lowercase();
        let device = RESERVED.contains(&stem.as_str())
            || (stem.len() == 4
                && (stem.starts_with("com") || stem.starts_with("lpt"))
                && stem.ends_with(|c: char| c.is_ascii_digit()));
        !part.is_empty()
            && !device
            && !part.ends_with(['.', ' '])
            && !part
                .chars()
                .any(|c| c.is_control() || "<>:\"/|?*".contains(c))
    })
}

fn bad(why: &str, dir: &Path) -> Error {
    Error::new(
        exit::BAD_FOLDER,
        format!("Mappen kan inte användas: {why}\n{}", dir.display()),
    )
}

/// Checks the folder and returns it in its resolved form.
pub fn validate(dir: &Path, folders: &Folders) -> Result<PathBuf> {
    let text = dir.to_str().ok_or_else(|| bad("ogiltiga tecken.", dir))?;
    if text.len() > 200 {
        return Err(bad("sökvägen är för lång.", dir));
    }
    if !syntax_ok(text) {
        return Err(bad(
            "ange en fullständig sökväg till en mapp, inte en hel enhet.",
            dir,
        ));
    }
    let dir = resolve(Path::new(text.trim_end_matches('\\')));
    if !syntax_ok(&dir.to_string_lossy()) {
        return Err(bad("den leder till en nätverksplats eller enhet.", &dir));
    }
    if is_within(&dir, &folders.windows) {
        return Err(bad("den ligger i Windows-mappen.", &dir));
    }
    if folders.program_files.iter().any(|p| is_within(&dir, p)) {
        return Err(bad(
            "Program Files kräver administratörsrättigheter.",
            &dir,
        ));
    }
    if is_within(&folders.profile, &dir) {
        return Err(bad("det är din användarmapp.", &dir));
    }
    if is_within(&dir, &folders.user_data) || is_within(&folders.user_data, &dir) {
        return Err(bad("där sparas dina uppgifter.", &dir));
    }
    if fs::symlink_metadata(&dir).is_ok() {
        if is_reparse_point(&dir) || !dir.is_dir() {
            return Err(bad("det är en länk eller en fil.", &dir));
        }
        if Manifest::read(&dir).is_none() && !is_empty(&dir) {
            return Err(bad(
                "den är inte tom och innehåller inte SimpleBrowser.",
                &dir,
            ));
        }
    }
    Ok(dir)
}

/// Leftovers of an interrupted installation do not count.
fn is_empty(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .into_iter()
            .all(|e| e.is_ok_and(|e| e.file_name().to_str().is_some_and(is_temp_name)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::test_dir;

    fn folders(root: &Path) -> Folders {
        Folders {
            windows: "C:\\Windows".into(),
            program_files: vec![
                "C:\\Program Files".into(),
                "C:\\Program Files (x86)".into(),
            ],
            profile: root.join("me"),
            user_data: root.join("me\\AppData\\Local\\SimpleBrowser"),
        }
    }

    #[test]
    fn rejects_dangerous_folders() {
        let t = test_dir("paths-bad");
        let f = folders(&t.path);
        let mut bad: Vec<PathBuf> = [
            "C:\\",
            "C:",
            "relative\\dir",
            "\\\\server\\share\\x",
            "\\\\?\\C:\\x",
            "C:/forward",
            "C:\\a\\..\\Windows",
            "C:\\a\\.\\b",
            "C:\\a \\b",
            "C:\\x\\nul",
            "C:\\x\\com1.txt",
            "C:\\x\\a:stream",
            "C:\\Windows",
            "c:\\windows\\System32\\x",
            "C:\\Program Files\\SimpleBrowser",
            "C:\\Program Files (x86)",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        bad.push(f.profile.clone());
        bad.push(t.path.clone());
        bad.push(f.user_data.clone());
        bad.push(f.user_data.join("app"));
        bad.push(f.user_data.parent().unwrap().to_path_buf());
        for dir in bad {
            assert!(validate(&dir, &f).is_err(), "{}", dir.display());
        }
    }

    #[test]
    fn accepts_new_empty_and_own_folders_only() {
        let t = test_dir("paths-ok");
        let f = folders(&t.path);
        let dir = t.path.join("app");
        assert!(validate(&dir, &f).is_ok(), "new");
        fs::create_dir(&dir).unwrap();
        assert!(validate(&dir, &f).is_ok(), "empty");
        fs::write(dir.join("other.txt"), "x").unwrap();
        assert!(validate(&dir, &f).is_err(), "someone else's files");
        Manifest::default().write(&dir).unwrap();
        assert!(validate(&dir, &f).is_ok(), "ours");
        assert!(validate(&dir.join("other.txt"), &f).is_err(), "a file");
    }

    #[test]
    fn within_ignores_case_and_partial_names() {
        assert!(is_within(Path::new("c:\\A\\b"), Path::new("C:\\a")));
        assert!(!is_within(Path::new("C:\\ab"), Path::new("C:\\a")));
        assert!(!is_within(Path::new("C:\\a"), Path::new("C:\\a\\b")));
    }
}
