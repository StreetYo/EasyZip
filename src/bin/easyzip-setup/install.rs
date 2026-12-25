//! Установка, обновление и удаление EasyZip для текущего пользователя (без прав администратора).
//!
//! Что ставится:
//! - папка программы (по умолчанию %LOCALAPPDATA%\Programs\EasyZip): easyzip.exe,
//!   easyzip-cli.exe и uninstall.exe;
//! - запись в «Установленных приложениях» (HKCU\…\Uninstall\EasyZip);
//! - типы файлов архивов: EasyZip появляется в «Открыть с помощью» и в «Приложениях по
//!   умолчанию», а по желанию становится программой по умолчанию там, где Windows это
//!   позволяет (для типов, где пользователь сам выбрал программу, Windows требует
//!   подтверждения в параметрах);
//! - по желанию: ярлыки в меню «Пуск» и на рабочем столе, папка программы в PATH.
//!
//! Что выбрано при установке, запоминается в HKCU\Software\EasyZip\Setup: обновление
//! новой версией сохраняет папку и параметры, удаление убирает ровно то, что ставилось.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub use easyzip::util::compare_versions;

use crate::payload::Payload;
use crate::sys::{self, Key};

pub const APP: &str = "EasyZip";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAIN_EXE: &str = "easyzip.exe";
pub const UNINSTALL_EXE: &str = "uninstall.exe";

const SETUP_KEY: &str = r"Software\EasyZip\Setup";
const PREVIOUS_KEY: &str = r"Software\EasyZip\Setup\PreviousDefaults";
const APP_KEY: &str = r"Software\EasyZip";
const CAPS_KEY: &str = r"Software\EasyZip\Capabilities";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\EasyZip";
const REGISTERED_APPS: &str = r"Software\RegisteredApplications";
const APP_PATHS: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\easyzip.exe";
const CLASSES: &str = r"Software\Classes";
const APPLICATION: &str = r"Software\Classes\Applications\easyzip.exe";
const FILE_EXTS: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts";
const ENVIRONMENT: &str = "Environment";

/// Типы архивов, которые открывает EasyZip: расширение и подпись типа.
pub const TYPES: &[(&str, &str)] = &[
    ("zip", "ZIP"),
    ("7z", "7z"),
    ("rar", "RAR"),
    ("tar", "TAR"),
    ("gz", "GZ"),
    ("tgz", "TAR.GZ"),
    ("bz2", "BZ2"),
    ("tbz", "TAR.BZ2"),
    ("tbz2", "TAR.BZ2"),
    ("xz", "XZ"),
    ("txz", "TAR.XZ"),
    ("zst", "ZST"),
    ("tzst", "TAR.ZST"),
];

/// Версия этой программы установки (в отладочной сборке её можно подменить для проверок).
pub fn version() -> String {
    if cfg!(debug_assertions) {
        if let Ok(v) = std::env::var("EASYZIP_SETUP_TEST_VERSION") {
            return v;
        }
    }
    VERSION.to_string()
}

fn progid(ext: &str) -> String {
    format!("EasyZip.{ext}")
}

/// Что поставить вместе с программой.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub start_menu: bool,
    pub desktop: bool,
    /// Сделать EasyZip программой по умолчанию для архивов.
    pub default_apps: bool,
    /// Добавить папку программы в PATH (команды easyzip и easyzip-cli в терминале).
    pub add_path: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { start_menu: true, desktop: true, default_apps: true, add_path: true }
    }
}

/// Установленная копия.
#[derive(Clone, Debug)]
pub struct Installed {
    pub dir: PathBuf,
    pub version: String,
    /// Текущее состояние: ярлык удалён пользователем — значит, его и не будет.
    pub opts: Options,
    files: Vec<String>,
    shortcuts: Vec<PathBuf>,
}

