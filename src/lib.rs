//! EasyZip — распаковка архивов «на месте».
//!
//! Архив освобождает место по мере распаковки, поэтому не нужно места под архив
//! и под распакованные файлы одновременно. Поддерживаются ZIP, 7z, RAR (4 и 5,
//! многотомные), TAR и сжатые потоки (gz, bz2, xz, zst, в том числе tar.*).
//!
//! Три режима:
//! * **На месте** — место освобождается после каждого готового файла (или блока 7z).
//!   Прерванную распаковку можно продолжить: состояние хранится в `<архив>.easyzip`.
//! * **Потоково** — место освобождается непрерывно, прямо во время чтения
//!   (разреженные файлы NTFS). Нужен там, где файлы нельзя извлекать по отдельности
//!   (tar.gz, «сплошной» RAR). Прерывание означает потерю непрочитанной части.
//! * **Обычная** — архив остаётся целым до конца, как в 7-Zip.

#[macro_use]
pub mod lang;

pub mod journal;
mod pace;
pub mod punch;
pub mod space;
pub mod state;
pub mod util;
pub mod view;
mod workers;

pub mod add;

mod fmt_7z;
mod fmt_rar;
mod fmt_tar;
mod fmt_zip;

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, bail};

pub use util::human;

/// Способ распаковки.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    InPlace,
    Streaming,
    Normal,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::InPlace, Mode::Streaming, Mode::Normal];

    pub fn title(self) -> &'static str {
        match self {
            Mode::InPlace => t!("На месте", "In place"),
            Mode::Streaming => t!("Потоково", "Streaming"),
            Mode::Normal => t!("Обычная распаковка", "Normal"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Mode::InPlace => {
                t!(
                    "Нужно мало места: исходный архив уменьшается после каждого готового файла и в конце \
                 удаляется. Можно остановить и продолжить позже.",
                    "Needs little space: the source archive shrinks after each finished file and is deleted at \
                 the end. You can stop and continue later."
                )
            }
            Mode::Streaming => {
                t!(
                    "Место освобождается прямо во время чтения, исходный архив в конце удаляется. Если \
                 распаковку прервать (или отключится питание), непрочитанная часть архива пропадёт.",
                    "Space is freed while reading, and the source archive is deleted at the end. If unpacking is \
                 interrupted (or the power fails), the unread part of the archive is lost."
                )
            }
            Mode::Normal => t!(
                "Как в 7-Zip: исходный архив остаётся. Нужно место под всё распакованное.",
                "As in 7-Zip: the source archive is kept. Needs space for everything unpacked."
            ),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Mode::InPlace => "inplace",
            Mode::Streaming => "stream",
            Mode::Normal => "normal",
        }
    }
}

/// Один из способов распаковки для конкретного архива: сколько места нужно и можно ли его выбрать.
#[derive(Clone, Debug)]
pub struct ModeOption {
    pub mode: Mode,
    /// Сколько свободного места нужно на диске назначения (с запасом).
    pub need: u64,
    pub fits: bool,
    pub resumable: bool,
    /// Почему способ недоступен для этого архива (`None` — доступен).
    pub unavailable: Option<String>,
}

impl ModeOption {
    pub fn usable(&self) -> bool {
        self.unavailable.is_none() && self.fits
    }
}

/// Результат анализа архива: всё, что нужно показать пользователю до начала распаковки.
#[derive(Clone, Debug, Default)]
pub struct Analysis {
    /// Первый том (или сам архив).
    pub archive: PathBuf,
    /// Все файлы архива (тома), которые будут израсходованы.
    pub parts: Vec<PathBuf>,
    /// Человекочитаемое описание формата.
    pub format: String,
    pub dest: PathBuf,
    /// Корневая папка архива совпадает с папкой назначения и будет пропущена.
    pub strip_root: bool,
    /// Оставшиеся файлы, папки и их размеры.
    pub files: u64,
    pub dirs: u64,
    pub packed: u64,
    pub unpacked: u64,
    /// Текущий размер всех томов на диске.
    pub parts_size: u64,
    pub encrypted: bool,
    /// Файлы сжаты вместе: чтобы прочитать один, надо распаковать всё, что перед ним.
    pub solid: bool,
    /// Продолжение прерванной распаковки: (готово, всего) записей.
    pub resumed: Option<(u64, u64)>,
    /// Свободно на диске назначения.
    pub free: u64,
    pub same_volume: bool,
    pub options: Vec<ModeOption>,
    pub recommended: Option<Mode>,
    /// Файлы, которые уже есть в папке назначения (непустые).
    pub conflicts: Vec<PathBuf>,
    /// Пустые файлы-остатки прошлой неудачной распаковки (будут заменены).
    pub leftovers: u64,
    pub biggest: Option<(String, u64)>,
    pub notes: Vec<String>,
    /// Блокирующие проблемы (неподдерживаемые записи и т.п.).
    pub problems: Vec<String>,
    /// Почему в архив нельзя добавлять файлы (`None` — можно).
    pub add_blocked: Option<String>,
}

