#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
EasyZip — распаковка ZIP- и RAR-архивов «на месте», без места под вторую копию.

Как это работает
----------------
ZIP: файлы в архиве лежат друг за другом, а оглавление — в самом конце.
EasyZip распаковывает файлы с конца архива к началу и после каждого
готового файла обрезает архив до его начала.

RAR5 (в том числе многотомный .part1.rar, .part2.rar, ...): распаковывает
7-Zip партиями, а EasyZip после каждой партии «выбивает» сжатые данные уже
распакованных файлов из томов (разреженные файлы NTFS). Заголовки остаются
на месте, поэтому 7-Zip продолжает открывать архив. В конце тома удаляются.

В обоих случаях сжатые данные исчезают по мере того, как появляются
распакованные, поэтому свободное место нужно примерно на «распакованный
размер минус сжатый» плюс самый крупный файл, а не на весь архив целиком.

Безопасность
------------
* Архив обрезается только после того, как файл полностью записан, его
  контрольная сумма (CRC) сошлась и данные сброшены на диск.
* Оглавление архива сохраняется рядом в файле <архив>.easyzip, поэтому
  прерванную распаковку (Ctrl+C, сбой, кончилось место) можно продолжить
  той же командой.
* Если место кончится, ничего не потеряется: недописанный файл удаляется,
  а в архиве он остаётся.

Запуск
------
    python easyzip.py D:\\big.zip --dry-run       # только посчитать, хватит ли места
    python easyzip.py D:\\big.zip                 # распаковать в D:\\big\\
    python easyzip.py D:\\big.zip -o D:\\Games    # распаковать в другую папку
    python easyzip.py D:\\course.part1.rar        # многотомный RAR (нужен 7-Zip)
