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

/// Rename an unreadable data file to `<name>.corrupt-<timestamp>` so a later
/// save cannot destroy it. Never reuses a name: a second corrupt file in the
/// same second gets a `-1`, `-2`, ... suffix. The name is claimed with a hard
/// link, which fails if the name is taken, so two running instances cannot
/// pick the same backup. If the hard link fails for any other reason it falls
/// back to checking that the name is free and renaming, which is best effort
/// only (a same-second race between two instances can replace a backup).
/// Returns the backup path.
pub(crate) fn set_aside_corrupt(path: &Path) -> Result<PathBuf> {
    let stamp = jiff::Timestamp::now().strftime("%Y%m%d%H%M%S");
    for n in 0u32.. {
        let mut name = path.as_os_str().to_owned();
        name.push(if n == 0 {
            format!(".corrupt-{}", stamp)
        } else {
            format!(".corrupt-{}-{}", stamp, n)
        });
        let backup = PathBuf::from(name);
        match std::fs::hard_link(path, &backup) {
            Ok(()) => match std::fs::remove_file(path) {
                Ok(()) => return Ok(backup),
                // Another instance moved the same file aside first; our link
                // still holds the bytes, so the file is safe either way.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(backup),
                Err(e) => {
                    // Could not remove the original: drop the link we just made
                    // so repeated launches do not pile up backups.
                    let _ = std::fs::remove_file(&backup);
                    return Err(e);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {
                // Hard links failed for another reason (not supported on this
                // file system, or not allowed). Best effort: on Unix `rename`
                // replaces an existing target, so two instances racing in the
                // same second could still clobber one backup here.
                if backup.exists() {
                    continue;
                }
                std::fs::rename(path, &backup)?;
                return Ok(backup);
            }
        }
    }
    unreachable!("the suffix counter does not run out")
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
}
