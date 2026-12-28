//! ZIP: файлы лежат подряд, оглавление — в конце. Распаковываем с конца к началу и после
//! каждого файла обрезаем архив до его начала. Копия оглавления хранится в файле состояния.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use zip::result::ZipError;
use zip::{CompressionMethod, ZipArchive};

use crate::util::{self, Unit};
use crate::view::ArchiveFile;
use crate::{Analysis, Ctx, EzError, Job, Mode, Plan, RunOptions, Settings, finish_analysis, remove_archive, space, state, workers};

const MAGIC: &str = "EASYZIP-STATE 1";

struct Entry {
    index: usize,
    name: String,
    path: Option<PathBuf>,
    is_dir: bool,
    offset: u64,
    size: u64,
    csize: u64,
    mtime: Option<SystemTime>,
    encrypted: bool,
    /// Устаревший дубликат: в архиве есть более поздняя запись с тем же путём.
    skip: bool,
    done: bool,
}

pub struct ZipJob {
    a: Analysis,
    archive: PathBuf,
    state_path: PathBuf,
    resumed: bool,
    orig_size: u64,
    tail_start: u64,
    tail: Arc<Vec<u8>>,
    codepage: u32,
    /// По убыванию смещения: в этом порядке распаковываем на месте.
    entries: Vec<Entry>,
}

fn zip_err(e: ZipError) -> anyhow::Error {
    match e {
        ZipError::InvalidPassword => EzError::WrongPassword.into(),
        other => anyhow!("ZIP: {other}"),
    }
}

