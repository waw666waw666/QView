//! Settings-process-only Win32 helpers for the QView Extensions Center:
//! - Background HTTPS catalog fetching (GitHub Raw -> jsDelivr CDN fallback)
//! - Background SHA-256 verified extension download & atomic installation
//! - Dynamically loaded `comdlg32.dll` native Open/Save file pickers (zero extra Cargo features)
//! - Explorer folder reveal for `%APPDATA%\QView\extensions`
//!
//! Runs strictly in the Settings window process; the Helper and AppContainer Viewers never load
//! `winhttp.dll` or `comdlg32.dll`.

use std::{
    ffi::{c_void, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::OnceLock,
};

use qlite::extensions::{self, InstalledExt, PackageInspection, StoreItem, DEFAULT_REGISTRY_URLS, MAX_EXT_ZIP_BYTES};
use windows::{
    core::{s, w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL},
        },
    },
};

/// Maximum accepted size for the static online `registry.json` catalog (1 MiB).
const MAX_REGISTRY_BYTES: usize = 1024 * 1024;

/// Posts a boxed `value` to `hwnd` as `msg`; the window takes ownership via `Box::from_raw`.
fn post<T>(hwnd: isize, msg: u32, value: T) {
    let raw = Box::into_raw(Box::new(value));
    unsafe {
        if PostMessageW(HWND(hwnd as *mut _), msg, WPARAM(0), LPARAM(raw as isize)).is_err() {
            drop(Box::from_raw(raw));
        }
    }
}

/// Lazily fetches the official QView online extension catalog on a background thread.
/// Tries every URL in [`DEFAULT_REGISTRY_URLS`] sequentially (GitHub Raw -> jsDelivr CDN
/// mirror fallback) and posts `Box<Result<Vec<StoreItem>, String>>` to `hwnd` as `msg`.
pub fn spawn_fetch_catalog(hwnd: HWND, msg: u32) {
    let hwnd_raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let mut last_err = "未能连接在线扩展商店".to_string();
        for &url in DEFAULT_REGISTRY_URLS {
            match super::update::fetch_https(url, MAX_REGISTRY_BYTES) {
                Ok(bytes) => match std::str::from_utf8(&bytes) {
                    Ok(text) => match extensions::parse_registry_json(text) {
                        Ok(items) => {
                            post(hwnd_raw, msg, Ok::<Vec<StoreItem>, String>(items));
                            return;
                        }
                        Err(e) => last_err = format!("商店清单解析失败：{e}"),
                    },
                    Err(_) => last_err = "商店清单非合法 UTF-8 编码".to_string(),
                },
                Err(e) => last_err = e,
            }
        }
        post(hwnd_raw, msg, Err::<Vec<StoreItem>, String>(last_err));
    });
}

/// Downloads a store item on a background thread (primary URL -> optional CDN mirror),
/// verifies its SHA-256 digest and installs it atomically into `%APPDATA%\QView\extensions`,
/// posting `Box<(String, Result<InstalledExt, String>)>` to `hwnd` as `msg`.
pub fn spawn_install_store_item(hwnd: HWND, msg: u32, item: StoreItem) {
    let hwnd_raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let id = item.id.clone();
        let res = download_and_install(&item);
        post(hwnd_raw, msg, (id, res));
    });
}

fn download_and_install(item: &StoreItem) -> Result<InstalledExt, String> {
    let ext_root = extensions::extensions_dir().ok_or_else(|| "无法定位 QView 扩展目录".to_string())?;
    let bytes = match super::update::fetch_https(&item.download_url, MAX_EXT_ZIP_BYTES) {
        Ok(b) => b,
        Err(primary_err) => {
            let mirror = item.mirror_url.trim();
            if !mirror.is_empty() {
                super::update::fetch_https(mirror, MAX_EXT_ZIP_BYTES)
                    .map_err(|mirror_err| format!("主源与镜像源均下载失败：{primary_err} / {mirror_err}"))?
            } else {
                return Err(primary_err);
            }
        }
    };
    let filename = filename_from_url(&item.download_url, &item.id);
    verify_store_payload_matches_item(item, &bytes, &filename)?;
    extensions::install_from_bytes(&ext_root, &bytes, &filename, Some(&item.sha256))
}

