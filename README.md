# Auto Compact (`AutoCompactService`)

A lightweight, GUI-free Windows 11 background service written in Rust that automatically compresses newly created and modified files using native Windows WOF (Windows Overlay Filter) compression — similar to transparent compression in Btrfs.

## Features

- **Native Win32 WOF Compression**: Uses `DeviceIoControl` (`FSCTL_SET_EXTERNAL_BACKING`) directly from the service process without spawning `compact.exe` subprocesses.
- **Safe for Active Writes**: Combines a configurable debounce delay with an exclusive open check (`share_mode = 0`) and backoff retries, ensuring installers, downloaders, and Windows Defender finish writing before compression starts.
- **Configurable Algorithms**: Supports `xpress4k`, `xpress8k`, `xpress16k` (default), and `lzx` via `config.ini`.
- **Smart Filtering**:
  - Skips files smaller than `min_size_kb` (default `64 KB`).
  - Skips system, sparse, offline, OneDrive Files On-Demand placeholders, and reparse-point files.
  - Skips incompressible or problematic formats listed under `[exclude_ext]` (archives, disk images, media, databases, temp/partial downloads).
- **Environment Variable Expansion**: Supports `%ProgramFiles%`, `%ProgramData%`, `%USERPROFILE%`, `%LOCALAPPDATA%`, and `%APPDATA%` in `[paths]`, automatically resolving real user profiles under `C:\Users\*` even when running as `LocalSystem`.
- **Low System Impact**: Runs at `BELOW_NORMAL_PRIORITY_CLASS` with a bounded worker pool.
- **Daily Rotating Logs**: Writes logs to `logs\auto-compact.log` next to the executable.

## Building from Source

Requires Rust (`x86_64-pc-windows-msvc` toolchain):

```powershell
cargo build --release
```

The binary will be created at `target\release\auto-compact.exe`.

## Configuration (`config.ini`)

Place `config.ini` in the same directory as `auto-compact.exe`:

```ini
[settings]
; Compression algorithm: xpress4k, xpress8k, xpress16k, lzx
algorithm = xpress16k
; Seconds to wait after the last file modification before compressing
debounce_secs = 15
; Minimum file size in KB
min_size_kb = 64
; Maximum concurrent compression worker threads
workers = 2

[exclude_ext]
; Archives & installers
zip, 7z, rar, gz, bz2, xz, zst, lz4, tgz, cab, msi, appx, msix, nupkg, jar, whl
; Disk images & VM disks
vhd, vhdx, vmdk, vdi, qcow2, img, iso, dmg, esd, wim, swm
; Video & audio
mp4, mkv, avi, mov, wmv, webm, flv, m4v, ts, mp3, flac, ogg, opus, aac, m4a, wma
; Images & game assets
jpg, jpeg, png, webp, avif, gif, heic, dds, pak, vpk, bsa, ba2
; Databases, logs & partial/temp downloads
db, sqlite, sqlite3, mdf, ldf, log, tmp, temp, part, crdownload, !ut, !qb, lock, lck

[paths]
D:\Games
D:\Software
%USERPROFILE%\scoop
%USERPROFILE%\AppData\Local\Programs
```

## Usage

### 1. Test in Console Mode (Optional)

Run in the foreground to verify config parsing and directory watching:

```powershell
.\auto-compact.exe --console
```

### 2. Clear Classic NTFS Compression Flags (Optional)

If any watched directory (or its parent directories) has the classic NTFS compression attribute enabled, new files will be compressed with LZNT1 upon creation. Run `disable-ntfs-compression.bat` **as Administrator** to clear folder-level NTFS compression flags along the ancestor chain and inside the configured `[paths]` without touching system directories.

### 3. Install & Start as a Windows Service

Open a terminal **as Administrator**:

```powershell
.\auto-compact.exe --install
sc start AutoCompactService
```

The service is registered with `AutoStart` and runs under `LocalSystem`.

### 4. Uninstall the Service

From an **Administrator** terminal:

```powershell
.\auto-compact.exe --uninstall
```

## Notes

- WOF compression (`XPRESS4K`/`8K`/`16K`/`LZX`) is designed for read-mostly files. When a compressed file is opened for modification, Windows automatically decompresses it; the service will re-compress it after the debounce period once writes complete.
- Avoid adding directories with active databases, virtual machine disks, or in-progress torrent downloads.
