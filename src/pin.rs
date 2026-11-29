//! Keeping the pages of the database file in memory (`[search] pin_db`).
//!
//! The file is mapped and the map is locked (`mlock`): the system never takes its pages out of the page cache, so a search does not wait for
//! the disk, however much memory the other programs of the machine want. It is what `vmtouch -l search.db` does, built in. Only the main file is
//! locked, not its WAL. Nothing is read through the map: it only holds the pages.
//!
//! The file grows with every work that is saved, so its size is looked at every minute, and when it changed the new size is locked (the old
//! lock is let go after that, so there is no moment with nothing locked). The same is done when the file is another file (its inode changed:
//! it was replaced by a restore or a `VACUUM INTO`, even with the same size): the map holds the pages of the old one. Without the right to lock that much memory (in Docker:
//! `cap_add: IPC_LOCK` and `ulimits: memlock: -1`) the server only warns, once for each reason, and tries again at the next change.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the size of the file is looked at.
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// What is locked now: the size and the inode of the file when it was mapped, and the map.
#[derive(Default)]
struct Pinned {
    len: u64,
    /// The device and the inode: the pages that are locked belong to this file, not to whatever has the name now.
    id: (u64, u64),
    #[cfg(unix)]
    map: Option<memmap2::Mmap>,
}

/// Whether the file has to be locked (again): it is not locked yet, or its size or its inode is not the one that was locked.
fn needs_pin(current: (u64, (u64, u64)), pinned: (u64, (u64, u64))) -> bool {
    current.0 > 0 && current != pinned
}

#[cfg(unix)]
fn lock_file(path: &Path) -> std::io::Result<(u64, (u64, u64), memmap2::Mmap)> {
    use std::os::unix::fs::MetadataExt;

    let file = std::fs::File::open(path)?;
    // the size and the inode of the file that is mapped (not of the name, which may be another file by now)
    let meta = file.metadata()?;
    let (len, id) = (meta.len(), (meta.dev(), meta.ino()));
    // SAFETY: the map is never read, it only holds the pages (SQLite writes the file meanwhile: that matters only to a program that reads the map)
    let map = unsafe { memmap2::Mmap::map(&file)? };
    map.lock()?;

    Ok((len, id, map))
}

#[cfg(unix)]
impl Pinned {
    /// Looks at the file and locks it if its size or its inode changed. Returns the size that is locked now when that is new.
    fn refresh(&mut self, path: &Path) -> std::io::Result<Option<u64>> {
        use std::os::unix::fs::MetadataExt;

        let meta = std::fs::metadata(path)?;
        if !needs_pin((meta.len(), (meta.dev(), meta.ino())), (self.len, self.id)) {
            return Ok(None);
        }

        let (len, id, map) = lock_file(path)?;
        // the new lock is held before the old one is let go
        self.map = Some(map);
        self.len = len;
        self.id = id;

        Ok(Some(len))
    }
}

/// What is locked now in a directory: one lock for every regular file that is there, by its path.
#[cfg(unix)]
#[derive(Default)]
struct DirPinned {
    files: std::collections::HashMap<PathBuf, Pinned>,
}

/// What one look at a directory found.
#[cfg(unix)]
#[derive(Debug, Default, PartialEq)]
struct DirLook {
    /// A file was locked, locked again or let go since the last look.
    changed: bool,
    /// The files that are locked now, and their size in MiB.
    files: usize,
    mib: u64,
    /// The first reason something could not be locked (the rest of the directory goes on).
    error: Option<String>,
}

#[cfg(unix)]
impl DirPinned {
    /// Locks every regular file of the directory that is new or whose size or inode changed, and lets go of the files that are gone.
    fn refresh(&mut self, dir: &Path) -> DirLook {
        let mut look = DirLook::default();
        let mut seen = std::collections::HashSet::new();

        match std::fs::read_dir(dir) {
            Err(e) => look.error = Some(e.to_string()),
            Ok(entries) => {
                for entry in entries.flatten() {
                    if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                        continue;
                    }
                    let path = entry.path();
                    seen.insert(path.clone());
                    match self.files.entry(path.clone()).or_default().refresh(&path) {
                        Ok(Some(_)) => look.changed = true,
                        Ok(None) => {}
                        Err(e) => {
                            look.error.get_or_insert(e.to_string());
                        }
                    }
                }
            }
        }

        // a listing that failed says nothing about the files: nothing is let go then
        if look.error.is_none() || !seen.is_empty() {
            let before = self.files.len();
            self.files.retain(|path, _| seen.contains(path));
            look.changed |= self.files.len() != before;
        }
        // a file that could not be locked has nothing locked yet (its size is 0 here): it is tried again at the next look
        look.files = self.files.values().filter(|pinned| pinned.len > 0).count();
        look.mib = self.files.values().map(|pinned| pinned.len).sum::<u64>() / (1024 * 1024);
        look
    }
}

/// Locks the files of the directory of the text index in memory for as long as the server runs.
#[cfg(unix)]
pub async fn run_dir(dir: PathBuf) {
    let mut pinned = DirPinned::default();
    let mut warned: Option<String> = None;

    loop {
        let looked_at = dir.clone();
        let moved = tokio::task::spawn_blocking(move || {
            let look = pinned.refresh(&looked_at);
            (pinned, look)
        })
        .await;

        let Ok((back, look)) = moved else {
            log::warn!("pin_index: the task that locks the files stopped");
            return;
        };
        pinned = back;

        if look.changed {
            log::info!("pin_index: {} files, {} MiB of {} are locked in memory", look.files, look.mib, dir.display());
        }
        match look.error {
            None => warned = None,
            Some(message) if warned.as_deref() != Some(message.as_str()) => {
                log::warn!(
                    "pin_index: cannot lock {} in memory ({message}); the right to lock memory is needed (Docker: cap_add IPC_LOCK and ulimits memlock -1)",
                    dir.display()
                );
                warned = Some(message);
            }
            Some(_) => {}
        }

        tokio::time::sleep(CHECK_EVERY).await;
    }
}

