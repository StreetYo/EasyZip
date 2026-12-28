//! TAR и сжатые потоки (gz, bz2, xz, zst — как tar.*, так и одиночные файлы).
//!
//! Обычный TAR: записи с конца к началу, после каждой архив обрезается — как ZIP.
//! Сжатый поток читается только от начала к концу, поэтому для него есть потоковый режим:
//! прочитанное «выбивается» из архива на ходу (продолжить после прерывания нельзя).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tar::EntryType;

use crate::punch::PunchReader;
use crate::util::{self, Unit};
use crate::view::ArchiveFile;
use crate::{Analysis, Codec, Ctx, Job, Mode, Plan, RunOptions, Settings, finish_analysis, remove_archive, space, state, workers};

const TAR_MAGIC: &str = "EASYZIP-TAR 1";
const STREAM_MAGIC: &str = "EASYZIP-STREAM 1";

pub fn looks_like_tar(h: &[u8]) -> bool {
    if h.len() < 512 || h[0] == 0 {
        return false;
    }
    if &h[257..262] == b"ustar" {
        return true;
    }
    let field = String::from_utf8_lossy(&h[148..156]);
    let stored = u32::from_str_radix(field.trim_matches(|c: char| c == '\0' || c == ' '), 8).ok();
    let sum: u32 = h[..512].iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u32 }).sum();
    stored == Some(sum)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Other,
}

fn kind_of(t: EntryType) -> Option<Kind> {
    Some(match t {
        EntryType::Regular | EntryType::Continuous => Kind::File,
        EntryType::Directory => Kind::Dir,
        EntryType::Symlink => Kind::Symlink,
        EntryType::Link => Kind::Hardlink,
        EntryType::GNUSparse => return None,
        _ => Kind::Other,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Item {
    /// Имя в архиве.
    n: String,
    k: Kind,
    /// Позиция заголовка и данных, размер, время изменения (Unix).
    h: u64,
    d: u64,
    s: u64,
    m: u64,
    /// Цель ссылки.
    l: Option<String>,
}

fn entry_item<R: Read>(e: &tar::Entry<'_, R>) -> Result<Item> {
    let header = e.header();
    let n = String::from_utf8_lossy(&e.path_bytes()).into_owned();
    let Some(k) = kind_of(header.entry_type()) else {
        bail!(tf!("«{n}»: разреженные записи GNU tar не поддерживаются", "“{n}”: GNU tar sparse entries are not supported"));
    };
    Ok(Item {
        n,
        k,
        h: e.raw_header_position(),
        d: e.raw_file_position(),
        s: e.size(),
        m: header.mtime().unwrap_or(0),
        l: e.link_name_bytes().map(|b| String::from_utf8_lossy(&b).into_owned()),
    })
}

/// Создаёт ссылку; символьные ссылки в Windows требуют прав, поэтому при неудаче — копия или пропуск.
fn make_link(item: &Item, path: &Path, dest: &Path, strip_root: bool, ctx: &Ctx) {
    let Some(target) = &item.l else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(path);
    match item.k {
        Kind::Hardlink => {
            let Some(src) = util::final_path(dest, &util::safe_parts(target), strip_root) else { return };
            if fs::hard_link(&src, path).is_err() && fs::copy(&src, path).is_err() {
                ctx.progress.log(tf!(
                    "Не удалось создать жёсткую ссылку {} → {target}",
                    "Could not create hard link {} → {target}",
                    item.n
                ));
            }
        }
        Kind::Symlink => {
            #[cfg(windows)]
            let ok = std::os::windows::fs::symlink_file(target, path).is_ok();
            #[cfg(unix)]
            let ok = std::os::unix::fs::symlink(target, path).is_ok();
            if !ok {
                ctx.progress.log(tf!(
                    "Символьная ссылка пропущена (нет прав): {} → {target}",
                    "Symbolic link skipped (no permission): {} → {target}",
                    item.n
                ));
            }
        }
        _ => {}
    }
}

fn mark_winners(items: &[Item], paths: &[Option<PathBuf>]) -> Vec<bool> {
    let mut last: HashMap<String, usize> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if it.k != Kind::Dir {
            if let Some(p) = &paths[i] {
                last.insert(util::path_key(p), i);
            }
        }
    }
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            paths[i].is_some()
                && it.k != Kind::Other
                && (it.k == Kind::Dir || paths[i].as_deref().map(util::path_key).and_then(|k| last.get(&k)) == Some(&i))
        })
        .collect()
}

