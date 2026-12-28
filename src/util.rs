//! Общие помощники: размеры, имена файлов, пути назначения, запись файлов.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use crate::Ctx;

/// Размер кластера NTFS по умолчанию.
pub const CLUSTER: u64 = 4096;
/// Запись в MFT на каждый файл.
pub const PER_FILE: u64 = 1024;
/// Минимальный запас места сверх расчёта.
pub const MIN_MARGIN: u64 = 64 << 20;
pub const PART_SUFFIX: &str = ".easyzip-part";
const COPY_BUF: usize = 1 << 20;
/// Файл не больше этого при распаковке целиком помещается в память и пишется одним куском.
pub const SMALL: usize = 1 << 20;

pub fn human(n: u64) -> String {
    let n = n as f64;
    let units = [t!("ТБ", "TB"), t!("ГБ", "GB"), t!("МБ", "MB"), t!("КБ", "KB")];
    for (unit, power) in units.into_iter().zip([4, 3, 2, 1]) {
        let size = 1024f64.powi(power);
        if n >= size {
            let s = format!("{:.2} {unit}", n / size);
            return if crate::lang::is_ru() { s.replace('.', ",") } else { s };
        }
    }
    tf!("{} Б", "{} B", n as u64)
}

/// Сравнить версии вида 1.2.3 (недостающие части — нули).
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> { s.split(['.', '-', '+']).map(|p| p.parse().unwrap_or(0)).collect() };
    let (mut a, mut b) = (parse(a), parse(b));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a.cmp(&b)
}

/// Сколько места на диске займёт файл такого размера.
pub fn disk_cost(size: u64) -> u64 {
    size.div_ceil(CLUSTER) * CLUSTER + PER_FILE
}

pub fn margin(total: u64) -> u64 {
    MIN_MARGIN.max(total / 100)
}

/// Шаг распаковки: сколько будет записано и сколько освободится в архиве после него.
#[derive(Clone, Copy, Debug)]
pub struct Unit {
    pub write: u64,
    pub free: u64,
}

/// (пик дополнительного места, всего записано), если шаги выполняются по порядку.
pub fn peak(units: impl IntoIterator<Item = Unit>) -> (u64, u64) {
    let (mut written, mut freed, mut peak) = (0u64, 0u64, 0u64);
    for u in units {
        peak = peak.max((written + u.write).saturating_sub(freed));
        written += u.write;
        freed += u.free;
    }
    (peak, written)
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Части пути без «..», дисков и запрещённых в Windows символов.
pub fn safe_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for p in name.split(['/', '\\']) {
        if p.is_empty() || p == "." || p == ".." {
            continue;
        }
        let mut s: String = p.chars().map(|c| if "<>:\"|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
        while s.ends_with([' ', '.']) {
            s.pop();
        }
        if s.is_empty() {
            s.push('_');
        }
        let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            s.insert(0, '_');
        }
        parts.push(s);
    }
    parts
}

/// Имя архива без расширений: `курс.part1.rar` → `курс`, `data.tar.gz` → `data`.
pub fn archive_base_name(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_lowercase();
    let mut cut = name.len();
    for suffix in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".zip", ".7z", ".rar", ".tar", ".gz",
        ".bz2", ".xz", ".zst", ".exe",
    ] {
        if lower.ends_with(suffix) {
            cut = name.len() - suffix.len();
            break;
        }
    }
    let mut base = name[..cut].to_string();
    // .partN у многотомных RAR
    if let Some(pos) = base.to_lowercase().rfind(".part") {
        if base[pos + 5..].chars().all(|c| c.is_ascii_digit()) && pos + 5 < base.len() {
            base.truncate(pos);
        }
    }
    if base.is_empty() { name } else { base }
}

/// Папка назначения по умолчанию: рядом с архивом, в папке с его именем.
/// Если архив уже лежит в папке со своим именем — прямо в неё.
pub fn default_dest(first_part: &Path) -> PathBuf {
    let base = archive_base_name(first_part);
    let parent = first_part.parent().map(Path::to_path_buf).unwrap_or_default();
    let parent_name = parent.file_name().map(|n| n.to_string_lossy().to_lowercase());
    if parent_name.as_deref() == Some(base.to_lowercase().as_str()) { parent } else { parent.join(base) }
}

