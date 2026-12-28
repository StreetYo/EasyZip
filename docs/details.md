# EasyZip: the details

[Short description](../README.md) · [Русская версия](details.ru.md)

EasyZip can unpack archives “in place”: the archive gives its space back as it is unpacked, so you do not need room for
the archive and for the unpacked files at the same time. For example, a 20 GB archive on a disk with 7 GB free can be
unpacked right there.

It opens **ZIP, 7z, RAR (4 and 5, including multi-volume), TAR, tar.gz / tar.bz2 / tar.xz / tar.zst** and single
**.gz, .bz2, .xz, .zst** files. It can create archives and add files to them in all these formats except RAR and single
compressed files. Passwords work for ZIP (ZipCrypto, AES), 7z (including encrypted file names) and RAR.

The program speaks Russian if Windows does, and English otherwise.

## Programs

- `easyzip.exe` is the file manager. You can pass it a folder or an archive: `easyzip.exe D:\course.part1.rar`.
- `easyzip-cli.exe` does the same from the command line, for people as well as for scripts and AI agents. Full help:
  `easyzip-cli --help`; for one command: `easyzip-cli help COMMAND`; `-h` is the short version.

```powershell
easyzip-cli check D:\course.part1.rar                          # is there enough space, which methods are suitable
easyzip-cli list D:\archive.7z                                 # what is inside
easyzip-cli unpack D:\archive.zip                              # unpack (the archive is kept if space allows)
easyzip-cli unpack D:\course.part1.rar --mode inplace -y       # in place: little space, the volumes are deleted
easyzip-cli extract D:\archive.7z "Course/Lesson 2" -o D:\Out  # only what you need, the archive is not changed
easyzip-cli add D:\archive.zip D:\Photos D:\readme.txt         # add to an archive, or create it
```

For scripts: without a terminal the CLI asks nothing and exits with its own code instead (3: not enough space, 4: a
password is needed, 5: `-y` is needed, 6: such files already exist). The password can be passed in the
`EASYZIP_PASSWORD` variable. `check` and `list` support `--json`. Progress and errors go to stderr. Methods that delete
the source archive run only with `-y`. The old form without a command
(`easyzip-cli ARCHIVE [--dry-run | --list | --extract PATH…]`) still works.

## Installing

