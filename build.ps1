param(
    [ValidateSet("check", "test", "release", "deploy")]
    [string]$Mode = "check"
)

$ErrorActionPreference = "Stop"

# Auto-detect Windows SDK x64 bin for rc.exe
$sdkRoot = "C:\Program Files (x86)\Windows Kits\10\bin"
if (Test-Path $sdkRoot) {
    $rcDir = Get-ChildItem $sdkRoot -Directory |
        Where-Object { $_.Name -match '^\d+\.' } |
        Sort-Object Name -Descending |
        ForEach-Object { Join-Path $_.FullName "x64" } |
        Where-Object { Test-Path (Join-Path $_ "rc.exe") } |
        Select-Object -First 1
    if ($rcDir -and ($env:PATH -notlike "*$rcDir*")) {
        $env:PATH = "$rcDir;$env:PATH"
    }
}

$env:CARGO_TARGET_DIR = "D:\VsCodeProjects\QView\target"
Push-Location "D:\VsCodeProjects\QView"
try {
    switch ($Mode) {
        "check" {
            cargo check --bin qview
        }
        "test" {
            cargo test --lib
        }
        "release" {
            cargo build --release --bin qview
        }
        "deploy" {
            cargo build --release --bin qview
            $outDir = "D:\Softwares\QView"
            New-Item -ItemType Directory -Path $outDir -Force | Out-Null
            Copy-Item "D:\VsCodeProjects\QView\target\release\qview.exe" (Join-Path $outDir "qview.exe") -Force
            $pdfiumSrc = "D:\Softwares\qlite\pdfium.dll"
            $pdfiumDst = Join-Path $outDir "pdfium.dll"
            if ((Test-Path $pdfiumSrc) -and -not (Test-Path $pdfiumDst)) {
                Copy-Item $pdfiumSrc $pdfiumDst -Force
            }
            Write-Host "Deployed QView to $outDir"
        }
    }
} finally {
    Pop-Location
}
