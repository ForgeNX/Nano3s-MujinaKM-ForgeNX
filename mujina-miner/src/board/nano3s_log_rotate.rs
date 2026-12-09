//! Size cap for /sharefs/ipc6.log, applied from minerd (Linux side).
//!
//! Why this lives here and not in rtos_core. rtos_core runs on the RT-Smart
//! core and reaches /sharefs through the Linux `sharefs` daemon, which
//! forwards a fixed set of file calls (open, read, write, lseek, close,
//! stat, rename, unlink, mkdir, ...). There is no truncate among them, so
//! ftruncate() from rtos_core never shrinks the file (the old cap logged
//! "truncated" while the log grew to 22.6 MB), and the rename-over-the-log
//! rotation added in .14 fails with EBUSY while the log is open (seen on
//! the device on 2026-12-09: "rotate failed at 2097158 bytes, errno=16").
//!
//! On the Linux side the same file is an ordinary UBIFS file, so the cap
//! is done here, in place:
//!
//! 1. read the last [`KEEP_TAIL_BYTES`] of the log, starting at a line
//!    boundary;
//! 2. truncate the file to zero through a fresh descriptor (same inode, so
//!    the descriptor the sharefs daemon holds stays valid);
//! 3. write the kept tail plus one "rotated" line in a single append.
//!
//! This is safe against the writer only because the daemon opens the log
//! with O_APPEND (checked on the device via /proc/<pid>/fdinfo: flags
//! 0502001, O_WRONLY|O_APPEND): its next write lands at the new end of
//! file instead of its old offset, so no sparse hole of NUL bytes is left
//! behind. Nothing here renames, unlinks or replaces the file.
//!
//! The module depends on std only so it can be built and exercised on a
//! host with a stand-in writer process.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// The log as seen from Linux (a symlink to /mntapp/release/rtt/ipc6.log).
pub const LOG_PATH: &str = "/sharefs/ipc6.log";
/// Rotate once the log reaches this size. Below rtos_core's own 2 MiB cap
/// (`IPC6_LOG_MAX_BYTES`), so that cap, which cannot work, never fires.
pub const ROTATE_AT_BYTES: u64 = 1024 * 1024;
/// How much of the end of the log survives a rotation. About an hour of
/// STATUS and job lines at the observed ~55 KB/h.
pub const KEEP_TAIL_BYTES: u64 = 64 * 1024;
/// How often the watcher looks at the log.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// What one successful rotation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotated {
    /// Size of the log before the rotation.
    pub previous_bytes: u64,
    /// Bytes of old log kept at the start of the new one.
    pub kept_bytes: u64,
}

/// Reads up to `keep` bytes from the end of `file` (whose length is `len`),
/// dropping a leading partial line so the kept text starts on a boundary.
fn read_tail(file: &mut File, len: u64, keep: u64) -> io::Result<Vec<u8>> {
    let start = len.saturating_sub(keep);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.take(len - start).read_to_end(&mut buf)?;
    if start > 0 {
        // The first byte may be mid-line: skip through the first newline.
        match buf.iter().position(|b| *b == b'\n') {
            Some(i) => {
                buf.drain(..=i);
            }
            None => buf.clear(),
        }
    }
    // A line still being written at the moment of the read has no newline
    // yet; do not keep half of it.
    if let Some(i) = buf.iter().rposition(|b| *b == b'\n') {
        buf.truncate(i + 1);
    } else {
        buf.clear();
    }
    Ok(buf)
}

