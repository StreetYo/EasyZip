//! Работа в несколько потоков: сколько их брать, раздача заданий и запись мелких файлов.
//!
//! Только для распаковки, при которой архив остаётся цел. Режимы, освобождающие место по ходу
//! дела, идут по одному файлу: там каждый файл должен оказаться на диске раньше, чем исчезнет
//! его кусок архива.

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Condvar, Mutex};
use std::time::SystemTime;

use anyhow::Result;

use crate::{Ctx, space, util};

/// Больше потоков не ускоряют: дальше всё упирается в диск и проверку файлов антивирусом.
const MAX: usize = 8;
/// Столько мелких файлов может ждать записи (каждый — не больше `util::SMALL`).
const QUEUE: usize = 48;

/// Сколько файлов обрабатывать одновременно, если архив лежит в `from`, а файлы пишутся в `to`.
/// На жёстком диске и флешке параллельная работа только гоняла бы головку — там один поток.
pub fn count(from: &Path, to: &Path) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cpus < 2 || !space::random_access_is_cheap(from) || !space::random_access_is_cheap(to) {
        return 1;
    }
    cpus.min(MAX)
}

/// Выполнить `work(0..count)` в `threads` потоков. `init` создаёт то, что у каждого потока своё.
/// После первой ошибки остальные потоки останавливаются; возвращается она.
pub fn each<S>(
    threads: usize,
    count: usize,
    ctx: &Ctx,
    init: impl Fn() -> Result<S> + Sync,
    work: impl Fn(&mut S, usize, &Ctx) -> Result<()> + Sync,
) -> Result<()> {
    let threads = threads.clamp(1, count.max(1));
    let ctx = &ctx.child();
    let next = AtomicUsize::new(0);
    let run = || -> Result<()> {
        let mut state = init()?;
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                return Ok(());
            }
            ctx.check()?;
            work(&mut state, i, ctx)?;
        }
    };
    if threads == 1 {
        return run();
    }
    let first: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                if let Err(e) = run() {
                    first.lock().unwrap().get_or_insert(e);
                    ctx.stop();
                }
            });
        }
    });
    first.into_inner().unwrap().map_or(Ok(()), Err)
}

struct Small {
    path: PathBuf,
    data: Vec<u8>,
    mtime: Option<SystemTime>,
}

#[derive(Default)]
struct Pending {
    count: usize,
    error: Option<anyhow::Error>,
}

/// Запись файлов, данные которых приходят по порядку (7z, сжатый TAR): мелкие читаются в память и
/// пишутся другими потоками, пока распаковывается следующее; большие пишутся сразу.
pub struct Writers<'a> {
    queue: Option<SyncSender<Small>>,
    pending: &'a (Mutex<Pending>, Condvar),
    /// Пути, уже отданные на запись: повторный должен записаться после первого.
    seen: Mutex<HashSet<String>>,
}

impl Writers<'_> {
    pub fn write(&self, src: &mut dyn Read, path: &Path, mtime: Option<SystemTime>, size: u64, ctx: &Ctx) -> Result<()> {
        ctx.check()?;
        let Some(queue) = self.queue.as_ref().filter(|_| size <= util::SMALL as u64) else {
            if self.queue.is_some() && !self.seen.lock().unwrap().insert(util::path_key(path)) {
                self.wait()?;
            }
            return util::write_file(src, path, mtime, false, ctx).map(|_| ());
        };
        if !self.seen.lock().unwrap().insert(util::path_key(path)) {
            self.wait()?;
        }
        let mut data = Vec::with_capacity(size as usize);
        src.read_to_end(&mut data)?;
        {
            let mut p = self.pending.0.lock().unwrap();
            if let Some(e) = p.error.take() {
                return Err(e);
            }
            p.count += 1;
        }
        queue.send(Small { path: path.to_path_buf(), data, mtime }).expect("writers");
        Ok(())
    }

    /// Дождаться записи всего отданного.
    fn wait(&self) -> Result<()> {
        let mut p = self.pending.0.lock().unwrap();
        while p.count > 0 {
            p = self.pending.1.wait(p).unwrap();
        }
        p.error.take().map_or(Ok(()), Err)
    }
}

/// Выполнить `f`, пока `threads` потоков пишут мелкие файлы. Когда функция вернулась, всё записано.
pub fn with_writers<T>(threads: usize, ctx: &Ctx, f: impl FnOnce(&Writers) -> Result<T>) -> Result<T> {
    let pending = (Mutex::new(Pending::default()), Condvar::new());
    if threads < 2 {
        return f(&Writers { queue: None, pending: &pending, seen: Default::default() });
    }
    let (tx, rx) = sync_channel::<Small>(QUEUE);
    let rx = Mutex::new(rx);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| write_queue(&rx, &pending, ctx));
        }
        let writers = Writers { queue: Some(tx), pending: &pending, seen: Default::default() };
        let result = f(&writers);
        // Ошибка записи важнее того, чем из-за неё закончилась распаковка.
        writers.wait()?;
        result
    })
}

fn write_queue(rx: &Mutex<Receiver<Small>>, pending: &(Mutex<Pending>, Condvar), ctx: &Ctx) {
    loop {
        let next = rx.lock().unwrap().recv();
        let Ok(small) = next else { return };
        let failed = pending.0.lock().unwrap().error.is_some();
        let result = if failed { Ok(()) } else { util::write_small(&small.data, &small.path, small.mtime) };
        ctx.progress.add(small.data.len() as u64);
        let mut p = pending.0.lock().unwrap();
        p.count -= 1;
        if let Err(e) = result {
            p.error.get_or_insert(e.context(format!("«{}»", small.path.display())));
        }
        pending.1.notify_all();
    }
}

/// Чтение наперёд: `src` (распаковщик) работает в своём потоке, пока прочитанное пишется.
pub fn read_ahead<T>(src: impl Read + Send, f: impl FnOnce(&mut dyn Read) -> Result<T>) -> Result<T> {
    const CHUNK: usize = 1 << 20;
    std::thread::scope(|s| {
        let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(8);
        s.spawn(move || {
            let mut src = src;
            loop {
                let mut chunk = Vec::with_capacity(CHUNK);
                let r = src.by_ref().take(CHUNK as u64).read_to_end(&mut chunk);
                let end = chunk.is_empty();
                // Получатель ушёл (ошибка или отмена) — дальше распаковывать незачем.
                if !end && tx.send(Ok(chunk)).is_err() {
                    return;
                }
                match r {
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                    Ok(_) if end => return,
                    Ok(_) => {}
                }
            }
        });
        let mut ahead = Ahead { rx, chunk: Vec::new(), pos: 0 };
        f(&mut ahead)
    })
}

struct Ahead {
    rx: Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    pos: usize,
}

impl Read for Ahead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.chunk.len() {
            match self.rx.recv() {
                Ok(next) => (self.chunk, self.pos) = (next?, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.pos);
        buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
