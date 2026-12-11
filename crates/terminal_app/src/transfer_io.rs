//! Host-side file IO for transfers: staging, name sanitizing and commits
//! (§7 of docs/TRANSFER_EXTENSION.md). This is the [`TransferHost`]
//! implementation backing the in-process providers.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use tempfile::{NamedTempFile, PathPersistError, TempDir, TempPath};
use transfer_core::TransferHost;

pub struct AppTransferHost {
    inner: Mutex<HostInner>,
}

struct HostInner {
    /// Default download directory from settings; used when the UI saves one.
    default_download_dir: Option<PathBuf>,
    max_file_size: u64,
    read_file: Option<(File, u64)>,
    destination: Option<PathBuf>,
    staged: Vec<StagedRecord>,
    fallback_session_dir: Option<TempDir>,
}

struct StagedRecord {
    file: Option<File>,
    path: TempPath,
    local_name: String,
}

impl AppTransferHost {
    pub fn new(default_download_dir: Option<PathBuf>, max_file_size: u64) -> Self {
        AppTransferHost {
            inner: Mutex::new(HostInner {
                default_download_dir,
                max_file_size,
                read_file: None,
                destination: None,
                staged: Vec::new(),
                fallback_session_dir: None,
            }),
        }
    }
}

/// Leave room for a disambiguating suffix within the filesystem name limit.
const MAX_LOCAL_NAME_BYTES: usize = 200;

/// Strip everything dangerous from a remote-supplied file name (§7.2):
/// directory components, `..`, NUL and control characters. The result is a
/// bare file name or an error when nothing safe remains.
pub fn sanitize_remote_name(remote_name: &str) -> io::Result<String> {
    if remote_name.chars().any(|character| character.is_control()) {
        return Err(io::Error::other("file name contains control characters"));
    }
    let stripped = remote_name.to_string();
    let base = stripped
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if Path::new(&base).file_name().and_then(|name| name.to_str()) != Some(&base) {
        return Err(io::Error::other(format!(
            "unusable remote file name {remote_name:?}"
        )));
    }
    Ok(cap_name_length(&base))
}

/// Truncate a remote name to something the filesystem will accept, keeping the
/// extension so the file still opens with the right program.
fn cap_name_length(name: &str) -> String {
    if name.len() <= MAX_LOCAL_NAME_BYTES {
        return name.to_string();
    }
    let extension = Path::new(name).extension().and_then(|value| value.to_str());
    let Some(extension) = extension.filter(|extension| extension.len() + 1 < MAX_LOCAL_NAME_BYTES)
    else {
        return truncate_at_char_boundary(name, MAX_LOCAL_NAME_BYTES).to_string();
    };
    let budget = MAX_LOCAL_NAME_BYTES - extension.len() - 1;
    format!("{}.{}", truncate_at_char_boundary(name, budget), extension)
}

/// Longest prefix of `value` of at most `budget` bytes that ends on a UTF-8
/// boundary.
fn truncate_at_char_boundary(value: &str, budget: usize) -> &str {
    if value.len() <= budget {
        return value;
    }
    let mut end = budget;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn create_staging_file(directory: &Path) -> io::Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix(".zedterm-")
        .suffix(".part")
        .tempfile_in(directory)
}

fn validate_download_directory(directory: &Path) -> io::Result<()> {
    if fs::metadata(directory)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::NotADirectory))
    }
}