/// Rotates the log at `path` in place if it is at least `rotate_at` bytes.
///
/// Returns `Ok(None)` when there is nothing to do (log missing or small).
/// On error the log is left as it was or empty, never replaced, and the
/// caller decides how loudly to report it.
pub fn rotate_if_needed(path: &Path, rotate_at: u64, keep: u64) -> io::Result<Option<Rotated>> {
    let mut reader = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = reader.metadata()?.len();
    if len < rotate_at {
        return Ok(None);
    }
    let tail = read_tail(&mut reader, len, keep)?;
    drop(reader);

    // Append mode on our descriptor too: set_len(0) needs only write
    // access, and the closing write below must land at the new end of
    // file even if the other writer got a line in first.
    let mut writer = OpenOptions::new().write(true).append(true).open(path)?;
    writer.set_len(0)?;

    let mut out = tail;
    let kept_bytes = out.len() as u64;
    out.extend_from_slice(
        format!(
            "[minerd] ipc6.log rotated (previous {len} bytes, kept last {kept_bytes}, limit {rotate_at})\n"
        )
        .as_bytes(),
    );
    // One write call, so with O_APPEND it cannot interleave inside a line
    // the other writer is appending.
    writer.write_all(&out)?;
    let _ = writer.sync_all();
    Ok(Some(Rotated {
        previous_bytes: len,
        kept_bytes,
    }))
}

/// Result of one watcher tick, for the caller to log.
#[derive(Debug, PartialEq, Eq)]
pub enum Tick {
    Idle,
    Rotated(Rotated),
    /// First failure of a streak; later failures stay silent until a
    /// rotation succeeds or the log drops below the limit again.
    Failed(String),
    /// A failure already reported, still failing.
    StillFailing,
}

/// Remembers whether a failure was already reported, so a persistent error
/// produces one log line and not one per tick.
#[derive(Debug, Default)]
pub struct Watcher {
    failing: bool,
}

impl Watcher {
    pub fn tick(&mut self, path: &Path, rotate_at: u64, keep: u64) -> Tick {
        match rotate_if_needed(path, rotate_at, keep) {
            Ok(Some(r)) => {
                self.failing = false;
                Tick::Rotated(r)
            }
            Ok(None) => {
                self.failing = false;
                Tick::Idle
            }
            Err(e) if self.failing => {
                let _ = e;
                Tick::StillFailing
            }
            Err(e) => {
                self.failing = true;
                Tick::Failed(e.to_string())
            }
        }
    }
}

