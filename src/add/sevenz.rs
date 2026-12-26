//! 7z. Старые блоки переносятся как есть, без распаковки; новые файлы сжимаются в свои блоки.
//! Если заменять ничего не надо, блоки остаются на своих местах и на диск идёт только новое.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveWriter, BlockDecoder, EncoderConfiguration, EncoderMethod, NtTime, Password, SourceReader,
};

use super::{Counted, Edit, Fresh, Item, Level, Source, Work, check_result, incompressible, key, room_for_copy, threads};
use crate::fmt_7z::sz_err;
use crate::{Settings, entry_path};

/// Сколько данных сжимается вместе. Больше — плотнее, но дольше доставать один файл.
const BLOCK: u64 = 64 << 20;
/// Столько раз 7-Zip перемешивает пароль (2^19), чтобы его было долго подбирать.
const KEY_CYCLES: u8 = 19;

fn methods(level: Level, store: bool, w: &Work) -> Vec<EncoderConfiguration> {
    let mut m = Vec::new();
    if let Some(p) = w.password {
        let mut aes = AesEncoderOptions::new(Password::from(p));
        aes.num_cycles_power = KEY_CYCLES;
        m.push(EncoderConfiguration::from(aes));
    }
    if store || level == Level::Store {
        m.push(EncoderConfiguration::new(EncoderMethod::COPY));
        return m;
    }
    let (preset, chunk) = match level {
        Level::Fast => (1, 4 << 20),
        Level::Max => (9, 64 << 20),
        _ => (5, 16 << 20),
    };
    let workers = if level == Level::Max { threads().min(4) } else { threads() };
    let mut o = Lzma2Options::from_level_mt(preset, workers as u32, chunk);
    o.set_cancellation(w.ctx.cancel.clone());
    m.push(EncoderConfiguration::from(o));
    m
}

fn entry(item: &Item) -> ArchiveEntry {
    let mut e = if item.is_dir { ArchiveEntry::new_directory(&item.name) } else { ArchiveEntry::new_file(&item.name) };
    if let Some(t) = item.mtime.and_then(|t| NtTime::try_from(t).ok()) {
        e.last_modified_date = t;
        e.has_last_modified_date = true;
    }
    e.has_windows_attributes = true;
    e.windows_attributes = if item.is_dir { 0x10 } else { 0x20 };
    e
}

fn push_items<W: Write + Seek>(out: &mut ArchiveWriter<W>, w: &Work) -> Result<()> {
    for i in w.items.iter().filter(|i| i.is_dir || i.size == 0) {
        let mut e = entry(i);
        e.has_stream = false;
        out.push_archive_entry::<&[u8]>(e, None).map_err(sz_err)?;
    }
    // Уже сжатое — отдельно и без сжатия; похожие файлы рядом сжимаются лучше.
    let ext = |i: &&Item| i.name.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_lowercase());
    let (packed, mut plain): (Vec<&Item>, Vec<&Item>) = w
        .items
        .iter()
        .filter(|i| !i.is_dir && i.size > 0)
        .partition(|i| matches!(w.opts.level, Level::Normal | Level::Fast) && incompressible(&i.name));
    plain.sort_by_cached_key(ext);
    for (files, store) in [(plain, false), (packed, true)] {
        let mut rest = files.as_slice();
        while !rest.is_empty() {
            let (mut n, mut sum) = (0, 0);
            while n < rest.len() && (n == 0 || sum + rest[n].size <= BLOCK) {
                sum += rest[n].size;
                n += 1;
            }
            let (now, later) = rest.split_at(n);
            rest = later;
            out.set_content_methods(methods(w.opts.level, store, w));
            let readers = now.iter().map(|i| SourceReader::new(BufReader::with_capacity(1 << 18, Source::new(i, w.ctx)))).collect();
            out.push_archive_entries(now.iter().map(|i| entry(i)).collect(), readers).map_err(sz_err)?;
        }
    }
    Ok(())
}

/// Приёмник, который не пишет старые блоки: они уже лежат ровно на этих местах.
struct Splice {
    file: BufWriter<File>,
    pos: u64,
    keep: u64,
    /// Старые блоки кончились — дальше всё пишется по-настоящему.
    passed: Rc<Cell<bool>>,
}

