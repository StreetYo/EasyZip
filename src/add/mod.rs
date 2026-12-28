//! Добавление файлов в архивы и создание новых: ZIP, 7z, TAR и сжатые TAR. В RAR добавлять
//! нельзя: этот формат закрыт, его создаёт только WinRAR.
//!
//! В ZIP, 7z и TAR новые файлы дописываются в конец самого архива: старые данные не трогаются и не
//! переписываются, вторая копия архива на диске не нужна ([`Edit`]). Заменяемые файлы так не убрать,
//! поэтому с заменой (и для сжатых TAR) архив пишется заново рядом и подменяет старый в самом конце.
//! В обоих случаях сбой или отмена посередине оставляют прежний архив.

mod sevenz;
mod tar;
mod zip;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::{Codec, Ctx, EzError, Job, Kind, Settings, StreamSink, detect, entry_path, journal, space, state, util};

/// Насколько старательно сжимать.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    Store,
    Fast,
    #[default]
    Normal,
    Max,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Store, Level::Fast, Level::Normal, Level::Max];

    pub fn title(self) -> &'static str {
        match self {
            Level::Store => t!("Без сжатия", "No compression"),
            Level::Fast => t!("Быстрое", "Fast"),
            Level::Normal => t!("Обычное", "Normal"),
            Level::Max => t!("Сильное", "Best"),
        }
    }
}

/// Что делать с файлами, которые в архиве уже есть.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Existing {
    /// Ничего не менять и вернуть [`EzError::Exists`].
    #[default]
    Ask,
    Replace,
    Skip,
}

#[derive(Clone, Debug, Default)]
pub struct AddOptions {
    /// Папка внутри архива, куда класть файлы («» — корень).
    pub into: String,
    /// Для зашифрованного архива обязателен; для остальных — зашифровать добавляемое.
    pub password: Option<String>,
    pub level: Level,
    pub existing: Existing,
    /// Кодировка старых имён ZIP, как в [`Settings`].
    pub encoding: Option<String>,
}

/// Чем кончилось добавление.
#[derive(Clone, Debug, Default)]
pub struct AddReport {
    pub created: bool,
    pub files: u64,
    pub dirs: u64,
    pub replaced: u64,
    pub skipped: u64,
    pub size_before: u64,
    pub size_after: u64,
    /// Имена добавленного на верхнем уровне (чтобы выделить в списке).
    pub top: Vec<String>,
}

/// Файл или папка на диске и место в архиве.
struct Item {
    src: PathBuf,
    /// Путь в архиве через «/», без «/» на конце.
    name: String,
    is_dir: bool,
    size: u64,
    mtime: Option<SystemTime>,
}

const UNDO_MAGIC: &str = "EASYZIP-ADD 1";
const COPY_BUF: usize = 1 << 20;

/// Имена, по которым создаётся новый архив.
fn kind_by_name(path: &Path) -> Option<Kind> {
    let n = path.file_name()?.to_string_lossy().to_lowercase();
    let ends = |list: &[&str]| list.iter().any(|s| n.ends_with(s));
    Some(if ends(&[".zip"]) {
        Kind::Zip
    } else if ends(&[".7z"]) {
        Kind::SevenZ
    } else if ends(&[".tar"]) {
        Kind::Tar
    } else if ends(&[".tar.gz", ".tgz"]) {
        Kind::Compressed(Codec::Gzip)
    } else if ends(&[".tar.bz2", ".tbz2", ".tbz"]) {
        Kind::Compressed(Codec::Bzip2)
    } else if ends(&[".tar.xz", ".txz"]) {
        Kind::Compressed(Codec::Xz)
    } else if ends(&[".tar.zst", ".tzst"]) {
        Kind::Compressed(Codec::Zstd)
    } else {
        return None;
    })
}

/// Можно ли создать архив с таким именем и умеет ли он пароль.
pub fn can_create(path: &Path) -> Option<bool> {
    kind_by_name(path).map(|k| matches!(k, Kind::Zip | Kind::SevenZ))
}