impl Analysis {
    pub fn option(&self, mode: Mode) -> Option<&ModeOption> {
        self.options.iter().find(|o| o.mode == mode)
    }

    /// Способ по умолчанию: обычная распаковка, если на неё хватает места, — исходный архив тогда
    /// остаётся. Удаляющие архив способы — только когда иначе не помещается (или когда продолжается
    /// прерванная распаковка на месте). `None` — не помещается ни один способ.
    pub fn preferred(&self) -> Option<Mode> {
        let normal_ok = self.option(Mode::Normal).is_some_and(ModeOption::usable);
        if self.problems.is_empty() && self.resumed.is_none() && normal_ok { Some(Mode::Normal) } else { self.recommended }
    }
}

/// Ошибки, на которые интерфейс реагирует особым образом.
#[derive(Debug)]
pub enum EzError {
    Cancelled,
    NeedPassword,
    WrongPassword,
    /// Такие файлы в архиве уже есть (при добавлении).
    Exists(Vec<String>),
    NoSpace {
        need: u64,
        free: u64,
    },
}

impl fmt::Display for EzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EzError::Exists(names) => {
                return f.write_str(&tf!("в архиве уже есть: {}", "already in the archive: {}", names.join(", ")));
            }
            EzError::NoSpace { need, free } => {
                let (need, free) = (human(*need), human(*free));
                return f.write_str(&tf!(
                    "не хватает места на диске: нужно ~{need}, свободно {free}",
                    "not enough disk space: ~{need} needed, {free} free"
                ));
            }
            EzError::Cancelled => t!("остановлено", "stopped"),
            EzError::NeedPassword => {
                t!("архив защищён паролем — введите пароль", "the archive is password-protected: enter the password")
            }
            EzError::WrongPassword => t!("неверный пароль", "wrong password"),
        })
    }
}

impl std::error::Error for EzError {}

pub fn error_kind(e: &anyhow::Error) -> Option<&EzError> {
    e.chain().find_map(|c| c.downcast_ref::<EzError>())
}

/// Прогресс, общий для потока распаковки и интерфейса.
#[derive(Default)]
pub struct Progress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub freed: AtomicU64,
    stage: Mutex<String>,
    current: Mutex<String>,
    log: Mutex<Vec<String>>,
    /// Скользящая скорость и с какого момента она отсчитывает время.
    pace: Mutex<(Option<Instant>, pace::Pace)>,
}

impl Progress {
    pub fn reset(&self, total: u64) {
        *self.pace.lock().unwrap() = Default::default();
        self.total.store(total, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.freed.store(0, Ordering::Relaxed);
    }
    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }
    pub fn set_done(&self, n: u64) {
        self.done.store(n, Ordering::Relaxed);
    }
    pub fn add_freed(&self, n: u64) {
        self.freed.fetch_add(n, Ordering::Relaxed);
    }
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
    /// Скорость (байт в секунду) и сколько секунд осталось — по скользящей средней. Замер делает сам
    /// вызов, так что показывающий ход работы должен звать его регулярно.
    pub fn pace(&self) -> (Option<u64>, Option<u64>) {
        let mut p = self.pace.lock().unwrap();
        let now = p.0.get_or_insert_with(Instant::now).elapsed().as_secs_f64();
        p.1.feed(now, self.done(), self.total());
        (p.1.speed(), p.1.left())
    }
    pub fn freed(&self) -> u64 {
        self.freed.load(Ordering::Relaxed)
    }
    pub fn set_stage(&self, s: impl Into<String>) {
        *self.stage.lock().unwrap() = s.into();
    }
    pub fn stage(&self) -> String {
        self.stage.lock().unwrap().clone()
    }
    pub fn set_current(&self, s: impl Into<String>) {
        *self.current.lock().unwrap() = s.into();
    }
    pub fn current(&self) -> String {
        self.current.lock().unwrap().clone()
    }
    pub fn log(&self, s: impl Into<String>) {
        self.log.lock().unwrap().push(s.into());
    }
    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

/// Контекст выполнения: отмена и прогресс.
#[derive(Clone, Default)]
pub struct Ctx {
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<Progress>,
    /// Соседний поток наткнулся на ошибку — продолжать незачем.
    stop: Arc<AtomicBool>,
    /// Архив и папка на одном медленном диске: сколько байт читать, прежде чем писать (0 — неважно).
    portion: Arc<AtomicUsize>,
}

impl Ctx {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed)
    }
    /// То же задание, разделённое на потоки: остановить их можно, не отменяя всё.
    pub(crate) fn child(&self) -> Self {
        Self { stop: Default::default(), ..self.clone() }
    }
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    /// Архив `from` распаковывается в `to`. Если это один жёсткий диск, читать и писать лучше по
    /// очереди большими порциями: иначе время уходит на метания головки между ними.
    pub(crate) fn plan_disk(&self, from: &Path, to: &Path) {
        let one = space::same_volume(from, to) && space::is_local(to) && !space::random_access_is_cheap(to);
        self.portion.store(if one { util::PORTION } else { 0 }, Ordering::Relaxed);
    }
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            return Err(EzError::Cancelled.into());
        }
        Ok(())
    }
}

