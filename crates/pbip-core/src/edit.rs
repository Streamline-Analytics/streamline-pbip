use crate::fs_safe::{
    MAX_TEXT_FILE_BYTES, generate_pbir_id, read_text_confined, write_json_atomic, write_text_atomic,
};
use crate::lint::is_info_page_name;
use crate::pbir::{PbirReport, VisualPosition, quote_pbir_literal};
use crate::templates::{
    NewVisualSpec, build_page_json, build_paragraphs, build_visual_template, theme_from_report_json,
};
use crate::tmdl::TmdlModel;
use anyhow::{Result, anyhow, bail};
use chrono::Local;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize)]
pub struct EditOutcome {
    pub modified_files: Vec<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_id: Option<String>,
}

fn validate_hex_color(hex: &str) -> Result<String> {
    let t = hex.trim();
    if !t.starts_with('#')
        || !(t.len() == 7 || t.len() == 9)
        || !t[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        bail!("Invalid hex colour {hex:?} (expected #RRGGBB or #RRGGBBAA)");
    }
    Ok(t.to_ascii_uppercase())
}

fn require_finite(val: f64, name: &str) -> Result<f64> {
    if !val.is_finite() {
        bail!("{name} must be a finite number");
    }
    Ok(val)
}

fn require_positive_finite(val: f64, name: &str) -> Result<f64> {
    if !val.is_finite() || val <= 0.0 {
        bail!("{name} must be a finite number > 0");
    }
    Ok(val)
}

/// Safely obtain or create `parent[container_key][slot_key][0]["properties"]` as a mutable JSON object
/// without panicking on unexpected shapes and without wiping sibling formatting properties.
fn ensure_slot_properties<'a>(
    parent: &'a mut Map<String, Value>,
    container_key: &str,
    slot_key: &str,
) -> Result<&'a mut Map<String, Value>> {
    let container = parent
        .entry(container_key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("{container_key} is not a JSON object"))?;
    let arr = container
        .entry(slot_key)
        .or_insert_with(|| json!([{ "properties": {} }]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("{container_key}.{slot_key} is not a JSON array"))?;
    if arr.is_empty() {
        arr.push(json!({ "properties": {} }));
    }
    let first = arr[0]
        .as_object_mut()
        .ok_or_else(|| anyhow!("{container_key}.{slot_key}[0] is not a JSON object"))?;
    first
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("{container_key}.{slot_key}[0].properties is not a JSON object"))
}

pub fn move_resize_visual(
    report: &PbirReport,
    page_hint: Option<&str>,
    visual_query: &str,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    z: Option<f64>,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_hint, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let mut val = vis.file.value.clone();
    let pos = val
        .get_mut("position")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("Visual '{}' missing 'position' object", vis.id))?;
    if let Some(v) = x {
        pos.insert("x".into(), json!(require_finite(v, "x")?));
    }
    if let Some(v) = y {
        pos.insert("y".into(), json!(require_finite(v, "y")?));
    }
    if let Some(v) = width {
        pos.insert("width".into(), json!(require_positive_finite(v, "width")?));
    }
    if let Some(v) = height {
        pos.insert("height".into(), json!(require_positive_finite(v, "height")?));
    }
    if let Some(v) = z {
        pos.insert("z".into(), json!(require_finite(v, "z")?));
    }
    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!("Updated position of visual '{}' on '{}'", vis.id, vis.page_display_name),
        created_id: None,
    })
}

