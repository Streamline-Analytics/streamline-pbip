use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
pub const MAX_TEXT_FILE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LineEnding {
    Crlf,
    Lf,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FileMeta {
    pub has_bom: bool,
    pub line_ending: LineEnding,
}

impl Default for FileMeta {
    fn default() -> Self {
        Self {
            has_bom: false,
            line_ending: LineEnding::Crlf,
        }
    }
}

/// Join a slash-separated relative path safely on all platforms (including Windows `\\?\` verbatim paths),
/// rejecting absolute paths or `..` traversal components.
pub fn join_relative_components(base: &Path, rel: &str) -> Result<PathBuf> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        bail!("Empty relative path");
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
    {
        bail!("Absolute path rejected: {rel:?}");
    }
    let mut out = base.to_path_buf();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            out.pop();
        } else {
            out.push(seg);
        }
    }
    Ok(out)
}

/// Read a UTF-8 file strictly confined inside `root`, rejecting symlinks, `..` traversal,
/// and files exceeding `max_bytes`.
pub fn read_text_confined(root: &Path, path: &Path, max_bytes: usize) -> Result<(String, FileMeta)> {
    let safe = confine_existing_file(root, path)?;
    read_text_with_limit(&safe, max_bytes)
}

/// Read a UTF-8 file with a byte cap (for root discovery before `root` is established),
/// rejecting symlinks.
pub fn read_text_with_meta(path: &Path) -> Result<(String, FileMeta)> {
    if path
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("Refusing to read symlink: {}", path.display());
    }
    read_text_with_limit(path, MAX_TEXT_FILE_BYTES)
}

fn read_text_with_limit(path: &Path, max_bytes: usize) -> Result<(String, FileMeta)> {
    let meta_fs = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to stat {}", path.display()))?;
    if meta_fs.file_type().is_symlink() {
        bail!("Refusing to read symlink: {}", path.display());
    }
    if meta_fs.len() > max_bytes as u64 {
        bail!(
            "File {} ({} bytes) exceeds maximum allowed size of {} bytes",
            path.display(),
            meta_fs.len(),
            max_bytes
        );
    }
    let f = fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut raw = Vec::with_capacity((meta_fs.len() as usize).min(max_bytes));
    f.take((max_bytes as u64) + 1).read_to_end(&mut raw)?;
    if raw.len() > max_bytes {
        bail!("File {} exceeded size cap of {} bytes", path.display(), max_bytes);
    }

    let (has_bom, slice) = if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (true, &raw[3..])
    } else {
        (false, raw.as_slice())
    };
    let text = String::from_utf8(slice.to_vec())
        .with_context(|| format!("File is not valid UTF-8: {}", path.display()))?;
    let crlf_count = text.matches("\r\n").count();
    let total_lf = text.matches('\n').count();
    let line_ending = if total_lf == 0 {
        LineEnding::None
    } else if crlf_count > 0 && crlf_count * 2 >= total_lf {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };
    Ok((text, FileMeta { has_bom, line_ending }))
}

/// Normalize line endings in `content` to `meta.line_ending` and prepend UTF-8 BOM if requested.
pub fn encode_with_meta(content: &str, meta: FileMeta) -> Vec<u8> {
    let lf = content.replace("\r\n", "\n");
    let formatted = match meta.line_ending {
        LineEnding::Crlf => lf.replace('\n', "\r\n"),
        LineEnding::Lf | LineEnding::None => lf,
    };
    let mut bytes = Vec::with_capacity(formatted.len() + if meta.has_bom { 3 } else { 0 });
    if meta.has_bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(formatted.as_bytes());
    bytes
}

