//! Окно без стандартного заголовка: его место занимают вкладки, а всё остальное остаётся
//! системным — тень и скругление, изменение размера, прилипание к краям, перетаскивание за
//! полосу вкладок, двойной щелчок, раскладки Windows 11 над кнопкой «Развернуть», меню окна.
//!
//! Окно по-прежнему «с рамкой», но своя оконная процедура (перед процедурой winit) отдаёт место
//! заголовка программе и отвечает Windows, что под курсором: заголовок, кнопка или содержимое.

use std::sync::Mutex;

use eframe::egui;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BLACKNESS, GetMonitorInfoW, HDC, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PatBlt, RDW_ERASE, RDW_ERASENOW,
    RDW_INVALIDATE, RedrawWindow, ScreenToClient,
};
use windows_sys::Win32::UI::Controls::MARGINS;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::Shell::{
    ABM_GETAUTOHIDEBAREX, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, DefSubclassProc, SHAppBarMessage, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Что сейчас нарисовано в полосе вкладок (в пикселях окна).
struct Chrome {
    ctx: Option<egui::Context>,
    title_h: i32,
    /// Места, которые достаются программе, а не «заголовку»: вкладки, кнопки, меню и окна поверх.
    holes: Vec<[i32; 4]>,
    /// Свернуть, развернуть, закрыть. Их ведёт Windows, а не egui: они работают и тогда, когда
    /// поверх открыто окно распаковки, а над «Развернуть» появляются раскладки Windows 11.
    buttons: [[i32; 4]; 3],
    hover: Option<usize>,
    down: Option<usize>,
}

static CHROME: Mutex<Chrome> =
    Mutex::new(Chrome { ctx: None, title_h: 0, holes: Vec::new(), buttons: [[0; 4]; 3], hover: None, down: None });

/// Что Windows думает о кнопке под курсором — в том же порядке, что и `Chrome::buttons`.
const HITS: [u32; 3] = [HTMINBUTTON, HTMAXBUTTON, HTCLOSE];

fn button_of(hit: WPARAM) -> Option<usize> {
    HITS.iter().position(|h| *h as WPARAM == hit)
}

fn chrome() -> std::sync::MutexGuard<'static, Chrome> {
    CHROME.lock().unwrap_or_else(|e| e.into_inner())
}