pub fn align_visuals(
    report: &PbirReport,
    page_query: &str,
    visual_ids: &[String],
    mode: &str,
) -> Result<EditOutcome> {
    let mut seen = HashSet::new();
    for id in visual_ids {
        if !seen.insert(id.as_str()) {
            bail!("Duplicate visual ID in align list: {id:?}");
        }
    }
    if visual_ids.len() < 2 {
        bail!("Need at least 2 distinct visual IDs to align/distribute");
    }
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;

    let mut targets = Vec::new();
    for id in visual_ids {
        let v = page
            .visuals
            .iter()
            .find(|v| v.id == *id)
            .ok_or_else(|| anyhow!("Visual '{}' not found on page '{}'", id, page.display_name))?;
        targets.push(v);
    }

    let mut new_coords: Vec<(f64, f64)> = targets.iter().map(|v| (v.position.x, v.position.y)).collect();
    match mode {
        "left" => {
            let min_x = targets.iter().map(|v| v.position.x).fold(f64::INFINITY, f64::min);
            for c in &mut new_coords {
                c.0 = min_x;
            }
        }
        "right" => {
            let max_r = targets
                .iter()
                .map(|v| v.position.x + v.position.width)
                .fold(f64::NEG_INFINITY, f64::max);
            for (c, v) in new_coords.iter_mut().zip(targets.iter()) {
                c.0 = max_r - v.position.width;
            }
        }
        "top" => {
            let min_y = targets.iter().map(|v| v.position.y).fold(f64::INFINITY, f64::min);
            for c in &mut new_coords {
                c.1 = min_y;
            }
        }
        "bottom" => {
            let max_b = targets
                .iter()
                .map(|v| v.position.y + v.position.height)
                .fold(f64::NEG_INFINITY, f64::max);
            for (c, v) in new_coords.iter_mut().zip(targets.iter()) {
                c.1 = max_b - v.position.height;
            }
        }
        "distribute_h" => {
            let mut order: Vec<usize> = (0..targets.len()).collect();
            order.sort_by(|&a, &b| targets[a].position.x.total_cmp(&targets[b].position.x));
            let left = targets[order[0]].position.x;
            let right = targets
                .iter()
                .map(|v| v.position.x + v.position.width)
                .fold(f64::NEG_INFINITY, f64::max);
            let sum_w: f64 = order.iter().map(|&i| targets[i].position.width).sum();
            let gap = ((right - left - sum_w) / ((order.len() - 1) as f64)).max(0.0);
            let mut cur_x = left;
            for &idx in &order {
                new_coords[idx].0 = (cur_x * 100.0).round() / 100.0;
                cur_x += targets[idx].position.width + gap;
            }
        }
        "distribute_v" => {
            let mut order: Vec<usize> = (0..targets.len()).collect();
            order.sort_by(|&a, &b| targets[a].position.y.total_cmp(&targets[b].position.y));
            let top = targets[order[0]].position.y;
            let bottom = targets
                .iter()
                .map(|v| v.position.y + v.position.height)
                .fold(f64::NEG_INFINITY, f64::max);
            let sum_h: f64 = order.iter().map(|&i| targets[i].position.height).sum();
            let gap = ((bottom - top - sum_h) / ((order.len() - 1) as f64)).max(0.0);
            let mut cur_y = top;
            for &idx in &order {
                new_coords[idx].1 = (cur_y * 100.0).round() / 100.0;
                cur_y += targets[idx].position.height + gap;
            }
        }
        other => bail!("Invalid align mode {other:?} (expected left|right|top|bottom|distribute_h|distribute_v)"),
    }

    let mut modified = Vec::new();
    for (v, (nx, ny)) in targets.iter().zip(new_coords) {
        let mut val = v.file.value.clone();
        if let Some(pos) = val.get_mut("position").and_then(|p| p.as_object_mut()) {
            pos.insert("x".into(), json!(nx));
            pos.insert("y".into(), json!(ny));
        }
        write_json_atomic(&report.root_dir, &v.file.path, &val, v.file.meta)?;
        modified.push(v.file.rel_path.clone());
    }

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Aligned {} visuals ({mode}) on '{}'", targets.len(), page.display_name),
        created_id: None,
    })
}

/// Set a visual's container title while preserving sibling title formatting (`fontColor`, `fontSize`, etc.).
pub fn set_visual_title(
    report: &PbirReport,
    page_hint: Option<&str>,
    visual_query: &str,
    title: &str,
    show: bool,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_hint, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let mut val = vis.file.value.clone();
    let vobj = val
        .pointer_mut("/visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("Visual '{}' has no 'visual' object", vis.id))?;
    let props = ensure_slot_properties(vobj, "visualContainerObjects", "title")?;
    props.insert("show".into(), json!({ "expr": { "Literal": { "Value": if show { "true" } else { "false" } } } }));
    props.insert("text".into(), json!({ "expr": { "Literal": { "Value": quote_pbir_literal(title) } } }));

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!("Set title of '{}' to {:?}", vis.id, title),
        created_id: None,
    })
}

