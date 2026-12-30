//! QView must never delete the user's files. The only deletes in production code are of the
//! copies a mail preview writes to its own new temp folder (`documents/mail/stack.rs`), the
//! copy of a file opened from an archive listing (`documents/listing.rs`, likewise), the two
//! `.old` files an update leaves beside qview.exe (`update_cleanup.rs`, which deletes those
//! names and no others), the `.new-<pid>` temp copies a failed update made itself with
//! `create_new` (`update.rs`), and QView's scoped extension/cache managers under
//! `%APPDATA%\QView` / `%LOCALAPPDATA%\QView`. This guards against a recursive delete, or an
//! unreviewed delete anywhere else, creeping in.
//!
//! Nor may QView replace a file that isn't its own: `rename` replaces an existing target and
//! `fs::write` / `File::create` truncate one. The final test lists the only production source
//! files that use them, and why each is safe.

use std::path::Path;

fn raw_string_start(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
        return None;
    }
    let mut p = if bytes[pos] == b'r' {
        pos + 1
    } else if matches!(bytes[pos], b'b' | b'c') && bytes.get(pos + 1) == Some(&b'r') {
        pos + 2
    } else {
        return None;
    };
    let mut hashes = 0usize;
    while bytes.get(p) == Some(&b'#') {
        hashes += 1;
        p += 1;
    }
    (bytes.get(p) == Some(&b'"')).then_some((p + 1, hashes))
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    loop {
        while pos < len && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'/' {
            pos += 2;
            while pos < len && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            pos += 2;
            let mut depth = 1usize;
            while pos < len && depth > 0 {
                if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if pos + 1 < len && bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            continue;
        }
        break;
    }
    pos
}

/// Strips inline `#[cfg(test)]` items (typically `#[cfg(test)] mod tests { ... }` or
/// `#[cfg(test)] #[path = "..."] mod ...;`) from Rust source so production file-safety checks
/// scan only shipped code without false positives from unit-test temp fixtures.
fn strip_cfg_test(text: &str) -> String {
    let norm = text.replace("\r\n", "\n");
    let bytes = norm.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut pos = 0usize;

    while pos < len {
        let line_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(len, |off| pos + off + 1);
        let line = &norm[pos..line_end];
        let trimmed = line.trim();

        if trimmed == "#[cfg(test)]" {
            pos = line_end;
            // Skip any following comments, blank lines, and stacked attributes like `#[path = ...]`.
            loop {
                pos = skip_ws_and_comments(bytes, pos);
                if pos + 1 < len && bytes[pos] == b'#' && bytes[pos + 1] == b'[' {
                    pos += 2;
                    let mut bracket = 1usize;
                    while pos < len && bracket > 0 {
                        if bytes[pos] == b'"' {
                            pos += 1;
                            while pos < len {
                                if bytes[pos] == b'\\' {
                                    pos = (pos + 2).min(len);
                                } else if bytes[pos] == b'"' {
                                    pos += 1;
                                    break;
                                } else {
                                    pos += 1;
                                }
                            }
                        } else if bytes[pos] == b'[' {
                            bracket += 1;
                            pos += 1;
                        } else if bytes[pos] == b']' {
                            bracket -= 1;
                            pos += 1;
                        } else {
                            pos += 1;
                        }
                    }
                    continue;
                }
                break;
            }
            // Skip the guarded item (`{ ... }` block or `;`-terminated statement).
            let mut depth = 0usize;
            let mut seen_brace = false;
            while pos < len {
                if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'/' {
                    pos += 2;
                    while pos < len && bytes[pos] != b'\n' {
                        pos += 1;
                    }
                } else if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    pos += 2;
                    let mut cdepth = 1usize;
                    while pos < len && cdepth > 0 {
                        if pos + 1 < len && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                            cdepth += 1;
                            pos += 2;
                        } else if pos + 1 < len && bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                            cdepth -= 1;
                            pos += 2;
                        } else {
                            pos += 1;
                        }
                    }
                } else if let Some((mut p, hashes)) = raw_string_start(bytes, pos) {
                    while p < len {
                        if bytes[p] == b'"' {
                            let mut h = 0usize;
                            while h < hashes && bytes.get(p + 1 + h) == Some(&b'#') {
                                h += 1;
                            }
                            if h == hashes {
                                p += 1 + hashes;
                                break;
                            }
                        }
                        p += 1;
                    }
                    pos = p;
                } else if bytes[pos] == b'"' {
                    pos += 1;
                    while pos < len {
                        if bytes[pos] == b'\\' {
                            pos = (pos + 2).min(len);
                        } else if bytes[pos] == b'"' {
                            pos += 1;
                            break;
                        } else {
                            pos += 1;
                        }
                    }
                } else if bytes[pos] == b'\'' {
                    if bytes.get(pos + 1) == Some(&b'\\') {
                        pos = (pos + 2).min(len);
                        while pos < len && bytes[pos] != b'\'' && bytes[pos] != b'\n' {
                            pos += 1;
                        }
                        if bytes.get(pos) == Some(&b'\'') {
                            pos += 1;
                        }
                    } else if pos + 2 < len && bytes[pos + 2] == b'\'' {
                        pos += 3;
                    } else {
                        pos += 1;
                    }
                } else if bytes[pos] == b'{' {
                    depth += 1;
                    seen_brace = true;
                    pos += 1;
                } else if bytes[pos] == b'}' {
                    pos += 1;
                    depth = depth.saturating_sub(1);
                    if seen_brace && depth == 0 {
                        break;
                    }
                } else if bytes[pos] == b';' && !seen_brace {
                    pos += 1;
                    break;
                } else {
                    pos += 1;
                }
            }
            continue;
        }

        out.push_str(line);
        pos = line_end;
    }

    out
}

