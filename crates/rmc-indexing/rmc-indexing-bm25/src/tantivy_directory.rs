use std::fmt;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use rmc_workspace_fs::{
    ArtifactFs, ArtifactNewFile, ArtifactRel, ErrorCode, MAX_AGGREGATE_READ_BYTES, MAX_READ_BYTES,
};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, OwnedBytes, TerminatingWrite, WatchCallback,
    WatchCallbackList, WatchHandle, WritePtr,
};
use tantivy::{HasLen, Index};

const META: &str = "meta.json";
const MANAGED: &str = ".managed.json";
const WRITER_LOCK: &str = ".tantivy-writer.lock";
const META_LOCK: &str = ".tantivy-meta.lock";

/// One confined-directory refusal, plus how many were folded into it.
#[derive(Debug)]
pub(crate) struct ConfinementFault {
    count: usize,
    last: String,
}

impl fmt::Display for ConfinementFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} confined index directory refusal(s); last: {}",
            self.count, self.last
        )
    }
}

/// Refusals raised by this directory since the last drain.
///
/// Tantivy runs merges on background threads and only *logs* a cancelled merge
/// (TM-06: `Merge of [...] was cancelled: IoError(... "limit_bytes")` while the
/// index call still returned success). Recording refusals here gives the writer
/// a channel to fail the publication instead of degrading BM25 silently.
#[derive(Debug, Default)]
pub(crate) struct ConfinementFaults(Mutex<Option<ConfinementFault>>);

impl ConfinementFaults {
    pub(crate) fn record(&self, operation: &str, path: &Path, error: &io::Error) {
        let last = format!("{operation} of `{}` refused: {error}", path.display());
        tracing::warn!(operation, path = %path.display(), %error, "confined Tantivy directory refusal");
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let count = slot.as_ref().map_or(0, |fault| fault.count);
        *slot = Some(ConfinementFault {
            count: count + 1,
            last,
        });
    }

    /// Take the recorded refusals, leaving the log empty for the next round.
    pub(crate) fn drain(&self) -> Option<ConfinementFault> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

#[derive(Clone)]
pub(crate) struct ConfinedTantivyDirectory {
    root: ArtifactFs,
    watchers: Arc<WatchCallbackList>,
    faults: Arc<ConfinementFaults>,
}

impl ConfinedTantivyDirectory {
    pub(crate) fn new(root: ArtifactFs) -> Self {
        Self {
            root,
            watchers: Arc::new(WatchCallbackList::default()),
            faults: Arc::new(ConfinementFaults::default()),
        }
    }

    /// Shared refusal log, including refusals raised inside merge threads.
    pub(crate) fn faults(&self) -> Arc<ConfinementFaults> {
        Arc::clone(&self.faults)
    }

    fn ordinary(path: &Path) -> io::Result<ArtifactRel> {
        let mut components = path.components();
        let Some(Component::Normal(name)) = components.next() else {
            return Err(invalid_name(path));
        };
        if components.next().is_some() || path.as_os_str() != name {
            return Err(invalid_name(path));
        }
        let Some(name) = name.to_str() else {
            return Err(invalid_name(path));
        };
        if name.starts_with('.') && name != MANAGED {
            return Err(invalid_name(path));
        }
        ArtifactRel::new(name).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    }

    fn lock_name(path: &Path) -> io::Result<ArtifactRel> {
        match path.to_str() {
            Some(WRITER_LOCK | META_LOCK) if path.components().count() == 1 => {
                ArtifactRel::new(path.to_str().unwrap())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
            }
            _ => Err(invalid_name(path)),
        }
    }

    fn read_error(path: &Path, error: rmc_workspace_fs::Error) -> OpenReadError {
        if error.code() == ErrorCode::PathUnavailable {
            OpenReadError::FileDoesNotExist(path.to_path_buf())
        } else {
            OpenReadError::wrap_io_error(io::Error::other(error), path.to_path_buf())
        }
    }
}

impl fmt::Debug for ConfinedTantivyDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfinedTantivyDirectory")
            .field("root", &self.root.identity())
            .finish()
    }
}

struct ConfinedFile {
    file: rmc_workspace_fs::OpenFile,
    path: PathBuf,
    len: usize,
    read: AtomicUsize,
    faults: Arc<ConfinementFaults>,
}