/// Merge visual container background/border properties cleanly without wiping sibling settings.
pub fn set_visual_style(
    report: &PbirReport,
    page_hint: Option<&str>,
    visual_query: &str,
    bg_hex: Option<&str>,
    border_hex: Option<&str>,
    border_radius: Option<f64>,
) -> Result<EditOutcome> {
    if let Some(rad) = border_radius {
        if !rad.is_finite() || rad < 0.0 {
            bail!("border_radius must be a finite number >= 0");
        }
    }
    let vis = report
        .find_visual(page_hint, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let mut val = vis.file.value.clone();
    let vobj = val
        .pointer_mut("/visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("Visual '{}' has no 'visual' object", vis.id))?;

    if let Some(hex) = bg_hex {
        let c = validate_hex_color(hex)?;
        let props = ensure_slot_properties(vobj, "visualContainerObjects", "background")?;
        props.insert("show".into(), json!({ "expr": { "Literal": { "Value": "true" } } }));
        props.insert(
            "color".into(),
            json!({ "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&c) } } } } }),
        );
        props
            .entry("transparency")
            .or_insert_with(|| json!({ "expr": { "Literal": { "Value": "0D" } } }));
    }
    if border_hex.is_some() || border_radius.is_some() {
        let props = ensure_slot_properties(vobj, "visualContainerObjects", "border")?;
        props.insert("show".into(), json!({ "expr": { "Literal": { "Value": "true" } } }));
        if let Some(hex) = border_hex {
            let c = validate_hex_color(hex)?;
            props.insert(
                "color".into(),
                json!({ "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&c) } } } } }),
            );
        }
        if let Some(rad) = border_radius {
            props.insert(
                "radius".into(),
                json!({ "expr": { "Literal": { "Value": format!("{rad}D") } } }),
            );
        }
    }

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!("Updated style of visual '{}'", vis.id),
        created_id: None,
    })
}

/// Set textbox body text cleanly while preserving sibling `objects.general` properties.
pub fn set_textbox_text(
    report: &PbirReport,
    page_hint: Option<&str>,
    visual_query: &str,
    body: &str,
    bold_colon_prefix: bool,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_hint, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    if vis.visual_type != "textbox" {
        bail!("Visual '{}' is '{}', not a textbox", vis.id, vis.visual_type);
    }
    let mut val = vis.file.value.clone();
    let vobj = val
        .pointer_mut("/visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("Missing visual object"))?;
    let props = ensure_slot_properties(vobj, "objects", "general")?;
    props.insert("paragraphs".into(), build_paragraphs(body, bold_colon_prefix));

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!("Updated textbox '{}' paragraphs", vis.id),
        created_id: None,
    })
}

/// Set solid page canvas background colour (merging cleanly without wiping sibling page background properties).
pub fn set_page_background(
    report: &PbirReport,
    page_query: &str,
    hex_color: &str,
    transparency: f64,
) -> Result<EditOutcome> {
    if !transparency.is_finite() || !(0.0..=100.0).contains(&transparency) {
        bail!("transparency must be a finite number between 0 and 100");
    }
    let c = validate_hex_color(hex_color)?;
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut val = page.file.value.clone();
    let pobj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?;
    let props = ensure_slot_properties(pobj, "objects", "background")?;
    props.insert(
        "color".into(),
        json!({ "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&c) } } } } }),
    );
    props.insert(
        "transparency".into(),
        json!({ "expr": { "Literal": { "Value": format!("{transparency}D") } } }),
    );
    write_json_atomic(&report.root_dir, &page.file.path, &val, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary: format!("Set canvas background of '{}' to {c}", page.display_name),
        created_id: None,
    })
}

pub fn create_page(
    report: &PbirReport,
    display_name: &str,
    width: f64,
    height: f64,
    bg_hex: Option<&str>,
) -> Result<EditOutcome> {
    require_positive_finite(width, "width")?;
    require_positive_finite(height, "height")?;
    let clean_bg = match bg_hex {
        Some(h) => Some(validate_hex_color(h)?),
        None => None,
    };
    let page_id = generate_pbir_id(&format!("page:{display_name}"));
    let meta = report.pages_meta.as_ref().map(|m| m.meta).unwrap_or_default();
    let pages_dir = report.report_dir.join("definition").join("pages");
    let page_path = pages_dir.join(&page_id).join("page.json");
    let page_val = build_page_json(
        &page_id,
        display_name,
        width,
        height,
        clean_bg.as_deref(),
        report.inherited_page_schema(),
    );
    write_json_atomic(&report.root_dir, &page_path, &page_val, meta)?;

    let mut modified = vec![
        page_path
            .strip_prefix(&report.root_dir)
            .unwrap_or(&page_path)
            .to_string_lossy()
            .replace('\\', "/"),
    ];

    let pages_meta_path = pages_dir.join("pages.json");
    let mut pm_val = report
        .pages_meta
        .as_ref()
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/pagesMetadata/1.1.0/schema.json",
                "pageOrder": [],
                "activePageName": page_id
            })
        });
    let pm_obj = pm_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("pages.json is not a JSON object"))?;
    let order = pm_obj
        .entry("pageOrder")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("pages.json pageOrder is not a JSON array"))?;
    order.push(json!(page_id));
    write_json_atomic(&report.root_dir, &pages_meta_path, &pm_val, meta)?;
    modified.push(
        pages_meta_path
            .strip_prefix(&report.root_dir)
            .unwrap_or(&pages_meta_path)
            .to_string_lossy()
            .replace('\\', "/"),
    );

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Created page '{}' (id={page_id})", display_name),
        created_id: Some(page_id),
    })
}

