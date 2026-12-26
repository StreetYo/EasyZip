//! Перетаскивание (OLE drag-and-drop).
//!
//! * Наружу, файлы с диска — объект данных оболочки Windows (как у Проводника).
//! * Наружу, файлы из архива — «виртуальные файлы» (FileGroupDescriptorW + FileContents):
//!   Проводник читает распакованные данные потоком прямо из архива и пишет их сразу на место,
//!   без временной папки. Программам, которые виртуальные файлы не понимают (браузеры,
//!   мессенджеры), отдаётся обычный список файлов — тогда выбранное извлекается во временную папку.
//! * Внутрь — свой приёмник «бросков»: из Проводника архив открывается, папка — открывается;
//!   между панелями файлы перемещаются (с Ctrl — копируются), из архива — извлекаются прямо туда.

use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use easyzip::{Ctx, Job, Selection, StreamItem, StreamSink, journal};
use eframe::egui;
use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, E_FAIL, E_NOTIMPL, FILETIME, HGLOBAL, HWND, OLE_E_ADVISENOTSUPPORTED, POINT,
    POINTL, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
    IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG,
    STATFLAG_NONAME, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_SET,
    TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    RegisterDragDrop, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, DROPFILES, DragQueryFileW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
    HDROP, ILFree, IProgressDialog, PROGDLG_AUTOTIME, PROGDLG_NOMINIMIZE, SHCreateShellItemArrayFromIDLists, SHCreateStdEnumFmtEtc,
    SHDoDragDrop, SHParseDisplayName,
};
use windows::core::{BOOL, GUID, HRESULT, PCWSTR, PWSTR, Ref, implement};

/// CLSID системного окна прогресса.
const CLSID_PROGRESS_DIALOG: GUID = GUID::from_u128(0xF8383852_FCD3_11d1_A6B9_006097DF5BD4);

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn clipboard_format(name: &str) -> u16 {
    let w = wide(std::ffi::OsStr::new(name));
    (unsafe { windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW(w.as_ptr()) }) as u16
}

fn cf_file_group() -> u16 {
    clipboard_format("FileGroupDescriptorW")
}

fn cf_file_contents() -> u16 {
    clipboard_format("FileContents")
}

fn formatetc(cf: u16, tymed: i32, lindex: i32) -> FORMATETC {
    FORMATETC { cfFormat: cf, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex, tymed: tymed as u32 }
}

/// HGLOBAL со структурой DROPFILES — так передаётся список файлов.
fn make_hdrop(paths: &[PathBuf]) -> windows::core::Result<HGLOBAL> {
    let mut list: Vec<u16> = Vec::new();
    for p in paths {
        use std::os::windows::ffi::OsStrExt;
        list.extend(p.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    let header = std::mem::size_of::<DROPFILES>();
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, header + list.len() * 2)?;
        let p = GlobalLock(h) as *mut u8;
        let df = DROPFILES { pFiles: header as u32, pt: POINT { x: 0, y: 0 }, fNC: BOOL(0), fWide: BOOL(1) };
        std::ptr::copy_nonoverlapping(&df as *const _ as *const u8, p, header);
        std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, p.add(header), list.len() * 2);
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

fn filetime(t: Option<std::time::SystemTime>) -> FILETIME {
    let ticks = t
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64 / 100 + 116_444_736_000_000_000)
        .unwrap_or(0);
    FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
}

fn read_hdrop(data: &IDataObject) -> Option<Vec<PathBuf>> {
    unsafe {
        let fmt = formatetc(CF_HDROP.0, TYMED_HGLOBAL.0, -1);
        let mut medium = data.GetData(&fmt).ok()?;
        let hdrop = HDROP(medium.u.hGlobal.0);
        let n = DragQueryFileW(hdrop, u32::MAX, None);
        let mut out = Vec::new();
        for i in 0..n {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, Some(&mut buf));
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        windows::Win32::System::Ole::ReleaseStgMedium(&mut medium);
        Some(out)
    }
}

/// Кто под курсором: наше окно, Проводник или другая программа.
#[derive(PartialEq)]
enum Under {
    Us,
    Explorer,
    Other,
}

fn window_under_cursor() -> Under {
    use windows_sys::Win32::Foundation::{CloseHandle, POINT as SPOINT};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowThreadProcessId, WindowFromPoint};
    unsafe {
        let mut pt = SPOINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return Under::Other;
        }
        let hwnd = WindowFromPoint(pt);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == std::process::id() {
            return Under::Us;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Under::Other;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        let name = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
        if ok && name.ends_with("\\explorer.exe") { Under::Explorer } else { Under::Other }
    }
}

// ================================================================================ файлы с диска

/// Объект данных оболочки для файлов на диске — тот же, что отдаёт Проводник.
unsafe fn shell_data_object(paths: &[PathBuf]) -> Result<(IDataObject, Vec<*const ITEMIDLIST>), String> {
    let mut pidls: Vec<*const ITEMIDLIST> = Vec::new();
    for p in paths {
        let w = wide(p.as_os_str());
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        if unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None) }.is_ok() && !pidl.is_null() {
            pidls.push(pidl);
        }
    }
    if pidls.is_empty() {
        return Err(t!("не удалось подготовить файлы для перетаскивания", "could not prepare the files for dragging").into());
    }
    let data = unsafe {
        SHCreateShellItemArrayFromIDLists(&pidls).and_then(|items| items.BindToHandler::<_, IDataObject>(None, &BHID_DataObject))
    };
    match data {
        Ok(d) => Ok((d, pidls)),
        Err(e) => {
            for p in pidls {
                unsafe { ILFree(Some(p)) };
            }
            Err(e.message())
        }
    }
}