fn read_prod(rel: &str) -> String {
    let raw = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).unwrap();
    strip_cfg_test(&raw)
}

fn sources(dir: &Path, out: &mut Vec<(String, String)>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let rel = p.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().to_string_lossy().replace('\\', "/");
            let raw = std::fs::read_to_string(&p).unwrap();
            out.push((rel, strip_cfg_test(&raw)));
        }
    }
}

#[test]
fn the_app_deletes_nothing_but_its_own_copies_and_stale_update_files() {
    let mut files = Vec::new();
    sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    assert!(!files.is_empty());
    let deletes = ["remove_dir_all", "remove_file", "remove_dir(", "DeleteFile", "RemoveDirectory", "SHFileOperation", "IFileOperation", "MoveFileEx"];
    for (path, text) in &files {
        for d in deletes {
            if !text.contains(d) {
                continue;
            }
            let allowed = (path == "src/documents/mail/stack.rs" && matches!(d, "remove_file" | "remove_dir("))
                // The copy of a file opened from an archive, in its own new temp folder; see
                // the test below.
                || (path == "src/documents/listing.rs" && matches!(d, "remove_file" | "remove_dir("))
                // Only `remove_file`, and only in the one function that deletes `STALE`.
                || (path == "src/update_cleanup.rs" && d == "remove_file")
                // Only `remove_file`, and only of the temp copies the same install created.
                || (path == "src/update.rs" && d == "remove_file")
                // Scoped strictly to `%APPDATA%\QView\extensions`: cleans unique `.staging-*` /
                // `.backup-*` dirs, `state.<pid>.<nanos>.tmp`/`.bak`, and validated `is_valid_ext_id`
                // subdirectories on explicit user uninstall.
                || (path == "src/extensions.rs" && matches!(d, "remove_file" | "remove_dir_all"))
                // Scoped strictly to:
                // (1) `%LOCALAPPDATA%\QView\plugin_cache`: cleans temporary plugin output files
                //     via RAII drop guard, delete-pending unlink, and stale cache sweep;
                // (2) `save_bytes_atomically`: removes failed `.qview-save-<pid>-<seq>.tmp`
                //     sibling files created with `create_new(true)` and falls back to
                //     `MoveFileExW` only after `ReplaceFileW` fails on a verified regular file.
                || (path == "src/win/decoder_broker.rs" && matches!(d, "remove_file" | "MoveFileEx"))
                // Scoped strictly to `%LOCALAPPDATA%\QView\clipboard_preview`: cleans prior
                // clipboard preview staging files and failed `create_new` writes inside QView's folder.
                || (path == "src/win/helper.rs" && d == "remove_file")
                // Scoped strictly to `%LOCALAPPDATA%\QView\word_pdf_cache`: cleans `_tmp/` input
                // copies, failed `.tmp.pdf` outputs, and LRU-evicted cached PDFs.
                || (path == "src/win/word_worker.rs" && d == "remove_file")
                // Scoped strictly to `%LOCALAPPDATA%\QView\word_pdf_cache`: explicit user-triggered
                // "Clear cache" button deleting only `.pdf` files inside QView's cache directory.
                || (path == "src/win/settings_window.rs" && d == "remove_file");
            assert!(allowed, "{path} uses {d}: QView must not delete files");
        }
    }
}

