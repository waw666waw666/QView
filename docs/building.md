# Building from source

You can build the same zip that the releases ship, either on GitHub or on your own machine.

## On GitHub, with nothing to install

1. Fork `waw666waw666/QView`.
2. In your fork, open the Actions tab and enable workflows.
3. Pick **Build**, then **Run workflow**.
4. When the run finishes (a few minutes), download `QView-<ver>-win-x64.zip` from the run's Artifacts.

The workflow is [.github/workflows/build.yml](../.github/workflows/build.yml). It runs on every
push to `main`, `beta`, and `test`, on every pull request, and on release tags (`v*`), building
`qview.exe` alongside cross-platform Rust tests and a `cargo-audit` vulnerability check.

## On Windows (native)

Requirements: 64-bit Windows, Rust stable toolchain, and Windows 10/11 SDK (including `rc.exe`).

```powershell
git clone https://github.com/waw666waw666/QView && cd QView
.\build.ps1 -Mode check
.\build.ps1 -Mode test
.\build.ps1 -Mode release
```

The release executable is `target\release\qview.exe`. Place `pdfium.dll` next to `qview.exe`
(or run `.\build.ps1 -Mode deploy` to stage `qview.exe` and `pdfium.dll` together).

## On Linux or WSL (Ubuntu or Debian)

```bash
sudo apt install gcc-mingw-w64-x86-64 binutils-mingw-w64-x86-64 curl
curl --proto '=https' -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
rustup target add x86_64-pc-windows-gnu
git clone https://github.com/waw666waw666/QView && cd QView
cargo build --release --locked --bin qview --target x86_64-pc-windows-gnu
```

The exe is `target/x86_64-pc-windows-gnu/release/qview.exe`. Put `pdfium.dll` next to it: take
`bin/pdfium.dll` from `pdfium-win-x64.tgz` of the
[bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries) release named in
`third_party/pdfium/VERSION` (`BUILD=8206` means release `chromium/8206`).
`third_party/pdfium/SHA256SUMS` has the hashes to check it against.

## Measuring it yourself

```powershell
cd dist
.\bench.ps1 -Files C:\some\file.pdf,C:\some\file.xlsx -Runs 5
```

This gives the median time to first paint and the peak memory for each file. Use real files,
ideally from the network share your users open them from.

The full comparison against QuickLook and PowerToys Peek uses `dist/compare-quicklook.ps1`; see
[BENCHMARKS.md](../BENCHMARKS.md#how-it-was-measured).
