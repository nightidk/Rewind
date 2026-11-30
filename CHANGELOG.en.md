# Changelog

[Русский](CHANGELOG.md)

## 0.7.1

- Rewind automatically captures fullscreen apps directly on the selected display to reduce frame drops in recordings. When you return to the desktop, recording continues in the same buffer.
- Automatic capture preserves the appearance of the system cursor.
- The FPS indicator shows how often new frames arrive during hardware capture.

## 0.7.0

- The installer lets you choose a folder. Updates include the app and its libraries. You can keep your settings when uninstalling.
- The installer bundles FFmpeg libraries. Recording and saving replays run inside Rewind.
- The audio buffer keeps recording when the video encoder stalls.
- Settings are stored in `Documents\Rewind\settings.json`. Updates move the old file automatically.

## 0.6.1

- The buffer stays active if FFmpeg temporarily stops reading audio. When it resumes, Rewind fills the gap with silence and then restores live audio.
- Open **Settings → Updates → Logs** to see recording errors, audio device disconnects, and audio recovery events.

## 0.6.0

- Mute the microphone from the main window, overlay, or tray. Rewind records silence in its place while the buffer keeps recording.
- Added Windows Graphics Capture (WGC) to preserve custom cursors and their animation.
- The overlay takes focus when opened with `Alt+Z` and closes when you click another monitor.
- Fixed the overlay timer and notifications freezing during recording.
- Rewind shows what's new once after an update. The full release history is available in Settings.

## 0.5.1

- Update checks work independently of the GitHub REST API rate limit. Downloads show the percentage complete and estimated time remaining.
- `Alt+Z` closes the overlay without an extra click.

## 0.5.0

- Added a full-screen overlay for buffer controls, saving replays, and quick settings. You can customize its shortcut and move its panels.
- Added notifications when the buffer starts or stops.
- Added FFmpeg download progress. The detected path appears in Video settings.
- Fixed starting a recording with FFmpeg 9.1.

## 0.4.1

- Fixed update checksum verification on Windows systems without `Get-FileHash`.

## 0.4.0

- Record up to ten audio tracks. Mix system sound with the microphone on one track, or record a selected app on a separate track.
- The buffer keeps recording when an audio device disconnects or an app closes. Rewind records silence for that source until it returns.
- Check for updates manually or automatically in Settings. Download updates from GitHub and install them by restarting Rewind.
- The tray menu can start or stop the buffer. It stays open and shows the new state immediately.
- Launching Rewind again opens the running instance.

## 0.3.0

- Rewind can start when you sign in to Windows and turn on the buffer if it was running when you quit.
- If FFmpeg is missing, Rewind offers to download it, select an existing `ffmpeg.exe`, or exit.
- Added Browse buttons for the clips folder and FFmpeg path.
- Settings now include interface scaling from 80% to 150% and a GitHub link.
- Widened the monitor list and placed audio source settings two per row.
- Styled dropdowns and tooltips to match Rewind. Added `−` and `+` buttons to number fields and fixed the double focus outline.
- Added an English README and screenshots in both languages.
- `Rewind.exe` lists `nightidk` as the publisher and includes a copyright notice.

## 0.2.0

- Added Russian and English interfaces. Rewind uses the Windows language by default.
- When you close the window, Rewind can ask whether to exit or minimize to the tray. You can save the choice and change it later in Settings.
- Removed the permanent tray hint from the buffer screen.
- The first repository version included a Tauri 2 interface, bundled Montserrat, background export, and notifications on the primary display.