impl fmt::Debug for ConfinedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfinedFile")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl HasLen for ConfinedFile {
    fn len(&self) -> usize {
        self.len
    }
}

impl ConfinedFile {
    fn record(&self, error: io::Error) -> io::Error {
        self.faults.record("read", &self.path, &error);
        error
    }
}

impl FileHandle for ConfinedFile {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        if range.start > range.end || range.end > self.len {
            return Err(self.record(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Tantivy read range",
            )));
        }
        let len = range.end - range.start;
        if len == 0 {
            return Ok(OwnedBytes::new(Vec::new()));
        }
        // Charge the full requested range once against the handle aggregate cap.
        // Serve it with repeated bounded sub-reads (≤ MAX_READ_BYTES) so merge-
        // sized ranges do not fail solely because they exceed one chunk.
        self.read
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |read| {
                read.checked_add(len)
                    .filter(|total| *total <= MAX_AGGREGATE_READ_BYTES)
            })
            .map_err(|_| {
                self.record(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    ErrorCode::LimitBytes.as_str(),
                ))
            })?;
        let mut output = Vec::with_capacity(len);
        let mut position = range.start;
        while position < range.end {
            let chunk_len = (range.end - position).min(MAX_READ_BYTES);
            let chunk = self
                .file
                .read_range_bounded(position as u64, chunk_len)
                .map_err(|error| self.record(io::Error::other(error)))?
                .into_bytes();
            if chunk.len() != chunk_len {
                return Err(self.record(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "confined Tantivy read returned fewer bytes than requested",
                )));
            }
            output.extend_from_slice(&chunk);
            position += chunk_len;
        }
        Ok(OwnedBytes::new(output))
    }
}

struct ConfinedWrite {
    file: Option<ArtifactNewFile>,
    path: PathBuf,
    faults: Arc<ConfinementFaults>,
}

impl ConfinedWrite {
    fn record(&self, error: io::Error) -> io::Error {
        self.faults.record("write", &self.path, &error);
        error
    }
}

impl Write for ConfinedWrite {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // The confined file caps one write at MAX_READ_BYTES. Tantivy merges
        // bulk-copy a whole stacked doc store in a single `write_all`, so serve
        // an oversized buffer as a bounded prefix and let `write_all` loop
        // (TM-06). The per-file aggregate write cap still applies underneath.
        let take = bytes.len().min(MAX_READ_BYTES);
        let written = match self.file.as_mut() {
            Some(file) => file.write(&bytes[..take]),
            None => Err(closed()),
        };
        written.map_err(|error| self.record(error))
    }

    fn flush(&mut self) -> io::Result<()> {
        let flushed = match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Err(closed()),
        };
        flushed.map_err(|error| self.record(error))
    }
}

impl TerminatingWrite for ConfinedWrite {
    fn terminate_ref(&mut self, _: tantivy::directory::AntiCallToken) -> io::Result<()> {
        let finished = match self.file.take() {
            Some(file) => file.finish().map(|_| ()).map_err(io::Error::other),
            None => Err(closed()),
        };
        finished.map_err(|error| self.record(error))
    }
}

