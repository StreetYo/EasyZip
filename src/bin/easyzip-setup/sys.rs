//! Обращения к Windows: реестр текущего пользователя, известные папки, ярлыки, процессы.
//!
//! В отладочной сборке переменная окружения `EASYZIP_SETUP_TEST_ROOT` уводит всё в
//! песочницу: ключи реестра — в `HKCU\Software\EasyZipSetupTest\…`, ярлыки и папка
//! программ — в подпапки этой папки, а Проводник и параметры Windows не трогаются
//! (вместо этого действия записываются в файл `actions.log`).

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_SZ, RegCloseKey, RegCreateKeyW,
    RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Папка песочницы для проверок (только в отладочной сборке).
pub fn test_root() -> Option<PathBuf> {
    if cfg!(debug_assertions) { std::env::var_os("EASYZIP_SETUP_TEST_ROOT").map(PathBuf::from) } else { None }
}

/// В песочнице — записать действие, которое в обычной установке ушло бы в Windows.
pub fn test_log(line: &str) {
    if let Some(root) = test_root() {
        use std::io::Write;
        let _ = std::fs::create_dir_all(&root);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("actions.log")) {
            let _ = writeln!(f, "{line}");
        }
    }
}

// ------------------------------------------------------------------------------------- реестр

/// Путь ключа внутри HKEY_CURRENT_USER (в песочнице — внутри тестового ключа).
pub fn key_path(path: &str) -> String {
    if test_root().is_some() { format!(r"Software\EasyZipSetupTest\{path}") } else { path.to_string() }
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

/// Открытый ключ реестра HKCU.
pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    /// Открыть ключ, создав его при необходимости.
    pub fn create(path: &str) -> io::Result<Key> {
        let w = wide(key_path(path));
        let mut h: HKEY = null_mut();
        check(unsafe { RegCreateKeyW(HKEY_CURRENT_USER, w.as_ptr(), &mut h) })?;
        Ok(Key(h))
    }

    /// Открыть существующий ключ (`None` — его нет).
    pub fn open(path: &str) -> Option<Key> {
        let w = wide(key_path(path));
        let mut h: HKEY = null_mut();
        let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, w.as_ptr(), 0, KEY_READ | KEY_WRITE, &mut h) };
        (r == ERROR_SUCCESS).then_some(Key(h))
    }

    fn set_raw(&self, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
        let n = wide(name);
        check(unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32) })
    }

    fn utf16_bytes(s: &str) -> Vec<u8> {
        wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()
    }

    /// Строковое значение (`name` = "" — значение по умолчанию).
    pub fn set_str(&self, name: &str, value: &str) -> io::Result<()> {
        self.set_raw(name, REG_SZ, &Self::utf16_bytes(value))
    }

    pub fn set_typed_str(&self, name: &str, value: &str, expand: bool) -> io::Result<()> {
        self.set_raw(name, if expand { REG_EXPAND_SZ } else { REG_SZ }, &Self::utf16_bytes(value))
    }

    pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
        self.set_raw(name, REG_DWORD, &value.to_le_bytes())
    }

    pub fn set_multi(&self, name: &str, values: &[String]) -> io::Result<()> {
        let mut w: Vec<u16> = Vec::new();
        for v in values.iter().filter(|v| !v.is_empty()) {
            w.extend(v.encode_utf16());
            w.push(0);
        }
        w.push(0);
        let bytes: Vec<u8> = w.iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set_raw(name, REG_MULTI_SZ, &bytes)
    }

    /// Значение как есть: тип и байты.
    pub fn get_raw(&self, name: &str) -> Option<(u32, Vec<u8>)> {
        let n = wide(name);
        let mut kind = 0u32;
        let mut size = 0u32;
        let r = unsafe { RegQueryValueExW(self.0, n.as_ptr(), null(), &mut kind, null_mut(), &mut size) };
        if r != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u8; size as usize + 4];
        let mut size2 = buf.len() as u32;
        let r = unsafe { RegQueryValueExW(self.0, n.as_ptr(), null(), &mut kind, buf.as_mut_ptr(), &mut size2) };
        if r != ERROR_SUCCESS {
            return None;
        }
        buf.truncate(size2 as usize);
        Some((kind, buf))
    }

    fn u16s(bytes: &[u8]) -> Vec<u16> {
        bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
    }

    /// Строка (REG_SZ или REG_EXPAND_SZ без подстановки переменных) и признак REG_EXPAND_SZ.
    pub fn get_typed_str(&self, name: &str) -> Option<(String, bool)> {
        let (kind, data) = self.get_raw(name)?;
        (kind == REG_SZ || kind == REG_EXPAND_SZ).then(|| (from_wide(&Self::u16s(&data)), kind == REG_EXPAND_SZ))
    }

    pub fn get_str(&self, name: &str) -> Option<String> {
        self.get_typed_str(name).map(|(s, _)| s)
    }

    pub fn get_dword(&self, name: &str) -> Option<u32> {
        let (kind, data) = self.get_raw(name)?;
        (kind == REG_DWORD && data.len() >= 4).then(|| u32::from_le_bytes(data[..4].try_into().unwrap()))
    }

    pub fn get_multi(&self, name: &str) -> Vec<String> {
        let Some((kind, data)) = self.get_raw(name) else { return Vec::new() };
        if kind != REG_MULTI_SZ {
            return Vec::new();
        }
        Self::u16s(&data).split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }

    pub fn delete_value(&self, name: &str) {
        let n = wide(name);
        unsafe { RegDeleteValueW(self.0, n.as_ptr()) };
    }

    pub fn value_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = vec![0u16; 16384];
        for i in 0.. {
            let mut len = buf.len() as u32;
            let r = unsafe { RegEnumValueW(self.0, i, buf.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        out
    }

    pub fn has_subkeys(&self) -> bool {
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let r = unsafe { RegEnumKeyExW(self.0, 0, buf.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
        r == ERROR_SUCCESS
    }
}

/// Удалить ключ со всем содержимым (его отсутствие — не ошибка).
pub fn delete_tree(path: &str) -> io::Result<()> {
    let w = wide(key_path(path));
    let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr()) };
    if r != ERROR_SUCCESS && r != ERROR_FILE_NOT_FOUND {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w.as_ptr()) };
    Ok(())
}

