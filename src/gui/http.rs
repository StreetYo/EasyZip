//! Загрузка по HTTPS средствами Windows (WinHTTP): прокси и сертификаты — системные.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void) -> Result<Handle, String> {
        if h.is_null() { Err(failure()) } else { Ok(Handle(h)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn failure() -> String {
    let code = unsafe { GetLastError() };
    match code {
        ERROR_WINHTTP_NAME_NOT_RESOLVED | ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_TIMEOUT | ERROR_WINHTTP_CONNECTION_ERROR => {
            tf!("нет связи с сервером (код {code})", "no connection to the server (code {code})")
        }
        ERROR_WINHTTP_SECURE_FAILURE => t!("защищённое соединение не установлено", "could not establish a secure connection").into(),
        _ => tf!("ошибка загрузки (код {code})", "download error (code {code})"),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Адрес: защищён ли, узел, порт и путь. Без HTTPS — только в проверках отладочной сборки.
fn split(url: &str) -> Option<(bool, &str, u16, &str)> {
    let (secure, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None if cfg!(debug_assertions) => (false, url.strip_prefix("http://127.0.0.1").map(|_| &url["http://".len()..])?),
        None => return None,
    };
    let (host, path) = rest.split_at(rest.find('/')?);
    match host.split_once(':') {
        Some((h, p)) => Some((secure, h, p.parse().ok()?, path)),
        None => Some((secure, host, if secure { 443 } else { 80 }, path)),
    }
}

/// Скачать `url`, отдавая данные частями. Возвращает код ответа; тело отдаётся только при 200.
pub fn get(url: &str, cancel: &AtomicBool, mut sink: impl FnMut(&[u8]) -> Result<(), String>) -> Result<u32, String> {
    let (secure, host, port, path) = split(url).ok_or_else(|| tf!("неверный адрес {url}", "invalid address {url}"))?;
    let agent = wide(concat!("EasyZip/", env!("CARGO_PKG_VERSION")));
    unsafe {
        let session = Handle::new(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
        let connect = Handle::new(WinHttpConnect(session.0, wide(host).as_ptr(), port, 0))?;
        let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
        let (verb, path) = (wide("GET"), wide(path));
        let request = Handle::new(WinHttpOpenRequest(connect.0, verb.as_ptr(), path.as_ptr(), null(), null(), null(), flags))?;
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(request.0, null_mut()) == 0 {
            return Err(failure());
        }
        let (mut status, mut len) = (0u32, 4u32);
        let query = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        if WinHttpQueryHeaders(request.0, query, null(), (&raw mut status).cast(), &mut len, null_mut()) == 0 {
            return Err(failure());
        }
        if status != 200 {
            return Ok(status);
        }
        let mut buf = vec![0u8; 64 << 10];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(t!("остановлено", "stopped").into());
            }
            let mut n = 0u32;
            if WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n) == 0 {
                return Err(failure());
            }
            if n == 0 {
                return Ok(status);
            }
            sink(&buf[..n as usize])?;
        }
    }
}
