use crate::fs_safe::{MAX_TEXT_FILE_BYTES, read_text_confined};
use crate::pbir::{PbirReport, extract_field_refs, extract_visual_title};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_DIFF_FILES: usize = 500;
const MAX_DELTAS_PER_FILE: usize = 200;

/// Validate a git ref string strictly to prevent argument injection.
pub fn validate_git_ref(git_ref: &str) -> Result<String> {
    let r = git_ref.trim();
    if r.is_empty() || r.len() > 128 || r.starts_with('-') || r.contains("..") {
        bail!("Invalid git ref: {git_ref:?}");
    }
    if !r
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'~' | b'^' | b'-'))
    {
        bail!("Unsupported characters in git ref: {git_ref:?}");
    }
    Ok(r.to_string())
}

fn git_base_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotePath=false",
        "--literal-pathspecs",
        "-C",
    ])
    .arg(dir);
    cmd
}

fn find_git_root(start: &Path) -> Result<PathBuf> {
    let out = git_base_cmd(start)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to execute git")?;
    if !out.status.success() {
        bail!(
            "Not inside a git repository: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).canonicalize()?)
}

/// Bounded `git show <ref>:<rel>` read (capped at MAX_TEXT_FILE_BYTES).
fn git_show_file(git_root: &Path, git_ref: &str, rel_from_git: &str) -> Option<String> {
    let spec = format!("{git_ref}:{rel_from_git}");
    let mut child = git_base_cmd(git_root)
        .args(["show", &spec])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    stdout
        .by_ref()
        .take((MAX_TEXT_FILE_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .ok()?;
    let status = child.wait().ok()?;
    if !status.success() || buf.len() > MAX_TEXT_FILE_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn git_changed_files(git_root: &Path, base_ref: &str, scope_dir: &Path) -> Result<Vec<String>> {
    let canon_scope = scope_dir.canonicalize()?;
    let canon_git = git_root.canonicalize()?;
    let rel_path = canon_scope
        .strip_prefix(&canon_git)
        .map_err(|_| anyhow::anyhow!("Scope directory {} is outside git root {}", canon_scope.display(), canon_git.display()))?;
    let rel_scope = {
        let s = rel_path.to_string_lossy().replace('\\', "/");
        if s.is_empty() { ".".to_string() } else { s }
    };

    let out = git_base_cmd(&canon_git)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            base_ref,
            "--",
            &rel_scope,
        ])
        .output()
        .context("Failed to run git diff")?;
    if !out.status.success() {
        bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut set: BTreeSet<String> = BTreeSet::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let s = line.trim();
        if !s.is_empty() {
            set.insert(s.to_string());
        }
    }

    if let Ok(u) = git_base_cmd(&canon_git)
        .args(["ls-files", "--others", "--exclude-standard", "--", &rel_scope])
        .output()
    {
        if u.status.success() {
            for line in String::from_utf8_lossy(&u.stdout).lines() {
                let s = line.trim();
                if !s.is_empty() {
                    set.insert(s.to_string());
                }
            }
        }
    }

    Ok(set.into_iter().take(MAX_DIFF_FILES).collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticChange {
    pub kind: String,
    pub target: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticDiffResult {
    pub base_ref: String,
    pub changed_files_count: usize,
    pub changes: Vec<SemanticChange>,
}

/// Produce a compact semantic summary of PBIP/PBIR/TMDL changes against `base_ref`.
/// All working-tree reads are strictly confined inside `report.root_dir`.
pub fn semantic_diff(report: &PbirReport, base_ref: &str) -> Result<SemanticDiffResult> {
    let safe_ref = validate_git_ref(base_ref)?;
    let git_root = find_git_root(&report.root_dir)?;
    let changed = git_changed_files(&git_root, &safe_ref, &report.root_dir)?;
    let mut changes = Vec::new();

    for rel in &changed {
        let is_visual = rel.ends_with("/visual.json");
        let is_page = rel.ends_with("/page.json");
        let is_tmdl = rel.ends_with(".tmdl");
        if !is_visual && !is_page && !is_tmdl {
            continue;
        }

        let abs = git_root.join(rel);
        let old_txt = git_show_file(&git_root, &safe_ref, rel);
        let new_txt = if abs.exists() {
            read_text_confined(&report.root_dir, &abs, MAX_TEXT_FILE_BYTES)
                .ok()
                .map(|(t, _)| t)
        } else {
            None
        };

        if is_visual {
            match (old_txt, new_txt) {
                (None, Some(nt)) => {
                    let nv: Value = serde_json::from_str(nt.trim_start_matches('\u{FEFF}')).unwrap_or(Value::Null);
                    let vtype = nv.pointer("/visual/visualType").and_then(|v| v.as_str()).unwrap_or("visual");
                    let title = extract_visual_title(&nv).unwrap_or_default();
                    changes.push(SemanticChange {
                        kind: "visual_added".into(),
                        target: rel.clone(),
                        summary: format!("Added {vtype} {title:?}"),
                    });
                }
                (Some(_), None) => {
                    changes.push(SemanticChange {
                        kind: "visual_removed".into(),
                        target: rel.clone(),
                        summary: "Removed visual".into(),
                    });
                }
                (Some(ot), Some(nt)) => {
                    let ov: Value = serde_json::from_str(ot.trim_start_matches('\u{FEFF}')).unwrap_or(Value::Null);
                    let nv: Value = serde_json::from_str(nt.trim_start_matches('\u{FEFF}')).unwrap_or(Value::Null);
                    let mut notes = Vec::new();
                    if ov.get("position") != nv.get("position") {
                        let ox = ov.pointer("/position/x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let oy = ov.pointer("/position/y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let ow = ov.pointer("/position/width").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let oh = ov.pointer("/position/height").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let oz = ov.pointer("/position/z").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let nx = nv.pointer("/position/x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let ny = nv.pointer("/position/y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let nw = nv.pointer("/position/width").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let nh = nv.pointer("/position/height").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let nz = nv.pointer("/position/z").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        notes.push(format!(
                            "rect ({ox:.0},{oy:.0},{ow:.0}x{oh:.0},z={oz:.0})->({nx:.0},{ny:.0},{nw:.0}x{nh:.0},z={nz:.0})"
                        ));
                    }
                    let old_f: BTreeSet<String> = extract_field_refs(&ov, "")
                        .into_iter()
                        .map(|r| format!("{}[{}]", r.entity, r.property))
                        .collect();
                    let new_f: BTreeSet<String> = extract_field_refs(&nv, "")
                        .into_iter()
                        .map(|r| format!("{}[{}]", r.entity, r.property))
                        .collect();
                    if old_f != new_f {
                        let added: Vec<_> = new_f.difference(&old_f).cloned().collect();
                        let removed: Vec<_> = old_f.difference(&new_f).cloned().collect();
                        notes.push(format!("fields +{added:?} -{removed:?}"));
                    }
                    let old_t = extract_visual_title(&ov);
                    let new_t = extract_visual_title(&nv);
                    if old_t != new_t {
                        notes.push(format!("title {:?} -> {:?}", old_t, new_t));
                    }
                    if notes.is_empty() {
                        notes.push("formatting/properties modified".into());
                    }
                    changes.push(SemanticChange {
                        kind: "visual_modified".into(),
                        target: rel.clone(),
                        summary: notes.join("; "),
                    });
                }
                (None, None) => {}
            }
        } else if is_page {
            let status = match (&old_txt, &new_txt) {
                (None, Some(_)) => "page_added",
                (Some(_), None) => "page_removed",
                _ => "page_modified",
            };
            changes.push(SemanticChange {
                kind: status.into(),
                target: rel.clone(),
                summary: status.replace('_', " "),
            });
        } else if is_tmdl {
            let status = match (&old_txt, &new_txt) {
                (None, Some(_)) => "tmdl_added",
                (Some(_), None) => "tmdl_removed",
                _ => "tmdl_modified",
            };
            changes.push(SemanticChange {
                kind: status.into(),
                target: rel.clone(),
                summary: format!("Semantic model file {status}"),
            });
        }
    }

    Ok(SemanticDiffResult {
        base_ref: safe_ref,
        changed_files_count: changed.len(),
        changes,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonKeyDelta {
    pub pointer: String,
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarvestFileDiff {
    pub file: String,
    pub deltas: Vec<JsonKeyDelta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarvestResult {
    pub base_ref: String,
    pub files_diffed: usize,
    pub diffs: Vec<HarvestFileDiff>,
}

/// Structural JSON diff against `base_ref` strictly confined to `report.report_dir`.
pub fn harvest_desktop_save(report: &PbirReport, base_ref: &str) -> Result<HarvestResult> {
    let safe_ref = validate_git_ref(base_ref)?;
    let git_root = find_git_root(&report.root_dir)?;
    let changed = git_changed_files(&git_root, &safe_ref, &report.report_dir)?;
    let mut diffs = Vec::new();

    for rel in &changed {
        if !rel.ends_with(".json") && !rel.ends_with(".pbir") {
            continue;
        }
        let abs = git_root.join(rel);
        let Ok((new_txt, _)) = read_text_confined(&report.report_dir, &abs, MAX_TEXT_FILE_BYTES) else {
            continue;
        };
        let Some(old_txt) = git_show_file(&git_root, &safe_ref, rel) else {
            continue;
        };
        let Ok(old_val) = serde_json::from_str::<Value>(old_txt.trim_start_matches('\u{FEFF}')) else {
            continue;
        };
        let Ok(new_val) = serde_json::from_str::<Value>(new_txt.trim_start_matches('\u{FEFF}')) else {
            continue;
        };
        let mut deltas = Vec::new();
        diff_json_structural(&old_val, &new_val, "", &mut deltas);
        if !deltas.is_empty() {
            diffs.push(HarvestFileDiff {
                file: rel.clone(),
                deltas,
            });
        }
    }

    Ok(HarvestResult {
        base_ref: safe_ref,
        files_diffed: diffs.len(),
        diffs,
    })
}

fn diff_json_structural(old: &Value, new: &Value, ptr: &str, out: &mut Vec<JsonKeyDelta>) {
    if old == new || out.len() >= MAX_DELTAS_PER_FILE {
        return;
    }
    match (old, new) {
        (Value::Object(om), Value::Object(nm)) => {
            let mut all_keys: BTreeMap<&str, ()> = BTreeMap::new();
            for k in om.keys() {
                all_keys.insert(k.as_str(), ());
            }
            for k in nm.keys() {
                all_keys.insert(k.as_str(), ());
            }
            for k in all_keys.keys() {
                if out.len() >= MAX_DELTAS_PER_FILE {
                    break;
                }
                let esc = k.replace('~', "~0").replace('/', "~1");
                let cptr = format!("{ptr}/{esc}");
                match (om.get(*k), nm.get(*k)) {
                    (None, Some(nv)) => out.push(JsonKeyDelta {
                        pointer: cptr,
                        change: "added".into(),
                        before: None,
                        after: Some(nv.clone()),
                    }),
                    (Some(ov), None) => out.push(JsonKeyDelta {
                        pointer: cptr,
                        change: "removed".into(),
                        before: Some(ov.clone()),
                        after: None,
                    }),
                    (Some(ov), Some(nv)) => diff_json_structural(ov, nv, &cptr, out),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(oa), Value::Array(na)) if oa.len() == na.len() => {
            for (i, (ov, nv)) in oa.iter().zip(na.iter()).enumerate() {
                if out.len() >= MAX_DELTAS_PER_FILE {
                    break;
                }
                diff_json_structural(ov, nv, &format!("{ptr}/{i}"), out);
            }
        }
        _ => {
            out.push(JsonKeyDelta {
                pointer: if ptr.is_empty() { "/".into() } else { ptr.to_string() },
                change: "changed".into(),
                before: Some(old.clone()),
                after: Some(new.clone()),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_ref_validator_blocks_flag_injection() {
        assert!(validate_git_ref("HEAD").is_ok());
        assert!(validate_git_ref("origin/main").is_ok());
        assert!(validate_git_ref("HEAD~1").is_ok());
        assert!(validate_git_ref("--exec=evil").is_err());
        assert!(validate_git_ref("main..evil").is_err());
        assert!(validate_git_ref("main; rm -rf /").is_err());
    }
}
