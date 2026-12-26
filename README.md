# EasyZip

[Русская версия](README.ru.md)

A file manager for Windows that opens archives like ordinary folders. And when the disk is almost full, it can still
unpack a big archive: say, a 20 GB one with only 7 GB free.

![EasyZip: a folder on the left, an open archive on the right](docs/screenshot.png)

## What it does

- **Unpacks without extra space.** If there is not enough room for both the archive and its files, EasyZip can delete
  the archive bit by bit while unpacking it. It always asks first. If there is enough room, the archive stays.
- **Opens archives like folders.** Look inside, open a file, drag out just what you need.
- **Creates archives and adds files to them.** Drop files onto an open archive, or select them and click
  “Add to archive”. You can set a password.
- **Tabs, two panes, drag and drop** and the keyboard shortcuts you know from File Explorer and 7-Zip.
- **Does not nag.** When there is an update, a button appears in the title bar. No pop-ups.
- **Speaks English and Russian**, whichever your Windows uses.

| | Unpack | Create and add files |
|---|---|---|
| ZIP, 7z | yes | yes |
| TAR, TAR.GZ, TAR.BZ2, TAR.XZ, TAR.ZST | yes | yes |
| GZ, BZ2, XZ, ZST (a single file) | yes | no |
| RAR | yes | no, only WinRAR can |

## Install

Download `EasyZip-Setup` from the [latest release](https://github.com/StreetYo/EasyZip/releases/latest) and run it. No
administrator rights needed. The installer is not signed, so Windows may warn you about an unknown publisher.

Made and tested on Windows 11.

## Command line

```powershell
easyzip-cli unpack D:\photos.zip
easyzip-cli add D:\photos.zip D:\new.jpg
easyzip-cli --help
```

## Want the details?

How it frees space, what happens if you stop halfway, all the shortcuts, how to build it:
[the detailed guide](docs/details.md).

## License

[MIT](LICENSE). RAR files are unpacked by the UnRAR code, which has its [own license](docs/details.md#licenses).