/// Настройки анализа.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// Папка назначения (по умолчанию — рядом с архивом).
    pub dest: Option<PathBuf>,
    pub password: Option<String>,
    /// Кодировка имён ZIP без флага UTF-8, например `cp866`.
    pub encoding: Option<String>,
}

/// Параметры запуска.
#[derive(Clone, Debug)]
pub struct RunOptions {
    pub mode: Mode,
    pub password: Option<String>,
    /// Заменять непустые файлы, которые уже есть в папке назначения.
    pub overwrite: bool,
    /// Для обычной распаковки: оставить архив после распаковки.
    pub keep_archive: bool,
}

/// Запись архива — для просмотра содержимого.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Путь внутри архива через «/», без «/» в начале и в конце.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Сжатый размер, если формат его сообщает.
    pub packed: Option<u64>,
    pub mtime: Option<std::time::SystemTime>,
    pub encrypted: bool,
}

/// Путь записи архива в едином виде: `a\b/` → `a/b`.
pub fn entry_path(name: &str) -> String {
    name.replace('\\', "/").split('/').filter(|p| !p.is_empty() && *p != ".").collect::<Vec<_>>().join("/")
}

/// Что извлечь из архива без его расходования.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    /// Выбранные пути внутри архива (файлы или папки целиком). Пусто — всё.
    pub paths: Vec<String>,
    /// Папка внутри архива, относительно которой строятся пути на диске (как в 7-Zip:
    /// выделенное в подпапке извлекается без её родителей).
    pub base: String,
    /// Что из выбранного не трогать (пути относительно папки назначения).
    pub skip: std::collections::HashSet<String>,
}

impl Selection {
    /// Куда положить запись (путь относительно папки назначения) или `None`, если она не выбрана.
    pub fn target(&self, name: &str) -> Option<String> {
        let n = entry_path(name);
        let hit = self.paths.is_empty() || self.paths.iter().any(|p| n == *p || n.starts_with(&format!("{p}/")));
        if !hit {
            return None;
        }
        let rel = if self.base.is_empty() { n } else { n.strip_prefix(&format!("{}/", self.base))?.to_string() };
        (!rel.is_empty() && !self.skip.contains(&rel)).then_some(rel)
    }

    /// Полный путь на диске для записи `name`.
    pub fn dest_path(&self, name: &str, dest: &Path) -> Option<PathBuf> {
        let rel = self.target(name)?;
        let parts = util::safe_parts(&rel);
        if parts.is_empty() {
            return None;
        }
        let mut p = dest.to_path_buf();
        p.extend(parts);
        Some(p)
    }
}

/// Файл (или папка) для потоковой передачи — например, Проводнику при перетаскивании.
#[derive(Clone, Debug)]
pub struct StreamItem {
    /// Путь относительно базы выбора, через «/» (как в архиве).
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: Option<std::time::SystemTime>,
}

/// Получатель данных потоковой распаковки: файлы идут по очереди, в порядке `stream_plan`.
pub trait StreamSink {
    fn begin(&mut self, rel: &str) -> Result<()>;
    fn data(&mut self, buf: &[u8]) -> Result<()>;
    fn end(&mut self) -> Result<()>;
}

