# QView 扩展开发与分发指南

QView 采用统一扩展模型，使用同一套清单规范覆盖**自定义配色主题（`.qview-theme`）**与**外部格式转换插件（`.qview-ext`）**，并在安全设计上延续 AppContainer 沙箱隔离原则：

- **主题包（`kind = "theme"`）**：纯静态 TOML 配色定义，零代码执行，体积上限 256 KB。
- **格式插件（`kind = "plugin"`）**：标准 ZIP 归档（扩展名 `.qview-ext`），包含 `manifest.toml` 与转换脚本/可执行文件，可将任意自定义格式转换为 QView 原生支持的文档（Markdown / HTML / Text / Image / PDF）。
- **组合扩展（`kind = "bundle"`）**：同时携带 `[colors]` 与 `[plugin]` 的 `.qview-ext` 压缩包。

---

## 1. 主题扩展包格式（`.qview-theme`）

主题扩展包是 UTF-8 编码的 TOML 文件。在资源管理器中选中 `.qview-theme` 按空格即可预览色板并一键安装，也可在「设置 -> 外观与尺寸」（Tab 2）右上角点击「导出当前配色」将当前配色方案导出为 `.qview-theme`。

### 完整字段说明

| 区域 | 字段 | 必填 | 说明 |
| --- | --- | --- | --- |
| 根节 | `id` | 是 | 唯一标识，仅允许小写字母、数字、`-`、`_`，首字符须为字母或数字，最长 64 字符 |
| 根节 | `name` | 否 | 显示名称（缺省回退为 `id`） |
| 根节 | `version` | 否 | 语义化版本号（缺省 `1.0.0`） |
| 根节 | `author` | 否 | 作者名（缺省 `社区作者`） |
| 根节 | `description` | 否 | 简短介绍 |
| 根节 | `kind` | 否 | 填 `"theme"`（省略时由存在 `[colors]` 自动推断） |
| 根节 | `homepage` | 否 | 项目或作者主页（HTTPS 链接） |
| `[colors]` | `dark` | 否 | `true` 为暗色系，`false` 为浅色系（缺省 `false`） |
| `[colors]` | `win_bg` | 是 | 窗口底色（`#RRGGBB`） |
| `[colors]` | `bar_bg` | 是 | 顶部工具栏底色 |
| `[colors]` | `content_bg` | 是 | 文档正文区域底色 |
| `[colors]` | `text` | 是 | 主正文文字颜色 |
| `[colors]` | `accent` | 是 | 主题强调色（按钮高亮、选中态、链接） |
| `[colors]` | `border` | 是 | 分割线与控件边框颜色 |
| `[colors]` | `toc_bg`, `stage_bg`, `surface`, `text_2`, `text_muted`, `code_bg`, `quote_bg`, `paper_bg` | 否 | 可选细粒度色阶覆盖；省略时由 6 个核心色自动和谐混色推导出完整 33 项 `UiColors` |

### 最小主题示例

```toml
id = "nord-frost"
name = "Nord Frost (北欧冷雾)"
version = "1.0.0"
author = "QView"
description = "北欧冷雾深蓝灰暗色主题"
kind = "theme"

[colors]
dark = true
win_bg = "#2E3440"
bar_bg = "#272C36"
content_bg = "#2E3440"
text = "#ECEFF4"
accent = "#88C0D0"
border = "#3B4252"
toc_bg = "#292E39"
code_bg = "#242933"
quote_bg = "#353C4A"
```

---

## 2. 格式转换插件协议（`.qview-ext`）

格式插件是一个标准 Deflate ZIP 归档，扩展名为 `.qview-ext`。归档内所有路径**必须使用正斜杠 `/` 相对路径**，且根目录必须包含 `manifest.toml`。

### 典型目录结构

```text
my-format-viewer/
├── manifest.toml
└── run.ps1          # 或 run.exe / tools/converter.py（仅允许 .exe / .ps1 / .py）
```

### `manifest.toml` 字段说明