impl TransferHost for AppTransferHost {
    fn open_read(&self, path: &Path) -> io::Result<u64> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        self.inner.lock().read_file = Some((file, size));
        Ok(size)
    }

    fn read_chunk(&self, offset: u64, max_len: usize) -> io::Result<Vec<u8>> {
        let mut inner = self.inner.lock();
        let (file, size) = inner
            .read_file
            .as_mut()
            .ok_or_else(|| io::Error::other("no file open for reading"))?;
        if offset >= *size {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = vec![0u8; max_len];
        let mut filled = 0;
        while filled < max_len {
            let count = file.read(&mut buffer[filled..])?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        buffer.truncate(filled);
        Ok(buffer)
    }

    fn open_write(&self, remote_name: &str, size: Option<u64>) -> io::Result<String> {
        let local_name = sanitize_remote_name(remote_name)?;
        let mut inner = self.inner.lock();
        if size.is_some_and(|size| size > inner.max_file_size) {
            return Err(io::Error::other("file size limit exceeded"));
        }
        if inner
            .staged
            .last()
            .is_some_and(|record| record.file.is_some())
        {
            return Err(io::Error::other("a staging file is already open"));
        }
        let directory = match (&inner.destination, &inner.fallback_session_dir) {
            (Some(directory), _) => directory,
            (None, Some(directory)) => directory.path(),
            (None, None) => inner
                .fallback_session_dir
                .insert(
                    tempfile::Builder::new()
                        .prefix("zedterm-transfer-")
                        .tempdir()?,
                )
                .path(),
        };
        let (file, path) = create_staging_file(directory)?.into_parts();
        inner.staged.push(StagedRecord {
            file: Some(file),
            path,
            local_name: local_name.clone(),
        });
        Ok(local_name)
    }

    fn write_chunk(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut inner = self.inner.lock();
        let file = inner
            .staged
            .last_mut()
            .and_then(|record| record.file.as_mut())
            .ok_or_else(|| io::Error::other("no staging file open"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(data)
    }

    fn close_write(&self) -> io::Result<PathBuf> {
        let mut inner = self.inner.lock();
        let record = inner
            .staged
            .last_mut()
            .ok_or_else(|| io::Error::other("no staging file open"))?;
        let file = record
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("no staging file open"))?;
        file.sync_all()?;
        record.file = None;
        Ok(record.path.to_path_buf())
    }

    fn request_upload_paths(&self) -> Option<Vec<PathBuf>> {
        // Dialogs are surfaced through `TransferUiEvent::AwaitingUploadPaths`
        // on the terminal, not through this hook.
        None
    }

    fn request_download_dir(&self) -> Option<PathBuf> {
        None
    }

    fn set_destination(&self, directory: &Path) -> io::Result<()> {
        validate_download_directory(directory)?;
        self.inner.lock().destination = Some(directory.to_path_buf());
        Ok(())
    }

    fn commit(&self) -> io::Result<PathBuf> {
        let mut inner = self.inner.lock();
        let directory = inner
            .destination
            .clone()
            .or_else(|| inner.default_download_dir.clone())
            .ok_or_else(|| io::Error::other("no download destination chosen"))?;
        validate_download_directory(&directory)?;

        if inner
            .staged
            .last()
            .is_some_and(|record| record.file.is_some())
        {
            return Err(io::Error::other(
                "staging file must be closed before commit",
            ));
        }
        let record = inner
            .staged
            .pop()
            .ok_or_else(|| io::Error::other("no staged file to commit"))?;
        match commit_staged_file(record.path, &directory, &record.local_name) {
            Ok(target) => {
                if inner.staged.is_empty() {
                    drop(inner.fallback_session_dir.take());
                }
                Ok(target)
            }
            Err(PathPersistError { error, path }) => {
                inner.staged.push(StagedRecord { path, ..record });
                Err(error)
            }
        }
    }

    fn discard_staged(&self) {
        let mut inner = self.inner.lock();
        inner.read_file = None;
        for record in inner.staged.drain(..) {
            drop(record.file);
            remove_staging_file(record.path);
        }
        drop(inner.fallback_session_dir.take());
    }

    fn reset(&self) {
        // A restarted terminal reuses this host: neither the previous
        // destination nor its staged files may leak into the next session.
        self.discard_staged();
        self.inner.lock().destination = None;
    }
}

fn commit_staged_file(
    staged: TempPath,
    directory: &Path,
    local_name: &str,
) -> Result<PathBuf, PathPersistError> {
    match persist_staged_file(staged, directory, local_name) {
        Err(PathPersistError { error, path }) if error.kind() == io::ErrorKind::CrossesDevices => {
            match copy_into_place(&path, directory, local_name) {
                Ok(target) => {
                    remove_staging_file(path);
                    Ok(target)
                }
                Err(error) => Err(PathPersistError { error, path }),
            }
        }
        result => result,
    }
}

fn persist_staged_file(
    mut staged: TempPath,
    directory: &Path,
    local_name: &str,
) -> Result<PathBuf, PathPersistError> {
    let name = Path::new(local_name);
    let stem = name
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(local_name);
    let extension = name.extension().and_then(|extension| extension.to_str());
    for counter in 1..1000 {
        let target = match (counter, extension) {
            (1, _) => directory.join(name),
            (_, Some(extension)) => directory.join(format!("{stem} ({counter}).{extension}")),
            (_, None) => directory.join(format!("{stem} ({counter})")),
        };
        match staged.persist_noclobber(&target) {
            Ok(()) => return Ok(target),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => staged = error.path,
            Err(error) => return Err(error),
        }
    }
    Err(PathPersistError {
        error: io::Error::new(io::ErrorKind::AlreadyExists, "no unused download file name"),
        path: staged,
    })
}

fn copy_into_place(staged: &Path, directory: &Path, local_name: &str) -> io::Result<PathBuf> {
    // Keep an incomplete cross-device copy hidden until it has been synced.
    let mut source = File::open(staged)?;
    let mut temporary = create_staging_file(directory)?;
    io::copy(&mut source, &mut temporary)?;
    temporary.as_file().sync_all()?;
    persist_staged_file(temporary.into_temp_path(), directory, local_name)
        .map_err(|error| error.error)
}

fn remove_staging_file(path: TempPath) {
    if let Err(error) = path.close()
        && error.kind() != io::ErrorKind::NotFound
    {
        log::warn!("failed to remove staging file: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn sanitize_strips_directories_and_controls() {
        assert_eq!(sanitize_remote_name("hello.txt").unwrap(), "hello.txt");
        assert_eq!(sanitize_remote_name("a/b/c.txt").unwrap(), "c.txt");
        assert_eq!(sanitize_remote_name("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(sanitize_remote_name("with\\back.txt").unwrap(), "back.txt");
        assert_eq!(
            sanitize_remote_name("trailing space ").unwrap(),
            "trailing space"
        );
        assert!(sanitize_remote_name("..").is_err());
        assert!(sanitize_remote_name(".").is_err());
        assert!(sanitize_remote_name("").is_err());
        assert!(sanitize_remote_name("a\0b").is_err());
        assert!(sanitize_remote_name("a\u{7}b").is_err());
    }

    /// A remote name longer than the filesystem's `NAME_MAX` (minus the hidden
    /// staging prefix) must not make the staging file uncreatable.
    #[test]
    fn sanitize_caps_long_names() {
        let long = format!("{}.bin", "x".repeat(400));
        let capped = sanitize_remote_name(&long).unwrap();
        assert!(
            capped.len() <= MAX_LOCAL_NAME_BYTES,
            "{} bytes",
            capped.len()
        );
        assert!(capped.ends_with(".bin"));

        let unicode = format!("{}.txt", "文".repeat(200));
        let capped = sanitize_remote_name(&unicode).unwrap();
        assert!(
            capped.len() <= MAX_LOCAL_NAME_BYTES,
            "{} bytes",
            capped.len()
        );
        assert!(capped.is_char_boundary(capped.len()));
        assert!(capped.ends_with(".txt"));
    }

    #[test]
    fn staging_commit_round_trip() {
        let host = AppTransferHost::new(None, 1024);
        let destination = std::env::temp_dir().join("zedterm-transfer-test-commit");
        let _ = fs::remove_dir_all(&destination);
        fs::create_dir_all(&destination).unwrap();
        // The download directory is known before the remote sends data, so
        // staging lands there under a hidden name (§3.5/§7.3).
        host.set_destination(&destination).unwrap();
        let local_name = host.open_write("report.csv", None).unwrap();
        assert_eq!(local_name, "report.csv");
        host.write_chunk(0, b"column,column2\n1,2\n").unwrap();
        assert!(host.commit().is_err());
        assert!(!destination.join("report.csv").exists());
        let staged = host.close_write().unwrap();
        assert_eq!(staged.parent().unwrap(), destination);
        assert!(
            staged
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with('.')
        );
        assert!(
            staged
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".part")
        );
        assert_ne!(staged.file_name().unwrap(), "report.csv");

        let final_path = host.commit().unwrap();
        assert_eq!(final_path.parent().unwrap(), destination);
        assert_eq!(fs::read(&final_path).unwrap(), b"column,column2\n1,2\n");
        assert!(!staged.exists());

        let _ = fs::remove_dir_all(destination);
    }

    #[test]
    fn staging_falls_back_to_temp_without_a_destination() {
        let host = AppTransferHost::new(None, 1024);
        host.open_write("report.csv", None).unwrap();
        let staged = host.close_write().unwrap();
        assert!(staged.starts_with(std::env::temp_dir()));
        let session_dir = staged.parent().unwrap().to_path_buf();
        host.discard_staged();
        assert!(!staged.exists());
        assert!(
            !session_dir.exists(),
            "the temp session directory we created must be cleaned up"
        );
    }

    /// Regression: the download picker used to be a save-file dialog whose
    /// pre-filled name ("download") became the file name, so a remote
    /// `install_trzsz.sh` landed as `~/Downloads/download`. The file name
    /// must come from the remote, the picker only chooses the directory.
    #[test]
    fn download_is_named_by_the_remote_not_by_the_picker() {
        let host = AppTransferHost::new(None, u64::MAX);
        let destination = std::env::temp_dir().join("zedterm-transfer-test-remote-name");
        let _ = fs::remove_dir_all(&destination);
        fs::create_dir_all(&destination).unwrap();
        host.set_destination(&destination).unwrap();

        host.open_write("install_trzsz.sh", None).unwrap();
        host.write_chunk(0, b"#!/bin/sh\n").unwrap();
        host.close_write().unwrap();
        let saved = host.commit().unwrap();

        assert_eq!(saved, destination.join("install_trzsz.sh"));
        assert_eq!(fs::read(&saved).unwrap(), b"#!/bin/sh\n");
        let _ = fs::remove_dir_all(&destination);
    }

    /// A cancelled download must leave the directory the user picked intact.
    #[test]
    fn discard_never_removes_the_destination_directory() {
        let host = AppTransferHost::new(None, u64::MAX);
        let destination = std::env::temp_dir().join("zedterm-transfer-test-discard-dir");
        let _ = fs::remove_dir_all(&destination);
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("KEEP.txt"), b"keep").unwrap();
        host.set_destination(&destination).unwrap();

        host.open_write("doomed.bin", None).unwrap();
        host.write_chunk(0, b"data").unwrap();
        let staged = host.close_write().unwrap();
        assert!(staged.starts_with(&destination));
        host.discard_staged();

        assert!(staged.parent().unwrap().exists(), "destination removed");
        assert_eq!(fs::read(destination.join("KEEP.txt")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&destination);
    }

    #[test]
    fn concurrent_commits_use_distinct_names() {
        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("report.txt");
        fs::write(&existing, b"existing").unwrap();

        let first = AppTransferHost::new(None, 1024);
        let second = AppTransferHost::new(None, 1024);
        for (host, contents) in [(&first, b"first".as_slice()), (&second, b"second")] {
            host.set_destination(directory.path()).unwrap();
            host.open_write("report.txt", None).unwrap();
            host.write_chunk(0, contents).unwrap();
            host.close_write().unwrap();
        }

        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| first.commit().unwrap());
            let second = scope.spawn(|| second.commit().unwrap());
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert_eq!(fs::read(existing).unwrap(), b"existing");
        let mut saved = [first, second];
        saved.sort();
        assert_eq!(
            saved,
            [
                directory.path().join("report (2).txt"),
                directory.path().join("report (3).txt"),
            ]
        );
    }

    #[test]
    fn download_destination_must_be_an_existing_directory() {
        let directory = tempfile::tempdir().unwrap();
        let regular_file = directory.path().join("note.txt");
        fs::write(&regular_file, b"existing").unwrap();
        let host = AppTransferHost::new(None, 1024);
        assert_eq!(
            host.set_destination(&regular_file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(
            host.set_destination(&directory.path().join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        host.set_destination(directory.path()).unwrap();
    }

    #[test]
    fn discard_removes_staged_files() {
        let host = Arc::new(AppTransferHost::new(None, 1024));
        host.open_write("doomed.bin", None).unwrap();
        host.write_chunk(0, b"data").unwrap();
        let staged: Vec<PathBuf> = host
            .inner
            .lock()
            .staged
            .iter()
            .map(|record| record.path.to_path_buf())
            .collect();
        assert!(staged.iter().all(|path| path.exists()));
        host.discard_staged();
        assert!(staged.iter().all(|path| !path.exists()));
    }

    /// A restarted terminal reuses its host, so a new session must not inherit
    /// the previous destination or its staged files.
    #[test]
    fn reset_drops_stale_session_state() {
        let host = AppTransferHost::new(None, 1024);
        let destination = std::env::temp_dir().join("zedterm-transfer-test-reset");
        let _ = fs::remove_dir_all(&destination);
        fs::create_dir_all(&destination).unwrap();
        host.set_destination(&destination).unwrap();
        host.open_write("stale.bin", None).unwrap();
        let staged = host.close_write().unwrap();
        assert!(staged.exists());

        host.reset();
        assert!(!staged.exists(), "staged files must be discarded");

        // The previous destination is gone as well: a commit without a new one
        // must fail instead of writing into the old directory.
        host.open_write("next.bin", None).unwrap();
        let staged = host.close_write().unwrap();
        assert!(
            host.commit().is_err(),
            "a stale destination must not be reused"
        );
        assert!(staged.exists());
        host.discard_staged();
        assert!(!staged.exists());
        let _ = fs::remove_dir_all(&destination);
    }

    #[test]
    fn staging_remains_tracked_after_a_failed_move() {
        let directory = tempfile::tempdir().unwrap();
        let host = AppTransferHost::new(None, 1024);
        host.set_destination(directory.path()).unwrap();
        host.open_write("report.bin", None).unwrap();
        host.write_chunk(0, b"downloaded payload").unwrap();
        let staged = host.close_write().unwrap();

        let moved = directory.path().join("moved.part");
        fs::rename(&staged, &moved).unwrap();
        assert_eq!(host.commit().unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::rename(moved, &staged).unwrap();
        host.discard_staged();
        assert!(!staged.exists());
    }

    #[test]
    fn cross_device_commit_copies_into_place() {
        let root = std::env::temp_dir().join("zedterm-transfer-test-cross-device");
        let _ = fs::remove_dir_all(&root);
        let destination = root.join("destination");
        fs::create_dir_all(&destination).unwrap();
        let staged = root.join("staged.bin");
        fs::write(&staged, b"downloaded payload").unwrap();

        let target = destination.join("report.bin");
        assert_eq!(
            copy_into_place(&staged, &destination, "report.bin").unwrap(),
            target
        );

        assert_eq!(fs::read(&target).unwrap(), b"downloaded payload");
        let leftovers: Vec<_> = fs::read_dir(&destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "no .part sibling may remain");
        let _ = fs::remove_dir_all(&root);
    }
}
