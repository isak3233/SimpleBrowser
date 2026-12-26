//! Installs or upgrades. Either the new version is in place afterwards or the old one still is.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::manifest::{MANIFEST_NAME, Manifest, is_temp_name};
use crate::paths::{Folders, is_reparse_point, validate};
use crate::payload::Payload;
use crate::registry::Root;
use crate::transaction::Transaction;
use crate::{
    APP_VERSION, Error, Result, UNINSTALL_EXE, exit, process, register, shortcut,
};

pub struct Plan {
    /// Already validated.
    pub dir: PathBuf,
    /// Shortcuts and registry entries.
    pub register: bool,
    pub desktop: bool,
}

/// The folder to install into: `/D`, else where it is installed now, else the default.
pub fn choose_dir(requested: Option<&Path>, folders: &Folders, root: &Root) -> Result<PathBuf> {
    let dir = match requested {
        Some(dir) => dir.to_path_buf(),
        None => match register::installed_dir(root).filter(|d| Manifest::read(d).is_some()) {
            Some(dir) => dir,
            None => default_dir()?,
        },
    };
    validate(&dir, folders)
}

pub fn default_dir() -> Result<PathBuf> {
    use windows::Win32::UI::Shell::FOLDERID_LocalAppData;
    Ok(crate::win::known_folder(&FOLDERID_LocalAppData)?
        .join("Programs")
        .join(crate::APP_NAME))
}

pub fn app_running_error() -> Error {
    Error::new(
        exit::APP_RUNNING,
        "SimpleBrowser körs. Stäng programmet och försök igen.",
    )
}

