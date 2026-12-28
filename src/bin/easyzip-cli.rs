//! Командная строка EasyZip: команды check, list, extract, unpack и подробная справка по каждой
//! (`easyzip-cli help КОМАНДА`). Старая форма без команды (`easyzip-cli АРХИВ [--dry-run | --list |
//! --extract ПУТЬ…]`) тоже принимается.
//!
//! Рассчитана и на людей, и на программы (скрипты, ИИ-агентов): без терминала ничего не
//! спрашивает, а завершается с понятной ошибкой и отдельным кодом выхода.

#[macro_use]
extern crate easyzip;

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand, ValueEnum};
use easyzip::{Analysis, Ctx, EzError, Job, Mode, RunOptions, Settings, analyze, error_kind, human};
use serde_json::json;

// Коды выхода — те же, что в справке. 2 — неверные параметры (так завершается clap).
/// Ошибка: в stderr и в журнал.
macro_rules! report {
    ($($t:tt)*) => {{
        let m = format!($($t)*);
        eprintln!("{m}");
        easyzip::journal::error(m.trim().trim_start_matches(t!("Ошибка: ", "Error: ")));
    }};
}

const EXIT_ERROR: u8 = 1;
const EXIT_NO_SPACE: u8 = 3;
const EXIT_PASSWORD: u8 = 4;
const EXIT_CONFIRM: u8 = 5;
const EXIT_CONFLICT: u8 = 6;
const EXIT_CANCELLED: u8 = 130;

fn template() -> &'static str {
    t!(
        "{about-with-newline}\nИспользование: {usage}\n\n{all-args}{after-help}",
        "{about-with-newline}\nUsage: {usage}\n\n{all-args}{after-help}"
    )
}

fn about() -> &'static str {
    t!(
        "Архивы без лишнего места на диске: распаковать ZIP, 7z, RAR, TAR, gz/bz2/xz/zst, создать ZIP, 7z, TAR",
        "Archives without extra disk space: unpack ZIP, 7z, RAR, TAR, gz/bz2/xz/zst, create ZIP, 7z, TAR"
    )
}

fn long_about() -> &'static str {
    t!(
        "\
EasyZip распаковывает ZIP, 7z, RAR (4 и 5, в том числе многотомные .part1.rar), TAR,
tar.gz/.bz2/.xz/.zst и одиночные .gz/.bz2/.xz/.zst. Пароли — для ZIP, 7z и RAR.

Главное отличие от 7-Zip — распаковка «на месте»: архив освобождает место по мере распаковки,
поэтому большой архив можно распаковать туда, где свободно гораздо меньше его размера. Цена —
исходный архив в конце удаляется. Обычная распаковка оставляет архив, но ей нужно место под всё
распакованное. По умолчанию выбирается обычная, если на неё хватает места.",
        "\
EasyZip unpacks ZIP, 7z, RAR (4 and 5, including multi-volume .part1.rar), TAR,
tar.gz/.bz2/.xz/.zst and single .gz/.bz2/.xz/.zst. Passwords: for ZIP, 7z and RAR.

The main difference from 7-Zip is in-place unpacking: the archive frees space as it is unpacked,
so a large archive can be unpacked where there is much less free space than its size. The price:
the source archive is deleted at the end. Normal unpacking keeps the archive but needs space for
everything unpacked. Normal is the default when there is enough space for it."
    )
}

fn after_help() -> &'static str {
    t!(
        "\
Подробная справка: easyzip-cli --help. По команде: easyzip-cli help КОМАНДА.",
        "\
Detailed help: easyzip-cli --help. For a command: easyzip-cli help COMMAND."
    )
}

fn after_long_help() -> &'static str {
    t!(
        "\
Подробно о каждой команде: easyzip-cli help КОМАНДА (или easyzip-cli КОМАНДА --help).

Обычный порядок работы:
  easyzip-cli check АРХИВ                   хватит ли места и какие способы подходят
  easyzip-cli list АРХИВ                    что внутри
  easyzip-cli unpack АРХИВ                  распаковать целиком (архив остаётся, если хватает места)
  easyzip-cli extract АРХИВ ПУТЬ… -o ПАПКА  достать только нужное, архив не меняется
  easyzip-cli add АРХИВ ФАЙЛ…               добавить файлы в архив или создать новый

Для скриптов и ИИ-агентов:
  - Если ввод не с клавиатуры (stdin — не терминал), программа ничего не спрашивает: вместо вопроса
    она завершается с ошибкой и кодом 4 (нужен пароль) или 5 (нужно подтверждение).
  - Пароль: -p ПАРОЛЬ или переменная окружения EASYZIP_PASSWORD.
  - Способы, которые удаляют исходный архив (inplace, stream, normal с --delete-archive),
    выполняются только с -y. Не добавляйте -y, не спросив владельца архива: удалённый архив
    не вернуть.
  - check и list умеют --json — вывод для разбора программой.
  - Результат — в stdout; ход работы («[ 42.0%] …», без терминала — раз в 10 секунд) и ошибки
    («Ошибка: …») — в stderr.

Коды выхода:
  0    готово
  1    ошибка: архив повреждён, способ недоступен и т.п.
  2    неверные параметры командной строки
  3    не хватает места на диске (ничего не изменено)
  4    нужен пароль или он неверный
  5    нужно подтверждение (-y), а спросить некого, или подтверждение не дано
  6    такие файлы уже есть: --overwrite или другая папка -o (для add — ещё --skip-existing)
  130  остановлено (Ctrl+C); распаковку на месте можно продолжить той же командой

Старая форма без команды тоже работает: easyzip-cli АРХИВ [параметры unpack],
АРХИВ --dry-run (= check), АРХИВ --list (= list), АРХИВ --extract ПУТЬ… (= extract).",
        "\
More about each command: easyzip-cli help COMMAND (or easyzip-cli COMMAND --help).

Usual workflow:
  easyzip-cli check ARCHIVE                     is there enough space, which methods are suitable
  easyzip-cli list ARCHIVE                      what is inside
  easyzip-cli unpack ARCHIVE                    unpack everything (the archive is kept if space allows)
  easyzip-cli extract ARCHIVE PATH… -o FOLDER   get only what you need, the archive is not changed
  easyzip-cli add ARCHIVE FILE…                 add files to an archive or create a new one

For scripts and AI agents:
  - If the input is not a keyboard (stdin is not a terminal), the program asks nothing: instead of
    asking, it exits with an error and code 4 (password needed) or 5 (confirmation needed).
  - Password: -p PASSWORD or the EASYZIP_PASSWORD environment variable.
  - Methods that delete the source archive (inplace, stream, normal with --delete-archive)
    run only with -y. Do not add -y without asking the archive's owner: a deleted archive
    cannot be recovered.
  - check and list support --json: output for programs.
  - The result goes to stdout; progress (“[ 42.0%] …”, every 10 seconds without a terminal) and
    errors (“Error: …”) go to stderr.
  - The language follows Windows (Russian or English); EASYZIP_LANG=en or ru overrides it.

Exit codes:
  0    done
  1    error: damaged archive, unavailable method and so on
  2    wrong command line options
  3    not enough disk space (nothing was changed)
  4    a password is needed or is wrong
  5    confirmation is needed (-y) but there is nobody to ask, or it was not given
  6    these files already exist: --overwrite or another -o folder (for add, also --skip-existing)
  130  stopped (Ctrl+C); in-place unpacking can be continued with the same command

The old form without a command also works: easyzip-cli ARCHIVE [unpack options],
ARCHIVE --dry-run (= check), ARCHIVE --list (= list), ARCHIVE --extract PATH… (= extract)."
    )
}

fn mode_help() -> &'static str {
    t!(
        "\
Способ распаковки:
  auto     (по умолчанию) normal, если на неё хватает места; иначе inplace; иначе stream
  normal   обычная, как в 7-Zip: исходный архив остаётся; нужно место под всё распакованное
  inplace  на месте: места нужно мало; исходный архив по ходу уменьшается и в конце удаляется;
           прерванную распаковку можно продолжить той же командой
  stream   потоково, для tar.gz и других сжатых потоков: место освобождается прямо во время
           чтения; если прервать, непрочитанная часть архива пропадёт",
        "\
Unpacking method:
  auto     (default) normal if there is enough space for it; otherwise inplace; otherwise stream
  normal   as in 7-Zip: the source archive is kept; needs space for everything unpacked
  inplace  in place: needs little space; the source archive shrinks along the way and is deleted at
           the end; interrupted unpacking can be continued with the same command
  stream   streaming, for tar.gz and other compressed streams: space is freed right while reading;
           if interrupted, the unread part of the archive is lost"
    )
}