pub fn rename_page(report: &PbirReport, page_query: &str, new_display_name: &str) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut val = page.file.value.clone();
    let pobj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?;
    pobj.insert("displayName".into(), json!(new_display_name));
    write_json_atomic(&report.root_dir, &page.file.path, &val, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary: format!("Renamed page '{}' -> '{}'", page.display_name, new_display_name),
        created_id: None,
    })
}

pub fn create_visual(
    report: &PbirReport,
    page_query: &str,
    visual_type: &str,
    position: VisualPosition,
    title: Option<&str>,
    entity: Option<&str>,
    property: Option<&str>,
    is_measure: bool,
    text_body: Option<&str>,
) -> Result<EditOutcome> {
    require_finite(position.x, "x")?;
    require_finite(position.y, "y")?;
    require_finite(position.z, "z")?;
    require_positive_finite(position.width, "width")?;
    require_positive_finite(position.height, "height")?;

    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let vid = generate_pbir_id(&format!("visual:{}:{visual_type}", page.id));
    let spec = NewVisualSpec {
        id: &vid,
        visual_type,
        schema_url: report.inherited_visual_schema(),
        position,
        title,
        entity,
        property,
        is_measure,
        text_body,
    };
    let val = build_visual_template(&spec)?;
    let page_dir = page
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid page path"))?;
    let vpath = page_dir.join("visuals").join(&vid).join("visual.json");
    write_json_atomic(&report.root_dir, &vpath, &val, page.file.meta)?;
    let rel = vpath
        .strip_prefix(&report.root_dir)
        .unwrap_or(&vpath)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![rel],
        summary: format!("Created {visual_type} '{}' on page '{}'", vid, page.display_name),
        created_id: Some(vid),
    })
}

fn is_color_property_key(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    l == "color" || l.ends_with("color") || l == "fill" || l == "background" || l == "foreground"
}

