use afflux_domain::{DownloadId, Generation, SegmentError, SegmentId, SegmentLease};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WriterError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("segment error: {0}")]
    Segment(#[from] SegmentError),
    #[error("unknown segment {0}")]
    UnknownSegment(SegmentId),
    #[error("writer thread disconnected")]
    Disconnected,
}

/// Abstract durable write target enabling real OS files and Phase 0 power-cut simulation.
pub trait WriteTarget: Send {
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn sync_data(&mut self) -> io::Result<()>;
}

pub struct OsFileTarget {
    file: File,
}

impl OsFileTarget {
    pub fn open_or_create(path: &Path, expected_len: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let current_len = file.metadata()?.len();
        if current_len != expected_len {
            file.set_len(expected_len)?;
        }
        Ok(Self { file })
    }

    /// Opens a growing (unknown-length) target without preallocation.
    pub fn open_growing(path: &Path, truncate: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if truncate {
            file.set_len(0)?;
        }
        Ok(Self { file })
    }
}

impl WriteTarget for OsFileTarget {
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(buf, offset)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut written = 0usize;
            while written < buf.len() {
                let n = self
                    .file
                    .seek_write(&buf[written..], offset + written as u64)?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "seek_write returned 0",
                    ));
                }
                written += n;
            }
            Ok(())
        }
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
}

/// Best-effort free space (bytes) on the volume containing `path`
/// (`path` may be a file or directory; its parent is used for files).
/// Returns `None` when the platform query fails — callers treat that as unknown.
#[must_use]
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    let dir: &Path = if path.is_dir() { path } else { path.parent()? };
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut available: u64 = 0;
        // SAFETY: `wide` is null-terminated UTF-16 and `available` is a valid out-pointer.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr() as windows_sys::core::PCWSTR,
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            return Some(available);
        }
        None
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: `c_path` is NUL-terminated and `stat` is writable `statvfs` storage.
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        // SAFETY: `statvfs` succeeded and initialized `stat`.
        let stat = unsafe { stat.assume_init() };
        // Darwin statvfs: f_bavail is u32 while f_frsize is u64; Linux/Android use u64 for both.
        #[cfg(target_os = "macos")]
        {
            Some(u64::from(stat.f_bavail).saturating_mul(stat.f_frsize))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Some(stat.f_bavail.saturating_mul(stat.f_frsize))
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    Conflict,
}

/// Publishes `src` to `dest` atomically without ever replacing an existing
/// destination. Same-volume only: cross-device destinations surface as an
/// `io::Error` with kind `CrossesDevices` so callers can fall back to a
/// copy-then-publish through a temporary file on the destination volume.
pub fn publish_no_clobber(src: &Path, dest: &Path) -> std::io::Result<PublishOutcome> {
    #[cfg(unix)]
    {
        match std::fs::hard_link(src, dest) {
            Ok(()) => {
                std::fs::remove_file(src)?;
                Ok(PublishOutcome::Published)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(PublishOutcome::Conflict),
            // Some filesystems (e.g. Android FUSE) reject link(2) outright
            // even within one directory. Fall back to rename after
            // re-checking the destination is still absent; the tiny race
            // window is preferable to never being able to publish there.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::Unsupported
                        | std::io::ErrorKind::CrossesDevices
                ) =>
            {
                if dest.exists() {
                    Ok(PublishOutcome::Conflict)
                } else {
                    match std::fs::rename(src, dest) {
                        Ok(()) => Ok(PublishOutcome::Published),
                        Err(rename_err)
                            if rename_err.kind() == std::io::ErrorKind::AlreadyExists =>
                        {
                            Ok(PublishOutcome::Conflict)
                        }
                        Err(rename_err) => Err(rename_err),
                    }
                }
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        fn wide(path: &Path) -> Vec<u16> {
            let mut v: Vec<u16> = path.as_os_str().encode_wide().collect();
            v.push(0);
            v
        }
        let src_w = wide(src);
        let dest_w = wide(dest);
        // SAFETY: `src_w` and `dest_w` are NUL-terminated UTF-16 strings.
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr() as windows_sys::core::PCWSTR,
                dest_w.as_ptr() as windows_sys::core::PCWSTR,
                MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(PublishOutcome::Published);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(80) | Some(183) => Ok(PublishOutcome::Conflict), // ERROR_FILE_EXISTS / ERROR_ALREADY_EXISTS
            _ => Err(err),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        if dest.exists() {
            return Ok(PublishOutcome::Conflict);
        }
        std::fs::rename(src, dest)?;
        Ok(PublishOutcome::Published)
    }
}

/// Simulates sudden power loss by discarding all bytes written since the last `sync_data()`.
#[derive(Debug, Clone)]
pub struct PowerCutSimTarget {
    durable: Arc<Mutex<Vec<u8>>>,
    unflushed: Vec<u8>,
}

impl PowerCutSimTarget {
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            durable: Arc::new(Mutex::new(vec![0u8; len])),
            unflushed: vec![0u8; len],
        }
    }

    #[must_use]
    pub fn durable_handle(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.durable)
    }
}