pub fn analyze(path: &Path, settings: &Settings, _ctx: &Ctx) -> Result<Box<dyn Job>> {
    let state_path = state::state_path(path);
    let cur_size = fs::metadata(path)?.len();
    let (resumed, orig_size, tail_start, tail, dest, saved_strip, cp) = match state::read(&state_path)? {
        Some(st) => {
            if st.magic != MAGIC {
                bail!(tf!(
                    "рядом с архивом лежит чужой файл состояния: {}",
                    "there is a foreign state file next to the archive: {}",
                    state_path.display()
                ));
            }
            let orig = state::get_u64(&st.meta, "archive_size")?;
            let cd = state::get_u64(&st.meta, "cd_start")?;
            if cur_size > orig {
                bail!(tf!(
                    "архив больше, чем был в начале распаковки — похоже, это другой файл. \
                     Удалите {}, если уверены",
                    "the archive is larger than when unpacking started: it looks like a different file. \
                     Delete {} if you are sure",
                    state_path.display()
                ));
            }
            if st.blob.len() as u64 != orig - cd {
                bail!(tf!("файл состояния {} повреждён", "state file {} is damaged", state_path.display()));
            }
            let dest = PathBuf::from(state::get_str(&st.meta, "dest")?);
            let cp = st.meta.get("encoding").and_then(|v| v.as_str()).and_then(util::codepage_from_name);
            let strip = st.meta.get("strip_root").and_then(|v| v.as_bool()).unwrap_or(false);
            (true, orig, cd, st.blob, dest, Some(strip), cp)
        }
        None => {
            let za = ZipArchive::new(BufReader::new(File::open(path)?)).map_err(zip_err)?;
            let cd = za.central_directory_start();
            drop(za);
            let mut f = File::open(path)?;
            f.seek(SeekFrom::Start(cd))?;
            let mut tail = Vec::new();
            f.read_to_end(&mut tail)?;
            let dest = settings.dest.clone().unwrap_or_else(|| util::default_dest(path));
            let cp = settings.encoding.as_deref().and_then(util::codepage_from_name);
            (false, cur_size, cd, tail, dest, None, cp)
        }
    };
    let codepage = cp.unwrap_or_else(space::oem_codepage);
    let tail = Arc::new(tail);
    let af = ArchiveFile::open(path, false, tail_start, tail.clone())?;
    let za = ZipArchive::new(af.reader()).map_err(zip_err)?;

    let mut problems = Vec::new();
    let mut raw = Vec::with_capacity(za.len());
    for i in 0..za.len() {
        let e = za.by_index_data(i).map_err(zip_err)?;
        let name = util::decode_legacy(e.name_raw(), codepage);
        let is_dir = e.is_dir() || name.ends_with(['/', '\\']);
        #[allow(deprecated)]
        if let CompressionMethod::Unsupported(m) = e.compression() {
            problems.push(tf!("«{name}»: метод сжатия №{m} не поддерживается", "“{name}”: compression method #{m} is not supported"));
        }
        let mtime = e.last_modified().and_then(|d| {
            util::local_time(d.year() as i32, d.month() as u32, d.day() as u32, d.hour() as u32, d.minute() as u32, d.second() as u32)
        });
        raw.push((
            util::safe_parts(&name),
            Entry {
                index: i,
                name,
                path: None,
                is_dir,
                offset: e.header_start(),
                size: e.size(),
                csize: e.compressed_size(),
                mtime,
                encrypted: e.encrypted(),
                skip: false,
                done: false,
            },
        ));
    }
    let strip_root = saved_strip.unwrap_or_else(|| util::strip_root_applies(raw.iter().map(|(p, e)| (p.as_slice(), e.is_dir)), &dest));
    let mut entries: Vec<Entry> = raw
        .into_iter()
        .map(|(parts, mut e)| {
            e.path = util::final_path(&dest, &parts, strip_root);
            e.done = e.offset >= cur_size;
            e
        })
        .collect();
    entries.sort_by(|a, b| b.offset.cmp(&a.offset));

    // Одинаковые пути: побеждает последняя запись архива, как в unzip.
    let mut seen: HashSet<String> =
        entries.iter().filter(|e| e.done && !e.is_dir).filter_map(|e| e.path.as_deref().map(util::path_key)).collect();
    for e in entries.iter_mut().filter(|e| !e.done && !e.is_dir) {
        if let Some(p) = &e.path {
            if !seen.insert(util::path_key(p)) {
                e.skip = true;
            }
        }
    }

    let mut a = Analysis {
        archive: path.to_path_buf(),
        parts: vec![path.to_path_buf()],
        format: "ZIP".into(),
        dest: dest.clone(),
        strip_root,
        parts_size: cur_size,
        add_blocked: crate::half_unpacked(resumed),
        problems,
        ..Default::default()
    };
    let todo: Vec<&Entry> = entries.iter().filter(|e| !e.done).collect();
    for e in &todo {
        if e.path.is_none() || e.skip {
            continue;
        }
        if e.is_dir {
            a.dirs += 1;
        } else {
            a.files += 1;
            a.packed += e.csize;
            a.unpacked += e.size;
            a.encrypted |= e.encrypted;
            if a.biggest.as_ref().is_none_or(|(_, s)| e.size > *s) {
                a.biggest = Some((e.name.clone(), e.size));
            }
        }
    }
    if resumed {
        a.resumed = Some(((entries.len() - todo.len()) as u64, entries.len() as u64));
    } else {
        let paths: Vec<&Path> = todo.iter().filter(|e| !e.is_dir && !e.skip).filter_map(|e| e.path.as_deref()).collect();
        (a.conflicts, a.leftovers) = util::find_conflicts(paths);
    }
    let mut archive_end = cur_size;
    let units: Vec<Unit> = todo
        .iter()
        .map(|e| {
            let write = match (&e.path, e.skip, e.is_dir) {
                (None, _, _) | (_, true, _) => 0,
                (_, _, true) => util::CLUSTER,
                _ => util::disk_cost(e.size),
            };
            let u = Unit { write, free: archive_end.saturating_sub(e.offset) };
            archive_end = archive_end.min(e.offset);
            u
        })
        .collect();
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

    Ok(Box::new(ZipJob { a, archive: path.to_path_buf(), state_path, resumed, orig_size, tail_start, tail, codepage, entries }))
}

fn extract_entry<R: Read + Seek>(za: &mut ZipArchive<R>, e: &Entry, password: Option<&str>, durable: bool, ctx: &Ctx) -> Result<()> {
    let Some(path) = &e.path else { return Ok(()) };
    if e.skip {
        return Ok(());
    }
    extract_entry_to(za, e, path, password, durable, ctx)
}