/// Удалить ключ, если в нём не осталось ни значений, ни подключей.
pub fn delete_if_empty(path: &str) {
    let empty = match Key::open(path) {
        Some(k) => k.value_names().is_empty() && !k.has_subkeys(),
        None => false,
    };
    if empty {
        let w = wide(key_path(path));
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w.as_ptr()) };
    }
}

// ------------------------------------------------------------------------------------- папки

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p: windows_sys::core::PWSTR = null_mut();
    let hr = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut p) };
    let out = if hr == 0 && !p.is_null() {
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        Some(PathBuf::from(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })))
    } else {
        None
    };
    if !p.is_null() {
        unsafe { CoTaskMemFree(p as *const _) };
    }
    out
}

fn sandboxed(sub: &str, id: &windows_sys::core::GUID) -> Option<PathBuf> {
    match test_root() {
        Some(root) => Some(root.join(sub)),
        None => known_folder(id),
    }
}

/// Рабочий стол.
pub fn desktop_dir() -> Option<PathBuf> {
    sandboxed("Desktop", &windows_sys::Win32::UI::Shell::FOLDERID_Desktop)
}

/// Меню «Пуск» → «Программы» текущего пользователя.
pub fn start_menu_dir() -> Option<PathBuf> {
    sandboxed("StartMenu", &windows_sys::Win32::UI::Shell::FOLDERID_Programs)
}

/// Папка программ текущего пользователя (обычно %LOCALAPPDATA%\Programs).
pub fn user_programs_dir() -> Option<PathBuf> {
    sandboxed("Programs", &windows_sys::Win32::UI::Shell::FOLDERID_UserProgramFiles)
        .or_else(|| known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData).map(|p| p.join("Programs")))
}

/// Свободное место на диске, где будет `path` (берётся ближайшая существующая папка).
pub fn free_space(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    let w = wide(p);
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, null_mut(), null_mut()) };
    (ok != 0).then_some(free)
}

// ------------------------------------------------------------------------------------- ярлыки