/// Найти установленную копию.
pub fn installed() -> Option<Installed> {
    let setup = Key::open(SETUP_KEY);
    let uninstall = Key::open(UNINSTALL_KEY);
    let dir = setup
        .as_ref()
        .and_then(|k| k.get_str("Dir"))
        .or_else(|| uninstall.as_ref().and_then(|k| k.get_str("InstallLocation")))
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)?;
    let version = setup
        .as_ref()
        .and_then(|k| k.get_str("Version"))
        .or_else(|| uninstall.as_ref().and_then(|k| k.get_str("DisplayVersion")))
        .unwrap_or_else(|| "?".into());
    let files = setup.as_ref().map(|k| k.get_multi("Files")).unwrap_or_default();
    let shortcuts: Vec<PathBuf> =
        setup.as_ref().map(|k| k.get_multi("Shortcuts")).unwrap_or_default().into_iter().map(PathBuf::from).collect();
    let has =
        |dir: Option<PathBuf>| dir.map(|d| d.join(format!("{APP}.lnk"))).is_some_and(|lnk| lnk.exists() && shortcuts.contains(&lnk));
    let opts = Options {
        start_menu: has(sys::start_menu_dir()),
        desktop: has(sys::desktop_dir()),
        default_apps: setup.as_ref().and_then(|k| k.get_dword("DefaultApps")).unwrap_or(0) != 0,
        add_path: path_contains(&dir),
    };
    Some(Installed { dir, version, opts, files, shortcuts })
}

/// Папка установки по умолчанию.
pub fn default_dir() -> PathBuf {
    sys::user_programs_dir().unwrap_or_else(|| PathBuf::from(r"C:\Programs")).join(APP)
}

/// Ход работы для окна (общий с фоновым потоком).
#[derive(Default)]
pub struct Progress {
    pub stage: Mutex<String>,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    fn stage(&self, s: &str) {
        *self.stage.lock().unwrap() = s.to_string();
    }

    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 { 0.0 } else { (self.done.load(Ordering::Relaxed) as f64 / total as f64) as f32 }
    }
}

/// Итог установки.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub dir: PathBuf,
    pub version: String,
    /// Обновлена ли более старая (или переустановлена та же) версия.
    pub previous: Option<String>,
    /// Типы, для которых Windows требует подтвердить выбор программы в параметрах.
    pub needs_confirm: Vec<String>,
    /// Предупреждения: что-то второстепенное не получилось.
    pub warnings: Vec<String>,
}

/// Файлы программы, которые сейчас запущены (их нельзя заменить или удалить).
pub fn busy_files(dir: &Path, names: &[String]) -> Vec<PathBuf> {
    let me = std::env::current_exe().ok();
    names
        .iter()
        .map(|n| dir.join(n))
        .filter(|p| p.exists() && me.as_ref().is_none_or(|m| !same_file(m, p)) && sys::in_use(p))
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    norm(a) == norm(b)
}

/// Имена всех файлов, которые ставит установщик.
pub fn file_names(payload: &Payload) -> Vec<String> {
    let mut v: Vec<String> = payload.entries.iter().map(|e| e.name.clone()).collect();
    v.push(UNINSTALL_EXE.into());
    v
}

/// Проверить выбранную папку установки.
pub fn check_dir(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() || dir.parent().is_none() {
        return Err(t!(
            "укажите полный путь к папке, например C:\\Programs\\EasyZip",
            "enter the full folder path, for example C:\\Programs\\EasyZip"
        )
        .into());
    }
    let s = dir.to_string_lossy().to_lowercase();
    if let Ok(win) = std::env::var("WINDIR") {
        if s.starts_with(&win.to_lowercase()) {
            return Err(t!("в папку Windows ставить нельзя", "cannot install into the Windows folder").into());
        }
    }
    if dir.is_file() {
        return Err(t!("по этому пути лежит файл, а не папка", "this path is a file, not a folder").into());
    }
    Ok(())
}

