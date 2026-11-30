# Rewind

[Русский](README.md)

Instant replay for Windows.

[Download Rewind](https://github.com/nightidk/Rewind/releases/latest)

[Changelog](CHANGELOG.en.md)

![Rewind replay buffer](docs/screenshots/buffer-en.png)

## Features

- Replay buffer from 10 seconds to 30 minutes, with a five-minute default.
- Automatic capture switches between the desktop and fullscreen apps on the selected display within the same buffer. Resolution, frame rate, and bitrate are configurable. Supports NVIDIA NVENC, AMD AMF, and Intel Quick Sync on compatible hardware.
- Up to ten audio tracks from system audio, the microphone, or individual apps. Per-app capture is available on Windows 10 version 2004 or later and Windows 11.
- H.264, H.265, or AV1 export. H.264 clips retain the original video stream.
- Recording controls in the system tray and fullscreen overlay. Notifications for buffer start, stop, saves, and errors.

| Video settings | Audio settings |
| --- | --- |
| ![Video capture and export settings](docs/screenshots/video-en.png) | ![Audio sources and track routing](docs/screenshots/audio-en.png) |

## Usage

1. Run the `Rewind.exe` installer or extract `Rewind-portable.zip` and run `Rewind.exe` from the archive. In the app, select **Start buffer**.
2. Save a replay with the hotkey set under **Video**. The default is **Alt + F10**. You can also save from the main window, tray menu, or overlay.
3. Open the MP4 with **Open** or find it in the **Clips folder**.

Left-click or right-click the tray icon to open the tray menu, where you can start or stop the buffer. Double-click it to open the main window. By default, closing the window asks whether to quit or minimize to the tray. You can change the language, interface scale, and close behavior under **Settings**.

Enable **Start with Windows** in Settings to open Rewind when you sign in. If the buffer was running, a fresh buffer starts when Rewind launches automatically.

To record an app on its own, open it and select it in a track’s dropdown under **Audio**. A closed app contributes silence. Its audio resumes on the same track when it reopens.

In **Settings**, you can disable automatic update checks or check manually. Rewind offers to download new versions from GitHub Releases and installs the update after recording stops and you confirm the restart.

Updating from v0.6.1 launches the installer. Starting with v0.7.0, Rewind downloads the portable archive for newer releases and replaces the program files in the current folder.

Rewind stores settings in `Documents\Rewind\settings.json`. Logs and the buffer stay in the installation folder. Recording continues while the app is in the tray. Quitting clears the temporary buffer files. After a clip is saved, the buffer starts filling again. By default, clips go in the `Rewind` subfolder of your Windows Videos folder. Updates retain the clip folder from settings.

## Overlay

Press **Alt + Z** or select **Overlay** in the main window or tray menu. From the overlay you can start or stop the buffer and save a replay. Stop the buffer to change its length, frame rate, or clip codec.

Select **Move widgets**, drag the widgets into place, and select **Lock widgets**. The layout persists after a restart. You can reset the layout or change the shortcut under **Settings**.

![Rewind fullscreen overlay](docs/screenshots/overlay-en.png)

[Widget placement mode](docs/screenshots/overlay-layout-en.png)

## Build

Requires Windows 10 or 11, Microsoft Edge WebView2 Runtime, Rust 1.90 or later with an MSVC target, and Visual Studio Build Tools with C++ and the Windows SDK. The interface uses Tauri 2. Capture and export use Rust, WASAPI, and FFmpeg.

```powershell
cargo build --release --locked
```

To build the installer, point Cargo to the extracted Windows x64 FFmpeg Shared SDK containing the `bin`, `include`, and `lib` directories. [FFmpeg build](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-10-31-12-59)

```powershell
$env:REWIND_FFMPEG_SDK = 'C:\SDK\ffmpeg-N-128227-g4811625b5f-win64-gpl-shared'
cargo build --release --locked
Start-Process -FilePath target/release/rewind.exe -ArgumentList '--make-installer', 'dist/Rewind.exe' -Wait
```

The `Rewind.exe` installer sets up the app for the current user in a `Rewind` subfolder of the selected folder. Updates move the old settings file to Documents if there is no copy there yet. Uninstall from Windows Settings and choose whether to delete user settings.

For development, you can build without `REWIND_FFMPEG_SDK` and run Rewind with an external FFmpeg executable.

## Checks

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

For capture and export tests, put FFmpeg and FFprobe in `PATH` and run `cargo test --locked recorder::tests -- --include-ignored`.

## License

Rewind's source code is available under the [MIT License](LICENCE). Builds linked against the bundled FFmpeg libraries are subject to [GPL-3.0-or-later](https://spdx.org/licenses/GPL-3.0-or-later.html). The license texts are included in `ffmpeg-native/FFmpeg-LICENSE.txt`. [FFmpeg source and build recipe](docs/ffmpeg-source.md)

Montserrat is distributed under the [SIL Open Font License 1.1](ui/fonts/OFL.txt).
