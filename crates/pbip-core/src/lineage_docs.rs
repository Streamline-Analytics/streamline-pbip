use crate::fs_safe::{
    FileMeta, MAX_TEXT_FILE_BYTES, generate_pbir_id, read_user_file_safe, write_json_atomic,
    write_user_output_atomic,
};
use crate::graph::extract_dax_refs;
use crate::lint::rect_intersection_area;
use crate::pbir::{PbirReport, VisualInfo};
use crate::tmdl::{TmdlModel, TmdlPartition};
use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::OnceLock;

const MAX_BLUEPRINT_VISUALS: usize = 500;

#[derive(Debug, Clone, Serialize)]
pub struct UpstreamSource {
    pub table: String,
    pub partition: String,
    pub connector: String,
    pub mode: Option<String>,
    pub server_or_endpoint: Option<String>,
    pub database_or_schema: Option<String>,
    pub object_name: Option<String>,
}

pub fn parse_partition_source(part: &TmdlPartition) -> UpstreamSource {
    let src = &part.source;
    let mut connector = part.kind.clone();
    let mut server = None;
    let mut db_or_schema = None;
    let mut obj = None;

    static ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEMA_RE: OnceLock<Regex> = OnceLock::new();
    static SQL_DB_RE: OnceLock<Regex> = OnceLock::new();
    static NAV_ITEM_RE: OnceLock<Regex> = OnceLock::new();
    static NAV_SCHEMA_RE: OnceLock<Regex> = OnceLock::new();

    if part.kind == "entity" {
        connector = "DirectLake/Entity".into();
        let ere = ENTITY_RE.get_or_init(|| Regex::new(r"entityName:\s*([^\r\n]+)").unwrap());
        let sre = SCHEMA_RE.get_or_init(|| Regex::new(r"schemaName:\s*([^\r\n]+)").unwrap());
        if let Some(c) = ere.captures(src) {
            obj = Some(c[1].trim().trim_matches('\'').to_string());
        }
        if let Some(c) = sre.captures(src) {
            db_or_schema = Some(c[1].trim().trim_matches('\'').to_string());
        }
    } else {
        if src.contains("Sql.Database") {
            connector = "Sql.Database".into();
            let re = SQL_DB_RE
                .get_or_init(|| Regex::new(r#"Sql\.Database\(\s*"([^"]+)"\s*,\s*"([^"]+)""#).unwrap());
            if let Some(c) = re.captures(src) {
                server = Some(c[1].to_string());
                db_or_schema = Some(c[2].to_string());
            }
        } else if src.contains("Lakehouse.Contents") {
            connector = "Fabric.Lakehouse".into();
        } else if src.contains("Snowflake.Databases") {
            connector = "Snowflake".into();
        } else if src.contains("Databricks.") {
            connector = "Databricks".into();
        } else if src.contains("Odbc.DataSource") {
            connector = "ODBC".into();
        } else if src.contains("Value.NativeQuery") {
            connector = "NativeSQL".into();
        }
        let ire = NAV_ITEM_RE.get_or_init(|| Regex::new(r#"Item\s*=\s*"([^"]+)""#).unwrap());
        let sc = NAV_SCHEMA_RE.get_or_init(|| Regex::new(r#"Schema\s*=\s*"([^"]+)""#).unwrap());
        if let Some(c) = ire.captures(src) {
            obj = Some(c[1].to_string());
        }
        if let Some(c) = sc.captures(src) {
            db_or_schema = Some(match db_or_schema {
                Some(d) => format!("{d}.{}", &c[1]),
                None => c[1].to_string(),
            });
        }
    }

    UpstreamSource {
        table: part.table.clone(),
        partition: part.name.clone(),
        connector,
        mode: part.mode.clone(),
        server_or_endpoint: server,
        database_or_schema: db_or_schema,
        object_name: obj,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LineageResult {
    pub sources: Vec<UpstreamSource>,
    pub table_to_pages: BTreeMap<String, Vec<String>>,
    pub measure_to_pages: BTreeMap<String, Vec<String>>,
    pub mermaid: String,
}

fn mermaid_node_id(prefix: &str, name: &str) -> String {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    let d = h.finalize();
    format!("{prefix}_{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
}

fn mermaid_label(s: &str) -> String {
    s.replace(['\r', '\n'], " ").replace('"', "'")
}

fn md_cell(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
        .replace('|', "\\|")
        .replace('`', "'")
}

pub fn build_lineage(report: &PbirReport, model: Option<&TmdlModel>) -> LineageResult {
    let mut sources = Vec::new();
    let mut table_to_pages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut measure_to_pages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    if let Some(m) = model {
        for tbl in &m.tables {
            for p in &tbl.partitions {
                sources.push(parse_partition_source(p));
            }
        }
    }

    for page in &report.pages {
        for vis in &page.visuals {
            for r in &vis.field_refs {
                table_to_pages
                    .entry(r.entity.clone())
                    .or_default()
                    .insert(page.display_name.clone());
                if r.kind == crate::pbir::FieldRefKind::Measure {
                    measure_to_pages
                        .entry(r.property.clone())
                        .or_default()
                        .insert(page.display_name.clone());
                }
            }
        }
    }

    let mut mermaid = String::from("flowchart LR\n");
    for (idx, s) in sources.iter().take(40).enumerate() {
        let src_label = mermaid_label(&format!(
            "{}: {}",
            s.connector,
            s.object_name
                .as_deref()
                .or(s.database_or_schema.as_deref())
                .unwrap_or(&s.table)
        ));
        let tbl_id = mermaid_node_id("T", &s.table);
        let _ = writeln!(mermaid, "  S_{idx}[\"{src_label}\"] --> {tbl_id}[\"{}\"]", mermaid_label(&s.table));
    }
    for (tbl, pages) in table_to_pages.iter().take(40) {
        let tbl_id = mermaid_node_id("T", tbl);
        for p in pages.iter().take(8) {
            let pid = mermaid_node_id("P", p);
            let _ = writeln!(mermaid, "  {tbl_id} --> {pid}[\"Page: {}\"]", mermaid_label(p));
        }
    }

    LineageResult {
        sources,
        table_to_pages: table_to_pages
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        measure_to_pages: measure_to_pages
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        mermaid,
    }
}

pub fn export_docs_markdown(report: &PbirReport, model: Option<&TmdlModel>) -> String {
    let mut md = String::with_capacity(8192);
    let rname = report
        .report_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Power BI Report");
    let _ = writeln!(md, "# {} — Data Dictionary\n", md_cell(rname));
    let _ = writeln!(
        md,
        "- **Pages:** {}\n- **Visuals:** {}\n- **Bookmarks:** {}\n",
        report.pages.len(),
        report.total_visuals(),
        report.bookmarks.len()
    );

    let _ = writeln!(md, "## Report Pages\n");
    let _ = writeln!(md, "| Page | Visibility | Visuals | Bound Fields |");
    let _ = writeln!(md, "|---|---:|---:|---|");
    for p in &report.pages {
        let mut fields: BTreeSet<String> = BTreeSet::new();
        for v in &p.visuals {
            for r in &v.field_refs {
                fields.insert(format!("`{}[{}]`", md_cell(&r.entity), md_cell(&r.property)));
            }
        }
        let preview = fields.into_iter().take(6).collect::<Vec<_>>().join(", ");
        let vis_label = p.visibility.as_deref().unwrap_or("Visible");
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} |",
            md_cell(&p.display_name),
            md_cell(vis_label),
            p.visuals.len(),
            preview
        );
    }

    if let Some(m) = model {
        let _ = writeln!(md, "\n## Semantic Model Relationships\n\n```mermaid\nerDiagram");
        for r in &m.relationships {
            let _ = writeln!(
                md,
                "  \"{}\" }}o--|| \"{}\" : \"{} -> {}\"",
                mermaid_label(&r.from_table),
                mermaid_label(&r.to_table),
                mermaid_label(&r.from_column),
                mermaid_label(&r.to_column)
            );
        }
        let _ = writeln!(md, "```\n");

        let _ = writeln!(md, "## Measures\n");
        let _ = writeln!(md, "| Table | Measure | Format | Upstream Dependencies | Description |");
        let _ = writeln!(md, "|---|---|---|---|---|");
        for tbl in &m.tables {
            for meas in &tbl.measures {
                let mut deps: BTreeSet<String> = BTreeSet::new();
                for dr in extract_dax_refs(&meas.expression) {
                    if let Some(dt) = dr.table {
                        deps.insert(format!("`{}[{}]`", md_cell(&dt), md_cell(&dr.name)));
                    } else {
                        deps.insert(format!("`[{}]`", md_cell(&dr.name)));
                    }
                }
                let dep_str = deps.into_iter().take(5).collect::<Vec<_>>().join(", ");
                let desc = md_cell(meas.description.as_deref().unwrap_or(""));
                let fmt = md_cell(meas.format_string.as_deref().unwrap_or(""));
                let _ = writeln!(
                    md,
                    "| {} | {} | `{}` | {} | {} |",
                    md_cell(&tbl.name),
                    md_cell(&meas.name),
                    fmt,
                    dep_str,
                    desc
                );
            }
        }
    }

    md
}

#[derive(Debug, Clone, Serialize)]
pub struct SpacingOutcome {
    pub page: String,
    pub gap_px: f64,
    pub dry_run: bool,
    pub fit: bool,
    pub header_bottom_y: f64,
    pub visuals_adjusted: usize,
    pub overflow_skipped: usize,
    pub modified_files: Vec<String>,
}

/// Structure-aware uniform spacing reflow:
/// - Skips decorative backdrop shapes/images that sit behind data visuals
/// - Clusters rows by strict mutual vertical overlap (>= 50% of min height) with no horizontal overlap
/// - When `fit` is true, proportionally scales visual widths per row and row heights across the
///   available page canvas so visuals fill cleanly edge-to-edge with uniform `gap_px` margins/gaps.
/// - Refuses to push visuals off-canvas or write non-finite coordinates
pub fn space_page_visuals(
    report: &PbirReport,
    page_query: &str,
    gap_px: f64,
    dry_run: bool,
    fit: bool,
) -> Result<SpacingOutcome> {
    if !gap_px.is_finite() || !(2.0..=64.0).contains(&gap_px) {
        bail!("gap_px must be a finite number between 2 and 64");
    }
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;

    let mut header_bottom = 0.0f64;
    let mut body: Vec<&VisualInfo> = Vec::new();
    for v in &page.visuals {
        if v.is_group || v.is_hidden || v.parent_group_name.is_some() {
            continue;
        }
        let p = &v.position;
        if !p.x.is_finite() || !p.y.is_finite() || !p.width.is_finite() || !p.height.is_finite() || p.width <= 0.0 || p.height <= 0.0 {
            continue;
        }
        let is_header = p.y < 80.0
            && p.height <= 96.0
            && (p.width >= page.width * 0.55
                || matches!(v.visual_type.as_str(), "shape" | "textbox"));
        if is_header {
            header_bottom = header_bottom.max(p.y + p.height);
            continue;
        }
        // Skip decorative backdrop shapes/images that underlie higher-z data visuals
        if matches!(v.visual_type.as_str(), "shape" | "basicShape" | "image") {
            let is_backdrop = page.visuals.iter().any(|other| {
                other.id != v.id
                    && !other.is_group
                    && !other.is_hidden
                    && other.position.z > p.z
                    && rect_intersection_area(p, &other.position) > 100.0
            });
            if is_backdrop {
                continue;
            }
        }
        body.push(v);
    }

    body.sort_by(|a, b| a.position.y.total_cmp(&b.position.y).then_with(|| a.position.x.total_cmp(&b.position.x)));

    // Strict mutual vertical overlap (>= 50% of shorter visual) AND no horizontal collision inside a row
    let mut rows: Vec<Vec<&VisualInfo>> = Vec::new();
    for v in body {
        let placed = rows.iter_mut().find(|row| {
            let vert_matches = row.iter().all(|r| {
                let top = v.position.y.max(r.position.y);
                let bot = (v.position.y + v.position.height).min(r.position.y + r.position.height);
                let overlap_h = (bot - top).max(0.0);
                let min_h = v.position.height.min(r.position.height).max(1.0);
                overlap_h / min_h >= 0.50
            });
            let horiz_disjoint = row.iter().all(|r| {
                let left = v.position.x.max(r.position.x);
                let right = (v.position.x + v.position.width).min(r.position.x + r.position.width);
                right - left <= 2.0
            });
            vert_matches && horiz_disjoint
        });
        if let Some(row) = placed {
            row.push(v);
        } else {
            rows.push(vec![v]);
        }
    }

    let mut cur_y = if header_bottom > 0.0 {
        header_bottom + gap_px
    } else {
        gap_px
    };
    let mut modified_files = Vec::new();
    let mut adjusted = 0usize;
    let mut overflow_skipped = 0usize;

    if fit && !rows.is_empty() {
        let margin = gap_px;
        let avail_w = (page.width - 2.0 * margin).max(0.0);
        let row_count = rows.len();
        let total_v_gaps = ((row_count.saturating_sub(1)) as f64) * gap_px;
        let avail_h = (page.height - cur_y - margin - total_v_gaps).max(0.0);
        let orig_row_heights: Vec<f64> = rows
            .iter()
            .map(|r| r.iter().map(|v| v.position.height).fold(0.0f64, f64::max))
            .collect();
        let sum_row_h: f64 = orig_row_heights.iter().sum();

        for (r_idx, row) in rows.iter_mut().enumerate() {
            row.sort_by(|a, b| a.position.x.total_cmp(&b.position.x));
            let orig_rh = orig_row_heights[r_idx].max(1.0);
            let row_h = if avail_h > 0.0 && sum_row_h > 0.0 {
                if r_idx + 1 == row_count {
                    (((page.height - margin - cur_y) * 100.0).round() / 100.0).max(1.0)
                } else {
                    (((orig_rh / sum_row_h) * avail_h * 100.0).round() / 100.0).max(1.0)
                }
            } else {
                orig_rh
            };

            let n = row.len();
            let row_avail_w = (avail_w - ((n.saturating_sub(1)) as f64) * gap_px).max(0.0);
            let sum_w: f64 = row.iter().map(|v| v.position.width).sum();
            let mut cur_x = margin;

            for (v_idx, v) in row.iter().enumerate() {
                let nx = ((cur_x * 100.0).round() / 100.0).max(0.0);
                let ny = ((cur_y * 100.0).round() / 100.0).max(0.0);
                let nw = if row_avail_w > 0.0 && sum_w > 0.0 {
                    if v_idx + 1 == n {
                        (((page.width - margin - nx) * 100.0).round() / 100.0).max(1.0)
                    } else {
                        (((v.position.width / sum_w) * row_avail_w * 100.0).round() / 100.0).max(1.0)
                    }
                } else {
                    v.position.width
                };
                let nh = if (orig_rh - v.position.height).abs() <= orig_rh * 0.05 {
                    row_h
                } else {
                    (((v.position.height / orig_rh) * row_h * 100.0).round() / 100.0).max(1.0)
                };

                if (nx - v.position.x).abs() > 0.5
                    || (ny - v.position.y).abs() > 0.5
                    || (nw - v.position.width).abs() > 0.5
                    || (nh - v.position.height).abs() > 0.5
                {
                    adjusted += 1;
                    modified_files.push(v.file.rel_path.clone());
                    if !dry_run {
                        let mut val = v.file.value.clone();
                        if let Some(pos) = val.get_mut("position").and_then(|p| p.as_object_mut()) {
                            pos.insert("x".into(), crate::edit::json_coord(nx));
                            pos.insert("y".into(), crate::edit::json_coord(ny));
                            pos.insert("width".into(), crate::edit::json_coord(nw));
                            pos.insert("height".into(), crate::edit::json_coord(nh));
                        }
                        write_json_atomic(&report.root_dir, &v.file.path, &val, v.file.meta)?;
                    }
                }
                cur_x = nx + nw + gap_px;
            }
            cur_y = ((cur_y + row_h + gap_px) * 100.0).round() / 100.0;
        }
    } else {
        for row in &mut rows {
            row.sort_by(|a, b| a.position.x.total_cmp(&b.position.x));
            let row_left = row[0].position.x.max(gap_px);
            let mut cur_x = row_left;
            let mut max_h = 0.0f64;
            for v in row.iter() {
                let nx = ((cur_x * 100.0).round() / 100.0).max(0.0);
                let ny = ((cur_y * 100.0).round() / 100.0).max(0.0);
                if nx + v.position.width > page.width + 2.0 || ny + v.position.height > page.height + 2.0 {
                    overflow_skipped += 1;
                    cur_x += v.position.width + gap_px;
                    max_h = max_h.max(v.position.height);
                    continue;
                }
                if (nx - v.position.x).abs() > 0.5 || (ny - v.position.y).abs() > 0.5 {
                    adjusted += 1;
                    modified_files.push(v.file.rel_path.clone());
                    if !dry_run {
                        let mut val = v.file.value.clone();
                        if let Some(pos) = val.get_mut("position").and_then(|p| p.as_object_mut()) {
                            pos.insert("x".into(), crate::edit::json_coord(nx));
                            pos.insert("y".into(), crate::edit::json_coord(ny));
                        }
                        write_json_atomic(&report.root_dir, &v.file.path, &val, v.file.meta)?;
                    }
                }
                cur_x += v.position.width + gap_px;
                max_h = max_h.max(v.position.height);
            }
            cur_y += max_h + gap_px;
        }
    }

    Ok(SpacingOutcome {
        page: page.display_name.clone(),
        gap_px,
        dry_run,
        fit,
        header_bottom_y: header_bottom,
        visuals_adjusted: adjusted,
        overflow_skipped,
        modified_files,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct BookmarkSwitchOutcome {
    pub bookmark_a_id: String,
    pub bookmark_b_id: String,
    pub modified_files: Vec<String>,
}

/// Atomically create a 2-state bookmark view-switch swapping visibility of `visual_a` and `visual_b`
/// (supports both regular visuals and `visualGroup` containers, with `applyOnlyToTargetVisuals: true`).
pub fn create_bookmark_switch(
    report: &PbirReport,
    page_query: &str,
    visual_a_id: &str,
    visual_b_id: &str,
    label_a: &str,
    label_b: &str,
) -> Result<BookmarkSwitchOutcome> {
    if visual_a_id == visual_b_id {
        bail!("visual_a and visual_b must be two distinct visual IDs");
    }
    if label_a.trim().is_empty() || label_b.trim().is_empty() {
        bail!("Bookmark labels must be non-empty");
    }
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let vis_a = page
        .visuals
        .iter()
        .find(|v| v.id == visual_a_id)
        .ok_or_else(|| anyhow!("Visual '{}' not found on page '{}'", visual_a_id, page.display_name))?;
    let vis_b = page
        .visuals
        .iter()
        .find(|v| v.id == visual_b_id)
        .ok_or_else(|| anyhow!("Visual '{}' not found on page '{}'", visual_b_id, page.display_name))?;

    let bm_a = generate_pbir_id(&format!("bm:{}:{label_a}", page.id));
    let bm_b = generate_pbir_id(&format!("bm:{}:{label_b}", page.id));
    let bm_dir = report.report_dir.join("definition").join("bookmarks");
    let meta = report
        .bookmarks_meta
        .as_ref()
        .map(|m| m.meta)
        .unwrap_or(page.file.meta);

    let make_bm = |id: &str, name: &str, hidden_vis: &VisualInfo| {
        let section_state = if hidden_vis.is_group {
            json!({
                "visualContainerGroups": {
                    hidden_vis.id.clone(): { "isHidden": true }
                }
            })
        } else {
            json!({
                "visualContainers": {
                    hidden_vis.id.clone(): { "singleVisual": { "display": { "mode": "hidden" } } }
                }
            })
        };
        json!({
            "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/bookmark/2.1.0/schema.json",
            "displayName": name,
            "name": id,
            "options": {
                "applyOnlyToTargetVisuals": true,
                "targetVisualNames": [visual_a_id, visual_b_id],
                "suppressData": true,
                "suppressActiveSection": true
            },
            "explorationState": {
                "version": "1.3",
                "activeSection": page.id,
                "sections": {
                    page.id.clone(): section_state
                }
            }
        })
    };

    let path_a = bm_dir.join(format!("{bm_a}.bookmark.json"));
    let path_b = bm_dir.join(format!("{bm_b}.bookmark.json"));
    write_json_atomic(&report.root_dir, &path_a, &make_bm(&bm_a, label_a, vis_b), meta)?;
    write_json_atomic(&report.root_dir, &path_b, &make_bm(&bm_b, label_b, vis_a), meta)?;

    let idx_path = bm_dir.join("bookmarks.json");
    let mut idx_val = report
        .bookmarks_meta
        .as_ref()
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/bookmarksMetadata/1.0.0/schema.json",
                "items": []
            })
        });
    let items = idx_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("bookmarks.json is not an object"))?
        .entry("items")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("bookmarks.json items is not an array"))?;
    items.push(json!({ "name": bm_a }));
    items.push(json!({ "name": bm_b }));
    write_json_atomic(&report.root_dir, &idx_path, &idx_val, meta)?;

    let to_rel = |p: &Path| {
        p.strip_prefix(&report.root_dir)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };

    Ok(BookmarkSwitchOutcome {
        bookmark_a_id: bm_a,
        bookmark_b_id: bm_b,
        modified_files: vec![to_rel(&path_a), to_rel(&path_b), to_rel(&idx_path)],
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blueprint {
    pub name: String,
    pub page_width: f64,
    pub page_height: f64,
    pub visuals: Vec<Value>,
}

/// Save a page (or selected visual IDs) as a portable JSON blueprint cleanly (symlink-safe, no relative double-join).
pub fn save_blueprint(
    report: &PbirReport,
    page_query: &str,
    visual_ids: Option<&[String]>,
    name: &str,
    output_path: &Path,
) -> Result<String> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let selected: Vec<Value> = page
        .visuals
        .iter()
        .filter(|v| {
            !v.is_group && visual_ids.is_none_or(|ids| ids.iter().any(|id| id == &v.id))
        })
        .map(|v| {
            let mut cloned = v.file.value.clone();
            if let Some(m) = cloned.as_object_mut() {
                m.remove("name");
                m.remove("parentGroupName");
            }
            cloned
        })
        .collect();
    if selected.is_empty() {
        bail!("No matching visuals found to save into blueprint");
    }
    let bp = Blueprint {
        name: name.to_string(),
        page_width: page.width,
        page_height: page.height,
        visuals: selected,
    };
    let mut json_str = serde_json::to_string_pretty(&bp)?;
    json_str.push('\n');
    let saved = write_user_output_atomic(output_path, &json_str, FileMeta::default())?;
    Ok(saved.display().to_string())
}

/// Stamp a saved JSON blueprint onto an existing target page with fresh 20-char PBIR IDs.
pub fn apply_blueprint(
    report: &PbirReport,
    page_query: &str,
    blueprint_path: &Path,
) -> Result<Vec<String>> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let (txt, _) = read_user_file_safe(blueprint_path, MAX_TEXT_FILE_BYTES)?;
    let bp: Blueprint = serde_json::from_str(&txt)?;
    if bp.visuals.len() > MAX_BLUEPRINT_VISUALS {
        bail!(
            "Blueprint contains {} visuals, exceeding limit of {MAX_BLUEPRINT_VISUALS}",
            bp.visuals.len()
        );
    }
    let page_dir = page
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid page path"))?;

    let mut created = Vec::new();
    for (idx, mut vval) in bp.visuals.into_iter().enumerate() {
        let Some(m) = vval.as_object_mut() else {
            bail!("Blueprint visual[{idx}] is not a JSON object");
        };
        let vid = generate_pbir_id(&format!("bp:{}:{}:{idx}", bp.name, page.id));
        m.insert("name".into(), json!(vid));
        m.remove("parentGroupName");
        let vpath = page_dir.join("visuals").join(&vid).join("visual.json");
        write_json_atomic(&report.root_dir, &vpath, &vval, page.file.meta)?;
        created.push(
            vpath
                .strip_prefix(&report.root_dir)
                .unwrap_or(&vpath)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }
    Ok(created)
}