```toml
id = "xmind-outline"
name = "XMind 思维导图大纲"
version = "1.0.0"
author = "QView"
description = "解析 .xmind 生成结构化 Markdown 大纲与 Mermaid 脑图"
kind = "plugin"
homepage = "https://github.com/waw666waw666/QView"

[plugin]
extensions = ["xmind"]
entry = "run.ps1"
args = ["{input}", "{output}"]
output = "markdown"
timeout_secs = 10
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `extensions` | 是 | 声明接管的文件后缀列表（小写、不含前导 `.`；禁止声明 `qview-ext` 与 `qview-theme`） |
| `entry` | 是 | 插件入口相对路径（出于安全限制仅允许 `.exe` / `.ps1` / `.py`，明确禁止 `.bat` / `.cmd` 批处理入口；须通过路径安全校验且位于扩展目录内） |
| `args` | 否 | 传给入口的参数数组，默认 `["{input}", "{output}"]`；运行时分别替换为只读源文件路径与临时输出文件路径 |
| `output` | 否 | 插件写出的中间格式，默认 `"markdown"`，可选值见下表 |
| `timeout_secs` | 否 | 硬超时秒数，默认 `10`，有效范围 `1..=30` |

### 支持的输出格式（`output`）

| `output` 值 | QView 渲染引擎 | 说明 |
| --- | --- | --- |
| `"markdown"` (`md`) | 原生 Markdown 引擎 | 支持标题大纲（自动生成目录侧栏）、表格、代码块、LaTeX 公式、原生矢量 Mermaid 流程图与 Ctrl+F 检索 |
| `"html"` (`htm`) | 原生 HTML 双模引擎 | 支持渲染视图与源码视图一键切换、大纲抽取与纯离线安全过滤 |
| `"text"` (`txt`) | 原生纯文本/代码引擎 | 支持自动换行、编码识别与行号检索 |
| `"image"` (`png`/`jpg`) | 原生图片引擎 | 支持缩放、适应窗口、旋转与剪贴板复制 |
| `"pdf"` | 内置 PDFium 引擎 | 支持多页排版、缩放与目录书签 |

### 编写插件入口的约定

1. **只读输入**：严禁修改或删除 `{input}` 指向的源文件；对于大文件（如 `.gguf` 模型权重）应仅读取头部字节而非整文件载入内存。
2. **UTF-8 输出**：文本/Markdown/HTML 类输出请以 UTF-8 编码写入 `{output}` 路径，体积上限 32 MB。
3. **PowerShell 5.1 兼容性**：如果入口为 `.ps1` 且包含中文字符，源文件请保存为 **带 BOM 的 UTF-8（UTF-8 with BOM）**，确保 Windows 自带 PowerShell 5.1（GBK 系统区域）正确解析中文字符串；输出文件请用 `[System.IO.File]::WriteAllText($out, $text, [System.Text.UTF8Encoding]::new($false))` 写出无 BOM UTF-8。
4. **退出码与错误回显规范**：成功返回退出码 `0` 并确保 `{output}` 非空；失败返回非零退出码并在 `stderr` 输出简短可读的错误原因（DecoderBroker 会捕获并展示最多 512 字节的有界 `stderr` 摘要）。

---

## 3. 安全边界与沙箱隔离

QView 的扩展机制针对不可信文件和恶意扩展包做了多层强制防线：

1. **AppContainer 隔离与内存传递**：受限预览窗口（AppContainer Viewer）永不直接访问 `%APPDATA%\QView\extensions`。Helper 进程负责解析当前启用的自定义主题与插件路由表，通过内存 `[runtime]` 快照传递给 Viewer。
2. **Zip Slip 与体积炸弹拦截**：解包前对所有归档条目执行 `is_safe_rel_path` 校验，拒绝 `..`、反斜杠 `\`、盘符 `:`、前导/尾随 `/`、空字节、尾随点/空格以及 Windows 保留设备名（`CON`、`NUL`、`COM1` 等）。压缩包上限 32 MB、解压总体积上限 64 MB、文件数上限 256。
3. **安装期与运行前 SHA-256 防篡改**：
   - 安装官方商店扩展前，校验整包 SHA-256 与 `registry.json` 一致，通过后才原子解包并替换目录。
   - 安装插件时将入口文件的 SHA-256 记录到 `state.toml`（`trusted_entry_sha256`）。每次执行插件前，DecoderBroker 均会先规范化路径校验防符号链接逃逸，再重算入口文件 SHA-256；一旦发现外部篡改，立即拒绝执行。
4. **进程超时、入口白名单与 JobObject 隔离**：插件转换仅由 DecoderBroker 在主界面之外运行，仅放行 `.exe` / `.ps1` / `.py` 入口（明确拒绝 `.bat` / `.cmd` 批处理入口以规避 `cmd.exe` 命令注入风险），强制挂载 Windows JobObject 并在达到 `timeout_secs`（上限 30 秒）或退出时立即终止整棵子进程树，防止僵尸进程残留；失败时仅截取最多 512 字节有界 `stderr` 回传展示。`%LOCALAPPDATA%\QView\plugin_cache` 仅作为转换输出的临时暂存目录，在只读句柄移交给受限预览窗口后立即删除清理，不在磁盘持久化保留。
5. **纯 HTTPS 商店源**：商店清单 `registry.json` 仅接受 `https://` 下载地址，自动过滤任意 `http://` 或本地路径条目。