/// Убирать ли корневую папку архива: она одна и называется так же, как папка назначения.
pub fn strip_root_applies<'a>(entries: impl IntoIterator<Item = (&'a [String], bool)>, dest: &Path) -> bool {
    let Some(dest_name) = dest.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
        return false;
    };
    let mut any = false;
    for (parts, is_dir) in entries {
        let Some(first) = parts.first() else { continue };
        if first.to_lowercase() != dest_name || (!is_dir && parts.len() < 2) {
            return false;
        }
        any = true;
    }
    any
}

pub fn final_path(dest: &Path, parts: &[String], strip_root: bool) -> Option<PathBuf> {
    let parts = if strip_root { parts.get(1..).unwrap_or(&[]) } else { parts };
    if parts.is_empty() {
        return None;
    }
    let mut p = dest.to_path_buf();
    p.extend(parts);
    Some(p)
}

/// Ключ для сравнения путей без учёта регистра (Windows).
pub fn path_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

pub fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

/// Непустые существующие файлы (конфликты) и число пустых остатков прошлой попытки.
pub fn find_conflicts<'a>(paths: impl IntoIterator<Item = &'a Path>) -> (Vec<PathBuf>, u64) {
    let mut conflicts = Vec::new();
    let mut leftovers = 0;
    let mut seen = HashSet::new();
    for p in paths {
        if !seen.insert(path_key(p)) {
            continue;
        }
        if let Ok(m) = fs::symlink_metadata(p) {
            if m.is_file() && m.len() == 0 {
                leftovers += 1;
            } else {
                conflicts.push(p.to_path_buf());
            }
        }
    }
    (conflicts, leftovers)
}

/// Записать готовый мелкий файл. Новый — сразу под своим именем; существующий заменяется через
/// временный, чтобы при неудаче остался прежний.
pub fn write_small(data: &[u8], dest: &Path, mtime: Option<SystemTime>) -> Result<()> {
    let create = |p: &Path| OpenOptions::new().write(true).create_new(true).open(p);
    let fill = |mut f: File| -> io::Result<()> {
        f.write_all(data)?;
        if let Some(t) = mtime {
            let _ = f.set_modified(t);
        }
        Ok(())
    };
    let mut file = create(dest);
    if matches!(&file, Err(e) if e.kind() == io::ErrorKind::NotFound) {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| tf!("не удалось создать папку {}", "could not create folder {}", parent.display()))?;
        }
        file = create(dest);
    }
    let failed = || tf!("не удалось записать {}", "could not write {}", dest.display());
    match file {
        Ok(f) => fill(f).inspect_err(|_| drop(fs::remove_file(dest))).with_context(failed),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let part = part_path(dest);
            File::create(&part)
                .and_then(fill)
                .and_then(|_| fs::rename(&part, dest))
                .inspect_err(|_| drop(fs::remove_file(&part)))
                .with_context(failed)
        }
        Err(e) => Err(e).with_context(|| tf!("не удалось создать {}", "could not create {}", dest.display())),
    }
}

/// Первая порция чтения-записи по очереди (см. [`Ctx::plan_disk`]) и наибольшая.
pub const PORTION: usize = 16 << 20;
const MAX_PORTION: usize = 64 << 20;

