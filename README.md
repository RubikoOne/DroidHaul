<p align="center"><img src="assets/icon.png" width="96" alt=""></p>

# DroidHaul

Fast, reliable file transfer between Windows and Android devices, over MTP or ADB.

Copying to and from a phone in Windows Explorer is slow, stalls on big folders, and
gives up without telling you what was left behind. DroidHaul is a dual-pane file
manager that plans each copy before it starts, retries what fails, checks at the end
that every file arrived at full size, and picks up where it left off if the cable
comes loose.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-dark.png">
  <img src="docs/screenshot-light.png" alt="DroidHaul copying photos from a phone's Camera folder to a folder on the PC, with the USB 3 link speed and copy progress shown">
</picture>

## Features

- **Two ways to connect.** Plain MTP (works with any Android phone, nothing to set
  up) or ADB (much faster for many small files; needs USB debugging). If ADB stops
  responding in the middle of a job, the job continues over MTP.
- **Copies you can trust.** Exact totals before starting, retries per file, and a
  final re-listing of every destination folder that re-copies anything missing or
  short. You can also have every copied file read back and compared byte for byte.
- **Nothing half-written.** Files are written under a temporary name and renamed
  only once complete. Replacing a file never deletes the old one first.
- **Survives disconnects.** Unplugging pauses the job; plug back in and it resumes.
- **Name conflicts:** skip files of the same size (the default), skip, replace or
  keep both.
- **Dual-pane window.** PC on the left, device on the right, with multi-select,
  sorting, filtering, breadcrumbs and typed paths. Copy with the arrow buttons,
  Ctrl+Enter or by dragging between the panes.
- **Drag and drop with Explorer** in both directions, including files from inside
  zip archives.
- **Copy and paste from Explorer.** Copy files in Explorer (or any file manager),
  then press Ctrl+V in the device pane or right-click and choose **Paste**.
  Right-clicking a device folder offers **Paste into folder**. It works the other way too:
  press Ctrl+C on device files and paste them in Explorer (they're copied off the device
  when you paste) or in DroidHaul's PC pane.
- **Backups that copy only what's new.** Open a device folder (say DCIM/Camera) and a PC
  folder, then choose **Back up** in the Backups menu (the box icon at the top). Each run
  copies only the files earlier runs haven't, even if you've since moved or renamed them
  on the PC, and can remove photos from the device once their copies are checked.
- **Thumbnails.** The grid button above each pane shows photos and videos as a grid of
  thumbnails. On the device they come from the preview each photo carries (a small read,
  not the whole file) or the device's own thumbnails; on the PC from Windows.
- **Search in subfolders.** Type in the filter box (Ctrl+F) and press Enter to look
  through the open folder and every folder inside it. Matches show where they are and
  can be copied, moved or deleted like any other file.
- **Pinned folders.** Pin the folders you use most (the pin button above each pane) to get
  back to them in one click. The device side also suggests common ones such as Camera and
  Downloads. Device pins are kept by name, so they work over MTP and ADB alike.
- **Sizes and space.** Right-click folders and choose **Calculate size** to add them up.
  The PC pane shows the free space on its drive, and a copy stops before it starts when
  the PC drive or the device doesn't have room for it.
- **Move as well as copy.** Choose **Move to PC** / **Move to <device>** from the
  right-click menu, or hold Shift while dragging across. Each original is deleted only
  once its copy has been checked at the destination; anything that didn't copy stays.
- **Cut, copy and paste on the device.** Ctrl+X or Ctrl+C device files, then paste them
  into another device folder: the device copies or moves them itself where it can (MTP
  MoveObject/CopyObject, or `cp`/`mv` over ADB), and the result is checked. Devices
  that can't do that get the files relayed through the PC. Cut device files pasted in
  Explorer are moved too.
- **Transfer strip** with progress, speed, ETA, pause, cancel and retry. Transfers queue
  up and run one after another; **Run now** puts one ahead of the rest, and there's
  pause all and cancel all.
- **Shows the USB link** (USB 2.0, USB 3 at 5 Gb/s...) next to the device, and
  explains what limits the speed, such as a USB 2.0 cable on a phone and PC that
  both support USB 3.