fn password_help() -> &'static str {
    t!(
        "\
Пароль от архива. Чтобы не писать его в командной строке, можно задать переменную окружения
EASYZIP_PASSWORD. Если пароль нужен, а не указан: в терминале list, extract, unpack и add спросят его
(ввод не отображается), без терминала — завершатся с кодом 4.",
        "\
Archive password. To keep it out of the command line, set the EASYZIP_PASSWORD environment
variable. If a password is needed but not given, list, extract, unpack and add ask for it in a terminal
(the input is not shown); without a terminal they exit with code 4."
    )
}

#[derive(Parser)]
#[command(
    name = "easyzip-cli",
    version,
    about = about(),
    long_about = long_about(),
    after_help = after_help(),
    after_long_help = after_long_help(),
    help_template = template(),
    override_usage = t!("easyzip-cli КОМАНДА АРХИВ [ПАРАМЕТРЫ]\n       easyzip-cli help КОМАНДА", "easyzip-cli COMMAND ARCHIVE [OPTIONS]\n       easyzip-cli help COMMAND"),
    subcommand_value_name = t!("КОМАНДА", "COMMAND"),
    subcommand_help_heading = t!("Команды", "Commands"),
    next_help_heading = t!("Параметры", "Options"),
    disable_help_flag = true,
    disable_version_flag = true,
    disable_help_subcommand = true,
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    // Справка: -h — коротко, --help — подробно
    #[arg(help = t!("Справка: -h — коротко, --help — подробно", "Help: -h is short, --help is detailed"), short = 'h', long, action = ArgAction::Help, global = true, display_order = 100)]
    help: Option<bool>,
    // Версия программы
    #[arg(help = t!("Версия программы", "Program version"), short = 'V', long, action = ArgAction::Version, display_order = 101)]
    version: Option<bool>,
}

#[derive(Subcommand)]
enum Cmd {
    // Посчитать место и подходящие способы распаковки (ничего не меняет)
    #[command(
        about = t!("Посчитать место и подходящие способы распаковки (ничего не меняет)", "Calculate space and suitable unpacking methods (changes nothing)"),
        long_about = t!("\
Показывает формат архива, число файлов, размер до и после распаковки, свободное место на диске
назначения и сколько места нужно каждому способу распаковки. Архив и диск не меняются.

Способы распаковки:
  normal   обычная, как в 7-Zip: исходный архив остаётся; нужно место под всё распакованное
  inplace  на месте: места нужно мало; исходный архив по ходу уменьшается и в конце удаляется
  stream   потоково (tar.gz и т.п.): место освобождается во время чтения; прерывать нельзя

Стрелкой «→» отмечен способ, который выберет unpack --mode auto. Пароль не спрашивается: если без
него не прочитать список файлов (зашифрованы имена), команда завершится с кодом 4.",
        "\
Shows the archive format, number of files, size before and after unpacking, free space on the
destination drive and how much space each unpacking method needs. The archive and the disk are not
changed.

Unpacking methods:
  normal   as in 7-Zip: the source archive is kept; needs space for everything unpacked
  inplace  in place: needs little space; the source archive shrinks and is deleted at the end
  stream   streaming (tar.gz and the like): space is freed while reading; do not interrupt it

The arrow “→” marks the method that unpack --mode auto would choose. The password is not asked: if
the file list cannot be read without it (encrypted names), the command exits with code 4."),
        after_long_help = t!("\
Примеры:
  easyzip-cli check D:\\курс.part1.rar
  easyzip-cli check D:\\архив.zip -o E:\\Распаковано --mode normal
  easyzip-cli check D:\\архив.zip --json

Коды выхода: 0 — способ (--mode или выбранный автоматически) помещается; 3 — места не хватает;
4 — нужен пароль, чтобы прочитать список файлов; 1 — другая ошибка.",
        "\
Examples:
  easyzip-cli check D:\\course.part1.rar
  easyzip-cli check D:\\archive.zip -o E:\\Unpacked --mode normal
  easyzip-cli check D:\\archive.zip --json

Exit codes: 0 — the method (--mode or the automatic one) fits; 3 — not enough space;
4 — a password is needed to read the file list; 1 — another error."),
        override_usage = t!("easyzip-cli check АРХИВ [-o ПАПКА] [--mode СПОСОБ] [-p ПАРОЛЬ] [--json]", "easyzip-cli check ARCHIVE [-o FOLDER] [--mode METHOD] [-p PASSWORD] [--json]"),
        after_help = t!("Подробно, с примерами и кодами выхода: easyzip-cli help check", "Details, examples and exit codes: easyzip-cli help check"),
        help_template = template(),
        disable_help_flag = true
    )]
    Check(CheckArgs),

    // Показать содержимое архива (ничего не меняет)
    #[command(
        about = t!("Показать содержимое архива (ничего не меняет)", "Show the archive contents (changes nothing)"),
        long_about = t!("\
Печатает по строке на каждую запись архива:
  ТИП  РАЗМЕР  СЖАТЫЙ  ДАТА  ПУТЬ[ *]
ТИП — F (файл) или D (папка); размеры — в байтах (сжатый — если формат его сообщает); дата —
ГГГГ-ММ-ДД ЧЧ:ММ (местное время); путь — внутри архива, через «/»; «*» в конце — запись
зашифрована. Пути можно передавать в extract как есть.",
        "\
Prints one line per archive entry:
  TYPE  SIZE  PACKED  DATE  PATH[ *]
TYPE is F (file) or D (folder); sizes are in bytes (packed if the format reports it); DATE is
YYYY-MM-DD HH:MM (local time); PATH is inside the archive, with “/”; “*” at the end marks an
encrypted entry. Paths can be passed to extract as is."),
        after_long_help = t!("\
Примеры:
  easyzip-cli list D:\\архив.7z
  easyzip-cli list D:\\архив.7z --json

Коды выхода: 0 — готово; 4 — нужен пароль или он неверный; 1 — другая ошибка.",
        "\
Examples:
  easyzip-cli list D:\\archive.7z
  easyzip-cli list D:\\archive.7z --json

Exit codes: 0 — done; 4 — a password is needed or is wrong; 1 — another error."),
        override_usage = t!("easyzip-cli list АРХИВ [-p ПАРОЛЬ] [--json]", "easyzip-cli list ARCHIVE [-p PASSWORD] [--json]"),
        after_help = t!("Подробно, с примерами и кодами выхода: easyzip-cli help list", "Details, examples and exit codes: easyzip-cli help list"),
        help_template = template(),
        disable_help_flag = true
    )]
    List(ListArgs),

