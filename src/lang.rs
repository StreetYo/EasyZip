//! Язык программы: русский, если Windows на русском, иначе английский.
//!
//! Оба текста стоят в коде рядом — `t!("Открыть", "Open")`, — поэтому непереведённая строка или
//! разные подстановки не пройдут сборку. Выбор можно сменить переменной `EASYZIP_LANG` (`ru`, `en`).

use std::sync::OnceLock;

/// Программа говорит по-русски.
pub fn is_ru() -> bool {
    static RU: OnceLock<bool> = OnceLock::new();
    *RU.get_or_init(|| match std::env::var("EASYZIP_LANG").map(|v| v.to_lowercase()) {
        Ok(v) if v.starts_with("ru") => true,
        Ok(v) if v.starts_with("en") => false,
        _ => system_is_ru(),
    })
}

#[cfg(windows)]
fn system_is_ru() -> bool {
    const LANG_RUSSIAN: u16 = 0x19;
    // Язык интерфейса Windows, а не формат дат: младшие 10 бит — сам язык, без страны.
    unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x3FF == LANG_RUSSIAN }
}

#[cfg(not(windows))]
fn system_is_ru() -> bool {
    std::env::var("LANG").is_ok_and(|v| v.starts_with("ru"))
}

/// Текст на языке программы: `t!("Открыть", "Open")`.
#[macro_export]
macro_rules! t {
    ($ru:expr, $en:expr $(,)?) => {
        if $crate::lang::is_ru() { $ru } else { $en }
    };
}

/// То же с подстановками, как в `format!`: `tf!("Файл {}", "File {}", name)`.
#[macro_export]
macro_rules! tf {
    ($ru:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::lang::is_ru() { format!($ru $(, $($arg)*)?) } else { format!($en $(, $($arg)*)?) }
    };
}