fn undo_path(archive: &Path) -> PathBuf {
    let mut s = archive.as_os_str().to_os_string();
    s.push(".easyzip-undo");
    s.into()
}

// ------------------------------------------------------------------------------ правка на месте

/// Дописывание в конец архива с возможностью вернуть всё как было.
///
/// Перезаписываются только «хвост» (оглавление или заголовок после данных) и первые байты; они
/// заранее сохраняются в `<архив>.easyzip-undo`. Если программа упала или отключилось питание,
/// архив восстановит [`recover`] при следующем открытии.
struct Edit {
    file: File,
    undo: PathBuf,
    /// Держит файл отмены занятым: пока он занят, правка ещё идёт.
    lock: Option<File>,
    before: Before,
    done: bool,
}

/// Прежнее состояние архива.
struct Before {
    len: u64,
    keep: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Before {
    fn restore(&self, file: &mut File) -> io::Result<()> {
        file.seek(SeekFrom::Start(self.keep))?;
        file.write_all(&self.tail)?;
        file.set_len(self.len)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&self.head)?;
        file.sync_all()
    }
}

/// Открыть архив для записи; читать его другим можно, писать — нет.
fn open_exclusive(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        o.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    o.open(path)
}

/// Открыть файл отмены так, чтобы больше никто не мог.
fn lock_undo(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0);
    }
    o.open(path)
}

impl Edit {
    /// `keep` — где кончаются данные, которые остаются нетронутыми.
    fn begin(path: &Path, keep: u64) -> Result<Edit> {
        let mut file = open_exclusive(path)
            .with_context(|| tf!("не удалось открыть {} для записи", "could not open {} for writing", path.display()))?;
        let len = file.metadata()?.len();
        let mut head = vec![0u8; keep.min(32) as usize];
        file.read_exact(&mut head)?;
        file.seek(SeekFrom::Start(keep))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        let undo = undo_path(path);
        let mut blob = head.clone();
        blob.extend_from_slice(&tail);
        state::write(&undo, UNDO_MAGIC, &json!({ "len": len, "keep": keep, "head": head.len() }), Some(&blob))?;
        let lock = lock_undo(&undo).ok();
        Ok(Edit { file, undo, lock, before: Before { len, keep, head, tail }, done: false })
    }

    /// Второй описатель того же файла — для пишущих библиотек.
    fn writer(&self) -> Result<File> {
        let mut f = self.file.try_clone()?;
        f.seek(SeekFrom::Start(self.before.keep))?;
        Ok(f)
    }