fn extract_entry_to<R: Read + Seek>(
    za: &mut ZipArchive<R>,
    e: &Entry,
    path: &Path,
    password: Option<&str>,
    durable: bool,
    ctx: &Ctx,
) -> Result<()> {
    ctx.progress.set_current(&e.name);
    if e.is_dir {
        fs::create_dir_all(path)?;
        return Ok(());
    }
    let mut zf = match (e.encrypted, password) {
        (true, Some(pw)) => za.by_index_decrypt(e.index, pw.as_bytes()),
        (true, None) => return Err(EzError::NeedPassword.into()),
        (false, _) => za.by_index(e.index),
    }
    .map_err(zip_err)?;
    util::write_file(&mut zf, path, e.mtime, durable, ctx).map_err(|err| {
        if crate::error_kind(&err).is_some() {
            err
        } else if e.encrypted && err.to_string().to_lowercase().contains("checksum") {
            anyhow!(tf!(
                "«{}»: контрольная сумма не сошлась — неверный пароль или архив повреждён",
                "“{}”: checksum mismatch: wrong password or damaged archive",
                e.name
            ))
        } else {
            err.context(format!("«{}»", e.name))
        }
    })?;
    Ok(())
}

impl ZipJob {
    /// Проверяет пароль до каких-либо изменений: расшифровывает самый маленький
    /// зашифрованный файл целиком (со сверкой контрольной суммы).
    fn verify_password(&self, password: Option<&str>) -> Result<()> {
        let Some(e) = self.entries.iter().filter(|e| !e.done && e.encrypted && !e.is_dir && !e.skip).min_by_key(|e| e.csize) else {
            return Ok(());
        };
        let Some(pw) = password else { return Err(EzError::NeedPassword.into()) };
        let af = ArchiveFile::open(&self.archive, false, self.tail_start, self.tail.clone())?;
        let mut za = ZipArchive::new(af.reader()).map_err(zip_err)?;
        let mut zf = za.by_index_decrypt(e.index, pw.as_bytes()).map_err(zip_err)?;
        if std::io::copy(&mut zf, &mut std::io::sink()).is_err() {
            return Err(EzError::WrongPassword.into());
        }
        Ok(())
    }

    fn run_inplace(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        let af = ArchiveFile::open(&self.archive, true, self.tail_start, self.tail.clone())?;
        let mut za = ZipArchive::new(af.reader()).map_err(zip_err)?;
        fs::create_dir_all(&self.a.dest)?;
        ctx.plan_disk(&self.archive, &self.a.dest);
        for e in self.entries.iter_mut().filter(|e| !e.done) {
            ctx.check()?;
            extract_entry(&mut za, e, o.password.as_deref(), true, ctx)?;
            if !self.resumed {
                // Состояние нужно только с момента первого изменения архива.
                let meta = json!({
                    "archive_size": self.orig_size,
                    "cd_start": self.tail_start,
                    "dest": self.a.dest.to_string_lossy(),
                    "encoding": format!("cp{}", self.codepage),
                    "strip_root": self.a.strip_root,
                });
                state::write(&self.state_path, MAGIC, &meta, Some(&self.tail))?;
                self.resumed = true;
            }
            let freed = af.truncate(e.offset)?;
            ctx.progress.add_freed(freed);
            e.done = true;
        }
        drop(za);
        drop(af);
        remove_archive(&[self.archive.clone()], Some(&self.state_path), ctx);
        Ok(())
    }

    /// Извлечь выбранное, не трогая архив: файлы независимы, и каждый поток берёт свой.
    fn extract_all(&self, picked: Vec<(&Entry, PathBuf)>, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<()> {
        let mut last = std::collections::HashMap::new();
        for (i, (e, p)) in picked.iter().enumerate() {
            if e.is_dir {
                fs::create_dir_all(p)?;
            } else {
                // Две записи с одним путём: остаётся последняя, как при распаковке по порядку.
                last.insert(util::path_key(p), i);
            }
        }
        let mut order: Vec<usize> = last.into_values().collect();
        // Сначала большие файлы: иначе в конце все ждали бы один поток. Мелкие — как в архиве.
        order.sort_by_key(|&i| (std::cmp::Reverse(picked[i].0.size >> 23), i));
        let af = ArchiveFile::open(&self.archive, false, self.tail_start, self.tail.clone())?;
        let za = ZipArchive::new(af.reader()).map_err(zip_err)?;
        ctx.plan_disk(&self.archive, dest);
        let threads = workers::count(&self.archive, dest);
        workers::each(
            threads,
            order.len(),
            ctx,
            || Ok(za.clone()),
            |za, k, ctx| {
                let (e, p) = &picked[order[k]];
                extract_entry_to(za, e, p, password, false, ctx)
            },
        )
    }

    fn run_normal(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        fs::create_dir_all(&self.a.dest)?;
        let picked = self.entries.iter().rev().filter(|e| !e.skip).filter_map(|e| e.path.clone().map(|p| (e, p))).collect();
        self.extract_all(picked, &self.a.dest, o.password.as_deref(), ctx)?;
        if !o.keep_archive {
            remove_archive(&[self.archive.clone()], None, ctx);
        }
        Ok(())
    }
}

impl Job for ZipJob {
    fn analysis(&self) -> &Analysis {
        &self.a
    }