/// Strictly role-aware hex colour remapper across pages and visuals (CRLF-safe).
/// Only modifies colour-bearing properties (`color`, `fillColor`, `fontColor`, `borderColor`, `textStyle.color`),
/// and when `role_filter` is set, only touches properties under that exact object/container role.
pub fn recolour_hex(
    report: &PbirReport,
    mapping: &HashMap<String, String>,
    role_filter: Option<&str>,
) -> Result<EditOutcome> {
    let mut norm_map = HashMap::new();
    for (k, v) in mapping {
        norm_map.insert(validate_hex_color(k)?, validate_hex_color(v)?);
    }

    let mut modified = Vec::new();
    let mut total_replacements = 0usize;

    for page in &report.pages {
        let mut pval = page.file.value.clone();
        let mut count = 0usize;
        remap_colors_recursive(&mut pval, false, None, false, &norm_map, role_filter, &mut count);
        if count > 0 {
            write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
            modified.push(page.file.rel_path.clone());
            total_replacements += count;
        }
        for vis in &page.visuals {
            let mut vval = vis.file.value.clone();
            let mut vcount = 0usize;
            remap_colors_recursive(&mut vval, false, None, false, &norm_map, role_filter, &mut vcount);
            if vcount > 0 {
                write_json_atomic(&report.root_dir, &vis.file.path, &vval, vis.file.meta)?;
                modified.push(vis.file.rel_path.clone());
                total_replacements += vcount;
            }
        }
    }

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Remapped {total_replacements} colour literal(s) across report"),
        created_id: None,
    })
}

