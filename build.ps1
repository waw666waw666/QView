param(
    [ValidateSet("check", "test", "release", "deploy", "register-open-with")]
    [string]$Mode = "check",
    [string]$DeployDir = "",
    [string]$PdfiumPath = ""
)

$ErrorActionPreference = "Stop"

$repoRoot = if ($PSScriptRoot) { $PSScriptRoot } else { (Get-Location).Path }
if (-not $DeployDir) {
    $DeployDir = if ($env:QVIEW_DEPLOY_DIR) { $env:QVIEW_DEPLOY_DIR } else { Join-Path $repoRoot "dist\QView" }
}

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

$expectedDesc = "QView " + ([string]::new([char[]]@(0x6781, 0x901F, 0x7A7A, 0x683C, 0x9884, 0x89C8, 0x5668)))

function Invoke-Cargo {
    param([string[]]$CargoArgs)
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo $($CargoArgs -join ' ') failed with exit code $LASTEXITCODE"
    }
}

function Assert-PeFileDescription {
    param(
        [string]$ExePath,
        [string]$Expected
    )
    $desc = (Get-Item $ExePath).VersionInfo.FileDescription
    if ($desc -ne $Expected) {
        throw "PE FileDescription encoding check failed: expected '$Expected', got '$desc'"
    }
    return $desc
}