/// Записывает поток в файл через временный `<имя>.easyzip-part`.
/// `durable` — сбросить данные на диск до переименования (обязательно перед освобождением
/// места в архиве).
pub fn write_file(src: &mut dyn Read, dest: &Path, mtime: Option<SystemTime>, durable: bool, ctx: &Ctx) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| tf!("не удалось создать папку {}", "could not create folder {}", parent.display()))?;
    }
    let mut head = Vec::new();
    if !durable {
        // Мелкий файл: дождаться конца данных (там сверяется контрольная сумма) и записать сразу.
        (&mut *src).take(SMALL as u64 + 1).read_to_end(&mut head)?;
        if head.len() <= SMALL {
            write_small(&head, dest, mtime)?;
            ctx.progress.add(head.len() as u64);
            return Ok(head.len() as u64);
        }
    }
    let src = &mut head.as_slice().chain(src);
    let part = part_path(dest);
    let result = (|| -> Result<u64> {
        let mut f = File::create(&part).with_context(|| tf!("не удалось создать {}", "could not create {}", part.display()))?;
        let mut buf = Vec::new();
        let mut total = 0u64;
        loop {
            let portion = ctx.portion.load(Ordering::Relaxed);
            buf.resize(portion.max(COPY_BUF), 0u8);
            let started = Instant::now();
            let mut n = 0;
            while n < buf.len() {
                ctx.check()?;
                let end = buf.len().min(n + COPY_BUF);
                match src.read(&mut buf[n..end]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
                if portion == 0 {
                    break;
                }
            }
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n])?;
            if portion > 0 && n >= PORTION {
                // Дождаться записи: иначе она шла бы одновременно со следующим чтением.
                f.sync_data()?;
                if n == portion && started.elapsed() < Duration::from_secs(1) {
                    ctx.portion.store((portion * 2).min(MAX_PORTION), Ordering::Relaxed);
                }
            }
            total += n as u64;
            ctx.progress.add(n as u64);
        }
        if let Some(t) = mtime {
            let _ = f.set_modified(t);
        }
        if durable {
            f.sync_all()?;
        }
        Ok(total)
    })();
    match result {
        Ok(n) => {
            fs::rename(&part, dest).with_context(|| tf!("не удалось переименовать в {}", "could not rename to {}", dest.display()))?;
            Ok(n)
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Дата из полей «год…секунда» в местном времени.
pub fn local_time(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<SystemTime> {
    use chrono::{Local, NaiveDate, TimeZone};
    let ndt = NaiveDate::from_ymd_opt(y, mo, d)?.and_hms_opt(h, mi, s.min(59))?;
    Local.from_local_datetime(&ndt).earliest().map(SystemTime::from)
}

pub fn unix_time(secs: u64) -> Option<SystemTime> {
    if secs == 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
}

/// Декодирование имени без флага UTF-8 в кодовой странице `cp` (OEM-кодировка Windows).
pub fn decode_legacy(raw: &[u8], cp: u32) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let enc = match cp {
        866 => Some(encoding_rs::IBM866),
        932 => Some(encoding_rs::SHIFT_JIS),
        936 => Some(encoding_rs::GBK),
        949 => Some(encoding_rs::EUC_KR),
        950 => Some(encoding_rs::BIG5),
        1250 => Some(encoding_rs::WINDOWS_1250),
        1251 => Some(encoding_rs::WINDOWS_1251),
        1252 => Some(encoding_rs::WINDOWS_1252),
        _ => None,
    };
    match enc {
        Some(e) => e.decode_without_bom_handling(raw).0.into_owned(),
        None => raw.iter().map(|&b| cp437(b)).collect(),
    }
}

fn cp437(b: u8) -> char {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    if b < 128 { b as char } else { HIGH.chars().nth((b - 128) as usize).unwrap_or('?') }
}

/// Кодовая страница по имени: `cp866`, `866`, `ibm866`.
pub fn codepage_from_name(name: &str) -> Option<u32> {
    let n = name.trim().to_ascii_lowercase();
    let digits = n.trim_start_matches("cp").trim_start_matches("ibm").trim_start_matches("windows-");
    digits.parse().ok()
}

/// Человекочитаемое число записей с правильным окончанием.
pub fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    let m10 = n % 10;
    let m100 = n % 100;
    let word = if !crate::lang::is_ru() {
        if n == 1 { one } else { many }
    } else if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    };
    format!("{n} {word}")
}

/// Дать окну значок программы (ресурс 1, см. build.rs) — большой для панели задач и малый для
/// Alt+Tab, оба готового размера: уменьшенная картинка в мелком виде расплывается.
pub fn set_window_icon(_hwnd: isize) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            ICON_BIG, ICON_SMALL, IMAGE_ICON, LoadImageW, SM_CXICON, SM_CXSMICON, SendMessageW, WM_SETICON,
        };
        let hwnd = _hwnd as windows_sys::Win32::Foundation::HWND;
        let dpi = GetDpiForWindow(hwnd);
        if dpi == 0 {
            return;
        }
        for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
            let size = GetSystemMetricsForDpi(metric, dpi);
            let icon = LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as *const u16, IMAGE_ICON, size, size, 0);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
            }
        }
    }
}
