//! Окно Windows для пароля архива. Нужно там, где окно программы ответить не может: при
//! перетаскивании Windows ведёт цикл сама, и пароль спрашивается в момент «броска», пока
//! получатель (Проводник) ждёт данные.
//!
//! Цикл сообщений окна — свой: окно программы (winit) в это время не рисуется и на каждый
//! WM_PAINT снова просит перерисовку, так что в обычном цикле окна-диалога WM_PAINT шёл бы
//! непрерывно — и окно пароля не получало бы ни таймеров, ни даже показа на экране.

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, GetSysColorBrush, HDC, InvalidateRect, SetBkMode, SetTextColor, TRANSPARENT, ValidateRect,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateDialogIndirectParamW, DLGTEMPLATE,
    DS_CENTERMOUSE, DS_MODALFRAME, DS_SETFONT, DestroyWindow, DispatchMessageW, EN_CHANGE, ES_AUTOHSCROLL, ES_PASSWORD, GetDlgCtrlID,
    GetDlgItem, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IDCANCEL, IDOK, IsChild, IsDialogMessageW, MSG,
    PostQuitMessage, SW_HIDE, SW_SHOW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_COMMAND, WM_CTLCOLORSTATIC, WM_INITDIALOG, WM_PAINT, WS_BORDER, WS_CAPTION, WS_CHILD, WS_POPUP, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

/// Заголовок окна (по нему окно находят проверки).
pub fn title() -> &'static str {
    t!("EasyZip — пароль архива", "EasyZip: archive password")
}

const ID_TEXT: i32 = 100;
const ID_ERROR: i32 = 101;
const ID_EDIT: i32 = 102;
const ID_SHOW: i32 = 103;

// Из CommCtrl.h / WinUser.h (в windows-sys — в других модулях или вычисляются).
const BST_CHECKED: isize = 1;
const EM_GETPASSWORDCHAR: u32 = 0x00D2;
const EM_SETPASSWORDCHAR: u32 = 0x00CC;
/// DWLP_MSGRESULT, DWLP_DLGPROC, затем DWLP_USER — по размеру указателя каждое.
const DWLP_USER: i32 = 2 * std::mem::size_of::<isize>() as i32;
/// WM_USER + 2: вернуть окно-диалог на экран.
const DM_REPOSITION: u32 = 0x0402;

// Классы стандартных элементов (атомы).
const BUTTON: u16 = 0x0080;
const EDIT: u16 = 0x0081;
const STATIC: u16 = 0x0082;

struct State {
    text: String,
    error: Option<String>,
    result: Option<String>,
    /// Окно закрыто (ОК или «Отмена»).
    done: bool,
    /// Символ, которым скрыт пароль (чтобы вернуть его после «Показать пароль»).
    mask: usize,
    #[cfg(debug_assertions)]
    test: Option<String>,
}

/// Шаблон окна в памяти (DLGTEMPLATE и DLGITEMTEMPLATE подряд).
struct Template(Vec<u16>);

impl Template {
    fn word(&mut self, v: u16) {
        self.0.push(v);
    }
    fn dword(&mut self, v: u32) {
        self.0.push(v as u16);
        self.0.push((v >> 16) as u16);
    }
    fn text(&mut self, s: &str) {
        self.0.extend(s.encode_utf16());
        self.0.push(0);
    }
    fn item(&mut self, style: u32, rect: [i16; 4], id: i32, class: u16) {
        if self.0.len() % 2 != 0 {
            self.0.push(0); // каждый элемент — с границы DWORD
        }
        self.dword(style | WS_CHILD | WS_VISIBLE);
        self.dword(0);
        for v in rect {
            self.word(v as u16);
        }
        self.word(id as u16);
        self.word(0xFFFF);
        self.word(class);
        self.text(""); // тексты ставятся при открытии окна
        self.word(0);
    }
}

