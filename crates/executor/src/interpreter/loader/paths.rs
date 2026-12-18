//! Filesystem path and module-identity helpers for module loading.

use std::path::{Path, PathBuf};

pub(in crate::interpreter) fn canonical_identity(p: &Path) -> String {
    let text = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

pub(in crate::interpreter) fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let text = p.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p.to_path_buf(),
    }
}

pub(in crate::interpreter) fn absolutize_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(p)
    }
}

pub(in crate::interpreter) fn find_project_root_from(start_dir: &Path) -> PathBuf {
    let mut dir = Some(start_dir);
    while let Some(d) = dir {
        if d.join("levitas.toml").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    start_dir.to_path_buf()
}

pub(in crate::interpreter) fn mapped_module_path(root: &Path, segments: &[&str]) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in &segments[..segments.len().saturating_sub(1)] {
        out.push(seg);
    }
    if let Some(last) = segments.last() {
        out.push(format!("{}.lv", last));
    }
    out
}
