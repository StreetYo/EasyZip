//! TAR и сжатые TAR. Обычный TAR — просто записи подряд: новые дописываются после последней.
//! Сжатый поток дописать нельзя, поэтому он читается и сжимается заново.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use tar::{Builder, EntryType, Header};

use super::{Counted, Edit, Fresh, Level, Source, Work, check_result, copy_exact, key, room_for_copy, threads};
use crate::{Codec, Ctx, Settings, entry_path};

const BLOCK: u64 = 512;

fn damaged() -> &'static str {
    t!("TAR повреждён", "the TAR is damaged")
}

/// Пройти по записям TAR до конца, копируя в `out` всё, кроме заменяемого.
/// Возвращает, где кончаются записи и начинаются завершающие нули.
fn walk(src: &mut dyn Read, out: &mut dyn Write, w: &Work) -> Result<u64> {
    let mut at = 0u64;
    // Запись — это её заголовок и служебные блоки с длинным именем перед ним.
    let mut head: Vec<u8> = Vec::new();
    let mut long: Option<String> = None;
    let mut real_size: Option<u64> = None;
    loop {
        w.ctx.check()?;
        let mut h = [0u8; BLOCK as usize];
        let mut n = 0;
        while n < h.len() {
            match src.read(&mut h[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e).context(damaged()),
            }
        }
        if n == 0 || n == h.len() && h.iter().all(|b| *b == 0) {
            if !head.is_empty() {
                bail!(damaged());
            }
            return Ok(at);
        }
        if n < h.len() {
            bail!(damaged());
        }
        let header = Header::from_byte_slice(&h);
        let kind = header.entry_type();
        let service = matches!(kind, EntryType::GNULongName | EntryType::GNULongLink | EntryType::XHeader | EntryType::XGlobalHeader);
        let size = if service { header.entry_size() } else { real_size.map_or_else(|| header.entry_size(), Ok) }.context(damaged())?;
        let padded = size.div_ceil(BLOCK) * BLOCK;
        head.extend_from_slice(&h);
        at += BLOCK;
        if service {
            if size > 16 << 20 {
                bail!(damaged());
            }
            let start = head.len();
            copy_exact(src, &mut head, padded)?;
            at += padded;
            let data = &head[start..start + size as usize];
            match kind {
                EntryType::GNULongName => long = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_string()),
                EntryType::XHeader => {
                    for (k, v) in pax(data) {
                        match k {
                            "path" => long = Some(v.to_string()),
                            "size" => real_size = v.parse().ok(),
                            _ => {}
                        }
                    }
                }
                // Общий заголовок относится ко всем записям дальше — он остаётся всегда.
                EntryType::XGlobalHeader if head.len() == start + padded as usize && start == BLOCK as usize => {
                    out.write_all(&head)?;
                    head.clear();
                }
                _ => {}
            }
            continue;
        }
        // У разреженных записей GNU карта может занимать ещё несколько блоков.
        if kind == EntryType::GNUSparse {
            let mut more = h[482] != 0;
            while more {
                let start = head.len();
                copy_exact(src, &mut head, BLOCK)?;
                at += BLOCK;
                more = head[start + 504] != 0;
            }
        }
        let name = long.take().unwrap_or_else(|| String::from_utf8_lossy(&header.path_bytes()).into_owned());
        real_size = None;
        at += padded;
        if kind != EntryType::Directory && w.drop.contains(&key(&entry_path(&name))) {
            copy_exact(src, &mut io::sink(), padded)?;
        } else {
            out.write_all(&head)?;
            copy_exact(src, out, padded)?;
        }
        head.clear();
    }
}

/// Строки «длина ключ=значение» расширенного заголовка.
fn pax(data: &[u8]) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = data;
    while let Some(sp) = rest.iter().position(|b| *b == b' ') {
        let Some(len) = std::str::from_utf8(&rest[..sp]).ok().and_then(|s| s.parse::<usize>().ok()) else { break };
        if len <= sp + 1 || len > rest.len() {
            break;
        }
        if let Some((k, v)) = std::str::from_utf8(&rest[sp + 1..len - 1]).ok().and_then(|s| s.split_once('=')) {
            out.push((k, v));
        }
        rest = &rest[len..];
    }
    out
}

/// Дописать новые записи и завершить TAR.
fn append<W: Write>(out: W, w: &Work) -> Result<W> {
    let mut b = Builder::new(out);
    for i in w.items {
        w.ctx.check()?;
        let mut h = Header::new_gnu();
        let secs = i.mtime.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        h.set_mtime(secs);
        if i.is_dir {
            h.set_entry_type(EntryType::Directory);
            h.set_mode(0o755);
            h.set_size(0);
            b.append_data(&mut h, format!("{}/", i.name), io::empty())?;
        } else {
            h.set_entry_type(EntryType::Regular);
            h.set_mode(0o644);
            h.set_size(i.size);
            // Размер уже стоит в заголовке: из выросшего файла берём столько, сколько было, а если
            // он стал короче, архив бы сломался.
            let mut src = BufReader::with_capacity(1 << 20, Source::new(i, w.ctx)).take(i.size);
            let mut seen = Exact { inner: &mut src, read: 0 };
            b.append_data(&mut h, &i.name, &mut seen)?;
            if seen.read != i.size {
                bail!(tf!("файл изменился, пока добавлялся: {}", "the file changed while it was being added: {}", i.src.display()));
            }
        }
    }
    Ok(b.into_inner()?)
}

struct Exact<'a> {
    inner: &'a mut dyn Read,
    read: u64,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

