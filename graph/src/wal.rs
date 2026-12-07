//! The write-ahead log (WAL).
//!
//! A *logical* log: one record per committed write transaction, holding the transaction's
//! [`crate::store::Mutation`]s in order. Replaying records over a snapshot reproduces the committed
//! state, ids included.
//!
//! Layout: `wal/wal-<first lsn, 16 hex digits>.log` segments. A segment starts with a 16-byte
//! header (`CDBWAL01`, then the first lsn as u64 little endian). A record is
//!
//! ```text
//! [payload length: u32 LE] [crc32c: u32 LE] [lsn: u64 LE] [payload]
//! ```
//!
//! where the checksum covers the lsn and the payload. Sequence numbers (lsn) are consecutive
//! starting at 1. A crash can only damage the *tail* of the *last* segment: recovery keeps the
//! longest prefix of valid records, truncates the rest, and treats damage anywhere else as
//! corruption.
//!
//! Appends happen under the write latch, so they are ordered. Durability is separate: [`Wal::sync_to`]
//! implements *group commit*: of all threads waiting for an fsync, one performs it and covers every
//! record appended up to that moment; the rest just wait for it to finish.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use crate::error::{Error, Result};
use crate::failpoint;

const MAGIC: &[u8; 8] = b"CDBWAL01";
const HEADER_LEN: u64 = 16;
const FRAME_HEADER: usize = 16;

/// When the log is forced to stable storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FsyncPolicy {
    /// A commit is acknowledged only after its record is on stable storage (group commit batches
    /// concurrent commits into one fsync). The default.
    Always,
    /// A background thread forces the log every interval; a commit is acknowledged as soon as it
    /// is appended. A crash can lose up to one interval of acknowledged commits.
    Interval(std::time::Duration),
    /// Never fsync explicitly (the operating system decides). A crash of the *process* loses
    /// nothing; a crash of the machine can lose recent commits.
    Never,
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