/// Normalizes file extensions into sorted, deduplicated lowercase names without leading dots.
fn normalized_sorted_exts(exts: &[String]) -> Vec<String> {
    let mut out: Vec<String> = exts
        .iter()
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Inspects a downloaded store payload before installation and enforces strict agreement with
/// the catalog metadata shown to the user (blocks catalog-to-payload id/kind/extension spoofing).
fn verify_store_payload_matches_item(item: &StoreItem, bytes: &[u8], filename: &str) -> Result<(), String> {
    let info = extensions::inspect_bytes(bytes, filename)?;
    verify_inspection_matches_item(item, &info)
}

fn verify_inspection_matches_item(item: &StoreItem, info: &PackageInspection) -> Result<(), String> {
    let want_sha = item.sha256.trim().to_ascii_lowercase();
    if want_sha.len() != 64 || info.sha256_hex != want_sha {
        return Err("安全校验失败：下载包的 SHA-256 摘要与商店声明不一致，已拦截安装".to_string());
    }
    if info.manifest.id != item.id {
        return Err(format!(
            "安全校验失败：商店声明的扩展 ID（{}）与下载包清单（{}）不一致，已拦截安装",
            item.id, info.manifest.id
        ));
    }
    if info.manifest.kind != item.kind {
        return Err(format!(
            "安全校验失败：商店声明的扩展类型（{}）与下载包清单（{}）不一致，已拦截安装",
            item.kind.label(),
            info.manifest.kind.label()
        ));
    }
    if !item.kind.has_plugin() {
        if info.manifest.kind.has_plugin() || info.manifest.plugin.is_some() {
            return Err("安全校验失败：非插件扩展包中检测到可执行插件定义，已拦截安装".to_string());
        }
    } else {
        let Some(ref spec) = info.manifest.plugin else {
            return Err("安全校验失败：插件扩展包缺少 [plugin] 声明，已拦截安装".to_string());
        };
        if normalized_sorted_exts(&spec.extensions) != normalized_sorted_exts(&item.extensions) {
            return Err("安全校验失败：商店声明的支持后缀与下载包清单不一致，已拦截安装".to_string());
        }
    }
    Ok(())
}

fn filename_from_url(url: &str, fallback_id: &str) -> String {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(seg) = clean.rsplit('/').next() {
        if !seg.is_empty() && seg.contains('.') {
            return seg.to_string();
        }
    }
    format!("{fallback_id}.qview-ext")
}

// ---------------------------------------------------------------------------------------------
// Native Win32 Open/Save File Dialogs via dynamic `comdlg32.dll` (zero extra Cargo features)

const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
const OFN_HIDEREADONLY: u32 = 0x0000_0004;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_EXPLORER: u32 = 0x0008_0000;

/// Binary-compatible `OPENFILENAMEW` layout from Windows SDK `commdlg.h`.
#[repr(C)]
struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: *mut c_void,
    h_instance: *mut c_void,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: *const c_void,
    lp_template_name: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

struct ComdlgApi {
    get_open_file_name: unsafe extern "system" fn(*mut OpenFileNameW) -> i32,
    get_save_file_name: unsafe extern "system" fn(*mut OpenFileNameW) -> i32,
}

fn comdlg() -> Option<&'static ComdlgApi> {
    static API: OnceLock<Option<ComdlgApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("comdlg32.dll")).ok()?;
        let open = GetProcAddress(lib, s!("GetOpenFileNameW"))?;
        let save = GetProcAddress(lib, s!("GetSaveFileNameW"))?;
        Some(ComdlgApi {
            get_open_file_name: std::mem::transmute(open),
            get_save_file_name: std::mem::transmute(save),
        })
    })
    .as_ref()
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_filter(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut out = Vec::new();
    for &(label, pattern) in pairs {
        out.extend(label.encode_utf16());
        out.push(0);
        out.extend(pattern.encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

fn path_from_buf(buf: &[u16]) -> Option<PathBuf> {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

/// Opens a native Win32 file picker filtered for QView extension and theme packages.
pub fn pick_extension_file(owner: HWND) -> Option<PathBuf> {
    let api = comdlg()?;
    let filter = wide_filter(&[
        ("QView 扩展包 (*.qview-ext;*.qview-theme;*.toml)", "*.qview-ext;*.qview-theme;*.toml"),
        ("所有文件 (*.*)", "*.*"),
    ]);
    let title = wide_z("导入本地 QView 扩展包或主题文件");
    let mut file_buf = vec![0u16; 4096];
    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: owner.0,
        h_instance: null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: null(),
        lpstr_title: title.as_ptr(),
        flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_EXPLORER,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: null(),
        l_cust_data: 0,
        lpfn_hook: null(),
        lp_template_name: null(),
        pv_reserved: null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if (api.get_open_file_name)(&mut ofn) != 0 {
            path_from_buf(&file_buf)
        } else {
            None
        }
    }
}

/// Opens a native Win32 save dialog to export the active color scheme as a `.qview-theme` file.
pub fn pick_export_theme_file(owner: HWND, default_name: &str) -> Option<PathBuf> {
    let api = comdlg()?;
    let filter = wide_filter(&[("QView 主题包 (*.qview-theme)", "*.qview-theme")]);
    let title = wide_z("导出当前配色为主题包");
    let def_ext = wide_z("qview-theme");
    let mut file_buf = vec![0u16; 4096];

    let mut clean_name: String = default_name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => '-',
            _ => c,
        })
        .collect();
    if clean_name.trim().is_empty() {
        clean_name = "custom-theme.qview-theme".to_string();
    } else if !clean_name.to_ascii_lowercase().ends_with(".qview-theme") {
        clean_name.push_str(".qview-theme");
    }
    for (dst, src) in file_buf.iter_mut().take(240).zip(clean_name.encode_utf16()) {
        *dst = src;
    }

    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: owner.0,
        h_instance: null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: null(),
        lpstr_title: title.as_ptr(),
        flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_EXPLORER,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: def_ext.as_ptr(),
        l_cust_data: 0,
        lpfn_hook: null(),
        lp_template_name: null(),
        pv_reserved: null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if (api.get_save_file_name)(&mut ofn) != 0 {
            path_from_buf(&file_buf)
        } else {
            None
        }
    }
}