impl Directory for ConfinedTantivyDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let rel = Self::ordinary(path)
            .map_err(|error| OpenReadError::wrap_io_error(error, path.to_path_buf()))?;
        let file = self
            .root
            .open_file(&rel)
            .map_err(|error| Self::read_error(path, error))?;
        let len = usize::try_from(file.identity().size()).map_err(|error| {
            OpenReadError::wrap_io_error(io::Error::other(error), path.to_path_buf())
        })?;
        if len > MAX_AGGREGATE_READ_BYTES {
            let error = io::Error::new(io::ErrorKind::InvalidData, ErrorCode::LimitBytes.as_str());
            self.faults.record("open", path, &error);
            return Err(OpenReadError::wrap_io_error(error, path.to_path_buf()));
        }
        Ok(Arc::new(ConfinedFile {
            file,
            path: path.to_path_buf(),
            len,
            read: AtomicUsize::new(0),
            faults: self.faults(),
        }))
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        let rel = Self::ordinary(path).map_err(|error| DeleteError::IoError {
            io_error: Arc::new(error),
            filepath: path.to_path_buf(),
        })?;
        self.root.remove_file(&rel).map_err(|error| {
            if error.code() == ErrorCode::PathUnavailable {
                DeleteError::FileDoesNotExist(path.to_path_buf())
            } else {
                DeleteError::IoError {
                    io_error: Arc::new(io::Error::other(error)),
                    filepath: path.to_path_buf(),
                }
            }
        })
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        let rel = Self::ordinary(path)
            .map_err(|error| OpenReadError::wrap_io_error(error, path.to_path_buf()))?;
        self.root
            .stat_optional(&rel)
            .map(|value| value.is_some())
            .map_err(|error| Self::read_error(path, error))
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let rel = Self::ordinary(path)
            .map_err(|error| OpenWriteError::wrap_io_error(error, path.to_path_buf()))?;
        match self.root.create_new_file(&rel) {
            Ok(file) => Ok(std::io::BufWriter::new(Box::new(ConfinedWrite {
                file: Some(file),
                path: path.to_path_buf(),
                faults: self.faults(),
            }))),
            Err(error) if error.code() == ErrorCode::DestinationExists => {
                Err(OpenWriteError::FileAlreadyExists(path.to_path_buf()))
            }
            Err(error) => Err(OpenWriteError::wrap_io_error(
                io::Error::other(error),
                path.to_path_buf(),
            )),
        }
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let rel = atomic_name(path)
            .map_err(|error| OpenReadError::wrap_io_error(error, path.to_path_buf()))?;
        self.root
            .read_bounded(&rel, MAX_READ_BYTES)
            .map(|result| result.into_bytes())
            .map_err(|error| Self::read_error(path, error))
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        let rel = atomic_name(path)?;
        if data.len() > MAX_READ_BYTES {
            let error = io::Error::new(io::ErrorKind::InvalidInput, ErrorCode::LimitBytes.as_str());
            self.faults.record("atomic write", path, &error);
            return Err(error);
        }
        self.root
            .publish_small_file_atomic(&rel, data)
            .map_err(io::Error::other)?;
        if path == Path::new(META) {
            drop(self.watchers.broadcast());
        }
        Ok(())
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    fn acquire_lock(&self, lock: &tantivy::directory::Lock) -> Result<DirectoryLock, LockError> {
        let rel = Self::lock_name(&lock.filepath).map_err(LockError::wrap_io_error)?;
        let attempts = if lock.is_blocking { 101 } else { 1 };
        for attempt in 0..attempts {
            match self.root.try_lock_file(&rel) {
                Ok(held) => return Ok(DirectoryLock::from(Box::new(held))),
                Err(error) if error.code() == ErrorCode::LockBusy && attempt + 1 < attempts => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) if error.code() == ErrorCode::LockBusy => {
                    return Err(LockError::LockBusy);
                }
                Err(error) => return Err(LockError::wrap_io_error(io::Error::other(error))),
            }
        }
        Err(LockError::LockBusy)
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(self.watchers.subscribe(callback))
    }
}

fn invalid_name(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("refused Tantivy filename: {}", path.display()),
    )
}
fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "Tantivy writer already terminated",
    )
}

fn atomic_name(path: &Path) -> io::Result<ArtifactRel> {
    match path.to_str() {
        Some(META | MANAGED) if path.components().count() == 1 => {
            ArtifactRel::new(path.to_str().unwrap())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        }
        _ => Err(invalid_name(path)),
    }
}

pub(crate) fn open_index(root: ArtifactFs) -> tantivy::Result<Index> {
    Index::open(ConfinedTantivyDirectory::new(root))
}

/// Open (or create) the confined index together with its refusal log, so the
/// writer can fail loudly on refusals raised inside background merge threads.
pub(crate) fn open_or_create_index_with_faults(
    root: ArtifactFs,
    schema: tantivy::schema::Schema,
) -> tantivy::Result<(Index, Arc<ConfinementFaults>)> {
    let directory = ConfinedTantivyDirectory::new(root);
    let faults = directory.faults();
    Index::open_or_create(directory, schema).map(|index| (index, faults))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/tantivy_directory_tests.rs"]
mod tests;
