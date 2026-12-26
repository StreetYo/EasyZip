//! Связь с оболочкой Windows: значки и названия типов файлов, открытие файлов,
//! корзина, копирование через стандартный диалог, буфер обмена (совместимый с Проводником),
//! диски и известные папки.

use std::path::{Path, PathBuf};

/// Изображение значка RGBA.
pub struct Icon {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Диск в «Этом компьютере».
#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub root: PathBuf,
    pub name: String,
    pub kind: &'static str,
    pub total: u64,
    pub free: u64,
}

impl Drive {
    pub fn is_network(&self) -> bool {
        self.kind == t!("Сетевой диск", "Network drive")
    }

    pub fn is_disc(&self) -> bool {
        self.kind == t!("Дисковод", "Disc drive")
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits,
        GetObjectW,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    };
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
        SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_HDROP;
    use windows_sys::Win32::UI::Shell::{
        DROPFILES, DragQueryFileW, FO_COPY, FO_DELETE, FO_MOVE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOLDERID_Desktop,
        FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos, SEE_MASK_INVOKEIDLIST,
        SHELLEXECUTEINFOW, SHFILEINFOW, SHFILEOPSTRUCTW, SHFileOperationW, SHGFI_DISPLAYNAME, SHGFI_ICON, SHGFI_SMALLICON,
        SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHGetKnownFolderPath, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO, SW_SHOWNORMAL};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// Список путей для SHFileOperation: строки, разделённые нулём, и ещё один ноль в конце.
    fn double_null(paths: &[PathBuf]) -> Vec<u16> {
        let mut v = Vec::new();
        for p in paths {
            v.extend(p.as_os_str().encode_wide());
            v.push(0);
        }
        v.push(0);
        v
    }

    fn file_info(path: &str, attrs: u32, use_attrs: bool, flags: u32) -> Option<SHFILEINFOW> {
        let w = wide(std::ffi::OsStr::new(path));
        let mut info: SHFILEINFOW = unsafe { zeroed() };
        let flags = flags | if use_attrs { SHGFI_USEFILEATTRIBUTES } else { 0 };
        let r = unsafe { SHGetFileInfoW(w.as_ptr(), attrs, &mut info, size_of::<SHFILEINFOW>() as u32, flags) };
        (r != 0).then_some(info)
    }

    fn icon_to_rgba(h: HICON) -> Option<Icon> {
        unsafe {
            let mut ii: ICONINFO = zeroed();
            if GetIconInfo(h, &mut ii) == 0 {
                return None;
            }
            let cleanup = |ii: &ICONINFO| {
                if !ii.hbmColor.is_null() {
                    DeleteObject(ii.hbmColor as _);
                }
                if !ii.hbmMask.is_null() {
                    DeleteObject(ii.hbmMask as _);
                }
            };
            if ii.hbmColor.is_null() {
                cleanup(&ii);
                return None;
            }
            let mut bm: BITMAP = zeroed();
            GetObjectW(ii.hbmColor as _, size_of::<BITMAP>() as i32, &mut bm as *mut _ as *mut _);
            let (w, h) = (bm.bmWidth.max(0) as usize, bm.bmHeight.max(0) as usize);
            if w == 0 || h == 0 {
                cleanup(&ii);
                return None;
            }
            let dc = CreateCompatibleDC(null_mut());
            let read = |bmp| {
                let mut bi: BITMAPINFO = zeroed();
                bi.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..zeroed()
                };
                let mut buf = vec![0u8; w * h * 4];
                let lines = GetDIBits(dc, bmp, 0, h as u32, buf.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
                (lines > 0).then_some(buf)
            };
            let color = read(ii.hbmColor);
            let mask = if color.as_ref().is_some_and(|c| c.chunks(4).all(|p| p[3] == 0)) { read(ii.hbmMask) } else { None };
            DeleteDC(dc);
            cleanup(&ii);
            let mut rgba = color?;
            for (i, px) in rgba.chunks_mut(4).enumerate() {
                px.swap(0, 2);
                if let Some(m) = &mask {
                    px[3] = if m[i * 4] == 0 { 255 } else { 0 };
                }
            }
            Some(Icon { width: w, height: h, rgba })
        }
    }