/// Opens `path` (e.g. `%APPDATA%\QView\extensions`) in Windows Explorer, creating it if absent.
pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide_path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qlite::extensions::{ExtKind, ExtManifest, PluginOutputKind, PluginSpec};

    fn dummy_item(id: &str, kind: ExtKind, exts: &[&str], sha: &str) -> StoreItem {
        StoreItem {
            id: id.to_string(),
            name: "Test Ext".to_string(),
            version: "1.0.0".to_string(),
            author: "QView".to_string(),
            description: String::new(),
            kind,
            download_url: "https://raw.githubusercontent.com/waw666waw666/QView/main/extensions/dist/test.qview-ext".to_string(),
            mirror_url: String::new(),
            sha256: sha.to_string(),
            size_bytes: 128,
            swatches: Vec::new(),
            extensions: exts.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn dummy_inspection(
        id: &str,
        kind: ExtKind,
        plugin_exts: Option<&[&str]>,
        sha: &str,
    ) -> PackageInspection {
        PackageInspection {
            manifest: ExtManifest {
                id: id.to_string(),
                name: "Test Ext".to_string(),
                version: "1.0.0".to_string(),
                author: "QView".to_string(),
                description: String::new(),
                kind,
                homepage: String::new(),
                theme: None,
                plugin: plugin_exts.map(|exts| PluginSpec {
                    extensions: exts.iter().map(|s| (*s).to_string()).collect(),
                    entry: "run.ps1".to_string(),
                    args: vec!["{input}".to_string(), "{output}".to_string()],
                    output: PluginOutputKind::Markdown,
                    timeout_secs: 10,
                }),
            },
            sha256_hex: sha.to_string(),
            entry_sha256_hex: plugin_exts.map(|_| sha.to_string()),
            size_bytes: 128,
            is_zip: plugin_exts.is_some(),
            file_count: 1,
        }
    }

    #[test]
    fn store_payload_verification_enforces_id_kind_plugin_and_extensions() {
        let sha = "a".repeat(64);

        // Matching pure theme passes.
        let theme_item = dummy_item("nord-frost", ExtKind::Theme, &[], &sha);
        let theme_info = dummy_inspection("nord-frost", ExtKind::Theme, None, &sha);
        assert!(verify_inspection_matches_item(&theme_item, &theme_info).is_ok());

        // Catalog ID mismatch is rejected.
        let bad_id = dummy_inspection("other-id", ExtKind::Theme, None, &sha);
        assert!(verify_inspection_matches_item(&theme_item, &bad_id).is_err());

        // Theme item concealing a plugin payload (kind mismatch OR stray plugin spec) is rejected.
        let disguised_plugin = dummy_inspection("nord-frost", ExtKind::Plugin, Some(&["xmind"]), &sha);
        assert!(verify_inspection_matches_item(&theme_item, &disguised_plugin).is_err());
        let stray_plugin = dummy_inspection("nord-frost", ExtKind::Theme, Some(&["xmind"]), &sha);
        assert!(verify_inspection_matches_item(&theme_item, &stray_plugin).is_err());

        // Plugin item accepts sorted/case-normalized equal extension sets and rejects mismatches.
        let plugin_item = dummy_item("multi-tool", ExtKind::Plugin, &["XMIND", ".gguf"], &sha);
        let ok_plugin = dummy_inspection("multi-tool", ExtKind::Plugin, Some(&["gguf", "xmind"]), &sha);
        assert!(verify_inspection_matches_item(&plugin_item, &ok_plugin).is_ok());

        let extra_ext = dummy_inspection("multi-tool", ExtKind::Plugin, Some(&["gguf", "xmind", "pdf"]), &sha);
        assert!(verify_inspection_matches_item(&plugin_item, &extra_ext).is_err());

        let missing_spec = dummy_inspection("multi-tool", ExtKind::Plugin, None, &sha);
        assert!(verify_inspection_matches_item(&plugin_item, &missing_spec).is_err());
    }
}