    /// Новый конец архива; дальше отменять нечего.
    fn commit(mut self, len: u64) -> Result<()> {
        self.file.set_len(len)?;
        self.file.sync_all()?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Edit {
    fn drop(&mut self) {
        if !self.done {
            if let Err(e) = self.before.restore(&mut self.file) {
                // Файл отмены остаётся: восстановим при следующем открытии.
                journal::error(tf!("Не удалось вернуть архив как был: {e}", "Could not restore the archive: {e}"));
                return;
            }
        }
        self.lock = None;
        let _ = fs::remove_file(&self.undo);
    }
}

/// Если прошлое добавление оборвалось (сбой, питание), вернуть архиву прежний вид.
pub(crate) fn recover(path: &Path) -> Result<()> {
    let undo = undo_path(path);
    let lock = match lock_undo(&undo) {
        Ok(f) => f,
        // Файла нет — или быть не может: имя архива и так предельной длины.
        Err(_) if !undo.exists() => {
            // Недописанная копия архива; если её никто не держит, она уже не нужна.
            let part = util::part_path(path);
            if part.exists() && lock_undo(&part).is_ok() {
                let _ = fs::remove_file(&part);
            }
            return Ok(());
        }
        Err(_) => bail!(t!("в этот архив сейчас добавляются файлы", "files are being added to this archive right now")),
    };
    drop(lock);
    let bad = || tf!("файл {} повреждён", "file {} is damaged", undo.display());
    let Some(st) = state::read(&undo)?.filter(|s| s.magic == UNDO_MAGIC) else { bail!(bad()) };
    let (len, keep) = (state::get_u64(&st.meta, "len")?, state::get_u64(&st.meta, "keep")?);
    let head = state::get_u64(&st.meta, "head")? as usize;
    if st.blob.len() < head || (st.blob.len() - head) as u64 != len.saturating_sub(keep) || fs::metadata(path)?.len() < keep {
        bail!(bad());
    }
    let before = Before { len, keep, head: st.blob[..head].to_vec(), tail: st.blob[head..].to_vec() };
    let mut f = open_exclusive(path)?;
    before.restore(&mut f)?;
    drop(f);
    let _ = fs::remove_file(&undo);
    journal::warn(tf!(
        "Прошлое добавление в {} оборвалось — архив возвращён в прежний вид",
        "The previous adding to {} was interrupted: the archive was restored",
        path.display()
    ));
    Ok(())
}

/// Новый архив рядом со старым: подменит его, только когда готов целиком.
struct Fresh {
    file: Option<File>,
    tmp: PathBuf,
    dest: PathBuf,
}

impl Fresh {
    fn create(dest: &Path) -> Result<Fresh> {
        let tmp = util::part_path(dest);
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(true);
        let file = o.open(&tmp).with_context(|| tf!("не удалось создать {}", "could not create {}", tmp.display()))?;
        Ok(Fresh { file: Some(file), tmp, dest: dest.to_path_buf() })
    }

    fn writer(&self) -> Result<File> {
        Ok(self.file.as_ref().unwrap().try_clone()?)
    }

    fn commit(mut self) -> Result<()> {
        self.file.take().unwrap().sync_all()?;
        fs::rename(&self.tmp, &self.dest)
            .with_context(|| tf!("не удалось заменить архив {}", "could not replace the archive {}", self.dest.display()))
    }
}

impl Drop for Fresh {
    fn drop(&mut self) {
        self.file = None;
        let _ = fs::remove_file(&self.tmp);
    }
}

// ----------------------------------------------------------------------------------- помощники

/// Файл с диска: открывается, когда до него дойдёт очередь, считает ход работы и слушает отмену.
struct Source<'a> {
    item: &'a Item,
    ctx: &'a Ctx,
    file: Option<File>,
}

impl<'a> Source<'a> {
    fn new(item: &'a Item, ctx: &'a Ctx) -> Self {
        Source { item, ctx, file: None }
    }
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ctx.cancelled() {
            return Err(io::Error::other(EzError::Cancelled));
        }
        let explain = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", self.item.src.display()));
        if self.file.is_none() {
            self.ctx.progress.set_current(&self.item.name);
            self.file = Some(File::open(&self.item.src).map_err(explain)?);
        }
        let n = self.file.as_mut().unwrap().read(buf).map_err(explain)?;
        self.ctx.progress.add(n as u64);
        Ok(n)
    }
}

/// Чтение с учётом хода работы и отмены (для старых данных, которые переписываются).
struct Counted<'a, R> {
    inner: R,
    ctx: &'a Ctx,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ctx.cancelled() {
            return Err(io::Error::other(EzError::Cancelled));
        }
        let n = self.inner.read(buf)?;
        self.ctx.progress.add(n as u64);
        Ok(n)
    }
}

/// Скопировать ровно `len` байт.
fn copy_exact(src: &mut dyn Read, out: &mut dyn Write, mut len: u64) -> Result<()> {
    let mut buf = vec![0u8; COPY_BUF.min(len.max(1) as usize)];
    while len > 0 {
        let want = (buf.len() as u64).min(len) as usize;
        src.read_exact(&mut buf[..want]).context(t!("архив повреждён", "the archive is damaged"))?;
        out.write_all(&buf[..want])?;
        len -= want as u64;
    }
    Ok(())
}

/// Уже сжатые файлы: фото, видео, архивы. Сжимать их ещё раз — только терять время.
fn incompressible(name: &str) -> bool {
    const EXT: &[&str] = &[
        "7z", "aac", "apk", "avif", "br", "bz2", "cab", "docx", "epub", "flac", "gif", "gz", "heic", "jar", "jpeg", "jpg", "jxl",
        "lz4", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "msix", "odt", "ogg", "opus", "png", "pptx", "rar", "tgz", "txz", "webm",
        "webp", "wma", "wmv", "woff2", "xlsx", "xz", "zip", "zst",
    ];
    let ext = name.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_lowercase());
    ext.is_some_and(|e| EXT.contains(&e.as_str()))
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
}

