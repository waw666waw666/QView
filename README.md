<h1 align="center">QView</h1>

<p align="center">
  <strong>现代极速、极低内存占用的 Windows 空格文件预览器。</strong><br>
  在资源管理器中选中任意文件，按下 <code>Space</code>，即刻无感预览。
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
  <img src="assets/screenshots/preview-md.png" alt="QView Markdown 预览" width="860">
</p>

<p align="center">
  <a href="#界面预览">界面预览</a> ·
  <a href="#核心特性">核心特性</a> ·
  <a href="#支持格式">支持格式</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#项目结构">项目结构</a> ·
  <a href="#更多文档">更多文档</a>
</p>

---

## 开源致谢与修改声明

> **GPL-3.0 §5(a) 修改声明**：本项目于 **2026-12** 基于 **[DavidMoffatt-web/qlite](https://github.com/DavidMoffatt-web/qlite)**（`v0.3.0`，`GPL-3.0-or-later`）深度修改与派生重构。QView 完整保留上游约 3 MB 常驻内存、纯原生 Rust 渲染与 Windows AppContainer 沙箱隔离的核心引擎，并在此基础上全面重建现代交互界面、DOCX/PPTX 后台无感精确打印页引擎、中文排版与 GBK/IME 适配、LaTeX/Mermaid/HTML/Hex 文档内核、拖拽式布局定制器以及统一扩展中心。本项目遵循 `GPL-3.0-or-later` 开源。

---

## 为什么选择 QView

- **按空格就能看**：在资源管理器中选中文件按 `Space`，不用打开 Office、浏览器或任何外部程序。
- **真正的轻量原生体验**：纯 Rust + DirectWrite/GDI，后台常驻约 3–4 MB，零 WebView2、零 Electron。
- **安全默认**：每个预览窗口运行在独立的 Windows AppContainer 沙箱和内存上限 JobObject 中，只读访问授权文件，预览过程不联网、不改写原文件。
- **文档能力超出普通预览器**：Markdown（LaTeX / Mermaid）、DOCX/PPTX、PDF、HTML 双模、Hex、JSON 大纲、Diff、压缩包、图片、音视频等一并支持。
- **中文用户优先**：UTF-8 / GBK / ANSI 自动识别、CJK 精确折行、IME 组合输入搜索、全中文界面。
- **可扩展**：主题包 + 隔离插件，一键安装 `.qview-theme` / `.qview-ext`。

---

## 界面预览

| Markdown 原生排版（目录、LaTeX、Mermaid） | DOCX 后台无感精确打印页模式 |
| --- | --- |
| ![QView Markdown 预览](assets/screenshots/preview-md.png) | ![QView DOCX 精确预览](assets/screenshots/preview-docx.png) |

| 拖拽式布局定制器与外观设置 | 统一扩展中心（主题包 / 格式插件 / 官方商店） |
| --- | --- |
| ![QView 布局设置](assets/screenshots/settings-layout.png) | ![QView 扩展中心](assets/screenshots/settings-extensions.png) |

---

## 横向对比

| 维度 | QView v1.0 | QuickLook 4.x | PowerToys Peek | 上游 qlite 0.3.0 |
| --- | --- | --- | --- | --- |
| 后台常驻内存 | **约 3–4 MB** | 约 200–280 MB | 约 1.5–2.8 GB | 约 3.5 MB |
| 依赖 WebView2 / Electron | **否（纯原生 Rust + DirectWrite/GDI）** | 部分插件依赖 | 是（WinUI 3 + WebView2） | 否 |
| 预览进程沙箱隔离 | **Windows AppContainer + 低完整性** | 无 | 无 | Windows AppContainer |
| DOCX / PPTX 排版还原 | **双模：内置秒开 + 后台无感精确打印页缓存** | 依赖 Office / 第三方插件 | 依赖预览宿主 | 仅内置基础排版 |
| Markdown 增强 | **目录大纲 + LaTeX 公式 + 原生矢量 Mermaid + AI 思考折叠** | 基础渲染 | 基础渲染 | 基础渲染 |
| HTML / 二进制 Hex | **HTML 渲染/源码双模 + 虚拟化 Hex 视图** | 仅 HTML / 需插件 | 仅基础视图 | 仅源码 / 文件卡片 |
| 中文与 GBK / IME | **GBK/ANSI 自动解码 + CJK 精确折行 + IME 组合输入** | 依赖系统组件 | 一般 | 英文优先 |
| 布局与扩展生态 | **拖拽式工具栏布局 + 主题包/插件扩展中心** | 插件生态（.NET） | 不可定制 | 仅固定经典界面 |

> **数据说明**：后台常驻内存（约 3–4 MB）、QuickLook 4.x 与 PowerToys Peek 的内存区间来自上游 qlite `v0.3.0` 在 2026-12-15 的可复现实测基准（174 个真实文件，方法、语料与原始 CSV 见 [BENCHMARKS.md](BENCHMARKS.md) 与 `bench/`）；QView v1.0.0 的 174 文件完整复测尚未运行，表中 QView 的常驻内存为 2026-12-24 在 Windows 11 本机实测的空闲托盘进程私有内存（4.41 MB，参考 qlite 的 2.6–3.5 MB）。功能行描述当前版本能力，不代表性能测试结论。

---

## 核心特性

| 模块 | 能力亮点 |
| --- | --- |
| 极致轻量与安全 | 后台常驻约 3 MB；零 WebView2 依赖；每个预览窗口独立运行在 Windows AppContainer 沙箱与内存上限 JobObject 中，只读访问授权文件，预览过程永不联网、不改写原文件。 |
| Office 双模精确预览 | DOCX / PPTX 默认极速内置直出；后台隔离 Worker 无感调用本机 Office COM 导出精确打印页 PDF 并写入本地缓存，二次打开毫秒级直出；未安装 Office 时自动保留原生渲染。 |
| 富文档与开发者引擎 | 原生 LaTeX 数学公式；纯 Rust 矢量 Mermaid 流程图/时序图/状态图/饼图；HTML 渲染与源码双模；超大文件虚拟化 Hex（支持 Hex/ASCII 搜索）；JSON 结构大纲与 Diff 着色视图。 |
| 媒体与图片增强 | GIF / WebP 动图播放；照片 EXIF 与自动方向校正；图片与 PDF 旋转、缩放平移；同目录前后文件快速切换。 |
| 中文深度适配 | 文本、CSV 与 HTML 自动识别 UTF-8 / GBK / 系统 ANSI；中文标点与 CJK 字符精确折行；`Ctrl+F` 全文搜索支持中文输入法组合输入与高亮定位；界面全中文本地化。 |
| 布局定制与扩展中心 | 可视化拖拽定制工具栏按钮（外露/溢出区）、工具栏停靠位置、目录侧栏与窗口默认尺寸；内置统一扩展中心，一键安装 `.qview-theme` 主题包与 `.qview-ext` 格式插件。 |

---

## 支持格式

QView 开箱即用支持以下原生文件类别，并可在设置中按类型独立开关：

| 类别 | 支持格式 |
| --- | --- |
| 文档与电子书 | PDF、Word（docx/doc/rtf/odt）、PowerPoint（pptx/ppt）、OpenDocument 演示文稿（odp）、电子书（epub）、Jupyter 笔记本（ipynb） |
| 表格与数据库 | 电子表格（xlsx/xlsm/xlsb/xls/ods）、csv、tsv、SQLite 数据库（sqlite/db，只读表结构与数据行） |
| 邮件与日程 | Outlook 邮件（msg/eml）、calendar 日程邀请（ics）、contact 联系人名片（vcf） |
| 图片与矢量图 | png/jpg/gif（动图）/bmp/WebP（含动图）/HEIC/AVIF/多页 TIFF/ICO、WMF/EMF、JPEG XR、SVG、Illustrator（ai）、EPS、Photoshop（psd/psb）、相机 RAW（cr2/cr3/nef/arw/dng/raf/rw2 等） |
| 音频与视频 | 音频（mp3/m4a/aac/wav/flac/wma/ogg/opus/aiff）、视频（mp4/mov/mkv/wmv/avi/webm/mpg/ts/flv 等，基于系统内置解码器） |
| 文本、代码与网页 | 纯文本、日志、Markdown（含 LaTeX 与 Mermaid）、HTML（渲染/源码双模）、JSON、XML、Diff/Patch，以及 20+ 种主流编程语言高亮 |
| 压缩包与镜像 | zip/7z/rar/tar/gz/xz/bz2、ISO 光盘镜像及各类 ZIP 容器（jar/apk/nupkg/vsix/whl/msix），树状目录浏览、内嵌文件直览与安全拷出 |
| 专业与系统文件 | 字体（ttf/otf/ttc/woff/woff2）、可执行程序与安装包元数据（exe/dll/msi，仅只读解析签名与版本，永不运行）、证书（cer/crt/pem/p7b/pfx）、torrents 种子元数据、文件夹列表，以及未知文件的 File Card / 强制纯文本 / Hex 视图 |
| 官方与社区扩展 | 通过 `.qview-ext` 扩展任意格式（官方商店首发：XMind `.xmind` 导图大纲、`.gguf` 大模型头部检视器） |

---

## 快速开始

### 下载 Release 便携包（推荐）

1. 前往 [Releases](https://github.com/waw666waw666/QView/releases/latest) 下载 `QView-<version>-win-x64.zip`。
2. 解压到任意目录（例如 `C:\Tools\QView`），保持 `pdfium.dll` 与 `qview.exe` 位于同一目录。
3. 双击运行 `qview.exe`（程序最小化常驻系统托盘）；右键托盘图标可开启 **开机自启** 或打开 **设置**。
4. （可选）注册到资源管理器右键「打开方式」：
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\build.ps1 -Mode register-open-with -DeployDir "C:\Tools\QView"
   ```

> **便携模式**：在 `qview.exe` 同目录新建一个空的 `settings.toml`，所有设置与扩展将自动保存在当前目录。

---

## 常用快捷键

| 快捷键 | 功能 |
| --- | --- |
| `Space` | 打开或关闭当前选中文件的预览（可在设置中修改） |
| `Esc` | 关闭预览窗口（包括已置顶窗口） |
| `方向键` / 单击文件 | 在资源管理器中切换文件，预览窗口实时跟随 |
| `P` | 置顶 / 取消置顶当前预览窗口 |
| `F` | 切换填充宽度（Fill）与完整适应（Fit） |
| `Ctrl` + `滚轮` | 缩放页面或图片；缩放后支持鼠标拖拽平移 |
| `Ctrl` + `F` | 文档内搜索（支持中文 IME 与结果高亮跳转） |
| `Ctrl` + `A` / `Ctrl` + `C` | 选定并复制正文文本 |
| `Enter` | 播放或暂停音视频 |
| `F5` | 重新加载当前文件 |

---

## 从源码构建

环境要求：64 位 Windows、Rust 工具链（Stable）、Windows 10/11 SDK（含 `rc.exe`）。

```powershell
# 类型检查
.\build.ps1 -Mode check

# 运行单元测试与集成测试
.\build.ps1 -Mode test

# 编译 Release 版本（产出 target\release\qview.exe）
.\build.ps1 -Mode release

# 编译并部署（默认 dist\QView，可用 -DeployDir 指定）
.\build.ps1 -Mode deploy
```

关于 `pdfium.dll`：`build.ps1 -Mode deploy` 会自动从环境变量 `QVIEW_PDFIUM_DLL`、`third_party\pdfium\pdfium.dll`、`dist\pdfium.dll` 或目标部署目录查找并复制，也可通过 `-PdfiumPath` 显式传入。

---

## 统一扩展中心

- **官方主题（4 套）**：`catppuccin-latte`、`ink-jade`、`nord-frost`、`tokyo-night`。
- **官方格式插件（2 款）**：`xmind-outline`（`.xmind` 转大纲与 Mermaid）、`gguf-inspector`（`.gguf` 头部检视）。
- **安装方式**：在「设置 → 扩展中心」一键安装（自动校验 SHA-256），或选中本地 `.qview-theme` / `.qview-ext` 按空格预览并点击安装。

完整规范见 [扩展开发指南](docs/extensions.md)。

---

## 项目结构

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
├── bench/                     # 基准语料清单、脚本与结果
├── dist/                      # 构建/部署脚本
├── docs/                      # 构建、扩展、设置、安全与隐私文档
├── examples/
├── extensions/                # 主题、插件与官方商店
│   ├── dist/
│   ├── plugins/
│   ├── themes/
│   └── registry.json
├── packaging/
├── src/
│   ├── documents/             # 文件解析与渲染引擎
│   ├── helper/                # 后台 Helper / 解码代理
│   ├── update/                # 更新相关
│   ├── win/                   # Win32 窗口与系统集成
│   ├── main.rs
│   ├── lib.rs
│   └── ...
├── tests/
├── third_party/pdfium/        # pdfium 版本、校验和与许可文本
├── tools/
├── Cargo.toml / Cargo.lock
├── build.rs / build.ps1
├── README.md / README_EN.md
├── LICENSE / PRIVACY.md
├── THIRD-PARTY-NOTICES.txt
└── BENCHMARKS.md
```

---

## 更多文档

- [从源码构建指南](docs/building.md)
- [扩展开发与分发指南](docs/extensions.md)
- [设置说明](docs/settings.md)
- [安全与隐私架构](docs/security-and-privacy.md)
- [第三方文件管理器支持](docs/file-managers.md)
- [多用户共享主机部署](docs/shared-host.md)
- [隐私声明](PRIVACY.md) · [性能基准数据](BENCHMARKS.md)

---

## 开源协议与第三方声明

本项目采用 **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** 开源，完整条款见 [LICENSE](LICENSE)。上游版权归 `DavidMoffatt-web/qlite` 及其贡献者所有；第三方 Rust Crate 与 `pdfium.dll` 依赖许可清单见 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)。

欢迎提交 Issue 和 Pull Request；大型改动建议先开 Issue 讨论。
