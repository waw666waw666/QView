# QView Privacy Policy

QView collects no personal data. It has zero telemetry, zero crash reports, zero ads, zero
accounts, and zero background network activity. It never uploads your files, file names, or
anything about you anywhere.

## Network activity

Preview windows (AppContainer Viewers) and the background tray Helper never use the network.
QView never makes background or periodic network requests.

Network access occurs only in the Settings window when you trigger one of the following actions:

- **Extension Store ("发现商店" / Discover Store, on-demand only)**: Only when you explicitly
  open the **发现商店** (Discover Store) tab inside **设置 -> 扩展中心** (Settings -> Extensions
  Center), QView sends an on-demand HTTPS GET request to fetch the static `extensions/registry.json`
  catalog from `raw.githubusercontent.com` (with fallback to `cdn.jsdelivr.net`). When you click
  **安装** (Install) on a catalog item, QView downloads that package over HTTPS from
  `raw.githubusercontent.com` or `cdn.jsdelivr.net` and verifies its SHA-256 digest before
  installing. No telemetry, unique identifiers, or local file information are transmitted; those
  hosts see only standard HTTPS request metadata (such as your IP address) under GitHub's and
  jsDelivr's own privacy policies. If you never open "发现商店", no extension-store network request
  is ever made.
- **Optional update check**: If update checking is enabled on the Settings -> About tab, opening
  the Settings window makes a plain HTTPS request to GitHub (`waw666waw666/QView`) to check the
  latest release tag (or releases feed on the Beta/Test channel). If you click **Update now**, it
  downloads the release zip and verifies `SHA256SUMS.txt`. You can turn update checks off on the
  About tab, or an administrator can disable them for all users.

## What QView keeps on your computer

Everything QView stores stays strictly on your computer:

- settings and installed extensions in `%APPDATA%\QView` (`settings.toml` and `extensions\`), or
  next to `qview.exe` in portable mode when a `settings.toml` file is placed in the program folder;
- logs and runtime files in `%LOCALAPPDATA%\QView`:
  - an error log if QView crashes, and a debug log only if you turn debug mode on (these hold
    error messages, file names, and timings, never file contents);
  - local Office exact-print PDF cache when DOCX/PPTX exact print-page rendering is used;
  - transient plugin output staging under `%LOCALAPPDATA%\QView\plugin_cache`, deleted immediately
    after the read-only file handle is handed off to the sandboxed preview window;
- temporary copies of email attachments you preview in the sandboxed LocalLow temp folder
  (`%USERPROFILE%\AppData\LocalLow\QView\tmp`), removed when the preview closes;
- a startup entry in the Windows Registry (`HKCU`), only if you turn on **Start with Windows**.

## Keys and clicks

To preview the file you selected, QView watches for the configured hotkey (default `Space`)
through a keyboard hook, and for clicks through a mouse hook while a preview is open (so the
preview follows your selection). It acts on those keys and clicks only, and records or stores no
keystrokes.

## Questions

Open an issue at https://github.com/waw666waw666/QView/issues.

More detail on how QView isolates previewed files is in
[Security and privacy](docs/security-and-privacy.md).
