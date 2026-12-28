//! 7z: данные сжаты блоками (в «сплошном» архиве в одном блоке много файлов), заголовок —
//! в конце. Распаковываем блоки с конца к началу и после каждого обрезаем архив до начала
//! блока. Копия заголовка хранится в файле состояния.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use sevenz_rust2::{Archive, ArchiveEntry, BlockDecoder, Error as SzError, Password};

use crate::util::{self, Unit};
use crate::view::{ArchiveFile, SplicedReader};
use crate::{Analysis, Ctx, EzError, Job, Mode, Plan, RunOptions, Settings, finish_analysis, remove_archive, space, state, workers};

const MAGIC: &str = "EASYZIP-7Z 1";

struct Block {
    index: usize,
    start: u64,
    done: bool,
}

/// Куда и как писать каждую запись архива.
struct Targets {
    paths: Vec<Option<PathBuf>>,
    /// Запись пишется (не устаревший дубликат и не «анти-элемент»).
    write: Vec<bool>,
    mtimes: Vec<Option<SystemTime>>,
    /// Нужны только эти файлы: после последнего из них блок можно не дочитывать.
    partial: bool,
}

pub struct SevenZJob {
    a: Analysis,
    path: PathBuf,
    state_path: PathBuf,
    resumed: bool,
    orig_size: u64,
    tail_start: u64,
    tail: Arc<Vec<u8>>,
    archive: Archive,
    targets: Targets,
    /// По убыванию начала блока.
    blocks: Vec<Block>,
    header_password: Option<String>,
}

pub(crate) fn sz_err(e: SzError) -> anyhow::Error {
    match e {
        SzError::PasswordRequired => EzError::NeedPassword.into(),
        SzError::MaybeBadPassword(_) => EzError::WrongPassword.into(),
        other => {
            let text = other.to_string();
            if text.to_lowercase().contains("password") { EzError::WrongPassword.into() } else { anyhow!("7z: {text}") }
        }
    }
}

fn password(p: Option<&str>) -> Password {
    match p {
        Some(s) if !s.is_empty() => Password::from(s),
        _ => Password::empty(),
    }
}