/// Ключ для сравнения путей внутри архива: Windows не различает регистр.
fn key(name: &str) -> String {
    name.to_lowercase()
}

/// Всё, что лежит в выбранных файлах и папках.
fn collect(sources: &[PathBuf], into: &str, archive: &Path, ctx: &Ctx) -> Result<Vec<Item>> {
    fn walk(src: PathBuf, name: String, own: &[PathBuf], out: &mut Vec<Item>, ctx: &Ctx) -> Result<()> {
        ctx.check()?;
        let cannot = || tf!("не удалось прочитать {}", "could not read {}", src.display());
        // Ссылки на папки не раскрываем: они могут вести по кругу или за пределы выбранного.
        let link = fs::symlink_metadata(&src).with_context(cannot)?.file_type().is_symlink();
        let meta = fs::metadata(&src);
        if link && !meta.as_ref().is_ok_and(|m| m.is_file()) {
            ctx.progress.log(tf!("Ссылка пропущена: {}", "Link skipped: {}", src.display()));
            return Ok(());
        }
        let meta = meta.with_context(cannot)?;
        if own.iter().any(|p| util::path_key(p) == util::path_key(&src)) {
            return Ok(());
        }
        let is_dir = meta.is_dir();
        if !is_dir {
            // Недоступный файл лучше заметить сейчас, а не после часа сжатия.
            File::open(&src).with_context(cannot)?;
        }
        out.push(Item {
            src: src.clone(),
            name: name.clone(),
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            mtime: meta.modified().ok(),
        });
        if is_dir {
            let mut inside: Vec<PathBuf> = fs::read_dir(&src)
                .with_context(cannot)?
                .map(|e| e.map(|e| e.path()))
                .collect::<io::Result<_>>()
                .with_context(cannot)?;
            inside.sort();
            for p in inside {
                let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                walk(p, format!("{name}/{n}"), own, out, ctx)?;
            }
        }
        Ok(())
    }
    let own = [archive.to_path_buf(), util::part_path(archive), undo_path(archive)];
    let into = entry_path(into);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in sources {
        let s = std::path::absolute(s)?;
        let Some(name) = s.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            bail!(tf!("диск целиком добавить нельзя: {}", "a whole drive cannot be added: {}", s.display()));
        };
        if own.iter().any(|p| util::path_key(p) == util::path_key(&s)) {
            bail!(t!("архив нельзя добавить в самого себя", "an archive cannot be added to itself"));
        }
        if !seen.insert(key(&name)) {
            bail!(tf!("выбраны два файла с именем «{name}»", "two files named “{name}” are selected"));
        }
        let name = if into.is_empty() { name } else { format!("{into}/{name}") };
        walk(s, name, &own, &mut out, ctx)?;
    }
    if out.is_empty() {
        bail!(t!("добавлять нечего", "there is nothing to add"));
    }
    Ok(out)
}

/// Получатель, которому данные не нужны: проверяет, что они читаются.
struct Nowhere;

