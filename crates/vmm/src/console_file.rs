//! The guest's console when standard output is a regular file: kept to a
//! bound while nobody reads it.
//!
//! A host that sends the console to a file (rather than a pipe) follows it
//! and trims it itself while it runs; while it does not, the file would grow
//! for as long as the guest prints, in what may be a memory-backed runtime
//! directory. So once the file holds more than `limits.console_file_bytes`,
//! the VMM keeps only its newest quarter, unless a reader holds a lock on it.
//!
//! The contract with the reader:
//! - A reader that follows the file holds a shared `flock` on a descriptor of
//!   its own for as long as it does. The VMM rewrites the file only under an
//!   exclusive lock it takes without waiting: while a reader holds its lock
//!   the file is never rewritten, and trimming it is the reader's business.
//! - A reader that opens a file a VMM may be writing takes its shared lock
//!   before it looks at the size, so it never sees a rewrite half done.
//! - A rewrite leaves `spark: console: dropped the oldest N bytes`, then the
//!   newest output, from the start of a line where one begins close enough.
//!   A reader that did not hold the lock knows the file was rewritten when
//!   it is shorter than what it had read, and reads it again from the start.
//! - The newest output is read back through the VMM's own descriptor (the
//!   confined VMM cannot open the path again), so the host opens it for
//!   reading and writing. Opened write-only, the rewrite keeps only the line.

use std::fs::File;
use std::io::{self, Write};

/// `limits.console_file_bytes` when the configuration leaves it out.
pub const DEFAULT_BYTES: u64 = 16 << 20;

/// The console's output: the bounded file when standard output is a
/// regular file and `limit` is not 0, standard output as it is otherwise.
pub fn output(limit: u64) -> Box<dyn Write + Send> {
    if limit != 0
        && let Some(file) = stdout_file()
    {
        return Box::new(Bounded::new(file, limit));
    }
    Box::new(io::stdout())
}

/// A descriptor of standard output's open file, when that is a regular file.
#[cfg(unix)]
fn stdout_file() -> Option<File> {
    use std::os::fd::AsFd;
    let file = File::from(io::stdout().as_fd().try_clone_to_owned().ok()?);
    file.metadata().ok()?.is_file().then_some(file)
}

/// On Windows the host's handle is append-only, which cannot be truncated:
/// the console is left unbounded there.
#[cfg(not(unix))]
fn stdout_file() -> Option<File> {
    None
}

/// At most this much of the kept output is skipped to start at a line.
const LINE_SEARCH: usize = 4096;

/// A console file kept to `limit` bytes while no reader holds a lock on it.
pub struct Bounded {
    file: File,
    limit: u64,
    /// The rewrite failed once: the file is left as it is from then on.
    failed: bool,
}

impl Bounded {
    pub fn new(file: File, limit: u64) -> Self {
        Self {
            file,
            limit,
            failed: false,
        }
    }

    /// Rewrites the file when it holds more than the limit and no reader
    /// holds a lock. True when it did.
    fn keep_bound(&mut self) -> bool {
        if self.failed {
            return false;
        }
        match self.size() {
            Ok(size) if size > self.limit => {}
            Ok(_) => return false,
            Err(e) => {
                self.give_up(&e);
                return false;
            }
        }
        match self.file.try_lock() {
            Ok(()) => {}
            // A reader follows the file and trims it.
            Err(std::fs::TryLockError::WouldBlock) => return false,
            Err(std::fs::TryLockError::Error(e)) => {
                self.give_up(&e);
                return false;
            }
        }
        let rewritten = self.rewrite();
        let _ = self.file.unlock();
        match rewritten {
            Ok(done) => done,
            Err(e) => {
                self.give_up(&e);
                false
            }
        }
    }

    /// The file's size. Its end, not `fstat`: the macOS sandbox refuses
    /// `fstat` on a write-only descriptor of a file outside the VM's own.
    /// Moving the offset to the end changes nothing for an `O_APPEND`
    /// descriptor, and is where the next write goes for any other.
    fn size(&self) -> io::Result<u64> {
        io::Seek::seek(&mut &self.file, io::SeekFrom::End(0))
    }

    fn give_up(&mut self, e: &io::Error) {
        self.failed = true;
        eprintln!(
            "spark: console: cannot keep the console file to {} bytes: {e}",
            self.limit
        );
    }