Download `EasyZip-Setup-<version>.exe` from the [releases page](https://github.com/StreetYo/EasyZip/releases/latest). It
installs the program only for you, so administrator rights are not needed. The default folder is
`%LOCALAPPDATA%\Programs\EasyZip`; you can change it. In the setup window you can choose:

- shortcuts in the Start menu and on the desktop;
- “Open archives in EasyZip by default” (zip, 7z, rar, tar, gz, tgz, bz2, tbz, tbz2, xz, txz, zst, tzst). Even without
  it EasyZip appears in “Open with” and in Settings → Apps → Default apps. If you have already picked another program for
  a file type (say, 7-Zip for zip), Windows does not let programs change that choice: the installer tells you so and
  opens the EasyZip page in Settings, where you confirm it yourself;
- the `easyzip` and `easyzip-cli` commands in the terminal (the program folder is added to PATH).

**Updating.** When it starts, and then every three hours, EasyZip asks GitHub whether there is a new version. If there
is, an “Update to …” button appears on the right of the title bar. There are no windows to close, and you can ignore the
button for as long as you like. When you click it, the installer is downloaded (the progress is shown on the button itself, a second click stops
it), checked against its SHA-256 checksum and installed; then the program reopens with the same tabs. The update waits
while something is being unpacked or added, or while other EasyZip windows or files from archives are open. To check
yourself: “⌄” → “Check for updates”; your current version is shown there too. GitHub receives only a request with the
program's name and version.

You can also update by hand: the installer of a newer version finds the installed program and updates it, keeping the
folder, shortcuts, file associations and PATH. If EasyZip is open, the installer offers to close it. The installer of
the same version offers to reinstall, and that of an older one warns you.

**Uninstalling**: Settings → Apps → Installed apps → EasyZip → Uninstall, or `uninstall.exe` in the program folder. Only
what the installer added is removed (plus the program's log and settings). The programs you used for archives before are
restored; your files and archives are not touched.

Without a window (for scripts and AI agents): `EasyZip-Setup-<version>.exe /S` installs or updates, `uninstall.exe /S`
removes. Options: `--dir FOLDER`, `--no-desktop`, `--no-start-menu`, `--no-default`, `--no-path`; the full list is
in `/?`. Exit codes: 0: done, 1: error, 2: wrong options, 3: EasyZip is running, 4: not installed, 5: a newer version
is installed (use `--allow-downgrade` to go back). PowerShell does not wait for programs with a window, so use
`Start-Process .\EasyZip-Setup-0.4.5.exe -ArgumentList '/S' -Wait`.

## The file manager

It works like File Explorer and 7-Zip File Manager at once:

- **Tabs** are right in the title bar: “+” or Ctrl+T opens one, the cross, the middle mouse button or Ctrl+W closes it,
  Ctrl+Tab switches. A folder or an archive can be opened in a new tab from the right-click menu. Each tab has its own
  panes, history and open archive; extraction goes on even if you switch to another tab.
- “This PC” shows the drives and how full they are. On the left there is a tree with quick access (Desktop, Downloads…)
  and drives. Each drive shows its free space and a bar of how full it is (red when less than 10% is left); the numbers
  update on their own. There is an address bar, back/forward/up, icons and file types from Windows, sorting by columns, and
  hidden files if you want them.
- A double click opens a file with its Windows program and an archive as a folder. Inside an archive you can walk
  through folders, open files (they are extracted to a temporary folder, as in 7-Zip, and deleted when no longer
  needed), open archives inside archives (“up” brings you back to the outer one), and extract the selection “to…” or
  next to the archive.
- **Unpack** handles the whole archive: a window with the space calculation and a choice of method. Below it is the
  progress: how much is done, how long it took and how long is left. When it is finished, the result folder opens.
- **Add to archive** is a button and an item in the right-click menu; see “Adding to archives”.
- The main buttons are at the bottom right: “Add to archive” (“Add” in an open archive), “Unpack” and “Two panes”. The
  “⌄” button to the left of the tabs is the menu: the list of tabs, hidden files, **the window background** (frosted
  glass, light or dark), the log, checking for updates. Everything else is in the right-click menu and on the keyboard.
- While files are being extracted, a line above the status bar shows the percentage, how long is left, how much is done and
  the speed. The speed and the time left are a moving average: the longer the work, the steadier it is (from 20 seconds to
  2 minutes).
- **Selecting** works by clicking (with Ctrl and Shift), from the keyboard or with a selection box, as in File Explorer:
  press an empty place in the list or in a row and drag. With Ctrl the box toggles the files it touches, with Shift it adds
  them; at the edge the list scrolls by itself, and Esc brings the previous selection back. Dragging the icon, the name or
  a row that is already selected drags the files.
- File operations: new folder, renaming, deleting to the Recycle Bin or **permanently** (Shift+Delete, with a separate
  confirmation), copying and pasting through the clipboard (works together with File Explorer), properties, “Show in
  File Explorer”.
- **Two panes**, as in 7-Zip (the “Two panes” button or F9): Tab switches panes, F5 copies the selection to the other
  pane (extracts from an archive, adds to an archive), F6 moves it.
- **Dragging** works from the window to File Explorer, the desktop, a browser and so on, and between the panes. Dragging
  to the other pane **moves** files (copies with Ctrl); from an archive it extracts them right into that folder; into an
  open archive it adds them, and the original files stay.
- **Files that are already there**: when you extract into a folder that already has files with the same names, EasyZip asks
  whether to replace them, skip them or cancel.

When you drop files from an archive into a File Explorer folder or onto the desktop, EasyZip **unpacks them there
itself**, without a temporary folder; the progress is shown at the bottom of its window. The archive does not change.

If the folder cannot be determined (the folder tree, a shortcut, a phone) or needs administrator rights, File Explorer
takes the files itself: EasyZip hands them over as “virtual” files, and a Windows dialog shows the progress. This is
slower, especially on a hard disk. Programs that do not understand virtual files (browsers, messengers) get an ordinary
list of files, which are first extracted to a temporary folder on the system drive.

If the files are encrypted and you have not entered the password yet, EasyZip asks for it right after you drop them, in its
own window, and then unpacks the files into the folder where you dropped them. File Explorer does not wait meanwhile. A
wrong password is rejected at once, the right one is remembered until the archive is closed. If the folder already has such
files, EasyZip asks whether to replace them. “Cancel” copies nothing. If you drop onto something other than an open folder
(the folder tree, a shortcut), you choose the folder after the password; for other programs, drag the files once more.

| Keys | Action |
|---|---|
| Enter / double click | open |
| Backspace, Alt+↑ | up |
| Alt+← / Alt+→ | back / forward |
| F5 | refresh (with two panes: copy to the other one, or add if an archive is open there) |
| F6 | move to the other pane |
| F9 / Tab | two panes / switch pane |
| Ctrl+R | refresh |
| Ctrl+T / Ctrl+W | new tab / close tab |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous tab |
| F2 | rename |
| Delete | to the Recycle Bin |
| Shift+Delete | delete permanently (with confirmation) |
| Ctrl+C / Ctrl+X / Ctrl+V | copy / cut / paste (in an open archive: add) |
| Ctrl+A | select all |
| Ctrl+Shift+N | new folder |
| Ctrl+L | address bar |
| Alt+Enter | properties |
| letters | jump to a file by the beginning of its name |

### Temporary files

They are needed in only three cases and are kept in `%TEMP%\EasyZip\<process number>`. Small ones (up to 100 MB per
operation) stay until EasyZip is closed: the program that received them may need them later. Large ones are deleted as
soon as they are no longer needed:

| What for | When large ones are deleted |
|---|---|
| a file from an archive is open in a Windows program | the program was closed and nobody has had the file open for a minute |
| dragging to a program without stream support (browser, messenger) | nobody has had the files open for a minute |
| an archive inside an archive is open | as soon as no pane shows it |

While any program has a file open, it is not deleted. If small files add up to more than 500 MB, the oldest unused ones
are deleted. If extraction fails or is cancelled, its files are deleted at once. Closing EasyZip deletes everything, and
if the program crashed, the next start cleans up. Dragging to File Explorer, “Extract” and “Unpack” create no temporary
files.

### Log, background and language

Everything the program did (opening, extracting, adding, dragging, password checks, errors) is written to
`%LOCALAPPDATA%\EasyZip\logs\easyzip.log`. The “Log” button at the bottom left opens it. `easyzip-cli` and the installer
write there too. Passwords never get into the log: in recorded commands they are replaced with `***`. A log larger than
4 MB becomes `easyzip.old.log` at the next start. The `EASYZIP_LOG_DIR` environment variable changes the folder.

“Frosted glass” is a dark translucent background with the blurred desktop behind it. The blur is drawn by Windows 11
(22H2 or newer); on older systems the background has the same colour but is opaque. Settings are kept in
`%LOCALAPPDATA%\EasyZip\settings.json`. The log and the settings are deleted together with the program.

The language can be set with the `EASYZIP_LANG` environment variable (`ru` or `en`); it works for all the programs.

## Adding to archives

**To an open archive** files are added to the folder you are looking at: with the “Add” button, Ctrl+V, F5 from the
other pane, or by dragging from File Explorer or the other pane. The original files stay where they are, even if you
“cut” them. A single archive dropped onto the window is opened; to put it inside another one, paste it with Ctrl+V or use
the button.

**From an ordinary folder**: select files and click “Add to archive” at the bottom or in the right-click menu. You
choose the name, format, compression level and password. If there is already an archive with this name, the files are
added to it.

If the archive already has such files, EasyZip asks whether to replace them, skip them or cancel. The command line exits
with code 6 instead; answer in advance with `--overwrite` or `--skip-existing`.

| Format | New files | Replacing files |
|---|---|---|
| ZIP, 7z, TAR | written to the end of the archive, no second copy on the disk | the archive is written anew next to the old one and needs as much space as the archive takes |
| TAR.GZ, TAR.BZ2, TAR.XZ, TAR.ZST | the archive is written anew next to the old one | the same |
| RAR, single GZ, BZ2, XZ, ZST | not possible | not possible |

- **A failure does not spoil the archive.** After an error or a cancellation the archive returns to its previous state.
  If the program was killed or the power went out, the archive is restored the next time EasyZip opens it: while writing,
  a small `<archive>.easyzip-undo` file is kept next to it for this. An unfinished copy is deleted then too.
- **Password.** If the files in the archive are encrypted, new ones are encrypted with the same password (AES-256), and
  EasyZip checks it first. Hidden file names in a 7z stay hidden; a new 7z with a password hides the names too. A ZIP
  password may only have Latin letters, digits and symbols: with other letters some programs could not open the archive.
- **Already compressed files** (photos, videos, archives) are put into ZIP and 7z without compressing them again: it
  saves almost nothing and takes a lot of time. “Best” compression compresses everything.
- Links to folders are not followed and are skipped (a message tells you so); hidden files are added.

## Ways to unpack

| Method | Source archive | How space is freed | If interrupted |
|---|---|---|---|
| **Normal** | **is kept** | it is not: you need room for everything unpacked, as in 7-Zip | nothing is lost |
| **In place** | is deleted | after every finished file (in 7z, after every block) | can be continued: start it again |
| **Streaming** | is deleted | continuously, while reading | the unread part of the archive is lost |

The program calculates how much space each method needs. The normal one is selected if there is enough space, so the
archive is kept. The other two are suggested only when there is no other way, and start only after you tick the box that
says you understand the archive will be deleted. The command line (`--mode auto`) chooses the same way and runs the
methods that delete the archive only after a confirmation (without a terminal, only with `-y`).

Streaming is for archives whose files cannot be extracted one by one: tar.gz and other compressed streams, and “solid”
RAR. The whole stream is checked first (checksums), so a damaged archive will not start to be “eaten”.

## How it works

- **ZIP, TAR, 7z**: files (in 7z, blocks) are unpacked from the end of the archive to its beginning, and the archive is
  cut after each one. The directory, which is stored at the end, is kept in the `<archive>.easyzip` state file, so an
  interrupted operation can be continued.
- **RAR** is unpacked by the UnRAR library in one pass. EasyZip reads the headers of all volumes in advance to know where
  the data of each file is, and after each portion of finished files it punches holes in the volumes (NTFS sparse
  files). The headers stay, so the archive can still be opened.
- **Compressed streams**: holes are punched in the part of the archive that has been read, with a small delay.
- **Speed**: when the archive is kept (normal unpacking, “Extract”), several files are unpacked at once: files in ZIP, TAR
  and RAR5, blocks in 7z. Solid RAR and old RAR4 archives are read one file at a time. On hard disks, flash drives and
  network folders EasyZip also works one file at a time, because jumping between files would only slow them down. If the
  archive and the folder are on the same hard disk, large files in ZIP, TAR and 7z are read and written in turns, in
  portions of up to 64 MB.
- **Adding**: in ZIP, 7z and TAR only the “tail” of the archive is overwritten, that is, the directory or the closing
  zeros. The old tail is saved to `<archive>.easyzip-undo` first; the finished archive is read again, and only then is
  that file deleted. When an archive is written anew, it replaces the old one at the very end. Old 7z blocks and ZIP
  files are moved without recompressing.

Space is freed only after a file has been written, checked (CRC) and flushed to the disk. A wrong password is detected
before anything in the archive changes.

## Building

You need Rust (stable) and Visual Studio Build Tools (C++) to build UnRAR, zstd and xz.

```powershell
cargo build --release
```

The programs are `target\release\easyzip.exe` and `target\release\easyzip-cli.exe`. A release, that is, the installer and
both programs, is built by a script, which also makes sure that paths from your computer do not get into the programs:

```powershell
pwsh tools\release.ps1     # → dist\EasyZip-Setup-<version>.exe
```

`make_setup` attaches the compressed programs to `easyzip-setup.exe` (the layout is described in
`src/bin/easyzip-setup/payload.rs`). The version comes from `Cargo.toml`: raise it before a release, otherwise the
installer will take it for the same version. Icons, version information and the manifest are added by `build.rs` (it needs
`rc.exe` from the Windows SDK, which comes with Build Tools).

For installed copies to see the new version, create a GitHub release tagged `v<version>` and attach the installer under
the same name:

```powershell
gh release create v0.4.5 dist\EasyZip-Setup-0.4.5.exe --title "EasyZip 0.4.5" --notes "What is new"
```

The texts are stored in the code in pairs: `t!("Открыть", "Open")`, or `tf!(…)` with substitutions (see `src/lang.rs`).

`vendor/unrar` is a copy of the `unrar` 0.5.8 crate with two changes: a fixed out-of-bounds read of a volume name, which
sometimes crashed the program when moving to the next volume, and `OpenArchive::stream`, which unpacks a file in portions
without writing it to the disk (for dragging as a stream).

## Limitations

- Space in the middle of a file (RAR, compressed streams) can be freed only on NTFS. ZIP, 7z and TAR are cut from the end
  and work on any disk.
- RAR with encrypted file names (`rar -hp`) can only be unpacked the normal way: without the password it is not known
  where the data is.
- The largest file (or 7z block) is unpacked completely before its space is freed, so some spare room is needed.
- Symbolic links from TAR are created in Windows only if you have the rights, otherwise they are skipped (see the log).
- An archive or a folder dropped from File Explorer onto an ordinary folder is opened, not copied there.
- Files inside an archive cannot be deleted or renamed.
- You cannot add files to self-extracting ZIPs (`.exe`), to an archive that is inside another archive, or to an archive
  that is already being unpacked in place.
- When files in a ZIP or TAR are replaced and there is no room for a second copy, the new versions are written to the end
  while the old ones stay inside and take up space, although they are no longer visible.
- When File Explorer itself takes the files dragged from an archive (see “Dragging”), files with paths longer than 259
  characters are not copied or stop the copying. EasyZip tells you about it; use “Extract to…” from the right-click menu.
  The EasyZip window is busy during such copying (as in 7-Zip).
- The program has not been tested on Windows 10.

## Licenses

The EasyZip code is under the [MIT license](../LICENSE). RAR files are unpacked by the UnRAR code © Alexander Roshal
([its license](licenses/UnRAR.txt)): it is free to use, but it must not be used to build a RAR-compatible archiver. That is why EasyZip cannot create RAR files.
