$ErrorActionPreference = "Stop"

if ($args.Count -lt 2) {
    [Console]::Error.WriteLine("Usage: run.ps1 <model.gguf> <output.md>")
    exit 2
}

$InputPath = [string]$args[0]
$OutputPath = [string]$args[1]

if (-not (Test-Path -LiteralPath $InputPath -PathType Leaf)) {
    [Console]::Error.WriteLine("Input file not found: $InputPath")
    exit 1
}

function Format-ByteSize {
    param([int64]$Bytes)
    if ($Bytes -lt 1024) { return "$Bytes B" }
    $units = @("B", "KB", "MB", "GB", "TB")
    $v = [double]$Bytes
    $u = 0
    while ($v -ge 1024.0 -and $u -lt ($units.Count - 1)) {
        $v /= 1024.0
        $u++
    }
    return ("{0:N2} {1}" -f $v, $units[$u])
}

function Escape-MdCell {
    param([string]$Text)
    if ($null -eq $Text) { return "" }
    $s = ($Text -replace "[\r\n\t]+", " ").Trim()
    $s = $s -replace "\|", "\|"
    if ($s.Length -gt 160) {
        return $s.Substring(0, 157) + "..."
    }
    return $s
}

$TypeNames = @{
    0  = "UINT8"
    1  = "INT8"
    2  = "UINT16"
    3  = "INT16"
    4  = "UINT32"
    5  = "INT32"
    6  = "FLOAT32"
    7  = "BOOL"
    8  = "STRING"
    9  = "ARRAY"
    10 = "UINT64"
    11 = "INT64"
    12 = "FLOAT64"
}

$ScalarSizes = @{
    0  = 1
    1  = 1
    2  = 2
    3  = 2
    4  = 4
    5  = 4
    6  = 4
    7  = 1
    10 = 8
    11 = 8
    12 = 8
}

$FileTypeNames = @{
    0  = "ALL_F32"
    1  = "MOSTLY_F16"
    2  = "MOSTLY_Q4_0"
    3  = "MOSTLY_Q4_1"
    7  = "MOSTLY_Q8_0"
    8  = "MOSTLY_Q5_0"
    9  = "MOSTLY_Q5_1"
    10 = "MOSTLY_Q2_K"
    11 = "MOSTLY_Q3_K_S"
    12 = "MOSTLY_Q3_K_M"
    13 = "MOSTLY_Q3_K_L"
    14 = "MOSTLY_Q4_K_S"
    15 = "MOSTLY_Q4_K_M"
    16 = "MOSTLY_Q5_K_S"
    17 = "MOSTLY_Q5_K_M"
    18 = "MOSTLY_Q6_K"
    19 = "MOSTLY_IQ2_XXS"
    20 = "MOSTLY_IQ2_XS"
    21 = "MOSTLY_Q2_K_S"
    22 = "MOSTLY_IQ3_XS"
    23 = "MOSTLY_IQ3_XXS"
    24 = "MOSTLY_IQ1_S"
    25 = "MOSTLY_IQ4_NL"
    26 = "MOSTLY_IQ3_S"
    27 = "MOSTLY_IQ3_M"
    28 = "MOSTLY_IQ2_S"
    29 = "MOSTLY_IQ2_M"
    30 = "MOSTLY_IQ4_XS"
    31 = "MOSTLY_IQ1_M"
    32 = "MOSTLY_BF16"
    36 = "MOSTLY_TQ1_0"
    37 = "MOSTLY_TQ2_0"
    38 = "MOSTLY_MXFP4_MOE"
}

$script:Stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
$script:TimeBudgetMs = 5500
$script:TimeExceeded = $false

function Read-GgufString {
    param(
        [System.IO.BinaryReader]$Br,
        [System.IO.FileStream]$Fs,
        [int]$MaxPreviewBytes = 384
    )
    $uLen = $Br.ReadUInt64()
    if ($uLen -eq 0) { return "" }
    $remaining = $Fs.Length - $Fs.Position
    if ($uLen -gt [uint64]$remaining) {
        throw "GGUF string length ($uLen) exceeds remaining file bytes ($remaining)."
    }
    $len = [int64]$uLen
    if ($len -le $MaxPreviewBytes) {
        $bytes = $Br.ReadBytes([int]$len)
        return [System.Text.Encoding]::UTF8.GetString($bytes)
    }
    $head = $Br.ReadBytes($MaxPreviewBytes)
    $null = $Fs.Seek(($len - $MaxPreviewBytes), [System.IO.SeekOrigin]::Current)
    $preview = [System.Text.Encoding]::UTF8.GetString($head)
    return "$preview... (共 $(Format-ByteSize -Bytes $len))"
}