/// Передать содержимое `src` получателю.
pub(crate) fn pump(src: &mut dyn Read, sink: &mut dyn StreamSink, ctx: &Ctx) -> Result<()> {
    let mut buf = vec![0u8; 256 << 10];
    loop {
        ctx.check()?;
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        sink.data(&buf[..n])?;
        ctx.progress.add(n as u64);
    }
}

/// Подготовленная распаковка конкретного архива.
pub trait Job: Send {
    /// Что и в каком порядке отдаст [`Job::stream_selected`].
    fn stream_plan(&self, sel: &Selection) -> Vec<StreamItem>;
    /// Отдать выбранные файлы получателю по одному, не записывая их на диск и не трогая архив.
    fn stream_selected(&mut self, sel: &Selection, password: Option<&str>, ctx: &Ctx, sink: &mut dyn StreamSink) -> Result<()>;
    fn analysis(&self) -> &Analysis;
    fn run(&mut self, opts: &RunOptions, ctx: &Ctx) -> Result<()>;
    /// Содержимое архива (то, что ещё в нём осталось).
    fn entries(&self) -> Vec<Entry>;
    /// Извлекает выбранное в `dest`, не трогая архив. Возвращает пути записанных файлов.
    fn extract_selected(&mut self, sel: &Selection, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Zip,
    Rar,
    SevenZ,
    Tar,
    Compressed(Codec),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::Gzip => "gzip",
            Codec::Bzip2 => "bzip2",
            Codec::Xz => "xz",
            Codec::Zstd => "zstd",
        }
    }
}

pub(crate) const RAR_SIG: &[u8] = b"Rar!\x1a\x07";
pub(crate) const SEVENZ_SIG: &[u8] = b"7z\xbc\xaf\x27\x1c";

fn detect(path: &Path) -> Result<Kind> {
    let mut head = Vec::with_capacity(4096);
    File::open(path)?.take(4096).read_to_end(&mut head)?;
    let starts = |sig: &[u8]| head.starts_with(sig);
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") || starts(b"PK\x07\x08") {
        return Ok(Kind::Zip);
    }
    if starts(RAR_SIG) {
        return Ok(Kind::Rar);
    }
    if starts(SEVENZ_SIG) {
        return Ok(Kind::SevenZ);
    }
    if starts(b"\x1f\x8b") {
        return Ok(Kind::Compressed(Codec::Gzip));
    }
    if starts(b"BZh") {
        return Ok(Kind::Compressed(Codec::Bzip2));
    }
    if starts(b"\xfd7zXZ\x00") {
        return Ok(Kind::Compressed(Codec::Xz));
    }
    if starts(b"\x28\xb5\x2f\xfd") {
        return Ok(Kind::Compressed(Codec::Zstd));
    }
    if head.len() >= 512 && fmt_tar::looks_like_tar(&head[..512]) {
        return Ok(Kind::Tar);
    }
    // Самораспаковывающиеся архивы и прочее: ищем признаки внутри.
    if fmt_rar::find_signature(path)?.is_some() {
        return Ok(Kind::Rar);
    }
    if zip::ZipArchive::new(std::io::BufReader::new(File::open(path)?)).is_ok() {
        return Ok(Kind::Zip);
    }
    bail!(t!(
        "неизвестный формат архива (поддерживаются ZIP, RAR, 7z, TAR, gz, bz2, xz, zst)",
        "unknown archive format (supported: ZIP, RAR, 7z, TAR, gz, bz2, xz, zst)"
    ))
}

