$ErrorActionPreference = "Stop"

if ($args.Count -lt 2) {
    [Console]::Error.WriteLine("Usage: run.ps1 <input.xmind> <output.md>")
    exit 2
}

$InputPath = [string]$args[0]
$OutputPath = [string]$args[1]

if (-not (Test-Path -LiteralPath $InputPath -PathType Leaf)) {
    [Console]::Error.WriteLine("Input file not found: $InputPath")
    exit 1
}

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$script:TotalTopics = 0
$script:MaxTopics = 2000
$script:MaxSheets = 64
$script:MaxLabelsPerTopic = 32
$script:MaxEntryBytes = 8388608
$script:Truncated = $false
$script:SheetsTruncated = $false

function Clean-Inline {
    param(
        [string]$Text,
        [int]$MaxLen = 160
    )
    if ([string]::IsNullOrWhiteSpace($Text)) { return "" }
    $s = ($Text -replace "[\r\n\t]+", " ").Trim()
    $s = $s -replace "\s{2,}", " "
    if ($s.Length -gt $MaxLen) {
        return $s.Substring(0, $MaxLen - 3) + "..."
    }
    return $s
}

function Clean-MermaidLabel {
    param([string]$Text)
    $s = Clean-Inline -Text $Text -MaxLen 38
    if ([string]::IsNullOrEmpty($s)) { $s = "(无标题)" }
    $s = $s -replace '"', "'"
    $s = $s -replace '[\[\]\(\)\{\}\|;<>`]', ' '
    $s = ($s -replace '\s{2,}', ' ').Trim()
    if ([string]::IsNullOrEmpty($s)) { $s = "节点" }
    return $s
}

function Convert-JsonTopic {
    param(
        [object]$Topic,
        [int]$Depth = 0
    )
    if ($null -eq $Topic -or $Depth -gt 32) { return $null }
    if ($script:TotalTopics -ge $script:MaxTopics) {
        $script:Truncated = $true
        return $null
    }
    $script:TotalTopics++

    $title = "(无标题)"
    if ($Topic.PSObject.Properties["title"] -and -not [string]::IsNullOrWhiteSpace([string]$Topic.title)) {
        $title = Clean-Inline -Text ([string]$Topic.title) -MaxLen 180
    }

    $labels = New-Object System.Collections.Generic.List[string]
    if ($Topic.PSObject.Properties["labels"] -and $null -ne $Topic.labels) {
        foreach ($lb in @($Topic.labels)) {
            if ($labels.Count -ge $script:MaxLabelsPerTopic) { break }
            $cl = Clean-Inline -Text ([string]$lb) -MaxLen 40
            if ($cl) { $labels.Add($cl) }
        }
    }

    $note = ""
    if ($Topic.PSObject.Properties["notes"] -and $null -ne $Topic.notes) {
        if ($Topic.notes.PSObject.Properties["plain"] -and $null -ne $Topic.notes.plain) {
            if ($Topic.notes.plain.PSObject.Properties["content"]) {
                $note = Clean-Inline -Text ([string]$Topic.notes.plain.content) -MaxLen 120
            }
        }
    }

    $children = New-Object System.Collections.Generic.List[object]
    $detached = New-Object System.Collections.Generic.List[object]

    if ($Topic.PSObject.Properties["children"] -and $null -ne $Topic.children) {
        if ($Topic.children.PSObject.Properties["attached"] -and $null -ne $Topic.children.attached) {
            foreach ($ch in @($Topic.children.attached)) {
                $node = Convert-JsonTopic -Topic $ch -Depth ($Depth + 1)
                if ($null -ne $node) { $children.Add($node) }
            }
        }
        if ($Topic.children.PSObject.Properties["detached"] -and $null -ne $Topic.children.detached) {
            foreach ($ch in @($Topic.children.detached)) {
                $node = Convert-JsonTopic -Topic $ch -Depth ($Depth + 1)
                if ($null -ne $node) { $detached.Add($node) }
            }
        }
        if ($Topic.children.PSObject.Properties["summary"] -and $null -ne $Topic.children.summary) {
            foreach ($ch in @($Topic.children.summary)) {
                $node = Convert-JsonTopic -Topic $ch -Depth ($Depth + 1)
                if ($null -ne $node) { $children.Add($node) }
            }
        }
    }

    return [pscustomobject]@{
        Title    = $title
        Labels   = $labels.ToArray()
        Note     = $note
        Children = $children.ToArray()
        Detached = $detached.ToArray()
    }
}