function Read-GgufScalar {
    param(
        [System.IO.BinaryReader]$Br,
        [int]$VType
    )
    switch ($VType) {
        0  { return $Br.ReadByte() }
        1  { return $Br.ReadSByte() }
        2  { return $Br.ReadUInt16() }
        3  { return $Br.ReadInt16() }
        4  { return $Br.ReadUInt32() }
        5  { return $Br.ReadInt32() }
        6  { return [Math]::Round([double]$Br.ReadSingle(), 6) }
        7  { return ($Br.ReadByte() -ne 0) }
        10 { return $Br.ReadUInt64() }
        11 { return $Br.ReadInt64() }
        12 { return [Math]::Round($Br.ReadDouble(), 6) }
        default { throw "Unsupported scalar type id: $VType" }
    }
}

function Read-GgufValue {
    param(
        [System.IO.BinaryReader]$Br,
        [System.IO.FileStream]$Fs,
        [int]$VType,
        [int]$Depth = 0
    )
    if ($Depth -gt 4) {
        throw "GGUF nested array depth exceeded."
    }
    if ($ScalarSizes.ContainsKey($VType)) {
        $val = Read-GgufScalar -Br $Br -VType $VType
        return [pscustomobject]@{
            Raw     = $val
            Display = [string]$val
            TypeStr = $TypeNames[$VType]
        }
    }
    if ($VType -eq 8) {
        $s = Read-GgufString -Br $Br -Fs $Fs -MaxPreviewBytes 384
        return [pscustomobject]@{
            Raw     = $s
            Display = $s
            TypeStr = "STRING"
        }
    }
    if ($VType -eq 9) {
        $elemType = [int]$Br.ReadUInt32()
        $elemCount = $Br.ReadUInt64()
        $elemTypeName = if ($TypeNames.ContainsKey($elemType)) { $TypeNames[$elemType] } else { "TYPE_$elemType" }

        if ($ScalarSizes.ContainsKey($elemType)) {
            $elemSize = [int64]$ScalarSizes[$elemType]
            $totalBytes = [uint64]$elemCount * [uint64]$elemSize
            $remaining = [uint64]($Fs.Length - $Fs.Position)
            if ($totalBytes -gt $remaining) {
                throw "GGUF scalar array size ($totalBytes) exceeds file length."
            }
            if ($elemCount -le 6) {
                $vals = New-Object System.Collections.Generic.List[string]
                for ($k = 0; $k -lt [int]$elemCount; $k++) {
                    $vals.Add([string](Read-GgufScalar -Br $Br -VType $elemType))
                }
                return [pscustomobject]@{
                    Raw     = $vals.ToArray()
                    Display = "[" + ($vals -join ", ") + "]"
                    TypeStr = "ARRAY<$elemTypeName>"
                }
            }
            $null = $Fs.Seek([int64]$totalBytes, [System.IO.SeekOrigin]::Current)
            return [pscustomobject]@{
                Raw     = $elemCount
                Display = "[$elemTypeName x $elemCount, 跳过 $(Format-ByteSize -Bytes ([int64]$totalBytes))]"
                TypeStr = "ARRAY<$elemTypeName>"
            }
        }

        if ($elemType -eq 8) {
            if ($elemCount -le 6) {
                $vals = New-Object System.Collections.Generic.List[string]
                for ($k = 0; $k -lt [int]$elemCount; $k++) {
                    $vals.Add('"' + (Read-GgufString -Br $Br -Fs $Fs -MaxPreviewBytes 96) + '"')
                }
                return [pscustomobject]@{
                    Raw     = $vals.ToArray()
                    Display = "[" + ($vals -join ", ") + "]"
                    TypeStr = "ARRAY<STRING>"
                }
            }

            $samples = New-Object System.Collections.Generic.List[string]
            $skippedAll = $true
            for ($k = [uint64]0; $k -lt $elemCount; $k++) {
                if (($k -band 1023) -eq 0 -and $script:Stopwatch.ElapsedMilliseconds -gt $script:TimeBudgetMs) {
                    $script:TimeExceeded = $true
                    $skippedAll = $false
                    break
                }
                if ($k -lt 3) {
                    $samples.Add('"' + (Read-GgufString -Br $Br -Fs $Fs -MaxPreviewBytes 48) + '"')
                } else {
                    $slen = $Br.ReadUInt64()
                    if ($slen -gt 0) {
                        $remaining = [uint64]($Fs.Length - $Fs.Position)
                        if ($slen -gt $remaining) {
                            throw "GGUF string array item length ($slen) exceeds file length."
                        }
                        $null = $Fs.Seek([int64]$slen, [System.IO.SeekOrigin]::Current)
                    }
                }
            }
            $sampleText = if ($samples.Count -gt 0) { ", 示例: " + ($samples -join ", ") } else { "" }
            $suffix = if (-not $skippedAll) { " (已达时限提前截断)" } else { "" }
            return [pscustomobject]@{
                Raw     = $elemCount
                Display = "[STRING x $elemCount$sampleText]$suffix"
                TypeStr = "ARRAY<STRING>"
            }
        }

        if ($elemType -eq 9) {
            for ($k = [uint64]0; $k -lt $elemCount; $k++) {
                if ($script:Stopwatch.ElapsedMilliseconds -gt $script:TimeBudgetMs) {
                    $script:TimeExceeded = $true
                    break
                }
                $null = Read-GgufValue -Br $Br -Fs $Fs -VType 9 -Depth ($Depth + 1)
            }
            return [pscustomobject]@{
                Raw     = $elemCount
                Display = "[ARRAY x $elemCount]"
                TypeStr = "ARRAY<ARRAY>"
            }
        }

        throw "Unknown GGUF array element type: $elemType"
    }
    throw "Unknown GGUF value type: $VType"
}

