//! Куда пришёлся «бросок»: папка, которую показывает Проводник (или рабочий стол) под курсором.
//! Нужно, потому что файлы туда кладёт сам EasyZip — а если они закрыты, сначала спросив пароль.
//!
//! Открытую папку сообщает окно Проводника, а имя папки, над которой отпустили кнопку, —
//! подсказка перетаскивания («Копировать в …»). Если они не сходятся однозначно, папка
//! считается неизвестной: лучше спросить, чем распаковать не туда.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    GPFIDL_DEFAULT, IFolderView, ILFree, IPersistFolder2, IShellBrowser, IShellWindows, SHGetNameFromIDList, SHGetPathFromIDListEx,
    SID_STopLevelBrowser, SIGDN_NORMALDISPLAY, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows,
};
use windows::core::Interface;

use super::dnd::{Under, window_under_cursor};

/// Где отпустили кнопку мыши.
#[derive(Clone, Debug)]
pub struct Landing {
    pub window: isize,
    pub under: Under,
    /// Имя папки из подсказки Проводника «Копировать в …».
    pub name: Option<String>,
    /// Проверки без мыши задают папку сами.
    #[cfg(debug_assertions)]
    pub fixed: Option<PathBuf>,
}

/// Что известно о месте «броска».
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Folder(PathBuf),
    /// Проводник, но какая именно папка — не ясно (дерево папок, ярлык). Рядом — открытая в окне.
    Unclear(Option<PathBuf>),
    /// Другая программа: ей файлы можно отдать только ещё одним перетаскиванием.
    Program,
}

impl Landing {
    pub fn here(name: Option<String>) -> Self {
        let (under, window) = window_under_cursor();
        Landing {
            window,
            under,
            name,
            #[cfg(debug_assertions)]
            fixed: None,
        }
    }

    pub fn ours(&self) -> bool {
        #[cfg(debug_assertions)]
        if self.fixed.is_some() {
            return false;
        }
        self.under == Under::Us
    }

    pub fn place(&self) -> Place {
        #[cfg(debug_assertions)]
        if let Some(dir) = &self.fixed {
            return Place::Folder(dir.clone());
        }
        if self.under != Under::Explorer {
            return Place::Program;
        }
        let Some((folder, title)) = open_folder(self.window) else { return Place::Unclear(None) };
        match self.name.as_deref().and_then(|n| target(&folder, &title, n)) {
            Some(dir) => Place::Folder(dir),
            None => Place::Unclear(Some(folder)),
        }
    }
}

/// Папка с именем `name`: сама открытая папка `folder` (в Проводнике она называется `title`)
/// или папка в ней.
fn target(folder: &Path, title: &str, name: &str) -> Option<PathBuf> {
    let inside = Some(folder.join(name)).filter(|p| p.parent() == Some(folder) && p.is_dir());
    match (title == name, inside) {
        (true, None) => Some(folder.to_path_buf()),
        (false, Some(p)) => Some(p),
        _ => None,
    }
}

/// Папка, открытая в списке файлов, которому принадлежит окно `window`, и её название.
/// Проводник спрашивается из отдельного потока: если он завис, EasyZip ждать не будет.
fn open_folder(window: isize) -> Option<(PathBuf, String)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || unsafe {
        // Именно STA: окно списка Проводник потокам MTA не сообщает (RPC_E_CANTCALLOUT_ININPUTSYNCCALL).
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let _ = tx.send(find_view(HWND(window as _)));
        if init {
            CoUninitialize();
        }
    });
    rx.recv_timeout(Duration::from_secs(3)).ok().flatten()
}

unsafe fn find_view(window: HWND) -> Option<(PathBuf, String)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsChild;
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
        let mut hwnd = 0;
        let desktop = windows.FindWindowSW(&VARIANT::from(0i32), &VARIANT::default(), SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH).ok();
        // У каждой вкладки Проводника — своя запись и свой список файлов.
        let open = (0..windows.Count().unwrap_or(0)).filter_map(|i| windows.Item(&VARIANT::from(i)).ok());
        open.chain(desktop).find_map(|w| {
            let browser: IShellBrowser = w.cast::<IServiceProvider>().ok()?.QueryService(&SID_STopLevelBrowser).ok()?;
            let view = browser.QueryActiveShellView().ok()?;
            let list = view.GetWindow().ok()?;
            if list != window && IsChild(list.0, window.0) == 0 {
                return None;
            }
            let folder: IPersistFolder2 = view.cast::<IFolderView>().ok()?.GetFolder().ok()?;
            let pidl = folder.GetCurFolder().ok()?;
            let mut buf = vec![0u16; 32768];
            let has_path = SHGetPathFromIDListEx(pidl, &mut buf, GPFIDL_DEFAULT).as_bool();
            let title = SHGetNameFromIDList(pidl, SIGDN_NORMALDISPLAY).ok().map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as _));
                s
            });
            ILFree(Some(pidl));
            let len = buf.iter().position(|&c| c == 0)?;
            (has_path && len > 0).then(|| {
                use std::os::windows::ffi::OsStringExt;
                (std::ffi::OsString::from_wide(&buf[..len]).into(), title.unwrap_or_default())
            })
        })
    }
}

/// Проверка: что EasyZip понял бы, если бы «бросок» пришёлся в окно `window` с подсказкой `name`.
#[cfg(debug_assertions)]
pub fn probe(window: isize, name: &str) -> Place {
    Landing { window, under: Under::Explorer, name: Some(name.into()), fixed: None }.place()
}