function Get-XmlChildElements {
    param(
        [System.Xml.XmlNode]$Node,
        [string]$LocalName
    )
    $list = New-Object System.Collections.Generic.List[System.Xml.XmlElement]
    if ($null -eq $Node) { return $list.ToArray() }
    foreach ($child in $Node.ChildNodes) {
        if ($child.NodeType -eq [System.Xml.XmlNodeType]::Element -and $child.LocalName -eq $LocalName) {
            $list.Add([System.Xml.XmlElement]$child)
        }
    }
    return $list.ToArray()
}

function Convert-XmlTopic {
    param(
        [System.Xml.XmlElement]$El,
        [int]$Depth = 0
    )
    if ($null -eq $El -or $Depth -gt 32) { return $null }
    if ($script:TotalTopics -ge $script:MaxTopics) {
        $script:Truncated = $true
        return $null
    }
    $script:TotalTopics++

    $title = "(无标题)"
    $titleEls = @(Get-XmlChildElements -Node $El -LocalName "title")
    if ($titleEls.Count -gt 0 -and -not [string]::IsNullOrWhiteSpace($titleEls[0].InnerText)) {
        $title = Clean-Inline -Text $titleEls[0].InnerText -MaxLen 180
    }

    $labels = New-Object System.Collections.Generic.List[string]
    foreach ($labelsEl in @(Get-XmlChildElements -Node $El -LocalName "labels")) {
        foreach ($lbEl in @(Get-XmlChildElements -Node $labelsEl -LocalName "label")) {
            if ($labels.Count -ge $script:MaxLabelsPerTopic) { break }
            $cl = Clean-Inline -Text $lbEl.InnerText -MaxLen 40
            if ($cl) { $labels.Add($cl) }
        }
        if ($labels.Count -ge $script:MaxLabelsPerTopic) { break }
    }

    $note = ""
    foreach ($notesEl in @(Get-XmlChildElements -Node $El -LocalName "notes")) {
        $plainEls = @(Get-XmlChildElements -Node $notesEl -LocalName "plain")
        if ($plainEls.Count -gt 0 -and -not [string]::IsNullOrWhiteSpace($plainEls[0].InnerText)) {
            $note = Clean-Inline -Text $plainEls[0].InnerText -MaxLen 120
            break
        }
    }

    $children = New-Object System.Collections.Generic.List[object]
    $detached = New-Object System.Collections.Generic.List[object]

    foreach ($childrenEl in @(Get-XmlChildElements -Node $El -LocalName "children")) {
        foreach ($topicsEl in @(Get-XmlChildElements -Node $childrenEl -LocalName "topics")) {
            $tType = $topicsEl.GetAttribute("type")
            foreach ($tEl in @(Get-XmlChildElements -Node $topicsEl -LocalName "topic")) {
                $node = Convert-XmlTopic -El $tEl -Depth ($Depth + 1)
                if ($null -ne $node) {
                    if ($tType -eq "detached") {
                        $detached.Add($node)
                    } else {
                        $children.Add($node)
                    }
                }
            }
        }
    }

    return [pscustomobject]@{
        Title    = $title
        Labels   = $labels.ToArray()
        Note     = $note
        Children = $children.ToArray()
        Detached = $detached.ToArray()
    }
}

