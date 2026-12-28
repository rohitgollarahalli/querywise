// src/db/fsutil.rs
//
// Shared helpers for writing sensitive on-disk state (query history and
// bookmarks) atomically and with private permissions on Unix.

use std::io::Result;
use std::path::{Path, PathBuf};

/// Write `data` to `path` atomically (temp file, then rename), readable only
/// by the current user on Unix since saved queries can contain secrets.
pub(crate) fn write_private(path: &Path, data: &str) -> Result<()> {
    // Unique per process so two running instances do not share a temp file.
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);

    let result = write_temp(&tmp, data).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Describe where a JSON file failed to parse, without quoting it. serde's own
/// message can include the offending value (for example a saved query), and
/// these warnings are shown on screen.
pub(crate) fn parse_error_location(e: &serde_json::Error) -> String {
    format!(
        "could not parse at line {}, column {}",
        e.line(),
        e.column()
    )
}

/// What `set_aside_corrupt` did.
#[derive(Debug)]
pub(crate) enum SetAside {
    /// The corrupt file was moved to this backup path.
    Moved(PathBuf),
    /// The file no longer matches the bytes that failed to parse, or is no
    /// longer the file we read: another instance replaced it. It was left
    /// alone and nothing was kept.
    Changed,
    /// The file is already gone (another instance moved it aside first).
    Gone,
}

/// Move an unreadable data file to `<name>.corrupt-<timestamp>` so a later
/// save cannot destroy it. `expected` are the bytes that failed to parse; only
/// those bytes are ever set aside, so a file another instance has fixed or
/// replaced since we read it is left alone (`SetAside::Changed`).
///
/// Never reuses a name: a second corrupt file in the same second gets a `-1`,
/// `-2`, ... suffix. The name is claimed atomically, so two running instances
/// cannot pick the same backup: with a hard link (fails if the name is taken)
/// or, where hard links are not available, by creating the backup with
/// `create_new` and copying `expected` into it. Neither can replace an
/// existing backup, on any platform.
///
/// Just before removing the original, `path` is checked to still be the file
/// we backed up: same device and inode on Unix (the hard link shares the
/// inode, the copy route records it when it reads), and on other platforms
/// the closest available check, file length and modification time. If another
/// instance has renamed a new file over `path` by then, it is left alone, our
/// backup is deleted (the replaced bytes are not worth keeping) and the result
/// is `SetAside::Changed`.
///
/// This narrows a race, it does not close it: another instance can still
/// replace the file between that check and the removal, and the removal then
/// deletes its new file. Closing it needs a lock shared by all instances,
/// which we do not have.
///
/// Permissions: the copy gets mode 0600. The hard-link backup is the original
/// file under a second name, so it keeps the original's mode (we do not chmod
/// an inode the other name also uses).
pub(crate) fn set_aside_corrupt(path: &Path, expected: &[u8]) -> Result<SetAside> {
    set_aside_with(path, expected, true)
}

/// Identity of a file, to tell whether `path` was replaced.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct FileId {
    /// dev+ino, plus size and mtime so a freed inode reused by a new file
    /// does not compare equal.
    #[cfg(unix)]
    dev_ino: (u64, u64, u64, i64, i64),
    #[cfg(not(unix))]
    len_mtime: (u64, Option<std::time::SystemTime>),
}

impl FileId {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev_ino: (
                    meta.dev(),
                    meta.ino(),
                    meta.size(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                ),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len_mtime: (meta.len(), meta.modified().ok()),
            }
        }
    }
}

fn set_aside_with(path: &Path, expected: &[u8], use_link: bool) -> Result<SetAside> {
    let stamp = jiff::Timestamp::now().strftime("%Y%m%d%H%M%S").to_string();
    set_aside_inner(path, expected, use_link, &stamp, &|| {}, &|p| {
        std::fs::remove_file(p)
    })
}

