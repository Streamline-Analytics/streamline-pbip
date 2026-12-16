use crate::fs_safe::{
    FileMeta, MAX_TEXT_FILE_BYTES, confine_existing_file, join_relative_components,
    read_text_confined, read_text_with_meta,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize)]
pub struct JsonFile {
    pub path: PathBuf,
    pub rel_path: String,
    pub meta: FileMeta,
    pub schema_url: Option<String>,
    #[serde(skip_serializing)]
    pub value: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParseFailure {
    pub path: PathBuf,
    pub rel_path: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldRefKind {
    Column,
    Measure,
    Hierarchy,
    HierarchyLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldRef {
    pub entity: String,
    pub property: String,
    pub kind: FieldRefKind,
    pub json_pointer: String,
    pub context: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VisualPosition {
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub z: f64,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
    #[serde(rename = "tabOrder", default)]
    pub tab_order: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisualInfo {
    pub id: String,
    pub page_id: String,
    pub page_display_name: String,
    pub visual_type: String,
    pub is_group: bool,
    pub parent_group_name: Option<String>,
    pub is_hidden: bool,
    pub title: Option<String>,
    pub position: VisualPosition,
    pub field_refs: Vec<FieldRef>,
    pub file: JsonFile,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageInfo {
    pub id: String,
    pub display_name: String,
    pub width: f64,
    pub height: f64,
    pub visibility: Option<String>,
    pub visuals: Vec<VisualInfo>,
    pub field_refs: Vec<FieldRef>,
    pub file: JsonFile,
}

#[derive(Debug, Clone, Serialize)]
pub struct BookmarkInfo {
    pub id: String,
    pub display_name: String,
    pub active_section: Option<String>,
    /// Map of `section_page_id -> Vec<visual_id>` referenced in this bookmark
    pub section_visual_ids: BTreeMap<String, Vec<String>>,
    pub referenced_visual_ids: Vec<String>,
    pub file: JsonFile,
}

#[derive(Debug, Clone, Serialize)]
pub struct PbirReport {
    pub root_dir: PathBuf,
    pub report_dir: PathBuf,
    pub semantic_model_dir: Option<PathBuf>,
    pub pbip_file: Option<JsonFile>,
    pub definition_pbir: Option<JsonFile>,
    pub report_json: Option<JsonFile>,
    pub pages_meta: Option<JsonFile>,
    pub page_order: Vec<String>,
    pub pages: Vec<PageInfo>,
    pub bookmarks_meta: Option<JsonFile>,
    pub bookmark_index_ids: Vec<String>,
    pub bookmarks: Vec<BookmarkInfo>,
    pub themes: Vec<JsonFile>,
    /// Report-level extension measures declared in `definition/reportExtensions.json`
    pub report_extension_measures: HashSet<String>,
    pub report_field_refs: Vec<FieldRef>,
    pub all_json_files: Vec<JsonFile>,
    pub parse_failures: Vec<ParseFailure>,
    pub duplicate_ids: Vec<(String, String)>,
}

impl PbirReport {
    /// Discover and load a PBIR report from any path: `.pbip` file, `*.Report` dir,
    /// or parent folder containing `*.Report`. All reads are confined inside `root_dir`.
    pub fn load(input_path: &Path) -> Result<Self> {
        let (root_dir, report_dir, pbip_path, discovered_model) = discover_paths(input_path)?;

        let mut all_json_files = Vec::new();
        let mut parse_failures = Vec::new();
        let mut duplicate_ids = Vec::new();

        let pbip_file = pbip_path
            .and_then(|p| load_json(&root_dir, &p, &mut all_json_files, &mut parse_failures));

        let def_pbir_path = report_dir.join("definition.pbir");
        let definition_pbir = if def_pbir_path.exists() {
            load_json(&root_dir, &def_pbir_path, &mut all_json_files, &mut parse_failures)
        } else {
            None
        };

        // Resolve sibling SemanticModel via definition.pbir byPath, strictly confined inside root_dir
        let semantic_model_dir = definition_pbir
            .as_ref()
            .and_then(|d| d.value.pointer("/datasetReference/byPath/path").and_then(|v| v.as_str()))
            .and_then(|rel| join_relative_components(&report_dir, rel).ok())
            .and_then(|p| confine_existing_file(&root_dir, &p).ok())
            .filter(|p| p.is_dir())
            .or(discovered_model);

        let def_dir = report_dir.join("definition");
        if !def_dir.is_dir() {
            bail!(
                "No PBIR 'definition/' folder found in {} (is this a legacy PBIR-Legacy report?)",
                report_dir.display()
            );
        }

        let report_json_path = def_dir.join("report.json");
        let report_json = if report_json_path.exists() {
            load_json(&root_dir, &report_json_path, &mut all_json_files, &mut parse_failures)
        } else {
            None
        };
        let report_field_refs = report_json
            .as_ref()
            .map(|rj| extract_field_refs(&rj.value, "report"))
            .unwrap_or_default();

        // Load reportExtensions.json (report-level measures for thin/live-connect reports)
        let mut report_extension_measures = HashSet::new();
        let ext_path = def_dir.join("reportExtensions.json");
        if ext_path.exists() {
            if let Some(ext) = load_json(&root_dir, &ext_path, &mut all_json_files, &mut parse_failures) {
                if let Some(entities) = ext.value.get("entities").and_then(|v| v.as_array()) {
                    for ent in entities {
                        if let Some(measures) = ent.get("measures").and_then(|v| v.as_array()) {
                            for m in measures {
                                if let Some(mname) = m.get("name").and_then(|v| v.as_str()) {
                                    report_extension_measures.insert(mname.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Pages metadata & order
        let pages_dir = def_dir.join("pages");
        let pages_meta_path = pages_dir.join("pages.json");
        let pages_meta = if pages_meta_path.exists() {
            load_json(&root_dir, &pages_meta_path, &mut all_json_files, &mut parse_failures)
        } else {
            None
        };
        let page_order: Vec<String> = pages_meta
            .as_ref()
            .and_then(|pm| pm.value.get("pageOrder").and_then(|v| v.as_array()))
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Discover pages (sorted deterministically, skipping symlinks)
        let mut pages_map: BTreeMap<String, PageInfo> = BTreeMap::new();
        if pages_dir.is_dir() {
            let mut pdirs: Vec<PathBuf> = std::fs::read_dir(&pages_dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.symlink_metadata()
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                })
                .collect();
            pdirs.sort();

            for pdir in pdirs {
                let pjson_path = pdir.join("page.json");
                if !pjson_path.exists() {
                    continue;
                }
                let Some(pfile) = load_json(&root_dir, &pjson_path, &mut all_json_files, &mut parse_failures) else {
                    continue;
                };
                let page_id = pfile
                    .value
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        pdir.file_name().unwrap_or_default().to_string_lossy().to_string()
                    });
                let display_name = pfile
                    .value
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&page_id)
                    .to_string();
                let width = pfile.value.get("width").and_then(|v| v.as_f64()).unwrap_or(1280.0);
                let height = pfile.value.get("height").and_then(|v| v.as_f64()).unwrap_or(720.0);
                let visibility = pfile
                    .value
                    .get("visibility")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let page_field_refs = extract_field_refs(&pfile.value, &format!("page:{display_name}"));

                let mut visuals = Vec::new();
                let mut seen_vids: HashSet<String> = HashSet::new();
                let visuals_dir = pdir.join("visuals");
                if visuals_dir.is_dir() {
                    let mut vdirs: Vec<PathBuf> = std::fs::read_dir(&visuals_dir)?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| {
                            p.symlink_metadata()
                                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                                .unwrap_or(false)
                        })
                        .collect();
                    vdirs.sort();
                    for vdir in vdirs {
                        let vjson_path = vdir.join("visual.json");
                        if !vjson_path.exists() {
                            continue;
                        }
                        let Some(vfile) =
                            load_json(&root_dir, &vjson_path, &mut all_json_files, &mut parse_failures)
                        else {
                            continue;
                        };
                        let vid = vfile
                            .value
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| {
                                vdir.file_name().unwrap_or_default().to_string_lossy().to_string()
                            });
                        if !seen_vids.insert(vid.clone()) {
                            duplicate_ids.push((
                                vfile.rel_path.clone(),
                                format!("Duplicate visual ID '{vid}' on page '{display_name}'"),
                            ));
                        }
                        let is_group = vfile.value.get("visualGroup").is_some();
                        let visual_type = if is_group {
                            "visualGroup".to_string()
                        } else {
                            vfile
                                .value
                                .pointer("/visual/visualType")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string()
                        };
                        let parent_group_name = vfile
                            .value
                            .get("parentGroupName")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let is_hidden = vfile
                            .value
                            .get("isHidden")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let position: VisualPosition = vfile
                            .value
                            .get("position")
                            .and_then(|p| serde_json::from_value(p.clone()).ok())
                            .unwrap_or_default();
                        let title = extract_visual_title(&vfile.value);
                        let field_refs = extract_field_refs(
                            &vfile.value,
                            &format!("page:{display_name}/visual:{vid}"),
                        );
                        visuals.push(VisualInfo {
                            id: vid,
                            page_id: page_id.clone(),
                            page_display_name: display_name.clone(),
                            visual_type,
                            is_group,
                            parent_group_name,
                            is_hidden,
                            title,
                            position,
                            field_refs,
                            file: vfile,
                        });
                    }
                }

                if pages_map.contains_key(&page_id) {
                    duplicate_ids.push((
                        pfile.rel_path.clone(),
                        format!("Duplicate page ID '{page_id}'"),
                    ));
                    continue;
                }
                pages_map.insert(
                    page_id.clone(),
                    PageInfo {
                        id: page_id,
                        display_name,
                        width,
                        height,
                        visibility,
                        visuals,
                        field_refs: page_field_refs,
                        file: pfile,
                    },
                );
            }
        }

        let mut pages = Vec::with_capacity(pages_map.len());
        for pid in &page_order {
            if let Some(p) = pages_map.remove(pid) {
                pages.push(p);
            }
        }
        for (_, p) in pages_map {
            pages.push(p);
        }

        // Bookmarks
        let bm_dir = def_dir.join("bookmarks");
        let bm_meta_path = bm_dir.join("bookmarks.json");
        let bookmarks_meta = if bm_meta_path.exists() {
            load_json(&root_dir, &bm_meta_path, &mut all_json_files, &mut parse_failures)
        } else {
            None
        };
        let mut bookmark_index_ids = Vec::new();
        if let Some(bm) = &bookmarks_meta {
            collect_bookmark_index_ids(&bm.value, &mut bookmark_index_ids);
        }
        let mut bookmarks = Vec::new();
        if bm_dir.is_dir() {
            let mut bm_files: Vec<PathBuf> = std::fs::read_dir(&bm_dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.symlink_metadata()
                        .map(|m| m.is_file() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                        && p.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.ends_with(".bookmark.json"))
                })
                .collect();
            bm_files.sort();
            for bpath in bm_files {
                let Some(bfile) = load_json(&root_dir, &bpath, &mut all_json_files, &mut parse_failures)
                else {
                    continue;
                };
                let id = bfile
                    .value
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let display_name = bfile
                    .value
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&id)
                    .to_string();
                let active_section = bfile
                    .value
                    .pointer("/explorationState/activeSection")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let mut section_visual_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
                let mut referenced_visual_ids = Vec::new();
                if let Some(sections) = bfile
                    .value
                    .pointer("/explorationState/sections")
                    .and_then(|v| v.as_object())
                {
                    for (sec_id, sec_val) in sections {
                        let entry = section_visual_ids.entry(sec_id.clone()).or_default();
                        if let Some(vc) = sec_val.get("visualContainers").and_then(|v| v.as_object()) {
                            for vid in vc.keys() {
                                entry.push(vid.clone());
                                referenced_visual_ids.push(vid.clone());
                            }
                        }
                        if let Some(vg) = sec_val.get("visualContainerGroups").and_then(|v| v.as_object()) {
                            for gid in vg.keys() {
                                entry.push(gid.clone());
                                referenced_visual_ids.push(gid.clone());
                            }
                        }
                    }
                }
                bookmarks.push(BookmarkInfo {
                    id,
                    display_name,
                    active_section,
                    section_visual_ids,
                    referenced_visual_ids,
                    file: bfile,
                });
            }
        }

        // Theme JSON files (never follow symlinks)
        let mut themes = Vec::new();
        let static_res = report_dir.join("StaticResources");
        if static_res.is_dir() {
            for entry in WalkDir::new(&static_res)
                .follow_links(false)
                .max_depth(3)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                let p = entry.path();
                if entry.file_type().is_file() && p.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Some(tf) = load_json(&root_dir, p, &mut all_json_files, &mut parse_failures) {
                        themes.push(tf);
                    }
                }
            }
        }

        Ok(Self {
            root_dir,
            report_dir,
            semantic_model_dir,
            pbip_file,
            definition_pbir,
            report_json,
            pages_meta,
            page_order,
            pages,
            bookmarks_meta,
            bookmark_index_ids,
            bookmarks,
            themes,
            report_extension_measures,
            report_field_refs,
            all_json_files,
            parse_failures,
            duplicate_ids,
        })
    }

    pub fn total_visuals(&self) -> usize {
        self.pages.iter().map(|p| p.visuals.len()).sum()
    }

    pub fn inherited_page_schema(&self) -> Option<&str> {
        self.pages.first().and_then(|p| p.file.schema_url.as_deref())
    }

    pub fn inherited_visual_schema(&self) -> Option<&str> {
        self.pages
            .iter()
            .flat_map(|p| p.visuals.iter())
            .find_map(|v| v.file.schema_url.as_deref())
    }

    /// Find a page by exact ID, displayName (case-insensitive), or substring.
    pub fn find_page(&self, query: &str) -> Option<&PageInfo> {
        let q = query.trim();
        self.pages
            .iter()
            .find(|p| p.id == q)
            .or_else(|| self.pages.iter().find(|p| p.display_name.eq_ignore_ascii_case(q)))
            .or_else(|| {
                let ql = q.to_ascii_lowercase();
                self.pages
                    .iter()
                    .find(|p| p.display_name.to_ascii_lowercase().contains(&ql))
            })
    }

    /// Find a visual by exact ID or title match.
    pub fn find_visual(&self, page_hint: Option<&str>, query: &str) -> Option<&VisualInfo> {
        let q = query.trim();
        let pages_iter: Vec<&PageInfo> = if let Some(ph) = page_hint {
            self.find_page(ph).into_iter().collect()
        } else {
            self.pages.iter().collect()
        };
        for p in &pages_iter {
            if let Some(v) = p.visuals.iter().find(|v| v.id == q) {
                return Some(v);
            }
        }
        for p in &pages_iter {
            if let Some(v) = p
                .visuals
                .iter()
                .find(|v| v.title.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(q)))
            {
                return Some(v);
            }
        }
        None
    }
}

fn discover_paths(input: &Path) -> Result<(PathBuf, PathBuf, Option<PathBuf>, Option<PathBuf>)> {
    let canon = input
        .canonicalize()
        .with_context(|| format!("Path does not exist: {}", input.display()))?;

    // Case 1: *.pbip file
    if canon.is_file() && canon.extension().and_then(|s| s.to_str()) == Some("pbip") {
        let root = canon
            .parent()
            .ok_or_else(|| anyhow!("Invalid .pbip path"))?
            .to_path_buf();
        let (text, _) = read_text_with_meta(&canon)?;
        let val: Value = serde_json::from_str(&text)
            .with_context(|| format!("Invalid JSON in {}", canon.display()))?;
        let rel_report = val
            .pointer("/artifacts/0/report/path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing artifacts[0].report.path in {}", canon.display()))?;
        let joined = join_relative_components(&root, rel_report)?;
        let report_dir = confine_existing_file(&root, &joined)?;
        let model_dir = find_sibling_dir(&root, ".SemanticModel");
        return Ok((root, report_dir, Some(canon), model_dir));
    }

    // Case 2: *.Report directory (or standalone PBIR directory)
    if canon.is_dir() {
        let name = canon.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.ends_with(".Report") {
            let root = canon.parent().unwrap_or(&canon).to_path_buf();
            let pbip = find_sibling_file(&root, ".pbip");
            let model = find_sibling_dir(&root, ".SemanticModel");
            return Ok((root, canon, pbip, model));
        }
        if canon.join("definition").join("report.json").exists() {
            // Do not broaden root to parent for non-*.Report directory names
            return Ok((canon.clone(), canon, None, None));
        }
        // Case 3: Parent folder containing a *.Report dir
        if let Some(report_dir) = find_sibling_dir(&canon, ".Report") {
            let pbip = find_sibling_file(&canon, ".pbip");
            let model = find_sibling_dir(&canon, ".SemanticModel");
            return Ok((canon, report_dir, pbip, model));
        }
    }

    bail!(
        "Could not locate a PBIR *.Report directory from {}",
        input.display()
    )
}

fn find_sibling_dir(root: &Path, suffix: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.symlink_metadata()
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(suffix))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn find_sibling_file(root: &Path, suffix: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.symlink_metadata()
                .map(|m| m.is_file() && !m.file_type().is_symlink())
                .unwrap_or(false)
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(suffix))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn load_json(
    root: &Path,
    path: &Path,
    all_files: &mut Vec<JsonFile>,
    failures: &mut Vec<ParseFailure>,
) -> Option<JsonFile> {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let (text, meta) = match read_text_confined(root, path, MAX_TEXT_FILE_BYTES) {
        Ok(x) => x,
        Err(e) => {
            failures.push(ParseFailure {
                path: path.to_path_buf(),
                rel_path: rel,
                message: e.to_string(),
            });
            return None;
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            failures.push(ParseFailure {
                path: path.to_path_buf(),
                rel_path: rel,
                message: format!("JSON syntax error: {e}"),
            });
            return None;
        }
    };
    let schema_url = value
        .get("$schema")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let jf = JsonFile {
        path: path.to_path_buf(),
        rel_path: rel,
        meta,
        schema_url,
        value,
    };
    all_files.push(jf.clone());
    Some(jf)
}

fn collect_bookmark_index_ids(val: &Value, out: &mut Vec<String>) {
    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                out.push(name.to_string());
            }
            if let Some(children) = item.get("children").and_then(|v| v.as_array()) {
                for ch in children {
                    if let Some(cname) = ch.as_str() {
                        out.push(cname.to_string());
                    }
                }
            }
        }
    }
}