pub fn analyze(path: &Path, settings: &Settings, _ctx: &Ctx) -> Result<Box<dyn Job>> {
    let state_path = state::state_path(path);
    let cur_size = fs::metadata(path)?.len();
    let pw = password(settings.password.as_deref());
    let (resumed, orig_size, tail_start, tail, archive, dest, saved_strip) = match state::read(&state_path)? {
        Some(st) => {
            if st.magic != MAGIC {
                bail!(tf!(
                    "рядом с архивом лежит чужой файл состояния: {}",
                    "there is a foreign state file next to the archive: {}",
                    state_path.display()
                ));
            }
            let orig = state::get_u64(&st.meta, "archive_size")?;
            let ts = state::get_u64(&st.meta, "tail_start")?;
            if cur_size > orig || st.blob.len() as u64 != orig - ts {
                bail!(tf!("файл состояния {} не подходит к архиву", "state file {} does not match the archive", state_path.display()));
            }
            let tail = Arc::new(st.blob);
            let af = ArchiveFile::open(path, false, ts, tail.clone())?;
            let archive = Archive::read(&mut af.reader(), &pw).map_err(sz_err)?;
            let dest = PathBuf::from(state::get_str(&st.meta, "dest")?);
            let strip = st.meta.get("strip_root").and_then(|v| v.as_bool()).unwrap_or(false);
            (true, orig, ts, tail, archive, dest, Some(strip))
        }
        None => {
            let archive = Archive::read(&mut BufReader::new(File::open(path)?), &pw).map_err(sz_err)?;
            let data_end = 32 + archive.pack_pos() + archive.pack_sizes().iter().sum::<u64>();
            if data_end > cur_size {
                bail!(t!("архив 7z обрезан или повреждён", "the 7z archive is truncated or damaged"));
            }
            let mut f = File::open(path)?;
            f.seek(SeekFrom::Start(data_end))?;
            let mut tail = Vec::new();
            f.read_to_end(&mut tail)?;
            let dest = settings.dest.clone().unwrap_or_else(|| util::default_dest(path));
            (false, cur_size, data_end, Arc::new(tail), archive, dest, None)
        }
    };

    let names: Vec<Vec<String>> = archive.files.iter().map(|f| util::safe_parts(&f.name)).collect();
    let strip_root = saved_strip.unwrap_or_else(|| {
        util::strip_root_applies(
            names.iter().zip(&archive.files).filter(|(_, f)| !f.is_anti_item).map(|(p, f)| (p.as_slice(), f.is_directory)),
            &dest,
        )
    });
    let n = archive.files.len();
    let mut targets = Targets { paths: Vec::with_capacity(n), write: vec![false; n], mtimes: Vec::with_capacity(n), partial: false };
    for (f, parts) in archive.files.iter().zip(&names) {
        targets.paths.push(util::final_path(&dest, parts, strip_root));
        targets.mtimes.push(f.has_last_modified_date.then(|| SystemTime::from(f.last_modified_date)));
    }
    // Одинаковые пути: побеждает последняя запись.
    let mut last: HashMap<String, usize> = HashMap::new();
    for (i, f) in archive.files.iter().enumerate() {
        if f.is_anti_item || f.is_directory {
            continue;
        }
        if let Some(p) = &targets.paths[i] {
            last.insert(util::path_key(p), i);
        }
    }
    for (i, f) in archive.files.iter().enumerate() {
        targets.write[i] = !f.is_anti_item
            && targets.paths[i].is_some()
            && (f.is_directory || targets.paths[i].as_deref().map(util::path_key).and_then(|k| last.get(&k)) == Some(&i));
    }

    let sm = &archive.stream_map;
    let base = 32 + archive.pack_pos();
    let mut blocks: Vec<Block> = (0..archive.blocks.len())
        .map(|b| {
            let start = base + sm.pack_stream_offsets()[sm.block_first_pack_stream_index()[b]];
            Block { index: b, start, done: start >= cur_size }
        })
        .collect();
    blocks.sort_by(|x, y| y.start.cmp(&x.start));
    let mut block_files: Vec<Vec<usize>> = vec![Vec::new(); archive.blocks.len()];
    for (i, b) in sm.file_block_index.iter().enumerate() {
        if let Some(b) = b {
            block_files[*b].push(i);
        }
    }

    let solid = archive.blocks.len() < archive.files.iter().filter(|f| f.has_stream).count();
    let mut a = Analysis {
        archive: path.to_path_buf(),
        solid,
        parts: vec![path.to_path_buf()],
        format: format!(
            "7z{}, {}",
            if solid { t!(" (сплошной)", " (solid)") } else { "" },
            util::plural(archive.blocks.len() as u64, t!("блок", "block"), t!("блока", "blocks"), t!("блоков", "blocks"))
        ),
        dest: dest.clone(),
        strip_root,
        parts_size: cur_size,
        add_blocked: crate::half_unpacked(resumed),
        ..Default::default()
    };
    let mut units = Vec::new();
    // Папки и пустые файлы — без данных, создаются в начале.
    let mut first = 0u64;
    for (i, f) in archive.files.iter().enumerate() {
        if targets.write[i] && !f.has_stream && !resumed {
            if f.is_directory {
                a.dirs += 1;
                first += util::CLUSTER;
            } else {
                a.files += 1;
                first += util::disk_cost(0);
            }
        }
    }
    units.push(Unit { write: first, free: 0 });
    let mut archive_end = cur_size;
    let mut done_blocks = 0u64;
    for blk in &blocks {
        if blk.done {
            done_blocks += 1;
            continue;
        }
        let mut write = 0;
        for &i in &block_files[blk.index] {
            let f = &archive.files[i];
            if !targets.write[i] || f.is_directory {
                continue;
            }
            a.files += 1;
            a.unpacked += f.size;
            a.encrypted |= archive.is_file_encrypted(i);
            write += util::disk_cost(f.size);
            if a.biggest.as_ref().is_none_or(|(_, s)| f.size > *s) {
                a.biggest = Some((f.name.clone(), f.size));
            }
        }
        a.packed += archive_end.min(tail_start).saturating_sub(blk.start);
        units.push(Unit { write, free: archive_end.saturating_sub(blk.start) });
        archive_end = blk.start;
    }
    if resumed {
        a.resumed = Some((done_blocks, blocks.len() as u64));
    } else {
        let paths: Vec<&Path> = archive
            .files
            .iter()
            .enumerate()
            .filter(|(i, f)| targets.write[*i] && !f.is_directory)
            .filter_map(|(i, _)| targets.paths[i].as_deref())
            .collect();
        (a.conflicts, a.leftovers) = util::find_conflicts(paths);
    }
    if solid {
        if let Some(big) =
            blocks.iter().filter(|b| !b.done).map(|b| block_files[b.index].iter().map(|&i| archive.files[i].size).sum::<u64>()).max()
        {
            a.notes.push(tf!(
                "Архив «сплошной»: место освобождается после каждого блока, самый большой блок — {}.",
                "Solid archive: space is freed after each block, the largest block is {}.",
                util::human(big)
            ));
        }
    }
    let (peak, total) = util::peak(units);
    finish_analysis(
        &mut a,
        Plan {
            inplace: Some(Ok(peak)),
            streaming: None,
            total,
            state_size: if resumed { 0 } else { tail.len() as u64 + util::CLUSTER },
            normal_unavailable: resumed.then(|| {
                t!(
                    "распаковка на месте уже начата — её можно только продолжить",
                    "in-place unpacking was already started and can only be continued"
                )
                .into()
            }),
        },
    );
    Ok(Box::new(SevenZJob {
        a,
        path: path.to_path_buf(),
        state_path,
        resumed,
        orig_size,
        tail_start,
        tail,
        archive,
        targets,
        blocks,
        header_password: settings.password.clone(),
    }))
}