impl Write for Splice {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.passed.get() || buf.is_empty() {
            return self.file.write(buf);
        }
        let n = buf.len().min((self.keep - self.pos) as usize);
        self.pos += n as u64;
        if self.pos == self.keep {
            self.file.seek(SeekFrom::Start(self.keep))?;
            self.passed.set(true);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Splice {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.passed.get() {
            return self.file.seek(pos);
        }
        match pos {
            SeekFrom::Start(p) if p <= self.keep => self.pos = p,
            SeekFrom::Current(0) => {}
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        if self.pos == self.keep {
            self.file.seek(SeekFrom::Start(self.keep))?;
            self.passed.set(true);
        }
        Ok(self.pos)
    }
}

/// Вместо чтения старых блоков, которые никуда не переписываются.
struct Zeros(u64);

impl Read for Zeros {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }
}

impl Seek for Zeros {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Start(p) => self.0 = p,
            SeekFrom::Current(d) => self.0 = self.0.saturating_add_signed(d),
            SeekFrom::End(_) => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(self.0)
    }
}

/// Перенести всё старое, кроме заменяемого.
fn push_old<W: Write + Seek, R: Read + Seek>(out: &mut ArchiveWriter<W>, old: &Archive, src: &mut R, w: &Work) -> Result<()> {
    let gone = |e: &ArchiveEntry| !e.is_directory && w.drop.contains(&key(&entry_path(&e.name)));
    let of_block = |b: usize| {
        old.files.iter().zip(&old.stream_map.file_block_index).filter(move |(e, i)| e.has_stream && **i == Some(b)).map(|(e, _)| e)
    };
    let password = w.password.map_or_else(Password::empty, Password::from);
    for b in 0..old.blocks.len() {
        w.ctx.check()?;
        let (all, dropped) = of_block(b).fold((0, 0), |(a, d), e| (a + 1, d + gone(e) as usize));
        if dropped == 0 {
            out.push_raw_block(old, b, src, |e| e.name.clone()).map_err(sz_err)?;
        } else if dropped < all {
            // Из сплошного блока один файл не вынуть — остальные сжимаются заново.
            out.set_content_methods(methods(w.opts.level, false, w));
            let mut batch: Vec<(ArchiveEntry, Vec<u8>)> = Vec::new();
            let mut size = 0;
            let mut failed: Option<anyhow::Error> = None;
            BlockDecoder::new(threads() as u32, b, old, &password, src)
                .for_each_entries(&mut |e, r| {
                    if !e.has_stream || gone(e) {
                        io::copy(r, &mut io::sink())?;
                        return Ok(true);
                    }
                    let step = || -> Result<()> {
                        w.ctx.check()?;
                        if e.size > BLOCK {
                            out.push_archive_entry(e.clone(), Some(r)).map_err(sz_err)?;
                            return Ok(());
                        }
                        let mut data = Vec::with_capacity(e.size as usize);
                        r.read_to_end(&mut data)?;
                        size += data.len() as u64;
                        batch.push((e.clone(), data));
                        if size > BLOCK {
                            size = 0;
                            push_batch(out, std::mem::take(&mut batch))?;
                        }
                        Ok(())
                    };
                    Ok(match step() {
                        Ok(()) => true,
                        Err(e) => {
                            failed = Some(e);
                            false
                        }
                    })
                })
                .map_err(sz_err)?;
            if let Some(e) = failed {
                return Err(e);
            }
            push_batch(out, batch)?;
        }
    }
    for e in old.files.iter().filter(|e| !e.has_stream && !gone(e)) {
        out.push_archive_entry::<&[u8]>(e.clone(), None).map_err(sz_err)?;
    }
    Ok(())
}

fn push_batch<W: Write + Seek>(out: &mut ArchiveWriter<W>, batch: Vec<(ArchiveEntry, Vec<u8>)>) -> Result<()> {
    if !batch.is_empty() {
        let (entries, data): (Vec<_>, Vec<_>) = batch.into_iter().map(|(e, d)| (e, SourceReader::new(Cursor::new(d)))).unzip();
        out.push_archive_entries(entries, data).map_err(sz_err)?;
    }
    Ok(())
}