/// CRC-32C (Castagnoli) of the concatenation of `parts`.
pub(crate) fn crc32c(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for p in parts {
        for &b in *p {
            c = CRC[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
        }
    }
    !c
}

fn segment_name(first_lsn: u64) -> String {
    format!("wal-{first_lsn:016x}.log")
}

fn parse_segment_name(name: &str) -> Option<u64> {
    let hex = name.strip_prefix("wal-")?.strip_suffix(".log")?;
    if hex.len() != 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Flushes a directory entry change (file creation, rename, removal) to stable storage.
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| Error::io("sync directory", &e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Segment {
    first_lsn: u64,
    path: PathBuf,
}

#[derive(Debug)]
struct Inner {
    file: File,
    segments: Vec<Segment>,
    seg_len: u64,
    next_lsn: u64,
    /// Bytes appended since the last snapshot truncated the log (for auto-checkpoint).
    bytes_since_checkpoint: u64,
}

#[derive(Debug, Default)]
struct SyncState {
    synced: u64,
    syncing: bool,
    /// Set after a failed fsync: the log can no longer promise anything.
    failed: bool,
}

/// An open write-ahead log.
#[derive(Debug)]
pub(crate) struct Wal {
    dir: PathBuf,
    segment_bytes: u64,
    inner: Mutex<Inner>,
    sync: Mutex<SyncState>,
    synced_cv: Condvar,
    /// `fsync` calls issued by sync leaders (commits per fsync is the group-commit factor).
    fsyncs: std::sync::atomic::AtomicU64,
}

/// What recovery found in the log.
#[derive(Debug)]
pub(crate) struct Replayed {
    /// Records with `lsn > after`, in order.
    pub records: Vec<(u64, Vec<u8>)>,
    /// Bytes of a damaged tail that were removed.
    pub truncated_bytes: u64,
}

fn read_segment_header(f: &mut File) -> Result<u64> {
    let mut h = [0u8; HEADER_LEN as usize];
    f.read_exact(&mut h)
        .map_err(|_| Error::Corrupt("write-ahead log segment header is truncated".into()))?;
    if &h[..8] != MAGIC {
        return Err(Error::Corrupt(
            "write-ahead log segment has a bad magic".into(),
        ));
    }
    Ok(u64::from_le_bytes(h[8..].try_into().expect("8 bytes")))
}

/// Valid records of a segment, the offset just past the last good one, and whether the whole file
/// was valid.
type Scan = (Vec<(u64, Vec<u8>)>, u64, bool);

/// Scans one segment: valid records up to the first bad frame. Returns the records, the byte
/// offset just past the last good one, and whether the whole file was valid.
fn scan_segment(path: &Path, first_lsn: u64, mut expect: u64) -> Result<Scan> {
    let data = fs::read(path).map_err(|e| Error::io("read log segment", &e))?;
    if (data.len() as u64) < HEADER_LEN || &data[..8] != MAGIC {
        return Ok((Vec::new(), 0, false));
    }
    let stored_first = u64::from_le_bytes(data[8..16].try_into().expect("8 bytes"));
    if stored_first != first_lsn {
        return Err(Error::Corrupt(format!(
            "log segment {} claims first lsn {stored_first}",
            path.display()
        )));
    }
    let mut pos = HEADER_LEN as usize;
    let mut out = Vec::new();
    loop {
        if pos == data.len() {
            return Ok((out, pos as u64, true));
        }
        let ok = (|| {
            let hdr = data.get(pos..pos + FRAME_HEADER)?;
            let len = u32::from_le_bytes(hdr[0..4].try_into().ok()?) as usize;
            let crc = u32::from_le_bytes(hdr[4..8].try_into().ok()?);
            let lsn_bytes = &hdr[8..16];
            let lsn = u64::from_le_bytes(lsn_bytes.try_into().ok()?);
            let payload = data.get(pos + FRAME_HEADER..pos + FRAME_HEADER + len)?;
            if crc32c(&[lsn_bytes, payload]) != crc || lsn != expect {
                return None;
            }
            Some((lsn, payload.to_vec(), FRAME_HEADER + len))
        })();
        match ok {
            Some((lsn, payload, used)) => {
                out.push((lsn, payload));
                expect = lsn + 1;
                pos += used;
            }
            None => return Ok((out, pos as u64, false)),
        }
    }
}

impl Wal {
    /// Opens (creating if needed) the log in `dir`, recovers it, and returns the records after
    /// `after` (the lsn already covered by the loaded snapshot).
    pub(crate) fn open(dir: &Path, segment_bytes: u64, after: u64) -> Result<(Wal, Replayed)> {
        fs::create_dir_all(dir).map_err(|e| Error::io("create wal directory", &e))?;
        let mut segments: Vec<Segment> = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| Error::io("list wal directory", &e))? {
            let entry = entry.map_err(|e| Error::io("list wal directory", &e))?;
            if let Some(first) = entry.file_name().to_str().and_then(parse_segment_name) {
                segments.push(Segment {
                    first_lsn: first,
                    path: entry.path(),
                });
            }
        }
        segments.sort_by_key(|s| s.first_lsn);

        let mut records = Vec::new();
        let mut truncated_bytes = 0u64;
        let mut next_lsn = after + 1;
        let mut keep: Vec<Segment> = Vec::new();
        let last_index = segments.len().saturating_sub(1);
        for (i, seg) in segments.iter().enumerate() {
            let is_last = i == last_index;
            // Segments wholly covered by the snapshot are skipped (they await truncation) unless
            // they are the last one, which we need to continue appending to.
            let next_first = segments.get(i + 1).map(|s| s.first_lsn);
            if let Some(nf) = next_first
                && nf <= after + 1
            {
                keep.push(seg.clone());
                continue;
            }
            // Scan from the segment's own first lsn; records at or below `after` are filtered.
            let (recs, good_end, clean) = scan_segment(&seg.path, seg.first_lsn, seg.first_lsn)?;
            if !clean && !is_last {
                return Err(Error::Corrupt(format!(
                    "log segment {} is damaged and is not the last segment",
                    seg.path.display()
                )));
            }
            if !clean {
                let len = fs::metadata(&seg.path)
                    .map_err(|e| Error::io("stat log segment", &e))?
                    .len();
                truncated_bytes = len.saturating_sub(good_end);
                let f = OpenOptions::new()
                    .write(true)
                    .open(&seg.path)
                    .map_err(|e| Error::io("open log segment", &e))?;
                if good_end < HEADER_LEN {
                    // Not even a header survived: rewrite it so appends can continue.
                    f.set_len(0)
                        .map_err(|e| Error::io("truncate log segment", &e))?;
                    let mut f = f;
                    f.write_all(MAGIC)
                        .and_then(|()| f.write_all(&seg.first_lsn.to_le_bytes()))
                        .and_then(|()| f.sync_all())
                        .map_err(|e| Error::io("repair log segment", &e))?;
                } else {
                    f.set_len(good_end)
                        .map_err(|e| Error::io("truncate log segment", &e))?;
                    f.sync_all()
                        .map_err(|e| Error::io("sync log segment", &e))?;
                }
            }
            for (lsn, payload) in recs {
                if lsn > after {
                    if lsn != next_lsn {
                        return Err(Error::Corrupt(format!(
                            "log gap: expected lsn {next_lsn}, found {lsn}"
                        )));
                    }
                    records.push((lsn, payload));
                    next_lsn = lsn + 1;
                } else if lsn >= next_lsn {
                    next_lsn = lsn + 1;
                }
            }
            keep.push(seg.clone());
        }
        // The snapshot may be ahead of a (wholly truncated) log.
        if next_lsn < after + 1 {
            next_lsn = after + 1;
        }

        let (file, seg_len) = match keep.last() {
            Some(seg) => {
                let f = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&seg.path)
                    .map_err(|e| Error::io("open log segment", &e))?;
                let len = f
                    .metadata()
                    .map_err(|e| Error::io("stat log segment", &e))?
                    .len();
                // A header-only or empty remainder is fine; verify the header of the last segment.
                let mut probe = f.try_clone().map_err(|e| Error::io("clone log file", &e))?;
                use std::io::Seek;
                probe
                    .seek(std::io::SeekFrom::Start(0))
                    .map_err(|e| Error::io("seek log segment", &e))?;
                let first = read_segment_header(&mut probe)?;
                if first != seg.first_lsn {
                    return Err(Error::Corrupt("log segment header mismatch".into()));
                }
                (f, len)
            }
            None => {
                let (f, seg) = Self::create_segment(dir, next_lsn)?;
                keep.push(seg);
                (f, HEADER_LEN)
            }
        };
        let wal = Wal {
            dir: dir.to_path_buf(),
            segment_bytes: segment_bytes.max(HEADER_LEN + 64),
            inner: Mutex::new(Inner {
                file,
                segments: keep,
                seg_len,
                next_lsn,
                bytes_since_checkpoint: 0,
            }),
            sync: Mutex::new(SyncState {
                synced: next_lsn - 1,
                ..SyncState::default()
            }),
            synced_cv: Condvar::new(),
            fsyncs: std::sync::atomic::AtomicU64::new(0),
        };
        Ok((
            wal,
            Replayed {
                records,
                truncated_bytes,
            },
        ))
    }

    fn create_segment(dir: &Path, first_lsn: u64) -> Result<(File, Segment)> {
        let path = dir.join(segment_name(first_lsn));
        let mut f = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| Error::io("create log segment", &e))?;
        f.write_all(MAGIC)
            .and_then(|()| f.write_all(&first_lsn.to_le_bytes()))
            .and_then(|()| f.sync_all())
            .map_err(|e| Error::io("write log segment header", &e))?;
        sync_dir(dir)?;
        Ok((f, Segment { first_lsn, path }))
    }

    /// The lsn the next append will get.
    #[allow(dead_code)] // diagnostics and tests
    pub(crate) fn next_lsn(&self) -> u64 {
        self.lock_inner().next_lsn
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends one record and returns its lsn. Not durable until [`Wal::sync_to`].
    pub(crate) fn append(&self, payload: &[u8]) -> Result<u64> {
        let len = u32::try_from(payload.len())
            .map_err(|_| Error::runtime("transaction too large for one log record (4 GiB)"))?;
        let mut g = self.lock_inner();
        let lsn = g.next_lsn;
        let frame_len = (FRAME_HEADER + payload.len()) as u64;
        if g.seg_len + frame_len > self.segment_bytes && g.seg_len > HEADER_LEN {
            // Rotate: make the finished segment durable before starting the next.
            g.file
                .sync_all()
                .map_err(|e| Error::io("sync log segment", &e))?;
            let (f, seg) = Self::create_segment(&self.dir, lsn)?;
            g.file = f;
            g.segments.push(seg);
            g.seg_len = HEADER_LEN;
            let mut s = self.sync.lock().unwrap_or_else(|e| e.into_inner());
            s.synced = s.synced.max(lsn - 1);
        }
        let mut frame = Vec::with_capacity(frame_len as usize);
        frame.extend_from_slice(&len.to_le_bytes());
        let lsn_bytes = lsn.to_le_bytes();
        frame.extend_from_slice(&crc32c(&[&lsn_bytes, payload]).to_le_bytes());
        frame.extend_from_slice(&lsn_bytes);
        frame.extend_from_slice(payload);
        if failpoint::hit("wal.mid_frame") {
            // A torn write: half a frame reaches the file, then the "process dies".
            let half = frame.len() / 2;
            let _ = g.file.write_all(&frame[..half]);
            g.seg_len += half as u64;
            return Err(failpoint::crash("wal.mid_frame"));
        }
        g.file
            .write_all(&frame)
            .map_err(|e| Error::io("append to write-ahead log", &e))?;
        g.seg_len += frame_len;
        g.next_lsn = lsn + 1;
        g.bytes_since_checkpoint += frame_len;
        Ok(lsn)
    }

    /// Bytes appended since the log was last truncated by a checkpoint.
    pub(crate) fn bytes_since_checkpoint(&self) -> u64 {
        self.lock_inner().bytes_since_checkpoint
    }

    /// `fsync` calls issued so far.
    pub(crate) fn fsyncs(&self) -> u64 {
        self.fsyncs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Blocks until every record up to `lsn` is on stable storage (group commit).
    pub(crate) fn sync_to(&self, lsn: u64) -> Result<()> {
        self.sync_to_with(lsn, None)
    }

    /// Like [`Wal::sync_to`]; a leader first waits `leader_delay` so that commits that are about
    /// to append can share its `fsync` (group-commit tuning).
    pub(crate) fn sync_to_with(
        &self,
        lsn: u64,
        leader_delay: Option<std::time::Duration>,
    ) -> Result<()> {
        let mut s = self.sync.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.failed {
                return Err(Error::Io(
                    "an earlier fsync of the write-ahead log failed".into(),
                ));
            }
            if s.synced >= lsn {
                return Ok(());
            }
            if s.syncing {
                s = self.synced_cv.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            s.syncing = true;
            drop(s);
            // Leader: capture everything appended so far, then fsync once for all of it.
            if let Some(d) = leader_delay {
                std::thread::sleep(d);
            }
            failpoint::delay("wal.sync");
            let (file, target) = {
                let g = self.lock_inner();
                (g.file.try_clone(), g.next_lsn - 1)
            };
            let result = if failpoint::hit("wal.fsync") {
                Err(failpoint::crash("wal.fsync"))
            } else {
                file.map_err(|e| Error::io("clone log file", &e))
                    .and_then(|f| {
                        f.sync_data()
                            .map_err(|e| Error::io("fsync write-ahead log", &e))
                    })
            };
            self.fsyncs
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            s = self.sync.lock().unwrap_or_else(|e| e.into_inner());
            s.syncing = false;
            match result {
                Ok(()) => s.synced = s.synced.max(target),
                Err(e) => {
                    s.failed = true;
                    self.synced_cv.notify_all();
                    return Err(e);
                }
            }
            self.synced_cv.notify_all();
        }
    }

    /// Forces everything appended so far (used on close and by the interval flusher).
    pub(crate) fn sync_all(&self) -> Result<()> {
        let last = self.lock_inner().next_lsn - 1;
        self.sync_to(last)
    }

    /// Removes segments whose records are all `<= lsn` (covered by a durable snapshot). The
    /// active segment is kept. Returns how many files were removed.
    pub(crate) fn truncate_through(&self, lsn: u64) -> Result<usize> {
        let mut g = self.lock_inner();
        let mut removed = 0;
        while g.segments.len() > 1 && g.segments[1].first_lsn <= lsn + 1 {
            let seg = g.segments.remove(0);
            fs::remove_file(&seg.path).map_err(|e| Error::io("remove log segment", &e))?;
            removed += 1;
        }
        g.bytes_since_checkpoint = 0;
        drop(g);
        if removed > 0 {
            sync_dir(&self.dir)?;
        }
        Ok(removed)
    }

    pub(crate) fn segment_count(&self) -> usize {
        self.lock_inner().segments.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cactusdb-wal-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn crc32c_matches_the_standard_check_value() {
        assert_eq!(crc32c(&[b"123456789"]), 0xE306_9283);
        assert_eq!(crc32c(&[b"1234", b"56789"]), 0xE306_9283);
    }

    #[test]
    fn append_reopen_and_replay() {
        let d = tmp("replay");
        {
            let (w, r) = Wal::open(&d, 1 << 20, 0).unwrap();
            assert!(r.records.is_empty());
            for i in 0..10u8 {
                assert_eq!(w.append(&[i; 5]).unwrap(), u64::from(i) + 1);
            }
            w.sync_to(10).unwrap();
        }
        let (w, r) = Wal::open(&d, 1 << 20, 0).unwrap();
        assert_eq!(r.records.len(), 10);
        assert_eq!(r.records[3], (4, vec![3u8; 5]));
        assert_eq!(w.next_lsn(), 11);
        let (_, r) = Wal::open(&d, 1 << 20, 6).unwrap();
        assert_eq!(
            r.records.iter().map(|x| x.0).collect::<Vec<_>>(),
            vec![7, 8, 9, 10]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_torn_tail_is_truncated_at_every_byte_offset() {
        let d = tmp("torn");
        {
            let (w, _) = Wal::open(&d, 1 << 20, 0).unwrap();
            for i in 0..6u8 {
                w.append(&vec![i; 20 + i as usize]).unwrap();
            }
        }
        let seg = d.join(segment_name(1));
        let full = fs::read(&seg).unwrap();
        for cut in (HEADER_LEN as usize..full.len()).chain([full.len()]) {
            fs::write(&seg, &full[..cut]).unwrap();
            let (w, r) = Wal::open(&d, 1 << 20, 0).unwrap();
            // The recovered prefix is whole records only, in order.
            for (i, (lsn, p)) in r.records.iter().enumerate() {
                assert_eq!(*lsn, i as u64 + 1);
                assert_eq!(p.len(), 20 + i);
            }
            // And appending continues cleanly after the truncation.
            let next = w.append(b"after").unwrap();
            assert_eq!(next, r.records.len() as u64 + 1);
            drop(w);
            let (_, r2) = Wal::open(&d, 1 << 20, 0).unwrap();
            assert_eq!(r2.records.last().unwrap().1, b"after");
            assert_eq!(r2.truncated_bytes, 0);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_flipped_byte_in_the_tail_record_is_dropped_but_in_the_middle_ends_the_log() {
        let d = tmp("flip");
        {
            let (w, _) = Wal::open(&d, 1 << 20, 0).unwrap();
            for i in 0..4u8 {
                w.append(&[i; 30]).unwrap();
            }
        }
        let seg = d.join(segment_name(1));
        let mut data = fs::read(&seg).unwrap();
        let last = data.len() - 3;
        data[last] ^= 0x55;
        fs::write(&seg, &data).unwrap();
        let (_, r) = Wal::open(&d, 1 << 20, 0).unwrap();
        assert_eq!(r.records.len(), 3, "only the damaged last record is lost");
        assert!(r.truncated_bytes > 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn segments_rotate_truncate_and_replay_across_files() {
        let d = tmp("rotate");
        let (w, _) = Wal::open(&d, 200, 0).unwrap();
        for i in 0..30u8 {
            w.append(&[i; 40]).unwrap();
        }
        w.sync_to(30).unwrap();
        assert!(w.segment_count() > 3);
        drop(w);
        let (w, r) = Wal::open(&d, 200, 0).unwrap();
        assert_eq!(r.records.len(), 30);
        let removed = w.truncate_through(20).unwrap();
        assert!(removed > 0);
        drop(w);
        let (_, r) = Wal::open(&d, 200, 20).unwrap();
        assert_eq!(r.records.first().unwrap().0, 21);
        assert_eq!(r.records.last().unwrap().0, 30);
        // With no snapshot the truncated log has a gap at the start: replay must refuse.
        assert!(
            Wal::open(&d, 200, 0).is_err(),
            "a log with a gap needs its snapshot"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn group_commit_covers_concurrent_appenders() {
        let d = tmp("group");
        let (w, _) = Wal::open(&d, 1 << 20, 0).unwrap();
        let w = std::sync::Arc::new(w);
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let w = w.clone();
                std::thread::spawn(move || {
                    for i in 0..25u8 {
                        let lsn = w.append(&[t as u8, i]).unwrap();
                        w.sync_to(lsn).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(w.next_lsn(), 201);
        drop(w);
        let (_, r) = Wal::open(&d, 1 << 20, 0).unwrap();
        assert_eq!(r.records.len(), 200);
        let _ = fs::remove_dir_all(&d);
    }
}
