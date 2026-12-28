//! Архив глазами декодера: начало — из файла на диске (он обрезается с конца по ходу
//! распаковки), а оглавление в конце — из сохранённой копии в памяти.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct Inner {
    file: File,
    real_len: AtomicU64,
    tail_start: u64,
    tail: Arc<Vec<u8>>,
}

/// Общий доступ к обрезаемому архиву: можно читать через [`SplicedReader`] (сразу из нескольких
/// потоков) и обрезать.
#[derive(Clone)]
pub struct ArchiveFile {
    inner: Arc<Inner>,
}

/// Прочитать с места `pos`, не трогая общую позицию файла.
fn read_at(file: &File, buf: &mut [u8], pos: u64) -> io::Result<usize> {
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buf, pos);
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, pos);
}

impl ArchiveFile {
    pub fn open(path: &Path, writable: bool, tail_start: u64, tail: Arc<Vec<u8>>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        let real_len = AtomicU64::new(file.metadata()?.len());
        Ok(Self { inner: Arc::new(Inner { file, real_len, tail_start, tail }) })
    }

    pub fn reader(&self) -> SplicedReader {
        SplicedReader { af: self.clone(), pos: 0 }
    }

    pub fn real_len(&self) -> u64 {
        self.inner.real_len.load(Ordering::Acquire)
    }

    /// Обрезает файл архива; возвращает, сколько байт освобождено.
    pub fn truncate(&self, len: u64) -> io::Result<u64> {
        let real_len = self.real_len();
        if len >= real_len {
            return Ok(0);
        }
        self.inner.file.set_len(len)?;
        self.inner.real_len.store(len, Ordering::Release);
        Ok(real_len - len)
    }
}

#[derive(Clone)]
pub struct SplicedReader {
    af: ArchiveFile,
    pos: u64,
}

impl Read for SplicedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let a = &*self.af.inner;
        let real_len = self.af.real_len();
        let logical = a.tail_start + a.tail.len() as u64;
        if self.pos >= logical {
            return Ok(0);
        }
        let n = if self.pos < real_len {
            let want = buf.len().min((real_len - self.pos).min(usize::MAX as u64) as usize);
            read_at(&a.file, &mut buf[..want], self.pos)?
        } else if self.pos >= a.tail_start {
            let i = (self.pos - a.tail_start) as usize;
            let n = buf.len().min(a.tail.len() - i);
            buf[..n].copy_from_slice(&a.tail[i..i + n]);
            n
        } else {
            return Err(io::Error::other(tf!(
                "попытка прочитать уже освобождённую часть архива (смещение {})",
                "attempt to read an already freed part of the archive (offset {})",
                self.pos
            )));
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SplicedReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let logical = self.af.inner.tail_start + self.af.inner.tail.len() as u64;
        let new = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => logical as i128 + d as i128,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, t!("отрицательная позиция", "negative position")));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}