// ------------------------------------------------------------------------------------------
// Обычный TAR
// ------------------------------------------------------------------------------------------

pub struct TarJob {
    a: Analysis,
    path: PathBuf,
    state_path: PathBuf,
    resumed: bool,
    orig_size: u64,
    items: Vec<Item>,
    paths: Vec<Option<PathBuf>>,
    write: Vec<bool>,
}

pub fn analyze_tar(path: &Path, settings: &Settings, ctx: &Ctx) -> Result<Box<dyn Job>> {
    let state_path = state::state_path(path);
    let cur_size = fs::metadata(path)?.len();
    let (resumed, orig_size, items, dest, saved_strip) = match state::read(&state_path)? {
        Some(st) => {
            if st.magic != TAR_MAGIC {
                bail!(tf!(
                    "рядом с архивом лежит чужой файл состояния: {}",
                    "there is a foreign state file next to the archive: {}",
                    state_path.display()
                ));
            }
            let orig = state::get_u64(&st.meta, "archive_size")?;
            if cur_size > orig {
                bail!(tf!("файл состояния {} не подходит к архиву", "state file {} does not match the archive", state_path.display()));
            }
            let items: Vec<Item> = serde_json::from_value(st.meta["items"].clone())
                .context(t!("файл состояния повреждён", "the state file is damaged"))?;
            let dest = PathBuf::from(state::get_str(&st.meta, "dest")?);
            let strip = st.meta.get("strip_root").and_then(|v| v.as_bool()).unwrap_or(false);
            (true, orig, items, dest, Some(strip))
        }
        None => {
            let mut ar = tar::Archive::new(BufReader::new(File::open(path)?));
            let mut items = Vec::new();
            for e in ar.entries_with_seek().context(t!("не удалось прочитать TAR", "could not read the TAR"))? {
                ctx.check()?;
                items.push(entry_item(&e.context(t!("TAR повреждён", "the TAR is damaged"))?)?);
            }
            let dest = settings.dest.clone().unwrap_or_else(|| util::default_dest(path));
            (false, cur_size, items, dest, None)
        }
    };
    let parts: Vec<Vec<String>> = items.iter().map(|it| util::safe_parts(&it.n)).collect();
    let strip_root = saved_strip
        .unwrap_or_else(|| util::strip_root_applies(parts.iter().zip(&items).map(|(p, it)| (p.as_slice(), it.k == Kind::Dir)), &dest));
    let paths: Vec<Option<PathBuf>> = parts.iter().map(|p| util::final_path(&dest, p, strip_root)).collect();
    let write = mark_winners(&items, &paths);

    let mut a = Analysis {
        archive: path.to_path_buf(),
        parts: vec![path.to_path_buf()],
        format: "TAR".into(),
        dest: dest.clone(),
        strip_root,
        parts_size: cur_size,
        add_blocked: crate::half_unpacked(resumed),
        ..Default::default()
    };
    let mut units = Vec::new();
    let mut archive_end = cur_size;
    let mut done = 0u64;
    for (i, it) in items.iter().enumerate().rev() {
        if it.h >= cur_size {
            done += 1;
            continue;
        }
        let w = if !write[i] {
            0
        } else if it.k == Kind::Dir {
            a.dirs += 1;
            util::CLUSTER
        } else {
            a.files += 1;
            a.unpacked += it.s;
            a.packed += it.s;
            if a.biggest.as_ref().is_none_or(|(_, s)| it.s > *s) {
                a.biggest = Some((it.n.clone(), it.s));
            }
            util::disk_cost(it.s)
        };
        units.push(Unit { write: w, free: archive_end.saturating_sub(it.h) });
        archive_end = it.h;
    }
    if resumed {
        a.resumed = Some((done, items.len() as u64));
    } else {
        let ps: Vec<&Path> = items
            .iter()
            .enumerate()
            .filter(|(i, it)| write[*i] && it.k != Kind::Dir)
            .filter_map(|(i, _)| paths[i].as_deref())
            .collect();
        (a.conflicts, a.leftovers) = util::find_conflicts(ps);
    }
    let (peak, total) = util::peak(units);
    let state_size = if resumed { 0 } else { items.len() as u64 * 200 + util::CLUSTER };
    finish_analysis(
        &mut a,
        Plan {
            inplace: Some(Ok(peak)),
            streaming: None,
            total,
            state_size,
            normal_unavailable: resumed.then(|| {
                t!(
                    "распаковка на месте уже начата — её можно только продолжить",
                    "in-place unpacking was already started and can only be continued"
                )
                .into()
            }),
        },
    );
    Ok(Box::new(TarJob { a, path: path.to_path_buf(), state_path, resumed, orig_size, items, paths, write }))
}