function Count-TreeNodes {
    param([object]$Node)
    if ($null -eq $Node) { return 0 }
    $count = 1
    foreach ($c in $Node.Children) { $count += Count-TreeNodes -Node $c }
    foreach ($d in $Node.Detached) { $count += Count-TreeNodes -Node $d }
    return $count
}

function Append-MermaidFlow {
    param(
        [System.Text.StringBuilder]$Sb,
        [object]$Root,
        [int]$MaxNodes = 40
    )
    if ($null -eq $Root) { return }

    $queue = New-Object System.Collections.Generic.Queue[object]
    $edges = New-Object System.Collections.Generic.List[string]
    $defs = New-Object System.Collections.Generic.List[string]

    $rootLabel = Clean-MermaidLabel -Text $Root.Title
    $defs.Add("  N0([`"$rootLabel`"])")
    $queue.Enqueue([pscustomobject]@{ Id = 0; Node = $Root; Depth = 0 })
    $nextId = 1
    $overflowed = $false

    while ($queue.Count -gt 0) {
        $cur = $queue.Dequeue()
        $allKids = New-Object System.Collections.Generic.List[object]
        foreach ($c in $cur.Node.Children) { $allKids.Add($c) }
        foreach ($d in $cur.Node.Detached) { $allKids.Add($d) }

        foreach ($child in $allKids) {
            if ($nextId -ge $MaxNodes) {
                $overflowed = $true
                break
            }
            $cid = $nextId
            $nextId++
            $lbl = Clean-MermaidLabel -Text $child.Title
            if ($cur.Depth -eq 0) {
                $defs.Add("  N$cid[`"$lbl`"]")
            } else {
                $defs.Add("  N$cid(`"$lbl`")")
            }
            $edges.Add("  N$($cur.Id) --> N$cid")
            $queue.Enqueue([pscustomobject]@{ Id = $cid; Node = $child; Depth = ($cur.Depth + 1) })
        }
        if ($overflowed) { break }
    }

    [void]$Sb.AppendLine('```mermaid')
    [void]$Sb.AppendLine('flowchart LR')
    foreach ($d in $defs) { [void]$Sb.AppendLine($d) }
    foreach ($e in $edges) { [void]$Sb.AppendLine($e) }
    [void]$Sb.AppendLine('```')
    if ($overflowed) {
        [void]$Sb.AppendLine("")
        [void]$Sb.AppendLine("> 导图视图已按层级广度优先展示前 $MaxNodes 个核心节点，完整层级见下方大纲。")
    }
    [void]$Sb.AppendLine("")
}

function Append-Outline {
    param(
        [System.Text.StringBuilder]$Sb,
        [object]$Node,
        [int]$Depth = 0
    )
    if ($null -eq $Node) { return }
    $indentLevel = [Math]::Min($Depth, 8)
    $indent = "  " * $indentLevel

    $line = if ($Depth -eq 0) {
        "$indent- **$($Node.Title)**"
    } else {
        "$indent- $($Node.Title)"
    }
    if ($Node.Labels.Count -gt 0) {
        $tagText = ($Node.Labels | ForEach-Object { "``[$_]``" }) -join " "
        $line += " $tagText"
    }
    if (-not [string]::IsNullOrEmpty($Node.Note)) {
        $line += " — *$($Node.Note)*"
    }
    [void]$Sb.AppendLine($line)

    foreach ($c in $Node.Children) {
        Append-Outline -Sb $Sb -Node $c -Depth ($Depth + 1)
    }
    if ($Node.Detached.Count -gt 0) {
        $subIndent = "  " * [Math]::Min($Depth + 1, 8)
        [void]$Sb.AppendLine("$subIndent- *(自由主题)*")
        foreach ($d in $Node.Detached) {
            Append-Outline -Sb $Sb -Node $d -Depth ($Depth + 2)
        }
    }
}

function Read-ZipEntryUtf8 {
    param(
        [System.IO.Compression.ZipArchive]$Zip,
        [string]$EntryName,
        [int64]$MaxBytes = 8388608
    )
    $entry = $Zip.GetEntry($EntryName)
    if ($null -eq $entry) {
        foreach ($e in $Zip.Entries) {
            if ($e.FullName -ieq $EntryName) {
                $entry = $e
                break
            }
        }
    }
    if ($null -eq $entry) { return $null }
    if ($entry.Length -lt 0 -or $entry.Length -gt $MaxBytes) {
        throw "XMind entry '$EntryName' exceeds maximum allowed uncompressed size ($MaxBytes bytes)."
    }
    $stream = $entry.Open()
    try {
        $ms = New-Object System.IO.MemoryStream
        try {
            $buf = New-Object 'System.Byte[]' 65536
            [int64]$totalBytes = 0
            while ($true) {
                $bytesRead = $stream.Read($buf, 0, $buf.Length)
                if ($bytesRead -le 0) { break }
                $totalBytes += $bytesRead
                if ($totalBytes -gt $MaxBytes) {
                    throw "XMind entry '$EntryName' decompressed size exceeds maximum allowed limit ($MaxBytes bytes)."
                }
                $ms.Write($buf, 0, $bytesRead)
            }
            $raw = $ms.ToArray()
            if ($raw.Length -ge 3 -and $raw[0] -eq 0xEF -and $raw[1] -eq 0xBB -and $raw[2] -eq 0xBF) {
                return [System.Text.Encoding]::UTF8.GetString($raw, 3, $raw.Length - 3)
            }
            if ($raw.Length -ge 2 -and $raw[0] -eq 0xFF -and $raw[1] -eq 0xFE) {
                return [System.Text.Encoding]::Unicode.GetString($raw, 2, $raw.Length - 2)
            }
            if ($raw.Length -ge 2 -and $raw[0] -eq 0xFE -and $raw[1] -eq 0xFF) {
                return [System.Text.Encoding]::BigEndianUnicode.GetString($raw, 2, $raw.Length - 2)
            }
            return [System.Text.Encoding]::UTF8.GetString($raw)
        } finally {
            $ms.Dispose()
        }
    } finally {
        $stream.Dispose()
    }
}

$sheets = New-Object System.Collections.Generic.List[object]
$formatLabel = ""

try {
    $zip = [System.IO.Compression.ZipFile]::OpenRead($InputPath)
    try {
        $jsonText = Read-ZipEntryUtf8 -Zip $zip -EntryName "content.json" -MaxBytes $script:MaxEntryBytes
        if (-not [string]::IsNullOrWhiteSpace($jsonText)) {
            $formatLabel = "XMind Zen / 2020+ (content.json)"
            $parsed = $jsonText | ConvertFrom-Json
            $idx = 0
            foreach ($s in @($parsed)) {
                if ($sheets.Count -ge $script:MaxSheets) {
                    $script:SheetsTruncated = $true
                    break
                }
                $idx++
                $sTitle = if ($s.PSObject.Properties["title"] -and -not [string]::IsNullOrWhiteSpace([string]$s.title)) {
                    Clean-Inline -Text ([string]$s.title) -MaxLen 120
                } else {
                    "画布 $idx"
                }
                $root = if ($s.PSObject.Properties["rootTopic"]) {
                    Convert-JsonTopic -Topic $s.rootTopic -Depth 0
                } else {
                    $null
                }
                $sheets.Add([pscustomobject]@{ Title = $sTitle; Root = $root })
            }
        } else {
            $xmlText = Read-ZipEntryUtf8 -Zip $zip -EntryName "content.xml" -MaxBytes $script:MaxEntryBytes
            if ([string]::IsNullOrWhiteSpace($xmlText)) {
                [Console]::Error.WriteLine("Invalid .xmind archive: neither content.json nor content.xml was found.")
                exit 1
            }
            $formatLabel = "XMind 8 (content.xml)"
            $settings = New-Object System.Xml.XmlReaderSettings
            $settings.DtdProcessing = [System.Xml.DtdProcessing]::Prohibit
            $settings.XmlResolver = $null
            $settings.MaxCharactersInDocument = 8388608
            $settings.MaxCharactersFromEntities = 1024
            $xmlDoc = New-Object System.Xml.XmlDocument
            $xmlDoc.XmlResolver = $null
            $stringReader = New-Object System.IO.StringReader($xmlText)
            try {
                $xmlReader = [System.Xml.XmlReader]::Create($stringReader, $settings)
                try {
                    $xmlDoc.Load($xmlReader)
                } finally {
                    $xmlReader.Dispose()
                }
            } finally {
                $stringReader.Dispose()
            }
            $idx = 0
            foreach ($sheetEl in @(Get-XmlChildElements -Node $xmlDoc.DocumentElement -LocalName "sheet")) {
                if ($sheets.Count -ge $script:MaxSheets) {
                    $script:SheetsTruncated = $true
                    break
                }
                $idx++
                $titleEls = @(Get-XmlChildElements -Node $sheetEl -LocalName "title")
                $sTitle = if ($titleEls.Count -gt 0 -and -not [string]::IsNullOrWhiteSpace($titleEls[0].InnerText)) {
                    Clean-Inline -Text $titleEls[0].InnerText -MaxLen 120
                } else {
                    "画布 $idx"
                }
                $topicEls = @(Get-XmlChildElements -Node $sheetEl -LocalName "topic")
                $root = if ($topicEls.Count -gt 0) {
                    Convert-XmlTopic -El $topicEls[0] -Depth 0
                } else {
                    $null
                }
                $sheets.Add([pscustomobject]@{ Title = $sTitle; Root = $root })
            }
        }
    } finally {
        $zip.Dispose()
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}

if ($sheets.Count -eq 0) {
    [Console]::Error.WriteLine("No sheets found inside .xmind file.")
    exit 1
}

$fileName = [System.IO.Path]::GetFileNameWithoutExtension($InputPath)
$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("# $fileName")
[void]$sb.AppendLine("")
$truncParts = New-Object System.Collections.Generic.List[string]
if ($script:SheetsTruncated) { $truncParts.Add("已达 $script:MaxSheets 画布安全上限") }
if ($script:Truncated) { $truncParts.Add("已达 $script:MaxTopics 节点安全上限") }
$truncNote = if ($truncParts.Count -gt 0) { "（" + ($truncParts -join "，") + "）" } else { "" }
[void]$sb.AppendLine("> 格式：$formatLabel | 画布数：$($sheets.Count) | 节点总数：$($script:TotalTopics)$truncNote")
[void]$sb.AppendLine("")

$sheetNum = 0
foreach ($sheet in $sheets) {
    $sheetNum++
    $nodeCount = Count-TreeNodes -Node $sheet.Root
    [void]$sb.AppendLine("## 画布 ${sheetNum}：$($sheet.Title)")
    [void]$sb.AppendLine("")
    if ($null -eq $sheet.Root) {
        [void]$sb.AppendLine("_（空画布）_")
        [void]$sb.AppendLine("")
        continue
    }

    Append-MermaidFlow -Sb $sb -Root $sheet.Root -MaxNodes 40

    [void]$sb.AppendLine("### 完整层级大纲（共 $nodeCount 个节点）")
    [void]$sb.AppendLine("")
    Append-Outline -Sb $sb -Node $sheet.Root -Depth 0
    [void]$sb.AppendLine("")
}

$outDir = [System.IO.Path]::GetDirectoryName($OutputPath)
if (-not [string]::IsNullOrEmpty($outDir) -and -not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}
[System.IO.File]::WriteAllText($OutputPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))