/// Архив для декодера. Буфер обязателен: PPMd читает по одному байту, и без него каждый байт —
/// отдельное обращение к диску (распаковка в восемь раз медленнее).
fn buffered(af: &ArchiveFile) -> BufReader<SplicedReader> {
    BufReader::new(af.reader())
}

/// Последний нужный файл блока: дальше блок можно не распаковывать. `None` — дочитать до конца:
/// этот файл и так последний или целость нужных файлов не проверить по их контрольным суммам.
fn stop_after(archive: &Archive, block: usize, wanted: &[bool]) -> Option<usize> {
    let map = &archive.stream_map;
    let (mut last, mut end) = (None, None);
    for i in map.block_first_file_index[block]..archive.files.len() {
        match map.file_block_index[i] {
            Some(b) if b == block => end = Some(i),
            Some(_) => break,
            // Пустой файл или папка: данных в блоке у них нет.
            None => continue,
        }
        if wanted[i] {
            if !archive.files[i].has_crc {
                return None;
            }
            last = Some(i);
        }
    }
    last.filter(|_| last != end)
}

/// Записать файл: данные, путь, время изменения, размер.
type WriteFile<'a> = dyn Fn(&mut dyn Read, &Path, Option<SystemTime>, u64) -> Result<()> + 'a;

/// Сколько ядер отдать распаковщику одного блока.
fn cpus() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get()) as u32
}