impl WriteTarget for PowerCutSimTarget {
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let start = offset as usize;
        let end = start + buf.len();
        if end > self.unflushed.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "past simulated file end",
            ));
        }
        self.unflushed[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn sync_data(&mut self) -> io::Result<()> {
        let mut guard = self.durable.lock().unwrap();
        guard.copy_from_slice(&self.unflushed);
        Ok(())
    }
}

struct ByteBudget {
    max_bytes: usize,
    used_bytes: Mutex<usize>,
    cv: Condvar,
}

impl ByteBudget {
    fn new(max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_bytes,
            used_bytes: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    fn acquire(&self, bytes: usize) {
        let mut guard = self.used_bytes.lock().unwrap();
        while *guard > 0 && *guard + bytes > self.max_bytes {
            guard = self.cv.wait(guard).unwrap();
        }
        *guard += bytes;
    }

    fn release(&self, bytes: usize) {
        let mut guard = self.used_bytes.lock().unwrap();
        *guard = guard.saturating_sub(bytes);
        self.cv.notify_all();
    }
}

enum WriterCmd {
    Write {
        generation: Generation,
        segment_id: SegmentId,
        offset: u64,
        data: Vec<u8>,
        reply: mpsc::SyncSender<Result<u64, WriterError>>,
    },
    FenceSegment {
        generation: Generation,
        segment_id: SegmentId,
        new_end_exclusive: u64,
        reply: mpsc::SyncSender<Result<u64, WriterError>>,
    },
    SplitSegment {
        generation: Generation,
        segment_id: SegmentId,
        min_remaining: u64,
        reply: mpsc::SyncSender<Result<Option<SplitInfo>, WriterError>>,
    },
    SyncBarrier {
        reply: mpsc::SyncSender<Result<Vec<(SegmentId, u64)>, WriterError>>,
    },
    Shutdown,
}

/// Result of a successful writer-side lease split (dynamic segmentation).
#[derive(Debug, Clone, Copy)]
pub struct SplitInfo {
    pub donor_segment_id: SegmentId,
    pub donor_new_end: u64,
    pub new_lease: SegmentLease,
}

/// Fenced, byte-bounded blocking writer enforcing `I-01`, `I-02`, `I-03`, and `I-13`.
pub struct FencedWriter {
    tx: SyncSender<WriterCmd>,
    budget: Arc<ByteBudget>,
    join: Option<JoinHandle<()>>,
}

impl FencedWriter {
    #[must_use]
    pub fn spawn<T: WriteTarget + 'static>(
        download_id: DownloadId,
        leases: Vec<SegmentLease>,
        mut target: T,
        max_queued_bytes: usize,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WriterCmd>(256);
        let budget = ByteBudget::new(max_queued_bytes.max(4096));
        let worker_budget = Arc::clone(&budget);