/// Поставить или обновить программу (что вышло — в журнал).
pub fn install(payload: &Payload, dir: &Path, opts: &Options, progress: &Progress) -> Result<Report, String> {
    let before = installed().map(|p| p.version);
    easyzip::journal::info(tf!(
        "{} EasyZip {} в {} (ярлык в «Пуске»: {}, на рабочем столе: {}, по умолчанию для архивов: {}, PATH: {})",
        "{} EasyZip {} in {} (Start menu shortcut: {}, desktop shortcut: {}, default for archives: {}, PATH: {})",
        match &before {
            Some(v) if compare_versions(v, &version()).is_lt() => tf!("Обновление {v} →", "Updating {v} →"),
            Some(v) if compare_versions(v, &version()).is_eq() => t!("Переустановка", "Reinstalling").to_string(),
            Some(v) => tf!("Замена {v} на", "Replacing {v} with"),
            None => t!("Установка", "Installing").to_string(),
        },
        version(),
        dir.display(),
        yes_no(opts.start_menu),
        yes_no(opts.desktop),
        yes_no(opts.default_apps),
        yes_no(opts.add_path)
    ));
    let r = install_inner(payload, dir, opts, progress);
    match &r {
        Ok(rep) => {
            let mut msg = t!("Установка закончена", "Installation finished").to_string();
            if !rep.needs_confirm.is_empty() {
                msg += &tf!(
                    "; выбрать EasyZip вручную в параметрах Windows нужно для: {}",
                    "; EasyZip must be chosen manually in Windows Settings for: {}",
                    rep.needs_confirm.join(", ")
                );
            }
            for w in &rep.warnings {
                msg += &tf!("\nНе получилось: {w}", "\nFailed: {w}");
            }
            easyzip::journal::info(msg);
        }
        Err(e) => easyzip::journal::error(tf!("Установка не удалась: {e}", "Installation failed: {e}")),
    }
    r
}

fn yes_no(b: bool) -> &'static str {
    if b { t!("да", "yes") } else { t!("нет", "no") }
}

