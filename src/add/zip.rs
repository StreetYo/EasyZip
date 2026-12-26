//! ZIP. Новые файлы пишет крейт `zip`, а записи оглавления о старых переносятся байт в байт:
//! так не теряется ничего, чего крейт не понимает (дополнительные поля, старые кодировки имён).

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, anyhow, bail};
use zip::write::{PreparedZipFile, SimpleFileOptions};
use zip::{AesMode, CompressionMethod, DateTime, ZipArchive, ZipWriter};

use super::{Edit, Fresh, Item, Level, Source, Work, check_result, copy_exact, incompressible, key, room_for_copy, threads};
use crate::{Ctx, Settings, entry_path, space, util};

const RECORD: u32 = 0x0201_4b50;
const MAX32: u32 = u32::MAX;
/// Файлы до этого размера сжимаются в памяти — сразу несколько.
const SMALL: u64 = 16 << 20;
const BATCH: u64 = 128 << 20;

fn err(e: zip::result::ZipError) -> anyhow::Error {
    match e {
        zip::result::ZipError::Io(e) => e.into(),
        e => anyhow!("ZIP: {e}"),
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Запись оглавления: её байты и где лежит сам файл.
struct Record {
    raw: Vec<u8>,
    offset: u64,
    /// Где в `raw` записано смещение и сколько там байт (4 или 8).
    field: (usize, usize),
}

impl Record {
    fn name(&self) -> &[u8] {
        &self.raw[46..46 + u16_at(&self.raw, 28) as usize]
    }

    fn move_to(&mut self, offset: u64) {
        let (at, len) = self.field;
        self.raw[at..at + len].copy_from_slice(&offset.to_le_bytes()[..len]);
        self.offset = offset;
    }
}

/// Разобрать оглавление на записи, не вникая в их содержимое.
fn records(cd: &[u8], count: usize) -> Result<Vec<Record>> {
    let bad = || anyhow!(t!("оглавление ZIP повреждено", "the ZIP directory is damaged"));
    let mut out = Vec::with_capacity(count);
    let mut at = 0;
    while out.len() < count {
        if at + 46 > cd.len() || u32_at(cd, at) != RECORD {
            return Err(bad());
        }
        let (name, extra, comment) = (u16_at(cd, at + 28) as usize, u16_at(cd, at + 30) as usize, u16_at(cd, at + 32) as usize);
        let end = at + 46 + name + extra + comment;
        let raw = cd.get(at..end).ok_or_else(bad)?.to_vec();
        at = end;
        let mut offset = u32_at(&raw, 42) as u64;
        let mut field = (42, 4);
        if offset == MAX32 as u64 {
            // Настоящее смещение — в поле ZIP64, после размеров, которые тоже не поместились.
            let mut p = 46 + name;
            let stop = p + extra;
            while p + 4 <= stop {
                let (id, len) = (u16_at(&raw, p), u16_at(&raw, p + 2) as usize);
                if id == 1 {
                    let skip = 8 * [24, 20].iter().filter(|f| u32_at(&raw, **f) == MAX32).count();
                    if skip + 8 <= len && p + 4 + skip + 8 <= stop {
                        field = (p + 4 + skip, 8);
                        offset = u64::from_le_bytes(raw[field.0..field.0 + 8].try_into().unwrap());
                    }
                    break;
                }
                p += 4 + len;
            }
        }
        out.push(Record { raw, offset, field });
    }
    Ok(out)
}

/// Конец ZIP: оглавление целиком, при необходимости — записи ZIP64, комментарий архива.
fn write_directory(out: &mut dyn Write, at: u64, records: &[&[u8]], count: u64, comment: &[u8]) -> Result<u64> {
    let mut size = 0u64;
    for r in records {
        out.write_all(r)?;
        size += r.len() as u64;
    }
    let mut end = Vec::new();
    if count >= 0xFFFF || size >= MAX32 as u64 || at >= MAX32 as u64 {
        end.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        end.extend_from_slice(&44u64.to_le_bytes());
        end.extend_from_slice(&45u16.to_le_bytes());
        end.extend_from_slice(&45u16.to_le_bytes());
        end.extend_from_slice(&[0; 8]);
        for v in [count, count, size, at] {
            end.extend_from_slice(&v.to_le_bytes());
        }
        end.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        end.extend_from_slice(&0u32.to_le_bytes());
        end.extend_from_slice(&(at + size).to_le_bytes());
        end.extend_from_slice(&1u32.to_le_bytes());
    }
    end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    end.extend_from_slice(&[0; 4]);
    let short = count.min(0xFFFF) as u16;
    end.extend_from_slice(&short.to_le_bytes());
    end.extend_from_slice(&short.to_le_bytes());
    end.extend_from_slice(&(size.min(MAX32 as u64) as u32).to_le_bytes());
    end.extend_from_slice(&(at.min(MAX32 as u64) as u32).to_le_bytes());
    end.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    end.extend_from_slice(comment);
    out.write_all(&end)?;
    out.flush()?;
    Ok(at + size + end.len() as u64)
}

fn options<'k>(item: &Item, level: Level, password: Option<&'k str>) -> zip::write::FileOptions<'k, 'static, ()> {
    let mut o = SimpleFileOptions::default().large_file(item.size >= 0xF000_0000);
    o = match level {
        _ if item.is_dir || item.size == 0 => o.compression_method(CompressionMethod::Stored),
        Level::Store => o.compression_method(CompressionMethod::Stored),
        Level::Fast | Level::Normal if incompressible(&item.name) => o.compression_method(CompressionMethod::Stored),
        Level::Fast => o.compression_method(CompressionMethod::Deflated).compression_level(Some(1)),
        Level::Normal => o.compression_method(CompressionMethod::Deflated).compression_level(Some(6)),
        Level::Max => o.compression_method(CompressionMethod::Deflated).compression_level(Some(9)),
    };
    if let Some(t) = item.mtime {
        use chrono::{Datelike, Timelike};
        let t = chrono::DateTime::<chrono::Local>::from(t);
        let y = t.year().clamp(1980, 2107) as u16;
        let dt = DateTime::from_date_and_time(y, t.month() as u8, t.day() as u8, t.hour() as u8, t.minute() as u8, t.second() as u8);
        if let Ok(dt) = dt {
            o = o.last_modified_time(dt);
        }
    }
    let o: zip::write::FileOptions<'k, 'static, ()> = o;
    match password {
        Some(p) if !item.is_dir => o.with_aes_encryption(AesMode::Aes256, p),
        _ => o,
    }
}

/// Записать новые файлы начиная с `at`. Возвращает байты их записей в оглавлении и его начало.
fn write_items(file: File, w: &Work, at: u64) -> Result<(Vec<u8>, u64)> {
    let mut file = file;
    file.seek(SeekFrom::Start(at))?;
    let mut out = ZipWriter::new(BufWriter::with_capacity(1 << 20, file));
    let level = w.opts.level;
    let mut i = 0;
    while i < w.items.len() {
        w.ctx.check()?;
        let item = &w.items[i];
        let opts = options(item, level, w.password);
        if item.is_dir {
            out.add_directory(&item.name, opts).map_err(err)?;
            i += 1;
            continue;
        }
        // Мелкие файлы подряд сжимаются одновременно, в архив идут по порядку.
        // (Шифрованные крейт так не умеет.)
        let mut n = 0;
        let mut sum = 0;
        while w.password.is_none() && i + n < w.items.len() && !w.items[i + n].is_dir && w.items[i + n].size <= SMALL && sum <= BATCH {
            sum += w.items[i + n].size;
            n += 1;
        }
        if n > 1 {
            for done in prepare(&w.items[i..i + n], level, w.ctx)? {
                out.add_prepared_file(done).map_err(err)?;
            }
            i += n;
            continue;
        }
        out.start_file(&item.name, opts).map_err(err)?;
        std::io::copy(&mut BufReader::with_capacity(1 << 20, Source::new(item, w.ctx)), &mut out)?;
        i += 1;
    }
    // Крейт закончит своим оглавлением — из него нужны только записи.
    let mut file = out.finish().map_err(err)?.into_inner().map_err(|e| e.into_error())?;
    let end = file.stream_position()?;
    file.set_len(end)?;
    let za = ZipArchive::new(BufReader::new(&mut file)).map_err(err)?;
    let (cd, count) = (za.central_directory_start(), za.len());
    drop(za);
    file.seek(SeekFrom::Start(cd))?;
    let mut raw = Vec::new();
    (&mut file).take(end - cd).read_to_end(&mut raw)?;
    let size = records(&raw, count)?.iter().map(|r| r.raw.len()).sum();
    raw.truncate(size);
    Ok((raw, cd))
}

/// Сжать файлы в памяти, несколько одновременно.
fn prepare(items: &[Item], level: Level, ctx: &Ctx) -> Result<Vec<PreparedZipFile>> {
    let next = AtomicUsize::new(0);
    let work = || -> Result<Vec<(usize, PreparedZipFile)>> {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else { return Ok(done) };
            let mut data = Vec::with_capacity(item.size as usize + 1);
            Source::new(item, ctx).read_to_end(&mut data)?;
            done.push((i, PreparedZipFile::from_data(&item.name, options(item, level, None), &data).map_err(err)?));
        }
    };
    let mut all = Vec::with_capacity(items.len());
    std::thread::scope(|s| -> Result<()> {
        let workers: Vec<_> = (0..threads().min(items.len())).map(|_| s.spawn(work)).collect();
        for w in workers {
            match w.join() {
                Ok(done) => all.extend(done?),
                Err(e) => std::panic::resume_unwind(e),
            }
        }
        Ok(())
    })?;
    all.sort_by_key(|(i, _)| *i);
    Ok(all.into_iter().map(|(_, f)| f).collect())
}