/// Перетащить файлы с диска. Возвращает итоговое действие.
pub fn drag_files(hwnd: isize, paths: &[PathBuf]) -> Result<u32, String> {
    unsafe {
        let (data, pidls) = shell_data_object(paths)?;
        let result = SHDoDragDrop(Some(HWND(hwnd as _)), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
        drop(data);
        for p in pidls {
            ILFree(Some(p));
        }
        result.map(|e| e.0).map_err(|e| e.message())
    }
}

// ================================================================================ архив: поток

enum Msg {
    Begin(String),
    Data(Vec<u8>),
    End,
    Done(Result<(), String>),
}

/// Передаёт распакованные данные из фонового потока через ограниченную очередь.
struct ChannelSink(SyncSender<Msg>);

impl StreamSink for ChannelSink {
    fn begin(&mut self, rel: &str) -> anyhow::Result<()> {
        self.0.send(Msg::Begin(rel.to_string())).map_err(|_| anyhow::anyhow!(t!("получатель закрыт", "the receiver is closed")))
    }
    fn data(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        self.0.send(Msg::Data(buf.to_vec())).map_err(|_| anyhow::anyhow!(t!("получатель закрыт", "the receiver is closed")))
    }
    fn end(&mut self) -> anyhow::Result<()> {
        self.0.send(Msg::End).map_err(|_| anyhow::anyhow!(t!("получатель закрыт", "the receiver is closed")))
    }
}

/// Пароль для перетаскивания из архива.
pub struct DragPassword {
    /// Уже известный пароль.
    pub known: Option<String>,
    /// Среди перетаскиваемого (в том числе внутри папок) есть зашифрованные файлы.
    pub needed: bool,
    /// На каком файле проверять введённый пароль: путь в архиве и размер.
    pub check: Option<(String, u64)>,
    /// Имя архива — для окна пароля.
    pub archive: String,
}

/// Проверить пароль: расшифровать файл `inner` (целиком, со сверкой контрольной суммы; у очень
/// большого — только начало, чего почти всегда хватает, чтобы заметить неверный пароль).
/// `Err(wrong_password())` — не подошёл; другая ошибка — файл не расшифровался по другой причине.
pub fn verify_password(job: &mut dyn Job, inner: &str, size: u64, pw: &str) -> Result<(), String> {
    struct Probe {
        left: u64,
    }
    #[derive(Debug)]
    struct Enough;
    impl std::fmt::Display for Enough {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(t!("проверено", "checked"))
        }
    }
    impl std::error::Error for Enough {}
    impl StreamSink for Probe {
        fn begin(&mut self, _rel: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn data(&mut self, buf: &[u8]) -> anyhow::Result<()> {
            self.left = self.left.saturating_sub(buf.len() as u64);
            if self.left == 0 { Err(Enough.into()) } else { Ok(()) }
        }
        fn end(&mut self) -> anyhow::Result<()> {
            Err(Enough.into())
        }
    }
    const FULL_CHECK: u64 = 64 << 20;
    let base = inner.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    let sel = Selection { paths: vec![inner.to_string()], base };
    let mut probe = Probe { left: if size <= FULL_CHECK { u64::MAX } else { 1 << 20 } };
    let r = match job.stream_selected(&sel, Some(pw), &Ctx::new(), &mut probe) {
        Ok(()) => Ok(()),
        Err(e) if e.chain().any(|c| c.is::<Enough>()) => Ok(()),
        Err(e) => match easyzip::error_kind(&e) {
            Some(easyzip::EzError::WrongPassword | easyzip::EzError::NeedPassword) => Err(wrong_password().into()),
            _ => Err(format!("{e:#}")),
        },
    };
    match &r {
        Ok(()) => journal::info(tf!("Пароль проверен на «{inner}» — подошёл", "Password checked on “{inner}”: correct")),
        Err(e) => journal::warn(tf!("Пароль проверен на «{inner}» — не подошёл: {e}", "Password checked on “{inner}”: rejected: {e}")),
    }
    r
}

pub fn wrong_password() -> &'static str {
    t!("неверный пароль", "wrong password")
}

/// Кнопка мыши ещё нажата — перетаскивание идёт, «броска» не было.
fn still_dragging() -> bool {
    #[cfg(debug_assertions)]
    if super::askpass::test_mode() {
        // Проверки без мыши: «кнопка нажата» — только если так задано.
        return std::env::var_os("EASYZIP_TEST_DRAGGING").is_some();
    }
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    unsafe { [VK_LBUTTON, VK_RBUTTON].iter().any(|&k| GetAsyncKeyState(k as i32) as u16 & 0x8000 != 0) }
}

/// Отмена пользователем — так её понимает Проводник.
fn cancelled_error() -> windows::core::Error {
    windows::Win32::Foundation::ERROR_CANCELLED.to_hresult().into()
}

/// Состояние перетаскивания из архива: архив, выбранное, фоновая распаковка.
pub struct ArchiveDrag {
    job: Option<Box<dyn Job>>,
    sel: Selection,
    password: Option<String>,
    /// Пароль нужен (есть зашифрованные файлы); если он не известен — спросить при «броске».
    needed: bool,
    check: Option<(String, u64)>,
    archive: String,
    /// Окно пароля открыто.
    asking: bool,
    /// Пароль спрошен при «броске» и подошёл — его стоит запомнить.
    entered: bool,
    /// Пароль спрашивали, а пользователь отказался — данные больше не выдаются.
    pub cancelled: bool,
    hwnd: isize,
    plan: Vec<StreamItem>,
    /// Список виртуальных файлов для Проводника (с папками-родителями).
    desc: Vec<Desc>,
    rx: Option<Receiver<Msg>>,
    worker: Option<JoinHandle<Box<dyn Job>>>,
    cancel: Option<Ctx>,
    current: Option<String>,
    /// Номер в плане последнего начатого распаковкой файла.
    last: Option<usize>,
    buf: Vec<u8>,
    buf_pos: usize,
    done: bool,
    /// Для программ без поддержки виртуальных файлов — извлечение во временную папку.
    temp_dest: PathBuf,
    hdrop_files: Option<Vec<PathBuf>>,
    pub error: Option<String>,
    /// Сколько байт уже отдано (для отчёта).
    pub streamed: u64,
}