    // Извлечь выбранные файлы или папки (архив не меняется)
    #[command(
        about = t!("Извлечь выбранные файлы или папки (архив не меняется)", "Extract selected files or folders (the archive is not changed)"),
        long_about = t!("\
Извлекает указанные пути в папку -o. Архив не меняется. Места нужно только под извлекаемое;
свободное место заранее не проверяется. Файлы с теми же именами в папке назначения заменяются.

Пути — как в выводе list: полный путь внутри архива через «/» (можно «\\»). Папка извлекается
целиком, со всем содержимым. Без путей извлекается весь архив.

Структура папок сохраняется: запись «Курс/Урок 2/видео.mp4» ляжет в ПАПКА\\Курс\\Урок 2\\видео.mp4.
С --base «Курс/Урок 2» та же запись ляжет прямо в ПАПКА\\видео.mp4 (так извлекает выделенное
7-Zip).",
        "\
Extracts the given paths to the -o folder. The archive is not changed. Space is needed only for the
extracted files and is not checked in advance. Files with the same names at the destination are
replaced.

Paths are as printed by list: the full path inside the archive with “/” (“\\” also works). A folder
is extracted with all its contents. Without paths the whole archive is extracted.

The folder structure is kept: the entry “Course/Lesson 2/video.mp4” goes to
FOLDER\\Course\\Lesson 2\\video.mp4. With --base “Course/Lesson 2” the same entry goes straight to
FOLDER\\video.mp4 (this is how 7-Zip extracts a selection)."),
        after_long_help = t!("\
Примеры:
  easyzip-cli extract D:\\курс.part1.rar \"Курс/Урок 2/видео.mp4\" -o D:\\Видео
  easyzip-cli extract D:\\архив.7z \"Курс/Урок 2\" \"Курс/readme.md\" -o E:\\Out
  easyzip-cli extract D:\\архив.7z \"Курс/Урок 2/видео.mp4\" --base \"Курс/Урок 2\" -o E:\\Out

Выводит пути записанных файлов, по одному в строке.
Коды выхода: 0 — готово; 4 — нужен пароль или он неверный; 130 — остановлено; 1 — другая ошибка.",
        "\
Examples:
  easyzip-cli extract D:\\course.part1.rar \"Course/Lesson 2/video.mp4\" -o D:\\Video
  easyzip-cli extract D:\\archive.7z \"Course/Lesson 2\" \"Course/readme.md\" -o E:\\Out
  easyzip-cli extract D:\\archive.7z \"Course/Lesson 2/video.mp4\" --base \"Course/Lesson 2\" -o E:\\Out

Prints the paths of the written files, one per line.
Exit codes: 0 — done; 4 — a password is needed or is wrong; 130 — stopped; 1 — another error."),
        override_usage = t!("easyzip-cli extract АРХИВ [ПУТЬ…] -o ПАПКА [--base ПАПКА] [-p ПАРОЛЬ]", "easyzip-cli extract ARCHIVE [PATH…] -o FOLDER [--base FOLDER] [-p PASSWORD]"),
        after_help = t!("Подробно, с примерами и кодами выхода: easyzip-cli help extract", "Details, examples and exit codes: easyzip-cli help extract"),
        help_template = template(),
        disable_help_flag = true
    )]
    Extract(ExtractArgs),

    // Распаковать архив целиком: обычным способом, на месте или потоково
    #[command(
        about = t!("Распаковать архив целиком: обычным способом, на месте или потоково", "Unpack the whole archive: normally, in place or streaming"),
        long_about = t!("\
Распаковывает весь архив. Сначала печатает тот же расчёт, что check, затем выполняет выбранный
способ (--mode, по умолчанию auto: обычная распаковка, если на неё хватает места).

Способы, которые удаляют исходный архив (inplace, stream, normal с --delete-archive), выполняются
только с подтверждением: в терминале программа спросит, без терминала нужен -y (иначе код 5).
Продолжение прерванной распаковки на месте подтверждения не требует.

Папка назначения по умолчанию — рядом с архивом, с его именем. Если в архиве одна корневая папка
с тем же именем, лишней вложенности не будет. Если там уже есть файлы из архива, распаковка не
начнётся (код 6): добавьте --overwrite или укажите другую папку -o.",
        "\
Unpacks the whole archive. First prints the same calculation as check, then runs the chosen method
(--mode, auto by default: normal unpacking if there is enough space for it).

Methods that delete the source archive (inplace, stream, normal with --delete-archive) run only
after confirmation: in a terminal the program asks, without a terminal -y is required (otherwise
code 5). Continuing interrupted in-place unpacking needs no confirmation.

The default destination is next to the archive, named after it. If the archive has a single root
folder with the same name, there will be no extra nesting. If files from the archive are already
there, unpacking does not start (code 6): add --overwrite or choose another -o folder."),
        after_long_help = t!("\
Примеры:
  easyzip-cli unpack D:\\архив.zip                    обычная, если хватает места (архив остаётся)
  easyzip-cli unpack D:\\архив.zip -o E:\\Распаковано  в другую папку
  easyzip-cli unpack D:\\курс.part1.rar --mode inplace -y -p ПАРОЛЬ
                                                     на месте: мало места, тома архива удалятся
  easyzip-cli unpack D:\\data.tar.gz --mode stream -y

Коды выхода: 0 — готово; 3 — не хватает места; 4 — нужен пароль или он неверный; 5 — нужно
подтверждение (-y); 6 — в папке назначения уже есть такие файлы; 130 — остановлено (распаковку
на месте можно продолжить той же командой); 1 — другая ошибка.",
        "\
Examples:
  easyzip-cli unpack D:\\archive.zip                   normal if there is space (archive is kept)
  easyzip-cli unpack D:\\archive.zip -o E:\\Unpacked    to another folder
  easyzip-cli unpack D:\\course.part1.rar --mode inplace -y -p PASSWORD
                                                      in place: little space, volumes get deleted
  easyzip-cli unpack D:\\data.tar.gz --mode stream -y

Exit codes: 0 — done; 3 — not enough space; 4 — a password is needed or is wrong; 5 — confirmation
needed (-y); 6 — the destination folder already has these files; 130 — stopped (in-place unpacking
can be continued with the same command); 1 — another error."),
        override_usage = t!("easyzip-cli unpack АРХИВ [-o ПАПКА] [--mode СПОСОБ] [-y] [-p ПАРОЛЬ] [--overwrite] [--delete-archive]", "easyzip-cli unpack ARCHIVE [-o FOLDER] [--mode METHOD] [-y] [-p PASSWORD] [--overwrite] [--delete-archive]"),
        after_help = t!("Подробно, с примерами и кодами выхода: easyzip-cli help unpack", "Details, examples and exit codes: easyzip-cli help unpack"),
        help_template = template(),
        disable_help_flag = true
    )]
    Unpack(UnpackArgs),

    // Добавить файлы и папки в архив или создать новый
    #[command(
        about = t!("Добавить файлы и папки в архив или создать новый (ZIP, 7z, TAR)", "Add files and folders to an archive or create a new one (ZIP, 7z, TAR)"),
        long_about = t!("\
Добавляет файлы и папки (со всем содержимым) в архив. Если архива нет, создаёт его: формат — по
расширению имени: .zip, .7z, .tar, .tar.gz, .tar.bz2, .tar.xz, .tar.zst (и короткие .tgz, .tbz2,
.txz, .tzst). В RAR и в одиночные .gz/.bz2/.xz/.zst добавлять нельзя.

В ZIP, 7z и TAR новое дописывается в конец самого архива: вторая копия на диске не нужна. Если
файлы заменяются (--overwrite) или это сжатый TAR, архив пишется заново рядом — на это нужно место
размером с архив. При ошибке, остановке или сбое питания остаётся прежний архив.

Если файлы внутри зашифрованы, новые шифруются тем же паролем (AES-256), поэтому он обязателен.
Для нового ZIP или 7z -p ставит пароль. Исходные файлы не удаляются и не меняются.",
        "\
Adds files and folders (with all their contents) to an archive. If the archive does not exist, it is
created; the format follows the extension: .zip, .7z, .tar, .tar.gz, .tar.bz2, .tar.xz, .tar.zst (and
the short .tgz, .tbz2, .txz, .tzst). Nothing can be added to RAR and to single .gz/.bz2/.xz/.zst.

In ZIP, 7z and TAR new data goes to the end of the archive itself, so no second copy is needed. When
files are replaced (--overwrite) or the archive is a compressed TAR, it is written anew next to the
old one, which needs as much free space as the archive takes. After an error, a stop or a power
failure the old archive remains.

If the files inside are encrypted, new ones are encrypted with the same password (AES-256), so it is
required. For a new ZIP or 7z, -p sets the password. The source files are not deleted or changed."),
        after_long_help = t!("\
Примеры:
  easyzip-cli add D:\\архив.zip D:\\Фото D:\\readme.txt      добавить (или создать) архив
  easyzip-cli add D:\\архив.7z отчёт.docx --to \"Документы/2026\"
  easyzip-cli add D:\\архив.7z D:\\Фото -p ПАРОЛЬ --level max
  easyzip-cli add D:\\архив.zip *.txt --overwrite            заменить файлы, которые уже есть

Коды выхода: 0 — готово; 3 — не хватает места; 4 — нужен пароль или он неверный; 6 — такие файлы в
архиве уже есть (--overwrite или --skip-existing); 130 — остановлено; 1 — другая ошибка.",
        "\
Examples:
  easyzip-cli add D:\\archive.zip D:\\Photos D:\\readme.txt   add to the archive (or create it)
  easyzip-cli add D:\\archive.7z report.docx --to \"Documents/2026\"
  easyzip-cli add D:\\archive.7z D:\\Photos -p PASSWORD --level max
  easyzip-cli add D:\\archive.zip *.txt --overwrite          replace the files already there

Exit codes: 0 — done; 3 — not enough space; 4 — a password is needed or is wrong; 6 — the archive
already has these files (--overwrite or --skip-existing); 130 — stopped; 1 — another error."),
        override_usage = t!("easyzip-cli add АРХИВ ФАЙЛ… [--to ПАПКА] [--overwrite | --skip-existing] [--level СЖАТИЕ] [-p ПАРОЛЬ]", "easyzip-cli add ARCHIVE FILE… [--to FOLDER] [--overwrite | --skip-existing] [--level LEVEL] [-p PASSWORD]"),
        after_help = t!("Подробно, с примерами и кодами выхода: easyzip-cli help add", "Details, examples and exit codes: easyzip-cli help add"),
        help_template = template(),
        disable_help_flag = true
    )]
    Add(AddArgs),