$fs = [System.IO.FileStream]::new(
    $InputPath,
    [System.IO.FileMode]::Open,
    [System.IO.FileAccess]::Read,
    [System.IO.FileShare]::ReadWrite
)

$version = [uint32]0
$tensorCount = [uint64]0
$kvCount = [uint64]0
$fileSize = $fs.Length
$entries = New-Object System.Collections.Generic.List[object]
$meta = @{}
$parseNote = ""

try {
    if ($fileSize -lt 24) {
        [Console]::Error.WriteLine("File too small to be a valid GGUF model ($fileSize bytes).")
        exit 1
    }
    $br = New-Object System.IO.BinaryReader($fs, [System.Text.Encoding]::UTF8, $true)
    try {
        $magic = $br.ReadBytes(4)
        if ($magic.Length -lt 4 -or $magic[0] -ne 0x47 -or $magic[1] -ne 0x47 -or $magic[2] -ne 0x55 -or $magic[3] -ne 0x46) {
            [Console]::Error.WriteLine("Invalid GGUF magic header (expected 'GGUF').")
            exit 1
        }
        $version = $br.ReadUInt32()
        if ($version -lt 2 -or $version -gt 3) {
            $parseNote = "检测到 GGUF v$version（仅完整支持 v2/v3 头部解析）。"
        } else {
            $tensorCount = $br.ReadUInt64()
            $kvCount = $br.ReadUInt64()
            $limit = [int][Math]::Min([uint64]64, $kvCount)
            for ($i = 0; $i -lt $limit; $i++) {
                if ($script:TimeExceeded -or $script:Stopwatch.ElapsedMilliseconds -gt $script:TimeBudgetMs) {
                    $script:TimeExceeded = $true
                    break
                }
                $key = Read-GgufString -Br $br -Fs $fs -MaxPreviewBytes 256
                $vtype = [int]$br.ReadUInt32()
                $valObj = Read-GgufValue -Br $br -Fs $fs -VType $vtype -Depth 0
                $entries.Add([pscustomobject]@{
                    Key     = $key
                    TypeStr = $valObj.TypeStr
                    Display = $valObj.Display
                })
                if (-not $meta.ContainsKey($key)) {
                    $meta[$key] = $valObj.Raw
                }
                if ($script:TimeExceeded) { break }
            }
        }
    } finally {
        $br.Dispose()
    }
} finally {
    $fs.Dispose()
}

$arch = if ($meta.ContainsKey("general.architecture")) { [string]$meta["general.architecture"] } else { "未知" }
$modelName = if ($meta.ContainsKey("general.name")) { [string]$meta["general.name"] } else { [System.IO.Path]::GetFileNameWithoutExtension($InputPath) }
$author = if ($meta.ContainsKey("general.organization")) {
    [string]$meta["general.organization"]
} elseif ($meta.ContainsKey("general.author")) {
    [string]$meta["general.author"]
} else {
    ""
}

$fileTypeText = "未知"
if ($meta.ContainsKey("general.file_type") -and -not ($meta["general.file_type"] -is [System.Array])) {
    $ftId = 0
    if ([int]::TryParse([string]$meta["general.file_type"], [ref]$ftId)) {
        if ($FileTypeNames.ContainsKey($ftId)) {
            $fileTypeText = "$($FileTypeNames[$ftId]) (id=$ftId)"
        } else {
            $fileTypeText = "id=$ftId"
        }
    }
}