    /// Under the lock: keeps the newest quarter of the limit.
    fn rewrite(&self) -> io::Result<bool> {
        let size = self.size()?;
        if size <= self.limit {
            return Ok(false);
        }
        let keep = (self.limit / 4).min(size);
        let start = size - keep;
        // `keep` is at most a quarter of the limit, which fits in memory.
        let mut tail = vec![0; usize::try_from(keep).map_err(io::Error::other)?];
        let tail = match read_at(&self.file, &mut tail, start) {
            Ok(()) => {
                let cut = tail[..tail.len().min(LINE_SEARCH)]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(0, |i| i + 1);
                tail.drain(..cut);
                tail
            }
            // Opened write-only: nothing can be kept.
            Err(e) if e.raw_os_error() == Some(ebadf()) => Vec::new(),
            Err(e) => return Err(e),
        };
        let dropped = size - tail.len() as u64;
        self.file.set_len(0)?;
        let mut file = &self.file;
        // Opened without O_APPEND, the shared offset is still past the end.
        io::Seek::seek(&mut file, io::SeekFrom::Start(0))?;
        let mut text = format!("spark: console: dropped the oldest {dropped} bytes\n").into_bytes();
        text.extend_from_slice(&tail);
        file.write_all(&text)?;
        Ok(true)
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(not(unix))]
fn read_at(_: &File, _: &mut [u8], _: u64) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(unix)]
fn ebadf() -> i32 {
    libc::EBADF
}

#[cfg(not(unix))]
fn ebadf() -> i32 {
    -1
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.file).write(buf)
    }

    /// The console writes a chunk, then flushes: the bound is checked once
    /// per chunk.
    fn flush(&mut self) -> io::Result<()> {
        self.keep_bound();
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Read;

    fn console_file(dir: &std::path::Path) -> (std::path::PathBuf, File) {
        let path = dir.join("console.log");
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        (path, file)
    }

    fn contents(path: &std::path::Path) -> Vec<u8> {
        let mut out = Vec::new();
        File::open(path).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    fn lines(from: usize, to: usize) -> Vec<u8> {
        (from..to)
            .flat_map(|i| format!("line {i:07}\n").into_bytes())
            .collect()
    }

    #[test]
    fn keeps_the_newest_output_once_over_the_limit() {
        let dir = tempdir();
        let (path, file) = console_file(dir.path());
        let mut out = Bounded::new(file, 64 << 10);
        // 13 bytes a line: 10000 lines are well past 64 KiB.
        for i in 0..10_000 {
            out.write_all(&lines(i, i + 1)).unwrap();
            out.flush().unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() <= (64 << 10) + 13);
        }
        let text = contents(&path);
        let text = String::from_utf8(text).unwrap();
        let (first, rest) = text.split_once('\n').unwrap();
        assert!(
            first.starts_with("spark: console: dropped the oldest "),
            "{first}"
        );
        // What is kept is whole lines, the last of them the newest.
        assert!(rest.starts_with("line "), "{rest:.40}");
        assert!(rest.ends_with("line 0009999\n"));
        let numbers: Vec<u32> = rest
            .lines()
            .map(|l| l["line ".len()..].parse().unwrap())
            .collect();
        assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1));
        let dropped: u64 = first["spark: console: dropped the oldest ".len()..]
            .trim_end_matches(" bytes")
            .parse()
            .unwrap();
        assert!(dropped > 3 * (64 << 10) / 4 - 13 * 2, "{dropped}");
    }

    #[test]
    fn leaves_the_file_to_a_reader_that_holds_a_lock() {
        let dir = tempdir();
        let (path, file) = console_file(dir.path());
        let reader = File::open(&path).unwrap();
        reader.lock_shared().unwrap();
        let mut out = Bounded::new(file, 1 << 10);
        out.write_all(&lines(0, 200)).unwrap();
        out.flush().unwrap();
        assert_eq!(contents(&path), lines(0, 200));
        // The reader is gone: the next chunk brings the file to the bound.
        drop(reader);
        out.write_all(&lines(200, 201)).unwrap();
        out.flush().unwrap();
        let text = contents(&path);
        assert!(text.starts_with(b"spark: console: dropped the oldest "));
        assert!(text.ends_with(&lines(200, 201)));
        assert!(text.len() < 1 << 10);
    }

    #[test]
    fn a_write_only_file_keeps_only_the_note() {
        let dir = tempdir();
        let path = dir.path().join("console.log");
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        let mut out = Bounded::new(file, 1 << 10);
        out.write_all(&lines(0, 100)).unwrap();
        out.flush().unwrap();
        assert_eq!(
            contents(&path),
            format!("spark: console: dropped the oldest {} bytes\n", 1300).into_bytes()
        );
        // And it goes on writing after it.
        out.write_all(b"more\n").unwrap();
        assert!(contents(&path).ends_with(b"bytes\nmore\n"));
    }

    #[test]
    fn a_file_without_append_is_rewritten_from_its_start() {
        let dir = tempdir();
        let path = dir.path().join("console.log");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut out = Bounded::new(file, 1 << 10);
        out.write_all(&lines(0, 100)).unwrap();
        out.flush().unwrap();
        out.write_all(b"after\n").unwrap();
        let text = contents(&path);
        assert!(text.starts_with(b"spark: console: dropped the oldest "));
        assert!(text.ends_with(b"line 0000099\nafter\n"));
        assert!(!text.contains(&0));
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> TempDir {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "spark-console-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}