impl ArchiveDrag {
    fn start(&mut self) {
        let Some(mut job) = self.job.take() else {
            self.error = Some(t!("архив занят", "the archive is busy").into());
            return;
        };
        let (tx, rx) = sync_channel::<Msg>(16);
        let ctx = Ctx::new();
        let (sel, pw, c) = (self.sel.clone(), self.password.clone(), ctx.clone());
        let worker = std::thread::spawn(move || {
            let mut sink = ChannelSink(tx.clone());
            let r = job.stream_selected(&sel, pw.as_deref(), &c, &mut sink).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Done(r));
            job
        });
        self.rx = Some(rx);
        self.worker = Some(worker);
        self.cancel = Some(ctx);
        self.current = None;
        self.last = None;
        self.buf.clear();
        self.buf_pos = 0;
        self.done = false;
    }

    /// Остановить фоновую распаковку и вернуть архив.
    fn stop(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.rx = None; // отправитель получит ошибку и остановится
        if let Some(w) = self.worker.take() {
            if let Ok(job) = w.join() {
                self.job = Some(job);
            }
        }
        self.current = None;
        self.buf.clear();
        self.buf_pos = 0;
    }

    /// Пароль, введённый при «броске» (и подошедший).
    pub fn entered_password(&self) -> Option<String> {
        if self.entered { self.password.clone() } else { None }
    }

    /// Понадобилась ли временная папка (файлы просила программа без поддержки потока).
    pub fn temp_used(&self) -> bool {
        self.hdrop_files.is_some() || self.temp_dest.exists()
    }

    /// Вернуть архив после перетаскивания.
    pub fn finish(&mut self) -> Option<Box<dyn Job>> {
        self.stop();
        self.job.take()
    }

    fn plan_index(&self, rel: &str) -> Option<usize> {
        self.plan.iter().position(|p| !p.is_dir && p.rel == rel)
    }

    fn recv(&mut self) -> Result<Msg, String> {
        let Some(rx) = &self.rx else {
            return Err(t!("распаковка не запущена", "unpacking was not started").into());
        };
        rx.recv().map_err(|_| t!("распаковка прервалась", "unpacking was interrupted").to_string())
    }

    /// Прочитать очередную порцию файла `rel`. 0 — конец файла.
    fn read(&mut self, rel: &str, out: &mut [u8]) -> Result<usize, String> {
        loop {
            if self.current.as_deref() == Some(rel) {
                if self.buf_pos < self.buf.len() {
                    let n = out.len().min(self.buf.len() - self.buf_pos);
                    out[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
                    self.buf_pos += n;
                    self.streamed += n as u64;
                    return Ok(n);
                }
                match self.recv()? {
                    Msg::Data(v) => {
                        self.buf = v;
                        self.buf_pos = 0;
                    }
                    Msg::End => {
                        self.current = None;
                        return Ok(0);
                    }
                    Msg::Begin(r) => {
                        self.last = self.plan_index(&r);
                        self.current = Some(r);
                    }
                    Msg::Done(r) => {
                        self.done = true;
                        r?;
                        return Ok(0);
                    }
                }
                continue;
            }
            // Нужный файл ещё не начат: либо догоняем его, либо (если он уже прошёл) начинаем заново.
            let want = self.plan_index(rel).ok_or(t!("файла нет в выбранном", "the file is not in the selection"))?;
            let behind = self.last.is_some_and(|last| last >= want);
            if self.rx.is_none() || self.done || behind {
                self.stop();
                self.start();
                if self.rx.is_none() {
                    return Err(self.error.clone().unwrap_or_default());
                }
            }
            match self.recv()? {
                Msg::Begin(r) => {
                    self.last = self.plan_index(&r);
                    self.current = Some(r);
                    self.buf.clear();
                    self.buf_pos = 0;
                }
                Msg::Data(_) | Msg::End => {}
                Msg::Done(r) => {
                    self.done = true;
                    r?;
                    return Err(tf!("«{rel}» не найден в архиве", "“{rel}” was not found in the archive"));
                }
            }
        }
    }

    /// Обычный список файлов: извлечь выбранное во временную папку (один раз).
    fn ensure_temp_files(&mut self) -> Option<Vec<PathBuf>> {
        if self.hdrop_files.is_some() {
            return self.hdrop_files.clone();
        }
        self.stop();
        let mut job = self.job.take()?;
        let _ = std::fs::create_dir_all(&self.temp_dest);
        let ctx = Ctx::new();
        let (sel, dest, pw, c) = (self.sel.clone(), self.temp_dest.clone(), self.password.clone(), ctx.clone());
        let handle = std::thread::spawn(move || {
            let r = job.extract_selected(&sel, &dest, pw.as_deref(), &c);
            (job, r)
        });
        let started = Instant::now();
        let mut dialog: Option<IProgressDialog> = None;
        while !handle.is_finished() {
            std::thread::sleep(Duration::from_millis(80));
            if dialog.is_none() && started.elapsed() > Duration::from_millis(400) {
                unsafe {
                    if let Ok(d) = CoCreateInstance::<_, IProgressDialog>(&CLSID_PROGRESS_DIALOG, None, CLSCTX_INPROC_SERVER) {
                        let title =
                            wide(std::ffi::OsStr::new(t!("EasyZip — извлечение из архива", "EasyZip: extracting from an archive")));
                        let _ = d.SetTitle(PCWSTR(title.as_ptr()));
                        let _ = d.StartProgressDialog(Some(HWND(self.hwnd as _)), None, PROGDLG_AUTOTIME | PROGDLG_NOMINIMIZE, None);
                        dialog = Some(d);
                    }
                }
            }
            if let Some(d) = &dialog {
                unsafe {
                    let _ = d.SetProgress64(ctx.progress.done(), ctx.progress.total().max(1));
                    if d.HasUserCancelled().as_bool() {
                        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        }
        if let Some(d) = dialog {
            unsafe {
                let _ = d.StopProgressDialog();
            }
        }
        let (job, r) = handle.join().ok()?;
        self.job = Some(job);
        match r {
            Ok(_) => {
                let tops: Vec<PathBuf> =
                    self.sel.paths.iter().filter_map(|p| self.sel.dest_path(p, &self.temp_dest)).filter(|p| p.exists()).collect();
                self.hdrop_files = Some(tops);
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
        self.hdrop_files.clone()
    }

    fn file_group_descriptor(&self) -> windows::core::Result<HGLOBAL> {
        let count = self.desc.len();
        let size = 4 + count * std::mem::size_of::<FILEDESCRIPTORW>();
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?;
            let p = GlobalLock(h) as *mut u8;
            *(p as *mut u32) = count as u32;
            let fds = p.add(4) as *mut FILEDESCRIPTORW;
            for (k, d) in self.desc.iter().enumerate() {
                let mut name = [0u16; 260];
                for (dst, src) in name.iter_mut().zip(d.name.encode_utf16()) {
                    *dst = src;
                }
                let mut flags = FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0;
                if !d.is_dir {
                    flags |= FD_FILESIZE.0;
                }
                if d.mtime.is_some() {
                    flags |= FD_WRITESTIME.0;
                }
                let fd = FILEDESCRIPTORW {
                    dwFlags: flags as u32,
                    dwFileAttributes: if d.is_dir { 0x10 } else { 0x80 },
                    ftLastWriteTime: filetime(d.mtime),
                    nFileSizeHigh: (d.size >> 32) as u32,
                    nFileSizeLow: d.size as u32,
                    cFileName: name,
                    ..Default::default()
                };
                std::ptr::write_unaligned(fds.add(k), fd);
            }
            let _ = GlobalUnlock(h);
            Ok(h)
        }
    }
}

/// Имя в списке виртуальных файлов: части пути без запрещённых символов, через «\».
fn descriptor_name(rel: &str) -> String {
    easyzip::util::safe_parts(rel).join("\\")
}

/// Запись списка виртуальных файлов.
struct Desc {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: Option<std::time::SystemTime>,
    /// Номер в плане потоковой выдачи (у папок-родителей, которых нет в архиве, — нет).
    plan: Option<usize>,
}

/// Список для Проводника: каждой папке предшествуют её родители (в архиве их может не быть),
/// пути длиннее 259 знаков пропускаются — Проводник их не примет.
fn build_desc(plan: &[StreamItem]) -> Vec<Desc> {
    let mut out: Vec<Desc> = Vec::new();
    let mut dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, it) in plan.iter().enumerate() {
        let name = descriptor_name(&it.rel);
        if name.is_empty() || name.encode_utf16().count() >= 260 {
            continue;
        }
        let parts: Vec<&str> = name.split('\\').collect();
        for k in 1..parts.len() {
            let parent = parts[..k].join("\\");
            if dirs.insert(parent.to_lowercase()) {
                out.push(Desc { name: parent, is_dir: true, size: 0, mtime: None, plan: None });
            }
        }
        if it.is_dir {
            if !dirs.insert(name.to_lowercase()) {
                // Папка уже добавлена как родитель — только уточняем время.
                if let Some(d) = out.iter_mut().find(|d| d.is_dir && d.name.eq_ignore_ascii_case(&name)) {
                    d.mtime = it.mtime;
                    d.plan = Some(i);
                }
                continue;
            }
        }
        out.push(Desc { name, is_dir: it.is_dir, size: it.size, mtime: it.mtime, plan: Some(i) });
    }
    out
}

#[implement(IDataObject)]
struct ArchiveData {
    state: Arc<Mutex<ArchiveDrag>>,
    cf_group: u16,
    cf_contents: u16,
    /// Отдавать ли обычный список файлов: `None` — по тому, что под курсором; для проверок без
    /// мыши — всегда (`Some(true)`) или никогда (`Some(false)`).
    hdrop: Option<bool>,
}

impl ArchiveData {
    fn hdrop_allowed(&self) -> bool {
        // Проводнику — виртуальные файлы (без временной папки); нашему окну данные не нужны;
        // остальным программам — обычный список файлов.
        self.hdrop.unwrap_or_else(|| window_under_cursor() == Under::Other)
    }

    /// Пароль перед выдачей данных. Пока кнопка мыши нажата, получатель только присматривается
    /// к перетаскиваемому: список файлов (`content = false`) отдаётся без пароля, содержимое — нет.
    /// После «броска» пароль спрашивается окном Windows (получатель тем временем ждёт) и сразу
    /// проверяется — до того, как получатель создаст папки и начнёт писать файлы.
    fn password_gate(&self, content: bool) -> windows::core::Result<()> {
        {
            let st = self.state.lock().unwrap();
            if st.cancelled {
                return Err(cancelled_error());
            }
            if !st.needed || st.password.is_some() {
                return Ok(());
            }
            if st.asking {
                return Err(HRESULT(0x8000_000A_u32 as i32).into()); // E_PENDING
            }
        }
        if still_dragging() {
            return if content { Err(DV_E_FORMATETC.into()) } else { Ok(()) };
        }
        let (hwnd, archive) = {
            let mut st = self.state.lock().unwrap();
            st.asking = true;
            (st.hwnd, st.archive.clone())
        };
        journal::info(t!(
            "Перетаскивание: файлы забирают, а они зашифрованы — спрашиваю пароль",
            "Drag: the files are being taken but are encrypted, asking for the password"
        ));
        #[cfg(debug_assertions)]
        eprintln!("drag: asking password (content={content})");
        let mut error: Option<String> = None;
        let result = loop {
            // Окно открыто без блокировки состояния: пока оно ждёт ввода, Windows может
            // обратиться к объекту данных ещё раз.
            let answer = super::askpass::ask(hwnd, &archive, error.as_deref());
            let mut st = self.state.lock().unwrap();
            let Some(pw) = answer else {
                st.cancelled = true;
                journal::info(t!("Пароль не введён — перетаскивание отменено", "No password entered, the drag was cancelled"));
                break Err(cancelled_error());
            };
            st.stop();
            let check = st.check.clone();
            let verdict = match (check, st.job.as_mut()) {
                (Some((inner, size)), Some(job)) => verify_password(job.as_mut(), &inner, size, &pw),
                _ => Ok(()),
            };
            match verdict {
                Ok(()) => {
                    st.password = Some(pw);
                    st.entered = true;
                    break Ok(());
                }
                Err(e) if e == wrong_password() => {
                    error = Some(t!("Пароль не подошёл — попробуйте ещё раз.", "Wrong password, please try again.").into())
                }
                // Зашифрованный файл не расшифровался (у 7z неверный пароль часто выглядит как
                // ошибка данных) — тоже спросить снова, с причиной.
                Err(e) => error = Some(tf!("Пароль не подошёл: {}", "Wrong password: {}", e.chars().take(150).collect::<String>())),
            }
        };
        self.state.lock().unwrap().asking = false;
        result
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for ArchiveData_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let fmt = unsafe { &*pformatetcin };
        if fmt.cfFormat == self.cf_group && fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            self.password_gate(false)?;
            let h = self.state.lock().unwrap().file_group_descriptor()?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: h },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if fmt.cfFormat == self.cf_contents && fmt.tymed & TYMED_ISTREAM.0 as u32 != 0 {
            self.password_gate(true)?;
            let st = self.state.lock().unwrap();
            let Some(d) = usize::try_from(fmt.lindex).ok().and_then(|k| st.desc.get(k)) else {
                return Err(DV_E_LINDEX.into());
            };
            let Some(i) = d.plan.filter(|_| !d.is_dir) else {
                return Err(DV_E_FORMATETC.into());
            };
            let it = st.plan[i].clone();
            drop(st);
            let stream: IStream =
                ArchiveStream { state: self.state.clone(), rel: it.rel.clone(), size: it.size, pos: Mutex::new((0, false)) }.into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(stream)) },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if fmt.cfFormat == CF_HDROP.0 && fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0 && self.hdrop_allowed() {
            self.password_gate(true)?;
            let files = self.state.lock().unwrap().ensure_temp_files().ok_or(windows::core::Error::from(E_FAIL))?;
            let h = make_hdrop(&files)?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: h },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        Err(DV_E_FORMATETC.into())
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        let fmt = unsafe { &*pformatetc };
        let ok = (fmt.cfFormat == self.cf_group && fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0)
            || (fmt.cfFormat == self.cf_contents && fmt.tymed & TYMED_ISTREAM.0 as u32 != 0)
            || (fmt.cfFormat == CF_HDROP.0 && fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0 && self.hdrop_allowed());
        if ok { S_OK } else { DV_E_FORMATETC }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, pformatetcout: *mut FORMATETC) -> HRESULT {
        if !pformatetcout.is_null() {
            unsafe { (*pformatetcout).ptd = std::ptr::null_mut() };
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut formats = vec![formatetc(self.cf_group, TYMED_HGLOBAL.0, -1), formatetc(self.cf_contents, TYMED_ISTREAM.0, -1)];
        if self.hdrop_allowed() {
            formats.push(formatetc(CF_HDROP.0, TYMED_HGLOBAL.0, -1));
        }
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Поток одного файла из архива для Проводника.
#[implement(IStream)]
struct ArchiveStream {
    state: Arc<Mutex<ArchiveDrag>>,
    rel: String,
    size: u64,
    /// (позиция, достигнут конец)
    pos: Mutex<(u64, bool)>,
}

#[allow(non_snake_case)]
impl ISequentialStream_Impl for ArchiveStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let mut pos = self.pos.lock().unwrap();
        let mut filled = 0usize;
        if !pos.1 {
            let mut st = self.state.lock().unwrap();
            // Заполняем буфер целиком: короткое чтение некоторые программы считают концом файла.
            while filled < out.len() {
                match st.read(&self.rel, &mut out[filled..]) {
                    Ok(0) => {
                        pos.1 = true;
                        break;
                    }
                    Ok(n) => filled += n,
                    Err(e) => {
                        st.error = Some(e);
                        if !pcbread.is_null() {
                            unsafe { *pcbread = filled as u32 };
                        }
                        return E_FAIL;
                    }
                }
            }
        }
        pos.0 += filled as u64;
        if !pcbread.is_null() {
            unsafe { *pcbread = filled as u32 };
        }
        S_OK
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

#[allow(non_snake_case)]
impl IStream_Impl for ArchiveStream_Impl {
    fn Seek(&self, dlibmove: i64, dworigin: STREAM_SEEK, plibnewposition: *mut u64) -> windows::core::Result<()> {
        let pos = self.pos.lock().unwrap().0;
        // Перемотка не поддерживается — только узнать текущую позицию.
        let ok = (dworigin == STREAM_SEEK_CUR && dlibmove == 0) || (dworigin == STREAM_SEEK_SET && dlibmove as u64 == pos);
        if !ok {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        if !plibnewposition.is_null() {
            unsafe { *plibnewposition = pos };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, pstm: Ref<IStream>, cb: u64, pcbread: *mut u64, pcbwritten: *mut u64) -> windows::core::Result<()> {
        let target = pstm.ok()?;
        let mut buf = vec![0u8; 1 << 20];
        let (mut read, mut written) = (0u64, 0u64);
        while read < cb {
            let want = (cb - read).min(buf.len() as u64) as u32;
            let mut n = 0u32;
            ISequentialStream_Impl::Read(self, buf.as_mut_ptr() as *mut _, want, &mut n).ok()?;
            if n == 0 {
                break;
            }
            read += n as u64;
            let mut w = 0u32;
            unsafe { target.Write(buf.as_ptr() as *const _, n, Some(&mut w)) }.ok()?;
            written += w as u64;
        }
        unsafe {
            if !pcbread.is_null() {
                *pcbread = read;
            }
            if !pcbwritten.is_null() {
                *pcbwritten = written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        if pstatstg.is_null() {
            return Err(E_FAIL.into());
        }
        let mut name = PWSTR::null();
        if *grfstatflag != STATFLAG_NONAME {
            let file = self.rel.rsplit('/').next().unwrap_or("");
            let w: Vec<u16> = file.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let p = CoTaskMemAlloc(w.len() * 2) as *mut u16;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                    name = PWSTR(p);
                }
            }
        }
        unsafe {
            *pstatstg = STATSTG { pwcsName: name, r#type: STGTY_STREAM.0 as u32, cbSize: self.size, ..Default::default() };
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

fn new_archive_drag(hwnd: isize, job: Box<dyn Job>, sel: Selection, temp_dest: PathBuf, pw: DragPassword) -> ArchiveDrag {
    let plan = job.stream_plan(&sel);
    let desc = build_desc(&plan);
    ArchiveDrag {
        job: Some(job),
        sel,
        password: pw.known,
        needed: pw.needed,
        check: pw.check,
        archive: pw.archive,
        asking: false,
        entered: false,
        cancelled: false,
        hwnd,
        plan,
        desc,
        rx: None,
        worker: None,
        cancel: None,
        current: None,
        last: None,
        buf: Vec::new(),
        buf_pos: 0,
        done: false,
        temp_dest,
        hdrop_files: None,
        error: None,
        streamed: 0,
    }
}

/// Перетащить выбранное из архива. Возвращает состояние (из него забирают архив) и итог.
pub fn drag_from_archive(
    hwnd: isize,
    job: Box<dyn Job>,
    sel: Selection,
    temp_dest: PathBuf,
    pw: DragPassword,
) -> (Arc<Mutex<ArchiveDrag>>, Result<u32, String>) {
    let state = Arc::new(Mutex::new(new_archive_drag(hwnd, job, sel, temp_dest, pw)));
    let data: IDataObject =
        ArchiveData { state: state.clone(), cf_group: cf_file_group(), cf_contents: cf_file_contents(), hdrop: None }.into();
    let r = unsafe { SHDoDragDrop(Some(HWND(hwnd as _)), &data, None, DROPEFFECT_COPY) };
    drop(data);
    (state, r.map(|e| e.0).map_err(|e| e.message()))
}

// ================================================================================ свой приёмник

/// Что произошло при «броске» в наше окно.
pub enum DropEvent {
    /// Из Проводника: файлы и панель, куда бросили.
    External { paths: Vec<PathBuf>, pane: usize },
    /// Из нашей же панели в другую.
    Internal { source: usize, target: usize, copy: bool },
}

/// Общие с окном сведения для приёмника «бросков».
pub struct DropShared {
    pub hwnd: isize,
    pub ppp: f32,
    pub dual: bool,
    pub pane_rects: [egui::Rect; 2],
    pub pane_folder: [bool; 2],
    /// В панели открыт архив: в него можно добавлять.
    pub pane_archive: [bool; 2],
    /// Наше собственное перетаскивание: (панель-источник, из архива ли).
    pub internal: Option<(usize, bool)>,
    pub events: Vec<DropEvent>,
    pub repaint: Option<egui::Context>,
}

impl Default for DropShared {
    fn default() -> Self {
        DropShared {
            hwnd: 0,
            ppp: 1.0,
            dual: false,
            pane_rects: [egui::Rect::NOTHING; 2],
            pane_folder: [false; 2],
            pane_archive: [false; 2],
            internal: None,
            events: Vec::new(),
            repaint: None,
        }
    }
}

impl DropShared {
    fn pane_at(&self, pt: &POINTL) -> Option<usize> {
        use windows_sys::Win32::Foundation::POINT as SPOINT;
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        let mut p = SPOINT { x: pt.x, y: pt.y };
        if unsafe { ScreenToClient(self.hwnd as _, &mut p) } == 0 {
            return None;
        }
        let pos = egui::pos2(p.x as f32 / self.ppp, p.y as f32 / self.ppp);
        (0..if self.dual { 2 } else { 1 }).find(|&i| self.pane_rects[i].contains(pos))
    }

    fn effect(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, has_files: bool) -> DROPEFFECT {
        let pane = self.pane_at(pt);
        match self.internal {
            Some((source, from_archive)) => match pane {
                Some(t) if self.dual && t != source && self.pane_folder[t] => {
                    // Между панелями — перемещение (Ctrl — копирование); из архива — только извлечение.
                    if from_archive || keys.0 & MK_CONTROL.0 != 0 { DROPEFFECT_COPY } else { DROPEFFECT_MOVE }
                }
                // В архив файлы добавляются, исходные остаются.
                Some(t) if self.dual && t != source && self.pane_archive[t] && !from_archive => DROPEFFECT_COPY,
                _ => DROPEFFECT_NONE,
            },
            None if has_files && pane.is_some() => DROPEFFECT_COPY,
            None => DROPEFFECT_NONE,
        }
    }
}

#[implement(IDropTarget)]
struct DropTarget {
    shared: Arc<Mutex<DropShared>>,
    has_files: Mutex<bool>,
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let shared = self.shared.lock().unwrap();
        let has = shared.internal.is_none()
            && pdataobj.as_ref().is_some_and(|d| unsafe { d.QueryGetData(&formatetc(CF_HDROP.0, TYMED_HGLOBAL.0, -1)) } == S_OK);
        *self.has_files.lock().unwrap() = has;
        unsafe { *pdweffect = shared.effect(grfkeystate, pt, has) };
        Ok(())
    }

    fn DragOver(&self, grfkeystate: MODIFIERKEYS_FLAGS, pt: &POINTL, pdweffect: *mut DROPEFFECT) -> windows::core::Result<()> {
        let has = *self.has_files.lock().unwrap();
        unsafe { *pdweffect = self.shared.lock().unwrap().effect(grfkeystate, pt, has) };
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let has = *self.has_files.lock().unwrap();
        let mut shared = self.shared.lock().unwrap();
        let effect = shared.effect(grfkeystate, pt, has);
        unsafe { *pdweffect = effect };
        if effect == DROPEFFECT_NONE {
            return Ok(());
        }
        let pane = shared.pane_at(pt).unwrap_or(0);
        let event = match shared.internal {
            // Своё перетаскивание: данные не читаем — окно само переместит файлы или извлечёт архив.
            Some((source, _)) => Some(DropEvent::Internal { source, target: pane, copy: effect == DROPEFFECT_COPY }),
            None => pdataobj.as_ref().and_then(read_hdrop).map(|paths| DropEvent::External { paths, pane }),
        };
        if let Some(e) = event {
            shared.events.push(e);
            if let Some(r) = &shared.repaint {
                r.request_repaint();
            }
        }
        Ok(())
    }
}

/// Заменить приёмник «бросков» окна на наш.
pub fn register_drop_target(hwnd: isize, shared: Arc<Mutex<DropShared>>) -> Result<IDropTarget, String> {
    let target: IDropTarget = DropTarget { shared, has_files: Mutex::new(false) }.into();
    unsafe {
        let _ = RevokeDragDrop(HWND(hwnd as _));
        RegisterDragDrop(HWND(hwnd as _), &target).map_err(|e| e.message())?;
    }
    Ok(target)
}

// ================================================================================ проверка без мыши

/// Получить у объекта данных архива виртуальные файлы так, как это делает Проводник при «броске»,
/// и записать их в `out`. Возвращает пути записанных файлов.
#[cfg(debug_assertions)]
pub fn probe_virtual(
    hwnd: isize,
    job: Box<dyn Job>,
    sel: Selection,
    temp_dest: PathBuf,
    pw: DragPassword,
    out: &std::path::Path,
    reverse: bool,
) -> (Option<Box<dyn Job>>, Option<String>, Result<Vec<PathBuf>, String>) {
    use std::io::Write;
    let state = Arc::new(Mutex::new(new_archive_drag(hwnd, job, sel, temp_dest, pw)));
    let (cg, cc) = (cf_file_group(), cf_file_contents());
    let data: IDataObject = ArchiveData { state: state.clone(), cf_group: cg, cf_contents: cc, hdrop: Some(false) }.into();
    let result = (|| -> Result<Vec<PathBuf>, String> {
        unsafe {
            let mut m = data.GetData(&formatetc(cg, TYMED_HGLOBAL.0, -1)).map_err(|e| e.message())?;
            let p = GlobalLock(m.u.hGlobal) as *const u8;
            let count = *(p as *const u32) as usize;
            let fds = p.add(4) as *const FILEDESCRIPTORW;
            let mut items = Vec::new();
            for k in 0..count {
                let fd = std::ptr::read_unaligned(fds.add(k));
                let name = fd.cFileName;
                let attrs = fd.dwFileAttributes;
                let len = name.iter().position(|&c| c == 0).unwrap_or(260);
                items.push((String::from_utf16_lossy(&name[..len]), attrs & 0x10 != 0));
            }
            let _ = GlobalUnlock(m.u.hGlobal);
            windows::Win32::System::Ole::ReleaseStgMedium(&mut m);
            let mut written = Vec::new();
            let mut order: Vec<(usize, (String, bool))> = items.into_iter().enumerate().collect();
            if reverse {
                // Папки — как есть, файлы — с конца: проверка перезапуска распаковки.
                order.sort_by_key(|(k, (_, is_dir))| (!*is_dir, if *is_dir { *k as isize } else { -(*k as isize) }));
            }
            for (k, (name, is_dir)) in order {
                let path = out.join(&name);
                if is_dir {
                    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                    continue;
                }
                let mut m = data.GetData(&formatetc(cc, TYMED_ISTREAM.0, k as i32)).map_err(|e| e.message())?;
                let stream = (*m.u.pstm).clone().ok_or(t!("нет потока", "no stream"))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut f = std::fs::File::create(&path).map_err(|e| e.to_string())?;
                let mut buf = vec![0u8; 1 << 20];
                loop {
                    let mut n = 0u32;
                    stream.Read(buf.as_mut_ptr() as *mut _, buf.len() as u32, Some(&mut n)).ok().map_err(|e| e.message())?;
                    if n == 0 {
                        break;
                    }
                    f.write_all(&buf[..n as usize]).map_err(|e| e.to_string())?;
                }
                drop(stream);
                windows::Win32::System::Ole::ReleaseStgMedium(&mut m);
                written.push(path);
            }
            Ok(written)
        }
    })();
    drop(data);
    let (job, entered) = probe_finish(&state);
    (job, entered, result)
}

/// После проверки: вернуть архив и пароль, введённый при «броске».
#[cfg(debug_assertions)]
fn probe_finish(state: &Arc<Mutex<ArchiveDrag>>) -> (Option<Box<dyn Job>>, Option<String>) {
    let mut st = state.lock().unwrap();
    if st.cancelled {
        eprintln!("drag: password cancelled");
    }
    (st.finish(), st.entered_password())
}

/// Проверка без мыши для файлов с диска: что объект данных оболочки отдаёт в CF_HDROP.
#[cfg(debug_assertions)]
pub fn probe_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    unsafe {
        let (data, pidls) = shell_data_object(paths)?;
        let r = read_hdrop(&data).ok_or_else(|| t!("нет CF_HDROP", "no CF_HDROP").to_string());
        drop(data);
        for p in pidls {
            ILFree(Some(p));
        }
        r
    }
}

/// Проверка приёмника без мыши: «бросить» в точку окна (координаты в физических пикселях).
#[cfg(debug_assertions)]
pub fn probe_drop(target: &IDropTarget, hwnd: isize, client: (i32, i32), copy: bool) -> u32 {
    use windows_sys::Win32::Foundation::POINT as SPOINT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    let mut p = SPOINT { x: client.0, y: client.1 };
    unsafe { ClientToScreen(hwnd as _, &mut p) };
    let pt = POINTL { x: p.x, y: p.y };
    let keys = MODIFIERKEYS_FLAGS(if copy { MK_CONTROL.0 } else { 0 });
    let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
    unsafe {
        let _ = target.DragEnter(None, keys, pt, &mut effect);
        let _ = target.DragOver(keys, pt, &mut effect);
        let _ = target.Drop(None, keys, pt, &mut effect);
    }
    effect.0
}

/// Проверка без мыши запасного пути: обычный список файлов (извлечение во временную папку)
/// для программ, которые не понимают виртуальные файлы.
#[cfg(debug_assertions)]
pub fn probe_hdrop(
    hwnd: isize,
    job: Box<dyn Job>,
    sel: Selection,
    temp_dest: PathBuf,
    pw: DragPassword,
) -> (Option<Box<dyn Job>>, Option<String>, Result<Vec<PathBuf>, String>) {
    let state = Arc::new(Mutex::new(new_archive_drag(hwnd, job, sel, temp_dest, pw)));
    let data: IDataObject =
        ArchiveData { state: state.clone(), cf_group: cf_file_group(), cf_contents: cf_file_contents(), hdrop: Some(true) }.into();
    let r = read_hdrop(&data)
        .ok_or_else(|| state.lock().unwrap().error.clone().unwrap_or_else(|| t!("нет CF_HDROP", "no CF_HDROP").into()));
    drop(data);
    let (job, entered) = probe_finish(&state);
    (job, entered, r)
}

/// Проверка без мыши настоящим приёмником оболочки: «бросить» выбранное из архива в папку `dir`
/// тем же кодом Windows, что работает при «броске» в окно Проводника. Возвращает, сколько байт
/// прочитала оболочка и закончила ли она до возврата из `Drop`.
#[cfg(debug_assertions)]
pub fn probe_shell_drop(
    hwnd: isize,
    job: Box<dyn Job>,
    sel: Selection,
    temp_dest: PathBuf,
    pw: DragPassword,
    dir: &std::path::Path,
) -> (Option<Box<dyn Job>>, Option<String>, Result<String, String>) {
    use windows::Win32::System::SystemServices::MK_LBUTTON;
    use windows::Win32::UI::Shell::{BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName};
    let state = Arc::new(Mutex::new(new_archive_drag(hwnd, job, sel, temp_dest, pw)));
    let data: IDataObject =
        ArchiveData { state: state.clone(), cf_group: cf_file_group(), cf_contents: cf_file_contents(), hdrop: Some(false) }.into();
    // Окна ошибок, которые оболочка может открыть в нашем процессе, — записать и закрыть,
    // иначе проверка встанет.
    let watch_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = watch_foreign_dialogs(watch_stop.clone());
    let r = (|| -> Result<String, String> {
        unsafe {
            let w = wide(dir.as_os_str());
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).map_err(|e| e.message())?;
            let target: IDropTarget = item.BindToHandler(None, &BHID_SFUIObject).map_err(|e| e.message())?;
            let pt = POINTL { x: 0, y: 0 };
            let mut effect = DROPEFFECT_COPY;
            target.DragEnter(&data, MK_LBUTTON, pt, &mut effect).map_err(|e| e.message())?;
            let entered = effect.0;
            effect = DROPEFFECT_COPY;
            target.DragOver(MK_LBUTTON, pt, &mut effect).map_err(|e| e.message())?;
            effect = DROPEFFECT_COPY;
            let dropped = target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect);
            eprintln!("shell drop: Drop -> {:?}", dropped.as_ref().map_err(|e| format!("{:#010x} {}", e.code().0, e.message())));
            dropped.map_err(|e| e.message())?;
            let streamed_at_return = state.lock().unwrap().streamed;
            Ok(format!("enter={entered} effect={} streamed_at_return={streamed_at_return}", effect.0))
        }
    })();
    // Если оболочка копирует в фоне — подождать, пока она отпустит объект данных.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let refs = unsafe {
            use windows::core::Interface;
            let raw = data.as_raw();
            let vt = (*(raw as *const *const windows::core::IUnknown_Vtbl)).as_ref().unwrap();
            (vt.AddRef)(raw);
            (vt.Release)(raw)
        };
        if refs <= 1 || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let late = state.lock().unwrap().streamed;
    drop(data);
    watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watcher.join();
    let (job, entered) = probe_finish(&state);
    (job, entered, r.map(|s| format!("{s} streamed_total={late}")))
}

/// Следить за окнами-диалогами нашего процесса (кроме окна пароля): напечатать заголовок
/// и тексты и закрыть.
#[cfg(debug_assertions)]
fn watch_foreign_dialogs(stop: Arc<std::sync::atomic::AtomicBool>) -> JoinHandle<()> {
    use windows_sys::Win32::Foundation::{HWND as SHWND, LPARAM as SLPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    };
    unsafe fn text(h: SHWND) -> String {
        let mut buf = [0u16; 512];
        let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    unsafe fn class(h: SHWND) -> String {
        let mut buf = [0u16; 256];
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    unsafe extern "system" fn each(h: SHWND, lp: SLPARAM) -> i32 {
        let found = unsafe { &mut *(lp as *mut Vec<SHWND>) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        if pid == std::process::id() && unsafe { IsWindowVisible(h) } != 0 && unsafe { class(h) } == "#32770" {
            found.push(h);
        }
        1
    }
    unsafe extern "system" fn child(h: SHWND, lp: SLPARAM) -> i32 {
        let texts = unsafe { &mut *(lp as *mut Vec<String>) };
        let t = unsafe { text(h) };
        if !t.trim().is_empty() {
            texts.push(t);
        }
        1
    }
    std::thread::spawn(move || {
        let mut seen: std::collections::HashSet<usize> = Default::default();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(150));
            let mut found: Vec<SHWND> = Vec::new();
            unsafe { EnumWindows(Some(each), &mut found as *mut _ as SLPARAM) };
            for h in found {
                let title = unsafe { text(h) };
                if title == super::askpass::title() {
                    continue;
                }
                if seen.insert(h as usize) {
                    let mut texts: Vec<String> = Vec::new();
                    unsafe { EnumChildWindows(h, Some(child), &mut texts as *mut _ as SLPARAM) };
                    eprintln!("foreign dialog: «{title}» {texts:?}");
                }
                unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
            }
        }
    })
}