fn set_aside_inner(
    path: &Path,
    expected: &[u8],
    mut use_link: bool,
    stamp: &str,
    before_check: &dyn Fn(),
    remove: &dyn Fn(&Path) -> Result<()>,
) -> Result<SetAside> {
    use std::io::ErrorKind;
    for n in 0u32.. {
        let mut name = path.as_os_str().to_owned();
        name.push(if n == 0 {
            format!(".corrupt-{}", stamp)
        } else {
            format!(".corrupt-{}-{}", stamp, n)
        });
        let backup = PathBuf::from(name);

        if use_link {
            match std::fs::hard_link(path, &backup) {
                Ok(()) => {
                    // The link holds whatever the file held when we linked.
                    // If that is not what failed to parse, undo.
                    let linked = std::fs::read(&backup)
                        .and_then(|bytes| Ok((bytes, std::fs::metadata(&backup)?)));
                    match linked {
                        Ok((bytes, meta)) if bytes == expected => {
                            return finish(path, backup, FileId::of(&meta), before_check, remove);
                        }
                        Ok(_) => {
                            let _ = std::fs::remove_file(&backup);
                            return Ok(SetAside::Changed);
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&backup);
                            return Err(e);
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SetAside::Gone),
                // Not supported on this file system, or not allowed: copy.
                Err(_) => use_link = false,
            }
        }

        // Read through one handle so the id is that of the bytes we compare.
        let read = std::fs::File::open(path).and_then(|mut f| {
            use std::io::Read;
            let id = FileId::of(&f.metadata()?);
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)?;
            Ok((bytes, id))
        });
        let original_id = match read {
            Ok((bytes, id)) if bytes == expected => id,
            Ok(_) => return Ok(SetAside::Changed),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SetAside::Gone),
            Err(e) => return Err(e),
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&backup) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        use std::io::Write;
        if let Err(e) = file.write_all(expected).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&backup);
            return Err(e);
        }
        drop(file);
        return finish(path, backup, original_id, before_check, remove);
    }
    unreachable!("the suffix counter does not run out")
}

/// Remove the original now that `backup` holds its bytes, unless `path` has
/// been replaced by a different file since `original` was identified.
fn finish(
    path: &Path,
    backup: PathBuf,
    original: FileId,
    before_check: &dyn Fn(),
    remove: &dyn Fn(&Path) -> Result<()>,
) -> Result<SetAside> {
    before_check();
    match std::fs::metadata(path) {
        Ok(meta) if FileId::of(&meta) == original => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&backup);
            return Ok(SetAside::Changed);
        }
        // Already moved aside by another instance; our backup holds the bytes.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SetAside::Moved(backup)),
        Err(e) => {
            let _ = std::fs::remove_file(&backup);
            return Err(e);
        }
    }
    match remove(path) {
        Ok(()) => Ok(SetAside::Moved(backup)),
        // Another instance moved the same file aside first; our backup still
        // holds the bytes, so the file is safe either way.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SetAside::Moved(backup)),
        Err(e) => {
            // Could not remove the original: drop the backup we just made so
            // repeated launches do not pile up copies.
            let _ = std::fs::remove_file(&backup);
            Err(e)
        }
    }
}