function Register-QViewOpenWith {
    param([string]$ExePath)

    if (-not (Test-Path $ExePath)) {
        throw "QView executable not found at '$ExePath'. Run -Mode deploy first or pass -DeployDir."
    }

    $exeFull = [System.IO.Path]::GetFullPath($ExePath)
    $openCmd = '"' + $exeFull + '" "%1"'
    $iconRef = "$exeFull,0"

    $appKey = "HKCU:\Software\Classes\Applications\qview.exe"
    New-Item -Path "$appKey\DefaultIcon" -Force | Out-Null
    New-Item -Path "$appKey\shell\open\command" -Force | Out-Null
    New-Item -Path "$appKey\SupportedTypes" -Force | Out-Null
    Set-ItemProperty -Path $appKey -Name "FriendlyAppName" -Value "QView" -Type String
    Set-ItemProperty -Path "$appKey\DefaultIcon" -Name "(Default)" -Value $iconRef -Type String
    Set-ItemProperty -Path "$appKey\shell\open" -Name "FriendlyAppName" -Value "QView" -Type String
    Set-ItemProperty -Path "$appKey\shell\open\command" -Name "(Default)" -Value $openCmd -Type String

    $progIdKey = "HKCU:\Software\Classes\QView.Preview"
    New-Item -Path "$progIdKey\DefaultIcon" -Force | Out-Null
    New-Item -Path "$progIdKey\shell\open\command" -Force | Out-Null
    Set-ItemProperty -Path $progIdKey -Name "(Default)" -Value "QView" -Type String
    Set-ItemProperty -Path $progIdKey -Name "FriendlyAppName" -Value "QView" -Type String
    Set-ItemProperty -Path "$progIdKey\DefaultIcon" -Name "(Default)" -Value $iconRef -Type String
    Set-ItemProperty -Path "$progIdKey\shell\open" -Name "FriendlyAppName" -Value "QView" -Type String
    Set-ItemProperty -Path "$progIdKey\shell\open\command" -Name "(Default)" -Value $openCmd -Type String

    $extensions = @(
        ".md", ".markdown", ".txt", ".log", ".json", ".yaml", ".yml", ".toml", ".xml", ".ini",
        ".csv", ".tsv", ".pdf", ".docx", ".doc", ".rtf", ".xlsx", ".xls", ".pptx", ".ppt",
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg", ".bmp",
        ".zip", ".7z", ".rar", ".rs", ".py"
    )

    foreach ($ext in $extensions) {
        New-ItemProperty -Path "$appKey\SupportedTypes" -Name $ext -Value "" -PropertyType String -Force | Out-Null

        $openWithListKey = "HKCU:\Software\Classes\$ext\OpenWithList\qview.exe"
        New-Item -Path $openWithListKey -Force | Out-Null

        $openWithProgidsKey = "HKCU:\Software\Classes\$ext\OpenWithProgids"
        New-Item -Path $openWithProgidsKey -Force | Out-Null
        New-ItemProperty -Path $openWithProgidsKey -Name "QView.Preview" -Value "" -PropertyType String -Force | Out-Null
    }

    if (-not ("QViewShellNotify" -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class QViewShellNotify {
    [DllImport("shell32.dll", CharSet = CharSet.Auto, SetLastError = true)]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
    }
    # SHCNE_ASSOCCHANGED (0x08000000), SHCNF_IDLIST (0x0000)
    [QViewShellNotify]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)

    Write-Host "Registered QView Open With ($($extensions.Count) extensions) -> $exeFull"
}

if ($Mode -eq "register-open-with") {
    Register-QViewOpenWith -ExePath (Join-Path $DeployDir "qview.exe")
    return
}

$env:CARGO_TARGET_DIR = Join-Path $repoRoot "target"
Push-Location $repoRoot
try {
    switch ($Mode) {
        "check" {
            Invoke-Cargo @("check", "--bin", "qview")
        }
        "test" {
            Invoke-Cargo @("test", "--lib", "--bins")
            # Skip only the 3 upstream Linux-only tests in tests/archive_copy_out.rs that rely on
            # creating NTFS-illegal filenames (CON, a:b, a?b) or treating :Zone.Identifier as a
            # standalone sibling file rather than an NTFS Alternate Data Stream.
            $integrationArgs = @(
                "test", "--tests", "--",
                "--skip", "staged_names_are_made_safe_at_every_level",
                "--skip", "names_that_come_out_the_same_are_numbered_not_refused",
                "--skip", "marks_that_could_not_be_written_are_counted_where_the_volume_holds_them"
            )
            Invoke-Cargo $integrationArgs
        }
        "release" {
            Invoke-Cargo @("build", "--release", "--bin", "qview")
            $builtExe = Join-Path $env:CARGO_TARGET_DIR "release\qview.exe"
            $desc = Assert-PeFileDescription -ExePath $builtExe -Expected $expectedDesc
            Write-Host "Release build OK (FileDescription OK: $desc)"
        }
        "deploy" {
            Invoke-Cargo @("build", "--release", "--bin", "qview")
            $builtExe = Join-Path $env:CARGO_TARGET_DIR "release\qview.exe"
            $desc = Assert-PeFileDescription -ExePath $builtExe -Expected $expectedDesc

            New-Item -ItemType Directory -Path $DeployDir -Force | Out-Null
            $deployedExe = Join-Path $DeployDir "qview.exe"
            Copy-Item $builtExe $deployedExe -Force

            $pdfiumDst = Join-Path $DeployDir "pdfium.dll"
            if ($PdfiumPath) {
                if (-not (Test-Path $PdfiumPath)) {
                    throw "Specified PdfiumPath not found: $PdfiumPath"
                }
                if ([System.IO.Path]::GetFullPath($PdfiumPath) -ine [System.IO.Path]::GetFullPath($pdfiumDst)) {
                    Copy-Item $PdfiumPath $pdfiumDst -Force
                }
            } else {
                $candidates = @()
                if ($env:QVIEW_PDFIUM_DLL) {
                    $candidates += $env:QVIEW_PDFIUM_DLL
                }
                $candidates += @(
                    (Join-Path $repoRoot "third_party\pdfium\pdfium.dll"),
                    (Join-Path $repoRoot "pdfium.dll"),
                    $pdfiumDst,
                    (Join-Path $repoRoot "dist\pdfium.dll")
                )
                $pdfiumSrc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
                if ($pdfiumSrc -and ([System.IO.Path]::GetFullPath($pdfiumSrc) -ine [System.IO.Path]::GetFullPath($pdfiumDst))) {
                    Copy-Item $pdfiumSrc $pdfiumDst -Force
                }
            }

            Register-QViewOpenWith -ExePath $deployedExe
            Write-Host "Deployed QView to $DeployDir (FileDescription OK: $desc)"
        }
    }
} finally {
    Pop-Location
}
