<h1 align="center">QView</h1>

<p align="center">
  <strong>A modern, minimal-RAM Windows spacebar file previewer.</strong><br>
  Select any file in File Explorer and press <code>Space</code> to preview it instantly.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-22272e?style=flat-square" alt="License"></a>
  <a href="https://github.com/waw666waw666/QView/releases/latest"><img src="https://img.shields.io/github/v/release/waw666waw666/QView?style=flat-square&amp;color=4F6EF7" alt="Release"></a>
  <img src="https://img.shields.io/badge/Windows_10%2F11_x64-0078D4?style=flat-square&amp;logo=windows11&amp;logoColor=white" alt="Platform">
  <img src="https://img.shields.io/badge/Rust-Direct2D_%2F_GDI-E43717?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust">
  <img src="https://img.shields.io/badge/Idle-3--4_MB-2EA44F?style=flat-square" alt="Memory">
  <a href="https://github.com/waw666waw666/QView/actions/workflows/build.yml"><img src="https://github.com/waw666waw666/QView/actions/workflows/build.yml/badge.svg" alt="Build"></a>
</p>

<p align="center">
  <a href="README.md">简体中文</a> |
  <a href="README_EN.md">English</a>
</p>

<p align="center">
  <img src="assets/screenshots/preview-md.png" alt="QView Markdown preview" width="860">
</p>

<p align="center">
  <a href="#screenshots">Screenshots</a> ·
  <a href="#core-features">Core features</a> ·
  <a href="#supported-formats">Supported formats</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#project-layout">Project layout</a> ·
  <a href="#more-documentation">More documentation</a>
</p>

---

## Open-source acknowledgement and modification notice

