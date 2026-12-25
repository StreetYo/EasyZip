//! Файлы программы, приложенные к концу установщика.
//!
//! Строение файла установщика:
//! ```text
//! [сама программа установки]
//! "EZPAYLD1" u32:число файлов
//!   { u16:длина имени, имя (UTF-8), u64:размер, u64:размер сжатого, данные zstd } …
//! u64:смещение "EZPAYLD1" от начала файла, "EZSETUP1"
//! ```
//! Добавляет файлы examples/make_setup.rs. Первая часть без приложенных данных
//! ставится как uninstall.exe.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const HEAD: &[u8; 8] = b"EZPAYLD1";
pub const TAIL: &[u8; 8] = b"EZSETUP1";

/// Файл в установщике.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub packed: u64,
    /// Где сжатые данные начинаются в файле установщика.
    offset: u64,
}

/// Приложенные файлы.
#[derive(Clone, Debug)]
pub struct Payload {
    pub exe: PathBuf,
    /// Сколько байт в начале файла — сама программа (без приложенных данных).
    pub stub_len: u64,
    pub entries: Vec<Entry>,
}

impl Payload {
    /// Найти приложенные файлы в конце `exe`. `None` — файлов нет (это uninstall.exe
    /// или отладочная сборка без упаковки).
    pub fn find(exe: &Path) -> io::Result<Option<Payload>> {
        let mut f = File::open(exe)?;
        let len = f.metadata()?.len();
        if len < 16 {
            return Ok(None);
        }
        f.seek(SeekFrom::End(-16))?;
        let mut tail = [0u8; 16];
        f.read_exact(&mut tail)?;
        if &tail[8..] != TAIL {
            return Ok(None);
        }
        let start = u64::from_le_bytes(tail[..8].try_into().unwrap());
        if start >= len - 16 {
            return Err(bad(t!("смещение данных за пределами файла", "data offset is outside the file")));
        }
        f.seek(SeekFrom::Start(start))?;
        let mut r = BufReader::new(f);
        let mut head = [0u8; 8];
        r.read_exact(&mut head)?;
        if &head != HEAD {
            return Err(bad(t!("нет заголовка данных", "data header is missing")));
        }
        let count = read_u32(&mut r)?;
        let mut pos = start + 12;
        let mut entries = Vec::new();
        for _ in 0..count {
            let name_len = read_u16(&mut r)? as usize;
            let mut name = vec![0u8; name_len];
            r.read_exact(&mut name)?;
            let name = String::from_utf8(name).map_err(|_| bad(t!("имя файла не в UTF-8", "file name is not UTF-8")))?;
            if name.is_empty() || name.contains(['/', '\\', ':']) || name.starts_with('.') {
                return Err(bad(t!("недопустимое имя файла", "invalid file name")));
            }
            let size = read_u64(&mut r)?;
            let packed = read_u64(&mut r)?;
            pos += 2 + name_len as u64 + 16;
            entries.push(Entry { name, size, packed, offset: pos });
            pos += packed;
            r.seek_relative(packed as i64)?;
        }
        if pos != len - 16 {
            return Err(bad(t!("размеры файлов не сходятся", "file sizes do not match")));
        }
        Ok(Some(Payload { exe: exe.to_path_buf(), stub_len: start, entries }))
    }

    pub fn total(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// Распаковать файл в `dest`, сообщая о каждом записанном куске.
    pub fn extract(&self, entry: &Entry, dest: &Path, mut on_chunk: impl FnMut(u64)) -> io::Result<()> {
        let mut f = File::open(&self.exe)?;
        f.seek(SeekFrom::Start(entry.offset))?;
        let mut dec = zstd::stream::read::Decoder::new(f.take(entry.packed))?;
        let mut out = File::create(dest)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut written = 0u64;
        loop {
            let n = dec.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            written += n as u64;
            on_chunk(n as u64);
        }
        out.sync_all()?;
        if written != entry.size {
            return Err(bad(t!("файл в установщике повреждён", "a file in the installer is damaged")));
        }
        Ok(())
    }

    /// Записать саму программу установки (без приложенных файлов) — это будет uninstall.exe.
    pub fn write_stub(&self, dest: &Path) -> io::Result<()> {
        copy_prefix(&self.exe, self.stub_len, dest)
    }
}

/// Скопировать первые `len` байт файла.
pub fn copy_prefix(src: &Path, len: u64, dest: &Path) -> io::Result<()> {
    let mut r = File::open(src)?.take(len);
    let mut w = File::create(dest)?;
    let n = io::copy(&mut r, &mut w)?;
    w.sync_all()?;
    if n != len {
        return Err(bad(t!("файл установщика короче ожидаемого", "the installer file is shorter than expected")));
    }
    Ok(())
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, tf!("установщик повреждён: {msg}", "the installer is damaged: {msg}"))
}

fn read_u16(r: &mut impl Read) -> io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
