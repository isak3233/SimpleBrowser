//! The list of what was installed. Uninstalling removes exactly these files.

use std::fs;
use std::io;
use std::path::Path;

pub const MANIFEST_NAME: &str = "install-manifest.txt";
const HEADER: &str = "SimpleBrowser install manifest 1";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    /// Shortcuts and registry entries were created.
    pub registered: bool,
    pub desktop: bool,
    /// Plain file names inside the install folder.
    pub files: Vec<String>,
}

/// A name that cannot lead out of the folder it is joined to.
pub fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

/// Temporary files are `~sb-<32 hex digits>.tmp`.
pub fn is_temp_name(name: &str) -> bool {
    name.strip_prefix("~sb-")
        .and_then(|n| n.strip_suffix(".tmp"))
        .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Manifest {
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let mut m = Self::default();
        for line in lines {
            match line.split_once('=')? {
                ("version", v) => m.version = v.into(),
                ("registered", v) => m.registered = v == "1",
                ("desktop", v) => m.desktop = v == "1",
                // A tampered list must not reach outside the folder.
                ("file", v) if is_plain_name(v) => m.files.push(v.into()),
                _ => return None,
            }
        }
        Some(m)
    }

    pub fn to_text(&self) -> String {
        let mut out = format!(
            "{HEADER}\nversion={}\nregistered={}\ndesktop={}\n",
            self.version,
            u8::from(self.registered),
            u8::from(self.desktop)
        );
        for f in &self.files {
            out.push_str("file=");
            out.push_str(f);
            out.push('\n');
        }
        out
    }

    pub fn read(dir: &Path) -> Option<Self> {
        let path = dir.join(MANIFEST_NAME);
        if fs::metadata(&path).ok()?.len() > 64 * 1024 {
            return None;
        }
        Self::parse(&fs::read_to_string(path).ok()?)
    }

    pub fn write(&self, dir: &Path) -> io::Result<()> {
        fs::write(dir.join(MANIFEST_NAME), self.to_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let m = Manifest {
            version: "1.2.3".into(),
            registered: true,
            desktop: false,
            files: vec!["simplebrowser.exe".into(), "å b.txt".into()],
        };
        assert_eq!(Manifest::parse(&m.to_text()), Some(m));
    }

    #[test]
    fn refuses_foreign_files_and_paths_that_escape() {
        assert_eq!(Manifest::parse("hello"), None);
        for name in ["..", "..\\x", "a/b", "C:\\x", "x.", ""] {
            let text = format!("{HEADER}\nfile={name}\n");
            assert_eq!(Manifest::parse(&text), None, "{name}");
        }
    }

    #[test]
    fn temp_names_are_strict() {
        assert!(is_temp_name("~sb-0123456789abcdef0123456789abcdef.tmp"));
        assert!(!is_temp_name("~sb-1.tmp"));
        assert!(!is_temp_name("notes.tmp"));
    }
}