/// Создать ярлык `lnk` на программу `target`.
pub fn create_shortcut(lnk: &Path, target: &Path, description: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};
    if let Some(dir) = lnk.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let result = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        (|| -> windows::core::Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(target))?;
            if let Some(dir) = target.parent() {
                link.SetWorkingDirectory(&HSTRING::from(dir))?;
            }
            link.SetDescription(&HSTRING::from(description))?;
            link.SetIconLocation(&HSTRING::from(target), 0)?;
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(lnk), true)?;
            Ok(())
        })()
    };
    result.map_err(|e| tf!("ярлык {}: {}", "shortcut {}: {}", lnk.display(), e.message()))
}

// ------------------------------------------------------------------------------------- оболочка

/// Сообщить Проводнику, что связи типов файлов изменились.
pub fn notify_associations() {
    if test_root().is_some() {
        test_log("notify-assoc");
        return;
    }
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
}

/// Сообщить запущенным программам, что изменились переменные среды (PATH).
pub fn notify_environment() {
    if test_root().is_some() {
        test_log("notify-env");
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE};
    let env = wide("Environment");
    let mut result = 0usize;
    unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, env.as_ptr() as LPARAM, SMTO_ABORTIFHUNG, 3000, &mut result) };
}

/// Открыть адрес или файл средствами Windows (например, страницу параметров).
pub fn shell_open(target: &str) -> Result<(), String> {
    if test_root().is_some() {
        test_log(&format!("open {target}"));
        return Ok(());
    }
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let file = wide(target);
    let verb = wide("open");
    let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.nShow = SW_SHOWNORMAL;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Запустить установленную программу.
pub fn launch(exe: &Path, args: &[&str]) {
    if test_root().is_some() {
        test_log(format!("launch {} {}", exe.display(), args.join(" ")).trim_end());
        return;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    let _ = cmd.spawn();
}

// ------------------------------------------------------------------------------------- процессы

/// Дождаться, пока закроется программа с этим номером (не дольше минуты).
pub fn wait_exit(pid: u32) {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            WaitForSingleObject(h, 60_000);
            windows_sys::Win32::Foundation::CloseHandle(h);
        }
    }
}

/// Занят ли файл запущенной программой (её .exe нельзя открыть на запись).
pub fn in_use(path: &Path) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    for attempt in 0..3 {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(_) => return false,
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                // Файл мог на мгновение открыть антивирус — проверим ещё раз.
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Полный путь программы процесса.
fn process_image(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(h) };
    (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Попросить закрыться окна программ `exes` (как при нажатии на крестик). Возвращает,
/// скольким окнам отправлена просьба.
pub fn close_windows_of(exes: &[PathBuf]) -> usize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, InternalGetWindowText, IsWindowVisible, PostMessageW, WM_CLOSE,
    };
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        let list = unsafe { &mut *(lparam as *mut Vec<(HWND, u32)>) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        list.push((hwnd, pid));
        1
    }
    let mut windows: Vec<(HWND, u32)> = Vec::new();
    unsafe { EnumWindows(Some(collect), &mut windows as *mut _ as LPARAM) };
    let mut images: std::collections::HashMap<u32, Option<PathBuf>> = std::collections::HashMap::new();
    let me = std::process::id();
    let mut sent = 0;
    for (hwnd, pid) in windows {
        // Только настоящие окна программы: видимые, верхнего уровня и с заголовком
        // (у служебных окон winit заголовка нет, закрывать их нельзя).
        if pid == me {
            continue;
        }
        let visible = unsafe { IsWindowVisible(hwnd) } != 0;
        let owned = !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
        if !visible || owned {
            continue;
        }
        let image = images.entry(pid).or_insert_with(|| process_image(pid));
        if !image.as_ref().is_some_and(|img| exes.iter().any(|e| same_path(e, img))) {
            continue;
        }
        // InternalGetWindowText не шлёт окну сообщений и не может повиснуть.
        let mut title = [0u16; 8];
        if unsafe { InternalGetWindowText(hwnd, title.as_mut_ptr(), title.len() as i32) } > 0 {
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            sent += 1;
        }
    }
    sent
}

/// Удалить файл `exe` и затем пустую папку `dir` после выхода из этой программы:
/// программа не может удалить собственный .exe, пока работает.
pub fn delete_after_exit(exe: &Path, dir: Option<&Path>) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut script = format!("ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"", exe.display());
    if let Some(dir) = dir {
        script += &format!(" & rmdir \"{}\"", dir.display());
    }
    let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let _ = std::process::Command::new(comspec)
        .raw_arg(format!("/d /s /c \"{script}\""))
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}