        let join = thread::spawn(move || {
            let mut seg_map: HashMap<SegmentId, SegmentLease> =
                leases.iter().map(|l| (l.segment_id, *l)).collect();
            let mut next_segment_id: u32 = seg_map.keys().map(|id| id.0).max().map_or(0, |m| m + 1);

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WriterCmd::Write {
                        generation,
                        segment_id,
                        offset,
                        data,
                        reply,
                    } => {
                        let len = data.len();
                        let res = (|| {
                            let lease = seg_map
                                .get_mut(&segment_id)
                                .ok_or(WriterError::UnknownSegment(segment_id))?;
                            if lease.download_id != download_id {
                                return Err(WriterError::UnknownSegment(segment_id));
                            }
                            let next_cursor = lease.authorize_write(
                                generation,
                                offset,
                                len,
                                lease.committed_cursor,
                            )?;
                            target.write_all_at(offset, &data)?;
                            lease.committed_cursor = next_cursor;
                            Ok(next_cursor)
                        })();
                        worker_budget.release(len);
                        let _ = reply.send(res);
                    }
                    WriterCmd::FenceSegment {
                        generation,
                        segment_id,
                        new_end_exclusive,
                        reply,
                    } => {
                        let res = (|| {
                            let lease = seg_map
                                .get_mut(&segment_id)
                                .ok_or(WriterError::UnknownSegment(segment_id))?;
                            if lease.generation != generation {
                                return Err(WriterError::Segment(SegmentError::StaleGeneration {
                                    expected: lease.generation,
                                    actual: generation,
                                }));
                            }
                            if new_end_exclusive < lease.committed_cursor
                                || new_end_exclusive > lease.end_exclusive
                            {
                                return Err(WriterError::Segment(SegmentError::InvalidBounds {
                                    start: lease.start,
                                    end_exclusive: lease.end_exclusive,
                                    committed_cursor: new_end_exclusive,
                                }));
                            }
                            lease.end_exclusive = new_end_exclusive;
                            Ok(lease.committed_cursor)
                        })();
                        let _ = reply.send(res);
                    }
                    WriterCmd::SplitSegment {
                        generation,
                        segment_id,
                        min_remaining,
                        reply,
                    } => {
                        // Runs on the writer thread, in-order with writes:
                        // the split point is computed from the authoritative
                        // cursor, so no write can race past the new boundary.
                        let res = (|| {
                            let lease = seg_map
                                .get_mut(&segment_id)
                                .ok_or(WriterError::UnknownSegment(segment_id))?;
                            if lease.generation != generation {
                                return Err(WriterError::Segment(SegmentError::StaleGeneration {
                                    expected: lease.generation,
                                    actual: generation,
                                }));
                            }
                            let cursor = lease.committed_cursor;
                            let remaining = lease.end_exclusive.saturating_sub(cursor);
                            if remaining < min_remaining.max(2) {
                                return Ok(None);
                            }
                            let split_at = cursor + remaining / 2;
                            let new_id = SegmentId(next_segment_id);
                            let new_lease = lease.split_at(cursor, split_at, new_id)?;
                            let donor_new_end = lease.end_exclusive;
                            seg_map.insert(new_lease.segment_id, new_lease);
                            next_segment_id += 1;
                            Ok(Some(SplitInfo {
                                donor_segment_id: segment_id,
                                donor_new_end,
                                new_lease,
                            }))
                        })();
                        let _ = reply.send(res);
                    }
                    WriterCmd::SyncBarrier { reply } => {
                        let res = target.sync_data().map_err(WriterError::from).map(|()| {
                            let mut snap: Vec<(SegmentId, u64)> = seg_map
                                .values()
                                .map(|l| (l.segment_id, l.committed_cursor))
                                .collect();
                            snap.sort_by_key(|(id, _)| *id);
                            snap
                        });
                        let _ = reply.send(res);
                    }
                    WriterCmd::Shutdown => break,
                }
            }
        });

        Self {
            tx,
            budget,
            join: Some(join),
        }
    }

    pub fn write_chunk(
        &self,
        generation: Generation,
        segment_id: SegmentId,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<u64, WriterError> {
        let len = data.len();
        self.budget.acquire(len);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(WriterCmd::Write {
                generation,
                segment_id,
                offset,
                data,
                reply: reply_tx,
            })
            .is_err()
        {
            self.budget.release(len);
            return Err(WriterError::Disconnected);
        }
        reply_rx.recv().map_err(|_| WriterError::Disconnected)?
    }

    pub fn fence_segment(
        &self,
        generation: Generation,
        segment_id: SegmentId,
        new_end_exclusive: u64,
    ) -> Result<u64, WriterError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::FenceSegment {
                generation,
                segment_id,
                new_end_exclusive,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::Disconnected)?;
        reply_rx.recv().map_err(|_| WriterError::Disconnected)?
    }

    /// Splits a lease at the midpoint of its remaining tail (computed from
    /// the writer's authoritative cursor). Returns `Ok(None)` when the
    /// remaining range is below `min_remaining` (not worth splitting).
    pub fn split_segment(
        &self,
        generation: Generation,
        segment_id: SegmentId,
        min_remaining: u64,
    ) -> Result<Option<SplitInfo>, WriterError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::SplitSegment {
                generation,
                segment_id,
                min_remaining,
                reply: reply_tx,
            })
            .map_err(|_| WriterError::Disconnected)?;
        reply_rx.recv().map_err(|_| WriterError::Disconnected)?
    }

    pub fn sync_barrier(&self) -> Result<Vec<(SegmentId, u64)>, WriterError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::SyncBarrier { reply: reply_tx })
            .map_err(|_| WriterError::Disconnected)?;
        reply_rx.recv().map_err(|_| WriterError::Disconnected)?
    }
}

impl Drop for FencedWriter {
    fn drop(&mut self) {
        let _ = self.tx.send(WriterCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