enum Encoder<W: Write> {
    Gzip(flate2::write::GzEncoder<W>),
    Bzip2(bzip2::write::BzEncoder<W>),
    Xz(liblzma::write::XzEncoder<W>),
    Zstd(zstd::stream::write::Encoder<'static, W>),
}

impl<W: Write> Encoder<W> {
    fn new(codec: Codec, level: Level, out: W) -> Result<Self> {
        let pick = |store, fast, normal, max| match level {
            Level::Store => store,
            Level::Fast => fast,
            Level::Normal => normal,
            Level::Max => max,
        };
        Ok(match codec {
            Codec::Gzip => Encoder::Gzip(flate2::write::GzEncoder::new(out, flate2::Compression::new(pick(0, 1, 6, 9)))),
            Codec::Bzip2 => Encoder::Bzip2(bzip2::write::BzEncoder::new(out, bzip2::Compression::new(pick(1, 1, 9, 9)))),
            Codec::Xz => {
                // На сильном сжатии каждому потоку нужно больше гигабайта памяти.
                let workers = if level == Level::Max { threads().min(2) } else { threads() };
                let s = liblzma::stream::MtStreamBuilder::new()
                    .threads(workers as u32)
                    .preset(pick(0, 1, 6, 9))
                    .check(liblzma::stream::Check::Crc64)
                    .encoder()?;
                Encoder::Xz(liblzma::write::XzEncoder::new_stream(out, s))
            }
            Codec::Zstd => {
                let mut e = zstd::stream::write::Encoder::new(out, pick(1, 1, 6, 19) as i32)?;
                e.multithread(threads() as u32)?;
                e.include_checksum(true)?;
                Encoder::Zstd(e)
            }
        })
    }

    fn finish(self) -> io::Result<W> {
        match self {
            Encoder::Gzip(e) => e.finish(),
            Encoder::Bzip2(e) => e.finish(),
            Encoder::Xz(e) => e.finish(),
            Encoder::Zstd(e) => e.finish(),
        }
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Encoder::Gzip(e) => e.write(buf),
            Encoder::Bzip2(e) => e.write(buf),
            Encoder::Xz(e) => e.write(buf),
            Encoder::Zstd(e) => e.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn add(w: &Work, codec: Option<Codec>) -> Result<()> {
    let settings = Settings::default();
    let len = if w.create { 0 } else { std::fs::metadata(w.archive)?.len() };
    let copy = codec.is_some() || !w.drop.is_empty() && room_for_copy(w.archive, len).is_ok();
    if !w.create && !copy {
        // Обычный TAR: где кончаются записи, там и продолжаем. (Если на копию нет места, старая
        // версия файла остаётся внутри, но действует последняя — так же поступает tar -r.)
        let quiet = Ctx { cancel: w.ctx.cancel.clone(), ..Default::default() };
        let end = find_end(w, &quiet)?;
        let edit = Edit::begin(w.archive, end)?;
        let mut f = append(BufWriter::with_capacity(1 << 20, edit.writer()?), w)?.into_inner().map_err(|e| e.into_error())?;
        let end = f.stream_position()?;
        edit.file.set_len(end)?;
        check_result(crate::fmt_tar::analyze_tar(w.archive, &settings, &quiet)?.as_ref(), w.items)?;
        return edit.commit(end);
    }

    if !w.create {
        room_for_copy(w.archive, len)?;
        w.ctx.progress.total.fetch_add(len, Ordering::Relaxed);
    }
    let fresh = Fresh::create(w.archive)?;
    let out = BufWriter::with_capacity(1 << 20, fresh.writer()?);
    let src =
        if w.create { None } else { Some(BufReader::with_capacity(1 << 20, Counted { inner: File::open(w.archive)?, ctx: w.ctx })) };
    match codec {
        None => {
            let mut out = out;
            if let Some(mut src) = src {
                walk(&mut src, &mut out, w)?;
            }
            append(out, w)?.flush()?;
        }
        Some(c) => {
            let mut out = Encoder::new(c, w.opts.level, out)?;
            if let Some(src) = src {
                walk(&mut crate::fmt_tar::decoder(c, src)?, &mut out, w)?;
            }
            append(out, w)?.finish()?.flush()?;
        }
    }
    if codec.is_none() {
        check_result(crate::fmt_tar::analyze_tar(&fresh.tmp, &settings, w.ctx)?.as_ref(), w.items)?;
    }
    fresh.commit()
}

/// Где в обычном TAR кончаются записи. Содержимое файлов при этом не читается.
fn find_end(w: &Work, quiet: &Ctx) -> Result<u64> {
    let mut ar = tar::Archive::new(BufReader::new(File::open(w.archive)?));
    let mut end = 0;
    let mut simple = true;
    for e in ar.entries_with_seek().context(damaged())? {
        quiet.check()?;
        let e = e.context(damaged())?;
        // У разреженных записей размер файла — не то, сколько они занимают в архиве.
        simple &= e.header().entry_type() != EntryType::GNUSparse;
        end = e.raw_file_position() + e.size().div_ceil(BLOCK) * BLOCK;
    }
    let mut f = File::open(w.archive)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(end))?;
    let mut next = Vec::new();
    f.take(BLOCK).read_to_end(&mut next)?;
    if simple && (end == len || !next.is_empty() && next.iter().all(|b| *b == 0)) {
        return Ok(end);
    }
    // После последнего файла ещё что-то есть — пройти честно, по каждому блоку.
    let all = Work { drop: &HashSet::new(), ctx: quiet, ..*w };
    walk(&mut BufReader::with_capacity(1 << 20, File::open(w.archive)?), &mut io::sink(), &all)
}