    // Подробная справка по команде
    #[command(about = t!("Подробная справка по команде", "Detailed help for a command"), override_usage = t!("easyzip-cli help [КОМАНДА]", "easyzip-cli help [COMMAND]"), help_template = template(), disable_help_flag = true)]
    Help {
        // check, list, extract, unpack или add; без неё — общая справка
        #[arg(help = t!("check, list, extract, unpack или add; без неё — общая справка", "check, list, extract, unpack or add; without it, general help"), value_name = t!("КОМАНДА", "COMMAND"))]
        command: Option<String>,
    },
}

/// Архив и то, что нужно, чтобы его прочитать.
#[derive(Args)]
struct Source {
    // Архив (многотомный RAR — первый том, например .part1.rar)
    #[arg(help = t!("Архив (многотомный RAR — первый том, например .part1.rar)", "Archive (for multi-volume RAR, the first volume, e.g. .part1.rar)"), value_name = t!("АРХИВ", "ARCHIVE"), display_order = 1)]
    archive: PathBuf,
    // Пароль от архива (или переменная окружения EASYZIP_PASSWORD)
    #[arg(help = t!("Пароль от архива (или переменная окружения EASYZIP_PASSWORD)", "Archive password (or the EASYZIP_PASSWORD environment variable)"), short, long, value_name = t!("ПАРОЛЬ", "PASSWORD"), long_help = password_help(), display_order = 20)]
    password: Option<String>,
    // Кодировка имён в старых ZIP без флага UTF-8, например cp866 (по умолчанию — OEM-кодировка Windows)
    #[arg(help = t!("Кодировка имён в старых ZIP без флага UTF-8, например cp866 (по умолчанию — OEM-кодировка Windows)", "Name encoding in old ZIPs without the UTF-8 flag, e.g. cp866 (default: the Windows OEM encoding)"), long, value_name = t!("КОДИРОВКА", "ENCODING"), display_order = 21)]
    encoding: Option<String>,
}

#[derive(Args)]
#[command(next_help_heading = t!("Параметры", "Options"))]
struct CheckArgs {
    #[command(flatten)]
    src: Source,
    // Куда предполагается распаковать (по умолчанию — папка с именем архива рядом с ним)
    #[arg(help = t!("Куда предполагается распаковать (по умолчанию — папка с именем архива рядом с ним)", "Intended destination (default: a folder named after the archive, next to it)"), short, long, value_name = t!("ПАПКА", "FOLDER"), display_order = 10)]
    output: Option<PathBuf>,
    // Какой способ проверить: auto, normal, inplace или stream (по умолчанию auto)
    #[arg(
        help = t!("Какой способ проверить: auto, normal, inplace или stream (по умолчанию auto)", "Which method to check: auto, normal, inplace or stream (default: auto)"),
        long,
        value_enum,
        default_value = "auto",
        value_name = t!("СПОСОБ", "METHOD"),
        hide_possible_values = true,
        hide_default_value = true,
        long_help = mode_help(),
        display_order = 12
    )]
    mode: ModeArg,
    // Вывести результат одним объектом JSON
    #[arg(
        help = t!("Вывести результат одним объектом JSON", "Print the result as a single JSON object"),
        long,
        display_order = 30,
        long_help = t!("\
Вывести результат одним объектом JSON (размеры — в байтах):
  archive, volumes, format, dest, strip_root, files, dirs, packed_bytes, unpacked_bytes,
  encrypted, free_bytes, resumed {done, total} | null, leftovers,
  modes [{mode, title, need_bytes, fits, available, unavailable_reason, deletes_archive}],
  auto_mode — что выберет unpack --mode auto (null — не помещается ни один способ),
  chosen_mode, ok, reason, exit_code — итог для --mode,
  conflicts, problems, notes.",
        "\
Print the result as a single JSON object (sizes in bytes):
  archive, volumes, format, dest, strip_root, files, dirs, packed_bytes, unpacked_bytes,
  encrypted, free_bytes, resumed {done, total} | null, leftovers,
  modes [{mode, title, need_bytes, fits, available, unavailable_reason, deletes_archive}],
  auto_mode — what unpack --mode auto would choose (null if no method fits),
  chosen_mode, ok, reason, exit_code — the outcome for --mode,
  conflicts, problems, notes.")
    )]
    json: bool,
}

#[derive(Args)]
#[command(next_help_heading = t!("Параметры", "Options"))]
struct ListArgs {
    #[command(flatten)]
    src: Source,
    // Вывести список массивом JSON
    #[arg(
        help = t!("Вывести список массивом JSON", "Print the list as a JSON array"),
        long,
        display_order = 30,
        long_help = t!("\
Вывести список массивом JSON: [{path, dir, size, packed, mtime, encrypted}, …];
packed — null, если формат не сообщает сжатый размер; mtime — «ГГГГ-ММ-ДДTЧЧ:ММ:СС» (местное
время) или null.",
        "\
Print the list as a JSON array: [{path, dir, size, packed, mtime, encrypted}, …];
packed is null if the format does not report the packed size; mtime is “YYYY-MM-DDTHH:MM:SS” (local
time) or null.")
    )]
    json: bool,
}

#[derive(Args)]
#[command(next_help_heading = t!("Параметры", "Options"))]
struct ExtractArgs {
    #[command(flatten)]
    src: Source,
    // Пути внутри архива (файлы или папки, как в выводе list); без них — весь архив
    #[arg(help = t!("Пути внутри архива (файлы или папки, как в выводе list); без них — весь архив", "Paths inside the archive (files or folders, as printed by list); without them, the whole archive"), value_name = t!("ПУТЬ", "PATH"), display_order = 2)]
    paths: Vec<String>,
    // Куда извлечь (по умолчанию — текущая папка)
    #[arg(help = t!("Куда извлечь (по умолчанию — текущая папка)", "Where to extract (default: the current folder)"), short, long, value_name = t!("ПАПКА", "FOLDER"), display_order = 10)]
    output: Option<PathBuf>,
    // Папка внутри архива, которая не воссоздаётся в назначении (пример — в --help)
    #[arg(help = t!("Папка внутри архива, которая не воссоздаётся в назначении (пример — в --help)", "Folder inside the archive that is not recreated at the destination (see the example in --help)"), long, value_name = t!("ПАПКА", "FOLDER"), default_value = "", hide_default_value = true, display_order = 11)]
    base: String,
    // Проверка потоковой выдачи: собрать выбранное из потока в эту папку
    #[arg(help = t!("Проверка потоковой выдачи: собрать выбранное из потока в эту папку", "Streaming output check: collect the selection from the stream into this folder"), long, hide = true)]
    stream_to: Option<PathBuf>,
}