#[test]
fn the_update_cleanup_has_one_delete_and_it_is_of_a_name_from_stale() {
    let text = read_prod("src/update_cleanup.rs");
    assert_eq!(text.matches("remove_file(").count(), 1, "one call site");
    assert!(text.contains("for name in STALE {\n        match std::fs::remove_file(dir.join(name))"), "it deletes dir.join(name) for a name in STALE");
}

#[test]
fn an_install_deletes_only_the_temp_copies_it_created() {
    let text = read_prod("src/update.rs");
    assert_eq!(text.matches("remove_file(").count(), 1, "one call site");
    assert!(text.contains("impl Drop for Made {\n    fn drop(&mut self) {\n        for path in &self.0 {\n            let _ = std::fs::remove_file(path);"), "it deletes only what Made holds");
    assert_eq!(text.matches("made.0.push(").count(), 1, "one place adds to Made");
    assert!(
        text.contains(".create_new(true).open(&path)?;\n            made.0.push(path.clone());"),
        "a path joins Made only once create_new has made that file"
    );
}

#[test]
fn an_archive_listing_deletes_only_the_copies_it_made() {
    let text = read_prod("src/documents/listing.rs");
    // Every file is made with create_new in a folder made with create_dir, under a folder made
    // with create_dir: none of them can be something that was there before.
    assert_eq!(text.matches(".create_new(true).open(&file)").count(), 1, "a file opened from the listing");
    assert_eq!(text.matches(".create_new(true).open(&p)").count(), 1, "a file unpacked for Copy to");
    assert_eq!(text.matches("remove_file(").count(), 3, "the copy on Back, a copy that failed partway, and Made::clean");
    assert!(text.contains("if std::fs::remove_file(&inside.file).is_ok() {"), "Back deletes the file it opened");
    assert!(text.contains("Ok(()) => Ok(file),\n                Err(e) => {\n                    let _ = std::fs::remove_file(&file);"), "a failed copy deletes only itself");
    // Copy to deletes only what it recorded in Made: the files it made with create_new and
    // the folders it made with create_dir.
    assert!(text.contains("fn clean(&mut self) {\n        for f in self.files.drain(..) {\n            let _ = std::fs::remove_file(f);"));
    assert_eq!(text.matches(".files.push(").count(), 1, "one place records a made file");
    assert!(text.contains("File::options().write(true).create_new(true).open(&p).ok().map(|f| (p, f))"), "and it made it with create_new");
    assert_eq!(text.matches(".dirs.push(").count(), 1, "one place records a made folder");
    assert!(text.contains("Ok(()) => job.made.lock().unwrap_or_else(|p| p.into_inner()).dirs.push(dir.clone()),"), "right after create_dir made it");
    // Folders are removed only when empty (remove_dir, never remove_dir_all).
    assert_eq!(text.matches("remove_dir(").count(), 5, "the copy's folder twice, the preview's folder twice, Made's folders once");
}

