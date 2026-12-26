//! Browser registration and the entry in "Installed apps", for the current user only.
//! Windows does not let a program make itself the default browser; this only offers it.

use std::path::Path;

use crate::cmdline::{command, quote};
use crate::paths::same;
use crate::registry::Root;
use crate::{APP_EXE, APP_NAME, APP_VERSION, Result, UNINSTALL_EXE};

const CLIENT: &str = r"Software\Clients\StartMenuInternet\SimpleBrowser";
const REGISTERED: &str = r"Software\RegisteredApplications";
const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SimpleBrowser";
const URL_ID: &str = "SimpleBrowserURL";
const HTML_ID: &str = "SimpleBrowserHTML";
const HTML_TYPES: [&str; 3] = [".htm", ".html", ".xhtml"];

fn class(id: &str) -> String {
    format!(r"Software\Classes\{id}")
}

/// The folder of the installation that "Installed apps" knows about.
pub fn installed_dir(root: &Root) -> Option<std::path::PathBuf> {
    root.get_str(UNINSTALL, "InstallLocation").map(Into::into)
}

pub fn register_browser(root: &Root, dir: &Path) -> Result<()> {
    let exe = dir.join(APP_EXE);
    let icon = format!("{},0", exe.display());

    for (id, name, is_url) in [
        (URL_ID, "SimpleBrowser-adress", true),
        (HTML_ID, "SimpleBrowser-dokument", false),
    ] {
        let key = class(id);
        root.set_str(&key, "", name)?;
        if is_url {
            root.set_str(&key, "URL Protocol", "")?;
        }
        root.set_str(&format!(r"{key}\DefaultIcon"), "", &icon)?;
        root.set_str(
            &format!(r"{key}\shell\open\command"),
            "",
            &command(&exe, &quote("%1")),
        )?;
    }

    root.set_str(CLIENT, "", APP_NAME)?;
    root.set_str(&format!(r"{CLIENT}\DefaultIcon"), "", &icon)?;
    root.set_str(
        &format!(r"{CLIENT}\shell\open\command"),
        "",
        &command(&exe, ""),
    )?;
    let caps = format!(r"{CLIENT}\Capabilities");
    root.set_str(&caps, "ApplicationName", APP_NAME)?;
    root.set_str(
        &caps,
        "ApplicationDescription",
        "Lättviktig webbläsare för Windows 11",
    )?;
    root.set_str(&caps, "ApplicationIcon", &icon)?;
    for scheme in ["http", "https"] {
        root.set_str(&format!(r"{caps}\URLAssociations"), scheme, URL_ID)?;
    }
    for ext in HTML_TYPES {
        root.set_str(&format!(r"{caps}\FileAssociations"), ext, HTML_ID)?;
        // Lists us under "Open with" without taking over the file type.
        root.set_str(&format!(r"Software\Classes\{ext}\OpenWithProgids"), HTML_ID, "")?;
    }
    root.set_str(&format!(r"{caps}\StartMenu"), "StartMenuInternet", APP_NAME)?;
    root.set_str(REGISTERED, APP_NAME, &caps)?;
    Ok(())
}

pub fn register_uninstall(root: &Root, dir: &Path, size_bytes: u64) -> Result<()> {
    let uninstaller = dir.join(UNINSTALL_EXE);
    let location = dir.to_string_lossy();
    for (name, value) in [
        ("DisplayName", APP_NAME),
        ("DisplayVersion", APP_VERSION),
        ("Publisher", APP_NAME),
        ("DisplayIcon", &format!("{},0", dir.join(APP_EXE).display())),
        ("InstallLocation", &location),
        ("UninstallString", &command(&uninstaller, "/uninstall")),
        (
            "QuietUninstallString",
            &command(&uninstaller, "/uninstall /S"),
        ),
    ] {
        root.set_str(UNINSTALL, name, value)?;
    }
    let kilobytes = u32::try_from(size_bytes / 1024).unwrap_or(u32::MAX);
    root.set_u32(UNINSTALL, "EstimatedSize", kilobytes)?;
    root.set_u32(UNINSTALL, "NoModify", 1)?;
    root.set_u32(UNINSTALL, "NoRepair", 1)
}

/// True if the command in `key` starts the program in `dir`.
fn points_to(root: &Root, key: &str, dir: &Path) -> bool {
    let quoted = quote(&dir.join(APP_EXE).to_string_lossy()).to_lowercase();
    root.get_str(&format!(r"{key}\shell\open\command"), "")
        .is_some_and(|c| c.to_lowercase().starts_with(&quoted))
}

/// Removes what belongs to the installation in `dir`. Entries that now point somewhere else
/// (a later installation in another folder) are left alone.
pub fn unregister(root: &Root, dir: &Path) -> Result<()> {
    if points_to(root, CLIENT, dir) {
        root.delete_tree(CLIENT)?;
        root.delete_value(REGISTERED, APP_NAME)?;
    }
    for id in [URL_ID, HTML_ID] {
        let key = class(id);
        if points_to(root, &key, dir) {
            root.delete_tree(&key)?;
            if id == HTML_ID {
                for ext in HTML_TYPES {
                    root.delete_value(&format!(r"Software\Classes\{ext}\OpenWithProgids"), id)?;
                }
            }
        }
    }
    if installed_dir(root).is_some_and(|d| same(&d, dir)) {
        root.delete_tree(UNINSTALL)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes the test key even if an assertion fails.
    struct TestKey(String);

    impl Drop for TestKey {
        fn drop(&mut self) {
            let _ = Root::current_user().delete_tree(&self.0);
        }
    }

    #[test]
    fn registers_and_cleans_up_only_its_own_entries() {
        let key = TestKey(format!(
            r"Software\SimpleBrowser-SetupTest-{}",
            std::process::id()
        ));
        let root = Root::under(&format!(r"{}\", key.0));
        assert!(!root.is_real());
        let dir = Path::new(r"C:\Test dir\app");
        // Another program's value next to ours must survive.
        root.set_str(REGISTERED, "Other", "x").unwrap();

        register_browser(&root, dir).unwrap();
        register_uninstall(&root, dir, 2048 * 1024).unwrap();
        assert_eq!(installed_dir(&root).as_deref(), Some(dir));
        assert_eq!(
            root.get_str(r"Software\Classes\SimpleBrowserURL\shell\open\command", "")
                .unwrap(),
            r#""C:\Test dir\app\simplebrowser.exe" "%1""#
        );
        assert_eq!(
            root.get_str(UNINSTALL, "QuietUninstallString").unwrap(),
            r#""C:\Test dir\app\uninstall.exe" /uninstall /S"#
        );

        unregister(&root, Path::new(r"C:\Elsewhere")).unwrap();
        assert!(root.get_str(REGISTERED, APP_NAME).is_some());
        assert!(installed_dir(&root).is_some());

        unregister(&root, dir).unwrap();
        for (k, n) in [
            (CLIENT, ""),
            (REGISTERED, APP_NAME),
            (UNINSTALL, "DisplayName"),
            (r"Software\Classes\SimpleBrowserURL", ""),
            (r"Software\Classes\SimpleBrowserHTML", ""),
            (r"Software\Classes\.html\OpenWithProgids", HTML_ID),
        ] {
            assert_eq!(root.get_str(k, n), None, "{k} {n}");
        }
        assert_eq!(root.get_str(REGISTERED, "Other").as_deref(), Some("x"));
    }
}