fn inside(r: &[i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

/// Убрать стандартный заголовок. Возвращает `false`, если не вышло, — тогда он остаётся.
pub fn install(hwnd: isize, ctx: &egui::Context) -> bool {
    chrome().ctx = Some(ctx.clone());
    unsafe {
        if SetWindowSubclass(hwnd as HWND, Some(proc), 1, 0) == 0 {
            return false;
        }
        let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(hwnd as HWND, std::ptr::null_mut(), 0, 0, 0, 0, flags);
    }
    true
}

/// Подложить под окно размытый рабочий стол («акрил», как у меню «Пуск») или убрать его.
/// Возвращает `false`, если Windows так не умеет (до Windows 11 22H2).
pub fn blur_behind(hwnd: isize, on: bool) -> bool {
    let kind = if on { DWMSBT_TRANSIENTWINDOW } else { DWMSBT_NONE };
    let ptr = (&raw const kind).cast();
    // Размытие рисуется там, где рамка окна: на время стекла она занимает его целиком.
    let m = if on { -1 } else { 0 };
    let all = MARGINS { cxLeftWidth: m, cxRightWidth: m, cyTopHeight: m, cyBottomHeight: m };
    unsafe {
        DwmSetWindowAttribute(hwnd as HWND, DWMWA_SYSTEMBACKDROP_TYPE as u32, ptr, size_of_val(&kind) as u32) == 0
            && DwmExtendFrameIntoClientArea(hwnd as HWND, &all) == 0
            && RedrawWindow(hwnd as HWND, std::ptr::null(), std::ptr::null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_ERASENOW) != 0
    }
}

/// Сообщить, где в этом кадре нарисованы полоса вкладок и её кнопки.
pub fn layout(ppp: f32, title_h: f32, holes: &[egui::Rect], buttons: [egui::Rect; 3]) {
    let px = |r: &egui::Rect| [r.left(), r.top(), r.right(), r.bottom()].map(|v| (v * ppp).round() as i32);
    let mut c = chrome();
    c.title_h = (title_h * ppp).round() as i32;
    c.holes = holes.iter().map(px).collect();
    c.buttons = buttons.each_ref().map(px);
}

/// Кнопка окна под курсором и нажата ли она.
pub fn hovered_button() -> Option<(usize, bool)> {
    let c = chrome();
    c.hover.map(|i| (i, c.down == Some(i)))
}

/// Высота верхней рамки, которой Windows выносит развёрнутое окно за край экрана.
unsafe fn frame_height(hwnd: HWND) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// Панель задач прячется сама — оставить у её края полоску, чтобы её можно было вызвать мышью.
unsafe fn leave_autohide_gap(hwnd: HWND, r: &mut RECT) {
    unsafe {
        let mut bar: APPBARDATA = std::mem::zeroed();
        bar.cbSize = size_of::<APPBARDATA>() as u32;
        if SHAppBarMessage(ABM_GETSTATE, &mut bar) as u32 & ABS_AUTOHIDE == 0 {
            return;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
            return;
        }
        for (edge, side) in [(0u32, &mut r.left), (1, &mut r.top), (2, &mut r.right), (3, &mut r.bottom)] {
            bar.uEdge = edge;
            bar.rc = mi.rcMonitor;
            if SHAppBarMessage(ABM_GETAUTOHIDEBAREX, &mut bar) != 0 {
                *side += if edge < 2 { 2 } else { -2 };
            }
        }
    }
}

/// Меню окна (правая кнопка на полосе вкладок).
unsafe fn system_menu(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let menu = GetSystemMenu(hwnd, 0);
        if menu.is_null() {
            return;
        }
        let zoomed = IsZoomed(hwnd) != 0;
        let set = |id: u32, on: bool| {
            EnableMenuItem(menu, id, MF_BYCOMMAND | if on { MF_ENABLED } else { MF_GRAYED });
        };
        set(SC_RESTORE, zoomed);
        set(SC_MOVE, !zoomed);
        set(SC_SIZE, !zoomed);
        set(SC_MAXIMIZE, !zoomed);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, hwnd, std::ptr::null());
        if cmd != 0 {
            PostMessageW(hwnd, WM_SYSCOMMAND, cmd as WPARAM, 0);
        }
    }
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp & 0xFFFF) as u16 as i16 as i32, ((lp >> 16) & 0xFFFF) as u16 as i16 as i32)
}