- **Keeps itself up to date.** New versions download in the background and install
  when you restart or close the app.
- **Command-line tool** for scripting, benchmarking and stress-testing a device.

## Requirements

- Windows 10 or 11 (64-bit).
- An Android device connected over USB and set to **File transfer** mode.
- For ADB (optional): USB debugging enabled on the device, and
  [Android platform-tools](https://developer.android.com/tools/releases/platform-tools)
  installed. `adb.exe` is found on `PATH`, in the Android SDK folder, or in
  `C:\platform-tools`. Without it, DroidHaul uses MTP.

## Install

Download **DroidHaul-win-Setup.exe** from the
[Releases page](https://github.com/RubikoOne/DroidHaul/releases/latest) and run
it. It installs for your user only (no administrator rights needed), adds DroidHaul
to the Start menu and the desktop, and can be removed from **Settings → Apps**.

Prefer not to install? **DroidHaul-win-Portable.zip** runs from any folder.

DroidHaul isn't code-signed, so Windows SmartScreen warns about it the first time.
Choose **More info → Run anyway**.

### Updates

When DroidHaul starts, it checks the Releases page for a newer version and downloads
it in the background. An **Update to x.y.z** button then appears at the top right:
click it to restart into the new version, or just keep working and the update
installs when you close DroidHaul. You can turn the check off in Settings (the gear
icon).

## Using the window

| Keys | Action |
| --- | --- |
| Ctrl+Enter | Copy the selection to the other pane |
| Ctrl+X / Ctrl+C / Ctrl+V | Cut / copy / paste, on the device or with Explorer |
| Shift+drag | Move instead of copy |
| Drag from empty space or the Size/Modified columns | Draw a box to select (hold Ctrl to add to the selection) |
| Alt+Left / Alt+Right, mouse back/forward buttons | Back / forward |
| Backspace | Up one level |
| Space / Ctrl+A | Check one / all |
| Ctrl+F / Ctrl+L | Filter / type a path |
| Del | Delete (to the Recycle Bin on the PC side) |
| F2 | Rename |
| F5 | Refresh |
| Tab | Switch panes |

Settings are saved in `%APPDATA%\DroidHaul\settings.txt`. By default DroidHaul
reopens the folders you last used; untick **Open the last folders at startup** in
Settings to always start at This PC and the device root instead.

## Command line

`droidhaul-cli.exe` sits next to `DroidHaul.exe` (for an installed copy, in
`%LOCALAPPDATA%\DroidHaul\current`).

```
droidhaul-cli devices
droidhaul-cli usb
droidhaul-cli ls "Internal shared storage/DCIM"
droidhaul-cli pull "Internal shared storage/DCIM/Camera" D:\Photos
droidhaul-cli push D:\Music "Internal shared storage/Music"
droidhaul-cli --adb --verify pull "Internal shared storage/Download" .
```

Run it with no arguments for every command and option. Set `DROIDHAUL_DEBUG=1` to
print a debug log.

Set `DROIDHAUL_DEMO=1` to run the window with a made-up phone and no real devices;
the screenshots above come from it. It doesn't read or change your settings.

## Building from source

Needs Rust 1.91 or newer with the MSVC toolchain.

```
cargo build --release
cargo test --release
```

The binaries end up in `target\release\`. The tests run the transfer engine against
an in-memory device that can simulate disconnects, short writes and corrupted copies,
so they don't need a phone.

To build the installer as well (needs the .NET SDK for Velopack's `vpk` tool):

```
pwsh scripts/package.ps1
```

This writes the installer, the portable zip and the update packages to
`dist\releases\`. The app icon is drawn by `tools/make_icon.py` (needs Pillow).

## Releasing

1. Bump `version` in `Cargo.toml` and commit.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.
3. GitHub Actions builds the installer and update packages and publishes them as a
   release. Installed copies offer the update the next time they start.

Tags must match the version in `Cargo.toml`, or the release step stops.

## License

[MIT](LICENSE). Icons come from [Phosphor](https://phosphoricons.com/) (MIT,
see `assets/Phosphor-LICENSE-MIT.txt`).