impl TarJob {
    fn extract(&self, i: usize, src: &mut File, durable: bool, ctx: &Ctx) -> Result<()> {
        let it = &self.items[i];
        let Some(p) = &self.paths[i] else { return Ok(()) };
        if !self.write[i] {
            return Ok(());
        }
        ctx.progress.set_current(&it.n);
        match it.k {
            Kind::Dir => fs::create_dir_all(p)?,
            Kind::File => {
                src.seek(SeekFrom::Start(it.d))?;
                let mut data = (&*src).take(it.s);
                util::write_file(&mut data, p, util::unix_time(it.m), durable, ctx).map_err(|e| e.context(format!("«{}»", it.n)))?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Извлечь папки и файлы, не трогая архив: файлы независимы, и каждый поток берёт свой.
    fn extract_all(&self, picked: &[(&Item, PathBuf)], dest: &Path, ctx: &Ctx) -> Result<()> {
        let mut last = HashMap::new();
        for (i, (it, p)) in picked.iter().enumerate() {
            match it.k {
                Kind::Dir => fs::create_dir_all(p)?,
                // Несколько записей с одним путём — обычное дело для TAR: верна последняя.
                Kind::File => drop(last.insert(util::path_key(p), i)),
                _ => {}
            }
        }
        let mut order: Vec<usize> = last.into_values().collect();
        // Сначала большие файлы: иначе в конце все ждали бы один поток. Мелкие — как в архиве.
        order.sort_by_key(|&i| (std::cmp::Reverse(picked[i].0.s >> 23), i));
        ctx.plan_disk(&self.path, dest);
        let threads = workers::count(&self.path, dest);
        workers::each(
            threads,
            order.len(),
            ctx,
            || Ok(File::open(&self.path)?),
            |src, k, ctx| {
                let (it, p) = &picked[order[k]];
                ctx.progress.set_current(&it.n);
                src.seek(SeekFrom::Start(it.d))?;
                let mut data = (&*src).take(it.s);
                util::write_file(&mut data, p, util::unix_time(it.m), false, ctx).map_err(|e| e.context(format!("«{}»", it.n)))?;
                Ok(())
            },
        )
    }

    fn make_links(&self, ctx: &Ctx) {
        for (i, it) in self.items.iter().enumerate() {
            if self.write[i] && matches!(it.k, Kind::Symlink | Kind::Hardlink) {
                if let Some(p) = &self.paths[i] {
                    make_link(it, p, &self.a.dest, self.a.strip_root, ctx);
                }
            }
        }
    }
}

fn item_entry(it: &Item) -> crate::Entry {
    crate::Entry {
        path: crate::entry_path(&it.n),
        is_dir: it.k == Kind::Dir,
        size: it.s,
        packed: None,
        mtime: util::unix_time(it.m),
        encrypted: false,
    }
}

/// Ссылка при извлечении выбранного: жёсткая — на уже извлечённый файл, символьная — как есть.
fn make_selected_link(it: &Item, path: &Path, sel: &crate::Selection, dest: &Path, ctx: &Ctx) {
    let Some(target) = &it.l else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(path);
    match it.k {
        Kind::Hardlink => {
            if let Some(src) = sel.dest_path(target, dest) {
                if fs::hard_link(&src, path).is_err() && fs::copy(&src, path).is_err() {
                    ctx.progress.log(tf!(
                        "Не удалось создать жёсткую ссылку {} → {target}",
                        "Could not create hard link {} → {target}",
                        it.n
                    ));
                }
            }
        }
        Kind::Symlink => {
            #[cfg(windows)]
            let ok = std::os::windows::fs::symlink_file(target, path).is_ok();
            #[cfg(unix)]
            let ok = std::os::unix::fs::symlink(target, path).is_ok();
            if !ok {
                ctx.progress.log(tf!(
                    "Символьная ссылка пропущена (нет прав): {} → {target}",
                    "Symbolic link skipped (no permission): {} → {target}",
                    it.n
                ));
            }
        }
        _ => {}
    }
}

impl Job for TarJob {
    fn analysis(&self) -> &Analysis {
        &self.a
    }

    fn stream_plan(&self, sel: &crate::Selection) -> Vec<crate::StreamItem> {
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        self.items
            .iter()
            .filter(|it| it.h < len && matches!(it.k, Kind::File | Kind::Dir))
            .filter_map(|it| {
                sel.target(&it.n).map(|rel| crate::StreamItem {
                    rel,
                    is_dir: it.k == Kind::Dir,
                    size: it.s,
                    mtime: util::unix_time(it.m),
                })
            })
            .collect()
    }

    fn stream_selected(
        &mut self,
        sel: &crate::Selection,
        _password: Option<&str>,
        ctx: &Ctx,
        sink: &mut dyn crate::StreamSink,
    ) -> Result<()> {
        let len = fs::metadata(&self.path)?.len();
        let mut src = File::open(&self.path)?;
        for it in self.items.iter().filter(|it| it.h < len && it.k == Kind::File) {
            let Some(rel) = sel.target(&it.n) else { continue };
            ctx.check()?;
            ctx.progress.set_current(&it.n);
            src.seek(SeekFrom::Start(it.d))?;
            let mut data = (&src).take(it.s);
            sink.begin(&rel)?;
            crate::pump(&mut data, sink, ctx)?;
            sink.end()?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<crate::Entry> {
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        self.items.iter().filter(|it| it.h < len && it.k != Kind::Other).map(item_entry).collect()
    }

    fn extract_selected(&mut self, sel: &crate::Selection, dest: &Path, _password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let len = fs::metadata(&self.path)?.len();
        let picked: Vec<(&Item, PathBuf)> = self
            .items
            .iter()
            .filter(|it| it.h < len && it.k != Kind::Other)
            .filter_map(|it| sel.dest_path(&it.n, dest).map(|p| (it, p)))
            .collect();
        ctx.progress.reset(picked.iter().filter(|(it, _)| it.k == Kind::File).map(|(it, _)| it.s).sum());
        self.extract_all(&picked, dest, ctx)?;
        let mut out = Vec::new();
        let mut links = Vec::new();
        for (it, p) in picked {
            match it.k {
                Kind::File => out.push(p),
                Kind::Dir => {}
                _ => links.push((it, p)),
            }
        }
        for (it, p) in links {
            make_selected_link(it, &p, sel, dest, ctx);
        }
        Ok(out)
    }

    fn run(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        if !o.overwrite && !self.a.conflicts.is_empty() {
            bail!(t!(
                "в папке назначения уже есть файлы из архива — включите замену или выберите другую папку",
                "the destination folder already has files from the archive: allow replacing or choose another folder"
            ));
        }
        ctx.progress.reset(self.a.unpacked);
        fs::create_dir_all(&self.a.dest)?;
        match o.mode {
            Mode::InPlace => {
                let af = ArchiveFile::open(&self.path, true, self.orig_size, Arc::new(Vec::new()))?;
                let mut src = File::open(&self.path)?;
                for i in (0..self.items.len()).rev() {
                    if self.items[i].h >= af.real_len() {
                        continue;
                    }
                    ctx.check()?;
                    self.extract(i, &mut src, true, ctx)?;
                    if !self.resumed {
                        // Состояние нужно только с момента первого изменения архива.
                        let meta = json!({
                            "archive_size": self.orig_size,
                            "dest": self.a.dest.to_string_lossy(),
                            "strip_root": self.a.strip_root,
                            "items": self.items,
                        });
                        state::write(&self.state_path, TAR_MAGIC, &meta, None)?;
                        self.resumed = true;
                    }
                    ctx.progress.add_freed(af.truncate(self.items[i].h)?);
                }
                drop(src);
                drop(af);
                self.make_links(ctx);
                remove_archive(&[self.path.clone()], Some(&self.state_path), ctx);
            }
            Mode::Normal => {
                let picked = (0..self.items.len()).filter(|&i| self.write[i]);
                let picked: Vec<(&Item, PathBuf)> = picked.filter_map(|i| Some((&self.items[i], self.paths[i].clone()?))).collect();
                self.extract_all(&picked, &self.a.dest, ctx)?;
                self.make_links(ctx);
                if !o.keep_archive {
                    remove_archive(&[self.path.clone()], None, ctx);
                }
            }
            Mode::Streaming => bail!(t!(
                "для TAR потоковый режим не нужен — выберите «На месте»",
                "streaming is not needed for TAR: choose “In place”"
            )),
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------
// Сжатые потоки
// ------------------------------------------------------------------------------------------

pub(crate) fn decoder<'a, R: BufRead + Send + 'a>(codec: Codec, r: R) -> Result<Box<dyn Read + Send + 'a>> {
    Ok(match codec {
        Codec::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(r)),
        Codec::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(r)),
        Codec::Xz => Box::new(liblzma::bufread::XzDecoder::new_multi_decoder(r)),
        Codec::Zstd => {
            let mut d = zstd::stream::read::Decoder::with_buffer(r)?;
            d.window_log_max(31)?;
            Box::new(d)
        }
    })
}

/// Читает начало распакованного потока, чтобы понять, tar ли внутри.
fn peek<'a>(mut dec: Box<dyn Read + Send + 'a>) -> Result<(bool, impl Read + Send + 'a)> {
    let mut head = vec![0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match dec.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context(t!("сжатый поток повреждён", "the compressed stream is damaged")),
        }
    }
    head.truncate(n);
    let is_tar = n == 512 && looks_like_tar(&head);
    Ok((is_tar, Cursor::new(head).chain(dec)))
}

pub struct StreamJob {
    a: Analysis,
    path: PathBuf,
    state_path: PathBuf,
    codec: Codec,
    is_tar: bool,
    /// Размер распакованного потока (для одиночного файла) или сумма размеров файлов tar.
    out_size: u64,
    /// Для одиночного файла — куда он распакуется.
    single_out: PathBuf,
    /// Содержимое tar (для просмотра) или имя одиночного файла.
    items: Vec<Item>,
    single_name: String,
}

pub fn analyze_stream(path: &Path, codec: Codec, settings: &Settings, ctx: &Ctx) -> Result<Box<dyn Job>> {
    let state_path = state::state_path(path);
    if let Some(st) = state::read(&state_path)? {
        let dest = st.meta.get("dest").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        bail!(tf!(
            "этот архив уже частично израсходован потоковой распаковкой, продолжить её нельзя. \
             Всё, что успело распаковаться, лежит в {dest}. Если архив больше не нужен, удалите его и {}",
            "this archive was already partly consumed by streaming and cannot be continued. \
             Everything that was unpacked is in {dest}. If you no longer need the archive, delete it and {}",
            state_path.display()
        ));
    }
    let size = fs::metadata(path)?.len();
    ctx.progress
        .set_stage(t!("Проверка архива: полное чтение сжатого потока…", "Checking the archive: reading the whole compressed stream…"));
    ctx.progress.reset(size);
    let reader = PunchReader::new(File::open(path)?, false, ctx.progress.clone(), true);
    let (is_tar, mut stream) = peek(decoder(codec, BufReader::with_capacity(1 << 20, reader))?)?;

    let base = util::archive_base_name(path);
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut a = Analysis {
        archive: path.to_path_buf(),
        parts: vec![path.to_path_buf()],
        parts_size: size,
        packed: size,
        ..Default::default()
    };
    let total;
    let out_size;
    let mut single_out = PathBuf::new();
    let mut items: Vec<Item> = Vec::new();
    if is_tar {
        a.format = format!(
            "tar.{}",
            match codec {
                Codec::Gzip => "gz",
                Codec::Bzip2 => "bz2",
                Codec::Xz => "xz",
                Codec::Zstd => "zst",
            }
        );
        let mut ar = tar::Archive::new(stream);
        for e in ar.entries().context(t!("не удалось прочитать TAR", "could not read the TAR"))? {
            ctx.check()?;
            let e = e.context(t!("архив повреждён", "the archive is damaged"))?;
            items.push(entry_item(&e)?);
        }
        // Дочитываем хвост потока: проверяем контрольную сумму до конца.
        io::copy(&mut ar.into_inner(), &mut io::sink()).context(t!("архив повреждён", "the archive is damaged"))?;
        let dest = settings.dest.clone().unwrap_or_else(|| util::default_dest(path));
        let parts: Vec<Vec<String>> = items.iter().map(|it| util::safe_parts(&it.n)).collect();
        let strip_root = util::strip_root_applies(parts.iter().zip(&items).map(|(p, it)| (p.as_slice(), it.k == Kind::Dir)), &dest);
        let paths: Vec<Option<PathBuf>> = parts.iter().map(|p| util::final_path(&dest, p, strip_root)).collect();
        let write = mark_winners(&items, &paths);
        let mut t = 0;
        for (i, it) in items.iter().enumerate() {
            if !write[i] {
                continue;
            }
            if it.k == Kind::Dir {
                a.dirs += 1;
                t += util::CLUSTER;
            } else if it.k == Kind::File {
                a.files += 1;
                a.unpacked += it.s;
                t += util::disk_cost(it.s);
                if a.biggest.as_ref().is_none_or(|(_, s)| it.s > *s) {
                    a.biggest = Some((it.n.clone(), it.s));
                }
            }
        }
        out_size = a.unpacked;
        total = t;
        let ps: Vec<&Path> = items
            .iter()
            .enumerate()
            .filter(|(i, it)| write[*i] && it.k == Kind::File)
            .filter_map(|(i, _)| paths[i].as_deref())
            .collect();
        (a.conflicts, a.leftovers) = util::find_conflicts(ps);
        a.dest = dest;
        a.strip_root = strip_root;
    } else {
        a.format = tf!("{} (один файл)", "{} (single file)", codec.name());
        let why = t!(
            "внутри один сжатый файл, а не архив: добавить к нему другие нельзя",
            "it is a single compressed file, not an archive: nothing can be added to it"
        );
        a.add_blocked = Some(why.into());
        let n = io::copy(&mut stream, &mut io::sink()).context(t!("архив повреждён", "the archive is damaged"))?;
        a.files = 1;
        a.unpacked = n;
        out_size = n;
        total = util::disk_cost(n);
        a.dest = settings.dest.clone().unwrap_or(parent);
        single_out = a.dest.join(&base);
        (a.conflicts, a.leftovers) = util::find_conflicts([single_out.as_path()]);
    }
    let streaming = if !space::supports_sparse(path) {
        Err(t!(
            "диск с архивом не поддерживает разреженные файлы (нужна NTFS)",
            "the archive's drive does not support sparse files (NTFS is required)"
        )
        .to_string())
    } else {
        Ok(total.saturating_sub(size) + PunchReader::lag())
    };
    a.notes.push(
        t!("Сжатый поток проверен целиком: контрольные суммы сошлись.", "The whole compressed stream was checked: checksums match.")
            .into(),
    );
    finish_analysis(
        &mut a,
        Plan {
            inplace: Some(Err(t!(
                "сжатый поток читается только целиком от начала к концу — \
                           подходит потоковый режим или обычная распаковка",
                "a compressed stream can only be read as a whole from start to end: \
                           use streaming or normal unpacking"
            )
            .into())),
            streaming: Some(streaming),
            total,
            state_size: util::CLUSTER,
            normal_unavailable: None,
        },
    );
    Ok(Box::new(StreamJob { a, path: path.to_path_buf(), state_path, codec, is_tar, out_size, single_out, items, single_name: base }))
}

impl Job for StreamJob {
    fn analysis(&self) -> &Analysis {
        &self.a
    }

    fn stream_plan(&self, sel: &crate::Selection) -> Vec<crate::StreamItem> {
        self.entries()
            .into_iter()
            .filter_map(|e| sel.target(&e.path).map(|rel| crate::StreamItem { rel, is_dir: e.is_dir, size: e.size, mtime: e.mtime }))
            .collect()
    }

    fn stream_selected(
        &mut self,
        sel: &crate::Selection,
        _password: Option<&str>,
        ctx: &Ctx,
        sink: &mut dyn crate::StreamSink,
    ) -> Result<()> {
        let reader = PunchReader::new(File::open(&self.path)?, false, ctx.progress.clone(), false);
        let (_, mut stream) = peek(decoder(self.codec, BufReader::with_capacity(1 << 20, reader))?)?;
        if !self.is_tar {
            if let Some(rel) = sel.target(&self.single_name) {
                sink.begin(&rel)?;
                crate::pump(&mut stream, sink, ctx)?;
                sink.end()?;
            }
            return Ok(());
        }
        let mut ar = tar::Archive::new(stream);
        for e in ar.entries()? {
            ctx.check()?;
            let mut e = e?;
            let it = entry_item(&e)?;
            if it.k != Kind::File {
                continue;
            }
            let Some(rel) = sel.target(&it.n) else { continue };
            ctx.progress.set_current(&it.n);
            sink.begin(&rel)?;
            crate::pump(&mut e, sink, ctx)?;
            sink.end()?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<crate::Entry> {
        if self.is_tar {
            self.items.iter().filter(|it| it.k != Kind::Other).map(item_entry).collect()
        } else {
            vec![crate::Entry {
                path: self.single_name.clone(),
                is_dir: false,
                size: self.out_size,
                packed: Some(self.a.packed),
                mtime: fs::metadata(&self.path).and_then(|m| m.modified()).ok(),
                encrypted: false,
            }]
        }
    }

    fn extract_selected(&mut self, sel: &crate::Selection, dest: &Path, _password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let reader = PunchReader::new(File::open(&self.path)?, false, ctx.progress.clone(), false);
        let (_, mut stream) = peek(decoder(self.codec, BufReader::with_capacity(1 << 20, reader))?)?;
        let mut out = Vec::new();
        if !self.is_tar {
            if let Some(p) = sel.dest_path(&self.single_name, dest) {
                ctx.progress.reset(self.out_size);
                ctx.progress.set_current(&self.single_name);
                util::write_file(&mut stream, &p, None, false, ctx)?;
                out.push(p);
            }
            return Ok(out);
        }
        ctx.progress.reset(self.items.iter().filter(|it| it.k == Kind::File && sel.target(&it.n).is_some()).map(|it| it.s).sum());
        let mut links = Vec::new();
        workers::read_ahead(stream, |stream| {
            workers::with_writers(workers::count(&self.path, dest), ctx, |files| {
                let mut ar = tar::Archive::new(stream);
                for e in ar.entries()? {
                    ctx.check()?;
                    let mut e = e?;
                    let it = entry_item(&e)?;
                    let Some(p) = sel.dest_path(&it.n, dest) else { continue };
                    ctx.progress.set_current(&it.n);
                    match it.k {
                        Kind::Dir => fs::create_dir_all(&p)?,
                        Kind::File => {
                            files
                                .write(&mut e, &p, util::unix_time(it.m), it.s, ctx)
                                .map_err(|err| err.context(format!("«{}»", it.n)))?;
                            out.push(p);
                        }
                        Kind::Symlink | Kind::Hardlink => links.push((it, p)),
                        Kind::Other => {}
                    }
                }
                Ok(())
            })
        })?;
        for (it, p) in links {
            make_selected_link(&it, &p, sel, dest, ctx);
        }
        Ok(out)
    }

    fn run(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        if !o.overwrite && !self.a.conflicts.is_empty() {
            bail!(t!(
                "в папке назначения уже есть файлы из архива — включите замену или выберите другую папку",
                "the destination folder already has files from the archive: allow replacing or choose another folder"
            ));
        }
        let punch = match o.mode {
            Mode::Streaming => true,
            Mode::Normal => false,
            Mode::InPlace => bail!(t!(
                "для сжатого потока выберите потоковый режим или обычную распаковку",
                "for a compressed stream choose streaming or normal unpacking"
            )),
        };
        ctx.progress.reset(self.out_size);
        fs::create_dir_all(&self.a.dest)?;
        if punch {
            state::write(&self.state_path, STREAM_MAGIC, &json!({"dest": self.a.dest.to_string_lossy()}), None)?;
        }
        let file = OpenOptions::new().read(true).write(punch).open(&self.path)?;
        let reader = PunchReader::new(file, punch, ctx.progress.clone(), false);
        let (_, mut stream) = peek(decoder(self.codec, BufReader::with_capacity(1 << 20, reader))?)?;
        if self.is_tar {
            let mut links = Vec::new();
            // Файлы архива, начиная с `stream`; каждый пишет `write`.
            let mut unpack = |stream: &mut dyn Read, write: &dyn Fn(&mut dyn Read, &Path, &Item) -> Result<()>| -> Result<()> {
                let mut ar = tar::Archive::new(stream);
                for e in ar.entries()? {
                    ctx.check()?;
                    let mut e = e?;
                    let it = entry_item(&e)?;
                    let parts = util::safe_parts(&it.n);
                    let Some(p) = util::final_path(&self.a.dest, &parts, self.a.strip_root) else { continue };
                    ctx.progress.set_current(&it.n);
                    match it.k {
                        Kind::Dir => fs::create_dir_all(&p)?,
                        Kind::File => write(&mut e, &p, &it).map_err(|err| err.context(format!("«{}»", it.n)))?,
                        Kind::Symlink | Kind::Hardlink => links.push((it, p)),
                        Kind::Other => {}
                    }
                }
                io::copy(&mut ar.into_inner(), &mut io::sink())?;
                Ok(())
            };
            if punch {
                // Прочитанное исчезает из архива: каждый файл — на диск до чтения следующего.
                unpack(&mut stream, &|data, p, it| util::write_file(data, p, util::unix_time(it.m), true, ctx).map(|_| ()))?;
            } else {
                workers::read_ahead(stream, |stream| {
                    workers::with_writers(workers::count(&self.path, &self.a.dest), ctx, |files| {
                        unpack(stream, &|data, p, it| files.write(data, p, util::unix_time(it.m), it.s, ctx))
                    })
                })?;
            }
            for (it, p) in links {
                make_link(&it, &p, &self.a.dest, self.a.strip_root, ctx);
            }
        } else {
            ctx.progress.set_current(self.single_out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            util::write_file(&mut stream, &self.single_out, None, punch, ctx)?;
        }
        if punch || !o.keep_archive {
            remove_archive(&[self.path.clone()], punch.then_some(self.state_path.as_path()), ctx);
        }
        Ok(())
    }
}