#[derive(Args)]
#[command(next_help_heading = t!("Параметры", "Options"))]
struct UnpackArgs {
    #[command(flatten)]
    src: Source,
    // Куда распаковать (по умолчанию — папка с именем архива рядом с ним)
    #[arg(help = t!("Куда распаковать (по умолчанию — папка с именем архива рядом с ним)", "Destination (default: a folder named after the archive, next to it)"), short, long, value_name = t!("ПАПКА", "FOLDER"), display_order = 10)]
    output: Option<PathBuf>,
    // Способ: auto, normal, inplace или stream (по умолчанию auto)
    #[arg(
        help = t!("Способ: auto, normal, inplace или stream (по умолчанию auto)", "Method: auto, normal, inplace or stream (default: auto)"),
        long,
        value_enum,
        default_value = "auto",
        value_name = t!("СПОСОБ", "METHOD"),
        hide_possible_values = true,
        hide_default_value = true,
        long_help = mode_help(),
        display_order = 12
    )]
    mode: ModeArg,
    // Подтвердить удаление исходного архива (нужно для inplace, stream и --delete-archive)
    #[arg(help = t!("Подтвердить удаление исходного архива (нужно для inplace, stream и --delete-archive)", "Confirm deletion of the source archive (needed for inplace, stream and --delete-archive)"), short, long, display_order = 13)]
    yes: bool,
    // Заменять файлы, которые уже есть в папке назначения
    #[arg(help = t!("Заменять файлы, которые уже есть в папке назначения", "Replace files that already exist in the destination folder"), long, display_order = 14)]
    overwrite: bool,
    // Для обычной распаковки: удалить исходный архив после распаковки (нужно и -y)
    #[arg(help = t!("Для обычной распаковки: удалить исходный архив после распаковки (нужно и -y)", "For normal unpacking: delete the source archive afterwards (also needs -y)"), long, display_order = 15)]
    delete_archive: bool,
    // Устарело: обычная распаковка и так оставляет архив
    #[arg(help = t!("Устарело: обычная распаковка и так оставляет архив", "Obsolete: normal unpacking keeps the archive anyway"), long, hide = true)]
    keep_archive: bool,
    // Только посчитать и ничего не менять — то же, что команда check
    #[arg(help = t!("Только посчитать и ничего не менять — то же, что команда check", "Only calculate and change nothing, same as the check command"), short = 'n', long, display_order = 16)]
    dry_run: bool,
}

#[derive(Args)]
#[command(next_help_heading = t!("Параметры", "Options"))]
struct AddArgs {
    #[command(flatten)]
    src: Source,
    #[arg(help = t!("Файлы и папки, которые добавить (можно * и ?)", "Files and folders to add (* and ? are allowed)"), value_name = t!("ФАЙЛ", "FILE"), required = true, display_order = 2)]
    files: Vec<PathBuf>,
    #[arg(help = t!("Папка внутри архива (по умолчанию — корень)", "Folder inside the archive (default: the root)"), long, value_name = t!("ПАПКА", "FOLDER"), default_value = "", hide_default_value = true, display_order = 10)]
    to: String,
    #[arg(help = t!("Заменять файлы, которые уже есть в архиве", "Replace files that are already in the archive"), long, conflicts_with = "skip_existing", display_order = 11)]
    overwrite: bool,
    #[arg(help = t!("Оставлять файлы, которые уже есть в архиве, как были", "Leave files that are already in the archive as they are"), long, display_order = 12)]
    skip_existing: bool,
    #[arg(
        help = t!("Сжатие: store (без сжатия), fast, normal или max (по умолчанию normal)", "Compression: store (none), fast, normal or max (default: normal)"),
        long,
        value_enum,
        default_value = "normal",
        value_name = t!("СЖАТИЕ", "LEVEL"),
        hide_possible_values = true,
        hide_default_value = true,
        display_order = 13
    )]
    level: LevelArg,
}

#[derive(Clone, Copy, ValueEnum)]
enum LevelArg {
    Store,
    Fast,
    Normal,
    Max,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Auto,
    Normal,
    Inplace,
    Stream,
}

/// Старая форма без команды: `АРХИВ …` → `unpack АРХИВ …`, `--list` → list, `--extract` → extract.
fn with_command(mut args: Vec<OsString>) -> Vec<OsString> {
    const KNOWN: [&str; 10] = ["check", "list", "extract", "unpack", "add", "help", "-h", "--help", "-V", "--version"];
    let Some(first) = args.get(1) else { return args };
    if KNOWN.iter().any(|k| first == k) {
        return args;
    }
    let has = |flag: &str| args.iter().skip(1).any(|a| a == flag);
    let cmd = if has("--list") {
        "list"
    } else if has("--extract") {
        "extract"
    } else {
        "unpack"
    };
    args.retain(|a| a != "--list" && a != "--extract");
    args.insert(1, cmd.into());
    args
}

/// Можно ли что-то спросить у человека.
fn can_ask() -> bool {
    std::io::stdin().is_terminal()
}

fn ask_password() -> Option<String> {
    let pw = rpassword::prompt_password(t!(
        "Пароль от архива (при вводе не отображается): ",
        "Archive password (not shown while typing): "
    ))
    .ok()?;
    (!pw.is_empty()).then_some(pw)
}

fn confirm(question: &str) -> bool {
    print!("{question}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    if std::io::stdin().read_line(&mut s).is_err() {
        return false;
    }
    matches!(s.trim().to_lowercase().as_str(), "y" | "yes" | "д" | "да")
}

fn password_of(src: &Source) -> Option<String> {
    src.password.clone().or_else(|| std::env::var("EASYZIP_PASSWORD").ok().filter(|p| !p.is_empty()))
}

fn need_password() -> ExitCode {
    report!(
        "{}",
        t!(
            "Ошибка: нужен пароль от архива — укажите -p ПАРОЛЬ или переменную окружения EASYZIP_PASSWORD",
            "Error: the archive needs a password: use -p PASSWORD or the EASYZIP_PASSWORD environment variable"
        )
    );
    ExitCode::from(EXIT_PASSWORD)
}

/// Код выхода и сообщение для ошибки операции.
fn fail(e: &anyhow::Error) -> ExitCode {
    match error_kind(e) {
        Some(EzError::NeedPassword) => need_password(),
        Some(EzError::WrongPassword) => {
            report!("{}", t!("Ошибка: неверный пароль", "Error: wrong password"));
            ExitCode::from(EXIT_PASSWORD)
        }
        Some(EzError::Cancelled) => {
            eprintln!("{}", t!("Остановлено.", "Stopped."));
            ExitCode::from(EXIT_CANCELLED)
        }
        Some(EzError::Exists(names)) => {
            let more = names.len().saturating_sub(20);
            for n in names.iter().take(20) {
                eprintln!("  {n}");
            }
            if more > 0 {
                eprintln!("{}", tf!("  …и ещё {}", "  …and {} more", more));
            }
            report!(
                "{}",
                t!(
                    "Ошибка: в архиве уже есть такие файлы (список выше): добавьте --overwrite, чтобы заменить их, или --skip-existing, чтобы оставить",
                    "Error: the archive already has these files (listed above): add --overwrite to replace them or --skip-existing to keep them"
                )
            );
            ExitCode::from(EXIT_CONFLICT)
        }
        Some(EzError::NoSpace { .. }) => {
            report!("{}", tf!("Ошибка: {e:#}", "Error: {e:#}"));
            ExitCode::from(EXIT_NO_SPACE)
        }
        None => {
            report!("{}", tf!("Ошибка: {e:#}", "Error: {e:#}"));
            ExitCode::from(EXIT_ERROR)
        }
    }
}

/// Открывает архив; пароль спрашивает, только если `may_ask` и есть кого спросить.
fn open(src: &Source, dest: Option<PathBuf>, ctx: &Ctx, may_ask: bool) -> Result<(Box<dyn Job>, Option<String>), ExitCode> {
    let mut settings = Settings { dest, password: password_of(src), encoding: src.encoding.clone() };
    loop {
        match with_progress(ctx, None, || analyze(&src.archive, &settings, ctx)) {
            Ok(job) => return Ok((job, settings.password)),
            Err(e) => match error_kind(&e) {
                Some(EzError::NeedPassword) if settings.password.is_none() && may_ask && can_ask() => match ask_password() {
                    Some(pw) => settings.password = Some(pw),
                    None => return Err(need_password()),
                },
                _ => return Err(fail(&e)),
            },
        }
    }
}