"""
from __future__ import annotations

import argparse
import codecs
import functools
import getpass
import hashlib
import io
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import time
import zipfile
import zlib
from dataclasses import dataclass, field

try:  # необязательно: поддержка Deflate64 (python -m pip install zipfile-deflate64)
    import zipfile_deflate64  # noqa: F401
except ImportError:
    pass

STATE_SUFFIX = ".easyzip"
STATE_MAGIC = b"EASYZIP-STATE 1\n"
PART_SUFFIX = ".easyzip-part"
CHUNK = 1 << 20
CLUSTER = 4096            # размер кластера NTFS по умолчанию
PER_FILE_OVERHEAD = 1024  # запись в MFT на каждый файл
MIN_MARGIN = 64 << 20     # запас места сверх расчёта

EXIT_ERROR = 1
EXIT_NO_SPACE = 3


class UserError(Exception):
    pass


def human(n: float) -> str:
    for unit, size in (("ГБ", 1 << 30), ("МБ", 1 << 20), ("КБ", 1 << 10)):
        if abs(n) >= size:
            return f"{n / size:.2f} {unit}".replace(".", ",")
    return f"{int(n)} Б"


# --------------------------------------------------------------------------
# Архив глазами zipfile: начало — из файла на диске (он обрезается по ходу),
# оглавление — из сохранённой копии.
# --------------------------------------------------------------------------
class ArchiveView(io.RawIOBase):
    def __init__(self, f, cd_start: int, cd: bytes):
        super().__init__()
        self.f = f
        self.cd_start = cd_start
        self.cd = cd
        self.size = cd_start + len(cd)
        self.real_size = os.fstat(f.fileno()).st_size
        self.pos = 0

    def readable(self):
        return True

    def seekable(self):
        return True

    def tell(self):
        return self.pos

    def seek(self, offset, whence=io.SEEK_SET):
        if whence == io.SEEK_SET:
            pos = offset
        elif whence == io.SEEK_CUR:
            pos = self.pos + offset
        elif whence == io.SEEK_END:
            pos = self.size + offset
        else:
            raise ValueError(f"bad whence {whence}")
        if pos < 0:
            raise OSError("negative seek position")
        self.pos = pos
        return pos

    def readinto(self, b):
        want = len(b)
        if want == 0 or self.pos >= self.size:
            return 0
        if self.pos < self.real_size:
            n = min(want, self.real_size - self.pos)
            self.f.seek(self.pos)
            got = self.f.readinto(memoryview(b)[:n]) or 0
        elif self.pos >= self.cd_start:
            i = self.pos - self.cd_start
            chunk = self.cd[i:i + want]
            got = len(chunk)
            b[:got] = chunk
        else:
            raise OSError(f"чтение уже освобождённой части архива (смещение {self.pos})")
        self.pos += got
        return got


# --------------------------------------------------------------------------
# Имена файлов
# --------------------------------------------------------------------------
def default_encoding() -> str:
    """Кодировка имён без флага UTF-8: OEM-кодировка Windows (для русской — cp866)."""
    if os.name == "nt":
        try:
            import ctypes
            return f"cp{ctypes.windll.kernel32.GetOEMCP()}"
        except Exception:
            pass
    return "cp437"


def _unicode_path_extra(extra: bytes, raw_name: bytes) -> str | None:
    """Поле Info-ZIP Unicode Path (0x7075): UTF-8 имя рядом с именем в OEM-кодировке."""
    i = 0
    while i + 4 <= len(extra):
        tag, size = struct.unpack_from("<HH", extra, i)
        body = extra[i + 4:i + 4 + size]
        if tag == 0x7075 and len(body) >= 5 and body[0] == 1:
            (crc,) = struct.unpack_from("<I", body, 1)
            if crc == zlib.crc32(raw_name):
                try:
                    return body[5:].decode("utf-8") or None
                except UnicodeDecodeError:
                    return None
        i += 4 + size
    return None


def decode_name(info: zipfile.ZipInfo, encoding: str) -> str:
    if info.flag_bits & 0x800:  # имя записано в UTF-8
        raw = info.orig_filename.encode("utf-8")
        name = info.orig_filename
    else:  # zipfile прочитал имя как cp437 — возвращаем исходные байты
        raw = info.orig_filename.encode("cp437")
        name = raw.decode(encoding, errors="replace")
    return _unicode_path_extra(info.extra, raw) or name


_RESERVED = {"CON", "PRN", "AUX", "NUL",
             *(f"COM{i}" for i in range(1, 10)), *(f"LPT{i}" for i in range(1, 10))}
_BAD_CHARS = re.compile(r'[<>:"|?*\x00-\x1f]')


def safe_parts(name: str) -> list[str]:
    """Части пути без «..», дисков и запрещённых в Windows символов."""
    parts = []
    for p in re.split(r"[\\/]+", name):
        if p in ("", ".", ".."):
            continue
        if os.name == "nt":
            p = _BAD_CHARS.sub("_", p).rstrip(" .") or "_"
            if p.split(".")[0].upper() in _RESERVED:
                p = "_" + p
        parts.append(p)
    return parts


def longpath(p: str, force: bool = False) -> str:
    """Префикс \\\\?\\ для путей длиннее ~260 символов в Windows."""
    if os.name == "nt" and (force or len(p) >= 240) and not p.startswith("\\\\?\\"):
        p = os.path.abspath(p)
        return "\\\\?\\UNC\\" + p[2:] if p.startswith("\\\\") else "\\\\?\\" + p
    return p


# --------------------------------------------------------------------------
# Записи архива
# --------------------------------------------------------------------------
@dataclass
class Entry:
    info: zipfile.ZipInfo
    name: str
    is_dir: bool
    path: str | None
    skip: bool = False  # дубликат: в архиве есть более поздняя запись с тем же путём

    @property
    def offset(self) -> int:
        return self.info.header_offset

    @property
    def key(self) -> str | None:
        return os.path.normcase(self.path) if self.path else None


def load_entries(zf: zipfile.ZipFile, encoding: str, dest: str) -> list[Entry]:
    entries = []
    for info in zf.infolist():
        name = decode_name(info, encoding)
        is_dir = (info.is_dir() or name.endswith(("/", "\\"))
                  or (info.create_system == 0 and info.external_attr & 0x10
                      and info.file_size == 0))
        parts = safe_parts(name)
        path = os.path.join(dest, *parts) if parts else None
        entries.append(Entry(info, name, is_dir, path))
    entries.sort(key=lambda e: e.offset, reverse=True)  # с конца архива к началу
    return entries


def unsupported_reason(info: zipfile.ZipInfo) -> str | None:
    if info.flag_bits & 0x1:
        return "зашифрован паролем (не поддерживается)"
    try:
        zipfile._check_compression(info.compress_type)
    except NotImplementedError:
        if info.compress_type == 9:
            return ("сжат методом Deflate64 — установите модуль: "
                    "python -m pip install zipfile-deflate64")
        method = zipfile.compressor_names.get(info.compress_type, f"№{info.compress_type}")
        return f"метод сжатия «{method}» не поддерживается"
    except RuntimeError as ex:
        return str(ex)
    return None


def disk_cost(e: Entry) -> int:
    if e.skip or e.path is None:
        return 0
    if e.is_dir:
        return CLUSTER
    return -(-e.info.file_size // CLUSTER) * CLUSTER + PER_FILE_OVERHEAD


def peak_extra(todo: list[Entry], archive_end: int) -> tuple[int, int]:
    """(пик дополнительного места при распаковке на тот же диск, всего будет записано)."""
    written = freed = peak = 0
    for e in todo:
        cost = disk_cost(e)
        peak = max(peak, written + cost - freed)
        written += cost
        freed += archive_end - e.offset
        archive_end = e.offset
    return peak, written


# --------------------------------------------------------------------------
# Файл состояния: копия оглавления, чтобы можно было продолжить после сбоя
# --------------------------------------------------------------------------
def write_state(path: str, meta: dict, cd: bytes) -> None:
    tmp = path + ".tmp"
    with open(tmp, "wb") as fh:
        fh.write(STATE_MAGIC)
        fh.write(json.dumps(meta, ensure_ascii=False).encode("utf-8") + b"\n")
        fh.write(cd)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


def read_state(path: str) -> tuple[dict, bytes]:
    with open(path, "rb") as fh:
        data = fh.read()
    if not data.startswith(STATE_MAGIC):
        raise UserError(f"{path} — не файл состояния EasyZip")
    nl = data.index(b"\n", len(STATE_MAGIC))
    meta = json.loads(data[len(STATE_MAGIC):nl])
    cd = data[nl + 1:]
    if len(cd) != meta["archive_size"] - meta["cd_start"]:
        raise UserError(f"файл состояния {path} повреждён")
    return meta, cd


# --------------------------------------------------------------------------
# Распаковка
# --------------------------------------------------------------------------
class Progress:
    def __init__(self, total: int, free_path: str):
        self.total = total
        self.done = 0
        self.free_path = free_path
        self.t0 = self.last = time.monotonic()
        self.tty = sys.stdout.isatty()
        self.shown = False

    def advance(self, n: int, name: str) -> None:
        self.update(self.done + n, name)

    def update(self, done: int, name: str) -> None:
        self.done = done
        now = time.monotonic()
        if now - self.last >= (0.5 if self.tty else 10):
            self.last = now
            self.show(name)

    def show(self, name: str = "") -> None:
        pct = 100 * self.done / self.total if self.total else 100.0
        speed = self.done / max(time.monotonic() - self.t0, 1e-6)
        free = shutil.disk_usage(self.free_path).free
        line = (f"[{pct:5.1f}%] {human(self.done)} из {human(self.total)}, "
                f"{human(speed)}/с, свободно {human(free)}  {name}")
        if self.tty:
            width = max(shutil.get_terminal_size().columns - 1, 20)
            if len(line) > width:
                line = line[:width - 1] + "…"
            sys.stdout.write("\r" + line.ljust(width))
            sys.stdout.flush()
            self.shown = True
        else:
            print(line, flush=True)

    def end_line(self) -> None:
        if self.shown:
            sys.stdout.write("\n")
            sys.stdout.flush()
            self.shown = False


def set_mtime(path: str, info: zipfile.ZipInfo) -> None:
    try:
        ts = time.mktime(info.date_time + (0, 0, -1))
        os.utime(path, (ts, ts))
    except (OSError, OverflowError, ValueError):
        pass


def extract_entry(zf: zipfile.ZipFile, e: Entry, progress: Progress) -> None:
    path = longpath(e.path)
    if e.is_dir:
        os.makedirs(path, exist_ok=True)
        set_mtime(path, e.info)
        return
    os.makedirs(os.path.dirname(path), exist_ok=True)
    part = path + PART_SUFFIX
    try:
        with zf.open(e.info) as src, open(part, "wb") as dst:
            while chunk := src.read(CHUNK):  # CRC проверяется в конце чтения
                dst.write(chunk)
                progress.advance(len(chunk), e.name)
            dst.flush()
            os.fsync(dst.fileno())  # данные на диске до того, как обрежем архив
        os.replace(part, path)
    except BaseException:
        try:
            os.remove(part)
        except OSError:
            pass
        raise
    set_mtime(path, e.info)


def existing_ancestor(path: str) -> str:
    p = os.path.abspath(path)
    while not os.path.exists(p):
        parent = os.path.dirname(p)
        if parent == p:
            break
        p = parent
    return p


def same_volume(a: str, b: str) -> bool:
    try:
        return os.stat(a).st_dev == os.stat(b).st_dev
    except OSError:
        return False


def drive_label(path: str) -> str:
    drive = os.path.splitdrive(os.path.abspath(path))[0]
    return f"диске {drive}" if drive else "диске"


def confirm(question: str) -> bool:
    try:
        answer = input(question)
    except EOFError:
        return False
    return answer.strip().lower() in ("y", "yes", "д", "да")


def run(args: argparse.Namespace) -> int:
    path = os.path.abspath(args.archive)
    if not os.path.isfile(path):
        raise UserError(f"файл не найден: {path}")
    with open(path, "rb") as fh:
        head = fh.read(8)
    if head.startswith(RAR_SIG_PREFIX):
        if head != RAR5_SIG:
            raise UserError("это RAR старого формата (RAR 4.x) — пока поддерживается только RAR5")
        return run_rar(args)
    return run_zip(args)


def run_zip(args: argparse.Namespace) -> int:
    archive = os.path.abspath(args.archive)
    state_path = archive + STATE_SUFFIX

    resumed = os.path.exists(state_path)
    if resumed:
        meta, cd = read_state(state_path)
        dest = meta["dest"]
        encoding = meta["encoding"]
        if args.output and os.path.normcase(os.path.abspath(args.output)) != os.path.normcase(dest):
            raise UserError(f"распаковка уже начата в {dest}; продолжить можно только туда "
                            f"(или запустите без -o)")
    else:
        dest = os.path.abspath(args.output or os.path.splitext(archive)[0])
        encoding = args.encoding or default_encoding()
        codecs.lookup(encoding)

    f = open(archive, "rb" if args.dry_run else "r+b", buffering=0)
    try:
        cur_size = os.fstat(f.fileno()).st_size
        if resumed:
            if cur_size > meta["archive_size"]:
                raise UserError(f"архив больше, чем был при начале распаковки — "
                                f"похоже, это другой файл. Удалите {state_path}, если уверены.")
            cd_start = meta["cd_start"]
        else:
            try:
                with zipfile.ZipFile(f) as probe:
                    cd_start = probe.start_dir
            except zipfile.BadZipFile as ex:
                raise UserError(f"это не ZIP-архив или он повреждён ({ex})")
            f.seek(cd_start)
            cd = b""
            while len(cd) < cur_size - cd_start:
                chunk = f.read(cur_size - cd_start - len(cd))
                if not chunk:
                    break
                cd += chunk
            meta = {"archive_size": cur_size, "cd_start": cd_start,
                    "dest": dest, "encoding": encoding}

        view = ArchiveView(f, cd_start, cd)
        zf = zipfile.ZipFile(view)
        entries = load_entries(zf, encoding, dest)

        done = [e for e in entries if e.offset >= cur_size]
        todo = [e for e in entries if e.offset < cur_size]
        seen = {e.key for e in done if e.key}
        for e in todo:  # одинаковые пути: побеждает последняя запись архива, как в unzip
            if e.key and not e.is_dir:
                if e.key in seen:
                    e.skip = True
                seen.add(e.key)

        files = [e for e in todo if not e.is_dir and not e.skip and e.path]
        dirs = [e for e in todo if e.is_dir and e.path]
        csize = sum(e.info.compress_size for e in files)
        usize = sum(e.info.file_size for e in files)

        print(f"Архив:         {archive} ({human(cur_size)})")
        print(f"Распаковать в: {dest}")
        if resumed:
            print(f"Продолжаю прерванную распаковку: уже готово {len(done)} из {len(entries)} записей")
        print(f"Осталось:      {len(files)} файлов, {len(dirs)} папок; "
              f"сжато {human(csize)} -> распаковано будет {human(usize)}")

        problems = [(e, r) for e in todo if (r := unsupported_reason(e.info))]
        if problems:
            print("\nЭти записи распаковать не получится, архив не тронут:")
            for e, reason in problems[:10]:
                print(f"  {e.name}: {reason}")
            if len(problems) > 10:
                print(f"  ...и ещё {len(problems) - 10}")
            return EXIT_ERROR

        if not resumed and not args.overwrite:
            clashes = [e for e in files if os.path.lexists(longpath(e.path))]
            if clashes:
                print("\nВ папке назначения уже есть такие файлы (используйте --overwrite, "
                      "чтобы заменить, или выберите другую папку через -o):")
                for e in clashes[:10]:
                    print(f"  {e.path}")
                if len(clashes) > 10:
                    print(f"  ...и ещё {len(clashes) - 10}")
                return EXIT_ERROR

        # ---- место на диске ----
        anchor = existing_ancestor(dest)
        free = shutil.disk_usage(anchor).free
        same = same_volume(archive, anchor)
        peak, total_written = peak_extra(todo, cur_size)
        margin = max(MIN_MARGIN, total_written // 100)
        state_cost = 0 if resumed else len(cd) + CLUSTER
        if same:
            need = peak + margin + state_cost
            print(f"Свободно на {drive_label(anchor)}: {human(free)}; понадобится в пике: ~{human(need)}")
            print(f"  (обычной распаковке рядом с архивом понадобилось бы ~{human(total_written + margin)})")
        else:
            need = total_written + margin
            print(f"Свободно на {drive_label(anchor)}: {human(free)}; понадобится: ~{human(need)} "
                  f"(архив на {drive_label(archive)} будет уменьшаться по ходу)")
            if shutil.disk_usage(os.path.dirname(archive)).free < state_cost:
                raise UserError(f"на {drive_label(archive)} нет даже {human(state_cost)} "
                                f"под файл состояния")

        enough = free >= need
        if not enough:
            print(f"\nНе хватает примерно {human(need - free)}.")
            if same and files:
                big = max(files, key=lambda e: e.info.file_size)
                print(f"Самый большой файл в архиве: {big.name} ({human(big.info.file_size)}) — "
                      f"его приходится распаковать целиком, прежде чем освободится место под ним.")
        else:
            print("Места хватает.")

        if args.dry_run:
            return 0 if enough else EXIT_NO_SPACE
        if not enough and not args.ignore_space:
            print("Ничего не изменено. Запустите с --ignore-space, чтобы всё равно попробовать "
                  "(если место кончится, данные не потеряются — распаковка просто остановится).")
            return EXIT_NO_SPACE

        if not resumed and not args.yes:
            print("\nВнимание: архив будет «съедаться» по мере распаковки и в конце удалится.\n"
                  "Пока распаковка не закончена, продолжить её можно только этой программой.")
            if not confirm("Продолжить? [y/N]: "):
                print("Отменено, ничего не изменено.")
                return EXIT_ERROR

        if not resumed:
            write_state(state_path, meta, cd)
        os.makedirs(longpath(dest), exist_ok=True)

        progress = Progress(usize, anchor)
        current: Entry | None = None
        try:
            for current in todo:
                if current.path and not current.skip:
                    extract_entry(zf, current, progress)
                f.truncate(current.offset)  # освобождаем место, занятое этой записью и всем после неё
                view.real_size = current.offset
        except KeyboardInterrupt:
            progress.end_line()
            untouched = os.fstat(f.fileno()).st_size == meta["archive_size"]
            print("\nПрервано. Уже распакованные файлы на месте, остальное — в архиве.")
            print("Чтобы продолжить, запустите ту же команду ещё раз.")
            if untouched:
                print(f"Архив пока не изменён: если передумали, просто удалите {state_path}")
            return 130
        except Exception as ex:
            progress.end_line()
            where = f" при распаковке «{current.name}»" if current else ""
            print(f"\nОшибка{where}: {ex}", file=sys.stderr)
            if isinstance(ex, OSError) and ex.errno == 28 or getattr(ex, "winerror", None) == 112:
                print("Кончилось место на диске. Освободите место и запустите ту же команду снова.",
                      file=sys.stderr)
            else:
                print("Уже распакованные файлы на месте, остальное — в архиве. "
                      "После устранения причины запустите ту же команду снова.", file=sys.stderr)
            return EXIT_ERROR
        progress.show()
        progress.end_line()
        zf.close()
    finally:
        f.close()

    os.remove(archive)
    os.remove(state_path)
    print(f"Готово: распаковано в {dest}, архив удалён.")
    return 0


# ==========================================================================
# RAR5 (в том числе многотомные .part1.rar, .part2.rar, ...)
#
# Распаковывает 7-Zip, партиями. После каждой партии файлы проверяются
# (размер), сбрасываются на диск и переносятся на место, а их сжатые данные
# «выбиваются» из томов: тома становятся разреженными файлами NTFS, место
# освобождается, заголовки остаются — 7-Zip продолжает открывать архив.
# ==========================================================================
RAR_SIG_PREFIX = b"Rar!\x1a\x07"
RAR5_SIG = b"Rar!\x1a\x07\x01\x00"
RAR_STATE_MAGIC = b"EASYZIP-RAR 1\n"
STAGING_NAME = ".easyzip-staging"
SPARSE_UNIT = 64 << 10  # NTFS освобождает место в разреженных файлах блоками по 64 КБ
DEFAULT_BATCH_MB = 512

FILE_SUPPORTS_SPARSE_FILES = 0x40
FSCTL_SET_SPARSE = 0x000900C4
FSCTL_SET_ZERO_DATA = 0x000980C8


@dataclass
class RarItem:
    name: str
    size: int
    is_dir: bool
    encrypted: bool
    segs: list = field(default_factory=list)  # (номер тома, смещение данных, длина)
    continues: bool = False                     # данные продолжаются в следующем томе

    @property
    def packed(self) -> int:
        return sum(s[2] for s in self.segs)


def _vint(buf: bytes, i: int) -> tuple[int, int]:
    value = shift = 0
    while True:
        if i >= len(buf) or shift > 63:
            raise ValueError("bad vint")
        b = buf[i]
        i += 1
        value |= (b & 0x7F) << shift
        shift += 7
        if not b & 0x80:
            return value, i


def _rar5_extra_types(extra: bytes) -> set[int]:
    types, i = set(), 0
    while i < len(extra):
        size, j = _vint(extra, i)
        rtype, _ = _vint(extra, j)
        types.add(rtype)
        i = j + size
    return types


def rar_volume_paths(path: str) -> list[str]:
    m = re.match(r"^(.*)\.part(\d+)\.rar$", path, re.IGNORECASE)
    if not m:
        return [path]
    base, width = m.group(1), len(m.group(2))
    vols = []
    while os.path.isfile(p := f"{base}.part{len(vols) + 1:0{width}d}.rar"):
        vols.append(p)
    if not vols:
        raise UserError(f"не найден первый том: {base}.part{1:0{width}d}.rar")
    return vols


def parse_rar5(vols: list[str]) -> list[RarItem]:
    """Читает только заголовки всех томов (данные пропускаются)."""
    items: list[RarItem] = []
    not_last = False
    for vi, path in enumerate(vols):
        name_v = os.path.basename(path)
        size = os.path.getsize(path)
        with open(longpath(path), "rb") as f:
            if f.read(8) != RAR5_SIG:
                raise UserError(f"{name_v}: не RAR5 (или самораспаковывающийся архив — не поддерживается)")
            pos, ended = 8, False
            while pos < size:
                f.seek(pos)
                head = f.read(14)
                try:
                    hsize, j = _vint(head, 4)
                    f.seek(pos + j)
                    hdr = f.read(hsize)
                    if len(hdr) != hsize or zlib.crc32(head[4:j] + hdr) != struct.unpack_from("<I", head)[0]:
                        raise ValueError("crc")
                    htype, k = _vint(hdr, 0)
                    hflags, k = _vint(hdr, k)
                    extra_size = data_size = 0
                    if hflags & 0x1:
                        extra_size, k = _vint(hdr, k)
                    if hflags & 0x2:
                        data_size, k = _vint(hdr, k)
                except (ValueError, IndexError, struct.error):
                    raise UserError(f"{name_v}: повреждён заголовок (смещение {pos})")
                data_off = pos + j + hsize
                if htype == 4:
                    raise UserError("в архиве зашифрованы даже заголовки (rar -hp) — так распаковать нельзя")
                if htype == 1:
                    aflags, k = _vint(hdr, k)
                    if aflags & 0x4:
                        raise UserError("архив «сплошной» (solid): файлы нельзя извлекать по отдельности")
                elif htype == 2:
                    fflags, k = _vint(hdr, k)
                    unp, k = _vint(hdr, k)
                    _attr, k = _vint(hdr, k)
                    k += (4 if fflags & 0x2 else 0) + (4 if fflags & 0x4 else 0)
                    comp, k = _vint(hdr, k)
                    _host, k = _vint(hdr, k)
                    nlen, k = _vint(hdr, k)
                    name = hdr[k:k + nlen].decode("utf-8", errors="replace")
                    if comp & 0x40:
                        raise UserError("архив «сплошной» (solid): файлы нельзя извлекать по отдельности")
                    if fflags & 0x8:
                        raise UserError(f"неизвестен размер файла «{name}»")
                    encrypted = bool(extra_size) and 0x01 in _rar5_extra_types(hdr[hsize - extra_size:])
                    seg = (vi, data_off, data_size)
                    if hflags & 0x8:  # продолжение файла из предыдущего тома
                        if not items or items[-1].name != name or not items[-1].continues:
                            raise UserError(f"{name_v}: нарушена последовательность томов у «{name}»")
                        items[-1].segs.append(seg)
                    else:
                        items.append(RarItem(name, unp, bool(fflags & 0x1), encrypted, [seg]))
                    items[-1].continues = bool(hflags & 0x10)
                elif htype == 5:
                    eflags, k = _vint(hdr, k)
                    not_last = bool(eflags & 0x1)
                    ended = True
                    break
                pos = data_off + data_size
            if not ended:
                raise UserError(f"{name_v}: нет конца тома — файл недокачан или повреждён")
    if not_last:
        raise UserError(f"не хватает томов: после {os.path.basename(vols[-1])} должен быть следующий")
    return items


@functools.lru_cache(maxsize=None)
def _kernel32():
    import ctypes
    from ctypes import wintypes
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.DeviceIoControl.argtypes = [wintypes.HANDLE, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD,
                                    wintypes.LPVOID, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
                                    wintypes.LPVOID]
    k32.DeviceIoControl.restype = wintypes.BOOL
    k32.GetVolumePathNameW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    k32.GetVolumePathNameW.restype = wintypes.BOOL
    k32.GetVolumeInformationW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD,
                                          ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(wintypes.DWORD),
                                          ctypes.POINTER(wintypes.DWORD), wintypes.LPWSTR, wintypes.DWORD]
    k32.GetVolumeInformationW.restype = wintypes.BOOL
    return ctypes, wintypes, k32


def supports_sparse(path: str) -> bool:
    if os.name != "nt":
        return False
    ctypes, wintypes, k32 = _kernel32()
    root = ctypes.create_unicode_buffer(1024)
    flags = wintypes.DWORD()
    if not k32.GetVolumePathNameW(os.path.abspath(path), root, 1024):
        return False
    if not k32.GetVolumeInformationW(root.value, None, 0, None, None, ctypes.byref(flags), None, 0):
        return False
    return bool(flags.value & FILE_SUPPORTS_SPARSE_FILES)


def punch_holes(path: str, ranges: list[tuple[int, int]]) -> None:
    """Обнуляет диапазоны файла с освобождением места (файл становится разреженным)."""
    import msvcrt
    ctypes, wintypes, k32 = _kernel32()
    with open(longpath(path), "r+b", buffering=0) as fh:
        handle = msvcrt.get_osfhandle(fh.fileno())
        ret = wintypes.DWORD()
        if not k32.DeviceIoControl(handle, FSCTL_SET_SPARSE, None, 0, None, 0, ctypes.byref(ret), None):
            raise ctypes.WinError(ctypes.get_last_error())
        for off, length in ranges:
            if length <= 0:
                continue
            buf = ctypes.create_string_buffer(struct.pack("<qq", off, off + length))
            if not k32.DeviceIoControl(handle, FSCTL_SET_ZERO_DATA, buf, 16, None, 0,
                                       ctypes.byref(ret), None):
                raise ctypes.WinError(ctypes.get_last_error())


def rar_release(vols: list[str], it: RarItem) -> None:
    by_vol: dict[int, list[tuple[int, int]]] = {}
    for vi, off, length in it.segs:
        by_vol.setdefault(vi, []).append((off, length))
    for vi, ranges in by_vol.items():
        punch_holes(vols[vi], ranges)


def find_7z(explicit: str | None) -> str:
    candidates = [explicit] if explicit else [
        shutil.which("7z"),
        os.path.join(os.environ.get("ProgramFiles", r"C:\Program Files"), "7-Zip", "7z.exe"),
        os.path.join(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)"), "7-Zip", "7z.exe"),
    ]
    for c in candidates:
        if c and os.path.isfile(c):
            return c
    raise UserError("для RAR нужен 7-Zip (7z.exe): установите его с 7-zip.org или укажите путь через --7z")


def write_rar_state(path: str, st: dict) -> None:
    tmp = path + ".tmp"
    with open(tmp, "wb") as fh:
        fh.write(RAR_STATE_MAGIC + json.dumps(st, ensure_ascii=False).encode("utf-8"))
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


def read_rar_state(path: str) -> dict:
    with open(path, "rb") as fh:
        data = fh.read()
    if not data.startswith(RAR_STATE_MAGIC):
        raise UserError(f"{path} — не файл состояния EasyZip для RAR")
    return json.loads(data[len(RAR_STATE_MAGIC):])


def make_batches(idx: list[int], files: list[RarItem], limit_bytes: int, limit_count: int = 64):
    batches, cur, cur_bytes = [], [], 0
    for i in idx:
        if cur and (cur_bytes + files[i].size > limit_bytes or len(cur) >= limit_count):
            batches.append(cur)
            cur, cur_bytes = [], 0
        cur.append(i)
        cur_bytes += files[i].size
    if cur:
        batches.append(cur)
    return batches


def rar_peak(batches: list[list[int]], files: list[RarItem]) -> tuple[int, int]:
    written = freed = peak = 0
    for b in batches:
        cost = sum(-(-files[i].size // CLUSTER) * CLUSTER + PER_FILE_OVERHEAD for i in b)
        peak = max(peak, written + cost - freed)
        written += cost
        freed += sum(max(0, length - 2 * SPARSE_UNIT) for i in b for _, _, length in files[i].segs)
    return peak, written


def dir_bytes(path: str) -> int:
    total = 0
    for d, _, names in os.walk(path):
        for n in names:
            try:
                total += os.path.getsize(os.path.join(d, n))
            except OSError:
                pass
    return total


def rar_extract_batch(sevenzip: str, first: str, password: str | None, its: list[RarItem],
                      staging: str, progress: Progress) -> None:
    st = longpath(staging, force=True)
    if os.path.exists(st):
        shutil.rmtree(st)
    os.makedirs(st)
    listfile = os.path.join(staging, "~easyzip-list.txt")
    logfile = os.path.join(staging, "~easyzip-7z.log")
    with open(listfile, "w", encoding="utf-8") as fh:
        fh.writelines(it.name.replace("/", "\\") + "\n" for it in its)
    cmd = [sevenzip, "x", first, "-o" + staging, "-aoa", "-y", "-spd",
           "-scsUTF-8", "-sccUTF-8", "-bso0", "-bsp0"]
    if password is not None:
        cmd.append("-p" + password)
    cmd.append("@" + listfile)
    base_done = progress.done
    with open(logfile, "wb") as log:
        proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        try:
            while proc.poll() is None:
                time.sleep(0.5)
                progress.update(base_done + dir_bytes(st), its[0].name)
        except BaseException:
            proc.kill()
            proc.wait()
            raise
    if proc.returncode != 0:
        with open(logfile, encoding="utf-8", errors="replace") as fh:
            text = fh.read().strip()
        if "wrong password" in text.lower():
            raise UserError("неверный пароль. Запустите команду снова и введите правильный пароль")
        tail = "\n".join(text.splitlines()[-8:])
        raise UserError(f"7-Zip завершился с кодом {proc.returncode}:\n{tail}")
    for it in its:  # проверяем и сбрасываем на диск до того, как освободим место в томах
        p = longpath(os.path.join(staging, *safe_parts(it.name)), force=True)
        if not os.path.isfile(p) or os.path.getsize(p) != it.size:
            raise UserError(f"7-Zip не извлёк «{it.name}» целиком")
        with open(p, "r+b") as fh:
            os.fsync(fh.fileno())
    progress.update(base_done + sum(it.size for it in its), its[-1].name)


def run_rar(args: argparse.Namespace) -> int:
    vols = rar_volume_paths(os.path.abspath(args.archive))
    first = vols[0]
    state_path = first + STATE_SUFFIX
    items = parse_rar5(vols)
    files = [it for it in items if not it.is_dir]
    dirs = [it for it in items if it.is_dir]
    odd = [it.name for it in items if safe_parts(it.name) != [p for p in it.name.split("/") if p]]
    if odd:
        raise UserError(f"в архиве есть имена, недопустимые в Windows (например «{odd[0]}») — "
                        f"такой RAR пока не поддерживается")
    fingerprint = hashlib.sha256("\n".join(f"{it.name}|{it.size}|{it.segs}" for it in items)
                                 .encode("utf-8")).hexdigest()
    vol_info = [[os.path.basename(v), os.path.getsize(v)] for v in vols]

    resumed = os.path.exists(state_path)
    if resumed:
        st = read_rar_state(state_path)
        if st.get("fingerprint") != fingerprint or st.get("volumes") != vol_info:
            raise UserError(f"файл состояния {state_path} относится к другому архиву")
        dest, strip_root, done = st["dest"], st["strip_root"], set(st["done"])
        if args.output and os.path.normcase(os.path.abspath(args.output)) != os.path.normcase(dest):
            raise UserError(f"распаковка уже начата в {dest}; продолжить можно только туда "
                            f"(или запустите без -o)")
    else:
        parent = os.path.dirname(first)
        base = re.sub(r"(?i)(\.part\d+)?\.rar$", "", os.path.basename(first))
        if args.output:
            dest = os.path.abspath(args.output)
        elif os.path.normcase(os.path.basename(parent)) == os.path.normcase(base):
            dest = parent  # архив уже лежит в папке со своим именем
        else:
            dest = os.path.join(parent, base)
        roots = {os.path.normcase(safe_parts(it.name)[0]) for it in items if safe_parts(it.name)}
        strip_root = (len(roots) == 1 and roots == {os.path.normcase(os.path.basename(dest))}
                      and all(len(safe_parts(it.name)) > 1 for it in files))
        done = set()
        st = {"kind": "rar5", "volumes": vol_info, "fingerprint": fingerprint,
              "dest": dest, "strip_root": strip_root, "done": []}

    def final_path(it: RarItem) -> str | None:
        parts = safe_parts(it.name)
        if strip_root:
            parts = parts[1:]
        return os.path.join(dest, *parts) if parts else None

    todo = [i for i in range(len(files)) if i not in done]
    usize = sum(files[i].size for i in todo)
    csize = sum(files[i].packed for i in todo)
    total_vols = sum(size for _, size in vol_info)
    print(f"Архив:         {first}")
    print(f"               RAR5, томов: {len(vols)}, всего {human(total_vols)}")
    print(f"Распаковать в: {dest}")
    if strip_root:
        print("               (корневая папка архива совпадает с этой папкой — лишней вложенности не будет)")
    if resumed:
        print(f"Продолжаю прерванную распаковку: уже готово {len(done)} из {len(files)} файлов")
    print(f"Осталось:      {len(todo)} файлов; сжато {human(csize)} -> распаковано будет {human(usize)}")
    if any(files[i].encrypted for i in todo):
        print("Файлы зашифрованы — понадобится пароль.")

    sevenzip = find_7z(args.sevenzip)
    if not supports_sparse(first):
        raise UserError("диск с архивом не поддерживает разреженные файлы (нужна NTFS)")

    if not resumed and not args.overwrite:
        clashes, leftovers = [], 0
        for i in todo:
            p = longpath(final_path(files[i]))
            if os.path.lexists(p):
                if os.path.isfile(p) and os.path.getsize(p) == 0:
                    leftovers += 1  # пустой остаток прошлой попытки — заменим
                else:
                    clashes.append(final_path(files[i]))
        if clashes:
            print("\nВ папке назначения уже есть такие файлы (используйте --overwrite, "
                  "чтобы заменить, или выберите другую папку через -o):")
            for p in clashes[:10]:
                print(f"  {p}")
            if len(clashes) > 10:
                print(f"  ...и ещё {len(clashes) - 10}")
            return EXIT_ERROR
        if leftovers:
            print(f"Пустых файлов, оставшихся от прошлой попытки распаковки, будет заменено: {leftovers}")

    batches = make_batches(todo, files, max(args.batch_mb, 1) << 20)
    anchor = existing_ancestor(dest)
    free = shutil.disk_usage(anchor).free
    same = same_volume(first, anchor)
    peak, total_written = rar_peak(batches, files)
    margin = max(MIN_MARGIN, total_written // 100)
    if same:
        need = peak + margin
        print(f"Свободно на {drive_label(anchor)}: {human(free)}; понадобится в пике: ~{human(need)}")
        print(f"  (обычной распаковке рядом с архивом понадобилось бы ~{human(total_written + margin)})")
    else:
        need = total_written + margin
        print(f"Свободно на {drive_label(anchor)}: {human(free)}; понадобится: ~{human(need)} "
              f"(тома на {drive_label(first)} будут освобождаться по ходу)")
    enough = free >= need
    if not enough:
        print(f"\nНе хватает примерно {human(need - free)}.")
        if same and todo:
            big = max((files[i] for i in todo), key=lambda it: it.size)
            print(f"Самый большой файл в архиве: {big.name} ({human(big.size)}).")
    else:
        print("Места хватает.")

    if args.dry_run:
        return 0 if enough else EXIT_NO_SPACE
    if not enough and not args.ignore_space:
        print("Ничего не изменено. Запустите с --ignore-space, чтобы всё равно попробовать "
              "(если место кончится, данные не потеряются — распаковка просто остановится).")
        return EXIT_NO_SPACE

    if not resumed and not args.yes:
        print("\nВнимание: тома архива будут «съедаться» по мере распаковки и в конце удалятся.\n"
              "Пока распаковка не закончена, продолжить её можно только этой программой.")
        if not confirm("Продолжить? [y/N]: "):
            print("Отменено, ничего не изменено.")
            return EXIT_ERROR

    password = args.password
    if password is None and any(files[i].encrypted for i in todo):
        password = getpass.getpass("Пароль от архива (при вводе не отображается): ")
        if not password:
            raise UserError("пароль не введён")

    if not resumed:
        write_rar_state(state_path, st)
    for i in sorted(done):  # если прошлый запуск оборвался между записью состояния и освобождением
        rar_release(vols, files[i])

    staging = os.path.join(dest, STAGING_NAME)
    progress = Progress(usize, anchor)
    try:
        for batch in batches:
            its = [files[i] for i in batch]
            rar_extract_batch(sevenzip, first, password, its, staging, progress)
            for it in its:
                src = longpath(os.path.join(staging, *safe_parts(it.name)), force=True)
                dst = longpath(final_path(it))
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                os.replace(src, dst)
            done.update(batch)
            st["done"] = sorted(done)
            write_rar_state(state_path, st)  # сначала запоминаем, потом освобождаем место
            for it in its:
                rar_release(vols, it)
    except KeyboardInterrupt:
        progress.end_line()
        print("\nПрервано. Уже распакованные файлы на месте, остальное — в архиве.")
        print("Чтобы продолжить, запустите ту же команду ещё раз.")
        return 130
    except Exception as ex:
        progress.end_line()
        print(f"\nОшибка: {ex}", file=sys.stderr)
        if isinstance(ex, OSError) and ex.errno == 28 or getattr(ex, "winerror", None) == 112:
            print("Кончилось место на диске. Освободите место и запустите ту же команду снова.",
                  file=sys.stderr)
        else:
            print("Уже распакованные файлы на месте, остальное — в архиве. "
                  "После устранения причины запустите ту же команду снова.", file=sys.stderr)
        return EXIT_ERROR
    finally:
        shutil.rmtree(longpath(staging, force=True), ignore_errors=True)
    progress.show()
    progress.end_line()

    missing = [it.name for it in files
               if not os.path.isfile(longpath(final_path(it))) or os.path.getsize(longpath(final_path(it))) != it.size]
    if missing:
        raise UserError(f"после распаковки не найден «{missing[0]}» — тома не удалены")
    for it in dirs:
        p = final_path(it)
        if p:
            os.makedirs(longpath(p), exist_ok=True)
    for v in vols:
        os.remove(v)
    os.remove(state_path)
    print(f"Готово: распаковано в {dest}, тома архива удалены.")
    return 0


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        if stream is not None and hasattr(stream, "reconfigure"):
            stream.reconfigure(errors="replace")
    ap = argparse.ArgumentParser(
        prog="easyzip",
        description="Распаковка ZIP «на месте»: архив освобождает место по мере распаковки, "
                    "поэтому не нужно места под архив и распакованные файлы одновременно.")
    ap.add_argument("archive", help="путь к .zip")
    ap.add_argument("-o", "--output",
                    help="куда распаковать (по умолчанию — папка с именем архива рядом с ним)")
    ap.add_argument("-n", "--dry-run", action="store_true",
                    help="ничего не менять, только посчитать, хватит ли места")
    ap.add_argument("-y", "--yes", action="store_true", help="не спрашивать подтверждение")
    ap.add_argument("--overwrite", action="store_true",
                    help="заменять файлы, которые уже есть в папке назначения")
    ap.add_argument("--encoding",
                    help=f"кодировка имён без флага UTF-8 (по умолчанию {default_encoding()})")
    ap.add_argument("--ignore-space", action="store_true",
                    help="начать, даже если по расчёту места может не хватить")
    ap.add_argument("-p", "--password",
                    help="пароль для RAR (если не указан, программа спросит его, не показывая ввод)")
    ap.add_argument("--7z", dest="sevenzip", help="путь к 7z.exe (для RAR)")
    ap.add_argument("--batch-mb", type=int, default=DEFAULT_BATCH_MB,
                    help=f"RAR: размер партии в МБ, после которой освобождается место (по умолчанию {DEFAULT_BATCH_MB})")
    args = ap.parse_args(argv)
    try:
        return run(args)
    except UserError as ex:
        print(f"Ошибка: {ex}", file=sys.stderr)
        return EXIT_ERROR
    except LookupError as ex:
        print(f"Ошибка: неизвестная кодировка ({ex})", file=sys.stderr)
        return EXIT_ERROR
    except KeyboardInterrupt:
        print("\nОтменено.", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