    /// Маленький значок: для `real` — по самому файлу (exe, ярлыки, диски), иначе — по типу.
    pub fn icon(path: &str, is_dir: bool, real: bool) -> Option<Icon> {
        let attrs = if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
        let info = file_info(path, attrs, !real, SHGFI_ICON | SHGFI_SMALLICON)?;
        if info.hIcon.is_null() {
            return None;
        }
        let icon = icon_to_rgba(info.hIcon);
        unsafe { DestroyIcon(info.hIcon) };
        icon
    }

    /// Название типа, как в Проводнике: «Папка с файлами», «Видеофайл MP4»…
    pub fn type_name(ext_or_dir: Option<&str>) -> String {
        let (path, attrs) = match ext_or_dir {
            None => ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY),
            Some(ext) => (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL),
        };
        file_info(&path, attrs, true, SHGFI_TYPENAME).map(|i| from_wide(&i.szTypeName)).unwrap_or_default()
    }

    /// Выдуманные диски для проверок: файл со строками `D:\|Имя|вид|свободно|всего`.
    #[cfg(debug_assertions)]
    fn fake_drives() -> Option<Vec<Drive>> {
        let text = std::fs::read_to_string(std::env::var_os("EASYZIP_TEST_DRIVES")?).unwrap_or_default();
        let parse = |line: &str| {
            let v: Vec<&str> = line.split('|').collect();
            let kind = match v[2] {
                "usb" => t!("Съёмный диск", "Removable drive"),
                "net" => t!("Сетевой диск", "Network drive"),
                "disc" => t!("Дисковод", "Disc drive"),
                _ => t!("Локальный диск", "Local disk"),
            };
            Drive { root: v[0].into(), name: v[1].into(), kind, free: v[3].parse().unwrap(), total: v[4].parse().unwrap() }
        };
        Some(text.lines().map(parse).collect())
    }

    /// Какие буквы дисков заняты (по биту на букву).
    pub fn drive_letters() -> u32 {
        #[cfg(debug_assertions)]
        if let Some(list) = fake_drives() {
            return list.iter().map(|d| 1 << (d.root.as_os_str().as_encoded_bytes()[0] - b'A')).sum();
        }
        unsafe { GetLogicalDrives() }
    }

    /// (свободно, всего) в байтах; нули — в дисководе пусто или диск не отвечает.
    pub fn drive_space(root: &Path) -> (u64, u64) {
        #[cfg(debug_assertions)]
        if let Some(list) = fake_drives() {
            return list.iter().find(|d| d.root == root).map_or((0, 0), |d| (d.free, d.total));
        }
        use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};
        let w = wide(root.as_os_str());
        let (mut free, mut total, mut mode) = (0u64, 0u64, 0u32);
        unsafe {
            // Без этого для пустого дисковода Windows может показать окно «Вставьте диск».
            SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut mode);
            if GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, null_mut()) == 0 {
                (free, total) = (0, 0);
            }
            SetThreadErrorMode(mode, null_mut());
        }
        (free, total)
    }

    pub fn drives() -> Vec<Drive> {
        #[cfg(debug_assertions)]
        if let Some(list) = fake_drives() {
            return list;
        }
        let mask = drive_letters();
        let mut out = Vec::new();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let root = format!("{}:\\", (b'A' + i as u8) as char);
            let w = wide(std::ffi::OsStr::new(&root));
            let kind = match unsafe { GetDriveTypeW(w.as_ptr()) } {
                2 => t!("Съёмный диск", "Removable drive"),
                3 => t!("Локальный диск", "Local disk"),
                4 => t!("Сетевой диск", "Network drive"),
                5 => t!("Дисковод", "Disc drive"),
                6 => t!("RAM-диск", "RAM disk"),
                _ => continue,
            };
            let (free, total) = drive_space(Path::new(&root));
            let name = file_info(&root, 0, false, SHGFI_DISPLAYNAME)
                .map(|i| from_wide(&i.szDisplayName))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| root.trim_end_matches('\\').to_string());
            out.push(Drive { root: PathBuf::from(&root), name, kind, total, free });
        }
        out
    }

    pub fn known_folders() -> Vec<(&'static str, PathBuf)> {
        let ids = [
            (t!("Рабочий стол", "Desktop"), FOLDERID_Desktop),
            (t!("Загрузки", "Downloads"), FOLDERID_Downloads),
            (t!("Документы", "Documents"), FOLDERID_Documents),
            (t!("Изображения", "Pictures"), FOLDERID_Pictures),
            (t!("Видео", "Videos"), FOLDERID_Videos),
            (t!("Музыка", "Music"), FOLDERID_Music),
        ];
        let mut out = Vec::new();
        for (name, id) in ids {
            let mut p: windows_sys::core::PWSTR = null_mut();
            let hr = unsafe { SHGetKnownFolderPath(&id, 0, null_mut(), &mut p) };
            if hr == 0 && !p.is_null() {
                let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
                let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
                out.push((name, PathBuf::from(s)));
            }
            if !p.is_null() {
                unsafe { CoTaskMemFree(p as *const _) };
            }
        }
        out
    }

    /// Открыть файл привязанной программой (если её нет — «Открыть с помощью»).
    pub fn open(path: &Path) -> Result<(), String> {
        open_tracked(path).map(|h| {
            if h != 0 {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(h as _) };
            }
        })
    }

    /// Открыть файл программой Windows. Возвращает описатель запущенного процесса (0 — если
    /// Windows передала файл уже работающей программе или не сообщила процесс); закрыть его —
    /// забота вызывающего.
    pub fn open_tracked(path: &Path) -> Result<isize, String> {
        use windows_sys::Win32::Foundation::{ERROR_NO_ASSOCIATION, GetLastError};
        use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS};
        let file = wide(path.as_os_str());
        let dir = path.parent().map(|d| wide(d.as_os_str()));
        let verb = wide(std::ffi::OsStr::new("open"));
        let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpDirectory = dir.as_ref().map_or(null(), |d| d.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        if unsafe { ShellExecuteExW(&mut info) } != 0 {
            return Ok(info.hProcess as isize);
        }
        if unsafe { GetLastError() } == ERROR_NO_ASSOCIATION {
            return open_with(path).map(|_| 0);
        }
        Err(tf!("Windows не смог открыть файл: {}", "Windows could not open the file: {}", std::io::Error::last_os_error()))
    }

    fn shell_verb(path: &Path, verb: &str, invoke_idlist: bool) -> Result<(), String> {
        let file = wide(path.as_os_str());
        let verb = wide(std::ffi::OsStr::new(verb));
        let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = if invoke_idlist { SEE_MASK_INVOKEIDLIST } else { 0 };
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    pub fn open_with(path: &Path) -> Result<(), String> {
        shell_verb(path, "openas", false)
    }

    pub fn properties(path: &Path) -> Result<(), String> {
        shell_verb(path, "properties", true)
    }

    fn file_op(func: u32, from: &[PathBuf], to: Option<&Path>) -> Result<(), String> {
        file_op_flags(func, from, to, FOF_ALLOWUNDO | if func == FO_DELETE { FOF_NOCONFIRMATION } else { 0 })
    }

    fn file_op_flags(func: u32, from: &[PathBuf], to: Option<&Path>, flags: u32) -> Result<(), String> {
        let from_w = double_null(from);
        let to_w = to.map(|t| double_null(&[t.to_path_buf()]));
        let mut op: SHFILEOPSTRUCTW = unsafe { zeroed() };
        op.wFunc = func;
        op.pFrom = from_w.as_ptr();
        op.pTo = to_w.as_ref().map_or(null(), |t| t.as_ptr());
        op.fFlags = flags as u16;
        let r = unsafe { SHFileOperationW(&mut op) };
        if r != 0 {
            return Err(tf!("операция не выполнена (код {r})", "the operation failed (code {r})"));
        }
        if op.fAnyOperationsAborted != 0 {
            return Err(t!("операция отменена", "the operation was cancelled").into());
        }
        Ok(())
    }

    /// В корзину (Windows сам покажет ход операции).
    pub fn recycle(paths: &[PathBuf]) -> Result<(), String> {
        file_op(FO_DELETE, paths, None)
    }

    /// Удалить навсегда, мимо корзины (подтверждение спрашивает само окно EasyZip).
    pub fn delete_permanently(paths: &[PathBuf]) -> Result<(), String> {
        file_op_flags(FO_DELETE, paths, None, FOF_NOCONFIRMATION)
    }

    /// Копирование или перемещение стандартным диалогом Windows (с вопросами о заменах).
    pub fn copy_or_move(paths: &[PathBuf], dest: &Path, cut: bool) -> Result<(), String> {
        file_op(if cut { FO_MOVE } else { FO_COPY }, paths, Some(dest))
    }

    fn drop_effect_format() -> u32 {
        let name = wide(std::ffi::OsStr::new("Preferred DropEffect"));
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    }

    /// Положить файлы в буфер обмена так же, как это делает Проводник (Ctrl+C / Ctrl+X).
    pub fn clipboard_set(paths: &[PathBuf], cut: bool) -> Result<(), String> {
        unsafe {
            if OpenClipboard(null_mut()) == 0 {
                return Err(t!("буфер обмена занят", "the clipboard is busy").into());
            }
            EmptyClipboard();
            let list = double_null(paths);
            let header = size_of::<DROPFILES>();
            let bytes = header + list.len() * 2;
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
            let ok = !h.is_null() && {
                let p = GlobalLock(h) as *mut u8;
                let df = DROPFILES { pFiles: header as u32, pt: POINT { x: 0, y: 0 }, fNC: 0, fWide: 1 };
                std::ptr::copy_nonoverlapping(&df as *const _ as *const u8, p, header);
                std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, p.add(header), list.len() * 2);
                GlobalUnlock(h);
                !SetClipboardData(CF_HDROP as u32, h as _).is_null()
            };
            let effect: u32 = if cut { 2 } else { 5 };
            let he = GlobalAlloc(GMEM_MOVEABLE, 4);
            if !he.is_null() {
                let p = GlobalLock(he) as *mut u32;
                *p = effect;
                GlobalUnlock(he);
                SetClipboardData(drop_effect_format(), he as _);
            }
            CloseClipboard();
            if ok {
                Ok(())
            } else {
                Err(t!("не удалось записать в буфер обмена", "could not write to the clipboard").into())
            }
        }
    }

    /// Файлы из буфера обмена и признак «вырезано».
    pub fn clipboard_get() -> Option<(Vec<PathBuf>, bool)> {
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP as u32) == 0 || OpenClipboard(null_mut()) == 0 {
                return None;
            }
            let h = GetClipboardData(CF_HDROP as u32);
            let mut files = Vec::new();
            if !h.is_null() {
                let n = DragQueryFileW(h as _, u32::MAX, null_mut(), 0);
                for i in 0..n {
                    let len = DragQueryFileW(h as _, i, null_mut(), 0) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(h as _, i, buf.as_mut_ptr(), buf.len() as u32);
                    files.push(PathBuf::from(from_wide(&buf)));
                }
            }
            let mut cut = false;
            let he = GetClipboardData(drop_effect_format());
            if !he.is_null() {
                let p = GlobalLock(he as _) as *const u32;
                if !p.is_null() {
                    cut = *p & 2 != 0;
                    GlobalUnlock(he as _);
                }
            }
            CloseClipboard();
            (!files.is_empty()).then_some((files, cut))
        }
    }

    pub fn clipboard_has_files() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) != 0 }
    }

    /// Положение курсора в клиентской области окна (в пикселях).
    pub fn cursor_client_pos(hwnd: isize) -> Option<(i32, i32)> {
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            if GetCursorPos(&mut pt) == 0 || ScreenToClient(hwnd as _, &mut pt) == 0 {
                return None;
            }
        }
        Some((pt.x, pt.y))
    }
}

#[cfg(windows)]
pub use imp::*;

/// Показать файл в Проводнике.
pub fn reveal(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
}