impl StreamSink for Nowhere {
    fn begin(&mut self, _rel: &str) -> Result<()> {
        Ok(())
    }
    fn data(&mut self, _buf: &[u8]) -> Result<()> {
        Ok(())
    }
    fn end(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Новые файлы шифруются паролем архива — убедиться, что он верный: расшифровать самый маленький файл.
fn verify_password(job: &mut dyn Job, password: Option<&str>, ctx: &Ctx) -> Result<()> {
    let small = job.entries().into_iter().filter(|e| e.encrypted && !e.is_dir && e.size > 0).min_by_key(|e| e.size);
    let Some(small) = small else { return Ok(()) };
    if password.is_none_or(str::is_empty) {
        return Err(EzError::NeedPassword.into());
    }
    let sel = crate::Selection { paths: vec![small.path], base: String::new(), ..Default::default() };
    let quiet = Ctx { cancel: ctx.cancel.clone(), ..Default::default() };
    job.stream_selected(&sel, password, &quiet, &mut Nowhere).map_err(|e| match crate::error_kind(&e) {
        Some(EzError::Cancelled) => e,
        _ => EzError::WrongPassword.into(),
    })
}

/// Хватит ли места на вторую копию архива.
fn room_for_copy(archive: &Path, size: u64) -> std::result::Result<(), EzError> {
    let free = space::free_space(&space::existing_ancestor(archive));
    let need = size + util::margin(size);
    if free >= need { Ok(()) } else { Err(EzError::NoSpace { need, free }) }
}

// -------------------------------------------------------------------------------------- вход

/// Что делать с архивом: какие файлы добавить, какие старые убрать.
struct Work<'a> {
    archive: &'a Path,
    items: &'a [Item],
    /// Ключи путей, которые заменяются.
    drop: &'a HashSet<String>,
    opts: &'a AddOptions,
    /// Пароль для новых файлов.
    password: Option<&'a str>,
    /// Архива ещё нет.
    create: bool,
    ctx: &'a Ctx,
}

/// Добавить файлы и папки в архив; если его нет — создать (формат — по расширению).
pub fn add(archive: &Path, sources: &[PathBuf], opts: &AddOptions, ctx: &Ctx) -> Result<AddReport> {
    let archive = std::path::absolute(archive)?;
    let archive = archive.as_path();
    ctx.progress.set_stage(t!("Подготовка…", "Preparing…"));
    let create = !archive.exists();
    let password = opts.password.as_deref().filter(|p| !p.is_empty());
    let mut report = AddReport { created: create, ..Default::default() };
    let mut items = collect(sources, &opts.into, archive, ctx)?;
    let mut drop = HashSet::new();
    let kind;
    if create {
        kind = kind_by_name(archive).ok_or_else(|| {
            anyhow::anyhow!(t!(
                "создать можно архив zip, 7z, tar, tar.gz, tar.bz2, tar.xz или tar.zst",
                "you can create a zip, 7z, tar, tar.gz, tar.bz2, tar.xz or tar.zst archive"
            ))
        })?;
        if password.is_some() && !matches!(kind, Kind::Zip | Kind::SevenZ) {
            bail!(t!("пароль умеют только ZIP и 7z", "only ZIP and 7z support passwords"));
        }
        // Какой кодировкой записывать такой пароль в ZIP, программы не договорились, а 7-Zip его не примет.
        if kind == Kind::Zip && password.is_some_and(|p| !p.is_ascii()) {
            bail!(t!(
                "пароль ZIP — только латинские буквы, цифры и знаки, иначе его откроет не каждая программа. С другими буквами — 7z",
                "a ZIP password may only have Latin letters, digits and symbols, otherwise some programs cannot open it. Use 7z for other letters"
            ));
        }
        if let Some(dir) = archive.parent() {
            fs::create_dir_all(dir)?;
        }
    } else {
        let settings = Settings { dest: None, password: opts.password.clone(), encoding: opts.encoding.clone() };
        let mut job = crate::analyze(archive, &settings, ctx)?;
        if let Some(why) = &job.analysis().add_blocked {
            bail!("{why}");
        }
        kind = detect(archive)?;
        if password.is_some() && !matches!(kind, Kind::Zip | Kind::SevenZ) {
            bail!(t!("пароль умеют только ZIP и 7z", "only ZIP and 7z support passwords"));
        }
        ctx.progress.set_stage(t!("Проверка пароля…", "Checking the password…"));
        verify_password(job.as_mut(), password, ctx)?;
        report.size_before = fs::metadata(archive)?.len();
        settle(&mut items, &job.entries(), opts, &mut drop, &mut report)?;
    }
    report.files = items.iter().filter(|i| !i.is_dir).count() as u64;
    report.dirs = items.iter().filter(|i| i.is_dir).count() as u64;
    let depth = entry_path(&opts.into).split('/').filter(|p| !p.is_empty()).count();
    let mut top: Vec<String> = items.iter().filter_map(|i| i.name.split('/').nth(depth).map(str::to_string)).collect();
    top.dedup();
    report.top = top;
    if !items.is_empty() {
        ctx.progress.set_stage(t!("Добавление в архив…", "Adding to the archive…"));
        ctx.progress.reset(items.iter().map(|i| i.size).sum());
        let work = Work { archive, items: &items, drop: &drop, opts, password, create, ctx };
        let done = match kind {
            Kind::Zip => zip::add(&work),
            Kind::SevenZ => sevenz::add(&work),
            Kind::Tar => tar::add(&work, None),
            Kind::Compressed(codec) => tar::add(&work, Some(codec)),
            Kind::Rar => unreachable!(),
        };
        done.map_err(|e| if ctx.cancelled() { EzError::Cancelled.into() } else { explain(e) })?;
    }
    report.size_after = fs::metadata(archive)?.len();
    Ok(report)
}

/// «На диске кончилось место» — своими словами: архив при этом цел.
fn explain(e: anyhow::Error) -> anyhow::Error {
    const FULL: [i32; 2] = [39, 112];
    let full = e.chain().filter_map(|c| c.downcast_ref::<io::Error>()).any(|io| io.raw_os_error().is_some_and(|c| FULL.contains(&c)));
    if full || e.chain().any(|c| c.to_string().contains("os error 112")) {
        e.context(t!("на диске кончилось место — архив остался прежним", "the disk is full: the archive was not changed"))
    } else {
        e
    }
}

/// Сверить новое с тем, что в архиве уже есть.
fn settle(
    items: &mut Vec<Item>,
    old: &[crate::Entry],
    opts: &AddOptions,
    drop: &mut HashSet<String>,
    report: &mut AddReport,
) -> Result<()> {
    // Папки бывают и без своей записи — их видно по путям файлов.
    let mut have: HashMap<String, bool> = HashMap::new();
    for e in old {
        let k = key(&e.path);
        for (i, _) in k.match_indices('/') {
            have.insert(k[..i].to_string(), true);
        }
        let dir = have.get(&k).copied().unwrap_or(false) || e.is_dir;
        have.insert(k, dir);
    }
    let into = key(&entry_path(&opts.into));
    let ends = into.match_indices('/').map(|(i, _)| i).chain([into.len()]);
    if let Some(file) = ends.map(|i| &into[..i]).find(|p| have.get(*p) == Some(&false)) {
        bail!(tf!("«{file}» в архиве — файл, а не папка", "“{file}” in the archive is a file, not a folder"));
    }
    let mut clash = Vec::new();
    for i in items.iter() {
        match have.get(&key(&i.name)) {
            Some(dir) if *dir != i.is_dir => bail!(tf!(
                "«{}» есть и в архиве, и среди добавляемого, но в одном месте это файл, а в другом — папка",
                "“{}” is both in the archive and among the new files, but one is a file and the other is a folder",
                i.name
            )),
            Some(false) => clash.push(i.name.clone()),
            _ => {}
        }
    }
    if !clash.is_empty() {
        match opts.existing {
            Existing::Ask => return Err(EzError::Exists(clash).into()),
            Existing::Replace => {
                report.replaced = clash.len() as u64;
                drop.extend(clash.iter().map(|n| key(n)));
            }
            Existing::Skip => {
                report.skipped = clash.len() as u64;
                let skip: HashSet<&String> = clash.iter().collect();
                items.retain(|i| !skip.contains(&i.name));
            }
        }
    }
    items.retain(|i| !(i.is_dir && have.contains_key(&key(&i.name))));
    Ok(())
}

/// Перечитать готовый архив, пока ещё можно всё отменить: новое должно быть на месте.
fn check_result(job: &dyn Job, items: &[Item]) -> Result<()> {
    let have: HashSet<String> = job.entries().into_iter().map(|e| key(&e.path)).collect();
    match items.iter().find(|i| !have.contains(&key(&i.name))) {
        Some(i) => bail!(tf!("«{}» не записался в архив", "“{}” was not written to the archive", i.name)),
        None => Ok(()),
    }
}