fn remap_colors_recursive(
    val: &mut Value,
    in_objects_root: bool,
    active_role: Option<&str>,
    in_color_prop: bool,
    map: &HashMap<String, String>,
    role_filter: Option<&str>,
    count: &mut usize,
) {
    match val {
        Value::Object(obj) => {
            // Handle bare hex in textbox `textStyle.color`
            if let Some(Value::String(s)) = obj.get_mut("color") {
                if role_filter.is_none_or(|rf| active_role.is_some_and(|r| r.eq_ignore_ascii_case(rf))) {
                    let upper = s.trim().to_ascii_uppercase();
                    if let Some(new_hex) = map.get(&upper) {
                        *s = new_hex.clone();
                        *count += 1;
                    }
                }
            }
            if in_color_prop {
                if let Some(lit) = obj.get_mut("Literal").and_then(|v| v.as_object_mut()) {
                    if let Some(Value::String(s)) = lit.get_mut("Value") {
                        let role_ok = role_filter
                            .is_none_or(|rf| active_role.is_some_and(|r| r.eq_ignore_ascii_case(rf)));
                        let trimmed = s.trim();
                        if role_ok
                            && trimmed.len() >= 9
                            && trimmed.starts_with('\'')
                            && trimmed.ends_with('\'')
                        {
                            let inner = trimmed[1..trimmed.len() - 1].to_ascii_uppercase();
                            if let Some(new_hex) = map.get(&inner) {
                                *s = quote_pbir_literal(new_hex);
                                *count += 1;
                            }
                        }
                    }
                }
            }
            let keys: Vec<String> = obj.keys().cloned().collect();
            for k in keys {
                let next_in_objects = k == "objects" || k == "visualContainerObjects";
                let next_role = if in_objects_root { Some(k.as_str()) } else { active_role };
                let next_in_color = in_color_prop || is_color_property_key(&k);
                if let Some(child) = obj.get_mut(&k) {
                    remap_colors_recursive(
                        child,
                        next_in_objects,
                        next_role,
                        next_in_color,
                        map,
                        role_filter,
                        count,
                    );
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                remap_colors_recursive(item, false, active_role, in_color_prop, map, role_filter, count);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseOutcome {
    pub version: String,
    pub info_page_found: bool,
    pub info_page_created: bool,
    pub tmdl_version_updated: bool,
    pub release_notes_updated: bool,
    pub modified_files: Vec<String>,
    pub message: String,
}

/// Atomic release version bumper:
/// 1. Updates the `Version` / `Report Version` TMDL measure (strictly confined inside `report.root_dir`,
///    and strictly bounded to that measure's own expression lines).
/// 2. Updates the Release Notes textbox on the Report Information page (inheriting sibling `textStyle` & bullet prefix).
/// 3. If no Report Information page exists, explicitly notifies the user — or scaffolds the clean
///    default Streamline Report Information page when `init_info_page` is true.
pub fn bump_release(
    report: &PbirReport,
    model: Option<&TmdlModel>,
    new_version: &str,
    note: &str,
    init_info_page: bool,
) -> Result<ReleaseOutcome> {
    static STRICT_VER: OnceLock<Regex> = OnceLock::new();
    let strict_re = STRICT_VER.get_or_init(|| Regex::new(r"^\d+\.\d+(?:\.\d+)?$").unwrap());
    let clean_ver = new_version.trim().trim_start_matches(['v', 'V']);
    if !strict_re.is_match(clean_ver) {
        bail!("Invalid version {new_version:?} (expected semver like 1.2.0 or 3.10)");
    }
    let display_ver = format!("v{clean_ver}");
    let today = Local::now().format("%Y-%m-%d").to_string();

    let mut modified = Vec::new();
    let mut tmdl_updated = false;
    let mut notes_updated = false;

    // 1. Update TMDL `Version` measure if present (strictly confined inside report.root_dir)
    if let Some(m) = model {
        if let Some(meas) = m
            .find_measure_anywhere("Version")
            .or_else(|| m.find_measure_anywhere("Report Version"))
        {
            if let Some(tbl) = m.tables.iter().find(|t| t.name == meas.table) {
                let (text, meta) = read_text_confined(&report.root_dir, &tbl.file, MAX_TEXT_FILE_BYTES)?;
                let ver_re = Regex::new(r#""[vV]?\d+\.\d+(?:\.\d+)?""#)?;
                let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
                let start = meas.line.saturating_sub(1);
                if start < lines.len() {
                    let decl_indent = lines[start]
                        .bytes()
                        .take_while(|&b| b == b'\t' || b == b' ')
                        .count();
                    for (offset, line) in lines[start..].iter_mut().enumerate() {
                        if offset > 0 {
                            let tr = line.trim();
                            let ind = line.bytes().take_while(|&b| b == b'\t' || b == b' ').count();
                            if !tr.is_empty()
                                && (ind <= decl_indent
                                    || tr.starts_with("formatString:")
                                    || tr.starts_with("lineageTag:")
                                    || tr.starts_with("annotation ")
                                    || tr.starts_with("displayFolder:"))
                            {
                                break;
                            }
                        }
                        if ver_re.is_match(line) {
                            *line = ver_re.replace(line, format!("\"{display_ver}\"")).to_string();
                            tmdl_updated = true;
                            break;
                        }
                    }
                }
                if tmdl_updated {
                    let mut out = lines.join("\n");
                    if text.ends_with('\n') {
                        out.push('\n');
                    }
                    write_text_atomic(&report.root_dir, &tbl.file, &out, meta)?;
                    modified.push(tbl.rel_path.clone());
                }
            }
        }
    }

    // 2. Check for Report Information page
    let existing_info = report.pages.iter().find(|p| is_info_page_name(&p.display_name));
    if let Some(ip) = existing_info {
        for vis in &ip.visuals {
            if vis.visual_type != "textbox" {
                continue;
            }
            let mut val = vis.file.value.clone();
            let Some(paras) = val
                .pointer_mut("/visual/objects/general/0/properties/paragraphs")
                .and_then(|v| v.as_array_mut())
            else {
                continue;
            };
            let joined: String = paras
                .iter()
                .filter_map(|p| p.get("textRuns").and_then(|v| v.as_array()))
                .flat_map(|rs| rs.iter().filter_map(|r| r.get("value").and_then(|v| v.as_str())))
                .collect::<Vec<_>>()
                .join("\n");
            let is_release_notes = joined.to_ascii_lowercase().contains("release notes")
                || vis
                    .title
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains("release notes"));
            if !is_release_notes {
                continue;
            }

            let insert_at = if paras.len() > 1 { 1 } else { paras.len() };
            // Clone sibling entry style & bullet prefix if available
            let sibling_style = paras
                .get(insert_at)
                .and_then(|p| p.pointer("/textRuns/0/textStyle"))
                .cloned();
            let sibling_uses_bullet = paras
                .get(insert_at)
                .and_then(|p| p.pointer("/textRuns/0/value").and_then(|v| v.as_str()))
                .is_some_and(|s| s.trim_start().starts_with('•'));
            let mut lead_style = sibling_style.clone().unwrap_or_else(|| json!({}));
            if let Some(m) = lead_style.as_object_mut() {
                m.insert("fontWeight".into(), json!("bold"));
            }
            let mut body_run = json!({ "value": note });
            if let Some(mut bs) = sibling_style {
                if let Some(m) = bs.as_object_mut() {
                    m.remove("fontWeight");
                }
                if !bs.as_object().is_none_or(|m| m.is_empty()) {
                    body_run["textStyle"] = bs;
                }
            }
            let prefix = if sibling_uses_bullet { "• " } else { "" };
            let entry = json!({
                "textRuns": [
                    {
                        "value": format!("{prefix}{display_ver} ({today}): "),
                        "textStyle": lead_style
                    },
                    body_run
                ]
            });
            paras.insert(insert_at, entry);
            write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
            modified.push(vis.file.rel_path.clone());
            notes_updated = true;
            break;
        }

        return Ok(ReleaseOutcome {
            version: display_ver.clone(),
            info_page_found: true,
            info_page_created: false,
            tmdl_version_updated: tmdl_updated,
            release_notes_updated: notes_updated,
            modified_files: modified,
            message: format!(
                "Bumped release to {display_ver} (TMDL measure updated={tmdl_updated}, Release Notes updated={notes_updated})."
            ),
        });
    }

    // 3. No Report Information page exists
    if !init_info_page {
        return Ok(ReleaseOutcome {
            version: display_ver.clone(),
            info_page_found: false,
            info_page_created: false,
            tmdl_version_updated: tmdl_updated,
            release_notes_updated: false,
            modified_files: modified,
            message: format!(
                "No Report Information page found in this PBIP report. TMDL Version updated={tmdl_updated}. Pass `--init-info-page` to scaffold the clean default Report Information page (customizable via your report theme or blueprint)."
            ),
        });
    }

    let theme = theme_from_report_json(report.themes.first().map(|t| &t.value));
    let created = create_page(report, "Report Information", 1280.0, 720.0, Some(&theme.canvas_bg))?;
    let page_id = created.created_id.clone().unwrap();
    modified.extend(created.modified_files);

    let meta = report.pages_meta.as_ref().map(|m| m.meta).unwrap_or_default();
    let page_dir: PathBuf = report
        .report_dir
        .join("definition")
        .join("pages")
        .join(&page_id);

    let non_hidden_pages: Vec<String> = report
        .pages
        .iter()
        .filter(|p| p.visibility.as_deref() != Some("HiddenInViewMode"))
        .map(|p| format!("• {}", p.display_name))
        .collect();
    let about_text = format!(
        "About This Report\nVersion: {display_ver} ({today})\nPages:\n{}",
        if non_hidden_pages.is_empty() {
            "• (Overview)".to_string()
        } else {
            non_hidden_pages.join("\n")
        }
    );
    let release_text = format!("Release Notes\n{display_ver} ({today}): {note}");
    let defs_text = "Key Definitions & Data Sources\nRefresh Cadence: Configure in workspace settings\nOwner: Report Owner";

    let slots = [
        (
            "info-header",
            "textbox",
            VisualPosition { x: 24.0, y: 16.0, z: 1000.0, width: 1232.0, height: 64.0, tab_order: Some(0) },
            Some("Report Information"),
            format!("Report Information — {display_ver}"),
            false,
        ),
        (
            "info-about",
            "textbox",
            VisualPosition { x: 24.0, y: 96.0, z: 1100.0, width: 604.0, height: 290.0, tab_order: Some(1) },
            Some("About"),
            about_text,
            true,
        ),
        (
            "info-defs",
            "textbox",
            VisualPosition { x: 24.0, y: 402.0, z: 1200.0, width: 604.0, height: 294.0, tab_order: Some(2) },
            Some("Definitions"),
            defs_text.to_string(),
            true,
        ),
        (
            "info-release",
            "textbox",
            VisualPosition { x: 644.0, y: 96.0, z: 1300.0, width: 612.0, height: 600.0, tab_order: Some(3) },
            Some("Release Notes"),
            release_text,
            true,
        ),
    ];

    for (seed, vtype, pos, title, body, bold_prefix) in slots {
        let vid = generate_pbir_id(&format!("{page_id}:{seed}"));
        let mut vval = build_visual_template(&NewVisualSpec {
            id: &vid,
            visual_type: vtype,
            schema_url: report.inherited_visual_schema(),
            position: pos,
            title,
            entity: None,
            property: None,
            is_measure: false,
            text_body: Some(&body),
        })?;
        if bold_prefix {
            vval["visual"]["objects"]["general"][0]["properties"]["paragraphs"] =
                build_paragraphs(&body, true);
        }
        vval["visual"]["visualContainerObjects"]["background"] = json!([{
            "properties": {
                "show": { "expr": { "Literal": { "Value": "true" } } },
                "color": { "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&theme.card_bg) } } } } },
                "transparency": { "expr": { "Literal": { "Value": "0D" } } }
            }
        }]);
        vval["visual"]["visualContainerObjects"]["border"] = json!([{
            "properties": {
                "show": { "expr": { "Literal": { "Value": "true" } } },
                "color": { "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&theme.border_hex) } } } } },
                "radius": { "expr": { "Literal": { "Value": "8D" } } }
            }
        }]);
        let vpath = page_dir.join("visuals").join(&vid).join("visual.json");
        write_json_atomic(&report.root_dir, &vpath, &vval, meta)?;
        modified.push(
            vpath
                .strip_prefix(&report.root_dir)
                .unwrap_or(&vpath)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }

    Ok(ReleaseOutcome {
        version: display_ver.clone(),
        info_page_found: false,
        info_page_created: true,
        tmdl_version_updated: tmdl_updated,
        release_notes_updated: true,
        modified_files: modified,
        message: format!(
            "Scaffolded clean default 'Report Information' page (id={page_id}) at {display_ver} and added release notes."
        ),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ZOrderFix {
    pub file: String,
    pub page: String,
    pub visual: String,
    pub old_z: f64,
    pub new_z: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZOrderFixReport {
    pub check_only: bool,
    pub fixes: Vec<ZOrderFix>,
}

fn has_active_visual_link(val: &Value) -> bool {
    let Some(arr) = val
        .pointer("/visual/visualContainerObjects/visualLink")
        .and_then(|v| v.as_array())
    else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    arr.iter().any(|entry| {
        let show = entry
            .pointer("/properties/show/expr/Literal/Value")
            .and_then(|v| v.as_str());
        !matches!(show, Some("false"))
    })
}

/// Ensure every PBIR action/toggle button (`visualContainerObjects.visualLink`) sits above
/// every visible non-button visual it overlaps within the same coordinate frame (`parent_group_name`).
pub fn fix_toggle_zorder(report: &PbirReport, check_only: bool) -> Result<ZOrderFixReport> {
    let mut fixes = Vec::new();

    for page in &report.pages {
        let mut last_assigned_z: f64 = 0.0;
        for vis in &page.visuals {
            if vis.is_group || vis.is_hidden || !has_active_visual_link(&vis.file.value) {
                continue;
            }
            let mut max_overlap_z: Option<f64> = None;
            for other in &page.visuals {
                if other.id == vis.id
                    || other.is_hidden
                    || other.is_group
                    || other.parent_group_name != vis.parent_group_name
                {
                    continue;
                }
                if has_active_visual_link(&other.file.value) {
                    continue;
                }
                let overlaps = vis.position.x < other.position.x + other.position.width
                    && other.position.x < vis.position.x + vis.position.width
                    && vis.position.y < other.position.y + other.position.height
                    && other.position.y < vis.position.y + vis.position.height;
                if overlaps {
                    max_overlap_z = Some(match max_overlap_z {
                        Some(cur) => cur.max(other.position.z),
                        None => other.position.z,
                    });
                }
            }
            if let Some(top) = max_overlap_z {
                if vis.position.z <= top {
                    let new_z = (top.max(last_assigned_z) + 10.0).round();
                    last_assigned_z = new_z;
                    if !check_only {
                        let mut val = vis.file.value.clone();
                        val["position"]["z"] = json!(new_z as i64);
                        write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
                    }
                    fixes.push(ZOrderFix {
                        file: vis.file.rel_path.clone(),
                        page: page.display_name.clone(),
                        visual: vis.id.clone(),
                        old_z: vis.position.z,
                        new_z,
                    });
                }
            }
        }
    }

    Ok(ZOrderFixReport { check_only, fixes })
}