/// Extract user-visible title from `visualContainerObjects.title`, `visualGroup.displayName`,
/// or the first non-empty text run of a `textbox`.
pub fn extract_visual_title(v: &Value) -> Option<String> {
    if let Some(gname) = v.pointer("/visualGroup/displayName").and_then(|x| x.as_str()) {
        return Some(gname.to_string());
    }
    if let Some(raw) = v
        .pointer("/visual/visualContainerObjects/title/0/properties/text/expr/Literal/Value")
        .and_then(|x| x.as_str())
    {
        return Some(unquote_pbir_literal(raw));
    }
    if let Some(paras) = v
        .pointer("/visual/objects/general/0/properties/paragraphs")
        .and_then(|x| x.as_array())
    {
        for p in paras {
            if let Some(runs) = p.get("textRuns").and_then(|x| x.as_array()) {
                let joined: String = runs
                    .iter()
                    .filter_map(|r| r.get("value").and_then(|x| x.as_str()))
                    .collect();
                let t = joined.trim();
                if !t.is_empty() {
                    let short: String = t.chars().take(80).collect();
                    return Some(short);
                }
            }
        }
    }
    None
}

pub fn unquote_pbir_literal(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].replace("''", "'")
    } else {
        trimmed.to_string()
    }
}

pub fn quote_pbir_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Recursively extract every semantic-model field reference (`Column`, `Measure`, `Hierarchy`,
/// `HierarchyLevel`) from a PBIR JSON tree, resolving aliased `SourceRef.Source` via scoped `From`.
pub fn extract_field_refs(val: &Value, context: &str) -> Vec<FieldRef> {
    let mut out = Vec::new();
    let aliases = HashMap::new();
    walk_field_refs(val, "", context, &aliases, &mut out);
    out
}

fn walk_field_refs(
    val: &Value,
    ptr: &str,
    context: &str,
    aliases: &HashMap<String, String>,
    out: &mut Vec<FieldRef>,
) {
    match val {
        Value::Object(map) => {
            // Merge any local `From` alias table (`[{"Name": "s", "Entity": "Sales"}]`)
            let local_aliases;
            let active_aliases = if let Some(from_arr) = map.get("From").and_then(|v| v.as_array()) {
                let mut merged = aliases.clone();
                for item in from_arr {
                    if let (Some(name), Some(entity)) = (
                        item.get("Name").and_then(|v| v.as_str()),
                        item.get("Entity").and_then(|v| v.as_str()),
                    ) {
                        merged.insert(name.to_string(), entity.to_string());
                    }
                }
                local_aliases = merged;
                &local_aliases
            } else {
                aliases
            };

            for (kind_key, kind) in [
                ("Column", FieldRefKind::Column),
                ("Measure", FieldRefKind::Measure),
                ("Hierarchy", FieldRefKind::Hierarchy),
                ("HierarchyLevel", FieldRefKind::HierarchyLevel),
            ] {
                if let Some(obj) = map.get(kind_key).and_then(|v| v.as_object()) {
                    if let Some(prop) = obj
                        .get("Property")
                        .or_else(|| obj.get("Level"))
                        .and_then(|v| v.as_str())
                    {
                        if let Some(entity) = obj
                            .get("Expression")
                            .and_then(|e| extract_entity_from_expr(e, active_aliases))
                        {
                            out.push(FieldRef {
                                entity,
                                property: prop.to_string(),
                                kind,
                                json_pointer: format!("{ptr}/{kind_key}"),
                                context: context.to_string(),
                            });
                        }
                    }
                }
            }
            for (k, v) in map {
                let child_ptr = format!("{ptr}/{}", k.replace('~', "~0").replace('/', "~1"));
                walk_field_refs(v, &child_ptr, context, active_aliases, out);
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                let child_ptr = format!("{ptr}/{i}");
                walk_field_refs(v, &child_ptr, context, aliases, out);
            }
        }
        _ => {}
    }
}

fn extract_entity_from_expr(expr: &Value, aliases: &HashMap<String, String>) -> Option<String> {
    if let Some(e) = expr.pointer("/SourceRef/Entity").and_then(|v| v.as_str()) {
        return Some(e.to_string());
    }
    if let Some(s) = expr.pointer("/SourceRef/Source").and_then(|v| v.as_str()) {
        if let Some(e) = aliases.get(s) {
            return Some(e.clone());
        }
    }
    if let Some(h) = expr.pointer("/Hierarchy/Expression") {
        return extract_entity_from_expr(h, aliases);
    }
    None
}
