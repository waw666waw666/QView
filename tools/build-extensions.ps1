<#
.SYNOPSIS
    Packages QView official starter themes and plugins into extensions/dist/
    and generates extensions/registry.json with real SHA-256 checksums.
#>
param(
    [string]$Repo = "waw666waw666/QView",
    [string]$Branch = "main"
)

$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = Split-Path -Parent $PSScriptRoot
$extRoot = Join-Path $repoRoot "extensions"
$themesDir = Join-Path $extRoot "themes"
$pluginsDir = Join-Path $extRoot "plugins"
$distDir = Join-Path $extRoot "dist"
$registryPath = Join-Path $extRoot "registry.json"

function Strip-TomlComment {
    param([string]$Line)
    $inStr = $false
    $esc = $false
    for ($i = 0; $i -lt $Line.Length; $i++) {
        $ch = $Line[$i]
        if ($esc) { $esc = $false; continue }
        if ($ch -eq '\' -and $inStr) { $esc = $true; continue }
        if ($ch -eq '"') { $inStr = -not $inStr; continue }
        if ($ch -eq '#' -and -not $inStr) { return $Line.Substring(0, $i) }
    }
    return $Line
}

function Parse-TomlString {
    param([string]$Raw)
    $t = $Raw.Trim()
    if ($t.Length -ge 2 -and $t.StartsWith('"') -and $t.EndsWith('"')) {
        $inner = $t.Substring(1, $t.Length - 2)
        $sb = New-Object System.Text.StringBuilder
        for ($i = 0; $i -lt $inner.Length; $i++) {
            $c = $inner[$i]
            if ($c -eq '\' -and ($i + 1) -lt $inner.Length) {
                $i++
                switch ($inner[$i]) {
                    'n' { [void]$sb.Append("`n") }
                    'r' { [void]$sb.Append("`r") }
                    't' { [void]$sb.Append("`t") }
                    '"' { [void]$sb.Append('"') }
                    '\' { [void]$sb.Append('\') }
                    default { [void]$sb.Append('\'); [void]$sb.Append($inner[$i]) }
                }
            } else {
                [void]$sb.Append($c)
            }
        }
        return $sb.ToString()
    }
    if ($t.Length -ge 2 -and $t.StartsWith("'") -and $t.EndsWith("'")) {
        return $t.Substring(1, $t.Length - 2)
    }
    return $null
}

function Parse-TomlStringArray {
    param([string]$Raw)
    $t = $Raw.Trim()
    if (-not ($t.StartsWith('[') -and $t.EndsWith(']'))) { return @() }
    $inner = $t.Substring(1, $t.Length - 2)
    $out = New-Object System.Collections.Generic.List[string]
    $cur = New-Object System.Text.StringBuilder
    $inStr = $false
    $q = '"'
    $esc = $false
    for ($i = 0; $i -lt $inner.Length; $i++) {
        $c = $inner[$i]
        if ($inStr) {
            [void]$cur.Append($c)
            if ($esc) { $esc = $false }
            elseif ($c -eq '\' -and $q -eq '"') { $esc = $true }
            elseif ($c -eq $q) { $inStr = $false }
        } else {
            if ($c -eq '"' -or $c -eq "'") {
                $inStr = $true
                $q = $c
                [void]$cur.Append($c)
            } elseif ($c -eq ',') {
                $item = $cur.ToString().Trim()
                if ($item) {
                    $v = Parse-TomlString $item
                    if ($null -ne $v) { $out.Add($v) }
                }
                [void]$cur.Clear()
            } else {
                [void]$cur.Append($c)
            }
        }
    }
    $tail = $cur.ToString().Trim()
    if ($tail) {
        $v = Parse-TomlString $tail
        if ($null -ne $v) { $out.Add($v) }
    }
    return $out.ToArray()
}

function Parse-ManifestFile {
    param([string]$Path)
    $text = [System.IO.File]::ReadAllText($Path, [System.Text.Encoding]::UTF8)
    if ($text.Length -gt 0 -and $text[0] -eq [char]0xFEFF) { $text = $text.Substring(1) }

    $section = ""
    $root = @{}
    $colors = @{}
    $plugin = @{}

    foreach ($rawLine in ($text -split "\r?\n")) {
        $line = (Strip-TomlComment $rawLine).Trim()
        if (-not $line) { continue }
        if ($line.StartsWith('[') -and $line.EndsWith(']')) {
            $section = $line.Substring(1, $line.Length - 2).Trim().ToLowerInvariant()
            continue
        }
        $eq = $line.IndexOf('=')
        if ($eq -lt 1) { continue }
        $k = $line.Substring(0, $eq).Trim().ToLowerInvariant()
        $v = $line.Substring($eq + 1).Trim()
        switch ($section) {
            ""          { $root[$k] = $v }
            "extension" { $root[$k] = $v }
            "manifest"  { $root[$k] = $v }
            "colors"    { $colors[$k] = $v }
            "theme"     { $colors[$k] = $v }
            "plugin"    { $plugin[$k] = $v }
        }
    }

    $id = if ($root.ContainsKey("id")) { Parse-TomlString $root["id"] } else { $null }
    if (-not $id -or $id -notmatch '^[a-z0-9][a-z0-9_-]{0,63}$') {
        throw "Invalid or missing extension id in $Path"
    }
    $name = if ($root.ContainsKey("name")) { Parse-TomlString $root["name"] } else { $id }
    $version = if ($root.ContainsKey("version")) { Parse-TomlString $root["version"] } else { "1.0.0" }
    $author = if ($root.ContainsKey("author")) { Parse-TomlString $root["author"] } else { "QView" }
    $description = if ($root.ContainsKey("description")) { Parse-TomlString $root["description"] } else { "" }
    $parsedKind = if ($root.ContainsKey("kind")) { Parse-TomlString $root["kind"] } else { $null }
    $kind = if (-not [string]::IsNullOrWhiteSpace($parsedKind)) {
        $parsedKind.Trim().ToLowerInvariant()
    } elseif ($colors.Count -gt 0 -and $plugin.Count -gt 0) {
        "bundle"
    } elseif ($plugin.Count -gt 0) {
        "plugin"
    } else {
        "theme"
    }
    if ($kind -notin @("theme", "plugin", "bundle")) {
        throw "Unsupported extension kind '$kind' in $Path"
    }

    $swatches = New-Object System.Collections.Generic.List[string]
    foreach ($ck in @("win_bg", "bar_bg", "content_bg", "text", "accent")) {
        if ($colors.ContainsKey($ck)) {
            $hex = Parse-TomlString $colors[$ck]
            if ($hex) { $swatches.Add($hex.ToUpperInvariant()) }
        }
    }

    $exts = New-Object System.Collections.Generic.List[string]
    if ($plugin.ContainsKey("extensions")) {
        foreach ($e in (Parse-TomlStringArray $plugin["extensions"])) {
            $clean = $e.Trim().TrimStart('.').ToLowerInvariant()
            if ($clean -and -not $exts.Contains($clean)) { $exts.Add($clean) }
        }
    }
    $entry = if ($plugin.ContainsKey("entry")) { Parse-TomlString $plugin["entry"] } else { $null }

    return [pscustomobject]@{
        Id          = $id
        Name        = $name
        Version     = $version
        Author      = $author
        Description = $description
        Kind        = $kind
        Swatches    = $swatches.ToArray()
        Extensions  = $exts.ToArray()
        Entry       = $entry
    }
}

function Assert-SafeRelPath {
    param([string]$Rel)
    if ([string]::IsNullOrEmpty($Rel) -or $Rel.Contains('\') -or $Rel.Contains(':') -or $Rel.StartsWith('/') -or $Rel.EndsWith('/')) {
        throw "Unsafe relative path in extension archive: $Rel"
    }
    foreach ($seg in ($Rel -split '/')) {
        if (-not $seg -or $seg -eq '.' -or $seg -eq '..' -or $seg.EndsWith('.') -or $seg.EndsWith(' ')) {
            throw "Unsafe path segment in extension archive: $Rel"
        }
    }
}

function New-DeterministicPluginZip {
    param(
        [string]$SourceDir,
        [string]$DestZip
    )
    if (Test-Path -LiteralPath $DestZip) {
        Remove-Item -LiteralPath $DestZip -Force
    }
    $baseFull = [System.IO.Path]::GetFullPath($SourceDir).TrimEnd('\', '/')
    $files = Get-ChildItem -LiteralPath $SourceDir -Recurse -File | Sort-Object {
        $rel = [System.IO.Path]::GetFullPath($_.FullName).Substring($baseFull.Length + 1).Replace('\', '/')
        $rel.ToLowerInvariant()
    }
    $fixedTime = New-Object System.DateTimeOffset(2026, 1, 1, 0, 0, 0, [TimeSpan]::Zero)

    $fs = [System.IO.File]::Open($DestZip, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
    try {
        $archive = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create, $false)
        try {
            foreach ($f in $files) {
                $rel = [System.IO.Path]::GetFullPath($f.FullName).Substring($baseFull.Length + 1).Replace('\', '/')
                Assert-SafeRelPath $rel
                $entry = $archive.CreateEntry($rel, [System.IO.Compression.CompressionLevel]::Optimal)
                $entry.LastWriteTime = $fixedTime
                $bytes = [System.IO.File]::ReadAllBytes($f.FullName)
                $es = $entry.Open()
                try {
                    $es.Write($bytes, 0, $bytes.Length)
                } finally {
                    $es.Dispose()
                }
            }
        } finally {
            $archive.Dispose()
        }
    } finally {
        $fs.Dispose()
    }
}

function Get-LowerSha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Escape-JsonString {
    param([string]$Text)
    if ($null -eq $Text) { return "" }
    $sb = New-Object System.Text.StringBuilder
    for ($i = 0; $i -lt $Text.Length; $i++) {
        $c = $Text[$i]
        $code = [int][char]$c
        switch ($c) {
            '"'  { [void]$sb.Append('\"') }
            '\'  { [void]$sb.Append('\\') }
            "`b" { [void]$sb.Append('\b') }
            "`f" { [void]$sb.Append('\f') }
            "`n" { [void]$sb.Append('\n') }
            "`r" { [void]$sb.Append('\r') }
            "`t" { [void]$sb.Append('\t') }
            default {
                if ($code -lt 32) {
                    [void]$sb.Append(('\u{0:x4}' -f $code))
                } else {
                    [void]$sb.Append($c)
                }
            }
        }
    }
    return $sb.ToString()
}

function Format-JsonStringArray {
    param([string[]]$Arr)
    if (-not $Arr -or $Arr.Count -eq 0) { return "[]" }
    $quoted = $Arr | ForEach-Object { '"' + (Escape-JsonString $_) + '"' }
    return "[" + ($quoted -join ", ") + "]"
}

New-Item -ItemType Directory -Path $distDir -Force | Out-Null
Get-ChildItem -LiteralPath $distDir -File | Where-Object {
    $_.Extension -in @(".qview-theme", ".qview-ext")
} | Remove-Item -Force

$items = New-Object System.Collections.Generic.List[object]

# 1. Copy starter themes
if (Test-Path -LiteralPath $themesDir) {
    $themeFiles = Get-ChildItem -LiteralPath $themesDir -Filter "*.qview-theme" -File | Sort-Object Name
    foreach ($tf in $themeFiles) {
        $meta = Parse-ManifestFile -Path $tf.FullName
        $distFileName = "$($meta.Id).qview-theme"
        $distPath = Join-Path $distDir $distFileName
        Copy-Item -LiteralPath $tf.FullName -Destination $distPath -Force

        $sha = Get-LowerSha256 -Path $distPath
        $size = (Get-Item -LiteralPath $distPath).Length
        $items.Add([pscustomobject]@{
            Id          = $meta.Id
            Name        = $meta.Name
            Version     = $meta.Version
            Author      = $meta.Author
            Description = $meta.Description
            Kind        = $meta.Kind
            FileName    = $distFileName
            DownloadUrl = "https://raw.githubusercontent.com/$Repo/$Branch/extensions/dist/$distFileName"
            MirrorUrl   = "https://cdn.jsdelivr.net/gh/$Repo@$Branch/extensions/dist/$distFileName"
            Sha256      = $sha
            SizeBytes   = $size
            Swatches    = $meta.Swatches
            Extensions  = @()
        })
    }
}

# 2. Package starter plugins
if (Test-Path -LiteralPath $pluginsDir) {
    $pluginDirs = Get-ChildItem -LiteralPath $pluginsDir -Directory | Sort-Object Name
    foreach ($pd in $pluginDirs) {
        $manifestPath = Join-Path $pd.FullName "manifest.toml"
        if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
            throw "Missing manifest.toml in plugin folder: $($pd.FullName)"
        }
        $meta = Parse-ManifestFile -Path $manifestPath
        if ($meta.Entry) {
            Assert-SafeRelPath $meta.Entry
            $entryFull = Join-Path $pd.FullName ($meta.Entry.Replace('/', '\'))
            if (-not (Test-Path -LiteralPath $entryFull -PathType Leaf)) {
                throw "Declared plugin entry not found: $entryFull"
            }
        }
        $distFileName = "$($meta.Id).qview-ext"
        $distPath = Join-Path $distDir $distFileName
        New-DeterministicPluginZip -SourceDir $pd.FullName -DestZip $distPath

        $sha = Get-LowerSha256 -Path $distPath
        $size = (Get-Item -LiteralPath $distPath).Length
        $items.Add([pscustomobject]@{
            Id          = $meta.Id
            Name        = $meta.Name
            Version     = $meta.Version
            Author      = $meta.Author
            Description = $meta.Description
            Kind        = $meta.Kind
            FileName    = $distFileName
            DownloadUrl = "https://raw.githubusercontent.com/$Repo/$Branch/extensions/dist/$distFileName"
            MirrorUrl   = "https://cdn.jsdelivr.net/gh/$Repo@$Branch/extensions/dist/$distFileName"
            Sha256      = $sha
            SizeBytes   = $size
            Swatches    = $meta.Swatches
            Extensions  = $meta.Extensions
        })
    }
}

# 3. Emit extensions/registry.json (clean UTF-8 without BOM)
$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("{")
[void]$sb.AppendLine('  "version": 1,')
[void]$sb.AppendLine('  "items": [')
for ($i = 0; $i -lt $items.Count; $i++) {
    $it = $items[$i]
    $comma = if ($i -lt ($items.Count - 1)) { "," } else { "" }
    [void]$sb.AppendLine("    {")
    [void]$sb.AppendLine('      "id": "' + (Escape-JsonString $it.Id) + '",')
    [void]$sb.AppendLine('      "name": "' + (Escape-JsonString $it.Name) + '",')
    [void]$sb.AppendLine('      "version": "' + (Escape-JsonString $it.Version) + '",')
    [void]$sb.AppendLine('      "author": "' + (Escape-JsonString $it.Author) + '",')
    [void]$sb.AppendLine('      "description": "' + (Escape-JsonString $it.Description) + '",')
    [void]$sb.AppendLine('      "kind": "' + (Escape-JsonString $it.Kind) + '",')
    [void]$sb.AppendLine('      "download_url": "' + (Escape-JsonString $it.DownloadUrl) + '",')
    [void]$sb.AppendLine('      "mirror_url": "' + (Escape-JsonString $it.MirrorUrl) + '",')
    [void]$sb.AppendLine('      "sha256": "' + (Escape-JsonString $it.Sha256) + '",')
    [void]$sb.AppendLine('      "size_bytes": ' + $it.SizeBytes + ',')
    [void]$sb.AppendLine('      "swatches": ' + (Format-JsonStringArray $it.Swatches) + ',')
    [void]$sb.AppendLine('      "extensions": ' + (Format-JsonStringArray $it.Extensions))
    [void]$sb.AppendLine("    }$comma")
}
[void]$sb.AppendLine("  ]")
[void]$sb.AppendLine("}")

[System.IO.File]::WriteAllText($registryPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))

Write-Host "Built $($items.Count) QView extension artifacts -> $distDir"
foreach ($it in $items) {
    Write-Host ("  [{0,-6}] {1,-30} {2,6} B  {3}" -f $it.Kind, $it.FileName, $it.SizeBytes, $it.Sha256)
}