/// Verify an existing file or directory is NOT a symlink and canonicalizes strictly inside `root`.
pub fn confine_existing_file(root: &Path, target: &Path) -> Result<PathBuf> {
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("Root directory does not exist: {}", root.display()))?;
    if target
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("Refusing to follow symlink: {}", target.display());
    }
    let canon = target
        .canonicalize()
        .with_context(|| format!("Path does not exist: {}", target.display()))?;
    if !canon.starts_with(&canon_root) {
        bail!(
            "Path {} escapes project root {}",
            target.display(),
            canon_root.display()
        );
    }
    Ok(canon)
}

/// Resolve and confine `target` strictly inside `root`, rejecting `..` traversal on BOTH
/// relative and absolute paths and rejecting any live or dangling symlink along the path.
pub fn confine_path(root: &Path, target: &Path) -> Result<PathBuf> {
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("Root directory does not exist: {}", root.display()))?;

    for c in target.components() {
        if matches!(c, Component::ParentDir) {
            bail!("Path traversal component '..' rejected: {}", target.display());
        }
    }

    let candidate = if target.is_absolute() {
        target.to_path_buf()
    } else {
        canon_root.join(target)
    };

    // Walk upward checking symlink_metadata on every step so dangling symlinks are caught too.
    let mut existing = candidate.as_path();
    let mut tail_parts: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match existing.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("Refusing symlink segment: {}", existing.display());
                }
                break;
            }
            Err(_) => {
                let name = existing
                    .file_name()
                    .ok_or_else(|| anyhow!("Invalid target path: {}", candidate.display()))?;
                tail_parts.push(name.to_os_string());
                existing = existing
                    .parent()
                    .ok_or_else(|| anyhow!("Target path has no existing ancestor: {}", candidate.display()))?;
            }
        }
    }

    let mut resolved = existing.canonicalize()?;
    if !resolved.starts_with(&canon_root) {
        bail!(
            "Target path {} escapes project root {}",
            candidate.display(),
            canon_root.display()
        );
    }

    for part in tail_parts.into_iter().rev() {
        if part == ".." || part == "." {
            bail!("Invalid path segment in {}", candidate.display());
        }
        resolved.push(part);
    }

    Ok(resolved)
}

/// Atomically write text to `target` (confined inside `root`), preserving line endings and BOM.
pub fn write_text_atomic(root: &Path, target: &Path, content: &str, meta: FileMeta) -> Result<PathBuf> {
    let safe_path = confine_path(root, target)?;
    let parent = safe_path
        .parent()
        .ok_or_else(|| anyhow!("Target path has no parent: {}", safe_path.display()))?;
    let file_name = safe_path
        .file_name()
        .ok_or_else(|| anyhow!("Target path has no filename: {}", safe_path.display()))?
        .to_os_string();
    fs::create_dir_all(parent)?;

    let canon_root = root.canonicalize()?;
    let canon_parent = parent.canonicalize()?;
    if !canon_parent.starts_with(&canon_root) {
        bail!("Parent directory escapes root: {}", canon_parent.display());
    }

    let final_target = canon_parent.join(&file_name);
    if final_target
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("Refusing to overwrite symlink: {}", final_target.display());
    }

    let bytes = encode_with_meta(content, meta);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(
        ".{}.streamline-tmp-{pid}-{seq}",
        file_name.to_string_lossy()
    );
    let tmp_path = canon_parent.join(tmp_name);

    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp file {}", tmp_path.display()))?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }

    // Brief retry loop for transient Windows OneDrive / Defender rename locks
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::rename(&tmp_path, &final_target) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                }
            }
        }
    }
    if let Some(e) = last_err {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("Atomic rename failed for {}", final_target.display()));
    }
    Ok(final_target)
}

/// Atomically serialize pretty JSON (2-space indented, trailing newline) preserving `meta`.
pub fn write_json_atomic<T: Serialize>(
    root: &Path,
    target: &Path,
    val: &T,
    meta: FileMeta,
) -> Result<PathBuf> {
    let mut s = serde_json::to_string_pretty(val)?;
    s.push('\n');
    write_text_atomic(root, target, &s, meta)
}