fn build_template() -> Vec<u32> {
    let mut t = Template(Vec::new());
    t.dword(WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_MODALFRAME as u32 | DS_SETFONT as u32 | DS_CENTERMOUSE as u32);
    t.dword(0);
    t.word(6);
    for v in [0i16, 0, 260, 112] {
        t.word(v as u16);
    }
    t.word(0); // без меню
    t.word(0); // стандартный класс окна
    t.text(title());
    t.word(9);
    t.text("Segoe UI");
    t.item(0, [10, 8, 240, 26], ID_TEXT, STATIC);
    t.item(WS_BORDER | WS_TABSTOP | ES_PASSWORD as u32 | ES_AUTOHSCROLL as u32, [10, 36, 240, 14], ID_EDIT, EDIT);
    t.item(0, [10, 53, 240, 18], ID_ERROR, STATIC);
    t.item(WS_TABSTOP | BS_AUTOCHECKBOX as u32, [10, 74, 120, 10], ID_SHOW, BUTTON);
    t.item(WS_TABSTOP | BS_DEFPUSHBUTTON as u32, [144, 90, 52, 14], IDOK, BUTTON);
    t.item(WS_TABSTOP | BS_PUSHBUTTON as u32, [200, 90, 52, 14], IDCANCEL, BUTTON);
    // Шаблон должен начинаться с границы DWORD.
    let mut out = vec![0u32; t.0.len().div_ceil(2)];
    unsafe { std::ptr::copy_nonoverlapping(t.0.as_ptr(), out.as_mut_ptr() as *mut u16, t.0.len()) };
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn set_text(hwnd: HWND, s: &str) {
    let w = wide(s);
    unsafe { SetWindowTextW(hwnd, w.as_ptr()) };
}

unsafe fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

/// Длинное имя архива — с многоточием в середине, чтобы окно не разрасталось.
fn short_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= 60 {
        return name.to_string();
    }
    let head: String = chars[..36].iter().collect();
    let tail: String = chars[chars.len() - 20..].iter().collect();
    format!("{head}…{tail}")
}