/// Отметить кнопку под курсором (и нажатую) и перерисовать, если это изменилось.
fn set_buttons(hover: Option<usize>, press: bool) {
    let repaint = {
        let mut c = chrome();
        let down = if press { hover } else { c.down.filter(|_| hover.is_some()) };
        if c.hover == hover && c.down == down {
            return;
        }
        (c.hover, c.down) = (hover, down);
        c.ctx.clone()
    };
    if let Some(ctx) = repaint {
        ctx.request_repaint();
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCALCSIZE if wp != 0 => {
                let top = (*(lp as *const NCCALCSIZE_PARAMS)).rgrc[0].top;
                let r = DefSubclassProc(hwnd, msg, wp, lp);
                if r != 0 {
                    return r;
                }
                // Боковые и нижняя рамки — как обычно, а место заголовка отдаётся программе.
                let rect = &mut (*(lp as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                rect.top = top;
                if IsZoomed(hwnd) != 0 {
                    rect.top += frame_height(hwnd);
                    leave_autohide_gap(hwnd, rect);
                }
                0
            }
            // Собственная подложка окна: чёрное под рамкой Windows считает прозрачным, иначе
            // вместо рабочего стола под стеклом был бы белый лист.
            WM_ERASEBKGND => {
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut r);
                PatBlt(wp as HDC, 0, 0, r.right, r.bottom, BLACKNESS);
                1
            }
            WM_NCHITTEST => {
                let hit = DefSubclassProc(hwnd, msg, wp, lp);
                if hit != HTCLIENT as LRESULT {
                    return hit;
                }
                let (x, y) = point(lp);
                let mut p = POINT { x, y };
                ScreenToClient(hwnd, &mut p);
                let c = chrome();
                let edge = GetSystemMetricsForDpi(SM_CYSIZEFRAME, GetDpiForWindow(hwnd));
                let hit = if IsZoomed(hwnd) == 0 && p.y < edge {
                    HTTOP
                } else if let Some(i) = c.buttons.iter().position(|b| inside(b, p.x, p.y)) {
                    HITS[i]
                } else if p.y < c.title_h && !c.holes.iter().any(|h| inside(h, p.x, p.y)) {
                    HTCAPTION
                } else {
                    HTCLIENT
                };
                hit as LRESULT
            }
            WM_NCMOUSEMOVE => {
                let over = button_of(wp);
                if over.is_some() {
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut t);
                }
                set_buttons(over, false);
                DefSubclassProc(hwnd, msg, wp, lp)
            }
            WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
                set_buttons(None, false);
                DefSubclassProc(hwnd, msg, wp, lp)
            }
            // Кнопки рисуем и нажимаем сами: стандартная обработка нарисовала бы старые.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if button_of(wp).is_some() => {
                set_buttons(button_of(wp), true);
                0
            }
            WM_NCLBUTTONUP if button_of(wp).is_some() => {
                let pressed = chrome().down.take();
                if pressed.is_some() && pressed == button_of(wp) {
                    let cmd = match pressed {
                        Some(0) => SC_MINIMIZE,
                        Some(1) if IsZoomed(hwnd) != 0 => SC_RESTORE,
                        Some(1) => SC_MAXIMIZE,
                        _ => SC_CLOSE,
                    };
                    PostMessageW(hwnd, WM_SYSCOMMAND, cmd as WPARAM, 0);
                    set_buttons(None, false);
                }
                0
            }
            WM_NCRBUTTONUP if wp == HTCAPTION as WPARAM => {
                let (x, y) = point(lp);
                system_menu(hwnd, x, y);
                0
            }
            _ => DefSubclassProc(hwnd, msg, wp, lp),
        }
    }
}

/// Для проверки без мыши: нажать и отпустить кнопку окна и сообщить, в каком состоянии окно.
#[cfg(debug_assertions)]
pub fn probe_press(hwnd: isize, button: usize) {
    let h = hwnd as HWND;
    unsafe {
        SendMessageW(h, WM_NCLBUTTONDOWN, HITS[button] as WPARAM, 0);
        SendMessageW(h, WM_NCLBUTTONUP, HITS[button] as WPARAM, 0);
    }
    std::thread::spawn(move || unsafe {
        std::thread::sleep(std::time::Duration::from_millis(400));
        eprintln!("window: minimized={} maximized={}", IsIconic(hwnd as HWND), IsZoomed(hwnd as HWND));
    });
}

/// Для проверки без мыши: что Windows увидит в этой точке окна (в пикселях содержимого).
#[cfg(debug_assertions)]
pub fn probe_hit(hwnd: isize, x: i32, y: i32) -> u32 {
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    let mut p = POINT { x, y };
    unsafe {
        ClientToScreen(hwnd as HWND, &mut p);
        let lp = ((p.y as u16 as u32) << 16 | p.x as u16 as u32) as LPARAM;
        SendMessageW(hwnd as HWND, WM_NCHITTEST, 0, lp) as u32
    }
}
