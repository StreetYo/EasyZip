//! Работа с диском: свободное место, тома, разреженные файлы («выбивание» данных).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

pub fn existing_ancestor(path: &Path) -> PathBuf {
    let mut p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    while !p.exists() {
        match p.parent() {
            Some(parent) => p = parent.to_path_buf(),
            None => break,
        }
    }
    p
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Globalization::{CP_ACP, GetOEMCP, WideCharToMultiByte};
    use windows_sys::Win32::Storage::FileSystem::{
        GetCompressedFileSizeW, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
    };

    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    /// Из WinBase.h.
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x40;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn free_space(path: &Path) -> u64 {
        let mut dir = existing_ancestor(path);
        if dir.is_file() {
            dir.pop();
        }
        let p = wide(&dir);
        let mut avail = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut avail, null_mut(), null_mut()) };
        if ok != 0 { avail } else { 0 }
    }

    pub fn volume_root(path: &Path) -> Option<String> {
        let p = wide(&existing_ancestor(path));
        let mut buf = vec![0u16; 1024];
        let ok = unsafe { GetVolumePathNameW(p.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]).to_lowercase())
    }

    pub fn supports_sparse(path: &Path) -> bool {
        let Some(root) = volume_root(path) else { return false };
        let root = wide(Path::new(&root));
        let mut flags = 0u32;
        let ok = unsafe { GetVolumeInformationW(root.as_ptr(), null_mut(), 0, null_mut(), null_mut(), &mut flags, null_mut(), 0) };
        ok != 0 && flags & FILE_SUPPORTS_SPARSE_FILES != 0
    }

    /// Диск, которому всё равно, в каком порядке читать и писать (SSD). Жёсткие диски, флешки, сеть и
    /// всё, о чём Windows не говорит точно, — нет.
    pub fn random_access_is_cheap(path: &Path) -> bool {
        // Проверки распаковки на жёстком диске там, где его нет.
        #[cfg(debug_assertions)]
        if std::env::var_os("EASYZIP_TEST_SLOW_DISK").is_some() {
            return false;
        }
        let Some(root) = volume_root(path) else { return false };
        let wroot = wide(Path::new(&root));
        if unsafe { GetDriveTypeW(wroot.as_ptr()) } != DRIVE_FIXED || !root.ends_with(":\\") {
            return false;
        }
        // Доступ к данным диска не нужен — только спросить о его свойствах.
        let device = format!("\\\\.\\{}", root.trim_end_matches('\\'));
        let Ok(disk) = OpenOptions::new().access_mode(0).open(device) else { return false };
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut answer: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                disk.as_raw_handle(),
                IOCTL_STORAGE_QUERY_PROPERTY,
                &query as *const _ as *const _,
                std::mem::size_of_val(&query) as u32,
                &mut answer as *mut _ as *mut _,
                std::mem::size_of_val(&answer) as u32,
                &mut ret,
                null_mut(),
            )
        };
        ok != 0 && ret as usize >= std::mem::size_of_val(&answer) && answer.IncursSeekPenalty == 0
    }

    /// Диск этого компьютера, а не сетевая папка.
    pub fn is_local(path: &Path) -> bool {
        let Some(root) = volume_root(path) else { return false };
        matches!(unsafe { GetDriveTypeW(wide(Path::new(&root)).as_ptr()) }, DRIVE_FIXED | DRIVE_REMOVABLE)
    }

    /// Свободная оперативная память.
    pub fn free_memory() -> u64 {
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 { m.ullAvailPhys } else { 1 << 30 }
    }

    /// Обнуляет диапазон файла с освобождением места (файл становится разреженным).
    pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let h = file.as_raw_handle();
        let mut ret = 0u32;
        let ok = unsafe { DeviceIoControl(h, FSCTL_SET_SPARSE, null(), 0, null_mut(), 0, &mut ret, null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let info = FILE_ZERO_DATA_INFORMATION { FileOffset: offset as i64, BeyondFinalZero: (offset + len) as i64 };
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_SET_ZERO_DATA,
                &info as *const _ as *const _,
                std::mem::size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
                null_mut(),
                0,
                &mut ret,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Сколько файл реально занимает на диске (для разреженных — меньше длины).
    pub fn allocated_size(path: &Path) -> u64 {
        let p = wide(path);
        let mut high = 0u32;
        let low = unsafe { GetCompressedFileSizeW(p.as_ptr(), &mut high) };
        if low == u32::MAX && io::Error::last_os_error().raw_os_error() != Some(0) {
            return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        ((high as u64) << 32) | low as u64
    }

    /// Строка в кодовой странице ANSI (так UnRAR принимает пароль).
    pub fn ansi_bytes(s: &str) -> Vec<u8> {
        let w: Vec<u16> = s.encode_utf16().collect();
        if w.is_empty() {
            return Vec::new();
        }
        let n = unsafe { WideCharToMultiByte(CP_ACP, 0, w.as_ptr(), w.len() as i32, null_mut(), 0, null(), null_mut()) };
        if n <= 0 {
            return s.as_bytes().to_vec();
        }
        let mut out = vec![0u8; n as usize];
        unsafe { WideCharToMultiByte(CP_ACP, 0, w.as_ptr(), w.len() as i32, out.as_mut_ptr(), n, null(), null_mut()) };
        out
    }

    pub fn oem_codepage() -> u32 {
        unsafe { GetOEMCP() }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn free_space(_path: &Path) -> u64 {
        u64::MAX / 4
    }
    pub fn volume_root(path: &Path) -> Option<String> {
        Some(existing_ancestor(path).to_string_lossy().into_owned())
    }
    pub fn supports_sparse(_path: &Path) -> bool {
        false
    }
    pub fn free_memory() -> u64 {
        4 << 30
    }
    pub fn random_access_is_cheap(_path: &Path) -> bool {
        true
    }
    pub fn is_local(_path: &Path) -> bool {
        true
    }
    pub fn punch_hole(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, t!("разреженные файлы не поддерживаются", "sparse files are not supported")))
    }
    pub fn allocated_size(path: &Path) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
    pub fn ansi_bytes(s: &str) -> Vec<u8> {
        s.as_bytes().to_vec()
    }
    pub fn oem_codepage() -> u32 {
        437
    }
}

pub use imp::{
    allocated_size, ansi_bytes, free_memory, free_space, is_local, oem_codepage, punch_hole, random_access_is_cheap, supports_sparse,
    volume_root,
};

pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (volume_root(a), volume_root(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Освобождает диапазон в файле по пути (открывает его на запись).
pub fn punch_path(path: &Path, ranges: &[(u64, u64)]) -> io::Result<()> {
    let f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    for &(off, len) in ranges {
        punch_hole(&f, off, len)?;
    }
    Ok(())
}