pub(super) fn add(w: &Work) -> Result<()> {
    let settings = Settings { dest: None, password: w.password.map(str::to_string), encoding: None };
    let password = w.password.map_or_else(Password::empty, Password::from);
    let finish = |fresh: Fresh| -> Result<()> {
        check_result(crate::fmt_7z::analyze(&fresh.tmp, &settings, w.ctx)?.as_ref(), w.items)?;
        fresh.commit()
    };
    if w.create {
        let fresh = Fresh::create(w.archive)?;
        let mut out = ArchiveWriter::new(BufWriter::with_capacity(1 << 20, fresh.writer()?)).map_err(sz_err)?;
        push_items(&mut out, w)?;
        // Имена файлов в новом архиве с паролем тоже скрыты.
        set_header_methods(&mut out, w.password.is_some(), w);
        out.finish()?.flush()?;
        return finish(fresh);
    }

    let mut src = BufReader::new(File::open(w.archive)?);
    let old = Archive::read(&mut src, &password).map_err(sz_err)?;
    let len = src.get_ref().metadata()?.len();
    // Заголовок был зашифрован, только если без пароля он не читается.
    let hidden = w.password.is_some() && Archive::read(&mut BufReader::new(File::open(w.archive)?), &Password::empty()).is_err();
    let data_end = 32 + old.pack_pos() + old.pack_sizes().iter().sum::<u64>();

    if w.drop.is_empty() && old.pack_pos() == 0 {
        drop(src);
        let edit = Edit::begin(w.archive, data_end)?;
        let passed = Rc::new(Cell::new(false));
        let file = BufWriter::with_capacity(1 << 20, edit.writer()?);
        let splice = Splice { file, pos: 0, keep: data_end, passed: passed.clone() };
        let mut out = ArchiveWriter::new(splice).map_err(sz_err)?;
        out.set_encrypt_header(hidden);
        if push_old(&mut out, &old, &mut Zeros(0), w).is_ok() && passed.get() {
            push_items(&mut out, w)?;
            set_header_methods(&mut out, hidden, w);
            let mut done = out.finish()?;
            done.flush()?;
            drop(done);
            // Новый заголовок бывает короче старого: конец файла — там, где кончается он.
            let end = header_end(w.archive)?;
            edit.file.set_len(end)?;
            check_result(crate::fmt_7z::analyze(w.archive, &settings, w.ctx)?.as_ref(), w.items)?;
            return edit.commit(end);
        }
        // Старый блок без контрольной суммы как есть не перенести: ниже он пройдёт перепаковку.
        w.ctx.check()?;
        drop(out);
        drop(edit);
        src = BufReader::new(File::open(w.archive)?);
    }

    room_for_copy(w.archive, len)?;
    w.ctx.progress.total.fetch_add(data_end, Ordering::Relaxed);
    let fresh = Fresh::create(w.archive)?;
    let mut out = ArchiveWriter::new(BufWriter::with_capacity(1 << 20, fresh.writer()?)).map_err(sz_err)?;
    out.set_encrypt_header(hidden);
    push_old(&mut out, &old, &mut CountedSeek(Counted { inner: &mut src, ctx: w.ctx }), w)?;
    push_items(&mut out, w)?;
    set_header_methods(&mut out, hidden, w);
    out.finish()?.flush()?;
    drop(src);
    finish(fresh)
}

/// Заголовок шифруется, если шифрование есть среди последних выбранных способов сжатия.
fn set_header_methods<W: Write + Seek>(out: &mut ArchiveWriter<W>, hidden: bool, w: &Work) {
    if hidden {
        out.set_content_methods(methods(Level::Normal, false, w));
    }
}

struct CountedSeek<'a, R>(Counted<'a, R>);

impl<R: Read> Read for CountedSeek<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<R: Seek> Seek for CountedSeek<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.inner.seek(pos)
    }
}

/// Конец архива по его начальному заголовку.
fn header_end(path: &std::path::Path) -> Result<u64> {
    let mut h = [0u8; 32];
    File::open(path)?.read_exact(&mut h)?;
    let at = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    Ok(32 + at(12) + at(20))
}