/// Removes temporary files left by an interrupted run.
pub fn remove_leftovers(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_str().is_some_and(is_temp_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `progress` gets 0 to 100.
pub fn install(
    plan: &Plan,
    payload: &Payload,
    root: &Root,
    progress: &mut dyn FnMut(u32),
) -> Result<()> {
    let dir = &plan.dir;
    if !process::running_from(dir).is_empty() {
        return Err(app_running_error());
    }
    let created = !dir.exists();
    fs::create_dir_all(dir).map_err(|e| Error::io("Kunde inte skapa mappen", e))?;
    if is_reparse_point(dir) {
        return Err(Error::new(exit::BAD_FOLDER, "Mappen är en länk."));
    }
    let result = install_into(plan, payload, root, progress);
    if result.is_err() && created {
        // Only succeeds if the rollback left it empty.
        let _ = fs::remove_dir(dir);
    }
    result
}

fn install_into(
    plan: &Plan,
    payload: &Payload,
    root: &Root,
    progress: &mut dyn FnMut(u32),
) -> Result<()> {
    let dir = &plan.dir;
    remove_leftovers(dir);
    let old = Manifest::read(dir);
    let old_files = old.as_ref().map(|m| m.files.clone()).unwrap_or_default();

    let mut files: Vec<String> = payload.entries.iter().map(|e| e.name.clone()).collect();
    files.push(UNINSTALL_EXE.into());
    let obsolete: Vec<String> = old_files
        .into_iter()
        .filter(|f| !files.iter().any(|n| n.eq_ignore_ascii_case(f)))
        .collect();

    let mut manifest = Manifest {
        version: APP_VERSION.into(),
        // /noregister over a normal installation must not make uninstall forget its entries.
        registered: plan.register || old.as_ref().is_some_and(|m| m.registered),
        desktop: if plan.register {
            plan.desktop
        } else {
            old.as_ref().is_some_and(|m| m.desktop)
        },
        files: files.clone(),
    };
    manifest.files.extend(obsolete.iter().cloned());

    let mut tx = Transaction::new(dir);
    let write = |e| Error::io("Kunde inte skriva i mappen", e);
    // The manifest goes first: after a crash half way the folder is still recognised as ours.
    tx.stage(MANIFEST_NAME)?
        .write_all(manifest.to_text().as_bytes())
        .map_err(write)?;

    let total = payload.total_size().max(1);
    let mut done = 0;
    for entry in &payload.entries {
        let mut file = tx.stage(&entry.name)?;
        payload.extract(entry, &mut file, &mut |n| {
            done += n;
            progress((done * 95 / total) as u32);
        })?;
        file.sync_all().map_err(write)?;
    }
    let mut uninstaller = tx.stage(UNINSTALL_EXE)?;
    payload.copy_stub(&mut uninstaller)?;
    uninstaller.sync_all().map_err(write)?;
    drop(uninstaller);

    if !process::running_from(dir).is_empty() {
        return Err(app_running_error());
    }
    tx.apply()?;
    progress(97);

    if plan.register {
        let size = payload.total_size() + payload.stub_len;
        if let Err(err) = register_all(plan, root, size) {
            // A new installation is undone completely; an upgrade keeps the old entries.
            if old.is_none() {
                unregister_all(dir, root);
            }
            return Err(err);
        }
    }
    tx.commit();

    manifest.files = files;
    for name in obsolete {
        let path = dir.join(&name);
        if fs::remove_file(&path).is_err() && path.exists() {
            manifest.files.push(name);
        }
    }
    manifest.write(dir).map_err(write)?;
    progress(100);
    Ok(())
}

fn register_all(plan: &Plan, root: &Root, size: u64) -> Result<()> {
    register::register_browser(root, &plan.dir)?;
    register::register_uninstall(root, &plan.dir, size)?;
    // Shortcuts and the shell notification belong to the real user profile, not to tests.
    if root.is_real() {
        shortcut::create(&shortcut::start_menu()?, &plan.dir)?;
        let desktop = shortcut::desktop()?;
        if plan.desktop {
            shortcut::create(&desktop, &plan.dir)?;
        } else {
            shortcut::remove(&desktop, &plan.dir);
        }
        notify_associations();
    }
    Ok(())
}

pub fn unregister_all(dir: &Path, root: &Root) {
    let _ = register::unregister(root, dir);
    if root.is_real() {
        for path in [shortcut::start_menu(), shortcut::desktop()]
            .into_iter()
            .flatten()
        {
            shortcut::remove(&path, dir);
        }
        notify_associations();
    }
}

fn notify_associations() {
    use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    // SAFETY: no item arguments for this event.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::tests::fake_setup;
    use crate::win::test_dir;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    fn payload(dir: &Path, name: &str, files: &[(&str, &[u8])]) -> Payload {
        let path = dir.join(name);
        fake_setup(&path, b"MZstub", files);
        Payload::open(&path).unwrap().unwrap()
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn installs_upgrades_and_rolls_back() {
        let t = test_dir("install");
        let plan = Plan {
            dir: t.path.join("app"),
            register: false,
            desktop: false,
        };
        let root = Root::under(r"Software\SimpleBrowser-SetupTest-unused\");
        let v1 = payload(
            &t.path,
            "v1.exe",
            &[("simplebrowser.exe", b"one"), ("old.txt", b"x")],
        );
        install(&plan, &v1, &root, &mut |_| {}).unwrap();
        assert_eq!(
            listing(&plan.dir),
            [
                "install-manifest.txt",
                "old.txt",
                "simplebrowser.exe",
                "uninstall.exe"
            ]
        );
        assert_eq!(fs::read(plan.dir.join("uninstall.exe")).unwrap(), b"MZstub");

        let v2 = payload(
            &t.path,
            "v2.exe",
            &[("simplebrowser.exe", b"two"), ("new.txt", b"y")],
        );
        // A locked file makes the upgrade fail and everything stays as it was.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(plan.dir.join("uninstall.exe"))
            .unwrap();
        assert!(install(&plan, &v2, &root, &mut |_| {}).is_err());
        drop(lock);
        assert_eq!(listing(&plan.dir).len(), 4);
        assert_eq!(fs::read(plan.dir.join("simplebrowser.exe")).unwrap(), b"one");
        assert!(Manifest::read(&plan.dir).unwrap().files.contains(&"old.txt".into()));

        install(&plan, &v2, &root, &mut |_| {}).unwrap();
        assert_eq!(fs::read(plan.dir.join("simplebrowser.exe")).unwrap(), b"two");
        assert_eq!(
            listing(&plan.dir),
            [
                "install-manifest.txt",
                "new.txt",
                "simplebrowser.exe",
                "uninstall.exe"
            ]
        );
    }

    #[test]
    fn a_failed_first_installation_leaves_nothing() {
        let t = test_dir("install-fail");
        let p = payload(&t.path, "v1.exe", &[("simplebrowser.exe", b"one")]);
        let mut bad = p;
        bad.entries[0].sha256 = [0; 32];
        let plan = Plan {
            dir: t.path.join("app"),
            register: false,
            desktop: false,
        };
        let root = Root::under(r"Software\SimpleBrowser-SetupTest-unused\");
        assert!(install(&plan, &bad, &root, &mut |_| {}).is_err());
        assert!(!plan.dir.exists());
    }
}