fn install_inner(payload: &Payload, dir: &Path, opts: &Options, progress: &Progress) -> Result<Report, String> {
    let previous = installed();
    let mut report = Report {
        dir: dir.to_path_buf(),
        version: version(),
        previous: previous.as_ref().map(|p| p.version.clone()),
        ..Default::default()
    };
    check_dir(dir)?;
    let names = file_names(payload);
    let busy = busy_files(dir, &names);
    if !busy.is_empty() {
        return Err(tf!("{APP} сейчас запущен — закройте его и повторите", "{APP} is running: close it and try again"));
    }

    // 1. Файлы: каждый пишется рядом во временный файл и затем заменяет старый.
    progress.stage(t!("Копирование файлов…", "Copying files…"));
    progress.total.store(payload.total() + payload.stub_len, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    std::fs::create_dir_all(dir)
        .map_err(|e| tf!("не удалось создать папку {}: {e}", "could not create folder {}: {e}", dir.display()))?;
    let put = |name: &str, write: &dyn Fn(&Path) -> std::io::Result<()>| -> Result<(), String> {
        let dest = dir.join(name);
        let tmp = dir.join(format!("{name}.ezsetup-new"));
        let res = write(&tmp).and_then(|_| std::fs::rename(&tmp, &dest));
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(tf!("не удалось записать {}: {e}", "could not write {}: {e}", dest.display()));
        }
        Ok(())
    };
    for entry in &payload.entries {
        put(&entry.name, &|tmp| {
            payload.extract(entry, tmp, |n| {
                progress.done.fetch_add(n, Ordering::Relaxed);
            })
        })?;
    }
    put(UNINSTALL_EXE, &|tmp| payload.write_stub(tmp))?;
    progress.done.fetch_add(payload.stub_len, Ordering::Relaxed);
    // Файлы прошлой версии, которых в новой нет.
    if let Some(prev) = &previous {
        if same_file(&prev.dir, dir) {
            for old in prev.files.iter().filter(|f| !names.contains(f)) {
                let _ = std::fs::remove_file(dir.join(old));
            }
        }
    }

    // 2. Реестр: «Установленные приложения», типы файлов, «Открыть с помощью».
    progress.stage(t!("Регистрация в Windows…", "Registering in Windows…"));
    let exe = dir.join(MAIN_EXE);
    let size_kb = (payload.total() + payload.stub_len) / 1024;
    register(dir, &exe, size_kb).map_err(|e| tf!("не удалось записать в реестр: {e}", "could not write to the registry: {e}"))?;
    if opts.default_apps {
        report.needs_confirm = set_defaults()
            .map_err(|e| tf!("не удалось назначить программу по умолчанию: {e}", "could not set the default program: {e}"))?;
    } else {
        restore_defaults();
    }
    sys::notify_associations();

    // 3. Ярлыки.
    progress.stage(t!("Ярлыки…", "Shortcuts…"));
    let mut shortcuts = Vec::new();
    for (wanted, place) in [(opts.start_menu, sys::start_menu_dir()), (opts.desktop, sys::desktop_dir())] {
        let Some(place) = place else { continue };
        let lnk = place.join(format!("{APP}.lnk"));
        if wanted {
            match sys::create_shortcut(&lnk, &exe, t!("Файловый менеджер и распаковка архивов", "File manager and archive unpacker"))
            {
                Ok(()) => shortcuts.push(lnk),
                Err(e) => report.warnings.push(e),
            }
        } else if previous.as_ref().is_some_and(|p| p.shortcuts.contains(&lnk)) {
            let _ = std::fs::remove_file(&lnk);
        }
    }

    // 4. PATH.
    let changed = if opts.add_path { path_add(dir) } else { path_remove(dir) };
    match changed {
        Ok(true) => sys::notify_environment(),
        Ok(false) => {}
        Err(e) => report.warnings.push(format!("PATH: {e}")),
    }

    // 5. Запомнить, что поставлено.
    let save = || -> std::io::Result<()> {
        let k = Key::create(SETUP_KEY)?;
        k.set_str("Dir", &dir.to_string_lossy())?;
        k.set_str("Version", &report.version)?;
        k.set_multi("Files", &names)?;
        k.set_multi("Shortcuts", &shortcuts.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())?;
        k.set_dword("DefaultApps", opts.default_apps as u32)?;
        Ok(())
    };
    save().map_err(|e| tf!("не удалось записать в реестр: {e}", "could not write to the registry: {e}"))?;
    // Если программа переехала в другую папку — старую копию убрать.
    if let Some(prev) = &previous {
        if !same_file(&prev.dir, dir) {
            remove_files(&prev.dir, &prev.files);
            if prev.opts.add_path {
                let _ = path_remove(&prev.dir);
            }
        }
    }
    progress.done.store(progress.total.load(Ordering::Relaxed), Ordering::Relaxed);
    Ok(report)
}

/// Удалить программу. Возвращает папку, если в ней остался работающий uninstall.exe
/// (его удалит отложенная команда после выхода). Журнал программы удаляется вместе с ней.
pub fn uninstall(progress: &Progress) -> Result<Option<PathBuf>, String> {
    easyzip::journal::info(tf!("Удаление EasyZip {}", "Uninstalling EasyZip {}", installed().map(|i| i.version).unwrap_or_default()));
    let r = uninstall_inner(progress);
    match &r {
        Ok(_) => {
            easyzip::journal::info(t!(
                "Удаление закончено, журнал удаляется вместе с программой",
                "Uninstall finished, the log is removed with the program"
            ));
            remove_journal();
        }
        Err(e) => easyzip::journal::error(tf!("Удаление не удалось: {e}", "Uninstall failed: {e}")),
    }
    r
}