pub(super) fn add(w: &Work) -> Result<()> {
    let settings = Settings { dest: None, password: None, encoding: w.opts.encoding.clone() };
    if w.create {
        let fresh = Fresh::create(w.archive)?;
        let (new, cd) = write_items(fresh.writer()?, w, 0)?;
        let mut f = fresh.writer()?;
        f.seek(SeekFrom::Start(cd))?;
        let end = write_directory(&mut f, cd, &[&new], records_count(&new), &[])?;
        f.set_len(end)?;
        drop(f);
        check_result(crate::fmt_zip::analyze(&fresh.tmp, &settings, w.ctx)?.as_ref(), w.items)?;
        return fresh.commit();
    }

    let mut src = File::open(w.archive)?;
    let len = src.metadata()?.len();
    let za = ZipArchive::new(BufReader::new(&mut src)).map_err(err)?;
    let (cd, count, shift) = (za.central_directory_start(), za.len(), za.offset());
    let comment = za.comment().to_vec();
    drop(za);
    if shift != 0 {
        bail!(t!("в самораспаковывающийся архив добавлять нельзя", "files cannot be added to a self-extracting archive"));
    }
    src.seek(SeekFrom::Start(cd))?;
    let mut tail = Vec::with_capacity((len - cd) as usize);
    src.read_to_end(&mut tail)?;
    let all = records_all(&tail, count)?;
    let codepage = w.opts.encoding.as_deref().and_then(util::codepage_from_name).unwrap_or_else(space::oem_codepage);
    let gone = |r: &Record| w.drop.contains(&key(&entry_path(&util::decode_legacy(r.name(), codepage))));

    if !w.drop.is_empty() && room_for_copy(w.archive, len).is_ok() {
        // С заменой: переписать архив без старых версий файлов.
        let fresh = Fresh::create(w.archive)?;
        let mut ends: Vec<u64> = all.iter().map(|r| r.offset).chain([cd]).collect();
        ends.sort_unstable();
        let mut kept: Vec<Record> = all.into_iter().filter(|r| !gone(r)).collect();
        let mut order: Vec<usize> = (0..kept.len()).collect();
        order.sort_by_key(|&i| kept[i].offset);
        w.ctx.progress.total.fetch_add(cd, Ordering::Relaxed);
        let mut out = BufWriter::with_capacity(1 << 20, fresh.writer()?);
        let mut from = super::Counted { inner: &mut src, ctx: w.ctx };
        // Перед первым файлом бывает программа распаковки — она остаётся.
        let mut at = ends[0];
        from.inner.seek(SeekFrom::Start(0))?;
        copy_exact(&mut from, &mut out, at)?;
        let mut last = None;
        for i in order {
            let start = kept[i].offset;
            // Две записи об одних и тех же данных: копировать их один раз.
            if let Some((_, to)) = last.filter(|(from, _)| *from == start) {
                kept[i].move_to(to);
                continue;
            }
            last = Some((start, at));
            let end = ends[ends.partition_point(|e| *e <= start)];
            from.inner.seek(SeekFrom::Start(start))?;
            copy_exact(&mut from, &mut out, end - start)?;
            kept[i].move_to(at);
            at += end - start;
        }
        out.flush()?;
        drop(out);
        let (new, new_cd) = write_items(fresh.writer()?, w, at)?;
        let mut f = BufWriter::new(fresh.writer()?);
        f.seek(SeekFrom::Start(new_cd))?;
        let n = kept.len() as u64 + records_count(&new);
        let raw: Vec<&[u8]> = kept.iter().map(|r| r.raw.as_slice()).chain([new.as_slice()]).collect();
        let end = write_directory(&mut f, new_cd, &raw, n, &comment)?;
        f.into_inner().map_err(|e| e.into_error())?.set_len(end)?;
        check_result(crate::fmt_zip::analyze(&fresh.tmp, &settings, w.ctx)?.as_ref(), w.items)?;
        drop(src);
        return fresh.commit();
    }

    // Дописать в конец. Старые версии заменённых файлов (если на копию нет места) просто
    // исчезают из оглавления.
    drop(src);
    let kept: Vec<Record> = all.into_iter().filter(|r| !gone(r)).collect();
    let edit = Edit::begin(w.archive, cd)?;
    let (new, new_cd) = write_items(edit.writer()?, w, cd)?;
    let mut f = BufWriter::new(edit.writer()?);
    f.seek(SeekFrom::Start(new_cd))?;
    let n = kept.len() as u64 + records_count(&new);
    let raw: Vec<&[u8]> = kept.iter().map(|r| r.raw.as_slice()).chain([new.as_slice()]).collect();
    let end = write_directory(&mut f, new_cd, &raw, n, &comment)?;
    f.into_inner().map_err(|e| e.into_error())?.set_len(end)?;
    check_result(crate::fmt_zip::analyze(w.archive, &settings, w.ctx)?.as_ref(), w.items)?;
    edit.commit(end)
}

fn records_all(tail: &[u8], count: usize) -> Result<Vec<Record>> {
    // Крейт считает файлы с одинаковыми именами одним — записей в оглавлении может быть больше.
    let mut n = 0;
    let mut at = 0;
    while at + 46 <= tail.len() && u32_at(tail, at) == RECORD {
        at += 46 + u16_at(tail, at + 28) as usize + u16_at(tail, at + 30) as usize + u16_at(tail, at + 32) as usize;
        n += 1;
    }
    records(tail, n.max(count))
}

fn records_count(raw: &[u8]) -> u64 {
    records_all(raw, 0).map_or(0, |r| r.len() as u64)
}