/// Strip Windows `\\?\` verbatim prefix for cleaner display in CLI/MCP output.
pub fn display_clean_path(path: &Path) -> String {
    let s = path.display().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Safely write a user-specified CLI output file (e.g. `--output report.svg` or blueprint)
/// without following symlinks on the target or any existing ancestor, and without double-joining
/// relative paths. Uses `create_new(true)` sibling temp file + atomic rename.
pub fn write_user_output_atomic(path: &Path, content: &str, meta: FileMeta) -> Result<PathBuf> {
    for c in path.components() {
        if matches!(c, Component::ParentDir) {
            bail!("Path traversal '..' rejected in output path: {}", path.display());
        }
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent = abs
        .parent()
        .ok_or_else(|| anyhow!("Output path has no parent: {}", abs.display()))?;
    let file_name = abs
        .file_name()
        .ok_or_else(|| anyhow!("Output path has no filename: {}", abs.display()))?
        .to_os_string();

    // Check every existing ancestor for symlinks BEFORE creating directories
    let mut probe = abs.as_path();
    loop {
        if let Ok(m) = probe.symlink_metadata() {
            if m.file_type().is_symlink() {
                bail!("Refusing symlink in output path: {}", probe.display());
            }
            break;
        }
        match probe.parent() {
            Some(p) if !p.as_os_str().is_empty() => probe = p,
            _ => break,
        }
    }
    fs::create_dir_all(parent)?;
    let canon_parent = parent.canonicalize()?;
    write_text_atomic(&canon_parent, &canon_parent.join(file_name), content, meta)
}

/// Safely read a user-specified CLI input file (e.g. blueprint or schema JSON) rejecting symlinks
/// and enforcing `max_bytes`.
pub fn read_user_file_safe(path: &Path, max_bytes: usize) -> Result<(String, FileMeta)> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent = abs
        .parent()
        .ok_or_else(|| anyhow!("Input path has no parent: {}", abs.display()))?;
    read_text_confined(parent, &abs, max_bytes)
}

/// Safely delete an existing directory strictly inside `root` (never `root` itself, never symlinks).
pub fn remove_dir_confined(root: &Path, target: &Path) -> Result<()> {
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("Root directory does not exist: {}", root.display()))?;
    let safe = confine_existing_file(&canon_root, target)?;
    if safe == canon_root {
        bail!("Refusing to delete root directory itself: {}", canon_root.display());
    }
    if !safe.is_dir() {
        bail!("Target is not a directory: {}", safe.display());
    }
    fs::remove_dir_all(&safe).with_context(|| format!("Failed to delete {}", safe.display()))?;
    Ok(())
}

/// Generate a 20-character lowercase hex ID matching Power BI Desktop's PBIR identifier format.
pub fn generate_pbir_id(seed: &str) -> String {
    let mut h = Sha256::new();
    h.update(seed.as_bytes());
    h.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos().to_le_bytes())
            .unwrap_or([0u8; 16]),
    );
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    h.update(seq.to_le_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(20);
    for b in &digest[..10] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_crlf_and_bom_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.json");
        let meta = FileMeta {
            has_bom: true,
            line_ending: LineEnding::Crlf,
        };
        write_text_atomic(dir.path(), &file, "{\n  \"a\": 1\n}\n", meta).unwrap();
        let raw = fs::read(&file).unwrap();
        assert!(raw.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(String::from_utf8_lossy(&raw[3..]).contains("\r\n"));

        let (text, detected) = read_text_with_meta(&file).unwrap();
        assert!(detected.has_bom);
        assert_eq!(detected.line_ending, LineEnding::Crlf);
        assert!(text.starts_with('{'));
    }

    #[test]
    fn blocks_path_traversal_relative_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        assert!(confine_path(dir.path(), Path::new("../escape.json")).is_err());
        let abs_escape = dir.path().join("sub").join("..").join("..").join("escape.json");
        assert!(confine_path(dir.path(), &abs_escape).is_err());
    }
}