/// Удалить файлы журнала и настройки окна, а затем папку журнала (и папку EasyZip над ней), если
/// они опустели.
fn remove_journal() {
    let Some(dir) = easyzip::journal::dir() else { return };
    easyzip::journal::close();
    if let Some(settings) = easyzip::journal::settings_path() {
        // Недокачанное или не поставленное обновление — рядом с настройками.
        if let Some(base) = settings.parent() {
            let _ = std::fs::remove_dir_all(base.join("update"));
        }
        let _ = std::fs::remove_file(settings);
    }
    for name in [easyzip::journal::FILE_NAME, easyzip::journal::OLD_FILE_NAME] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    if std::fs::remove_dir(&dir).is_ok() {
        if let Some(parent) = dir.parent().filter(|p| p.file_name().is_some_and(|n| n == APP)) {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn uninstall_inner(progress: &Progress) -> Result<Option<PathBuf>, String> {
    let info = installed().ok_or_else(|| tf!("{APP} не установлен", "{APP} is not installed"))?;
    let names = if info.files.is_empty() {
        vec![MAIN_EXE.to_string(), "easyzip-cli.exe".into(), UNINSTALL_EXE.into()]
    } else {
        info.files.clone()
    };
    if !busy_files(&info.dir, &names).is_empty() {
        return Err(tf!("{APP} сейчас запущен — закройте его и повторите", "{APP} is running: close it and try again"));
    }
    progress.stage(t!("Удаление связей с архивами…", "Removing archive associations…"));
    progress.total.store(4, Ordering::Relaxed);
    restore_defaults();
    unregister();
    sys::notify_associations();
    progress.done.store(1, Ordering::Relaxed);

    progress.stage(t!("Удаление ярлыков…", "Removing shortcuts…"));
    for lnk in &info.shortcuts {
        let _ = std::fs::remove_file(lnk);
    }
    if let Ok(true) = path_remove(&info.dir) {
        sys::notify_environment();
    }
    progress.done.store(2, Ordering::Relaxed);

    progress.stage(t!("Удаление файлов…", "Removing files…"));
    let me = std::env::current_exe().ok();
    let self_inside = me.as_ref().filter(|m| m.parent().is_some_and(|p| same_file(p, &info.dir))).cloned();
    let others: Vec<String> =
        names.into_iter().filter(|n| self_inside.as_ref().is_none_or(|m| !same_file(m, &info.dir.join(n)))).collect();
    let left = remove_files(&info.dir, &others);
    progress.done.store(3, Ordering::Relaxed);

    let _ = sys::delete_tree(UNINSTALL_KEY);
    let _ = sys::delete_tree(APP_KEY);
    progress.done.store(4, Ordering::Relaxed);
    if !left.is_empty() {
        return Err(tf!(
            "не удалось удалить: {}",
            "could not delete: {}",
            left.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(self_inside.map(|_| info.dir))
}

/// Удалить перечисленные файлы и папку, если она опустела. Возвращает неудалённые.
fn remove_files(dir: &Path, names: &[String]) -> Vec<PathBuf> {
    let mut left = Vec::new();
    for n in names {
        let p = dir.join(n);
        if p.exists() && std::fs::remove_file(&p).is_err() {
            left.push(p);
        }
        let _ = std::fs::remove_file(dir.join(format!("{n}.ezsetup-new")));
    }
    let _ = std::fs::remove_dir(dir);
    left
}

// ------------------------------------------------------------------------------------- реестр

fn register(dir: &Path, exe: &Path, size_kb: u64) -> std::io::Result<()> {
    let exe_s = exe.to_string_lossy();
    let open_cmd = format!("\"{exe_s}\" \"%1\"");
    let app_icon = format!("{exe_s},0");
    let doc_icon = format!("{exe_s},-2");

    for (ext, label) in TYPES {
        let id = progid(ext);
        let k = Key::create(&format!(r"{CLASSES}\{id}"))?;
        k.set_str("", &tf!("Архив {label}", "{label} archive"))?;
        Key::create(&format!(r"{CLASSES}\{id}\DefaultIcon"))?.set_str("", &doc_icon)?;
        Key::create(&format!(r"{CLASSES}\{id}\shell"))?.set_str("", "open")?;
        Key::create(&format!(r"{CLASSES}\{id}\shell\open"))?.set_str("", t!("Открыть в EasyZip", "Open in EasyZip"))?;
        Key::create(&format!(r"{CLASSES}\{id}\shell\open\command"))?.set_str("", &open_cmd)?;
        Key::create(&format!(r"{CLASSES}\.{ext}\OpenWithProgids"))?.set_str(&id, "")?;
    }

    let app = Key::create(APPLICATION)?;
    app.set_str("FriendlyAppName", APP)?;
    Key::create(&format!(r"{APPLICATION}\DefaultIcon"))?.set_str("", &app_icon)?;
    Key::create(&format!(r"{APPLICATION}\shell\open\command"))?.set_str("", &open_cmd)?;
    let supported = Key::create(&format!(r"{APPLICATION}\SupportedTypes"))?;
    for (ext, _) in TYPES {
        supported.set_str(&format!(".{ext}"), "")?;
    }

    let caps = Key::create(CAPS_KEY)?;
    caps.set_str("ApplicationName", APP)?;
    caps.set_str(
        "ApplicationDescription",
        t!(
            "Файловый менеджер и распаковка архивов, в том числе «на месте»",
            "File manager and archive unpacker, including in-place unpacking"
        ),
    )?;
    caps.set_str("ApplicationIcon", &app_icon)?;
    let assoc = Key::create(&format!(r"{CAPS_KEY}\FileAssociations"))?;
    for (ext, _) in TYPES {
        assoc.set_str(&format!(".{ext}"), &progid(ext))?;
    }
    Key::create(REGISTERED_APPS)?.set_str(APP, &sys::key_path(CAPS_KEY))?;

    let paths = Key::create(APP_PATHS)?;
    paths.set_str("", &exe_s)?;
    paths.set_str("Path", &dir.to_string_lossy())?;

    let u = Key::create(UNINSTALL_KEY)?;
    let uninstaller = dir.join(UNINSTALL_EXE);
    u.set_str("DisplayName", APP)?;
    u.set_str("DisplayVersion", &version())?;
    u.set_str("DisplayIcon", &app_icon)?;
    u.set_str("Publisher", APP)?;
    u.set_str("InstallLocation", &dir.to_string_lossy())?;
    u.set_str("UninstallString", &format!("\"{}\"", uninstaller.display()))?;
    u.set_str("QuietUninstallString", &format!("\"{}\" /S", uninstaller.display()))?;
    u.set_str("InstallDate", &chrono::Local::now().format("%Y%m%d").to_string())?;
    u.set_dword("EstimatedSize", size_kb.min(u32::MAX as u64) as u32)?;
    u.set_dword("NoModify", 1)?;
    u.set_dword("NoRepair", 1)?;
    Ok(())
}

fn unregister() {
    for (ext, _) in TYPES {
        let id = progid(ext);
        let _ = sys::delete_tree(&format!(r"{CLASSES}\{id}"));
        let owp = format!(r"{CLASSES}\.{ext}\OpenWithProgids");
        if let Some(k) = Key::open(&owp) {
            k.delete_value(&id);
        }
        sys::delete_if_empty(&owp);
        sys::delete_if_empty(&format!(r"{CLASSES}\.{ext}"));
    }
    let _ = sys::delete_tree(APPLICATION);
    if let Some(k) = Key::open(REGISTERED_APPS) {
        k.delete_value(APP);
    }
    let _ = sys::delete_tree(APP_PATHS);
}

/// Программа, которую пользователь сам выбрал для типа (её Windows защищает от подмены).
fn user_choice(ext: &str) -> Option<String> {
    let base = format!(r"{FILE_EXTS}\.{ext}");
    [format!(r"{base}\UserChoiceLatest\ProgId"), format!(r"{base}\UserChoice")]
        .iter()
        .find_map(|k| Key::open(k).and_then(|k| k.get_str("ProgId")))
        .filter(|s| !s.is_empty())
}

fn is_ours(choice: &str, ext: &str) -> bool {
    choice.eq_ignore_ascii_case(&progid(ext)) || choice.eq_ignore_ascii_case(r"Applications\easyzip.exe")
}

/// Сделать EasyZip программой по умолчанию, где Windows это позволяет. Возвращает типы,
/// для которых пользователь уже выбрал другую программу — их меняют только в параметрах.
fn set_defaults() -> std::io::Result<Vec<String>> {
    let mut needs_confirm = Vec::new();
    let prev = Key::create(PREVIOUS_KEY)?;
    let saved = prev.value_names();
    for (ext, _) in TYPES {
        if let Some(choice) = user_choice(ext) {
            if !is_ours(&choice, ext) {
                needs_confirm.push(ext.to_string());
                continue;
            }
        }
        let id = progid(ext);
        let k = Key::create(&format!(r"{CLASSES}\.{ext}"))?;
        let current = k.get_str("");
        if current.as_deref() != Some(id.as_str()) {
            if !saved.iter().any(|s| s == ext) {
                prev.set_str(ext, current.as_deref().unwrap_or(""))?;
            }
            k.set_str("", &id)?;
        }
    }
    Ok(needs_confirm)
}

/// Вернуть типам программы, которые были по умолчанию до EasyZip.
fn restore_defaults() {
    let Some(prev) = Key::open(PREVIOUS_KEY) else { return };
    for ext in prev.value_names() {
        let before = prev.get_str(&ext).unwrap_or_default();
        if let Some(k) = Key::open(&format!(r"{CLASSES}\.{ext}")) {
            if k.get_str("").is_some_and(|cur| cur.eq_ignore_ascii_case(&progid(&ext))) {
                if before.is_empty() {
                    k.delete_value("");
                } else {
                    let _ = k.set_str("", &before);
                }
            }
        }
        prev.delete_value(&ext);
    }
    drop(prev);
    let _ = sys::delete_tree(PREVIOUS_KEY);
}

/// Окно «Приложения по умолчанию» на странице EasyZip.
pub fn open_default_apps_settings() -> Result<(), String> {
    sys::shell_open(&format!("ms-settings:defaultapps?registeredAppUser={APP}"))
        .or_else(|_| sys::shell_open("ms-settings:defaultapps"))
}

// ------------------------------------------------------------------------------------- PATH

fn same_entry(entry: &str, dir: &Path) -> bool {
    let norm = |s: &str| s.trim().trim_end_matches(['\\', '/']).to_lowercase();
    !entry.trim().is_empty() && norm(entry) == norm(&dir.to_string_lossy())
}

fn path_contains(dir: &Path) -> bool {
    Key::open(ENVIRONMENT).and_then(|k| k.get_str("Path")).is_some_and(|p| p.split(';').any(|e| same_entry(e, dir)))
}

/// Добавить папку в PATH пользователя. `true` — PATH изменился.
fn path_add(dir: &Path) -> std::io::Result<bool> {
    let k = Key::create(ENVIRONMENT)?;
    let (cur, expand) = k.get_typed_str("Path").unwrap_or((String::new(), true));
    if cur.split(';').any(|e| same_entry(e, dir)) {
        return Ok(false);
    }
    let d = dir.to_string_lossy();
    let new = if cur.trim().is_empty() {
        d.into_owned()
    } else if cur.ends_with(';') {
        format!("{cur}{d}")
    } else {
        format!("{cur};{d}")
    };
    k.set_typed_str("Path", &new, expand)?;
    Ok(true)
}

/// Убрать папку из PATH пользователя. `true` — PATH изменился.
fn path_remove(dir: &Path) -> std::io::Result<bool> {
    let Some(k) = Key::open(ENVIRONMENT) else { return Ok(false) };
    let Some((cur, expand)) = k.get_typed_str("Path") else { return Ok(false) };
    if !cur.split(';').any(|e| same_entry(e, dir)) {
        return Ok(false);
    }
    let rest: Vec<&str> = cur.split(';').filter(|e| !same_entry(e, dir) && !e.is_empty()).collect();
    if rest.is_empty() {
        k.delete_value("Path");
    } else {
        k.set_typed_str("Path", &rest.join(";"), expand)?;
    }
    Ok(true)
}