$ctxLen = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.context_length")) { [string]$meta["$arch.context_length"] } else { "-" }
$embLen = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.embedding_length")) { [string]$meta["$arch.embedding_length"] } else { "-" }
$blocks = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.block_count")) { [string]$meta["$arch.block_count"] } else { "-" }
$headQ = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.attention.head_count")) { [string]$meta["$arch.attention.head_count"] } else { "-" }
$headKv = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.attention.head_count_kv")) { [string]$meta["$arch.attention.head_count_kv"] } else { "" }
$headsText = if ($headKv) { "$headQ (KV: $headKv)" } else { $headQ }
$ffnLen = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.feed_forward_length")) { [string]$meta["$arch.feed_forward_length"] } else { "" }
$ropeBase = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.rope.freq_base")) { [string]$meta["$arch.rope.freq_base"] } else { "" }
$experts = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.expert_count")) { [string]$meta["$arch.expert_count"] } else { "" }
$expertsUsed = if ($arch -ne "未知" -and $meta.ContainsKey("$arch.expert_used_count")) { [string]$meta["$arch.expert_used_count"] } else { "" }

$fileName = [System.IO.Path]::GetFileName($InputPath)
$safeArch = Escape-MdCell $arch
$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("# $fileName")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("> GGUF v$version | 架构：$safeArch | 量化：$(Escape-MdCell $fileTypeText) | 体积：$(Format-ByteSize -Bytes $fileSize) | 张量数：$tensorCount")
[void]$sb.AppendLine("")

if ($parseNote) {
    [void]$sb.AppendLine("> $parseNote")
    [void]$sb.AppendLine("")
}

[void]$sb.AppendLine("## 核心模型规格")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("| 规格项 | 数值 |")
[void]$sb.AppendLine("| --- | --- |")
[void]$sb.AppendLine("| 模型名称 | $(Escape-MdCell $modelName) |")
if ($author) {
    [void]$sb.AppendLine("| 作者 / 机构 | $(Escape-MdCell $author) |")
}
[void]$sb.AppendLine("| 模型架构 | ``$safeArch`` |")
[void]$sb.AppendLine("| 量化 / 文件类型 | ``$(Escape-MdCell $fileTypeText)`` |")
[void]$sb.AppendLine("| 上下文长度 (Context Length) | $(Escape-MdCell $ctxLen) |")
[void]$sb.AppendLine("| 嵌入维度 (Embedding Length) | $(Escape-MdCell $embLen) |")
[void]$sb.AppendLine("| Transformer 层数 | $(Escape-MdCell $blocks) |")
[void]$sb.AppendLine("| 注意力头数 (Q / KV) | $(Escape-MdCell $headsText) |")
if ($ffnLen) {
    [void]$sb.AppendLine("| FFN 隐藏维度 | $(Escape-MdCell $ffnLen) |")
}
if ($experts) {
    $moeText = if ($expertsUsed) { "$experts (每次激活 $expertsUsed)" } else { $experts }
    [void]$sb.AppendLine("| MoE 专家数 | $(Escape-MdCell $moeText) |")
}
if ($ropeBase) {
    [void]$sb.AppendLine("| RoPE 基频 | $(Escape-MdCell $ropeBase) |")
}
[void]$sb.AppendLine("| 张量数量 (Tensors) | $tensorCount |")
[void]$sb.AppendLine("| 元数据条目数 (KV Count) | $kvCount |")
[void]$sb.AppendLine("| 文件总大小 | $(Format-ByteSize -Bytes $fileSize) ($fileSize 字节) |")
[void]$sb.AppendLine("| 头部解析耗时 | $($script:Stopwatch.ElapsedMilliseconds) ms |")
[void]$sb.AppendLine("")

if ($entries.Count -gt 0) {
    [void]$sb.AppendLine("## 元数据键值表（已展示 $($entries.Count) / $kvCount 项）")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("| 键名 | 类型 | 值 |")
    [void]$sb.AppendLine("| --- | --- | --- |")
    foreach ($ent in $entries) {
        [void]$sb.AppendLine("| ``$(Escape-MdCell $ent.Key)`` | $(Escape-MdCell $ent.TypeStr) | $(Escape-MdCell $ent.Display) |")
    }
    [void]$sb.AppendLine("")
    if ($kvCount -gt [uint64]$entries.Count) {
        $reason = if ($script:TimeExceeded) { "大词表数组跳过耗时已触及安全阈值，已跳过其余元数据" } else { "仅展示前 64 项元数据" }
        [void]$sb.AppendLine("> 提示：$reason。")
        [void]$sb.AppendLine("")
    }
}

$outDir = [System.IO.Path]::GetDirectoryName($OutputPath)
if (-not [string]::IsNullOrEmpty($outDir) -and -not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}
[System.IO.File]::WriteAllText($OutputPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))
