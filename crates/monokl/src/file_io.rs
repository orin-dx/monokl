//! File I/O failures that keep the path they were operating on, and the one way search opens a file to read it.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;

use camino::{Utf8Path, Utf8PathBuf};

/// Opens `path` to read it if it is a regular file, and fails otherwise, without blocking and without following a
/// symlink in its last component.
///
/// The walk that lists files sees only regular files, but a file can be replaced between the walk and the open. Without
/// `O_NONBLOCK` a FIFO put in its place blocks the open until something writes to it, which can be never; without
/// `O_NOFOLLOW` a symlink put in its place is read through, wherever it points. The file type is then checked on the
/// open handle, so a device, socket or FIFO opened this way is refused before any read. A regular file ignores
/// `O_NONBLOCK`, so reads behave as from [`File::open`].
pub(crate) fn open_regular(path: &Utf8Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"))
    }
}

/// A filesystem operation that failed, with the path it was operating on.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FileIoError {
    #[error("failed to read {path}")]
    Read {
        path: Utf8PathBuf,
        #[source]
        source: io::Error,
    },
}

impl FileIoError {
    /// Creates a [`FileIoError::Read`].
    #[must_use]
    pub fn read(path: impl Into<Utf8PathBuf>, source: io::Error) -> Self {
        Self::Read { path: path.into(), source }
    }

    /// Returns the kind of the underlying I/O error.
    #[must_use]
    pub fn io_kind(&self) -> io::ErrorKind {
        match self {
            Self::Read { source, .. } => source.kind(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::error::Error as _;

    use super::*;

    fn not_found() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "gone")
    }

    /// `open` on `path`, run on a thread so an open that blocks fails the test instead of hanging it.
    pub(crate) fn open_within_seconds<T: Send + 'static>(
        open: fn(&Utf8Path) -> io::Result<T>,
        path: &Utf8Path,
    ) -> io::Result<T> {
        let (path, (sent, received)) = (path.to_owned(), std::sync::mpsc::channel());
        std::thread::spawn(move || sent.send(open(&path)));
        received.recv_timeout(std::time::Duration::from_secs(5)).expect("the open blocked")
    }

    /// A FIFO with nothing writing to it, which a blocking open waits on forever.
    pub(crate) fn fifo(dir: &Utf8Path) -> Utf8PathBuf {
        let path = dir.join("a.ts");
        let made = std::process::Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(made.success());
        path
    }

    fn temp_dir() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        (dir, path)
    }

    #[test]
    fn a_regular_file_opens_and_reads_as_usual() {
        let (_dir, root) = temp_dir();
        std::fs::write(root.join("a.ts"), "alpha").unwrap();
        let mut text = String::new();
        io::Read::read_to_string(&mut open_regular(&root.join("a.ts")).unwrap(), &mut text).unwrap();
        assert_eq!(text, "alpha");
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let (_dir, root) = temp_dir();
        let err = open_within_seconds(open_regular, &fifo(&root)).unwrap_err();
        assert_eq!((err.kind(), err.to_string()), (io::ErrorKind::InvalidInput, "not a regular file".to_owned()));
    }

    #[test]
    fn a_device_is_refused() {
        let err = open_regular(Utf8Path::new("/dev/null")).unwrap_err();
        assert_eq!((err.kind(), err.to_string()), (io::ErrorKind::InvalidInput, "not a regular file".to_owned()));
    }

    #[test]
    fn a_symlink_is_not_followed() {
        let (_dir, root) = temp_dir();
        std::fs::write(root.join("target.ts"), "alpha").unwrap();
        std::os::unix::fs::symlink(root.join("target.ts"), root.join("a.ts")).unwrap();
        assert_eq!(open_regular(&root.join("a.ts")).unwrap_err().raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn display_names_the_operation_and_path() {
        let err = FileIoError::read("/a", not_found());
        assert_eq!(err.to_string(), "failed to read /a");
        assert_eq!(err.source().map(ToString::to_string).as_deref(), Some("gone"));
    }

    #[test]
    fn the_kind_is_the_wrapped_io_errors() {
        let missing = FileIoError::read("/a", not_found());
        assert_eq!(missing.io_kind(), io::ErrorKind::NotFound);

        let denied = FileIoError::read("/a", io::Error::new(io::ErrorKind::PermissionDenied, "no"));
        assert_eq!(denied.io_kind(), io::ErrorKind::PermissionDenied);
    }
}