/// Starts the background watcher once per process.
pub fn spawn_watcher() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("ipc6-log-cap".into())
            .spawn(|| {
                let mut watcher = Watcher::default();
                loop {
                    match watcher.tick(Path::new(LOG_PATH), ROTATE_AT_BYTES, KEEP_TAIL_BYTES) {
                        Tick::Rotated(r) => eprintln!(
                            "[nano3s] ipc6.log rotated in place (previous {} bytes, kept {})",
                            r.previous_bytes, r.kept_bytes
                        ),
                        Tick::Failed(e) => eprintln!("[nano3s] ipc6.log rotation failed: {e}"),
                        Tick::Idle | Tick::StillFailing => {}
                    }
                    std::thread::sleep(CHECK_INTERVAL);
                }
            });
        if let Err(e) = spawned {
            eprintln!("[nano3s] could not start the ipc6.log cap thread: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("km-log-rotate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn line(i: u64) -> String {
        format!("STATUS ghsmm=6175 ghsspd=6090 seq={i:010} pad=0123456789abcdef0123456789abcdef\n")
    }

    fn fill(path: &Path, lines: u64) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for i in 0..lines {
            f.write_all(line(i).as_bytes()).unwrap();
        }
    }

    #[test]
    fn missing_or_small_log_is_left_alone() {
        let d = temp_dir("small");
        let p = d.join("ipc6.log");
        assert_eq!(rotate_if_needed(&p, 1000, 100).unwrap(), None);
        fill(&p, 3);
        let before = std::fs::read(&p).unwrap();
        assert_eq!(rotate_if_needed(&p, 1_000_000, 100).unwrap(), None);
        assert_eq!(std::fs::read(&p).unwrap(), before);
    }

    #[test]
    fn rotation_keeps_whole_lines_and_one_rotated_line() {
        let d = temp_dir("tail");
        let p = d.join("ipc6.log");
        fill(&p, 400);
        let len = std::fs::metadata(&p).unwrap().len();
        let r = rotate_if_needed(&p, 1000, 1000).unwrap().unwrap();
        assert_eq!(r.previous_bytes, len);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains('\0'));
        assert!(text.len() as u64 <= 1000 + 200);
        assert_eq!(text.matches("rotated").count(), 1);
        let mut lines: Vec<&str> = text.lines().collect();
        let last = lines.pop().unwrap();
        assert!(last.starts_with("[minerd] ipc6.log rotated (previous "));
        assert!(!lines.is_empty());
        // Every kept line is a whole, in-order original line ending at the
        // old end of file.
        for l in &lines {
            assert!(
                l.starts_with("STATUS ") && l.len() + 1 == line(0).len(),
                "torn line: {l:?}"
            );
        }
        assert!(lines.last().unwrap().contains("seq=0000000399"));
        assert_eq!(
            r.kept_bytes as usize,
            lines.iter().map(|l| l.len() + 1).sum::<usize>()
        );
    }

    #[test]
    fn same_inode_is_kept() {
        use std::os::unix::fs::MetadataExt;
        let d = temp_dir("inode");
        let p = d.join("ipc6.log");
        fill(&p, 100);
        let before = std::fs::metadata(&p).unwrap().ino();
        rotate_if_needed(&p, 1000, 500).unwrap().unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), before);
        assert!(!d.join("ipc6.log.rot").exists());
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names.len(),
            1,
            "rotation must not leave other files: {names:?}"
        );
    }

    #[test]
    fn open_append_writer_keeps_writing_without_a_hole() {
        let d = temp_dir("writer");
        let p = d.join("ipc6.log");
        // The stand-in for the sharefs daemon: one descriptor opened once,
        // O_APPEND, held for the whole test.
        let mut w = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .unwrap();
        let written = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (wc, sc) = (written.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            let mut i = 0u64;
            while !sc.load(Ordering::Relaxed) {
                w.write_all(line(i).as_bytes()).unwrap();
                i += 1;
                wc.store(i, Ordering::Relaxed);
                if i % 64 == 0 {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        });
        let mut rotations = 0;
        let mut watcher = Watcher::default();
        let mut max_len = 0u64;
        while rotations < 5 {
            match watcher.tick(&p, 50_000, 8_000) {
                Tick::Rotated(_) => rotations += 1,
                Tick::Failed(e) => panic!("rotation failed: {e}"),
                _ => {}
            }
            max_len = max_len.max(std::fs::metadata(&p).unwrap().len());
            std::thread::sleep(Duration::from_millis(1));
        }
        // Let the writer land lines after the last rotation.
        std::thread::sleep(Duration::from_millis(30));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let data = std::fs::read(&p).unwrap();
        assert!(!data.contains(&0), "NUL bytes: the writer left a hole");
        let text = String::from_utf8(data).unwrap();
        let mut last_seq: Option<u64> = None;
        let mut descents = 0;
        for l in text.lines() {
            if l.starts_with("[minerd] ipc6.log rotated") {
                continue;
            }
            assert!(
                l.starts_with("STATUS ") && l.len() + 1 == line(0).len(),
                "torn line: {l:?}"
            );
            let seq: u64 = l.split("seq=").nth(1).unwrap()[..10].parse().unwrap();
            if last_seq.is_some_and(|prev| seq < prev) {
                // A line the writer appended between the truncate and the
                // tail write sits ahead of the tail: at most one per
                // rotation, and only whole lines.
                descents += 1;
            }
            last_seq = Some(seq);
        }
        assert!(
            descents <= rotations,
            "{descents} reordered lines in {rotations} rotations"
        );
        // The writer's newest line is the end of the same file.
        assert_eq!(last_seq.unwrap(), written.load(Ordering::Relaxed) - 1);
        // Never far above the limit: 50 KB limit plus what one tick lets in.
        assert!(max_len < 50_000 + 200_000, "log grew to {max_len}");
    }

    #[test]
    fn failure_is_reported_once_per_streak() {
        let d = temp_dir("fail");
        // A directory where the log should be: opening it for writing
        // fails every time.
        let p = d.join("ipc6.log");
        std::fs::create_dir(&p).unwrap();
        let mut w = Watcher::default();
        let first = w.tick(&p, 0, 0);
        assert!(matches!(first, Tick::Failed(_)), "{first:?}");
        assert_eq!(w.tick(&p, 0, 0), Tick::StillFailing);
        assert_eq!(w.tick(&p, 0, 0), Tick::StillFailing);
    }
}
