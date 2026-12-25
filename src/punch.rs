//! Потоковое чтение с освобождением прочитанного: всё, что декодер уже прочитал
//! (с небольшим отставанием), «выбивается» из файла архива.

use std::fs::File;
use std::io::{self, Read};
use std::sync::Arc;

use crate::Progress;
use crate::space;

/// Отставание: столько последних прочитанных байт не освобождаем.
const LAG: u64 = 16 << 20;
/// Освобождаем порциями не меньше этой.
const STEP: u64 = 32 << 20;

pub struct PunchReader {
    file: File,
    pos: u64,
    punched: u64,
    enabled: bool,
    progress: Arc<Progress>,
    /// Учитывать прочитанные (сжатые) байты как прогресс.
    count_input: bool,
}

impl PunchReader {
    pub fn new(file: File, enabled: bool, progress: Arc<Progress>, count_input: bool) -> Self {
        Self { file, pos: 0, punched: 0, enabled, progress, count_input }
    }

    /// Сколько байт освободить в запасе на отставание (для расчёта места).
    pub const fn lag() -> u64 {
        LAG + STEP
    }
}

impl Read for PunchReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        if self.count_input {
            self.progress.add(n as u64);
        }
        if self.enabled && self.pos > self.punched + LAG + STEP {
            let to = self.pos - LAG;
            space::punch_hole(&self.file, self.punched, to - self.punched)?;
            self.progress.add_freed(to - self.punched);
            self.punched = to;
        }
        Ok(n)
    }
}
