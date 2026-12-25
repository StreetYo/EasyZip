//! Журнал работы: что делала программа, что пошло не так и сбои.
//!
//! Файл — `%LOCALAPPDATA%\EasyZip\logs\easyzip.log` (папку можно сменить переменной
//! окружения `EASYZIP_LOG_DIR`). В него пишут программа (`gui`), `easyzip-cli` (`cli`) и
//! установщик (`setup`), каждая строка — со временем, частью программы и номером процесса.
//! Когда файл вырастает больше 4 МБ, при следующем запуске он становится `easyzip.old.log`
//! (прежний такой файл удаляется). Пароли в журнал не пишутся.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_SIZE: u64 = 4 << 20;
pub const FILE_NAME: &str = "easyzip.log";
pub const OLD_FILE_NAME: &str = "easyzip.old.log";

struct State {
    file: Option<File>,
    component: &'static str,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// Папка журнала.
pub fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("EASYZIP_LOG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("EasyZip").join("logs"))
}

/// Файл журнала.
pub fn path() -> Option<PathBuf> {
    dir().map(|d| d.join(FILE_NAME))
}

/// Файл настроек окна программы — в папке над журналом, `%LOCALAPPDATA%\EasyZip\settings.json`
/// (если папка журнала задана переменной окружения — прямо в ней).
pub fn settings_path() -> Option<PathBuf> {
    let logs = dir()?;
    let custom = std::env::var_os("EASYZIP_LOG_DIR").is_some_and(|d| !d.is_empty());
    let base = if custom { logs } else { logs.parent()?.to_path_buf() };
    Some(base.join("settings.json"))
}

/// Начать журнал для части программы (`gui`, `cli`, `setup`) и записывать в него сбои.
/// Если файл открыть нельзя, программа работает дальше без журнала.
pub fn init(component: &'static str) {
    let file = (|| {
        let dir = dir()?;
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(FILE_NAME);
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_SIZE) {
            let _ = std::fs::rename(&path, dir.join(OLD_FILE_NAME));
        }
        OpenOptions::new().create(true).append(true).open(&path).ok()
    })();
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State { file, component });
    install_panic_hook();
}

/// Записать сообщение (многострочное — с отступом у продолжения).
pub fn write(level: Level, msg: &str) {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    write_locked(&mut guard, level, msg);
}

fn write_locked(state: &mut Option<State>, level: Level, msg: &str) {
    let Some(st) = state.as_mut() else { return };
    let Some(f) = st.file.as_mut() else { return };
    let tag = match level {
        Level::Info => "      ",
        Level::Warn => t!("ВНИМ. ", "WARN  "),
        Level::Error => t!("ОШИБКА", "ERROR "),
    };
    let head =
        format!("{} {:<5} {:>6} {tag} ", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), st.component, std::process::id());
    let mut text = String::new();
    for (i, line) in msg.trim_end().lines().enumerate() {
        if i == 0 {
            text += &head;
        } else {
            text += &" ".repeat(head.chars().count() + 2);
        }
        text += line;
        text += "\r\n";
    }
    if text.is_empty() {
        return;
    }
    // Одной записью: несколько процессов дописывают в конец одного файла, не перемешивая строки.
    let _ = f.write_all(text.as_bytes());
}

/// Закрыть файл журнала (например, перед его удалением при удалении программы).
pub fn close() {
    if let Some(st) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        st.file = None;
    }
}

pub fn info(msg: impl AsRef<str>) {
    write(Level::Info, msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    write(Level::Warn, msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    write(Level::Error, msg.as_ref());
}

/// Сбой (panic) — в журнал, затем как обычно (сообщение в stderr и завершение потока).
fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let what = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| t!("без описания", "no description").into());
            let place = info.location().map(|l| format!(" ({}:{})", l.file(), l.line())).unwrap_or_default();
            let thread = std::thread::current().name().unwrap_or(t!("без имени", "unnamed")).to_string();
            let msg = tf!("Сбой программы в потоке «{thread}»: {what}{place}", "Program crash in thread “{thread}”: {what}{place}");
            // Сбой мог случиться во время записи в журнал — тогда не ждать саму себя.
            if let Ok(mut guard) = STATE.try_lock() {
                write_locked(&mut guard, Level::Error, &msg);
            }
            previous(info);
        }));
    });
}

/// Аргументы командной строки для журнала: значение пароля заменено звёздочками.
pub fn redact_args(args: &[std::ffi::OsString]) -> String {
    let mut out = Vec::new();
    let mut hide_next = false;
    for a in args {
        let s = a.to_string_lossy();
        if hide_next {
            out.push("***".to_string());
            hide_next = false;
            continue;
        }
        let lower = s.to_lowercase();
        if lower == "-p" || lower == "--password" {
            hide_next = true;
            out.push(s.into_owned());
        } else if lower.starts_with("--password=") {
            out.push("--password=***".into());
        } else if lower.starts_with("-p") && s.len() > 2 && !lower.starts_with("--") {
            out.push("-p***".into());
        } else if s.contains(' ') {
            out.push(format!("\"{s}\""));
        } else {
            out.push(s.into_owned());
        }
    }
    out.join(" ")
}
