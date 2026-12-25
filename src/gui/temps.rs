//! Временные папки EasyZip: `%TEMP%\EasyZip\<номер процесса>\<N>`.
//!
//! Мелкие (меньше [`BIG`]) лежат до закрытия программы: места почти не занимают, а программа,
//! которой их отдали, может обратиться к ним и позже. Большие удаляются, как только перестают
//! быть нужны:
//!
//! * файл открыт программой Windows — когда программа закрылась и файл [`GRACE`] подряд никем
//!   не открыт;
//! * отдано перетаскиванием программе, которая не понимает виртуальные файлы, — когда файлы
//!   [`GRACE`] подряд никем не открыты;
//! * вложенный архив — как только ни одна панель его не показывает.
//!
//! Если мелких набралось больше [`KEEP_TOTAL`], самые старые из них удаляются. Совсем ненужное
//! (извлечение не удалось или отменено, не введён пароль, перетаскивание отменено) удаляется сразу,
//! какого бы размера ни было. Остатки прошлых запусков (программа упала или её сняли) убираются
//! при старте.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::model::Location;

/// Сколько файл должен пролежать никем не открытым, прежде чем его удалить: программы открывают
/// файлы не мгновенно (браузер — когда начинает загрузку, тяжёлые программы — после запуска).
const GRACE: Duration = Duration::from_secs(60);
/// Как часто проверять.
const CHECK_EVERY: Duration = Duration::from_secs(3);
/// С какого размера временная папка считается большой: такие удаляются, как только перестают быть
/// нужны, а не при закрытии программы.
const BIG: u64 = 100 << 20;
/// Сколько мелких папок, которые уже не нужны, можно держать до закрытия программы (в сумме).
const KEEP_TOTAL: u64 = 500 << 20;

/// Значение для проверок из переменной окружения (только в отладочной сборке).
fn test_value(name: &str) -> Option<u64> {
    if cfg!(debug_assertions) { std::env::var(name).ok().and_then(|v| v.parse().ok()) } else { None }
}

fn grace() -> Duration {
    test_value("EASYZIP_TEST_GRACE_MS").map_or(GRACE, Duration::from_millis)
}

fn big() -> u64 {
    test_value("EASYZIP_TEST_BIG_BYTES").unwrap_or(BIG)
}

fn keep_total() -> u64 {
    test_value("EASYZIP_TEST_KEEP_BYTES").unwrap_or(KEEP_TOTAL)
}

/// Процесс, запущенный Windows для открытия файла.
pub struct Process(isize);

impl Process {
    pub fn from_handle(h: isize) -> Option<Process> {
        (h != 0).then_some(Process(h))
    }

    fn running(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.0 as _, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
    }
}

/// Зачем папка ещё нужна.
pub enum Hold {
    /// Идёт извлечение (или ждём пароль) — не трогать.
    Busy,
    /// Файл открыт программой Windows (процесс — если Windows его сообщила).
    Opened(Option<Process>),
    /// Отдано перетаскиванием другой программе.
    Given,
    /// Вложенный архив, открытый в панели.
    Archive(PathBuf),
    /// Не нужна совсем — удалить, как только получится.
    Discard,
    /// Уже не нужна, но мелкая — лежит до закрытия программы. `size` — сколько занимает, `since` —
    /// когда освободилась (если мелких наберётся слишком много, удаляются самые старые).
    Kept { size: u64, since: Instant },
}

struct Item {
    dir: PathBuf,
    hold: Hold,
    /// С какого момента никто не держит файлы открытыми.
    idle_since: Option<Instant>,
    /// Для вложенного архива: где он лежит во внешнем архиве (туда ведёт «вверх»).
    origin: Option<Location>,
}

pub struct Temps {
    root: PathBuf,
    counter: u64,
    items: Vec<Item>,
    last_check: Instant,
}

impl Temps {
    pub fn new() -> Temps {
        let base = std::env::temp_dir().join("EasyZip");
        let root = base.join(std::process::id().to_string());
        // Остатки прошлых запусков — в фоне: там могут быть гигабайты.
        std::thread::spawn(move || remove_stale(&base));
        Temps { root, counter: 0, items: Vec::new(), last_check: Instant::now() }
    }

    /// Новая папка для операции, которая только начинается. `create = false` — папка появится,
    /// только если действительно понадобится (её создаст сама операция).
    pub fn reserve(&mut self, create: bool) -> PathBuf {
        self.counter += 1;
        let dir = self.root.join(self.counter.to_string());
        if create {
            let _ = std::fs::create_dir_all(&dir);
        }
        self.items.push(Item { dir: dir.clone(), hold: Hold::Busy, idle_since: None, origin: None });
        dir
    }