fn write_temp(tmp: &Path, data: &str) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(tmp)?;
    #[cfg(unix)]
    {
        // `mode` only applies when the file is created; a leftover temp file
        // from a crash could be wider.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_file(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qw-fsutil-{}-{}-{}",
            name,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.json")
    }

    #[test]
    fn writes_data_and_leaves_no_temp_file() {
        let path = temp_file("data");
        write_private(&path, "[]").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn failed_rename_removes_its_temp_file() {
        let path = temp_file("fails");
        // Renaming a file over a directory fails, after the temp file exists.
        std::fs::create_dir(&path).unwrap();
        assert!(write_private(&path, "[]").is_err());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_file_has_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("mode");
        write_private(&path, "[]").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn leftover_wide_temp_file_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("wide");
        let mut tmp_name = path.as_os_str().to_owned();
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp_name);
        std::fs::write(&tmp, "leftover").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o666)).unwrap();

        write_private(&path, "[]").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "leftover temp file must be tightened");
        assert!(
            !tmp.exists(),
            "leftover temp file must be consumed by rename"
        );
    }

    fn backups_in(path: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .map(|e| e.path())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn set_aside_moves_matching_file() {
        let path = temp_file("aside");
        std::fs::write(&path, b"bad").unwrap();
        let out = set_aside_corrupt(&path, b"bad").unwrap();
        let SetAside::Moved(backup) = out else {
            panic!("expected Moved, got {out:?}");
        };
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"bad");
    }

    #[test]
    fn set_aside_leaves_a_file_that_changed_since_the_read() {
        let path = temp_file("changed");
        std::fs::write(&path, b"valid now").unwrap();
        let out = set_aside_corrupt(&path, b"old corrupt bytes").unwrap();
        assert!(matches!(out, SetAside::Changed), "{out:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"valid now");
        assert!(backups_in(&path).is_empty(), "no backup link may be left");
    }

    #[test]
    fn set_aside_of_a_missing_file_is_already_handled() {
        let path = temp_file("gone");
        let out = set_aside_corrupt(&path, b"bad").unwrap();
        assert!(matches!(out, SetAside::Gone), "{out:?}");
        assert!(backups_in(&path).is_empty());
    }

    #[test]
    fn fallback_copies_without_clobbering() {
        let path = temp_file("fallback");
        std::fs::write(&path, b"bad").unwrap();
        let out = set_aside_with(&path, b"bad", false).unwrap();
        let SetAside::Moved(backup) = out else {
            panic!("expected Moved, got {out:?}");
        };
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"bad");
    }

    #[test]
    fn fallback_takes_the_next_suffix_and_keeps_existing_backups() {
        let path = temp_file("fallback-suffix");
        let stamp_glob = |p: &Path| backups_in(p);
        std::fs::write(&path, b"one").unwrap();
        set_aside_with(&path, b"one", false).unwrap();
        std::fs::write(&path, b"two").unwrap();
        set_aside_with(&path, b"two", false).unwrap();
        let mut contents: Vec<Vec<u8>> = stamp_glob(&path)
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents, vec![b"one".to_vec(), b"two".to_vec()]);
    }

    #[test]
    fn fallback_leaves_a_file_that_changed_since_the_read() {
        let path = temp_file("fallback-changed");
        std::fs::write(&path, b"valid now").unwrap();
        let out = set_aside_with(&path, b"stale", false).unwrap();
        assert!(matches!(out, SetAside::Changed), "{out:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"valid now");
        assert!(backups_in(&path).is_empty());
    }

    #[test]
    fn taken_backup_name_gets_a_numeric_suffix() {
        for use_link in [true, false] {
            let path = temp_file("suffix");
            let taken = [
                (".corrupt-20260101000000", &b"first"[..]),
                (".corrupt-20260101000000-1", &b"second"[..]),
            ];
            for (suffix, data) in taken {
                let mut name = path.as_os_str().to_owned();
                name.push(suffix);
                std::fs::write(PathBuf::from(name), data).unwrap();
            }
            std::fs::write(&path, b"third").unwrap();
            let out = set_aside_inner(&path, b"third", use_link, "20260101000000", &|| {}, &|p| {
                std::fs::remove_file(p)
            })
            .unwrap();
            let SetAside::Moved(b) = out else {
                panic!("expected Moved");
            };
            assert!(b.to_string_lossy().ends_with(".corrupt-20260101000000-2"));
            assert_eq!(std::fs::read(&b).unwrap(), b"third");
            // The earlier backups are untouched.
            let all = backups_in(&path);
            assert_eq!(all.len(), 3);
            assert_eq!(std::fs::read(&all[0]).unwrap(), b"first");
            assert_eq!(std::fs::read(&all[1]).unwrap(), b"second");
        }
    }

    #[test]
    fn a_file_swapped_in_before_the_removal_is_left_alone() {
        for use_link in [true, false] {
            let path = temp_file("swap");
            std::fs::write(&path, b"bad").unwrap();
            // Another instance renames a new valid file over `path` after we
            // backed up the corrupt one.
            let swap = || {
                let mut other = path.as_os_str().to_owned();
                other.push(".other.tmp");
                let other = PathBuf::from(other);
                std::fs::write(&other, b"[]").unwrap();
                std::fs::rename(&other, &path).unwrap();
            };
            let out = set_aside_inner(&path, b"bad", use_link, "20260101000000", &swap, &|p| {
                std::fs::remove_file(p)
            })
            .unwrap();
            assert!(
                matches!(out, SetAside::Changed),
                "use_link={use_link}: {out:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"[]");
            assert!(backups_in(&path).is_empty(), "use_link={use_link}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn link_backup_keeps_the_original_mode_and_copy_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for (use_link, want) in [(true, 0o644), (false, 0o600)] {
            let path = temp_file("modes");
            std::fs::write(&path, b"bad").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let SetAside::Moved(b) = set_aside_with(&path, b"bad", use_link).unwrap() else {
                panic!("expected Moved");
            };
            assert_eq!(mode(&b), want, "use_link={use_link}");
        }
    }

    #[test]
    fn failed_remove_of_the_original_deletes_the_new_backup() {
        // A closure stands in for the removal failing (for example a
        // read-only directory, where the link itself could not be made).
        for use_link in [true, false] {
            let path = temp_file("noremove");
            std::fs::write(&path, b"bad").unwrap();
            let out = set_aside_inner(&path, b"bad", use_link, "20260101000000", &|| {}, &|_| {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            });
            assert_eq!(
                out.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"bad");
            assert!(backups_in(&path).is_empty(), "use_link={use_link}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_only_directory_fails_and_leaves_no_backup() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("rodir");
        std::fs::write(&path, b"bad").unwrap();
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let enforced = std::fs::write(dir.join("probe"), "x").is_err();
        if !enforced {
            // Running as root: the mode is not enforced.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let out = set_aside_corrupt(&path, b"bad");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(out.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"bad");
        assert!(backups_in(&path).is_empty());
    }
}
