//! One run at a time: runs share the caches, the fonts checkout and the build output.

use anyhow::{Context, Result, bail};
use std::fs::{self, File, TryLockError};
use std::path::Path;

/// Locks `cache_root` until the returned file is dropped; fails if another run holds it.
pub fn acquire(cache_root: &Path) -> Result<File> {
    fs::create_dir_all(cache_root)
        .with_context(|| format!("can't create {}", cache_root.display()))?;
    let path = cache_root.join(".lock");
    let file = File::create(&path).with_context(|| format!("can't open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            bail!("another craft-builder is running; try again when it has finished")
        }
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("can't lock {}", path.display()))
        }
    }
}

/// Removes the private directories that killed runs left behind. Only safe while holding the lock.
pub fn remove_leftovers(cache_root: &Path) -> Result<()> {
    for entry in fs::read_dir(cache_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let stale = ["staging-", "fetch-"].iter().any(|prefix| {
            name.to_str()
                .and_then(|name| name.strip_prefix(prefix))
                .is_some_and(|pid| pid.parse::<u32>().is_ok())
        });
        if stale && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("can't remove {}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn second_run_is_refused_until_the_first_ends() {
        let tmp = TempDir::new();
        let root = tmp.join("cache");
        let first = acquire(&root).unwrap();
        assert!(acquire(&root).is_err());
        // Dropping it isn't enough: a child another test is forking may still hold a copy.
        first.unlock().unwrap();
        acquire(&root).unwrap();
    }

    #[test]
    fn only_leftover_directories_are_removed() {
        let tmp = TempDir::new();
        for name in ["staging-12", "fetch-34", "staging-mine", "target"] {
            fs::create_dir_all(tmp.join(name).join("inner")).unwrap();
        }
        remove_leftovers(&tmp).unwrap();
        let mut left: Vec<_> = fs::read_dir(&*tmp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["staging-mine", "target"]);
    }
}
