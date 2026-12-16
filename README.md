# FotoSwipe

Sort photos, videos, music and documents on Windows. Swipe right to keep a file
or left to mark it for deletion. Press **Enter** to review your choices before
applying them.

## First session

1. [Build the portable app](#build) and keep the EXE and DLL together.
2. Open a folder of test copies. Try **→** to keep, **←** to reject and **Ctrl+Z** to undo.
3. Review linked files and the favorites setting before confirming. A single
   card can include a RAW image, JPEG, video or sidecar that will move with it.

> [!WARNING]
> Windows may permanently delete files on drives without a Recycle Bin, including
> network shares. Keep a backup. Undo changes pending decisions only.

## Supported previews

| Kind | What the card shows |
|---|---|
| Photos, RAW, HEIC, video | The picture or video (see below) |
| Music (mp3, m4a, flac, wav, ogg, opus, wma, aiff…) | The embedded cover art, or a generated cover with the title. It plays like a video, with a live spectrum over the cover and a waveform as the seek bar. |
| Text and code (txt, md, log, json, csv, source files…) | The first page, with line numbers. Minified JSON is pretty-printed and CSV/TSV is shown as a table. |
| PDF | The first page, with the page count |
| SVG | The drawing, over a checkerboard where it is transparent |
| Anything else (docx, xlsx, zip, exe…) | Explorer's thumbnail if it has one, otherwise the file icon and type |

Hidden and system files, `desktop.ini`/`Thumbs.db`, Office lock files (`~$…`) and unfinished
downloads are skipped.

## Use

Run `dist/FotoSwipe/FotoSwipe.exe`, choose a folder (or drop one on the window) and start swiping.
You can also pass a folder on the command line: `FotoSwipe.exe D:\Photos\2024`.

| Key | Action |
|---|---|
| `→` / `D` | Keep |
| `←` / `A` | Delete (marked; applied on commit) |
| `↑` / `W` | Favorite (keep, copy or move according to the review setting) |
| `↓` / `S` | Decide later (moves to the end of the queue and comes back marked "Skipped earlier") |
| `Ctrl+Z` / `Backspace` | Undo a pending decision, including after a restart |
| `Enter` | Review & commit |
| `Space` / click | Play / pause video or music |
| `M` | Mute (videos and music start muted) |
| `,` `.` | Seek −5 s / +5 s |
| `Shift+→` | 2× playback |
| Hold `Z`, wheel, double-click | Zoom photos, videos (while playing) and file previews (100% = real pixels, up to 1600%; documents up to 400%); drag to pan |
| `I` | Toggle the info line |
| `F` / `F11` | Fullscreen |
| `G` | Compare similar photos (when the card shows "≈ N similar") |
| Hold `L` / hold the card | Play a Live Photo |

You can also drag cards with the mouse (a short flick is enough) or click the round buttons;
hovering a button shows its keys.

**Filter** (top left) narrows the queue by type (photos, videos, music, documents, other), year, minimum size, blurry photos or photos
with similar shots. The settings (gear icon) cover the theme (dark, light, or a neutral photo-editor grey), sort order (including date
taken), subfolders, the smart-help badges and the Explorer menu.

**Statistics** (chart icon on the home screen, or Settings → Your data) shows what FotoSwipe has
done across every folder: space freed with a gauge toward the next milestone, files checked
and what you did with them, a 30-day activity chart, time spent, pace, streaks, best day and
what kinds of files you sorted. Folders are counted by a hash of their path, so no names are stored.

**Clear app data** (Settings → Your data): press and hold the button until the bar fills,
then confirm. This deletes progress for every folder, statistics, cached thumbnails and
analysis, and settings. Your files are never touched, and the Explorer menu entry stays
until you switch it off.

**Explorer menu:** Settings → Windows → "Open with FotoSwipe" adds the entry to folder,
folder-background and drive menus for your user only (HKCU, no admin needed). On Windows 11 it
appears under "Show more options". If you move the portable folder, the entry follows the exe
the next time you start it.

## How it works

- **Preloading:** a worker pool decodes the next 6 cards and the last 2 (undo targets) at
  screen resolution, in priority order. The current card is always decoded first.
- **Decoding:** Windows Imaging Component (JPEG, PNG, GIF, BMP, TIFF, WebP, HEIC/AVIF with the
  Store codecs). RAW files show their embedded full-size JPEG preview, so they load instantly.
  If a format has no decoder, Explorer's thumbnail is used instead.
- **Video:** libmpv renders into an OpenGL texture that the card draws directly, so 4K needs no
  CPU copy. Hardware decoding is used where the driver allows it. The next video is preloaded
  in a second player, so it starts instantly.
- **Background index:** after the folder opens, low-priority threads read EXIF dates and
  analyse each photo at 512 px. Each photo gets a perceptual hash (for bursts and near
  duplicates) and a sharpness score (for "Looks blurry"). Results and thumbnails are cached
  in `%LOCALAPPDATA%\FotoSwipe\index`, with thumbnails capped at about 1 GB.
- **Music:** symphonia reads the tags and cover art, and decodes each track once on a
  low-priority thread for its waveform and spectrum (FFT, 28 bands, 30 fps). Playback uses
  libmpv. WMA plays but has no waveform, because symphonia can't decode it.
- **Documents:** text pages are drawn with Direct2D/DirectWrite. PDFs are rendered by
  Windows' built-in PDF engine and SVGs by resvg, all on the preload workers like photos.
- **HEIC without the Store codec:** if Windows can't decode a HEIC, the bundled libmpv (FFmpeg) does.
- **Folder changes:** new, deleted or renamed files are picked up while you swipe.
- **Linked files:** `IMG_1.JPG` + `IMG_1.CR2`, Live Photos (`.HEIC` + `.MOV`) and sidecars
  (`.xmp`, `.aae`) are one card and are kept or deleted together.
- **Sessions:** every decision is appended to a small journal in `%LOCALAPPDATA%\FotoSwipe\sessions`
  (compacted now and then), so saving stays cheap on folders with 100k photos.
  Reopening a folder resumes it, and after a commit only new photos show up.
  To forget a folder's progress, hover it on the home screen and choose "Start over".
  Lifetime statistics live next to them in `stats.json`.
- **Commit** processes up to 100 cards per batch and asks Windows to recycle rejected
  files. If a linked file remains, the card stays available for **Try again**.
  If a favorite fails to copy or move, check both folders before continuing.

## Build

Use Windows x64, [Rust](https://rustup.rs/) with the stable MSVC toolchain,
Visual Studio C++ Build Tools, the Windows SDK and 7-Zip. Run these commands in
PowerShell from the repository root. The fetch script downloads a third-party
[mpv Windows build](https://github.com/shinchiro/mpv-winbuild-cmake/releases)
and checks the archive against the SHA-256 digest supplied by GitHub.

```powershell
./scripts/fetch-mpv.ps1   # once: downloads libmpv-2.dll into vendor/mpv
./scripts/package.ps1     # builds dist/FotoSwipe (exe + dll)
```

`cargo run --release -- <folder>` also works; the build script copies the DLL next to the exe.

Run `cargo test --locked` for the Rust tests.

## Local data

Keep `%LOCALAPPDATA%\FotoSwipe` private. Sessions can contain filenames and paths,
and the cache contains image previews. If you override `FOTOSWIPE_DATA_DIR`, use
a dedicated empty folder. **Clear app data** removes the `sessions`, `index` and
`thumbs` subfolders and the settings and statistics files in that location.

## Troubleshooting

| Variable | Effect |
|---|---|
| `FOTOSWIPE_WGPU=1` | Use the wgpu renderer instead of OpenGL (video falls back to CPU copies) |
| `FOTOSWIPE_HEIC_FALLBACK=1` | Always decode HEIC with libmpv instead of Windows |
| `FOTOSWIPE_DATA_DIR=path` | Keep app data (progress, statistics, caches, settings) in another folder |
| `FOTOSWIPE_DEBUG=1` | Verbose libmpv logging to the console |
| `FOTOSWIPE_TRACE=1` | Log slow frames (over 8 ms) and what took the time to stderr |

## Development and license

FotoSwipe was co-developed with AI assistance from Claude Opus 5.5 and GPT 6.3 Astra.

The project source is licensed under the [GNU General Public License v3.0 only](LICENSE) (GPL-3.0-only).
The mpv headers retain their ISC notices. The separate playback DLL is not included in this repository.