---

## 4. 本地打包与向官方商店提交 PR

仓库内置了官方扩展打包脚本 `tools/build-extensions.ps1`：

1. **新增源码**：
   - 主题扩展：放入 `extensions/themes/<your-id>.qview-theme`。
   - 格式插件：在 `extensions/plugins/<your-id>/` 下放置 `manifest.toml` 与入口脚本/文件。
2. **生成分发产物与真实 SHA-256 清单**：
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\build-extensions.ps1
   ```
   该脚本会使用确定性时间戳和正斜杠相对路径把插件打包到 `extensions/dist/<id>.qview-ext`，复制主题到 `extensions/dist/<id>.qview-theme`，计算真实 SHA-256 与精确字节数，并更新 `extensions/registry.json`（包含 GitHub Raw 主源与 jsDelivr CDN 镜像源）。
3. **本地实测**：
   - 在资源管理器中选中生成的 `.qview-theme` 或 `.qview-ext` 按空格预览并点击安装，验证预览效果与边界异常。
4. **提交 Pull Request**：
   - 将源码、`extensions/dist/` 产物及更新后的 `extensions/registry.json` 一并提交 PR 至 `waw666waw666/QView`。

---

## English Reference

QView uses a unified extension model covering static themes (`.qview-theme`) and out-of-process format-converter plugins (`.qview-ext`):

- **Themes (`.qview-theme`)**: UTF-8 TOML declaring `id`, `name`, `version`, `author`, `description`, `kind = "theme"`, and `[colors]` (`dark` plus 6 required hex tokens: `win_bg`, `bar_bg`, `content_bg`, `text`, `accent`, `border`; optional overrides such as `toc_bg`, `code_bg`, `quote_bg`). Zero code execution. Export the active scheme from `Settings -> 外观与尺寸` (Tab 2, top-right "导出当前配色" button).
- **Plugins (`.qview-ext`)**: Standard ZIP archives using forward-slash relative paths with `manifest.toml` at the root and a `[plugin]` section (`extensions`, `entry`, optional `args` defaulting to `["{input}", "{output}"]`, `output` in `markdown | html | text | image | pdf`, and `timeout_secs` in `1..=30`). For security, `entry` only permits `.exe`, `.ps1`, or `.py` (`.bat` and `.cmd` batch entries are rejected). Non-zero exits surface a bounded `stderr` excerpt (up to 512 bytes).
- **Isolation & Integrity**: AppContainer Viewers never read `%APPDATA%\QView\extensions` directly; the Helper passes active theme colors and plugin routes in memory. Package archives are validated against Zip Slip, Windows reserved names, and size limits (32 MiB compressed / 64 MiB extracted). Entry files are SHA-256 pinned at install time (`state.toml`) and re-verified before every execution inside a timeout-bounded Windows JobObject. `%LOCALAPPDATA%\QView\plugin_cache` is used strictly as transient staging and is unlinked immediately after read-only handle hand-off to the Viewer.
- **Packaging & Store PRs**: Place source files under `extensions/themes/` or `extensions/plugins/<id>/`, run `.\tools\build-extensions.ps1` to generate deterministic `extensions/dist/` artifacts and update `extensions/registry.json` with verified SHA-256 checksums, test locally in QView, and submit a PR to `waw666waw666/QView`.
