//! Replaces a set of files so that either all of them change or none does.
//!
//! New content is first written to unpredictable temporary names in the same folder. `apply`
//! then renames each old file aside and the new one into place (each rename is atomic). Until
//! `commit`, dropping the transaction puts the old files back.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::{Error, Result, win};

struct Staged {
    temp: PathBuf,
    target: PathBuf,
    /// Where the previous file went, if there was one.
    backup: Option<PathBuf>,
    moved: bool,
}

pub struct Transaction {
    dir: PathBuf,
    staged: Vec<Staged>,
    committed: bool,
}

pub fn temp_path(dir: &Path) -> Result<PathBuf> {
    Ok(dir.join(format!("~sb-{}.tmp", win::random_hex()?)))
}

impl Transaction {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            staged: Vec::new(),
            committed: false,
        }
    }

    /// Creates the temporary file for `name`. Files are applied in the order they are staged.
    pub fn stage(&mut self, name: &str) -> Result<File> {
        let temp = temp_path(&self.dir)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| Error::io("Kunde inte skriva i mappen", e))?;
        self.staged.push(Staged {
            temp,
            target: self.dir.join(name),
            backup: None,
            moved: false,
        });
        Ok(file)
    }

    pub fn apply(&mut self) -> Result<()> {
        for s in &mut self.staged {
            let fail = |e| {
                let name = s.target.file_name().unwrap_or_default().to_string_lossy();
                Error::io(&format!("Kunde inte byta ut {name}"), e)
            };
            if fs::symlink_metadata(&s.target).is_ok() {
                // A folder or link with this name is not something we installed.
                if s.target.is_dir() || crate::paths::is_reparse_point(&s.target) {
                    return Err(Error::failed(format!(
                        "I vägen för installationen: {}",
                        s.target.display()
                    )));
                }
                let backup = temp_path(&self.dir)?;
                fs::rename(&s.target, &backup).map_err(fail)?;
                s.backup = Some(backup);
            }
            fs::rename(&s.temp, &s.target).map_err(fail)?;
            s.moved = true;
        }
        Ok(())
    }

    /// Keeps the new files and removes the old ones.
    pub fn commit(mut self) {
        self.committed = true;
        for s in &self.staged {
            if let Some(backup) = &s.backup {
                // A file still in use stays under its temporary name until the next run.
                let _ = fs::remove_file(backup);
            }
        }
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for s in self.staged.iter().rev() {
            if s.moved {
                let _ = fs::remove_file(&s.target);
            }
            if let Some(backup) = &s.backup {
                let _ = fs::rename(backup, &s.target);
            }
            let _ = fs::remove_file(&s.temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::test_dir;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    fn stage(tx: &mut Transaction, name: &str, text: &str) {
        tx.stage(name).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn commit_replaces_and_drop_restores() {
        let t = test_dir("tx");
        fs::write(t.path.join("a"), "old a").unwrap();

        let mut tx = Transaction::new(&t.path);
        stage(&mut tx, "a", "new a");
        stage(&mut tx, "b", "new b");
        tx.apply().unwrap();
        assert_eq!(fs::read_to_string(t.path.join("a")).unwrap(), "new a");
        drop(tx);
        assert_eq!(names(&t.path), ["a"]);
        assert_eq!(fs::read_to_string(t.path.join("a")).unwrap(), "old a");

        let mut tx = Transaction::new(&t.path);
        stage(&mut tx, "a", "newer");
        tx.apply().unwrap();
        tx.commit();
        assert_eq!(names(&t.path), ["a"]);
        assert_eq!(fs::read_to_string(t.path.join("a")).unwrap(), "newer");
    }

    #[test]
    fn a_locked_file_rolls_back_the_ones_already_replaced() {
        let t = test_dir("tx-locked");
        fs::write(t.path.join("a"), "old a").unwrap();
        fs::write(t.path.join("b"), "old b").unwrap();
        // Share mode 0: the file cannot be renamed, like one held by another program.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(t.path.join("b"))
            .unwrap();
        let mut tx = Transaction::new(&t.path);
        stage(&mut tx, "a", "new a");
        stage(&mut tx, "b", "new b");
        assert!(tx.apply().is_err());
        drop(tx);
        drop(lock);
        assert_eq!(names(&t.path), ["a", "b"]);
        assert_eq!(fs::read_to_string(t.path.join("a")).unwrap(), "old a");
        assert_eq!(fs::read_to_string(t.path.join("b")).unwrap(), "old b");
    }
}