/// Печатает ход работы в stderr, пока работает `f`.
fn with_progress<T>(ctx: &Ctx, dest: Option<PathBuf>, f: impl FnOnce() -> T) -> T {
    let stop = Arc::new(AtomicBool::new(false));
    let tty = std::io::stderr().is_terminal();
    let printer = {
        let stop = stop.clone();
        let progress = ctx.progress.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let mut shown = false;
            let mut last = Instant::now() - Duration::from_secs(60);
            let mut err = std::io::stderr();
            while !stop.load(Ordering::Relaxed) {
                // Не sleep: когда работа закончится, ждать будет нечего.
                std::thread::park_timeout(Duration::from_millis(200));
                let interval = if tty { Duration::from_millis(500) } else { Duration::from_secs(10) };
                if last.elapsed() < interval {
                    continue;
                }
                last = Instant::now();
                let (done, total) = (progress.done(), progress.total());
                if total == 0 {
                    continue;
                }
                let pct = done as f64 * 100.0 / total as f64;
                let speed = done as f64 / t0.elapsed().as_secs_f64().max(0.001);
                let mut line =
                    tf!("[{pct:5.1}%] {} из {}, {}/с", "[{pct:5.1}%] {} of {}, {}/s", human(done), human(total), human(speed as u64));
                if progress.freed() > 0 {
                    line += &tf!(", освобождено {}", ", freed {}", human(progress.freed()));
                }
                if let Some(d) = &dest {
                    line += &tf!(", свободно {}", ", free {}", human(easyzip::space::free_space(d)));
                }
                let stage = progress.stage();
                let cur = progress.current();
                line += &format!("  {}", if cur.is_empty() { stage } else { cur });
                if tty {
                    let line: String = line.chars().take(118).collect();
                    let _ = write!(err, "\r{line:<118}");
                    shown = true;
                } else {
                    let _ = writeln!(err, "{line}");
                }
                let _ = err.flush();
            }
            if shown {
                let _ = writeln!(err);
            }
        })
    };
    let r = f();
    stop.store(true, Ordering::Relaxed);
    printer.thread().unpark();
    let _ = printer.join();
    r
}

/// Какой способ выполнить и помещается ли он. Ошибка — код выхода и объяснение.
fn decide(a: &Analysis, arg: ModeArg) -> Result<Mode, (u8, String)> {
    if !a.problems.is_empty() {
        return Err((
            EXIT_ERROR,
            t!(
                "в архиве есть записи, которые не получится распаковать (см. «Проблема:»)",
                "the archive has entries that cannot be unpacked (see “Problem:”)"
            )
            .into(),
        ));
    }
    let mode = match arg {
        ModeArg::Auto => a.preferred(),
        ModeArg::Normal => Some(Mode::Normal),
        ModeArg::Inplace => Some(Mode::InPlace),
        ModeArg::Stream => Some(Mode::Streaming),
    };
    let Some(mode) = mode else {
        return Err((
            EXIT_NO_SPACE,
            t!("не хватает места ни для одного способа распаковки", "not enough space for any unpacking method").into(),
        ));
    };
    let Some(opt) = a.option(mode) else {
        return Err((
            EXIT_ERROR,
            tf!("способ «{}» не подходит для этого архива", "method “{}” does not suit this archive", mode.title()),
        ));
    };
    if let Some(why) = &opt.unavailable {
        return Err((EXIT_ERROR, tf!("способ «{}» недоступен: {why}", "method “{}” is unavailable: {why}", mode.title())));
    }
    if !opt.fits {
        return Err((
            EXIT_NO_SPACE,
            tf!(
                "для способа «{}» не хватает места: нужно ~{}, свободно {}",
                "not enough space for method “{}”: needs ~{}, {} free",
                mode.title(),
                human(opt.need),
                human(a.free)
            ),
        ));
    }
    Ok(mode)
}

fn print_analysis(a: &Analysis) {
    println!("{}", tf!("Архив:         {} ({})", "Archive:     {} ({})", a.archive.display(), a.format));
    println!("{}", tf!("Распаковать в: {}", "Destination: {}", a.dest.display()));
    if a.strip_root {
        println!(
            "{}",
            t!(
                "               (корневая папка архива совпадает с этой папкой — лишней вложенности не будет)",
                "             (the archive's root folder matches this folder, so there will be no extra nesting)"
            )
        );
    }
    if let Some((done, total)) = a.resumed {
        println!(
            "{}",
            tf!(
                "Продолжаю прерванную распаковку: уже готово {done} из {total}",
                "Resuming interrupted unpacking: {done} of {total} already done"
            )
        );
    }
    println!(
        "{}",
        tf!(
            "Осталось:      {} файлов, {} папок; сжато {} -> распаковано будет {}",
            "Remaining:   {} files, {} folders; {} packed -> {} unpacked",
            a.files,
            a.dirs,
            human(a.packed),
            human(a.unpacked)
        )
    );
    if a.encrypted {
        println!("{}", t!("Файлы зашифрованы — понадобится пароль.", "The files are encrypted: a password will be needed."));
    }
    if a.leftovers > 0 {
        println!(
            "{}",
            tf!(
                "Пустых файлов, оставшихся от прошлой попытки распаковки, будет заменено: {}",
                "Empty files left by a previous attempt that will be replaced: {}",
                a.leftovers
            )
        );
    }
    println!("{}", tf!("Свободно на диске назначения: {}", "Free on the destination drive: {}", human(a.free)));
    let preferred = a.preferred();
    for o in &a.options {
        let mark = if Some(o.mode) == preferred { "→" } else { " " };
        let archive = if o.mode == Mode::Normal {
            t!("архив остаётся", "the archive is kept")
        } else {
            t!("архив удаляется", "the archive is deleted")
        };
        match &o.unavailable {
            Some(why) => {
                println!("{}", tf!("  {mark} {:<20} недоступно: {why}", "  {mark} {:<20} unavailable: {why}", o.mode.title()))
            }
            None => println!(
                "{}",
                tf!(
                    "  {mark} {:<20} нужно ~{}{}; {archive}{}",
                    "  {mark} {:<20} needs ~{}{}; {archive}{}",
                    o.mode.title(),
                    human(o.need),
                    if o.fits { "" } else { t!(" — НЕ ХВАТАЕТ", " (NOT ENOUGH)") },
                    if o.mode == Mode::Streaming {
                        t!(" (прерывание = потеря непрочитанной части)", " (interrupting loses the unread part)")
                    } else {
                        ""
                    }
                )
            ),
        }
    }
    for n in &a.notes {
        println!("{}", tf!("Заметка: {n}", "Note: {n}"));
    }
    if !a.conflicts.is_empty() {
        println!(
            "{}",
            t!(
                "\nВ папке назначения уже есть такие файлы (--overwrite, чтобы заменить, или -o другая папка):",
                "\nThe destination folder already has these files (--overwrite to replace them, or -o another folder):"
            )
        );
        for p in a.conflicts.iter().take(10) {
            println!("  {}", p.display());
        }
        if a.conflicts.len() > 10 {
            println!("{}", tf!("  …и ещё {}", "  …and {} more", a.conflicts.len() - 10));
        }
    }
    for p in &a.problems {
        println!("{}", tf!("Проблема: {p}", "Problem: {p}"));
    }
}

fn analysis_json(a: &Analysis, decision: &Result<Mode, (u8, String)>) -> serde_json::Value {
    let modes: Vec<_> = a
        .options
        .iter()
        .map(|o| {
            json!({
                "mode": o.mode.key(),
                "title": o.mode.title(),
                "need_bytes": o.need,
                "fits": o.fits,
                "available": o.unavailable.is_none(),
                "unavailable_reason": o.unavailable,
                "deletes_archive": o.mode != Mode::Normal,
            })
        })
        .collect();
    json!({
        "archive": a.archive,
        "volumes": a.parts,
        "format": a.format,
        "dest": a.dest,
        "strip_root": a.strip_root,
        "files": a.files,
        "dirs": a.dirs,
        "packed_bytes": a.packed,
        "unpacked_bytes": a.unpacked,
        "encrypted": a.encrypted,
        "free_bytes": a.free,
        "resumed": a.resumed.map(|(done, total)| json!({ "done": done, "total": total })),
        "leftovers": a.leftovers,
        "modes": modes,
        "auto_mode": a.preferred().map(Mode::key),
        "chosen_mode": decision.as_ref().ok().map(|m| m.key()),
        "ok": decision.is_ok(),
        "reason": decision.as_ref().err().map(|(_, why)| why),
        "exit_code": decision.as_ref().map_or_else(|(code, _)| *code, |_| 0),
        "conflicts": a.conflicts,
        "problems": a.problems,
        "notes": a.notes,
    })
}

