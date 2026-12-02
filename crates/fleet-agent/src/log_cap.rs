//! A bound on the agent's own log file (review w46-3).
//!
//! Under launchd the plist points stdout and stderr at
//! `~/Library/Logs/fleet-agent.log`; launchd appends and never rotates, and a
//! laptop off the VPN writes a `dialling again` line a minute plus one line
//! per hook of every running session. The hub's log is bounded by its hourly
//! files, a Linux agent's by the journal; this file had no bound at all.
//!
//! So the agent caps the file it is writing to itself: when stderr IS the log
//! file and it has grown past [`MAX_BYTES`], its last [`KEEP_BYTES`] are
//! copied to `<log>.1` and the file is cut to nothing. launchd opened it
//! `O_APPEND`, so writing goes on at the new end.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Past this the log is cut.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// What is kept of it, in `<log>.1`.
pub const KEEP_BYTES: u64 = 1024 * 1024;
/// How often a running agent looks again.
const EVERY: Duration = Duration::from_secs(3600);

/// `<log>.1`, beside the log.
pub fn kept_path(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Cut `log` when `fd` is that very file (same device and inode), a regular
/// file larger than `max`: its last `keep` bytes go to [`kept_path`] first.
/// `Ok(true)` when it was cut. Anything else (a terminal, the journal's
/// socket, another file) is left alone.
// `st_size`, `st_dev` and `st_ino` are different integer types on Linux and
// macOS: the casts are needed on one and flagged on the other.
#[allow(clippy::unnecessary_cast)]
pub fn cap(fd: RawFd, log: &Path, max: u64, keep: u64) -> std::io::Result<bool> {
    // SAFETY: `fstat` writes one `stat` through a valid pointer; a bad `fd`
    // is an error return, not undefined behaviour.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG || (st.st_size as u64) <= max {
        return Ok(false);
    }
    let Ok(meta) = std::fs::metadata(log) else {
        return Ok(false);
    };
    if meta.dev() != st.st_dev as u64 || meta.ino() != st.st_ino as u64 {
        return Ok(false);
    }
    let mut tail = Vec::new();
    {
        let mut f = std::fs::File::open(log)?;
        f.seek(SeekFrom::Start(meta.len().saturating_sub(keep)))?;
        f.take(keep).read_to_end(&mut tail)?;
    }
    // Whole lines only: drop the cut first one.
    let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        o.open(kept_path(log))?.write_all(&tail[start..])?;
    }
    // SAFETY: `ftruncate` on a descriptor this process owns.
    if unsafe { libc::ftruncate(fd, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(true)
}

/// Cap the agent's log now and once an hour for as long as it runs. A no-op
/// wherever stderr is not `log` (systemd's journal, a terminal).
pub fn watch_stderr(log: PathBuf) {
    let once = move || match cap(libc::STDERR_FILENO, &log, MAX_BYTES, KEEP_BYTES) {
        Ok(true) => tracing::info!(
            kept = %kept_path(&log).display(),
            "the log passed {} MiB and was cut; its end is kept",
            MAX_BYTES / (1024 * 1024)
        ),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "could not cap the log"),
    };
    once();
    let _ = std::thread::Builder::new()
        .name("log-cap".into())
        .spawn(move || loop {
            std::thread::sleep(EVERY);
            once();
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn appender(path: &Path) -> std::fs::File {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_log_past_the_cap_keeps_its_end_and_goes_on_from_empty() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("fleet-agent.log");
        let mut f = appender(&log);
        for i in 0..200 {
            writeln!(f, "line {i:04}").unwrap();
        }
        // Under the cap: untouched.
        assert!(!cap(f.as_raw_fd(), &log, 1 << 20, 64).unwrap());
        assert!(cap(f.as_raw_fd(), &log, 1000, 64).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        let kept = std::fs::read_to_string(kept_path(&log)).unwrap();
        assert!(kept.ends_with("line 0199\n"), "{kept:?}");
        assert!(kept.starts_with("line "), "whole lines only: {kept:?}");
        assert!(kept.len() <= 64);
        // The appender writes on at the new end.
        writeln!(f, "after").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "after\n");
    }

    #[test]
    fn another_file_or_a_non_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("fleet-agent.log");
        let other = dir.path().join("other.log");
        std::fs::write(&log, vec![b'x'; 4096]).unwrap();
        let mut f = appender(&other);
        f.write_all(&[b'y'; 4096]).unwrap();
        // stderr is `other`, not the log: neither is cut.
        assert!(!cap(f.as_raw_fd(), &log, 100, 10).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 4096);
        assert_eq!(std::fs::metadata(&other).unwrap().len(), 4096);
        // A pipe is no regular file.
        let (r, _w) = std::io::pipe().unwrap();
        assert!(!cap(r.as_raw_fd(), &log, 100, 10).unwrap());
        assert!(!kept_path(&log).exists());
    }
}