#[cfg(not(unix))]
pub async fn run_dir(dir: PathBuf) {
    log::warn!("pin_index: {} cannot be locked in memory on this system, only Unix can", dir.display());
}

/// Locks the file in memory for as long as the server runs.
#[cfg(unix)]
pub async fn run(path: PathBuf) {
    let mut pinned = Pinned::default();
    // the last error that was logged: the same one is not logged every minute
    let mut warned: Option<String> = None;

    loop {
        // locking reads the whole file, which takes a while: not on the threads of the server
        let looked_at = path.clone();
        let moved = tokio::task::spawn_blocking(move || {
            let result = pinned.refresh(&looked_at);
            (pinned, result)
        })
        .await;

        let Ok((back, result)) = moved else {
            log::warn!("pin_db: the task that locks the file stopped");
            return;
        };
        pinned = back;

        match result {
            Ok(Some(len)) => {
                warned = None;
                log::info!("pin_db: {} MiB of {} are locked in memory", len / (1024 * 1024), path.display());
            }
            Ok(None) => {}
            Err(e) => {
                let message = e.to_string();
                if warned.as_deref() != Some(message.as_str()) {
                    log::warn!(
                        "pin_db: cannot lock {} in memory ({message}); the right to lock memory is needed (Docker: cap_add IPC_LOCK and ulimits memlock -1)",
                        path.display()
                    );
                    warned = Some(message);
                }
            }
        }

        tokio::time::sleep(CHECK_EVERY).await;
    }
}

#[cfg(not(unix))]
pub async fn run(path: PathBuf) {
    log::warn!("pin_db: {} cannot be locked in memory on this system, only Unix can", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_locked_again_only_when_its_size_or_its_inode_changed() {
        assert!(needs_pin((100, (1, 5)), (0, (0, 0))), "not locked yet");
        assert!(needs_pin((200, (1, 5)), (100, (1, 5))), "it grew");
        assert!(needs_pin((100, (1, 6)), (100, (1, 5))), "another file with the same size");
        assert!(needs_pin((100, (2, 5)), (100, (1, 5))), "the same inode number on another device");
        assert!(!needs_pin((100, (1, 5)), (100, (1, 5))), "the same file, the same size");
        assert!(!needs_pin((0, (1, 5)), (0, (0, 0))), "an empty file has nothing to lock");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_is_locked_and_locked_again_when_it_grows() {
        let path = std::env::temp_dir().join(format!("okazuri-pin-test-{}", std::process::id()));
        std::fs::write(&path, vec![1u8; 64 * 1024]).unwrap();

        let mut pinned = Pinned::default();
        match pinned.refresh(&path) {
            Ok(first) => {
                assert_eq!(first, Some(64 * 1024));
                assert_eq!(pinned.refresh(&path).unwrap(), None, "the same size is not locked again");

                std::fs::write(&path, vec![1u8; 128 * 1024]).unwrap();
                assert_eq!(pinned.refresh(&path).unwrap(), Some(128 * 1024));

                // the file is replaced by another one of the same size (a restore): the new file is locked
                let other = path.with_extension("new");
                std::fs::write(&other, vec![2u8; 128 * 1024]).unwrap();
                std::fs::rename(&other, &path).unwrap();
                assert_eq!(pinned.refresh(&path).unwrap(), Some(128 * 1024), "another inode is locked again");
                assert_eq!(pinned.refresh(&path).unwrap(), None, "and then it is the same file");
            }
            // a machine that does not let this user lock memory (a small RLIMIT_MEMLOCK): the server only warns, which is the behavior
            Err(e) => eprintln!("mlock is not allowed here, nothing to check: {e}"),
        }

        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_locks_its_files_and_lets_the_gone_ones_go() {
        let dir = std::env::temp_dir().join(format!("okazuri-pin-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), vec![1u8; 1024 * 1024]).unwrap();
        std::fs::write(dir.join("b"), vec![2u8; 1024 * 1024]).unwrap();

        let mut pinned = DirPinned::default();
        let look = pinned.refresh(&dir);
        if let Some(e) = &look.error {
            // a machine that does not let this user lock memory: the server only warns
            eprintln!("mlock is not allowed here, nothing to check: {e}");
        } else {
            assert!(look.changed);
            assert_eq!((look.files, look.mib), (2, 2));

            std::fs::remove_file(dir.join("a")).unwrap();
            std::fs::write(dir.join("c"), vec![3u8; 1024 * 1024]).unwrap();
            let after = pinned.refresh(&dir);
            assert!(after.changed, "one file is gone and one is new");
            assert_eq!((after.files, after.mib), (2, 2));
            assert!(!pinned.files.contains_key(&dir.join("a")) && pinned.files.contains_key(&dir.join("c")));

            assert!(!pinned.refresh(&dir).changed, "the same files are not locked again");
        }

        // a directory that cannot be listed is an error and lets nothing go
        let missing = pinned.refresh(&dir.join("nothing-here"));
        assert!(missing.error.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_is_not_there_is_an_error_not_a_panic() {
        let mut pinned = Pinned::default();

        assert!(pinned.refresh(Path::new("/nonexistent/okazuri-search.db")).is_err());
    }
}