#[allow(clippy::too_many_arguments)]
fn decode_block<R: Read + Seek>(
    archive: &Archive,
    block: usize,
    pw: &Password,
    reader: &mut R,
    t: &Targets,
    threads: u32,
    write: &WriteFile,
    ctx: &Ctx,
) -> Result<()> {
    let base = archive.files.as_ptr() as usize;
    let size = std::mem::size_of::<ArchiveEntry>();
    let stop = if t.partial { stop_after(archive, block, &t.write) } else { None };
    let mut failure: Option<anyhow::Error> = None;
    let mut stopped = false;
    let result =
        BlockDecoder::new(threads, block, archive, pw, reader).for_each_entries(&mut |entry: &ArchiveEntry, data: &mut dyn Read| {
            if ctx.cancelled() {
                failure = Some(EzError::Cancelled.into());
                return Ok(false);
            }
            let idx = (entry as *const ArchiveEntry as usize - base) / size;
            if entry.has_stream && !entry.is_directory && t.write.get(idx) == Some(&true) {
                if let Some(p) = &t.paths[idx] {
                    ctx.progress.set_current(&entry.name);
                    if let Err(e) = write(data, p, t.mtimes[idx], entry.size) {
                        failure = Some(if crate::error_kind(&e).is_some() {
                            e
                        } else {
                            let text = e.to_string();
                            if text.to_lowercase().contains("password") || text.to_lowercase().contains("checksum") {
                                anyhow!(tf!(
                                    "«{}»: контрольная сумма не сошлась — неверный пароль или архив повреждён",
                                    "“{}”: checksum mismatch: wrong password or damaged archive",
                                    entry.name
                                ))
                            } else {
                                e.context(format!("«{}»", entry.name))
                            }
                        });
                        return Ok(false);
                    }
                }
            }
            stopped = stop == Some(idx);
            Ok(!stopped)
        });
    if let Some(e) = failure {
        return Err(e);
    }
    match result {
        Ok(done) if done || stopped => Ok(()),
        Ok(_) => bail!(t!("распаковка блока прервана", "unpacking of the block was interrupted")),
        Err(e) => Err(sz_err(e)),
    }
}

/// Распаковать блоки, не трогая архив. Блоки независимы: если их много, каждый поток берёт свой;
/// если один — несколько потоков пишут мелкие файлы, пока он распаковывается.
fn decode_blocks(job: &SevenZJob, blocks: &[usize], pw: &Password, t: &Targets, dest: &Path, ctx: &Ctx) -> Result<()> {
    let af = ArchiveFile::open(&job.path, false, job.tail_start, job.tail.clone())?;
    ctx.plan_disk(&job.path, dest);
    let threads = workers::count(&job.path, dest);
    // Словарь распаковщика не больше самого блока (и практически никогда — гигабайта).
    let biggest = blocks.iter().map(|&b| job.archive.blocks[b].get_unpack_size()).max().unwrap_or(0);
    let fit = (space::free_memory() / 2 / biggest.clamp(1 << 20, 1 << 30)).max(1);
    let parallel = threads.min(blocks.len()).min(fit as usize);
    if parallel < 2 {
        let mut reader = buffered(&af);
        return workers::with_writers(threads, ctx, |out| {
            blocks.iter().try_for_each(|&b| {
                ctx.check()?;
                let write = |data: &mut dyn Read, p: &Path, m, size| out.write(data, p, m, size, ctx);
                decode_block(&job.archive, b, pw, &mut reader, t, cpus(), &write, ctx)
            })
        });
    }
    // Сначала большие: иначе в конце все ждали бы один поток.
    let mut order = blocks.to_vec();
    order.sort_by_key(|&b| std::cmp::Reverse(job.archive.blocks[b].get_unpack_size() >> 23));
    let each = (cpus() / parallel as u32).max(1);
    workers::each(
        parallel,
        order.len(),
        ctx,
        || Ok(buffered(&af)),
        |reader, k, ctx| {
            let write = |data: &mut dyn Read, p: &Path, m, _| util::write_file(data, p, m, false, ctx).map(|_| ());
            decode_block(&job.archive, order[k], pw, reader, t, each, &write, ctx)
        },
    )
}

impl SevenZJob {
    fn create_empty(&self, ctx: &Ctx) -> Result<()> {
        for (i, f) in self.archive.files.iter().enumerate() {
            if !self.targets.write[i] || f.has_stream {
                continue;
            }
            let Some(p) = &self.targets.paths[i] else { continue };
            if f.is_directory {
                fs::create_dir_all(p)?;
            } else {
                util::write_file(&mut std::io::empty(), p, self.targets.mtimes[i], false, ctx)?;
            }
        }
        Ok(())
    }
}

impl SevenZJob {
    fn file_done(&self, i: usize) -> bool {
        match self.archive.stream_map.file_block_index[i] {
            Some(b) => self.blocks.iter().any(|blk| blk.index == b && blk.done),
            None => false,
        }
    }
}

