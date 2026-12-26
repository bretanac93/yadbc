//! Files only the user may read: what's in them can hold passwords and rows.
//! On Windows they get the data folder's permissions, which are the user's.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

/// Opens a file with `options`, readable by its owner only, also when it's
/// from a version that let everyone read it.
pub(crate) fn open(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    let file = options.open(path)?;
    restrict(path)?;
    Ok(file)
}

/// Makes the SQLite database at `path` private before SQLite opens it: the
/// files it keeps beside this one get the same permissions.
pub(crate) fn database(path: &Path) -> io::Result<()> {
    open(OpenOptions::new().create(true).append(true), path)?;
    ["-wal", "-shm"].into_iter().try_for_each(|end| restrict(Path::new(&format!("{}{end}", path.display()))))
}

/// Replaces the file's contents.
pub(crate) fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    open(OpenOptions::new().create(true).write(true).truncate(true), path)?.write_all(contents)
}

/// Takes everyone else's permissions off a file or folder; a missing one is fine.
pub(crate) fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = match std::fs::metadata(path) {
            Ok(meta) => meta.permissions().mode(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if mode & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Fails the test if anyone but the owner has permissions on `path`.
#[cfg(all(test, unix))]
pub(crate) fn assert_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
}

/// Lets everyone read `path`, as older versions did.
#[cfg(all(test, unix))]
pub(crate) fn expose(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}