    fn stream_plan(&self, sel: &crate::Selection) -> Vec<crate::StreamItem> {
        self.entries
            .iter()
            .rev()
            .filter(|e| !e.done && !e.skip)
            .filter_map(|e| sel.target(&e.name).map(|rel| crate::StreamItem { rel, is_dir: e.is_dir, size: e.size, mtime: e.mtime }))
            .collect()
    }

    fn stream_selected(
        &mut self,
        sel: &crate::Selection,
        password: Option<&str>,
        ctx: &Ctx,
        sink: &mut dyn crate::StreamSink,
    ) -> Result<()> {
        let af = ArchiveFile::open(&self.archive, false, self.tail_start, self.tail.clone())?;
        let mut za = ZipArchive::new(af.reader()).map_err(zip_err)?;
        for e in self.entries.iter().rev().filter(|e| !e.done && !e.skip && !e.is_dir) {
            let Some(rel) = sel.target(&e.name) else { continue };
            ctx.check()?;
            ctx.progress.set_current(&e.name);
            let mut zf = match (e.encrypted, password) {
                (true, Some(pw)) => za.by_index_decrypt(e.index, pw.as_bytes()),
                (true, None) => return Err(EzError::NeedPassword.into()),
                (false, _) => za.by_index(e.index),
            }
            .map_err(zip_err)?;
            sink.begin(&rel)?;
            crate::pump(&mut zf, sink, ctx).map_err(|err| err.context(format!("«{}»", e.name)))?;
            sink.end()?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<crate::Entry> {
        self.entries
            .iter()
            .filter(|e| !e.done)
            .map(|e| crate::Entry {
                path: crate::entry_path(&e.name),
                is_dir: e.is_dir,
                size: e.size,
                packed: Some(e.csize),
                mtime: e.mtime,
                encrypted: e.encrypted,
            })
            .collect()
    }

    fn extract_selected(&mut self, sel: &crate::Selection, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let picked: Vec<(&Entry, PathBuf)> =
            self.entries.iter().rev().filter(|e| !e.done).filter_map(|e| sel.dest_path(&e.name, dest).map(|p| (e, p))).collect();
        ctx.progress.reset(picked.iter().filter(|(e, _)| !e.is_dir).map(|(e, _)| e.size).sum());
        let out = picked.iter().filter(|(e, _)| !e.is_dir).map(|(_, p)| p.clone()).collect();
        self.extract_all(picked, dest, password, ctx)?;
        Ok(out)
    }

    fn run(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        if !self.a.problems.is_empty() {
            bail!(t!("в архиве есть записи, которые не получится распаковать", "the archive has entries that cannot be unpacked"));
        }
        if !o.overwrite && !self.a.conflicts.is_empty() {
            bail!(t!(
                "в папке назначения уже есть файлы из архива — включите замену или выберите другую папку",
                "the destination folder already has files from the archive: allow replacing or choose another folder"
            ));
        }
        ctx.progress.set_stage(t!("Проверка пароля…", "Checking the password…"));
        self.verify_password(o.password.as_deref())?;
        ctx.progress.set_stage(t!("Распаковка…", "Unpacking…"));
        ctx.progress.reset(self.a.unpacked);
        match o.mode {
            Mode::InPlace => self.run_inplace(o, ctx),
            Mode::Normal => self.run_normal(o, ctx),
            Mode::Streaming => bail!(t!(
                "для ZIP потоковый режим не нужен — выберите «На месте»",
                "streaming is not needed for ZIP: choose “In place”"
            )),
        }
    }
}
