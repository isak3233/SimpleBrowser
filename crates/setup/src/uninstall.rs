//! Removes exactly what was installed. Folders are never deleted recursively, except the user
//! data folder when the user asked for it, and links are never followed.

use std::fs;
use std::path::{Path, PathBuf};

use crate::install::{app_running_error, remove_leftovers, unregister_all};
use crate::manifest::{MANIFEST_NAME, Manifest};
use crate::paths::{Folders, is_reparse_point, is_within, resolve, same};
use crate::registry::Root;
use crate::{APP_NAME, Error, Result, UNINSTALL_EXE, exit, process};

pub struct Plan {
    pub dir: PathBuf,
    /// Leave shortcuts and registry entries alone.
    pub no_register: bool,
    /// The user data folder, if it should go too.
    pub delete_data: Option<PathBuf>,
}

/// The installation to remove: `/D`, else the folder of the running uninstaller, else the one
/// in "Installed apps".
pub fn choose_dir(requested: Option<&Path>, own_exe: &Path, root: &Root) -> Result<PathBuf> {
    let beside = own_exe
        .parent()
        .filter(|d| Manifest::read(d).is_some())
        .map(Path::to_path_buf);
    let dir = requested
        .map(Path::to_path_buf)
        .or(beside)
        .or_else(|| crate::register::installed_dir(root));
    match dir {
        Some(dir)
            if dir.is_absolute() && !is_reparse_point(&dir) && Manifest::read(&dir).is_some() =>
        {
            Ok(resolve(&dir))
        }
        _ => Err(Error::new(
            exit::BAD_FOLDER,
            "Hittade ingen installation av SimpleBrowser att ta bort.",
        )),
    }
}

/// True if `own_exe` is the uninstaller inside `dir`, which cannot delete itself while running.
pub fn runs_from(own_exe: &Path, dir: &Path) -> bool {
    same(&resolve(own_exe), &dir.join(UNINSTALL_EXE))
}

/// Removes the installation. If `own_exe` is in the folder it is left for
/// [`crate::selfdelete`].
pub fn uninstall(plan: &Plan, own_exe: &Path, root: &Root, folders: &Folders) -> Result<()> {
    let dir = &plan.dir;
    let manifest = Manifest::read(dir).ok_or_else(|| {
        Error::new(exit::BAD_FOLDER, "Listan över installerade filer saknas.")
    })?;
    if !process::running_from(dir).is_empty() {
        return Err(app_running_error());
    }
    let own_dir_entry = runs_from(own_exe, dir);
    for name in &manifest.files {
        if own_dir_entry && name.eq_ignore_ascii_case(UNINSTALL_EXE) {
            continue;
        }
        let path = dir.join(name);
        if fs::symlink_metadata(&path).is_ok() && !path.is_dir() {
            // Stops before the list and the "Installed apps" entry go, so it can be retried.
            fs::remove_file(&path).map_err(|e| Error::io(&format!("Kunde inte ta bort {name}"), e))?;
        }
    }
    remove_leftovers(dir);
    if manifest.registered && !plan.no_register {
        unregister_all(dir, root);
    }
    let _ = fs::remove_file(dir.join(MANIFEST_NAME));
    // Only succeeds if nothing but our files was there.
    let _ = fs::remove_dir(dir);

    if let Some(data) = &plan.delete_data {
        delete_user_data(data, &folders.user_data)?;
    }
    Ok(())
}

/// Deletes the user data folder, after checking that it is exactly the expected one.
pub fn delete_user_data(data: &Path, expected: &Path) -> Result<()> {
    let refuse = || {
        Error::failed(format!(
            "Programmet är borttaget, men uppgifterna lämnades kvar eftersom mappen inte är den väntade:\n{}",
            data.display()
        ))
    };
    if !same(data, expected) || data.file_name().is_none_or(|n| n != APP_NAME) {
        return Err(refuse());
    }
    if fs::symlink_metadata(data).is_err() {
        return Ok(());
    }
    // A link here or above would delete somewhere else.
    let parent = expected.parent().ok_or_else(refuse)?;
    if is_reparse_point(data) || !is_within(&resolve(data), &resolve(parent)) {
        return Err(refuse());
    }
    remove_tree(data).map_err(|e| {
        Error::io(
            "Programmet är borttaget, men vissa uppgifter kunde inte raderas (körs en annan SimpleBrowser?)",
            e,
        )
    })
}

/// Recursive delete that removes links themselves and never enters them.
fn remove_tree(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if is_reparse_point(&path) {
            // Directory links need remove_dir, file links remove_file.
            fs::remove_dir(&path).or_else(|_| fs::remove_file(&path))?;
        } else if kind.is_dir() {
            remove_tree(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::test_dir;
    use std::process::Command;

    fn junction(link: &Path, target: &Path) {
        let ok = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok);
    }

    fn folders(user_data: PathBuf) -> Folders {
        Folders {
            windows: r"C:\Windows".into(),
            program_files: Vec::new(),
            profile: r"C:\Users\nobody".into(),
            user_data,
        }
    }

    #[test]
    fn removes_listed_files_and_nothing_else() {
        let t = test_dir("uninstall");
        let dir = t.path.join("app");
        fs::create_dir(&dir).unwrap();
        for f in ["simplebrowser.exe", "uninstall.exe", "mine.txt"] {
            fs::write(dir.join(f), "x").unwrap();
        }
        Manifest {
            files: vec!["simplebrowser.exe".into(), "uninstall.exe".into()],
            ..Default::default()
        }
        .write(&dir)
        .unwrap();
        let plan = Plan {
            dir: dir.clone(),
            no_register: true,
            delete_data: None,
        };
        let root = Root::under(r"Software\SimpleBrowser-SetupTest-unused\");
        uninstall(&plan, Path::new(r"C:\x.exe"), &root, &folders(t.path.join("d"))).unwrap();
        let left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["mine.txt"]);
    }

    #[test]
    fn deletes_data_without_following_links() {
        let t = test_dir("data");
        let data = t.path.join(APP_NAME);
        let outside = t.path.join("outside");
        fs::create_dir_all(data.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "x").unwrap();
        fs::write(data.join("sub\\history"), "x").unwrap();
        junction(&data.join("sub\\link"), &outside);
        delete_user_data(&data, &data).unwrap();
        assert!(!data.exists());
        assert!(outside.join("keep").exists());

        // The folder itself being a link, or not the expected one, is refused.
        junction(&data, &outside);
        assert!(delete_user_data(&data, &data).is_err());
        assert!(delete_user_data(&outside, &data).is_err());
        assert!(outside.join("keep").exists());
        fs::remove_dir(&data).unwrap();
    }
}