/// Спросить пароль архива `archive`. `error` — почему спрашиваем снова (неверный пароль).
/// `None` — пользователь отказался.
pub fn ask(owner: isize, archive: &str, error: Option<&str>) -> Option<String> {
    let mut state = State {
        text: tf!(
            "Файлы из архива «{}» защищены паролем.\nВведите пароль, чтобы их получить:",
            "Files in the archive “{}” are password-protected.\nEnter the password to get them:",
            short_name(archive)
        ),
        error: error.map(str::to_string),
        result: None,
        done: false,
        mask: 0,
        #[cfg(debug_assertions)]
        test: None,
    };
    let template = build_template();
    let owner = owner as HWND;
    unsafe {
        let dialog = CreateDialogIndirectParamW(
            GetModuleHandleW(std::ptr::null()),
            template.as_ptr() as *const DLGTEMPLATE,
            owner,
            Some(dialog_proc),
            &mut state as *mut State as LPARAM,
        );
        if dialog.is_null() {
            return None;
        }
        // Как у модального окна: окно программы недоступно, пока не ответят.
        let disabled = !owner.is_null() && IsWindowEnabled(owner) != 0;
        if disabled {
            EnableWindow(owner, 0);
        }
        // По центру курсора (там, куда бросили), но целиком на экране.
        SendMessageW(dialog, DM_REPOSITION, 0, 0);
        ShowWindow(dialog, SW_SHOW);
        let mut msg: MSG = std::mem::zeroed();
        while !state.done {
            match GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) {
                0 => {
                    PostQuitMessage(msg.wParam as i32); // программу закрывают — вернуть WM_QUIT циклу программы
                    break;
                }
                -1 => break,
                _ => {}
            }
            if msg.message == WM_PAINT && msg.hwnd != dialog && IsChild(dialog, msg.hwnd) == 0 {
                // Окно программы дорисуется после «броска».
                ValidateRect(msg.hwnd, std::ptr::null());
                continue;
            }
            if IsDialogMessageW(dialog, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Сначала вернуть окну программы доступность — тогда активным станет оно.
        if disabled {
            EnableWindow(owner, 1);
        }
        DestroyWindow(dialog);
    }
    state.result
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    unsafe {
        match msg {
            WM_INITDIALOG => {
                SetWindowLongPtrW(hwnd, DWLP_USER, lp);
                let st = &mut *(lp as *mut State);
                set_text(GetDlgItem(hwnd, ID_TEXT), &st.text);
                set_text(GetDlgItem(hwnd, ID_SHOW), t!("Показать пароль", "Show password"));
                set_text(GetDlgItem(hwnd, IDOK), t!("ОК", "OK"));
                set_text(GetDlgItem(hwnd, IDCANCEL), t!("Отмена", "Cancel"));
                let err = GetDlgItem(hwnd, ID_ERROR);
                match &st.error {
                    Some(e) => set_text(err, e),
                    None => {
                        ShowWindow(err, SW_HIDE);
                    }
                }
                let edit = GetDlgItem(hwnd, ID_EDIT);
                st.mask = SendMessageW(edit, EM_GETPASSWORDCHAR, 0, 0) as usize;
                EnableWindow(GetDlgItem(hwnd, IDOK), 0);
                SetFocus(edit);
                #[cfg(debug_assertions)]
                if test::start(hwnd, st) {
                    return 0;
                }
                SetForegroundWindow(hwnd);
                0 // фокус поставлен сам
            }
            WM_COMMAND => {
                let st = &mut *(GetWindowLongPtrW(hwnd, DWLP_USER) as *mut State);
                let (id, code) = ((wp & 0xFFFF) as i32, ((wp >> 16) & 0xFFFF) as u32);
                let edit = GetDlgItem(hwnd, ID_EDIT);
                match id {
                    IDOK => {
                        // Enter срабатывает и при погашенной кнопке — пустой пароль не принимаем.
                        let text = get_text(edit);
                        if !text.is_empty() {
                            st.result = Some(text);
                            st.done = true;
                        }
                    }
                    IDCANCEL => st.done = true,
                    ID_EDIT if code == EN_CHANGE => {
                        EnableWindow(GetDlgItem(hwnd, IDOK), (GetWindowTextLengthW(edit) > 0) as i32);
                    }
                    ID_SHOW if code == BN_CLICKED => {
                        let shown = SendMessageW(GetDlgItem(hwnd, ID_SHOW), BM_GETCHECK, 0, 0) == BST_CHECKED;
                        SendMessageW(edit, EM_SETPASSWORDCHAR, if shown { 0 } else { st.mask }, 0);
                        InvalidateRect(edit, std::ptr::null(), 1);
                        SetFocus(edit);
                    }
                    _ => return 0,
                }
                1
            }
            // Сообщение о неверном пароле — красным.
            WM_CTLCOLORSTATIC if GetDlgCtrlID(lp as HWND) == ID_ERROR => {
                let hdc = wp as HDC;
                SetTextColor(hdc, 0x001C_2BC4); // RGB(196, 43, 28)
                SetBkMode(hdc, TRANSPARENT as _);
                GetSysColorBrush(COLOR_BTNFACE) as isize
            }
            #[cfg(debug_assertions)]
            windows_sys::Win32::UI::WindowsAndMessaging::WM_TIMER => {
                test::answer(hwnd, &mut *(GetWindowLongPtrW(hwnd, DWLP_USER) as *mut State));
                1
            }
            _ => 0,
        }
    }
}

/// Проверки без мыши и клавиатуры: `EASYZIP_TEST_ASKPASS="неверный,верный"` — ответы по
/// очереди («cancel» — «Отмена»; ответы кончились — тоже «Отмена»); окно заполняется
/// сообщениями самому себе через `EASYZIP_TEST_ASKPASS_DELAY` мс (по умолчанию 50).
#[cfg(debug_assertions)]
mod test {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, PostMessageW, SetTimer};

    static ANSWERS: Mutex<Option<VecDeque<String>>> = Mutex::new(None);

    pub fn enabled() -> bool {
        std::env::var_os("EASYZIP_TEST_ASKPASS").is_some()
    }

    pub(super) fn start(hwnd: HWND, st: &mut State) -> bool {
        let Ok(list) = std::env::var("EASYZIP_TEST_ASKPASS") else { return false };
        let mut q = ANSWERS.lock().unwrap();
        let q = q.get_or_insert_with(|| list.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect());
        st.test = Some(q.pop_front().unwrap_or_else(|| "cancel".into()));
        eprintln!("askpass: shown error={:?} text={:?}", st.error, st.text);
        let delay = std::env::var("EASYZIP_TEST_ASKPASS_DELAY").ok().and_then(|v| v.parse().ok()).unwrap_or(50);
        unsafe { SetTimer(hwnd, 1, delay, None) };
        true
    }

    pub(super) fn answer(hwnd: HWND, st: &mut State) {
        unsafe {
            KillTimer(hwnd, 1);
            match st.test.take().as_deref() {
                Some("cancel") | None => {
                    eprintln!("askpass: cancel");
                    PostMessageW(hwnd, WM_COMMAND, IDCANCEL as usize, 0);
                }
                Some(pw) => {
                    eprintln!("askpass: typed {} chars", pw.chars().count());
                    set_text(GetDlgItem(hwnd, ID_EDIT), pw);
                    let ok = GetDlgItem(hwnd, IDOK);
                    PostMessageW(hwnd, WM_COMMAND, (IDOK as u32 | (BN_CLICKED << 16)) as usize, ok as LPARAM);
                }
            }
        }
    }
}

/// В проверках без мыши: считать кнопки мыши отпущенными (идёт «бросок»).
#[cfg(debug_assertions)]
pub fn test_mode() -> bool {
    test::enabled()
}