/// The files that may rename over, or write into, a path that might already exist, and what
/// keeps each from touching a file that isn't QView's.
const REPLACERS: [(&str, &str); 8] = [
    // Renames only between names of QView's own files, and overwrites a target only after
    // checking it is QView's: an `.old` or `.swap` that starts with `MZ`, a LICENSE.txt or
    // THIRD-PARTY-NOTICES.txt that is QView's/qlite's, and `<name>.new-<pid>` made with `create_new`.
    ("src/update.rs", "rename"),
    // Writes the user's settings file, and its `settings.toml.new`, in `%APPDATA%\QView`.
    ("src/settings.rs", "rename+write"),
    // Sets QView's own `qlite-debug.log` aside as `qlite-debug.old.log` past 10 MB under `%LOCALAPPDATA%\QView`.
    ("src/win/debug.rs", "rename"),
    // `open_checked`'s Replace cuts a file short only once the open file has passed the checks
    // (not a link, not a hard link); used for `qlite-error.log` in QView's own log folder.
    ("src/win/trust.rs", "write"),
    // Renames `settings.toml.new` over the administrator's `settings.toml` in
    // `%ProgramData%\QView` (or legacy `qlite`), both opened through `open_checked`
    // (administrator-owned, no link) first: only the administrator's own file is replaced.
    ("src/win/admin_window.rs", "rename"),
    // Installs verified `.qview-ext`/`.qview-theme` packages into unique `.staging-*` directories
    // and atomically swaps extension folders and `state.toml` strictly under `%APPDATA%\QView\extensions`.
    ("src/extensions.rs", "rename+write"),
    // Copies Office primary data streams (stripping MotW ADS) to `%LOCALAPPDATA%\QView\word_pdf_cache\_tmp`
    // and atomically renames converted `.tmp.pdf` -> `.pdf` inside `%LOCALAPPDATA%\QView\word_pdf_cache`.
    ("src/win/word_worker.rs", "rename+write"),
    // Exports a `.qview-theme` TOML file exclusively to the destination path explicitly chosen by
    // the user in the native Save File dialog (`pick_export_theme_file`).
    ("src/win/settings_window.rs", "write"),
];

#[test]
fn the_app_replaces_only_files_it_owns() {
    let mut files = Vec::new();
    sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    for (path, text) in &files {
        let uses = |what: &str| match what {
            "rename" => text.contains("rename("),
            _ => text.contains("fs::write(") || text.contains("File::create(") || text.contains("set_len(0)"),
        };
        let allowed = REPLACERS.iter().find(|(p, _)| p == path).map_or("", |(_, kinds)| *kinds);
        assert!(!uses("rename") || allowed.contains("rename"), "{path} renames over a path: add it to REPLACERS only if it can't replace a file that isn't QView's");
        assert!(!uses("write") || allowed.contains("write"), "{path} writes with fs::write or File::create (which truncate): use create_new, or add it to REPLACERS with why it is safe");
    }
    // The list is kept honest: every entry is a file that does what it says.
    for (path, kinds) in REPLACERS {
        let text = &files.iter().find(|(p, _)| p == path).unwrap_or_else(|| panic!("{path} is gone")).1;
        assert!(!kinds.contains("rename") || text.contains("rename("), "{path} no longer renames");
        assert!(!kinds.contains("write") || text.contains("fs::write(") || text.contains("File::create(") || text.contains("set_len(0)"), "{path} no longer writes");
    }
}

#[test]
fn decoder_broker_atomic_save_is_scoped_and_verified() {
    let text = read_prod("src/win/decoder_broker.rs");
    assert_eq!(text.matches("ReplaceFileW(").count(), 1, "single ReplaceFileW site inside save_bytes_atomically");
    assert_eq!(text.matches("MoveFileExW(").count(), 1, "single MoveFileExW fallback inside save_bytes_atomically");
    assert!(text.contains(".qview-save-{pid}-{seq}.tmp"), "atomic save uses unique sibling temp name");
    assert!(text.contains(".create_new(true).open(&cand)"), "atomic save temp file uses create_new");
    assert!(text.contains("is_allowed_edit_ext(&target_real)"), "atomic save verifies canonical extension allowlist");
    assert!(text.contains("FILE_FLAG_OPEN_REPARSE_POINT"), "atomic save refuses reparse points");
    assert!(text.contains("nNumberOfLinks != 1"), "atomic save refuses hard-linked targets");
    assert!(text.contains("MOVEFILE_WRITE_THROUGH"), "non-NTFS fallback enforces write-through");
    assert!(text.contains("VirtualQuery("), "shared-memory save verifies mapping geometry before reading");
    assert!(text.contains("read_volatile("), "shared-memory save avoids slice UB via read_volatile");
}

#[test]
fn helper_clipboard_staging_deletes_only_inside_clipboard_preview_dir() {
    let text = read_prod("src/win/helper.rs");
    assert_eq!(
        text.matches("remove_file(").count(),
        2,
        "only the clipboard_preview dir sweep and failed create_new cleanup"
    );
    assert!(text.contains("d.join(\"clipboard_preview\")"), "deletes are scoped to clipboard_preview");
    assert!(text.contains(".create_new(true)"), "clipboard staging files use create_new");
    assert!(text.contains("FILE_ATTRIBUTE_REPARSE_POINT"), "clipboard staging rejects reparse points");
}
