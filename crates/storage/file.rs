use std::fs::{File as OsFile, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// `File` wraps a destination file for concurrent chunk writes +
/// pre-allocation.
///
/// Chunk writes never overlap (chunk boundaries are disjoint), so concurrent
/// positioned writes are safe without a lock — the OS positions the write at
/// the given offset, mirroring Go's `os.File.WriteAt`. We hold a single
/// `OsFile` per task.
#[derive(Debug)]
pub struct File {
    path: PathBuf,
    f: Option<OsFile>,
}

impl File {
    /// Opens (creating as needed) the destination file at dir/name. If size is
    /// known (>0), the file is pre-allocated to size so chunk writes can land
    /// at any offset without the file growing mid-write. size<0 keeps it as a
    /// plain grow-as-you-write file for sizeless streams.
    pub fn open_for_write(dir: &str, name: &str, size: i64) -> io::Result<File> {
        Self::open_for_write_policy(dir, name, size, true, false)
    }

    pub fn open_for_write_policy(
        dir: &str,
        name: &str,
        size: i64,
        preallocate: bool,
        truncate: bool,
    ) -> io::Result<File> {
        if name.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no output filename",
            ));
        }
        let dir = if dir.is_empty() { "." } else { dir };
        std::fs::create_dir_all(dir).map_err(|e| io::Error::other(format!("mkdir {dir}: {e}")))?;
        let path = Path::new(dir).join(name);
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(truncate);
        #[cfg(unix)]
        opts.mode(0o644);
        let f = opts
            .open(&path)
            .map_err(|e| io::Error::other(format!("open {}: {e}", path.display())))?;
        if preallocate && size > 0 {
            f.set_len(size as u64).map_err(|e| {
                io::Error::other(format!("truncate {} to {size}: {e}", path.display()))
            })?;
        }
        Ok(File { path, f: Some(f) })
    }

    pub fn truncate(&self, size: i64) -> io::Result<()> {
        let size = u64::try_from(size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "negative file size"))?;
        match &self.f {
            Some(f) => f.set_len(size),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "file closed")),
        }
    }

    /// Writes b at the given offset. Safe for concurrent use ONLY when
    /// callers write non-overlapping byte ranges (the download engine
    /// guarantees this via chunk boundaries).
    pub fn write_at(&self, b: &[u8], off: i64) -> io::Result<usize> {
        let off = u64::try_from(off)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "negative write offset"))?;
        match &self.f {
            Some(f) => positioned_write(f, b, off),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "file closed")),
        }
    }

    /// ReadAt is used by checksum verify after the download completes.
    pub fn read_at(&self, p: &mut [u8], off: i64) -> io::Result<usize> {
        let off = u64::try_from(off)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "negative read offset"))?;
        match &self.f {
            Some(f) => positioned_read(f, p, off),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "file closed")),
        }
    }

    /// Sync flushes pending writes to disk (called once when a task
    /// completes).
    pub fn sync(&self) -> io::Result<()> {
        match &self.f {
            Some(f) => f.sync_all(),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "file closed")),
        }
    }

    /// Close closes the underlying file. Idempotent: a second call is a
    /// no-op, so the engine can call it defensively on both a defer and an
    /// explicit shutdown path.
    pub fn close(&mut self) -> io::Result<()> {
        if let Some(f) = self.f.take() {
            drop(f);
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends the whole slice at the current end of file (used for log
    /// mirrors; Go's logger appends via O_APPEND).
    pub fn append(&self, b: &[u8]) -> io::Result<()> {
        let f = match &self.f {
            Some(f) => f,
            None => return Err(io::Error::new(io::ErrorKind::NotConnected, "file closed")),
        };
        let mut off = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut written = 0usize;
        while written < b.len() {
            let n = positioned_write(f, &b[written..], off)?;
            off += n as u64;
            written += n;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "append made no progress",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn write_all_at<F: std::os::unix::fs::FileExt>(f: &F, b: &[u8], off: u64) -> io::Result<usize> {
    let mut pos = off;
    let mut written = 0;
    while written < b.len() {
        let n = f.write_at(&b[written..], pos)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "positioned write made no progress",
            ));
        }
        written += n;
        pos += n as u64;
    }
    Ok(written)
}

#[cfg(unix)]
fn positioned_write(f: &OsFile, b: &[u8], off: u64) -> io::Result<usize> {
    write_all_at(f, b, off)
}

#[cfg(unix)]
fn positioned_read(f: &OsFile, p: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.read_at(p, off)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("odm-storage-test-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn test_open_for_write_preallocates() {
        let dir = tempdir("prealloc");
        let mut f = File::open_for_write(dir.to_str().unwrap(), "blob.bin", 1 << 16).unwrap();
        let _ = f.close();
        let info = std::fs::metadata(dir.join("blob.bin")).unwrap();
        assert_eq!(info.len(), (1 << 16) as u64);
    }

    #[test]
    fn test_open_for_write_sizeless_stream() {
        let dir = tempdir("stream");
        let mut f = File::open_for_write(dir.to_str().unwrap(), "stream.dat", -1).unwrap();
        let info = std::fs::metadata(dir.join("stream.dat")).unwrap();
        assert_eq!(info.len(), 0);
        f.write_at(b"hello", 0).unwrap();
        let info = std::fs::metadata(dir.join("stream.dat")).unwrap();
        assert_eq!(info.len(), 5);
        let _ = f.close();
    }

    #[test]
    fn test_open_for_write_policy_avoids_preallocation_and_truncates_stale_data() {
        let dir = tempdir("policy");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.part");
        std::fs::write(&path, b"stale trailing bytes").unwrap();

        let f =
            File::open_for_write_policy(dir.to_str().unwrap(), "shared.part", 1024, false, true)
                .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        f.write_at(b"new", 0).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 3);
    }

    #[test]
    fn test_open_for_write_creates_missing_dir() {
        let dir = tempdir("nested");
        let nested = dir.join("a").join("b").join("c");
        let mut f = File::open_for_write(nested.to_str().unwrap(), "x.bin", 4).unwrap();
        let _ = f.close();
        assert!(std::fs::metadata(&nested).unwrap().is_dir());
    }

    #[test]
    fn test_open_for_write_rejects_empty_name() {
        let dir = tempdir("empty-name");
        assert!(File::open_for_write(dir.to_str().unwrap(), "", 1).is_err());
    }

    #[test]
    fn test_file_write_at_read_at_round_trip() {
        let dir = tempdir("rw");
        let f = File::open_for_write(dir.to_str().unwrap(), "rw.bin", 1 << 14).unwrap();
        let payload = vec![b'Z'; 4096];
        f.write_at(&payload, 1 << 13).unwrap();
        let mut got = vec![0u8; payload.len()];
        f.read_at(&mut got, 1 << 13).unwrap();
        assert_eq!(got, payload);
        f.sync().unwrap();
    }

    #[test]
    fn test_file_concurrent_write_at_no_overlap() {
        let dir = tempdir("concurrent");
        let mut f =
            File::open_for_write(dir.to_str().unwrap(), "concurrent.bin", (256 * 32) as i64)
                .unwrap();
        std::thread::scope(|scope| {
            for i in 0..32usize {
                let f = &f;
                scope.spawn(move || {
                    let payload = vec![b'A' + (i % 26) as u8; 256];
                    f.write_at(&payload, (i * 256) as i64).unwrap();
                });
            }
        });
        f.sync().unwrap();
        let mut got = vec![0u8; 256 * 32];
        f.read_at(&mut got, 0).unwrap();
        for i in 0..32usize {
            for j in 0..256 {
                assert_eq!(
                    got[i * 256 + j],
                    b'A' + (i % 26) as u8,
                    "chunk {i} byte {j} torn"
                );
            }
        }
        let _ = f.close();
    }

    #[test]
    fn test_file_close_idempotent() {
        let dir = tempdir("close");
        let mut f = File::open_for_write(dir.to_str().unwrap(), "tmp.bin", 4).unwrap();
        f.close().unwrap();
        f.close().unwrap();
    }

    #[test]
    fn test_write_at_rejects_negative_offset() {
        let dir = tempdir("negative-offset");
        let f = File::open_for_write(dir.to_str().unwrap(), "x.bin", 8).unwrap();
        assert_eq!(
            f.write_at(b"x", -1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            f.read_at(&mut [0u8; 1], -1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_write_all_at_retries_short_writes() {
        use std::os::unix::fs::FileExt;

        #[derive(Default)]
        struct ShortWriter {
            writes: std::sync::Mutex<Vec<(u64, usize)>>,
        }
        impl FileExt for ShortWriter {
            fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
                self.writes.lock().unwrap().push((offset, buf.len()));
                Ok(buf.len().min(3))
            }
            fn read_at(&self, _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
                Ok(0)
            }
        }

        let w = ShortWriter::default();
        let payload = vec![b'a'; 11];
        assert_eq!(super::write_all_at(&w, &payload, 5).unwrap(), 11);
        assert_eq!(
            *w.writes.lock().unwrap(),
            vec![(5, 11), (8, 8), (11, 5), (14, 2)]
        );
    }
}