impl Job for SevenZJob {
    fn analysis(&self) -> &Analysis {
        &self.a
    }

    fn stream_plan(&self, sel: &crate::Selection) -> Vec<crate::StreamItem> {
        let mut items: Vec<(usize, usize, crate::StreamItem)> = Vec::new();
        for (i, f) in self.archive.files.iter().enumerate() {
            if f.is_anti_item || self.file_done(i) {
                continue;
            }
            let Some(rel) = sel.target(&f.name) else { continue };
            // Порядок выдачи: папки и пустые файлы, затем блоки по порядку.
            let order = if f.has_stream { 1 + self.archive.stream_map.file_block_index[i].unwrap_or(0) } else { 0 };
            items.push((order, i, crate::StreamItem { rel, is_dir: f.is_directory, size: f.size, mtime: self.targets.mtimes[i] }));
        }
        items.sort_by_key(|(o, i, _)| (*o, *i));
        items.into_iter().map(|(_, _, it)| it).collect()
    }

    fn stream_selected(
        &mut self,
        sel: &crate::Selection,
        password: Option<&str>,
        ctx: &Ctx,
        sink: &mut dyn crate::StreamSink,
    ) -> Result<()> {
        let pw_text = password.map(str::to_string).or_else(|| self.header_password.clone());
        let mut blocks = std::collections::BTreeSet::new();
        let mut selected = vec![false; self.archive.files.len()];
        for (i, f) in self.archive.files.iter().enumerate() {
            if f.is_anti_item || f.is_directory || self.file_done(i) {
                continue;
            }
            let Some(rel) = sel.target(&f.name) else { continue };
            if f.has_stream {
                if let Some(b) = self.archive.stream_map.file_block_index[i] {
                    blocks.insert(b);
                    selected[i] = true;
                    if self.archive.is_file_encrypted(i) && pw_text.is_none() {
                        return Err(EzError::NeedPassword.into());
                    }
                }
            } else {
                sink.begin(&rel)?;
                sink.end()?;
            }
        }
        let pw = self::password(pw_text.as_deref());
        let af = ArchiveFile::open(&self.path, false, self.tail_start, self.tail.clone())?;
        let mut reader = buffered(&af);
        let threads = cpus();
        let base = self.archive.files.as_ptr() as usize;
        let size = std::mem::size_of::<ArchiveEntry>();
        for b in blocks {
            ctx.check()?;
            let stop = stop_after(&self.archive, b, &selected);
            let mut failure: Option<anyhow::Error> = None;
            let r = BlockDecoder::new(threads, b, &self.archive, &pw, &mut reader).for_each_entries(
                &mut |entry: &ArchiveEntry, data: &mut dyn Read| {
                    let idx = (entry as *const ArchiveEntry as usize - base) / size;
                    if !selected.get(idx).copied().unwrap_or(false) {
                        return Ok(true);
                    }
                    let rel = sel.target(&entry.name).unwrap_or_default();
                    ctx.progress.set_current(&entry.name);
                    let res = sink.begin(&rel).and_then(|_| crate::pump(data, sink, ctx)).and_then(|_| sink.end());
                    match res {
                        Ok(()) => Ok(stop != Some(idx)),
                        Err(e) => {
                            failure = Some(e);
                            Ok(false)
                        }
                    }
                },
            );
            if let Some(e) = failure {
                return Err(e);
            }
            r.map_err(sz_err)?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<crate::Entry> {
        self.archive
            .files
            .iter()
            .enumerate()
            .filter(|(i, f)| !f.is_anti_item && !self.file_done(*i))
            .map(|(i, f)| crate::Entry {
                path: crate::entry_path(&f.name),
                is_dir: f.is_directory,
                size: f.size,
                packed: None,
                mtime: self.targets.mtimes[i],
                encrypted: self.archive.is_file_encrypted(i),
            })
            .collect()
    }

    fn extract_selected(&mut self, sel: &crate::Selection, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let n = self.archive.files.len();
        let mut t = Targets { paths: vec![None; n], write: vec![false; n], mtimes: self.targets.mtimes.clone(), partial: true };
        let mut blocks = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut total = 0;
        let mut need_password = false;
        for (i, f) in self.archive.files.iter().enumerate() {
            if f.is_anti_item || self.file_done(i) {
                continue;
            }
            let Some(p) = sel.dest_path(&f.name, dest) else { continue };
            if f.is_directory {
                fs::create_dir_all(&p)?;
            } else if !f.has_stream {
                util::write_file(&mut std::io::empty(), &p, t.mtimes[i], false, ctx)?;
                out.push(p);
            } else {
                if let Some(b) = self.archive.stream_map.file_block_index[i] {
                    blocks.insert(b);
                }
                total += f.size;
                need_password |= self.archive.is_file_encrypted(i);
                out.push(p.clone());
                t.paths[i] = Some(p);
                t.write[i] = true;
            }
        }
        let pw_text = password.map(str::to_string).or_else(|| self.header_password.clone());
        if need_password && pw_text.is_none() {
            return Err(EzError::NeedPassword.into());
        }
        let pw = self::password(pw_text.as_deref());
        ctx.progress.reset(total);
        // Два файла с одним путём в разных блоках: пишется последний, как при распаковке по порядку.
        let mut last = HashMap::new();
        for (i, p) in t.paths.iter().enumerate() {
            if let Some(p) = p {
                if let Some(old) = last.insert(util::path_key(p), i) {
                    t.write[old] = false;
                }
            }
        }
        decode_blocks(self, &blocks.into_iter().collect::<Vec<_>>(), &pw, &t, dest, ctx)?;
        Ok(out)
    }

    fn run(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        if !o.overwrite && !self.a.conflicts.is_empty() {
            bail!(t!(
                "в папке назначения уже есть файлы из архива — включите замену или выберите другую папку",
                "the destination folder already has files from the archive: allow replacing or choose another folder"
            ));
        }
        let pw_text = o.password.clone().or_else(|| self.header_password.clone());
        if self.a.encrypted && pw_text.is_none() {
            return Err(EzError::NeedPassword.into());
        }
        let pw = password(pw_text.as_deref());
        ctx.progress.reset(self.a.unpacked);
        fs::create_dir_all(&self.a.dest)?;
        match o.mode {
            Mode::InPlace => {
                if !self.resumed {
                    self.create_empty(ctx)?;
                }
                let af = ArchiveFile::open(&self.path, true, self.tail_start, self.tail.clone())?;
                let mut reader = buffered(&af);
                for blk in self.blocks.iter_mut().filter(|b| !b.done) {
                    ctx.check()?;
                    // Файлы блока должны лечь на диск до того, как его кусок архива исчезнет.
                    let write = |data: &mut dyn Read, p: &Path, m, _| util::write_file(data, p, m, true, ctx).map(|_| ());
                    decode_block(&self.archive, blk.index, &pw, &mut reader, &self.targets, cpus(), &write, ctx)?;
                    if !self.resumed {
                        // Состояние нужно только с момента первого изменения архива.
                        let meta = json!({
                            "archive_size": self.orig_size,
                            "tail_start": self.tail_start,
                            "dest": self.a.dest.to_string_lossy(),
                            "strip_root": self.a.strip_root,
                        });
                        state::write(&self.state_path, MAGIC, &meta, Some(&self.tail))?;
                        self.resumed = true;
                    }
                    ctx.progress.add_freed(af.truncate(blk.start)?);
                    blk.done = true;
                }
                drop(reader);
                drop(af);
                remove_archive(&[self.path.clone()], Some(&self.state_path), ctx);
            }
            Mode::Normal => {
                self.create_empty(ctx)?;
                let blocks: Vec<usize> = self.blocks.iter().rev().map(|b| b.index).collect();
                decode_blocks(self, &blocks, &pw, &self.targets, &self.a.dest, ctx)?;
                if !o.keep_archive {
                    remove_archive(&[self.path.clone()], None, ctx);
                }
            }
            Mode::Streaming => bail!(t!(
                "для 7z потоковый режим не поддерживается — выберите «На месте»",
                "streaming is not supported for 7z: choose “In place”"
            )),
        }
        Ok(())
    }
}
