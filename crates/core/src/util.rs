use crate::error::{Error, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// A fresh directory name under the system temp folder. The name includes the
/// process id, a nanosecond timestamp and a per-process counter so concurrent
/// callers never share a scratch directory.
pub fn temp_dir(prefix: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}-{}-{stamp}-{id}", std::process::id()))
}

/// Write `contents` to `path` through a same-directory temporary file and an
/// atomic rename, so readers see either the old file or the complete new one.
///
/// The temporary file is removed when writing, syncing or renaming fails.
pub fn atomic_write(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::InvalidInput(format!("path has no parent: {}", path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| Error::io(format!("create {}", parent.display()), err))?;
    let temp = temp_path(path);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&temp)
        .map_err(|err| Error::io(format!("create {}", temp.display()), err))?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = fs::remove_file(&temp);
        return Err(Error::io(format!("write {}", temp.display()), err));
    }
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(Error::io(
            format!("rename {} -> {}", temp.display(), path.display()),
            err,
        ));
    }
    Ok(())
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.tmp.{}.{stamp}.{id}", std::process::id()))
}

pub fn remove_any(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => fs::remove_file(path)
            .map_err(|err| Error::io(format!("remove {}", path.display()), err)),
        Ok(_) => fs::remove_dir_all(path)
            .map_err(|err| Error::io(format!("remove {}", path.display()), err)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::io(format!("stat {}", path.display()), err)),
    }
}

/// Like [`remove_any`], also for folders that [`make_deletable`] is for.
pub fn remove_tree(path: &Path) -> Result<()> {
    make_deletable(path);
    remove_any(path)
}

/// Some programs make their folders read-only, as Go does with its downloads,
/// and nothing in those can be deleted.
pub fn make_deletable(path: &Path) {
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(meta) = fs::symlink_metadata(&folder) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(&folder, fs::Permissions::from_mode(mode | 0o700));
        }
        folders.extend(
            fs::read_dir(&folder)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    entry
                        .file_type()
                        .is_ok_and(|kind| kind.is_dir())
                        .then(|| entry.path())
                }),
        );
    }
}

pub fn is_symlink_to(path: &Path, target: &Path) -> bool {
    fs::read_link(path)
        .map(|current| current == target)
        .unwrap_or(false)
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if Path::new("/proc").is_dir() {
        return Path::new("/proc").join(pid.to_string()).exists();
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn copy_dir_all(source: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).map_err(|err| Error::io(format!("create {}", dest.display()), err))?;
    for entry in
        fs::read_dir(source).map_err(|err| Error::io(format!("read {}", source.display()), err))?
    {
        let entry = entry.map_err(|err| Error::io(format!("read {}", source.display()), err))?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path)
            .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
        if metadata.file_type().is_symlink() {
            let link = fs::read_link(&path)
                .map_err(|err| Error::io(format!("read link {}", path.display()), err))?;
            std::os::unix::fs::symlink(&link, &target)
                .map_err(|err| Error::io(format!("link {}", target.display()), err))?;
        } else if metadata.is_dir() {
            copy_dir_all(&path, &target)?;
        } else if metadata.is_file() {
            fs::copy(&path, &target)
                .map_err(|err| Error::io(format!("copy {}", path.display()), err))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn concurrent_atomic_writes_never_collide_on_the_temp_file() {
        let dir = temp_dir("harn-atomic-write");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("target");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let value = format!("writer-{index}\n");
                    atomic_write(&path, value.as_bytes(), 0o644).map(|()| value)
                })
            })
            .collect();
        let mut written = Vec::new();
        for handle in handles {
            written.push(handle.join().unwrap().expect("concurrent write"));
        }
        let final_value = fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(&final_value),
            "{written:?} -> {final_value:?}"
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_write_removes_its_temporary_file() {
        let dir = temp_dir("harn-atomic-fail");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        assert!(atomic_write(&target, b"x", 0o644).is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
