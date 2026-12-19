//! Embeds assets/qlite.ico in Windows builds (the exe's icon, also used for the tray and the
//! Preview window) and a version resource (product name and version, shown in the file's
//! Properties). Nothing to do for other targets, so `cargo test` on Linux is unaffected.

use std::{env, fs, path::PathBuf, process::Command};

/// assets/qlite.rc plus a VERSIONINFO block built from the crate's version. The result is
/// written to OUT_DIR, so the icon is still found through the `assets` include dir.
fn resource_script() -> String {
    let base = fs::read_to_string("assets/qlite.rc").expect("read assets/qlite.rc");
    let ver = env::var("CARGO_PKG_VERSION").unwrap();
    let mut nums: Vec<u16> = ver
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        // 0.2.1 is 0.2.1.0; a pre-release 0.2.1-test.7 is 0.2.1.7.
        .take(4)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    nums.resize(4, 0);
    let commas = nums.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
    format!(
        r#"#pragma code_page(65001)
{base}
1 VERSIONINFO
FILEVERSION {commas}
PRODUCTVERSION {commas}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "QView (based on qlite)"
      VALUE "FileDescription", "QView 极速空格预览器"
      VALUE "FileVersion", "{ver}"
      VALUE "InternalName", "qview"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "qview.exe"
      VALUE "ProductName", "QView"
      VALUE "ProductVersion", "{ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}

/// Finds `rc.exe` on PATH or under the standard Windows 10/11 SDK directory.
fn find_rc() -> PathBuf {
    let sdk_root = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(&sdk_root) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("10.")))
            .collect();
        versions.sort();
        for dir in versions.into_iter().rev() {
            let candidate = dir.join("x64").join("rc.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("rc")
}

fn main() {
    println!("cargo:rerun-if-changed=assets/qlite.rc");
    println!("cargo:rerun-if-changed=assets/qlite.ico");
    println!("cargo:rerun-if-changed=assets/settings.manifest");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc = out.join("qlite.rc");
    fs::write(&rc, resource_script()).expect("write qlite.rc");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let (res, status) = if msvc {
        let res = out.join("qlite.res");
        let rc_bin = Command::new("rc").arg("/?").output().map(|_| PathBuf::from("rc")).unwrap_or_else(|_| find_rc());
        let status = Command::new(rc_bin)
            .args(["/nologo", "/c65001", "/i", "assets", "/fo"])
            .arg(&res)
            .arg(&rc)
            .status();
        (res, status)
    } else {
        // --include-dir: the .rc names qlite.ico relative to its own folder.
        let res = out.join("qlite_res.o");
        let windres = if cfg!(windows) {
            "windres".to_string()
        } else {
            "x86_64-w64-mingw32-windres".to_string()
        };
        let windres = env::var("WINDRES").unwrap_or(windres);
        let status = Command::new(windres)
            .args([
                "-c",
                "65001",
                "--include-dir",
                "assets",
                "-O",
                "coff",
                "-i",
            ])
            .arg(&rc)
            .arg("-o")
            .arg(&res)
            .status();
        (res, status)
    };
    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", res.display()),
        other => panic!("compiling assets/qlite.rc failed ({other:?}); install mingw-w64 (windres) or the Windows SDK (rc)"),
    }
}