    /// Это наша временная папка (или путь внутри неё)?
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }

    fn item_mut(&mut self, dir: &Path) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.dir == dir)
    }

    pub fn set(&mut self, dir: &Path, hold: Hold) {
        if let Some(i) = self.item_mut(dir) {
            i.hold = hold;
            i.idle_since = None;
        }
    }

    pub fn set_origin(&mut self, dir: &Path, origin: Location) {
        if let Some(i) = self.item_mut(dir) {
            i.origin = Some(origin);
        }
    }

    /// Где во внешнем архиве лежит вложенный архив `file`.
    pub fn origin_of(&self, file: &Path) -> Option<Location> {
        self.items.iter().find(|i| file.starts_with(&i.dir)).and_then(|i| i.origin.clone())
    }

    /// Больше не нужна — удалить сейчас (если что-то занято — при следующей проверке).
    pub fn release(&mut self, dir: &Path) {
        let Some(pos) = self.items.iter().position(|i| i.dir == dir) else { return };
        if remove(dir) {
            self.items.remove(pos);
        } else {
            self.items[pos].hold = Hold::Discard;
        }
    }

    /// Следить больше не за чем: всё, что осталось, — мелкое и лежит до закрытия программы.
    pub fn idle(&self) -> bool {
        let mut total = 0;
        for i in &self.items {
            match i.hold {
                Hold::Kept { size, .. } => total += size,
                _ => return false,
            }
        }
        total <= keep_total()
    }

    /// Есть ли файлы, которые сейчас открыты в других программах или только извлекаются.
    pub fn opened(&self) -> bool {
        self.items.iter().any(|i| matches!(i.hold, Hold::Busy | Hold::Opened(_) | Hold::Given))
    }

    /// Пора ли проверять снова.
    pub fn due(&self) -> bool {
        self.last_check.elapsed() >= CHECK_EVERY && !self.idle()
    }

    /// Удалить всё большое, что больше не нужно; мелкое оставить до закрытия программы.
    /// `in_use(path)` — показывает ли какая-нибудь панель вложенный архив `path` (или что-нибудь
    /// из папки `path`). Возвращает удалённые папки.
    pub fn sweep(&mut self, in_use: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        self.last_check = Instant::now();
        let now = Instant::now();
        let (grace, big) = (grace(), big());
        let mut removed = Vec::new();
        self.items.retain_mut(|i| {
            let free = match &i.hold {
                Hold::Busy | Hold::Kept { .. } => false,
                Hold::Discard => true,
                Hold::Archive(file) => !in_use(file),
                Hold::Opened(p) if p.as_ref().is_some_and(Process::running) => {
                    i.idle_since = None;
                    false
                }
                Hold::Opened(_) | Hold::Given => {
                    if any_open(&i.dir) {
                        i.idle_since = None;
                        false
                    } else {
                        now.duration_since(*i.idle_since.get_or_insert(now)) >= grace
                    }
                }
            };
            if !free {
                return true;
            }
            if !matches!(i.hold, Hold::Discard) {
                let size = dir_size(&i.dir);
                if size < big {
                    i.hold = Hold::Kept { size, since: now };
                    return true;
                }
            }
            if remove(&i.dir) {
                removed.push(i.dir.clone());
                return false;
            }
            true
        });

        // Мелких набралось слишком много — удалить самые старые (если ими сейчас не пользуются).
        let limit = keep_total();
        let mut kept: Vec<(Instant, u64, usize)> = (self.items.iter().enumerate())
            .filter_map(|(k, i)| match i.hold {
                Hold::Kept { size, since } => Some((since, size, k)),
                _ => None,
            })
            .collect();
        let mut total: u64 = kept.iter().map(|&(_, size, _)| size).sum();
        if total > limit {
            kept.sort_by_key(|&(since, _, _)| since);
            let mut gone = Vec::new();
            for (_, size, k) in kept {
                if total <= limit {
                    break;
                }
                let dir = &self.items[k].dir;
                if !in_use(dir) && !any_open(dir) && remove(dir) {
                    total -= size;
                    removed.push(dir.clone());
                    gone.push(k);
                }
            }
            gone.sort_unstable();
            for k in gone.into_iter().rev() {
                self.items.remove(k);
            }
        }
        removed
    }

    #[cfg(debug_assertions)]
    pub fn debug_dump(&self) {
        for i in &self.items {
            let what = match &i.hold {
                Hold::Busy => "busy",
                Hold::Opened(Some(_)) => "opened+process",
                Hold::Opened(None) => "opened",
                Hold::Given => "given",
                Hold::Archive(_) => "archive",
                Hold::Discard => "discard",
                Hold::Kept { .. } => "kept",
            };
            eprintln!("temp: {} {} exists={}", i.dir.display(), what, i.dir.exists());
        }
        eprintln!("temps: {}", self.items.len());
    }
}

impl Drop for Temps {
    fn drop(&mut self) {
        // Занятое программами не удалится — его уберёт следующий запуск.
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Удалить папку; `true` — её больше нет.
fn remove(dir: &Path) -> bool {
    let size = dir.exists().then(|| dir_size(dir));
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {
            if let Some(size) = size {
                easyzip::journal::info(tf!(
                    "Временные файлы больше не нужны — удалены: {} ({})",
                    "Temporary files are no longer needed and were deleted: {} ({})",
                    dir.display(),
                    easyzip::human(size)
                ));
            }
            true
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Сколько байт занимают файлы в папке.
fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Держит ли какая-нибудь программа открытым хоть один файл в папке.
fn any_open(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) { any_open(&p) } else { file_open_elsewhere(&p) }
    })
}

fn file_open_elsewhere(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    // Открыть без совместного доступа получится, только если файл больше никем не открыт.
    match std::fs::OpenOptions::new().read(true).share_mode(0).open(path) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(ERROR_SHARING_VIOLATION),
    }
}

/// Убрать папки прошлых запусков, чей процесс EasyZip уже завершился.
fn remove_stale(base: &Path) {
    let me = std::process::id();
    let Ok(rd) = std::fs::read_dir(base) else { return };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if pid != me && !easyzip_running(pid) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Работает ли ещё EasyZip с этим номером процесса (номера переиспользуются — проверяем имя).
fn easyzip_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // Нет такого процесса — точно не работает; нет доступа — лучше не трогать.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let named = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        let name = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
        let exe = name.rsplit('\\').next().unwrap_or("");
        alive && (!named || exe.starts_with("easyzip"))
    }
}