fn local_time(t: std::time::SystemTime, fmt: &str) -> String {
    chrono::DateTime::<chrono::Local>::from(t).format(fmt).to_string()
}

fn cmd_check(args: CheckArgs, ctx: &Ctx) -> ExitCode {
    let (job, _) = match open(&args.src, args.output.clone(), ctx, false) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let a = job.analysis();
    let decision = decide(a, args.mode);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&analysis_json(a, &decision)).unwrap_or_default());
    } else {
        print_analysis(a);
        match &decision {
            Ok(mode) => println!("{}", tf!("Способ: {} — места хватает.", "Method: {}, there is enough space.", mode.title())),
            Err((_, why)) => println!("{}", tf!("\nИтог: {why}.", "\nResult: {why}.")),
        }
    }
    match decision {
        Ok(_) => ExitCode::SUCCESS,
        Err((code, _)) => ExitCode::from(code),
    }
}

fn cmd_list(args: ListArgs, ctx: &Ctx) -> ExitCode {
    let (job, _) = match open(&args.src, None, ctx, true) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let entries = job.entries();
    if args.json {
        let list: Vec<_> = entries
            .iter()
            .map(|e| {
                json!({
                    "path": e.path,
                    "dir": e.is_dir,
                    "size": e.size,
                    "packed": e.packed,
                    "mtime": e.mtime.map(|t| local_time(t, "%Y-%m-%dT%H:%M:%S")),
                    "encrypted": e.encrypted,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    for e in entries {
        println!(
            "{} {:>14} {:>14} {:16} {}{}",
            if e.is_dir { "D" } else { "F" },
            e.size,
            e.packed.map(|p| p.to_string()).unwrap_or_default(),
            e.mtime.map(|t| local_time(t, "%Y-%m-%d %H:%M")).unwrap_or_default(),
            e.path,
            if e.encrypted { " *" } else { "" }
        );
    }
    ExitCode::SUCCESS
}

/// Собирает файлы из потока на диск (для проверки потоковой выдачи).
struct FileSink {
    dir: PathBuf,
    file: Option<std::fs::File>,
    order: Vec<String>,
}

impl easyzip::StreamSink for FileSink {
    fn begin(&mut self, rel: &str) -> anyhow::Result<()> {
        let mut p = self.dir.clone();
        p.extend(easyzip::util::safe_parts(rel));
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.file = Some(std::fs::File::create(&p)?);
        self.order.push(rel.to_string());
        Ok(())
    }
    fn data(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        self.file.as_mut().expect("begin").write_all(buf)?;
        Ok(())
    }
    fn end(&mut self) -> anyhow::Result<()> {
        self.file = None;
        Ok(())
    }
}

fn cmd_extract(args: ExtractArgs, ctx: &Ctx) -> ExitCode {
    let (mut job, mut password) = match open(&args.src, None, ctx, true) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let sel = easyzip::Selection {
        paths: args.paths.iter().map(|p| easyzip::entry_path(p)).collect(),
        base: easyzip::entry_path(&args.base),
        ..Default::default()
    };
    if let Some(dir) = &args.stream_to {
        let plan = job.stream_plan(&sel);
        let mut sink = FileSink { dir: dir.clone(), file: None, order: Vec::new() };
        let r = job.stream_selected(&sel, password.as_deref(), ctx, &mut sink);
        let planned: Vec<String> = plan.iter().filter(|i| !i.is_dir).map(|i| i.rel.clone()).collect();
        for p in &plan {
            println!("plan: {} {} {}", if p.is_dir { "D" } else { "F" }, p.size, p.rel);
        }
        println!("order-matches: {}", planned == sink.order);
        return match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        };
    }
    let dest = args.output.clone().unwrap_or_else(|| PathBuf::from("."));
    loop {
        match with_progress(ctx, None, || job.extract_selected(&sel, &dest, password.as_deref(), ctx)) {
            Ok(files) => {
                for f in files {
                    println!("{}", f.display());
                }
                return ExitCode::SUCCESS;
            }
            // Имена открыты, а данные зашифрованы: пароль понадобился только сейчас.
            Err(e) if matches!(error_kind(&e), Some(EzError::NeedPassword)) && password.is_none() && can_ask() => {
                match ask_password() {
                    Some(pw) => password = Some(pw),
                    None => return need_password(),
                }
            }
            Err(e) => return fail(&e),
        }
    }
}

fn cmd_unpack(args: UnpackArgs, ctx: &Ctx) -> ExitCode {
    let (mut job, password) = match open(&args.src, args.output.clone(), ctx, !args.dry_run) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let a = job.analysis().clone();
    print_analysis(&a);
    let mode = match decide(&a, args.mode) {
        Ok(mode) => mode,
        Err((code, why)) => {
            println!("{}", tf!("\nИтог: {why}. Ничего не изменено.", "\nResult: {why}. Nothing was changed."));
            return ExitCode::from(code);
        }
    };
    println!("{}", tf!("Способ: {}", "Method: {}", mode.title()));
    if args.dry_run {
        return ExitCode::SUCCESS;
    }
    if !a.conflicts.is_empty() && !args.overwrite {
        report!(
            "{}",
            t!(
                "Ошибка: в папке назначения уже есть файлы из архива (список выше) — добавьте --overwrite, \
             чтобы заменить их, или укажите другую папку -o",
                "Error: the destination folder already has files from the archive (listed above): add --overwrite \
             to replace them or choose another -o folder"
            )
        );
        return ExitCode::from(EXIT_CONFLICT);
    }
    let deletes = mode != Mode::Normal || args.delete_archive;
    if deletes && !args.yes && a.resumed.is_none() {
        let warn = match mode {
            Mode::InPlace => t!(
                "исходный архив будет «съедаться» по мере распаковки и в конце удалится",
                "the source archive will be consumed while unpacking and deleted at the end"
            ),
            Mode::Streaming => t!(
                "исходный архив будет «съедаться» во время чтения; если прервать, непрочитанная часть пропадёт",
                "the source archive will be consumed while being read; if interrupted, the unread part is lost"
            ),
            Mode::Normal => t!("после распаковки исходный архив будет удалён", "the source archive will be deleted after unpacking"),
        };
        if !can_ask() {
            report!(
                "{}",
                tf!(
                    "Ошибка: нужно подтверждение — {warn}. Если владелец архива согласен, добавьте -y; \
                 чтобы архив остался, нужна обычная распаковка (--mode normal)",
                    "Error: confirmation needed: {warn}. If the archive's owner agrees, add -y; \
                 to keep the archive, use normal unpacking (--mode normal)"
                )
            );
            return ExitCode::from(EXIT_CONFIRM);
        }
        println!("{}", tf!("\nВнимание: {warn}.", "\nWarning: {warn}."));
        if !confirm(t!("Продолжить? [y/N]: ", "Continue? [y/N]: ")) {
            println!("{}", t!("Отменено, ничего не изменено.", "Cancelled, nothing was changed."));
            return ExitCode::from(EXIT_CONFIRM);
        }
    }
    let mut password = password;
    if a.encrypted && password.is_none() {
        if !can_ask() {
            return need_password();
        }
        password = ask_password();
        if password.is_none() {
            return need_password();
        }
    }
    let opts = RunOptions { mode, password, overwrite: args.overwrite, keep_archive: !args.delete_archive };
    let result = with_progress(ctx, Some(a.dest.clone()), || job.run(&opts, ctx));
    for line in ctx.progress.take_log() {
        easyzip::journal::info(tf!("Распаковка: {line}", "Unpacking: {line}"));
        println!("{line}");
    }
    match result {
        Ok(()) => {
            println!("{}", tf!("Готово: распаковано в {}", "Done: unpacked to {}", a.dest.display()));
            ExitCode::SUCCESS
        }
        Err(e) => match error_kind(&e) {
            Some(EzError::Cancelled) => {
                if mode == Mode::Streaming {
                    eprintln!(
                        "{}",
                        tf!(
                            "\nОстановлено. Непрочитанная часть архива потеряна, распакованное лежит в {}.",
                            "\nStopped. The unread part of the archive is lost, the unpacked files are in {}.",
                            a.dest.display()
                        )
                    );
                } else {
                    eprintln!(
                        "{}",
                        t!(
                            "\nОстановлено. Чтобы продолжить, запустите ту же команду ещё раз.",
                            "\nStopped. To continue, run the same command again."
                        )
                    );
                }
                ExitCode::from(EXIT_CANCELLED)
            }
            Some(_) => fail(&e),
            None => {
                report!("{}", tf!("\nОшибка: {e:#}", "\nError: {e:#}"));
                if mode == Mode::InPlace {
                    eprintln!(
                        "{}",
                        t!(
                            "Уже распакованные файлы на месте, остальное — в архиве. Запустите команду снова, чтобы продолжить.",
                            "The files already unpacked are in place, the rest is in the archive. Run the command again to continue."
                        )
                    );
                }
                ExitCode::from(EXIT_ERROR)
            }
        },
    }
}

/// Раскрыть `*` и `?` в имени файла: оболочки Windows этого не делают.
fn expand(files: Vec<PathBuf>) -> Vec<PathBuf> {
    fn fits(mask: &[char], name: &[char]) -> bool {
        match mask.first() {
            None => name.is_empty(),
            Some('*') => (0..=name.len()).any(|i| fits(&mask[1..], &name[i..])),
            Some(c) => name.first().is_some_and(|n| *c == '?' || c == n) && fits(&mask[1..], &name[1..]),
        }
    }
    let lower = |s: &std::ffi::OsStr| s.to_string_lossy().to_lowercase().chars().collect::<Vec<_>>();
    let mut out = Vec::new();
    for f in files {
        let mask = f.file_name().map(lower).unwrap_or_default();
        let dir = f.parent().filter(|p| !p.as_os_str().is_empty()).map_or_else(|| PathBuf::from("."), PathBuf::from);
        match std::fs::read_dir(&dir) {
            Ok(list) if mask.iter().any(|c| "*?".contains(*c)) => {
                let mut found: Vec<PathBuf> =
                    list.flatten().filter(|e| fits(&mask, &lower(&e.file_name()))).map(|e| e.path()).collect();
                found.sort();
                out.append(&mut found);
            }
            _ => out.push(f),
        }
    }
    out
}

fn cmd_add(args: AddArgs, ctx: &Ctx) -> ExitCode {
    use easyzip::add::{AddOptions, Existing, Level, add};
    use easyzip::util::plural;
    let files = expand(args.files);
    if files.is_empty() {
        report!("{}", t!("Ошибка: таких файлов нет", "Error: no such files"));
        return ExitCode::from(EXIT_ERROR);
    }
    let mut opts = AddOptions {
        into: args.to,
        password: password_of(&args.src),
        level: match args.level {
            LevelArg::Store => Level::Store,
            LevelArg::Fast => Level::Fast,
            LevelArg::Normal => Level::Normal,
            LevelArg::Max => Level::Max,
        },
        existing: match (args.overwrite, args.skip_existing) {
            (true, _) => Existing::Replace,
            (_, true) => Existing::Skip,
            _ => Existing::Ask,
        },
        encoding: args.src.encoding.clone(),
    };
    loop {
        match with_progress(ctx, None, || add(&args.src.archive, &files, &opts, ctx)) {
            Ok(r) => {
                for line in ctx.progress.take_log() {
                    println!("{}", tf!("Заметка: {line}", "Note: {line}"));
                }
                let archive = args.src.archive.display();
                if r.files + r.dirs == 0 {
                    println!(
                        "{}",
                        tf!("Добавлять нечего: всё уже есть в {archive}", "Nothing to add: everything is already in {archive}")
                    );
                    return ExitCode::SUCCESS;
                }
                let mut what = plural(r.files, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files"));
                if r.dirs > 0 {
                    what += &format!(", {}", plural(r.dirs, t!("папка", "folder"), t!("папки", "folders"), t!("папок", "folders")));
                }
                if r.replaced > 0 {
                    what += &tf!(", из них заменено: {}", ", replaced: {}", r.replaced);
                }
                if r.skipped > 0 {
                    what += &tf!("; пропущено: {}", "; skipped: {}", r.skipped);
                }
                let size = human(r.size_after);
                if r.created {
                    println!("{}", tf!("Готово: создан {archive} ({what}; {size})", "Done: created {archive} ({what}; {size})"));
                } else {
                    let before = human(r.size_before);
                    println!(
                        "{}",
                        tf!(
                            "Готово: в {archive} добавлено {what} ({before} → {size})",
                            "Done: added to {archive}: {what} ({before} → {size})"
                        )
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(e) if matches!(error_kind(&e), Some(EzError::NeedPassword)) && opts.password.is_none() && can_ask() => {
                match ask_password() {
                    Some(pw) => opts.password = Some(pw),
                    None => return need_password(),
                }
            }
            Err(e) => return fail(&e),
        }
    }
}

fn cmd_help(command: Option<String>) -> ExitCode {
    let mut cli = Cli::command();
    cli.build();
    let Some(name) = command else {
        let _ = cli.print_long_help();
        return ExitCode::SUCCESS;
    };
    match cli.find_subcommand_mut(&name) {
        Some(sub) => {
            let _ = sub.print_long_help();
            ExitCode::SUCCESS
        }
        None => {
            report!(
                "{}",
                tf!(
                    "Ошибка: нет команды «{name}». Команды: check, list, extract, unpack, add.",
                    "Error: no command “{name}”. Commands: check, list, extract, unpack, add."
                )
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn crash_handler(info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    let rec = unsafe { &*(*info).ExceptionRecord };
    if rec.ExceptionCode as u32 == 0xC000_0005 {
        eprintln!("ACCESS VIOLATION at {:?}, thread {:?}", rec.ExceptionAddress, std::thread::current().id());
        eprintln!("{}", std::backtrace::Backtrace::force_capture());
        std::process::exit(99);
    }
    0
}

fn main() -> ExitCode {
    #[cfg(windows)]
    if std::env::var_os("EASYZIP_DIAG").is_some() {
        unsafe { windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(crash_handler)) };
    }
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = Cli::parse_from(with_command(raw.clone()));
    let ctx = Ctx::new();
    {
        let cancel = ctx.cancel.clone();
        let _ = ctrlc::set_handler(move || cancel.store(true, Ordering::Relaxed));
    }
    // Справку в журнал не пишем: её часто смотрят, а случиться в ней нечему.
    if !matches!(cli.cmd, Cmd::Help { .. }) {
        easyzip::journal::init("cli");
        easyzip::journal::info(format!(
            "──── easyzip-cli {}: {}",
            env!("CARGO_PKG_VERSION"),
            easyzip::journal::redact_args(&raw[1..])
        ));
    }
    let code = match cli.cmd {
        Cmd::Check(args) => cmd_check(args, &ctx),
        Cmd::List(args) => cmd_list(args, &ctx),
        Cmd::Extract(args) => cmd_extract(args, &ctx),
        Cmd::Unpack(args) => cmd_unpack(args, &ctx),
        Cmd::Add(args) => cmd_add(args, &ctx),
        Cmd::Help { command } => return cmd_help(command),
    };
    let n = [0u8, EXIT_ERROR, 2, EXIT_NO_SPACE, EXIT_PASSWORD, EXIT_CONFIRM, EXIT_CONFLICT, EXIT_CANCELLED]
        .into_iter()
        .find(|&n| ExitCode::from(n) == code);
    match n {
        Some(0) => easyzip::journal::info(t!("easyzip-cli: готово (код 0)", "easyzip-cli: done (code 0)")),
        Some(n) => easyzip::journal::warn(tf!("easyzip-cli: завершено с кодом {n}", "easyzip-cli: finished with code {n}")),
        None => easyzip::journal::warn(t!("easyzip-cli: завершено с ошибкой", "easyzip-cli: finished with an error")),
    }
    code
}