/// Анализирует архив: формат, состав, сколько места нужно для каждого способа распаковки.
/// Для сжатых потоков (tar.gz и т.п.) проверяет весь поток целиком, это может занять время.
pub fn analyze(path: &Path, settings: &Settings, ctx: &Ctx) -> Result<Box<dyn Job>> {
    let path = std::path::absolute(path)?;
    if !path.is_file() {
        bail!(tf!("файл не найден: {}", "file not found: {}", path.display()));
    }
    ctx.progress.set_stage(t!("Чтение архива…", "Reading the archive…"));
    add::recover(&path)?;
    // Если распаковка уже начата, начало архива могло измениться — определяем формат
    // по файлу состояния.
    if let Ok(Some(st)) = state::read(&state::state_path(&path)) {
        let kind = match st.magic.as_str() {
            "EASYZIP-STATE 1" => Some(Kind::Zip),
            "EASYZIP-7Z 1" => Some(Kind::SevenZ),
            "EASYZIP-TAR 1" => Some(Kind::Tar),
            "EASYZIP-RAR 1" => Some(Kind::Rar),
            "EASYZIP-STREAM 1" => Some(Kind::Compressed(Codec::Gzip)),
            _ => None,
        };
        match kind {
            Some(Kind::Zip) => return fmt_zip::analyze(&path, settings, ctx),
            Some(Kind::SevenZ) => return fmt_7z::analyze(&path, settings, ctx),
            Some(Kind::Tar) => return fmt_tar::analyze_tar(&path, settings, ctx),
            Some(Kind::Rar) => return fmt_rar::analyze(&path, settings, ctx),
            Some(Kind::Compressed(c)) => return fmt_tar::analyze_stream(&path, c, settings, ctx),
            None => {}
        }
    }
    match detect(&path)? {
        Kind::Zip => fmt_zip::analyze(&path, settings, ctx),
        Kind::Rar => fmt_rar::analyze(&path, settings, ctx),
        Kind::SevenZ => fmt_7z::analyze(&path, settings, ctx),
        Kind::Tar => fmt_tar::analyze_tar(&path, settings, ctx),
        Kind::Compressed(codec) => fmt_tar::analyze_stream(&path, codec, settings, ctx),
    }
}

/// Варианты распаковки, посчитанные форматом.
pub(crate) struct Plan {
    /// `None` — способ не применим к формату; `Some(Err(причина))` — недоступен;
    /// `Some(Ok(пик))` — доступен, пик дополнительного места при распаковке на тот же диск.
    pub inplace: Option<std::result::Result<u64, String>>,
    pub streaming: Option<std::result::Result<u64, String>>,
    /// Сколько будет записано всего (с учётом кластеров).
    pub total: u64,
    /// Размер файла состояния, который появится рядом с архивом.
    pub state_size: u64,
    /// Почему обычная распаковка недоступна (например, уже начата распаковка на месте).
    pub normal_unavailable: Option<String>,
}

/// Общая часть анализа: свободное место, нужное место для каждого способа, рекомендация.
pub(crate) fn finish_analysis(a: &mut Analysis, plan: Plan) {
    let anchor = space::existing_ancestor(&a.dest);
    a.free = space::free_space(&anchor);
    a.same_volume = a.parts.first().is_some_and(|p| space::same_volume(p, &anchor));
    let margin = util::margin(plan.total);
    let partial_need = |peak: u64| {
        if a.same_volume { peak + margin + plan.state_size } else { plan.total + margin }
    };
    let mut options = Vec::new();
    for (mode, avail, resumable) in [(Mode::InPlace, &plan.inplace, true), (Mode::Streaming, &plan.streaming, false)] {
        match avail {
            None => {}
            Some(Ok(peak)) => {
                let need = partial_need(*peak);
                options.push(ModeOption { mode, need, fits: a.free >= need, resumable, unavailable: None });
            }
            Some(Err(why)) => options.push(ModeOption { mode, need: 0, fits: false, resumable, unavailable: Some(why.clone()) }),
        }
    }
    let normal_need = plan.total + margin;
    options.push(ModeOption {
        mode: Mode::Normal,
        need: normal_need,
        fits: a.free >= normal_need,
        resumable: false,
        unavailable: plan.normal_unavailable.clone(),
    });
    options.sort_by_key(|o| Mode::ALL.iter().position(|m| *m == o.mode));
    a.recommended =
        [Mode::InPlace, Mode::Normal, Mode::Streaming].into_iter().find(|m| options.iter().any(|o| o.mode == *m && o.usable()));
    a.options = options;
    if !a.problems.is_empty() {
        a.recommended = None;
    }
}

/// Почему нельзя добавлять в архив, распаковка которого на месте уже начата.
pub(crate) fn half_unpacked(resumed: bool) -> Option<String> {
    let why = t!("распаковка на месте уже начата", "in-place unpacking was already started");
    resumed.then(|| why.into())
}

/// Удаляет израсходованные тома архива и файл состояния после успешной распаковки.
pub(crate) fn remove_archive(parts: &[PathBuf], state_path: Option<&Path>, ctx: &Ctx) {
    for p in parts {
        if let Err(e) = std::fs::remove_file(p) {
            ctx.progress.log(tf!("Не удалось удалить {}: {e}", "Could not delete {}: {e}", p.display()));
        }
    }
    if let Some(s) = state_path {
        let _ = std::fs::remove_file(s);
    }
}