> **GPL-3.0 §5(a) modification notice**: In **December 2026**, QView was built by deeply modifying and refactoring **[DavidMoffatt-web/qlite](https://github.com/DavidMoffatt-web/qlite)** (`v0.3.0`, `GPL-3.0-or-later`). QView preserves the upstream ~3 MB resident memory design, pure-Rust rendering engine, and per-preview Windows AppContainer sandbox isolation, while rebuilding the native interface, the dual-mode DOCX/PPTX exact print-page pipeline, CJK/GBK/IME support, LaTeX/Mermaid/HTML/Hex document engines, drag-and-drop layout customizer, and unified extension center. This project is licensed under `GPL-3.0-or-later`.

---

## Why QView

- **Press Space and see it**: preview files from File Explorer without opening Office, a browser, or any other application.
- **Truly native and light**: pure Rust + DirectWrite/GDI, roughly 3–4 MB resident, zero WebView2 and zero Electron.
- **Secure by default**: every preview window runs in an isolated Windows AppContainer with a memory-capped JobObject, reads only authorized files, and never accesses the network or modifies the source file.
- **A document engine, not just a viewer**: Markdown (LaTeX / Mermaid), DOCX/PPTX, PDF, dual-mode HTML, Hex, JSON outline, Diff, archives, images, audio/video, and more.
- **Built with Chinese users in mind**: automatic UTF-8 / GBK / ANSI decoding, accurate CJK line wrapping, IME composition in search, and a fully localized Chinese UI.
- **Extensible**: themes and isolated plugins via `.qview-theme` and `.qview-ext`.

---

## Screenshots

| Native Markdown rendering (outline, LaTeX, Mermaid) | DOCX background exact print-page mode |
| --- | --- |
| ![QView Markdown preview](assets/screenshots/preview-md.png) | ![QView DOCX precise preview](assets/screenshots/preview-docx.png) |

| Drag-and-drop layout customizer and appearance settings | Unified extension center (themes / format plugins / store) |
| --- | --- |
| ![QView layout settings](assets/screenshots/settings-layout.png) | ![QView extension center](assets/screenshots/settings-extensions.png) |

---

## Comparison

| | QView v1.0 | QuickLook 4.x | PowerToys Peek | Upstream qlite 0.3.0 |
| --- | --- | --- | --- | --- |
| Resident memory | **~3–4 MB** | ~200–280 MB | ~1.5–2.8 GB | ~3.5 MB |
| WebView2 / Electron dependency | **None (native Rust + DirectWrite/GDI)** | Some plugins | Yes (WinUI 3 + WebView2) | No |
| Preview process sandbox | **Windows AppContainer + low integrity** | None | None | Windows AppContainer |
| DOCX / PPTX fidelity | **Dual mode: instant native + background exact print-page cache** | Office / third-party plugins | Preview host | Basic native only |
| Markdown | **Outline + LaTeX + native vector Mermaid + AI reasoning folding** | Basic rendering | Basic rendering | Basic rendering |
| HTML / Hex | **HTML rendered/source dual mode + virtualized Hex viewer** | HTML only / plugins | Basic view | Source / file card |
| Chinese, GBK, IME | **GBK/ANSI auto-decoding + CJK wrapping + IME composition** | System components | Basic | English-first |
| Layout and extensions | **Drag-and-drop toolbar + theme/plugin extension center** | .NET plugin ecosystem | Not customizable | Fixed classic UI |

> **Data note**: QView's idle memory (3–4 MB), QuickLook 4.x and PowerToys Peek memory ranges come from the reproducible upstream qlite `v0.3.0` benchmark on 2026-12-15 (174 real files; method, corpus, and raw CSV in [BENCHMARKS.md](BENCHMARKS.md) and `bench/`). A full 174-file re-run for QView v1.0.0 has not been performed; QView's resident memory in this table is a 2026-12-24 Windows 11 measurement of the idle tray process (4.41 MB private; qlite's 2.6–3.5 MB for reference). Feature rows describe current capabilities and are not performance results.

---

## Core features

| Area | Highlights |
| --- | --- |
| Lightweight and secure | ~3 MB resident, zero WebView2; each preview runs in an isolated Windows AppContainer and memory-capped JobObject, reads authorized files only, never touches the network and never modifies the original file. |
| Dual-mode Office preview | DOCX/PPTX render instantly in native Rust; a background isolated worker can also call local Office COM to export exact print-page PDFs and cache them for millisecond re-opening. Falls back gracefully when Office is absent. |
| Rich documents and developer engines | Native LaTeX math; pure-Rust vector Mermaid flowcharts, sequence/state/pie diagrams; rendered/source HTML; virtualized Hex viewer with Hex/ASCII search; JSON outline; highlighted Diff. |
| Media and image enhancements | Animated GIF/WebP playback; EXIF metadata and auto-orientation; image/PDF rotation, zoom and pan; fast previous/next file switching in the same folder. |
| Chinese-first experience | Automatic UTF-8/GBK/ANSI decoding for text, CSV and HTML; precise CJK wrapping; `Ctrl+F` search supports Chinese IME composition and highlighted navigation; fully Chinese UI. |
| Layout customizer and extension center | Drag-and-drop toolbar buttons (visible/overflow), toolbar docking, outline sidebar and default window size; unified extension center for `.qview-theme` themes and `.qview-ext` plugins. |

---

## Supported formats

QView supports the following native file categories, each individually toggleable in settings:

| Category | Formats |
| --- | --- |
| Documents and e-books | PDF, Word (docx/doc/rtf/odt), PowerPoint (pptx/ppt), OpenDocument presentation (odp), e-books (epub), Jupyter notebooks (ipynb) |
| Spreadsheets and databases | Spreadsheets (xlsx/xlsm/xlsb/xls/ods), csv, tsv, SQLite databases (sqlite/db, read-only schema and rows) |
| Mail and calendar | Outlook messages (msg/eml), calendar invitations (ics), contacts (vcf) |
| Images and vector graphics | png/jpg/gif (animated)/bmp/WebP (animated)/HEIC/AVIF/multi-page TIFF/ICO, WMF/EMF, JPEG XR, SVG, Illustrator (ai), EPS, Photoshop (psd/psb), camera RAW (cr2/cr3/nef/arw/dng/raf/rw2, etc.) |
| Audio and video | Audio (mp3/m4a/aac/wav/flac/wma/ogg/opus/aiff), video (mp4/mov/mkv/wmv/avi/webm/mpg/ts/flv, etc., using system codecs) |
| Text, code and web | Plain text, logs, Markdown (LaTeX and Mermaid), HTML (rendered/source dual mode), JSON, XML, Diff/Patch and 20+ language syntax highlighting |
| Archives and images | zip/7z/rar/tar/gz/xz/bz2, ISO and ZIP containers (jar/apk/nupkg/vsix/whl/msix), tree browsing, inline preview and safe extraction |
| Professional and system files | Fonts (ttf/otf/ttc/woff/woff2), executable/installer metadata (exe/dll/msi, read-only signature and version parsing, never executed), certificates (cer/crt/pem/p7b/pfx), torrent metadata, folder listings, and File Card / forced-text / Hex view for unknown files |
| Official and community extensions | Custom formats via `.qview-ext` (official store: XMind `.xmind` outline and `.gguf` model-header inspector) |

---

## Quick start

### Download a portable release (recommended)

1. Go to [Releases](https://github.com/waw666waw666/QView/releases/latest) and download `QView-<version>-win-x64.zip`.
2. Extract it anywhere (for example `C:\Tools\QView`); keep `pdfium.dll` and `qview.exe` in the same directory.
3. Launch `qview.exe` (it minimizes to the system tray). Right-click the tray icon to enable **autostart** or open **Settings**.
4. (Optional) Register the Explorer “Open with” entry:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\build.ps1 -Mode register-open-with -DeployDir "C:\Tools\QView"
   ```

> **Portable mode**: create an empty `settings.toml` next to `qview.exe`; settings and extensions are then stored next to the executable.

---

## Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `Space` | Open or close preview for the selected file (configurable) |
| `Esc` | Close the preview window (including a pinned window) |
| Arrow keys / click a file | Switch files in Explorer; the preview follows |
| `P` | Pin / unpin the preview window |
| `F` | Toggle Fill / Fit mode |
| `Ctrl` + wheel | Zoom page or image; drag to pan after zooming |
| `Ctrl` + `F` | Search in the document (Chinese IME and highlighted navigation) |
| `Ctrl` + `A` / `Ctrl` + `C` | Select all / copy body text |
| `Enter` | Play or pause audio/video |
| `F5` | Reload the current file |

---

## Build from source

Requirements: 64-bit Windows, Rust Stable, and the Windows 10/11 SDK (including `rc.exe`).

```powershell
# Type check
.\build.ps1 -Mode check

# Unit and integration tests
.\build.ps1 -Mode test

# Release build (produces target\release\qview.exe)
.\build.ps1 -Mode release

# Build and deploy (default dist\QView; override with -DeployDir)
.\build.ps1 -Mode deploy
```

`build.ps1 -Mode deploy` finds `pdfium.dll` via `QVIEW_PDFIUM_DLL`, `third_party\pdfium\pdfium.dll`, `dist\pdfium.dll`, or the target deploy directory, or accepts it via `-PdfiumPath`.

---

## Unified extension center

- **Official themes (4)**: `catppuccin-latte`, `ink-jade`, `nord-frost`, `tokyo-night`.
- **Official format plugins (2)**: `xmind-outline` (`.xmind` to outline/Mermaid) and `gguf-inspector` (`.gguf` header inspection).
- **Install**: Settings → Extension Center for one-click install (SHA-256 verified), or select a local `.qview-theme` / `.qview-ext` in Explorer and press Space to preview and install.

See [Extension Guide](docs/extensions.md) for the complete specification.

---

## Project layout

```text
QView/
├── .cargo/config.toml
├── .github/workflows/build.yml
├── assets/
│   ├── screenshots/
│   ├── make_icon.py
│   ├── make_store_assets.py
│   ├── qlite.ico
│   ├── qlite.rc
│   └── settings.manifest
├── bench/                     # benchmark manifests, scripts and results
├── dist/                      # build/deploy scripts
├── docs/                      # build, extensions, settings, security & privacy
├── examples/
├── extensions/                # themes, plugins, official store
│   ├── dist/
│   ├── plugins/
│   ├── themes/
│   └── registry.json
├── packaging/
├── src/
│   ├── documents/             # file parsing and rendering engines
│   ├── helper/                # background helper / decoder broker
│   ├── update/                # update-related code
│   ├── win/                   # Win32 window and OS integration
│   ├── main.rs
│   ├── lib.rs
│   └── ...
├── tests/
├── third_party/pdfium/        # pdfium version, checksums and license texts
├── tools/
├── Cargo.toml / Cargo.lock
├── build.rs / build.ps1
├── README.md / README_EN.md
├── LICENSE / PRIVACY.md
├── THIRD-PARTY-NOTICES.txt
└── BENCHMARKS.md
```

---

## More documentation

- [Building from source](docs/building.md)
- [Extension development and distribution](docs/extensions.md)
- [Settings](docs/settings.md)
- [Security and privacy architecture](docs/security-and-privacy.md)
- [Third-party file manager support](docs/file-managers.md)
- [Multi-user shared-host deployment](docs/shared-host.md)
- [Privacy policy](PRIVACY.md) · [Benchmarks](BENCHMARKS.md)

---

## License and third-party notices

Licensed under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)**; see [LICENSE](LICENSE). Upstream copyright belongs to `DavidMoffatt-web/qlite` and its contributors. Third-party Rust crates and `pdfium.dll` licenses are listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Issues and Pull Requests are welcome; for larger changes, please open an Issue first.
