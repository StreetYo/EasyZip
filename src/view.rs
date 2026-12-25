//! Архив глазами декодера: начало — из файла на диске (он обрезается с конца по ходу
//! распаковки), а оглавление в конце — из сохранённой копии в памяти.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct Inner {
    file: File,
    real_len: u64,
    tail_start: u64,
    tail: Arc<Vec<u8>>,
}

/// Общий доступ к обрезаемому архиву: можно читать через [`SplicedReader`] и обрезать.
#[derive(Clone)]
pub struct ArchiveFile {
    inner: Arc<Mutex<Inner>>,
}

impl ArchiveFile {
    pub fn open(path: &Path, writable: bool, tail_start: u64, tail: Arc<Vec<u8>>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        let real_len = file.metadata()?.len();
        Ok(Self { inner: Arc::new(Mutex::new(Inner { file, real_len, tail_start, tail })) })
    }

    pub fn reader(&self) -> SplicedReader {
        SplicedReader { af: self.clone(), pos: 0 }
    }

    pub fn real_len(&self) -> u64 {
        self.inner.lock().unwrap().real_len
    }

    /// Обрезает файл архива; возвращает, сколько байт освобождено.
    pub fn truncate(&self, len: u64) -> io::Result<u64> {
        let mut g = self.inner.lock().unwrap();
        if len >= g.real_len {
            return Ok(0);
        }
        g.file.set_len(len)?;
        let freed = g.real_len - len;
        g.real_len = len;
        Ok(freed)
    }
}

pub struct SplicedReader {
    af: ArchiveFile,
    pos: u64,
}

impl Read for SplicedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut g = self.af.inner.lock().unwrap();
        let logical = g.tail_start + g.tail.len() as u64;
        if self.pos >= logical {
            return Ok(0);
        }
        let n = if self.pos < g.real_len {
            let want = buf.len().min((g.real_len - self.pos) as usize);
            g.file.seek(SeekFrom::Start(self.pos))?;
            g.file.read(&mut buf[..want])?
        } else if self.pos >= g.tail_start {
            let i = (self.pos - g.tail_start) as usize;
            let n = buf.len().min(g.tail.len() - i);
            buf[..n].copy_from_slice(&g.tail[i..i + n]);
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
        let logical = {
            let g = self.af.inner.lock().unwrap();
            g.tail_start + g.tail.len() as u64
        };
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
