use crate::fs_safe::{
    MAX_TEXT_FILE_BYTES, generate_pbir_id, read_text_confined, remove_dir_confined,
    write_json_atomic, write_text_atomic,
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

/// Serialize a finite coordinate cleanly: emit an integer JSON number when whole (e.g. `10`
/// instead of `10.0`) so diffs against Power BI Desktop saves stay minimal.
pub fn json_coord(v: f64) -> Value {
    if v.is_finite() && v.fract() == 0.0 && (-9_007_199_254_740_992.0..=9_007_199_254_740_992.0).contains(&v) {
        json!(v as i64)
    } else {
        json!(v)
    }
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
        pos.insert("x".into(), json_coord(require_finite(v, "x")?));
    }
    if let Some(v) = y {
        pos.insert("y".into(), json_coord(require_finite(v, "y")?));
    }
    if let Some(v) = width {
        pos.insert("width".into(), json_coord(require_positive_finite(v, "width")?));
    }
    if let Some(v) = height {
        pos.insert("height".into(), json_coord(require_positive_finite(v, "height")?));
    }
    if let Some(v) = z {
        pos.insert("z".into(), json_coord(require_finite(v, "z")?));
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
            pos.insert("x".into(), json_coord(nx));
            pos.insert("y".into(), json_coord(ny));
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
    let trimmed_ver = new_version.trim();
    let explicit_v = trimmed_ver.starts_with(['v', 'V']);
    let clean_ver = trimmed_ver.trim_start_matches(['v', 'V']);
    if !strict_re.is_match(clean_ver) {
        bail!("Invalid version {new_version:?} (expected semver like 1.2.0 or 3.10)");
    }

    // Detect whether this report's existing Version measure or Release Notes use a `v` prefix
    // (e.g. Northcott uses `"v3.44"`, while Vanguard uses `"1.13"` without a `v` prefix).
    let ver_re = Regex::new(r#""([vV]?)(\d+\.\d+(?:\.\d+)?)""#)?;
    let mut detected_v_prefix: Option<bool> = None;
    if let Some(m) = model {
        if let Some(meas) = m
            .find_measure_anywhere("Version")
            .or_else(|| m.find_measure_anywhere("Report Version"))
        {
            if let Some(tbl) = m.tables.iter().find(|t| t.name == meas.table) {
                if let Ok((text, _)) = read_text_confined(&report.root_dir, &tbl.file, MAX_TEXT_FILE_BYTES) {
                    let lines: Vec<&str> = text.lines().collect();
                    let start = meas.line.saturating_sub(1);
                    if start < lines.len() {
                        let decl_indent = lines[start]
                            .bytes()
                            .take_while(|&b| b == b'\t' || b == b' ')
                            .count();
                        for (offset, line) in lines[start..].iter().enumerate() {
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
                            if let Some(caps) = ver_re.captures(line) {
                                detected_v_prefix = Some(!caps[1].is_empty());
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    if detected_v_prefix.is_none() {
        let note_ver_re = Regex::new(r"(?:^|[\s•\-])([vV]?)(\d+\.\d+(?:\.\d+)?)\b")?;
        if let Some(ip) = report.pages.iter().find(|p| is_info_page_name(&p.display_name)) {
            'outer: for vis in &ip.visuals {
                if vis.visual_type != "textbox" {
                    continue;
                }
                if let Some(paras) = vis
                    .file
                    .value
                    .pointer("/visual/objects/general/0/properties/paragraphs")
                    .and_then(|v| v.as_array())
                {
                    for p in paras.iter().skip(1) {
                        if let Some(s) = p.pointer("/textRuns/0/value").and_then(|v| v.as_str()) {
                            if let Some(caps) = note_ver_re.captures(s) {
                                detected_v_prefix = Some(!caps[1].is_empty());
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }

    let use_v = explicit_v || detected_v_prefix.unwrap_or(false);
    let display_ver = if use_v {
        format!("v{clean_ver}")
    } else {
        clean_ver.to_string()
    };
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

/// Deep-clone an existing page and all its visuals with fresh PBIR IDs, remapping
/// internal `parentGroupName` references and appending the new page to `pages.json`.
pub fn clone_page(
    report: &PbirReport,
    source_page_query: &str,
    new_display_name: &str,
) -> Result<EditOutcome> {
    let src = report
        .find_page(source_page_query)
        .ok_or_else(|| anyhow!("Page not found: {source_page_query:?}"))?;
    let new_page_id = generate_pbir_id(&format!("clone-page:{}:{new_display_name}", src.id));
    let pages_dir = report.report_dir.join("definition").join("pages");
    let new_page_dir = pages_dir.join(&new_page_id);
    let new_page_path = new_page_dir.join("page.json");

    let mut page_val = src.file.value.clone();
    let pobj = page_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Source page.json is not a JSON object"))?;
    pobj.insert("name".into(), json!(new_page_id));
    pobj.insert("displayName".into(), json!(new_display_name));

    // Pre-allocate fresh IDs for every visual so parentGroupName and visualInteractions stay intact
    let mut id_map: HashMap<String, String> = HashMap::new();
    for vis in &src.visuals {
        let new_vid = generate_pbir_id(&format!("clone-vis:{new_page_id}:{}", vis.id));
        id_map.insert(vis.id.clone(), new_vid);
    }
    if let Some(ints) = pobj.get_mut("visualInteractions").and_then(|v| v.as_array_mut()) {
        for it in ints.iter_mut() {
            if let Some(obj) = it.as_object_mut() {
                for key in ["source", "target"] {
                    if let Some(old) = obj.get(key).and_then(|v| v.as_str()).map(str::to_string) {
                        if let Some(mapped) = id_map.get(&old) {
                            obj.insert(key.into(), json!(mapped));
                        }
                    }
                }
            }
        }
    }
    write_json_atomic(&report.root_dir, &new_page_path, &page_val, src.file.meta)?;

    let mut modified = vec![
        new_page_path
            .strip_prefix(&report.root_dir)
            .unwrap_or(&new_page_path)
            .to_string_lossy()
            .replace('\\', "/"),
    ];

    for vis in &src.visuals {
        let new_vid = &id_map[&vis.id];
        let mut vval = vis.file.value.clone();
        if let Some(obj) = vval.as_object_mut() {
            obj.insert("name".into(), json!(new_vid));
            if let Some(pg) = obj.get("parentGroupName").and_then(|v| v.as_str()).map(str::to_string) {
                if let Some(mapped) = id_map.get(&pg) {
                    obj.insert("parentGroupName".into(), json!(mapped));
                }
            }
        }
        let vpath = new_page_dir.join("visuals").join(new_vid).join("visual.json");
        write_json_atomic(&report.root_dir, &vpath, &vval, vis.file.meta)?;
        modified.push(
            vpath
                .strip_prefix(&report.root_dir)
                .unwrap_or(&vpath)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }

    // Register in pages.json pageOrder
    let pages_meta_path = pages_dir.join("pages.json");
    let meta = report.pages_meta.as_ref().map(|m| m.meta).unwrap_or(src.file.meta);
    let mut pm_val = report
        .pages_meta
        .as_ref()
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/pagesMetadata/1.1.0/schema.json",
                "pageOrder": [],
                "activePageName": new_page_id
            })
        });
    let pm_obj = pm_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("pages.json is not a JSON object"))?;
    let order = pm_obj
        .entry("pageOrder")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("pages.json pageOrder is not an array"))?;
    order.push(json!(new_page_id));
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
        summary: format!(
            "Cloned page '{}' -> '{}' (id={}, {} visuals)",
            src.display_name,
            new_display_name,
            new_page_id,
            src.visuals.len()
        ),
        created_id: Some(new_page_id),
    })
}

/// Safely delete a page folder (confined inside `definition/pages`) and update `pages.json`.
pub fn delete_page(report: &PbirReport, page_query: &str) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let pages_dir = report.report_dir.join("definition").join("pages");
    let page_dir = page
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid page path"))?;
    remove_dir_confined(&pages_dir, page_dir)?;

    let mut modified = vec![
        page_dir
            .strip_prefix(&report.root_dir)
            .unwrap_or(page_dir)
            .to_string_lossy()
            .replace('\\', "/"),
    ];

    if let Some(pm) = &report.pages_meta {
        let mut pm_val = pm.value.clone();
        if let Some(pm_obj) = pm_val.as_object_mut() {
            if let Some(order) = pm_obj.get_mut("pageOrder").and_then(|v| v.as_array_mut()) {
                order.retain(|v| v.as_str() != Some(page.id.as_str()));
            }
            let first_remaining = pm_obj
                .get("pageOrder")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .map(str::to_string);
            for key in ["activePageName", "landingPageName"] {
                if pm_obj.get(key).and_then(|v| v.as_str()) == Some(page.id.as_str()) {
                    if let Some(ref fallback) = first_remaining {
                        pm_obj.insert(key.into(), json!(fallback));
                    } else {
                        pm_obj.remove(key);
                    }
                }
            }
        }
        write_json_atomic(&report.root_dir, &pm.path, &pm_val, pm.meta)?;
        modified.push(pm.rel_path.clone());
    }

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Deleted page '{}' (id={})", page.display_name, page.id),
        created_id: None,
    })
}

/// Clone an existing visual (all styling, container objects, and bindings) onto the same or another page.
pub fn clone_visual(
    report: &PbirReport,
    source_page_query: Option<&str>,
    visual_query: &str,
    target_page_query: Option<&str>,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<EditOutcome> {
    if let Some(v) = x {
        require_finite(v, "x")?;
    }
    if let Some(v) = y {
        require_finite(v, "y")?;
    }
    let src_vis = report
        .find_visual(source_page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let dst_page = match target_page_query {
        Some(q) => report
            .find_page(q)
            .ok_or_else(|| anyhow!("Target page not found: {q:?}"))?,
        None => report
            .find_page(&src_vis.page_id)
            .ok_or_else(|| anyhow!("Source page not found: {}", src_vis.page_id))?,
    };

    let new_vid = generate_pbir_id(&format!("clone-vis:{}:{}", dst_page.id, src_vis.id));
    let mut vval = src_vis.file.value.clone();
    if let Some(obj) = vval.as_object_mut() {
        obj.insert("name".into(), json!(new_vid));
        // Clear parentGroupName if cloning across pages so we never dangle a group ref
        if dst_page.id != src_vis.page_id {
            obj.remove("parentGroupName");
        }
    }
    if let Some(pos) = vval.get_mut("position").and_then(|v| v.as_object_mut()) {
        if let Some(nx) = x {
            pos.insert("x".into(), json!(nx));
        }
        if let Some(ny) = y {
            pos.insert("y".into(), json!(ny));
        }
    }

    let dst_page_dir = dst_page
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid target page path"))?;
    let vpath = dst_page_dir.join("visuals").join(&new_vid).join("visual.json");
    write_json_atomic(&report.root_dir, &vpath, &vval, src_vis.file.meta)?;
    let rel = vpath
        .strip_prefix(&report.root_dir)
        .unwrap_or(&vpath)
        .to_string_lossy()
        .replace('\\', "/");

    Ok(EditOutcome {
        modified_files: vec![rel],
        summary: format!(
            "Cloned visual '{}' ({}) from '{}' to '{}' (new id={})",
            src_vis.id, src_vis.visual_type, src_vis.page_display_name, dst_page.display_name, new_vid
        ),
        created_id: Some(new_vid),
    })
}

/// Safely delete a visual folder strictly confined inside `definition/pages`.
pub fn delete_visual(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: &str,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let pages_dir = report.report_dir.join("definition").join("pages");
    let vis_dir = vis
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid visual path"))?;
    remove_dir_confined(&pages_dir, vis_dir)?;
    let rel = vis_dir
        .strip_prefix(&report.root_dir)
        .unwrap_or(vis_dir)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![rel],
        summary: format!("Deleted visual '{}' from page '{}'", vis.id, vis.page_display_name),
        created_id: None,
    })
}

/// Update page metadata: visibility (`Visible` | `HiddenInViewMode`), dimensions,
/// `pages.json` `landingPageName`, and/or `pageOrder` index.
pub fn set_page_meta(
    report: &PbirReport,
    page_query: &str,
    visibility: Option<&str>,
    width: Option<f64>,
    height: Option<f64>,
    set_landing: bool,
    order_index: Option<usize>,
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut modified = Vec::new();
    let mut changes = Vec::new();

    if visibility.is_some() || width.is_some() || height.is_some() {
        let mut pval = page.file.value.clone();
        let pobj = pval
            .as_object_mut()
            .ok_or_else(|| anyhow!("page.json is not an object"))?;
        if let Some(vis) = visibility {
            if vis.eq_ignore_ascii_case("visible") {
                pobj.remove("visibility");
                changes.push("visibility=Visible".to_string());
            } else if vis.eq_ignore_ascii_case("hidden")
                || vis.eq_ignore_ascii_case("HiddenInViewMode")
            {
                pobj.insert("visibility".into(), json!("HiddenInViewMode"));
                changes.push("visibility=HiddenInViewMode".to_string());
            } else {
                bail!("Invalid visibility {vis:?} (expected Visible or HiddenInViewMode)");
            }
        }
        if let Some(w) = width {
            require_positive_finite(w, "width")?;
            pobj.insert("width".into(), json!(w));
            changes.push(format!("width={w}"));
        }
        if let Some(h) = height {
            require_positive_finite(h, "height")?;
            pobj.insert("height".into(), json!(h));
            changes.push(format!("height={h}"));
        }
        write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
        modified.push(page.file.rel_path.clone());
    }

    if set_landing || order_index.is_some() {
        let pm = report
            .pages_meta
            .as_ref()
            .ok_or_else(|| anyhow!("pages.json not found in report"))?;
        let mut pm_val = pm.value.clone();
        let pm_obj = pm_val
            .as_object_mut()
            .ok_or_else(|| anyhow!("pages.json is not an object"))?;
        if set_landing {
            pm_obj.insert("landingPageName".into(), json!(page.id));
            changes.push(format!("landingPageName={}", page.id));
        }
        if let Some(idx) = order_index {
            let order = pm_obj
                .entry("pageOrder")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| anyhow!("pages.json pageOrder is not an array"))?;
            order.retain(|v| v.as_str() != Some(page.id.as_str()));
            let clamped = idx.min(order.len());
            order.insert(clamped, json!(page.id));
            changes.push(format!("pageOrder[{clamped}]"));
        }
        write_json_atomic(&report.root_dir, &pm.path, &pm_val, pm.meta)?;
        modified.push(pm.rel_path.clone());
    }

    if modified.is_empty() {
        bail!("No page metadata changes specified (provide visibility, width, height, set_landing, or order_index)");
    }

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Updated page '{}' ({})", page.display_name, changes.join(", ")),
        created_id: None,
    })
}

/// Bind, replace, or remove a measure/column projection in `visual.query.queryState.<role>.projections`.
/// Automatically preserves `active: true` parity on `tableEx`/`pivotTable`/`matrix` Values projections
/// so Power BI Desktop never unchecks newly bound columns.
#[allow(clippy::too_many_arguments)]
pub fn bind_visual_field(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: &str,
    role: &str,
    entity: Option<&str>,
    property: Option<&str>,
    is_measure: bool,
    display_name: Option<&str>,
    replace_index: Option<usize>,
    remove_index: Option<usize>,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let mut val = vis.file.value.clone();
    let vobj = val
        .get_mut("visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("visual.json missing 'visual' object"))?;
    let query = vobj
        .entry("query")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("visual.query is not an object"))?;
    let qs = query
        .entry("queryState")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("visual.query.queryState is not an object"))?;
    let role_obj = qs
        .entry(role.to_string())
        .or_insert_with(|| json!({ "projections": [] }))
        .as_object_mut()
        .ok_or_else(|| anyhow!("queryState[{role:?}] is not an object"))?;
    let projs = role_obj
        .entry("projections")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("queryState[{role:?}].projections is not an array"))?;

    let summary = if let Some(idx) = remove_index {
        if idx >= projs.len() {
            bail!(
                "remove_index {idx} out of bounds for role {role:?} (len={})",
                projs.len()
            );
        }
        let removed = projs.remove(idx);
        let qref = removed.get("queryRef").and_then(|v| v.as_str()).unwrap_or("?");
        format!(
            "Removed projection[{idx}] ({qref}) from role '{role}' on visual '{}' ({})",
            vis.id, vis.page_display_name
        )
    } else {
        let ent = entity.ok_or_else(|| anyhow!("entity is required when binding a field"))?;
        let prop = property.ok_or_else(|| anyhow!("property is required when binding a field"))?;
        let field_kind = if is_measure { "Measure" } else { "Column" };
        let qref = format!("{ent}.{prop}");
        let needs_active = matches!(vis.visual_type.as_str(), "tableEx" | "pivotTable" | "matrix")
            && role == "Values"
            && projs
                .iter()
                .any(|p| p.get("active").and_then(|v| v.as_bool()) == Some(true));

        let mut proj = Map::new();
        proj.insert(
            "field".into(),
            json!({
                field_kind: {
                    "Expression": { "SourceRef": { "Entity": ent } },
                    "Property": prop
                }
            }),
        );
        proj.insert("queryRef".into(), json!(qref));
        proj.insert("nativeQueryRef".into(), json!(display_name.unwrap_or(prop)));
        if let Some(dn) = display_name {
            proj.insert("displayName".into(), json!(dn));
        }
        if needs_active {
            proj.insert("active".into(), json!(true));
        }

        if let Some(idx) = replace_index {
            if idx >= projs.len() {
                bail!(
                    "replace_index {idx} out of bounds for role {role:?} (len={})",
                    projs.len()
                );
            }
            // Preserve active: true if the replaced slot had it
            if projs[idx].get("active").and_then(|v| v.as_bool()) == Some(true) {
                proj.insert("active".into(), json!(true));
            }
            projs[idx] = Value::Object(proj);
            format!(
                "Replaced projection[{idx}] in role '{role}' on visual '{}' with {ent}.{prop} ({field_kind})",
                vis.id
            )
        } else {
            projs.push(Value::Object(proj));
            format!(
                "Bound {ent}.{prop} ({field_kind}) to role '{role}' on visual '{}' ({})",
                vis.id, vis.page_display_name
            )
        }
    };

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary,
        created_id: None,
    })
}

/// Set `report.json` filter pane expanded state (`objects.outspacePane[0].properties.expanded`).
pub fn set_filter_pane(report: &PbirReport, expanded: bool) -> Result<EditOutcome> {
    let rj = report
        .report_json
        .as_ref()
        .ok_or_else(|| anyhow!("definition/report.json not found"))?;
    let mut val = rj.value.clone();
    let robj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("report.json is not an object"))?;
    let objs = robj
        .entry("objects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("report.json objects is not an object"))?;
    let pane = objs
        .entry("outspacePane")
        .or_insert_with(|| json!([{ "properties": {} }]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("report.json objects.outspacePane is not an array"))?;
    if pane.is_empty() {
        pane.push(json!({ "properties": {} }));
    }
    let props = pane[0]
        .as_object_mut()
        .ok_or_else(|| anyhow!("outspacePane[0] is not an object"))?
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("outspacePane[0].properties is not an object"))?;
    props.insert(
        "expanded".into(),
        json!({ "expr": { "Literal": { "Value": if expanded { "true" } else { "false" } } } }),
    );
    write_json_atomic(&report.root_dir, &rj.path, &val, rj.meta)?;
    Ok(EditOutcome {
        modified_files: vec![rj.rel_path.clone()],
        summary: format!(
            "Set report filter pane expanded={}",
            if expanded { "true" } else { "false" }
        ),
        created_id: None,
    })
}

/// Move an existing visual from its current page to another page (atomically writes to target,
/// removes source folder, clears stale `parentGroupName`).
pub fn move_visual_to_page(
    report: &PbirReport,
    source_page_query: Option<&str>,
    visual_query: &str,
    target_page_query: &str,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<EditOutcome> {
    if let Some(v) = x {
        require_finite(v, "x")?;
    }
    if let Some(v) = y {
        require_finite(v, "y")?;
    }
    let vis = report
        .find_visual(source_page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let dst_page = report
        .find_page(target_page_query)
        .ok_or_else(|| anyhow!("Target page not found: {target_page_query:?}"))?;
    if dst_page.id == vis.page_id {
        bail!("Visual '{}' is already on page '{}'", vis.id, dst_page.display_name);
    }

    let mut vval = vis.file.value.clone();
    if let Some(obj) = vval.as_object_mut() {
        obj.remove("parentGroupName");
    }
    if let Some(pos) = vval.get_mut("position").and_then(|v| v.as_object_mut()) {
        if let Some(nx) = x {
            pos.insert("x".into(), json!(nx));
        }
        if let Some(ny) = y {
            pos.insert("y".into(), json!(ny));
        }
    }

    let dst_page_dir = dst_page
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid target page path"))?;
    let dst_vpath = dst_page_dir.join("visuals").join(&vis.id).join("visual.json");
    write_json_atomic(&report.root_dir, &dst_vpath, &vval, vis.file.meta)?;

    let pages_dir = report.report_dir.join("definition").join("pages");
    let src_vis_dir = vis
        .file
        .path
        .parent()
        .ok_or_else(|| anyhow!("Invalid source visual path"))?;
    remove_dir_confined(&pages_dir, src_vis_dir)?;

    let dst_rel = dst_vpath
        .strip_prefix(&report.root_dir)
        .unwrap_or(&dst_vpath)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone(), dst_rel],
        summary: format!(
            "Moved visual '{}' from '{}' to '{}'",
            vis.id, vis.page_display_name, dst_page.display_name
        ),
        created_id: None,
    })
}

fn format_pbir_filter_literal(raw: &str, numeric: bool) -> String {
    let t = raw.trim();
    if numeric {
        if t.parse::<i64>().is_ok() {
            return format!("{t}L");
        }
        if t.parse::<f64>().is_ok() {
            return format!("{t}D");
        }
    }
    if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        return t.to_ascii_lowercase();
    }
    quote_pbir_literal(raw)
}

/// Add a PBIR categorical filter (at `report`, `page`, or `visual` scope) with guaranteed
/// valid typed literals (preventing `UNQUOTED_LITERAL` Desktop crashes by construction).
#[allow(clippy::too_many_arguments)]
pub fn add_filter(
    report: &PbirReport,
    scope: &str,
    page_query: Option<&str>,
    visual_query: Option<&str>,
    entity: &str,
    property: &str,
    is_measure: bool,
    values: &[String],
    numeric: bool,
    exclude: bool,
    hidden: bool,
    locked: bool,
) -> Result<EditOutcome> {
    let (target_path, target_rel, target_meta, mut root_val, scope_label) = match scope {
        "report" => {
            let rj = report
                .report_json
                .as_ref()
                .ok_or_else(|| anyhow!("definition/report.json not found"))?;
            (rj.path.clone(), rj.rel_path.clone(), rj.meta, rj.value.clone(), "report".to_string())
        }
        "page" => {
            let pq = page_query.ok_or_else(|| anyhow!("page required for page-level filter"))?;
            let p = report
                .find_page(pq)
                .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
            (
                p.file.path.clone(),
                p.file.rel_path.clone(),
                p.file.meta,
                p.file.value.clone(),
                format!("page '{}'", p.display_name),
            )
        }
        "visual" => {
            let vq = visual_query.ok_or_else(|| anyhow!("visual required for visual-level filter"))?;
            let v = report
                .find_visual(page_query, vq)
                .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?;
            (
                v.file.path.clone(),
                v.file.rel_path.clone(),
                v.file.meta,
                v.file.value.clone(),
                format!("visual '{}'", v.id),
            )
        }
        other => bail!("Invalid filter scope {other:?} (expected report | page | visual)"),
    };

    let filter_id = generate_pbir_id(&format!("filter:{scope}:{entity}:{property}"));
    let field_kind = if is_measure { "Measure" } else { "Column" };
    let field_node = json!({
        field_kind: {
            "Expression": { "SourceRef": { "Entity": entity } },
            "Property": property
        }
    });

    let mut filter_obj = Map::new();
    filter_obj.insert("name".into(), json!(filter_id));
    filter_obj.insert("field".into(), field_node);
    filter_obj.insert("type".into(), json!("Categorical"));
    if hidden {
        filter_obj.insert("isHiddenInViewMode".into(), json!(true));
    }
    if locked {
        filter_obj.insert("isLockedInViewMode".into(), json!(true));
    }
    if !values.is_empty() {
        let alias = "t";
        let in_expr = json!({
            "In": {
                "Expressions": [{
                    field_kind: {
                        "Expression": { "SourceRef": { "Source": alias } },
                        "Property": property
                    }
                }],
                "Values": values.iter().map(|v| {
                    json!([{ "Literal": { "Value": format_pbir_filter_literal(v, numeric) } }])
                }).collect::<Vec<_>>()
            }
        });
        let cond = if exclude {
            json!({ "Not": { "Expression": in_expr } })
        } else {
            in_expr
        };
        filter_obj.insert(
            "filter".into(),
            json!({
                "Version": 2,
                "From": [{ "Name": alias, "Entity": entity, "Type": 0 }],
                "Where": [{ "Condition": cond }]
            }),
        );
    }

    let robj = root_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Target JSON is not an object"))?;
    let fc = robj
        .entry("filterConfig")
        .or_insert_with(|| json!({ "filters": [] }))
        .as_object_mut()
        .ok_or_else(|| anyhow!("filterConfig is not an object"))?;
    let filters = fc
        .entry("filters")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("filterConfig.filters is not an array"))?;
    filters.push(Value::Object(filter_obj));

    write_json_atomic(&report.root_dir, &target_path, &root_val, target_meta)?;
    Ok(EditOutcome {
        modified_files: vec![target_rel],
        summary: format!(
            "Added {} filter on {entity}.{property} to {scope_label} (id={filter_id})",
            if exclude { "exclude" } else { "include" }
        ),
        created_id: Some(filter_id),
    })
}

/// Remove a filter from `filterConfig.filters` by filter `name`, field `Entity.Property`, or 0-based index.
pub fn remove_filter(
    report: &PbirReport,
    scope: &str,
    page_query: Option<&str>,
    visual_query: Option<&str>,
    filter_selector: &str,
) -> Result<EditOutcome> {
    let (target_path, target_rel, target_meta, mut root_val, scope_label) = match scope {
        "report" => {
            let rj = report
                .report_json
                .as_ref()
                .ok_or_else(|| anyhow!("definition/report.json not found"))?;
            (rj.path.clone(), rj.rel_path.clone(), rj.meta, rj.value.clone(), "report".to_string())
        }
        "page" => {
            let pq = page_query.ok_or_else(|| anyhow!("page required for page-level filter"))?;
            let p = report
                .find_page(pq)
                .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
            (
                p.file.path.clone(),
                p.file.rel_path.clone(),
                p.file.meta,
                p.file.value.clone(),
                format!("page '{}'", p.display_name),
            )
        }
        "visual" => {
            let vq = visual_query.ok_or_else(|| anyhow!("visual required for visual-level filter"))?;
            let v = report
                .find_visual(page_query, vq)
                .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?;
            (
                v.file.path.clone(),
                v.file.rel_path.clone(),
                v.file.meta,
                v.file.value.clone(),
                format!("visual '{}'", v.id),
            )
        }
        other => bail!("Invalid filter scope {other:?} (expected report | page | visual)"),
    };

    let filters = root_val
        .pointer_mut("/filterConfig/filters")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| anyhow!("No filterConfig.filters found on {scope_label}"))?;

    let idx = if let Ok(i) = filter_selector.parse::<usize>() {
        if i < filters.len() {
            Some(i)
        } else {
            None
        }
    } else {
        filters.iter().position(|f| {
            let name_match = f
                .get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(filter_selector));
            let field_match = ["Column", "Measure"].iter().any(|k| {
                let ent = f.pointer(&format!("/field/{k}/Expression/SourceRef/Entity")).and_then(|v| v.as_str());
                let prop = f.pointer(&format!("/field/{k}/Property")).and_then(|v| v.as_str());
                matches!((ent, prop), (Some(e), Some(p)) if format!("{e}.{p}").eq_ignore_ascii_case(filter_selector) || p.eq_ignore_ascii_case(filter_selector))
            });
            name_match || field_match
        })
    };

    let Some(remove_at) = idx else {
        bail!("Filter {filter_selector:?} not found on {scope_label}");
    };
    let removed = filters.remove(remove_at);
    let rname = removed.get("name").and_then(|v| v.as_str()).unwrap_or(filter_selector);

    write_json_atomic(&report.root_dir, &target_path, &root_val, target_meta)?;
    Ok(EditOutcome {
        modified_files: vec![target_rel],
        summary: format!("Removed filter '{rname}' from {scope_label}"),
        created_id: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct FontAuditReport {
    pub fonts: Vec<FontUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FontUsage {
    pub font: String,
    pub count: usize,
    pub files: Vec<String>,
}

fn collect_fonts_recursive(val: &Value, file: &str, counts: &mut HashMap<String, (usize, HashSet<String>)>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "fontFamily" | "fontFace") {
                    let font_str = v
                        .as_str()
                        .or_else(|| v.pointer("/expr/Literal/Value").and_then(|x| x.as_str()));
                    if let Some(raw) = font_str {
                        let clean = crate::pbir::unquote_pbir_literal(raw);
                        if !clean.is_empty() {
                            let entry = counts.entry(clean).or_default();
                            entry.0 += 1;
                            entry.1.insert(file.to_string());
                        }
                    }
                } else {
                    collect_fonts_recursive(v, file, counts);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_fonts_recursive(item, file, counts);
            }
        }
        _ => {}
    }
}

/// Audit all font families used across visuals, pages, and custom theme JSON files.
pub fn audit_fonts(report: &PbirReport) -> FontAuditReport {
    let mut counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
    for theme in &report.themes {
        collect_fonts_recursive(&theme.value, &theme.rel_path, &mut counts);
    }
    for page in &report.pages {
        collect_fonts_recursive(&page.file.value, &page.file.rel_path, &mut counts);
        for vis in &page.visuals {
            collect_fonts_recursive(&vis.file.value, &vis.file.rel_path, &mut counts);
        }
    }
    let mut fonts: Vec<FontUsage> = counts
        .into_iter()
        .map(|(font, (count, files))| {
            let mut fl: Vec<String> = files.into_iter().collect();
            fl.sort();
            FontUsage { font, count, files: fl }
        })
        .collect();
    fonts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.font.cmp(&b.font)));
    FontAuditReport { fonts }
}

fn replace_font_recursive(val: &mut Value, old_font: &str, new_font: &str, count: &mut usize) {
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "fontFamily" | "fontFace") {
                    if let Some(s) = v.as_str() {
                        let unq = crate::pbir::unquote_pbir_literal(s);
                        if unq.eq_ignore_ascii_case(old_font) {
                            let is_quoted = s.starts_with('\'') && s.ends_with('\'');
                            *v = json!(if is_quoted { quote_pbir_literal(new_font) } else { new_font.to_string() });
                            *count += 1;
                        }
                    } else if let Some(lit) = v.pointer_mut("/expr/Literal/Value") {
                        if let Some(s) = lit.as_str() {
                            if crate::pbir::unquote_pbir_literal(s).eq_ignore_ascii_case(old_font) {
                                *lit = json!(quote_pbir_literal(new_font));
                                *count += 1;
                            }
                        }
                    }
                } else {
                    replace_font_recursive(v, old_font, new_font, count);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                replace_font_recursive(item, old_font, new_font, count);
            }
        }
        _ => {}
    }
}

/// Replace a font family across custom theme files, pages, and visuals (CRLF/BOM-preserving).
pub fn replace_font(report: &PbirReport, old_font: &str, new_font: &str) -> Result<EditOutcome> {
    let mut modified = Vec::new();
    let mut total = 0usize;

    for theme in &report.themes {
        // Only edit RegisteredResources (custom themes), never SharedResources base themes
        if !theme.rel_path.contains("RegisteredResources") {
            continue;
        }
        let mut tval = theme.value.clone();
        let mut c = 0usize;
        replace_font_recursive(&mut tval, old_font, new_font, &mut c);
        if c > 0 {
            write_json_atomic(&report.root_dir, &theme.path, &tval, theme.meta)?;
            modified.push(theme.rel_path.clone());
            total += c;
        }
    }
    for page in &report.pages {
        let mut pval = page.file.value.clone();
        let mut c = 0usize;
        replace_font_recursive(&mut pval, old_font, new_font, &mut c);
        if c > 0 {
            write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
            modified.push(page.file.rel_path.clone());
            total += c;
        }
        for vis in &page.visuals {
            let mut vval = vis.file.value.clone();
            let mut vc = 0usize;
            replace_font_recursive(&mut vval, old_font, new_font, &mut vc);
            if vc > 0 {
                write_json_atomic(&report.root_dir, &vis.file.path, &vval, vis.file.meta)?;
                modified.push(vis.file.rel_path.clone());
                total += vc;
            }
        }
    }
    Ok(EditOutcome {
        modified_files: modified.clone(),
        summary: format!(
            "Replaced font '{old_font}' -> '{new_font}' ({total} occurrences across {} files)",
            modified.len()
        ),
        created_id: None,
    })
}

/// Update palette colors in the report's custom theme JSON (`StaticResources/RegisteredResources/...`).
#[allow(clippy::too_many_arguments)]
pub fn set_theme_colors(
    report: &PbirReport,
    data_colors: Option<&[String]>,
    background: Option<&str>,
    foreground: Option<&str>,
    table_accent: Option<&str>,
    good: Option<&str>,
    neutral: Option<&str>,
    bad: Option<&str>,
) -> Result<EditOutcome> {
    let theme = report
        .themes
        .iter()
        .find(|t| t.rel_path.contains("RegisteredResources"))
        .or_else(|| report.themes.first())
        .ok_or_else(|| anyhow!("No theme JSON file found in report StaticResources"))?;

    let mut val = theme.value.clone();
    let obj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme JSON is not an object"))?;
    let mut updated = Vec::new();

    if let Some(dc) = data_colors {
        let mut validated = Vec::with_capacity(dc.len());
        for hex in dc {
            validated.push(json!(validate_hex_color(hex)?));
        }
        obj.insert("dataColors".into(), Value::Array(validated));
        updated.push(format!("dataColors[{}]", dc.len()));
    }
    for (key, opt) in [
        ("background", background),
        ("foreground", foreground),
        ("tableAccent", table_accent),
        ("good", good),
        ("neutral", neutral),
        ("bad", bad),
    ] {
        if let Some(hex) = opt {
            let clean = validate_hex_color(hex)?;
            obj.insert(key.into(), json!(clean));
            updated.push(format!("{key}={clean}"));
        }
    }
    if updated.is_empty() {
        bail!("No theme colour fields provided");
    }

    write_json_atomic(&report.root_dir, &theme.path, &val, theme.meta)?;
    Ok(EditOutcome {
        modified_files: vec![theme.rel_path.clone()],
        summary: format!("Updated theme {} ({})", theme.rel_path, updated.join(", ")),
        created_id: None,
    })
}

/// Generic safe atomic JSON Pointer property setter on `report.json`, `page.json`, or `visual.json`.
/// Creates intermediate JSON objects as needed, preserves CRLF/BOM, and rejects invalid `Literal.Value`s.
pub fn set_property(
    report: &PbirReport,
    scope: &str,
    page_query: Option<&str>,
    visual_query: Option<&str>,
    json_pointer: &str,
    new_value: Value,
) -> Result<EditOutcome> {
    if !json_pointer.starts_with('/') || json_pointer == "/" {
        bail!("json_pointer must start with '/' and name a property (got {json_pointer:?})");
    }
    if json_pointer.ends_with("/Literal/Value") {
        if let Some(s) = new_value.as_str() {
            if !crate::lint::is_valid_pbir_typed_literal(s) {
                bail!(
                    "Refusing invalid PBIR typed Literal.Value {s:?} (quote strings as \"'text'\" or suffix numbers as '10D'/'10L')"
                );
            }
        }
    }

    let (target_path, target_rel, target_meta, mut root_val, scope_label) = match scope {
        "report" => {
            let rj = report
                .report_json
                .as_ref()
                .ok_or_else(|| anyhow!("definition/report.json not found"))?;
            (rj.path.clone(), rj.rel_path.clone(), rj.meta, rj.value.clone(), "report".to_string())
        }
        "page" => {
            let pq = page_query.ok_or_else(|| anyhow!("page required for page scope"))?;
            let p = report
                .find_page(pq)
                .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
            (
                p.file.path.clone(),
                p.file.rel_path.clone(),
                p.file.meta,
                p.file.value.clone(),
                format!("page '{}'", p.display_name),
            )
        }
        "visual" => {
            let vq = visual_query.ok_or_else(|| anyhow!("visual required for visual scope"))?;
            let v = report
                .find_visual(page_query, vq)
                .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?;
            (
                v.file.path.clone(),
                v.file.rel_path.clone(),
                v.file.meta,
                v.file.value.clone(),
                format!("visual '{}'", v.id),
            )
        }
        other => bail!("Invalid scope {other:?} (expected report | page | visual)"),
    };

    let tokens: Vec<String> = json_pointer[1..]
        .split('/')
        .map(|seg| seg.replace("~1", "/").replace("~0", "~"))
        .collect();
    let mut cur = &mut root_val;
    for i in 0..tokens.len() - 1 {
        let tok = &tokens[i];
        let next_is_idx = tokens[i + 1].parse::<usize>().is_ok();
        if let Ok(idx) = tok.parse::<usize>() {
            let arr = cur
                .as_array_mut()
                .ok_or_else(|| anyhow!("Expected array at segment {tok:?} in {json_pointer:?}"))?;
            while arr.len() <= idx {
                arr.push(if next_is_idx { json!([]) } else { json!({}) });
            }
            cur = &mut arr[idx];
        } else {
            let obj = cur
                .as_object_mut()
                .ok_or_else(|| anyhow!("Expected object at segment {tok:?} in {json_pointer:?}"))?;
            cur = obj
                .entry(tok.clone())
                .or_insert_with(|| if next_is_idx { json!([]) } else { json!({}) });
        }
    }
    let last = tokens.last().unwrap();
    if let Ok(idx) = last.parse::<usize>() {
        let arr = cur
            .as_array_mut()
            .ok_or_else(|| anyhow!("Expected array at final segment {last:?} in {json_pointer:?}"))?;
        while arr.len() <= idx {
            arr.push(Value::Null);
        }
        arr[idx] = new_value;
    } else {
        let obj = cur
            .as_object_mut()
            .ok_or_else(|| anyhow!("Expected object at parent of {last:?} in {json_pointer:?}"))?;
        obj.insert(last.clone(), new_value);
    }

    write_json_atomic(&report.root_dir, &target_path, &root_val, target_meta)?;
    Ok(EditOutcome {
        modified_files: vec![target_rel],
        summary: format!("Set {json_pointer} on {scope_label}"),
        created_id: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct VisualInteractionEntry {
    pub source: String,
    pub target: String,
    pub interaction_type: String,
}

/// List visual cross-filtering interactions (`page.json` `visualInteractions[]`) on a page.
pub fn list_interactions(report: &PbirReport, page_query: &str) -> Result<Vec<VisualInteractionEntry>> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut out = Vec::new();
    if let Some(arr) = page.file.value.get("visualInteractions").and_then(|v| v.as_array()) {
        for item in arr {
            let source = item.get("source").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let target = item.get("target").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
            out.push(VisualInteractionEntry {
                source,
                target,
                interaction_type: itype,
            });
        }
    }
    Ok(out)
}

/// Set (or upsert) cross-filtering interaction between two visuals on a page.
/// Accepts `NoFilter`/`none`, `DataFilter`/`filter`, or `HighlightFilter`/`highlight`.
pub fn set_interaction(
    report: &PbirReport,
    page_query: &str,
    source_visual: &str,
    target_visual: &str,
    interaction_type: &str,
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let src = report
        .find_visual(Some(&page.id), source_visual)
        .ok_or_else(|| anyhow!("Source visual not found on '{}': {source_visual:?}", page.display_name))?;
    let dst = report
        .find_visual(Some(&page.id), target_visual)
        .ok_or_else(|| anyhow!("Target visual not found on '{}': {target_visual:?}", page.display_name))?;
    if src.id == dst.id {
        bail!("Source and target visual cannot be the same ('{}')", src.id);
    }
    let norm_type = match interaction_type.trim().to_ascii_lowercase().as_str() {
        "nofilter" | "none" | "off" => "NoFilter",
        "datafilter" | "filter" => "DataFilter",
        "highlightfilter" | "highlight" => "HighlightFilter",
        other => bail!("Invalid interaction_type {other:?} (expected NoFilter | DataFilter | HighlightFilter)"),
    };

    let mut pval = page.file.value.clone();
    let pobj = pval
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?;
    let arr = pobj
        .entry("visualInteractions")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("page.json visualInteractions is not an array"))?;

    let entry = json!({
        "source": src.id,
        "target": dst.id,
        "type": norm_type
    });
    if let Some(pos) = arr.iter().position(|it| {
        it.get("source").and_then(|v| v.as_str()) == Some(src.id.as_str())
            && it.get("target").and_then(|v| v.as_str()) == Some(dst.id.as_str())
    }) {
        arr[pos] = entry;
    } else {
        arr.push(entry);
    }

    write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary: format!(
            "Set interaction {} -> {} = {} on '{}'",
            src.id, dst.id, norm_type, page.display_name
        ),
        created_id: None,
    })
}

/// Configure a renderer-valid `referenceLabelDetail` pair on a new `cardVisual`
/// (writes BOTH required entries for the same selector: `show`+styling AND `detailValue` binding).
#[allow(clippy::too_many_arguments)]
pub fn set_card_reference(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: &str,
    selector_metadata: &str,
    selector_id: &str,
    detail_entity: &str,
    detail_property: &str,
    is_measure: bool,
    detail_font_size: Option<f64>,
    detail_bold: Option<bool>,
    color_entity: Option<&str>,
    color_property: Option<&str>,
) -> Result<EditOutcome> {
    if let Some(fs) = detail_font_size {
        require_positive_finite(fs, "detail_font_size")?;
    }
    let vis = report
        .find_visual(page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    if vis.visual_type != "cardVisual" {
        bail!(
            "set_card_reference requires a 'cardVisual' (found '{}' on '{}')",
            vis.visual_type,
            vis.id
        );
    }

    let mut val = vis.file.value.clone();
    let objs = val
        .get_mut("visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("visual.json missing visual object"))?
        .entry("objects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("visual.objects is not an object"))?;
    let details = objs
        .entry("referenceLabelDetail")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("visual.objects.referenceLabelDetail is not an array"))?;

    // Remove any existing entries for this (metadata, id) selector so updates are idempotent
    details.retain(|e| {
        !(e.pointer("/selector/metadata").and_then(|v| v.as_str()) == Some(selector_metadata)
            && e.pointer("/selector/id").and_then(|v| v.as_str()) == Some(selector_id))
    });

    let selector = json!({
        "metadata": selector_metadata,
        "id": selector_id
    });

    // Entry 1: ON switch + styling
    let mut style_props = Map::new();
    style_props.insert("show".into(), json!({ "expr": { "Literal": { "Value": "true" } } }));
    if let Some(fs) = detail_font_size {
        style_props.insert(
            "detailFontSize".into(),
            json!({ "expr": { "Literal": { "Value": format!("{fs}D") } } }),
        );
    }
    if let Some(bold) = detail_bold {
        style_props.insert(
            "detailBold".into(),
            json!({ "expr": { "Literal": { "Value": if bold { "true" } else { "false" } } } }),
        );
    }
    details.push(json!({
        "properties": Value::Object(style_props),
        "selector": selector.clone()
    }));

    // Entry 2: Data binding (+ optional dynamic color measure)
    let field_kind = if is_measure { "Measure" } else { "Column" };
    let mut bind_props = Map::new();
    bind_props.insert(
        "detailValue".into(),
        json!({
            "expr": {
                field_kind: {
                    "Expression": { "SourceRef": { "Entity": detail_entity } },
                    "Property": detail_property
                }
            }
        }),
    );
    if let (Some(ce), Some(cp)) = (color_entity, color_property) {
        bind_props.insert(
            "detailFontColor".into(),
            json!({
                "solid": {
                    "color": {
                        "expr": {
                            "Measure": {
                                "Expression": { "SourceRef": { "Entity": ce } },
                                "Property": cp
                            }
                        }
                    }
                }
            }),
        );
    }
    details.push(json!({
        "properties": Value::Object(bind_props),
        "selector": selector
    }));

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!(
            "Set cardVisual referenceLabelDetail ({selector_metadata} / {selector_id}) -> {detail_entity}.{detail_property} on '{}'",
            vis.id
        ),
        created_id: None,
    })
}

/// Set `visual.query.sortDefinition` cleanly (guaranteed never to write `displayName` inside `sort[]`).
pub fn set_sort(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: &str,
    entity: &str,
    property: &str,
    is_measure: bool,
    descending: bool,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let mut val = vis.file.value.clone();
    let query = val
        .get_mut("visual")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("visual.json missing visual object"))?
        .entry("query")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("visual.query is not an object"))?;

    let field_kind = if is_measure { "Measure" } else { "Column" };
    let direction = if descending { "Descending" } else { "Ascending" };
    query.insert(
        "sortDefinition".into(),
        json!({
            "sort": [{
                "field": {
                    field_kind: {
                        "Expression": { "SourceRef": { "Entity": entity } },
                        "Property": property
                    }
                },
                "direction": direction
            }],
            "isDefaultSort": true
        }),
    );

    write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![vis.file.rel_path.clone()],
        summary: format!(
            "Set sort on '{}' -> {entity}.{property} ({direction})",
            vis.id
        ),
        created_id: None,
    })
}

fn strip_overrides_recursive(val: &mut Value, clear_fonts: bool, clear_colors: bool, removed: &mut usize) {
    match val {
        Value::Object(map) => {
            let mut drop_keys = Vec::new();
            for (k, v) in map.iter_mut() {
                let is_font = matches!(k.as_str(), "fontFamily" | "fontFace");
                let is_color = is_color_property_key(k)
                    && (v.pointer("/solid/color/expr/Literal/Value").is_some()
                        || v.pointer("/expr/Literal/Value")
                            .and_then(|x| x.as_str())
                            .is_some_and(|s| s.contains('#'))
                        || v.as_str().is_some_and(|s| s.starts_with('#')));
                if (clear_fonts && is_font) || (clear_colors && is_color) {
                    drop_keys.push(k.clone());
                } else {
                    strip_overrides_recursive(v, clear_fonts, clear_colors, removed);
                }
            }
            for k in drop_keys {
                map.remove(&k);
                *removed += 1;
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_overrides_recursive(item, clear_fonts, clear_colors, removed);
            }
        }
        _ => {}
    }
}

/// Strip hard-coded font and/or static colour overrides from visual(s) so the report theme takes effect.
pub fn clear_overrides(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: Option<&str>,
    clear_fonts: bool,
    clear_colors: bool,
) -> Result<EditOutcome> {
    if !clear_fonts && !clear_colors {
        bail!("Specify at least one of clear_fonts or clear_colors");
    }
    let targets: Vec<&crate::pbir::VisualInfo> = if let Some(vq) = visual_query {
        vec![report
            .find_visual(page_query, vq)
            .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?]
    } else if let Some(pq) = page_query {
        let p = report
            .find_page(pq)
            .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
        p.visuals.iter().collect()
    } else {
        report.pages.iter().flat_map(|p| p.visuals.iter()).collect()
    };

    let mut modified = Vec::new();
    let mut total = 0usize;
    for vis in targets {
        let mut val = vis.file.value.clone();
        let mut count = 0usize;
        if let Some(v) = val.get_mut("visual") {
            if let Some(o) = v.get_mut("objects") {
                strip_overrides_recursive(o, clear_fonts, clear_colors, &mut count);
            }
            if let Some(o) = v.get_mut("visualContainerObjects") {
                strip_overrides_recursive(o, clear_fonts, clear_colors, &mut count);
            }
        }
        if count > 0 {
            write_json_atomic(&report.root_dir, &vis.file.path, &val, vis.file.meta)?;
            modified.push(vis.file.rel_path.clone());
            total += count;
        }
    }

    Ok(EditOutcome {
        modified_files: modified.clone(),
        summary: format!(
            "Cleared {total} visual override(s) across {} file(s)",
            modified.len()
        ),
        created_id: None,
    })
}

fn rewrite_field_refs_recursive(
    val: &mut Value,
    old_entity: &str,
    old_property: Option<&str>,
    new_entity: &str,
    new_property: Option<&str>,
    count: &mut usize,
) {
    match val {
        Value::Object(map) => {
            // 1. Direct Measure/Column/Hierarchy field nodes: { "Expression": { "SourceRef": { "Entity": ... } }, "Property": ... }
            let ent_match = map
                .get("Expression")
                .and_then(|v| v.pointer("/SourceRef/Entity"))
                .and_then(|v| v.as_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(old_entity));
            if ent_match {
                let prop_match = match old_property {
                    Some(op) => map
                        .get("Property")
                        .and_then(|v| v.as_str())
                        .is_some_and(|p| p.eq_ignore_ascii_case(op)),
                    None => true,
                };
                if prop_match {
                    if let Some(e) = map
                        .get_mut("Expression")
                        .and_then(|v| v.pointer_mut("/SourceRef/Entity"))
                    {
                        *e = json!(new_entity);
                        *count += 1;
                    }
                    if let Some(np) = new_property {
                        if let Some(p) = map.get_mut("Property") {
                            *p = json!(np);
                        }
                    }
                }
            }

            // 2. Semantic query From clause: { "Name": "t", "Entity": old_entity, "Type": 0 } (table-only rename)
            if old_property.is_none()
                && map.get("Name").is_some()
                && map.get("Entity").and_then(|v| v.as_str()).is_some_and(|e| e.eq_ignore_ascii_case(old_entity))
            {
                map.insert("Entity".into(), json!(new_entity));
                *count += 1;
            }

            // 3. queryRef & selector.metadata strings ("Entity.Property")
            for key in ["queryRef", "metadata"] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str()).map(str::to_string) {
                    if let Some((ent, prop)) = s.split_once('.') {
                        if ent.eq_ignore_ascii_case(old_entity) {
                            match (old_property, new_property) {
                                (Some(op), Some(np)) if prop.eq_ignore_ascii_case(op) => {
                                    map.insert(key.into(), json!(format!("{new_entity}.{np}")));
                                    *count += 1;
                                }
                                (None, None) => {
                                    map.insert(key.into(), json!(format!("{new_entity}.{prop}")));
                                    *count += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            if let (Some(op), Some(np)) = (old_property, new_property) {
                if map
                    .get("nativeQueryRef")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(op))
                {
                    map.insert("nativeQueryRef".into(), json!(np));
                }
            }

            for v in map.values_mut() {
                rewrite_field_refs_recursive(v, old_entity, old_property, new_entity, new_property, count);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                rewrite_field_refs_recursive(item, old_entity, old_property, new_entity, new_property, count);
            }
        }
        _ => {}
    }
}

/// Report-only field or table reference replacement across `report`, `page`, or `visual` scope
/// (does NOT edit TMDL — ideal for rebinding cloned visuals/pages from one measure/table to another).
#[allow(clippy::too_many_arguments)]
pub fn replace_field_refs(
    report: &PbirReport,
    scope: &str,
    page_query: Option<&str>,
    visual_query: Option<&str>,
    old_entity: &str,
    old_property: Option<&str>,
    new_entity: &str,
    new_property: Option<&str>,
) -> Result<EditOutcome> {
    if old_property.is_some() != new_property.is_some() {
        bail!("old_property and new_property must either both be set (field swap) or both omitted (table swap)");
    }

    let mut targets: Vec<(PathBuf, String, crate::fs_safe::FileMeta, Value)> = Vec::new();
    match scope {
        "visual" => {
            let vq = visual_query.ok_or_else(|| anyhow!("visual required for visual scope"))?;
            let v = report
                .find_visual(page_query, vq)
                .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?;
            targets.push((v.file.path.clone(), v.file.rel_path.clone(), v.file.meta, v.file.value.clone()));
        }
        "page" => {
            let pq = page_query.ok_or_else(|| anyhow!("page required for page scope"))?;
            let p = report
                .find_page(pq)
                .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
            targets.push((p.file.path.clone(), p.file.rel_path.clone(), p.file.meta, p.file.value.clone()));
            for v in &p.visuals {
                targets.push((v.file.path.clone(), v.file.rel_path.clone(), v.file.meta, v.file.value.clone()));
            }
        }
        "report" => {
            if let Some(rj) = &report.report_json {
                targets.push((rj.path.clone(), rj.rel_path.clone(), rj.meta, rj.value.clone()));
            }
            for p in &report.pages {
                targets.push((p.file.path.clone(), p.file.rel_path.clone(), p.file.meta, p.file.value.clone()));
                for v in &p.visuals {
                    targets.push((v.file.path.clone(), v.file.rel_path.clone(), v.file.meta, v.file.value.clone()));
                }
            }
        }
        other => bail!("Invalid scope {other:?} (expected report | page | visual)"),
    }

    let mut modified = Vec::new();
    let mut total = 0usize;
    for (path, rel, meta, mut val) in targets {
        let mut c = 0usize;
        rewrite_field_refs_recursive(&mut val, old_entity, old_property, new_entity, new_property, &mut c);
        if c > 0 {
            write_json_atomic(&report.root_dir, &path, &val, meta)?;
            modified.push(rel);
            total += c;
        }
    }

    let label = match (old_property, new_property) {
        (Some(op), Some(np)) => format!("{old_entity}.{op} -> {new_entity}.{np}"),
        _ => format!("table {old_entity} -> {new_entity}"),
    };
    Ok(EditOutcome {
        modified_files: modified.clone(),
        summary: format!(
            "Replaced {label} ({total} references across {} file(s) in {scope} scope)",
            modified.len()
        ),
        created_id: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct FilterSummary {
    pub scope: String,
    pub location: String,
    pub index: usize,
    pub name: String,
    pub entity: Option<String>,
    pub property: Option<String>,
    pub field_kind: Option<String>,
    pub filter_type: Option<String>,
    pub hidden: bool,
    pub locked: bool,
    pub has_condition: bool,
}

fn extract_filters_from_val(val: &Value, scope: &str, location: &str, out: &mut Vec<FilterSummary>) {
    let Some(arr) = val.pointer("/filterConfig/filters").and_then(|v| v.as_array()) else {
        return;
    };
    for (i, f) in arr.iter().enumerate() {
        let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let (field_kind, entity, property) = if let Some(m) = f.pointer("/field/Measure") {
            (
                Some("Measure".to_string()),
                m.pointer("/Expression/SourceRef/Entity").and_then(|v| v.as_str()).map(str::to_string),
                m.get("Property").and_then(|v| v.as_str()).map(str::to_string),
            )
        } else if let Some(c) = f.pointer("/field/Column") {
            (
                Some("Column".to_string()),
                c.pointer("/Expression/SourceRef/Entity").and_then(|v| v.as_str()).map(str::to_string),
                c.get("Property").and_then(|v| v.as_str()).map(str::to_string),
            )
        } else {
            (None, None, None)
        };
        out.push(FilterSummary {
            scope: scope.to_string(),
            location: location.to_string(),
            index: i,
            name,
            entity,
            property,
            field_kind,
            filter_type: f.get("type").and_then(|v| v.as_str()).map(str::to_string),
            hidden: f.get("isHiddenInViewMode").and_then(|v| v.as_bool()).unwrap_or(false),
            locked: f.get("isLockedInViewMode").and_then(|v| v.as_bool()).unwrap_or(false),
            has_condition: f.pointer("/filter/Where").is_some(),
        });
    }
}

/// List filters across the entire report, a single page, or a single visual.
pub fn list_filters(
    report: &PbirReport,
    scope: Option<&str>,
    page_query: Option<&str>,
    visual_query: Option<&str>,
) -> Result<Vec<FilterSummary>> {
    let mut out = Vec::new();
    match scope {
        Some("report") => {
            if let Some(rj) = &report.report_json {
                extract_filters_from_val(&rj.value, "report", &rj.rel_path, &mut out);
            }
        }
        Some("page") => {
            let pq = page_query.ok_or_else(|| anyhow!("page required for page scope"))?;
            let p = report
                .find_page(pq)
                .ok_or_else(|| anyhow!("Page not found: {pq:?}"))?;
            extract_filters_from_val(&p.file.value, "page", &p.display_name, &mut out);
        }
        Some("visual") => {
            let vq = visual_query.ok_or_else(|| anyhow!("visual required for visual scope"))?;
            let v = report
                .find_visual(page_query, vq)
                .ok_or_else(|| anyhow!("Visual not found: {vq:?}"))?;
            extract_filters_from_val(&v.file.value, "visual", &format!("{}/{}", v.page_display_name, v.id), &mut out);
        }
        None | Some("all") => {
            if let Some(rj) = &report.report_json {
                extract_filters_from_val(&rj.value, "report", &rj.rel_path, &mut out);
            }
            for p in &report.pages {
                if page_query.is_some_and(|pq| !p.id.eq_ignore_ascii_case(pq) && !p.display_name.eq_ignore_ascii_case(pq)) {
                    continue;
                }
                extract_filters_from_val(&p.file.value, "page", &p.display_name, &mut out);
                for v in &p.visuals {
                    extract_filters_from_val(&v.file.value, "visual", &format!("{}/{}", p.display_name, v.id), &mut out);
                }
            }
        }
        Some(other) => bail!("Invalid filter scope {other:?} (expected all | report | page | visual)"),
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct BookmarkSummary {
    pub id: String,
    pub display_name: String,
    pub active_section: Option<String>,
    pub visual_count: usize,
    pub file: String,
}

/// List all bookmarks in the report.
pub fn list_bookmarks(report: &PbirReport) -> Vec<BookmarkSummary> {
    report
        .bookmarks
        .iter()
        .map(|b| BookmarkSummary {
            id: b.id.clone(),
            display_name: b.display_name.clone(),
            active_section: b.active_section.clone(),
            visual_count: b.referenced_visual_ids.len(),
            file: b.file.rel_path.clone(),
        })
        .collect()
}

/// Delete a bookmark by ID or display name (removes its `.bookmark.json` and unregisters from `bookmarks.json`).
pub fn delete_bookmark(report: &PbirReport, bookmark_query: &str) -> Result<EditOutcome> {
    let bm = report
        .bookmarks
        .iter()
        .find(|b| {
            b.id.eq_ignore_ascii_case(bookmark_query)
                || b.display_name.eq_ignore_ascii_case(bookmark_query)
        })
        .ok_or_else(|| anyhow!("Bookmark not found: {bookmark_query:?}"))?;

    let bookmarks_dir = report.report_dir.join("definition").join("bookmarks");
    let safe_file = crate::fs_safe::confine_existing_file(&bookmarks_dir, &bm.file.path)?;
    std::fs::remove_file(&safe_file)?;
    let mut modified = vec![bm.file.rel_path.clone()];

    if let Some(meta) = &report.bookmarks_meta {
        let mut mval = meta.value.clone();
        if let Some(items) = mval.get_mut("items").and_then(|v| v.as_array_mut()) {
            items.retain(|it| it.get("name").and_then(|v| v.as_str()) != Some(bm.id.as_str()));
        }
        write_json_atomic(&report.root_dir, &meta.path, &mval, meta.meta)?;
        modified.push(meta.rel_path.clone());
    }

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Deleted bookmark '{}' (id={})", bm.display_name, bm.id),
        created_id: None,
    })
}

/// Configure or clear drillthrough binding (`pageBinding.type = "Drillthrough"`) on a page.
pub fn set_drillthrough(
    report: &PbirReport,
    page_query: &str,
    entity: Option<&str>,
    property: Option<&str>,
    is_measure: bool,
    clear: bool,
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut pval = page.file.value.clone();
    let pobj = pval
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?;

    let summary = if clear {
        pobj.remove("pageBinding");
        format!("Cleared drillthrough pageBinding on '{}'", page.display_name)
    } else {
        let ent = entity.ok_or_else(|| anyhow!("entity required for set_drillthrough"))?;
        let prop = property.ok_or_else(|| anyhow!("property required for set_drillthrough"))?;
        let field_kind = if is_measure { "Measure" } else { "Column" };
        let bind_name = generate_pbir_id(&format!("drill:{}:{ent}:{prop}", page.id));
        let param_name = generate_pbir_id(&format!("param:{}:{ent}:{prop}", page.id));
        pobj.insert(
            "pageBinding".into(),
            json!({
                "name": bind_name,
                "type": "Drillthrough",
                "parameters": [{
                    "name": param_name,
                    "boundFilter": param_name,
                    "fieldExpr": {
                        field_kind: {
                            "Expression": { "SourceRef": { "Entity": ent } },
                            "Property": prop
                        }
                    }
                }]
            }),
        );
        format!("Configured drillthrough on '{}' for {ent}.{prop}", page.display_name)
    };

    write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary,
        created_id: None,
    })
}

/// Configure (or revert) a page as a Power BI Tooltip page.
pub fn set_tooltip(
    report: &PbirReport,
    page_query: &str,
    enable: bool,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let mut pval = page.file.value.clone();
    let pobj = pval
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?;

    let summary = if enable {
        let w = width.unwrap_or(320.0);
        let h = height.unwrap_or(240.0);
        require_positive_finite(w, "width")?;
        require_positive_finite(h, "height")?;
        let bind_name = generate_pbir_id(&format!("tooltip:{}", page.id));
        pobj.insert("type".into(), json!("Tooltip"));
        pobj.insert("displayOption".into(), json!("ActualSize"));
        pobj.insert("visibility".into(), json!("HiddenInViewMode"));
        pobj.insert("width".into(), json!(w));
        pobj.insert("height".into(), json!(h));
        pobj.insert(
            "pageBinding".into(),
            json!({
                "name": bind_name,
                "type": "Tooltip"
            }),
        );
        format!("Configured '{}' as Tooltip page ({w}x{h}, hidden)", page.display_name)
    } else {
        pobj.remove("type");
        pobj.remove("pageBinding");
        pobj.remove("visibility");
        pobj.insert("displayOption".into(), json!("FitToPage"));
        if let Some(w) = width {
            require_positive_finite(w, "width")?;
            pobj.insert("width".into(), json!(w));
        }
        if let Some(h) = height {
            require_positive_finite(h, "height")?;
            pobj.insert("height".into(), json!(h));
        }
        format!("Reverted '{}' from Tooltip page to standard page", page.display_name)
    };

    write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary,
        created_id: None,
    })
}

/// Deep-copy a page (and all its visuals with fresh PBIR IDs & remapped `parentGroupName`)
/// from `source_report` into `target_report`, registering it in `target_report`'s `pages.json`.
pub fn copy_page_between_reports(
    source_report: &PbirReport,
    source_page_query: &str,
    target_report: &PbirReport,
    new_display_name: Option<&str>,
) -> Result<EditOutcome> {
    let src = source_report
        .find_page(source_page_query)
        .ok_or_else(|| anyhow!("Source page not found: {source_page_query:?}"))?;
    let disp = new_display_name.unwrap_or(&src.display_name);
    let new_page_id = generate_pbir_id(&format!("copy-page:{}:{disp}", src.id));
    let pages_dir = target_report.report_dir.join("definition").join("pages");
    let new_page_dir = pages_dir.join(&new_page_id);
    let new_page_path = new_page_dir.join("page.json");

    let target_meta = target_report
        .pages_meta
        .as_ref()
        .map(|m| m.meta)
        .unwrap_or(src.file.meta);
    let mut page_val = src.file.value.clone();
    let pobj = page_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Source page.json is not a JSON object"))?;
    pobj.insert("name".into(), json!(new_page_id));
    pobj.insert("displayName".into(), json!(disp));

    // Pre-allocate fresh visual IDs so parentGroupName and visualInteractions stay consistent
    let mut id_map: HashMap<String, String> = HashMap::new();
    for vis in &src.visuals {
        let new_vid = generate_pbir_id(&format!("copy-vis:{new_page_id}:{}", vis.id));
        id_map.insert(vis.id.clone(), new_vid);
    }
    if let Some(ints) = pobj.get_mut("visualInteractions").and_then(|v| v.as_array_mut()) {
        for it in ints.iter_mut() {
            if let Some(obj) = it.as_object_mut() {
                for key in ["source", "target"] {
                    if let Some(old) = obj.get(key).and_then(|v| v.as_str()).map(str::to_string) {
                        if let Some(mapped) = id_map.get(&old) {
                            obj.insert(key.into(), json!(mapped));
                        }
                    }
                }
            }
        }
    }

    write_json_atomic(&target_report.root_dir, &new_page_path, &page_val, target_meta)?;
    let mut modified = vec![
        new_page_path
            .strip_prefix(&target_report.root_dir)
            .unwrap_or(&new_page_path)
            .to_string_lossy()
            .replace('\\', "/"),
    ];

    for vis in &src.visuals {
        let new_vid = &id_map[&vis.id];
        let mut vval = vis.file.value.clone();
        if let Some(obj) = vval.as_object_mut() {
            obj.insert("name".into(), json!(new_vid));
            if let Some(pg) = obj.get("parentGroupName").and_then(|v| v.as_str()).map(str::to_string) {
                if let Some(mapped) = id_map.get(&pg) {
                    obj.insert("parentGroupName".into(), json!(mapped));
                }
            }
        }
        let vpath = new_page_dir.join("visuals").join(new_vid).join("visual.json");
        write_json_atomic(&target_report.root_dir, &vpath, &vval, target_meta)?;
        modified.push(
            vpath
                .strip_prefix(&target_report.root_dir)
                .unwrap_or(&vpath)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }

    let pages_meta_path = pages_dir.join("pages.json");
    let mut pm_val = target_report
        .pages_meta
        .as_ref()
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/pagesMetadata/1.1.0/schema.json",
                "pageOrder": [],
                "activePageName": new_page_id
            })
        });
    let pm_obj = pm_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Target pages.json is not an object"))?;
    let order = pm_obj
        .entry("pageOrder")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("Target pages.json pageOrder is not an array"))?;
    order.push(json!(new_page_id));
    write_json_atomic(&target_report.root_dir, &pages_meta_path, &pm_val, target_meta)?;
    modified.push(
        pages_meta_path
            .strip_prefix(&target_report.root_dir)
            .unwrap_or(&pages_meta_path)
            .to_string_lossy()
            .replace('\\', "/"),
    );

    Ok(EditOutcome {
        modified_files: modified,
        summary: format!(
            "Copied page '{}' -> '{}' into {} (id={}, {} visuals)",
            src.display_name,
            disp,
            target_report.report_dir.display(),
            new_page_id,
            src.visuals.len()
        ),
        created_id: Some(new_page_id),
    })
}

/// Atomically rebind `definition.pbir` `datasetReference` between `byPath` (thick local PBIP)
/// and `byConnection` (published/thin Fabric semantic model).
pub fn rebind_model(
    report: &PbirReport,
    by_path: Option<&str>,
    connection_string: Option<&str>,
    semantic_model_id: Option<&str>,
) -> Result<EditOutcome> {
    let dp = report
        .definition_pbir
        .as_ref()
        .ok_or_else(|| anyhow!("definition.pbir not found"))?;
    if by_path.is_some() == connection_string.is_some() {
        bail!("Specify exactly one of by_path or connection_string");
    }
    let mut val = dp.value.clone();
    let obj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("definition.pbir is not an object"))?;

    let summary = if let Some(rel) = by_path {
        let clean = rel.trim();
        if clean.is_empty() {
            bail!("by_path cannot be empty");
        }
        obj.insert(
            "datasetReference".into(),
            json!({ "byPath": { "path": clean } }),
        );
        format!("Rebound definition.pbir to byPath '{clean}'")
    } else {
        let cs = connection_string.unwrap().trim();
        if cs.is_empty() {
            bail!("connection_string cannot be empty");
        }
        let mut conn = Map::new();
        conn.insert("connectionString".into(), json!(cs));
        if let Some(sm_id) = semantic_model_id {
            conn.insert("pbiModelDatabaseName".into(), json!(sm_id));
        }
        obj.insert(
            "datasetReference".into(),
            json!({ "byConnection": Value::Object(conn) }),
        );
        format!("Rebound definition.pbir to byConnection ({cs})")
    };

    write_json_atomic(&report.root_dir, &dp.path, &val, dp.meta)?;
    Ok(EditOutcome {
        modified_files: vec![dp.rel_path.clone()],
        summary,
        created_id: None,
    })
}

const ALLOWED_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "svg", "gif", "webp"];
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Copy an image file into `StaticResources/RegisteredResources/` and register it in `report.json` `resourcePackages`.
pub fn add_image(
    report: &PbirReport,
    source_image_path: &std::path::Path,
    asset_name: Option<&str>,
) -> Result<EditOutcome> {
    let rj = report
        .report_json
        .as_ref()
        .ok_or_else(|| anyhow!("definition/report.json not found"))?;
    let meta_fs = std::fs::symlink_metadata(source_image_path)
        .map_err(|e| anyhow!("Source image not found ({}): {e}", source_image_path.display()))?;
    if meta_fs.file_type().is_symlink() || !meta_fs.is_file() {
        bail!("Source image must be a regular file (not symlink): {}", source_image_path.display());
    }
    if meta_fs.len() > MAX_IMAGE_BYTES {
        bail!("Image exceeds 16 MiB limit ({} bytes)", meta_fs.len());
    }

    let raw_name = match asset_name {
        Some(n) => n.trim().to_string(),
        None => source_image_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("Cannot determine filename from {}", source_image_path.display()))?
            .to_string(),
    };
    if raw_name.is_empty()
        || raw_name.contains('/')
        || raw_name.contains('\\')
        || raw_name.contains("..")
    {
        bail!("Invalid image asset name: {raw_name:?}");
    }
    let ext = std::path::Path::new(&raw_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_IMAGE_EXTS.contains(&ext.as_str()) {
        bail!(
            "Unsupported image extension '.{ext}' (allowed: {})",
            ALLOWED_IMAGE_EXTS.join(", ")
        );
    }

    let reg_dir = report.report_dir.join("StaticResources").join("RegisteredResources");
    std::fs::create_dir_all(&reg_dir)?;
    let dst = crate::fs_safe::confine_path(&report.root_dir, &reg_dir.join(&raw_name))?;
    let bytes = std::fs::read(source_image_path)?;
    std::fs::write(&dst, &bytes)?;

    let mut rval = rj.value.clone();
    let robj = rval
        .as_object_mut()
        .ok_or_else(|| anyhow!("report.json is not an object"))?;
    let pkgs = robj
        .entry("resourcePackages")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("report.json resourcePackages is not an array"))?;

    let reg_pkg = if let Some(pos) = pkgs
        .iter()
        .position(|p| p.get("type").and_then(|v| v.as_str()) == Some("RegisteredResources"))
    {
        &mut pkgs[pos]
    } else {
        pkgs.push(json!({
            "name": "RegisteredResources",
            "type": "RegisteredResources",
            "items": []
        }));
        pkgs.last_mut().unwrap()
    };
    let items = reg_pkg
        .as_object_mut()
        .ok_or_else(|| anyhow!("RegisteredResources entry is not an object"))?
        .entry("items")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("RegisteredResources.items is not an array"))?;
    let item_entry = json!({
        "name": raw_name,
        "path": raw_name,
        "type": "Image"
    });
    if let Some(pos) = items
        .iter()
        .position(|i| i.get("name").and_then(|v| v.as_str()) == Some(raw_name.as_str()))
    {
        items[pos] = item_entry;
    } else {
        items.push(item_entry);
    }

    write_json_atomic(&report.root_dir, &rj.path, &rval, rj.meta)?;
    let dst_rel = dst
        .strip_prefix(&report.root_dir)
        .unwrap_or(&dst)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![dst_rel, rj.rel_path.clone()],
        summary: format!("Registered image '{raw_name}' in StaticResources/RegisteredResources and report.json"),
        created_id: Some(raw_name),
    })
}

/// Remove a registered image from `StaticResources/RegisteredResources/` and `report.json`.
pub fn remove_image(report: &PbirReport, asset_name: &str) -> Result<EditOutcome> {
    let rj = report
        .report_json
        .as_ref()
        .ok_or_else(|| anyhow!("definition/report.json not found"))?;
    let name = asset_name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        bail!("Invalid image asset name: {asset_name:?}");
    }
    let reg_dir = report.report_dir.join("StaticResources").join("RegisteredResources");
    let mut modified = Vec::new();
    let img_path = reg_dir.join(name);
    if img_path.exists() {
        let safe = crate::fs_safe::confine_existing_file(&reg_dir, &img_path)?;
        std::fs::remove_file(&safe)?;
        modified.push(
            safe.strip_prefix(&report.root_dir)
                .unwrap_or(&safe)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }

    let mut rval = rj.value.clone();
    let mut removed_entry = false;
    if let Some(pkgs) = rval.get_mut("resourcePackages").and_then(|v| v.as_array_mut()) {
        for pkg in pkgs.iter_mut() {
            if pkg.get("type").and_then(|v| v.as_str()) == Some("RegisteredResources") {
                if let Some(items) = pkg.get_mut("items").and_then(|v| v.as_array_mut()) {
                    let before = items.len();
                    items.retain(|i| {
                        i.get("name").and_then(|v| v.as_str()) != Some(name)
                            && i.get("path").and_then(|v| v.as_str()) != Some(name)
                    });
                    if items.len() < before {
                        removed_entry = true;
                    }
                }
            }
        }
    }
    if !removed_entry && modified.is_empty() {
        bail!("Image resource {name:?} not found on disk or in report.json");
    }
    write_json_atomic(&report.root_dir, &rj.path, &rval, rj.meta)?;
    modified.push(rj.rel_path.clone());
    Ok(EditOutcome {
        modified_files: modified,
        summary: format!("Removed image resource '{name}'"),
        created_id: None,
    })
}

/// Set page wallpaper (`objects.outspace`) solid color and/or registered image.
pub fn set_page_wallpaper(
    report: &PbirReport,
    page_query: &str,
    bg_hex: Option<&str>,
    transparency: Option<f64>,
    image_name: Option<&str>,
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    if bg_hex.is_none() && image_name.is_none() && transparency.is_none() {
        bail!("Provide bg_hex, transparency, and/or image_name for set_page_wallpaper");
    }
    if let Some(t) = transparency {
        require_finite(t, "transparency")?;
        if !(0.0..=100.0).contains(&t) {
            bail!("transparency must be between 0 and 100");
        }
    }
    let mut pval = page.file.value.clone();
    let props = pval
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json is not an object"))?
        .entry("objects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("page.json objects is not an object"))?
        .entry("outspace")
        .or_insert_with(|| json!([{ "properties": {} }]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("page.json objects.outspace is not an array"))?;
    if props.is_empty() {
        props.push(json!({ "properties": {} }));
    }
    let pmap = props[0]
        .as_object_mut()
        .ok_or_else(|| anyhow!("outspace[0] is not an object"))?
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("outspace[0].properties is not an object"))?;

    if let Some(hex) = bg_hex {
        let c = validate_hex_color(hex)?;
        pmap.insert(
            "color".into(),
            json!({ "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(&c) } } } } }),
        );
    }
    if let Some(t) = transparency {
        pmap.insert(
            "transparency".into(),
            json!({ "expr": { "Literal": { "Value": format!("{t}D") } } }),
        );
    }
    if let Some(img) = image_name {
        pmap.insert(
            "image".into(),
            json!({
                "image": {
                    "name": { "expr": { "Literal": { "Value": quote_pbir_literal(img) } } },
                    "url": {
                        "expr": {
                            "ResourcePackageItem": {
                                "PackageName": "RegisteredResources",
                                "PackageType": 1,
                                "ItemName": img
                            }
                        }
                    },
                    "scaling": { "expr": { "Literal": { "Value": "'Normal'" } } }
                }
            }),
        );
    }

    write_json_atomic(&report.root_dir, &page.file.path, &pval, page.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![page.file.rel_path.clone()],
        summary: format!("Updated wallpaper (outspace) on page '{}'", page.display_name),
        created_id: None,
    })
}

/// Create a standalone bookmark on a page with explicit capture flags (`data`, `display`, `current_page`)
/// and optional list of visual IDs to mark hidden in this bookmark.
pub fn create_bookmark(
    report: &PbirReport,
    display_name: &str,
    page_query: &str,
    capture_data: bool,
    capture_display: bool,
    capture_current_page: bool,
    hidden_visuals: &[String],
) -> Result<EditOutcome> {
    let page = report
        .find_page(page_query)
        .ok_or_else(|| anyhow!("Page not found: {page_query:?}"))?;
    let bm_id = generate_pbir_id(&format!("bookmark:{}:{display_name}", page.id));
    let bookmarks_dir = report.report_dir.join("definition").join("bookmarks");
    let bm_path = bookmarks_dir.join(format!("{bm_id}.bookmark.json"));
    let meta = report
        .bookmarks_meta
        .as_ref()
        .map(|m| m.meta)
        .unwrap_or(page.file.meta);

    let mut vis_containers = Map::new();
    for vq in hidden_visuals {
        let vis = report
            .find_visual(Some(&page.id), vq)
            .ok_or_else(|| anyhow!("Hidden visual not found on '{}': {vq:?}", page.display_name))?;
        vis_containers.insert(
            vis.id.clone(),
            json!({ "singleVisual": { "display": { "mode": "hidden" } } }),
        );
    }

    let mut section = Map::new();
    if !vis_containers.is_empty() {
        section.insert("visualContainers".into(), Value::Object(vis_containers));
    }
    let mut sections = Map::new();
    sections.insert(page.id.clone(), Value::Object(section));

    let mut options = Map::new();
    if !capture_data {
        options.insert("suppressData".into(), json!(true));
    }
    if !capture_display {
        options.insert("suppressDisplay".into(), json!(true));
    }
    if !capture_current_page {
        options.insert("suppressActiveSection".into(), json!(true));
    }

    let bm_val = json!({
        "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/bookmark/2.1.0/schema.json",
        "displayName": display_name,
        "name": bm_id,
        "options": Value::Object(options),
        "explorationState": {
            "version": "1.3",
            "activeSection": page.id,
            "sections": Value::Object(sections)
        }
    });
    write_json_atomic(&report.root_dir, &bm_path, &bm_val, meta)?;

    let meta_path = bookmarks_dir.join("bookmarks.json");
    let mut meta_val = report
        .bookmarks_meta
        .as_ref()
        .map(|m| m.value.clone())
        .unwrap_or_else(|| {
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/bookmarksMetadata/1.0.0/schema.json",
                "items": []
            })
        });
    let items = meta_val
        .as_object_mut()
        .ok_or_else(|| anyhow!("bookmarks.json is not an object"))?
        .entry("items")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("bookmarks.json items is not an array"))?;
    items.push(json!({ "name": bm_id }));
    write_json_atomic(&report.root_dir, &meta_path, &meta_val, meta)?;

    let bm_rel = bm_path
        .strip_prefix(&report.root_dir)
        .unwrap_or(&bm_path)
        .to_string_lossy()
        .replace('\\', "/");
    let meta_rel = meta_path
        .strip_prefix(&report.root_dir)
        .unwrap_or(&meta_path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![bm_rel, meta_rel],
        summary: format!("Created bookmark '{}' (id={bm_id}) on page '{}'", display_name, page.display_name),
        created_id: Some(bm_id),
    })
}

/// Update an existing bookmark's `displayName` and/or capture flags (`data`, `display`, `current_page`).
pub fn update_bookmark(
    report: &PbirReport,
    bookmark_query: &str,
    new_display_name: Option<&str>,
    capture_data: Option<bool>,
    capture_display: Option<bool>,
    capture_current_page: Option<bool>,
) -> Result<EditOutcome> {
    let bm = report
        .bookmarks
        .iter()
        .find(|b| {
            b.id.eq_ignore_ascii_case(bookmark_query)
                || b.display_name.eq_ignore_ascii_case(bookmark_query)
        })
        .ok_or_else(|| anyhow!("Bookmark not found: {bookmark_query:?}"))?;
    if new_display_name.is_none()
        && capture_data.is_none()
        && capture_display.is_none()
        && capture_current_page.is_none()
    {
        bail!("No bookmark updates provided");
    }

    let mut val = bm.file.value.clone();
    let obj = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("bookmark JSON is not an object"))?;
    let mut changes = Vec::new();
    if let Some(dn) = new_display_name {
        obj.insert("displayName".into(), json!(dn));
        changes.push(format!("displayName={dn:?}"));
    }
    let opts = obj
        .entry("options")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("bookmark.options is not an object"))?;
    for (flag, key, label) in [
        (capture_data, "suppressData", "data"),
        (capture_display, "suppressDisplay", "display"),
        (capture_current_page, "suppressActiveSection", "current_page"),
    ] {
        if let Some(cap) = flag {
            if cap {
                opts.remove(key);
            } else {
                opts.insert(key.into(), json!(true));
            }
            changes.push(format!("{label}={cap}"));
        }
    }

    write_json_atomic(&report.root_dir, &bm.file.path, &val, bm.file.meta)?;
    Ok(EditOutcome {
        modified_files: vec![bm.file.rel_path.clone()],
        summary: format!("Updated bookmark '{}' ({})", bm.display_name, changes.join(", ")),
        created_id: None,
    })
}

/// Set font face, size, and/or colour for a Power BI theme `textClasses.<level>`
/// (`callout` | `title` | `header` | `label` | `largeTitle` | `lightLabel`).
pub fn set_theme_fonts(
    report: &PbirReport,
    text_class: &str,
    font_face: Option<&str>,
    font_size: Option<f64>,
    color_hex: Option<&str>,
) -> Result<EditOutcome> {
    if font_face.is_none() && font_size.is_none() && color_hex.is_none() {
        bail!("Provide font_face, font_size, and/or color_hex");
    }
    if let Some(sz) = font_size {
        require_positive_finite(sz, "font_size")?;
    }
    let clean_color = match color_hex {
        Some(h) => Some(validate_hex_color(h)?),
        None => None,
    };

    let theme = report
        .themes
        .iter()
        .find(|t| t.rel_path.contains("RegisteredResources"))
        .or_else(|| report.themes.first())
        .ok_or_else(|| anyhow!("No theme JSON file found in report StaticResources"))?;

    let mut val = theme.value.clone();
    let cls = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme JSON is not an object"))?
        .entry("textClasses")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme textClasses is not an object"))?
        .entry(text_class.to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme textClasses[{text_class:?}] is not an object"))?;

    if let Some(ff) = font_face {
        cls.insert("fontFace".into(), json!(ff));
    }
    if let Some(sz) = font_size {
        cls.insert("fontSize".into(), json!(sz));
    }
    if let Some(c) = clean_color {
        cls.insert("color".into(), json!(c));
    }

    write_json_atomic(&report.root_dir, &theme.path, &val, theme.meta)?;
    Ok(EditOutcome {
        modified_files: vec![theme.rel_path.clone()],
        summary: format!("Updated theme textClasses.{text_class} in {}", theme.rel_path),
        created_id: None,
    })
}

fn pbir_prop_to_theme_val(v: &Value) -> Value {
    if let Some(hex) = v.pointer("/solid/color/expr/Literal/Value").and_then(|x| x.as_str()) {
        return json!({ "solid": { "color": crate::pbir::unquote_pbir_literal(hex) } });
    }
    if let Some(lit) = v.pointer("/expr/Literal/Value").and_then(|x| x.as_str()) {
        let t = lit.trim();
        if t == "true" {
            return json!(true);
        }
        if t == "false" {
            return json!(false);
        }
        if let Some(num) = t.strip_suffix('L') {
            if let Ok(i) = num.parse::<i64>() {
                return json!(i);
            }
        }
        if let Some(num) = t.strip_suffix('D').or_else(|| t.strip_suffix('M')) {
            if let Ok(f) = num.parse::<f64>() {
                return json!(f);
            }
        }
        return json!(crate::pbir::unquote_pbir_literal(t));
    }
    v.clone()
}

/// Promote a visual's `objects` and `visualContainerObjects` formatting into the report's
/// custom theme JSON under `visualStyles.<visualType>."*"` (supports `dry_run` preview).
pub fn push_visual_to_theme(
    report: &PbirReport,
    page_query: Option<&str>,
    visual_query: &str,
    dry_run: bool,
) -> Result<EditOutcome> {
    let vis = report
        .find_visual(page_query, visual_query)
        .ok_or_else(|| anyhow!("Visual not found: {visual_query:?}"))?;
    let theme = report
        .themes
        .iter()
        .find(|t| t.rel_path.contains("RegisteredResources"))
        .or_else(|| report.themes.first())
        .ok_or_else(|| anyhow!("No theme JSON file found in report StaticResources"))?;

    let mut promoted: Map<String, Value> = Map::new();
    for section_key in ["objects", "visualContainerObjects"] {
        if let Some(sec) = vis.file.value.pointer(&format!("/visual/{section_key}")).and_then(|v| v.as_object()) {
            for (obj_name, arr_val) in sec {
                // Skip visual-specific data/text bindings (general paragraphs, title text)
                if obj_name == "general" {
                    continue;
                }
                let Some(arr) = arr_val.as_array() else { continue };
                let Some(first) = arr.first() else { continue };
                if first.get("selector").is_some() {
                    continue;
                }
                let Some(props) = first.get("properties").and_then(|v| v.as_object()) else {
                    continue;
                };
                let mut tprops = Map::new();
                for (pk, pv) in props {
                    if obj_name == "title" && pk == "text" {
                        continue;
                    }
                    tprops.insert(pk.clone(), pbir_prop_to_theme_val(pv));
                }
                if !tprops.is_empty() {
                    promoted.insert(obj_name.clone(), Value::Array(vec![Value::Object(tprops)]));
                }
            }
        }
    }

    let keys: Vec<String> = promoted.keys().cloned().collect();
    if keys.is_empty() {
        bail!("Visual '{}' has no selector-less visual styling properties to push to theme", vis.id);
    }

    if dry_run {
        return Ok(EditOutcome {
            modified_files: vec![],
            summary: format!(
                "Dry-run: would push {} style group(s) ({}) from {} '{}' to theme visualStyles.{}.\"*\"",
                keys.len(),
                keys.join(", "),
                vis.visual_type,
                vis.id,
                vis.visual_type
            ),
            created_id: None,
        });
    }

    let mut tval = theme.value.clone();
    let star = tval
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme JSON is not an object"))?
        .entry("visualStyles")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme visualStyles is not an object"))?
        .entry(vis.visual_type.clone())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme visualStyles[{}] is not an object", vis.visual_type))?
        .entry("*".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("Theme visualStyles[{}].* is not an object", vis.visual_type))?;

    for (k, v) in promoted {
        star.insert(k, v);
    }
    write_json_atomic(&report.root_dir, &theme.path, &tval, theme.meta)?;
    Ok(EditOutcome {
        modified_files: vec![theme.rel_path.clone()],
        summary: format!(
            "Pushed {} style group(s) ({}) from '{}' into {} visualStyles.{}.\"*\"",
            keys.len(),
            keys.join(", "),
            vis.id,
            theme.rel_path,
            vis.visual_type
        ),
        created_id: None,
    })
}

/// Create or update a thin-report extension measure in `definition/reportExtensions.json`.
pub fn upsert_extension_measure(
    report: &PbirReport,
    entity: &str,
    name: &str,
    expression: &str,
    format_string: Option<&str>,
) -> Result<EditOutcome> {
    let ext_path = report.report_dir.join("definition").join("reportExtensions.json");
    let (mut val, meta) = if ext_path.exists() {
        let (text, m) = read_text_confined(&report.root_dir, &ext_path, MAX_TEXT_FILE_BYTES)?;
        (serde_json::from_str::<Value>(&text)?, m)
    } else {
        let m = report.report_json.as_ref().map(|r| r.meta).unwrap_or_default();
        (
            json!({
                "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/reportExtensions/1.0.0/schema.json",
                "entities": []
            }),
            m,
        )
    };

    let entities = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("reportExtensions.json is not an object"))?
        .entry("entities")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("reportExtensions.json entities is not an array"))?;

    let ent_entry = if let Some(pos) = entities
        .iter()
        .position(|e| e.get("name").and_then(|v| v.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(entity)))
    {
        &mut entities[pos]
    } else {
        entities.push(json!({ "name": entity, "measures": [] }));
        entities.last_mut().unwrap()
    };

    let measures = ent_entry
        .as_object_mut()
        .ok_or_else(|| anyhow!("Entity entry in reportExtensions.json is not an object"))?
        .entry("measures")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("Entity measures is not an array"))?;

    let mut mobj = Map::new();
    mobj.insert("name".into(), json!(name));
    mobj.insert("dataType".into(), json!("Double"));
    mobj.insert("expression".into(), json!(expression));
    if let Some(fs) = format_string {
        mobj.insert("formatString".into(), json!(fs));
    }

    if let Some(pos) = measures
        .iter()
        .position(|m| m.get("name").and_then(|v| v.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(name)))
    {
        measures[pos] = Value::Object(mobj);
    } else {
        measures.push(Value::Object(mobj));
    }

    write_json_atomic(&report.root_dir, &ext_path, &val, meta)?;
    let rel = ext_path
        .strip_prefix(&report.root_dir)
        .unwrap_or(&ext_path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![rel],
        summary: format!("Upserted extension measure '{entity}[{name}]' in reportExtensions.json"),
        created_id: Some(name.to_string()),
    })
}

/// Delete a thin-report extension measure from `definition/reportExtensions.json`.
pub fn delete_extension_measure(report: &PbirReport, entity: &str, name: &str) -> Result<EditOutcome> {
    let ext_path = report.report_dir.join("definition").join("reportExtensions.json");
    if !ext_path.exists() {
        bail!("definition/reportExtensions.json does not exist");
    }
    let (text, meta) = read_text_confined(&report.root_dir, &ext_path, MAX_TEXT_FILE_BYTES)?;
    let mut val: Value = serde_json::from_str(&text)?;
    let mut removed = false;
    if let Some(entities) = val.get_mut("entities").and_then(|v| v.as_array_mut()) {
        for ent in entities.iter_mut() {
            if ent.get("name").and_then(|v| v.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(entity)) {
                if let Some(measures) = ent.get_mut("measures").and_then(|v| v.as_array_mut()) {
                    let before = measures.len();
                    measures.retain(|m| !m.get("name").and_then(|v| v.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(name)));
                    if measures.len() < before {
                        removed = true;
                    }
                }
            }
        }
        entities.retain(|e| {
            e.get("measures")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
        });
    }
    if !removed {
        bail!("Extension measure '{entity}[{name}]' not found in reportExtensions.json");
    }
    write_json_atomic(&report.root_dir, &ext_path, &val, meta)?;
    let rel = ext_path
        .strip_prefix(&report.root_dir)
        .unwrap_or(&ext_path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(EditOutcome {
        modified_files: vec![rel],
        summary: format!("Deleted extension measure '{entity}[{name}]' from reportExtensions.json"),
        created_id: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemaUpgradeEntry {
    pub file: String,
    pub old_schema: String,
    pub new_schema: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemaUpgradeReport {
    pub dry_run: bool,
    pub upgraded: Vec<SchemaUpgradeEntry>,
}

fn parse_semver_triple(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// Bulk-upgrade Microsoft Fabric PBIR `$schema` URLs across all JSON files in the report
/// to latest published versions (never downgrades a newer version; supports `dry_run`).
pub fn upgrade_schemas(
    report: &PbirReport,
    version_overrides: &HashMap<String, String>,
    dry_run: bool,
) -> Result<SchemaUpgradeReport> {
    static SCHEMA_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCHEMA_RE.get_or_init(|| {
        Regex::new(r"^(https://developer\.microsoft\.com/json-schemas/fabric/item/report/(?:definition/)?)([A-Za-z0-9_-]+)/(\d+\.\d+\.\d+)/schema\.json$").unwrap()
    });

    let defaults: HashMap<&str, &str> = HashMap::from([
        ("definitionProperties", "2.0.0"),
        ("report", "3.3.0"),
        ("pagesMetadata", "1.1.0"),
        ("page", "2.1.0"),
        ("visualContainer", "2.13.0"),
        ("bookmarksMetadata", "1.0.0"),
        ("bookmark", "2.1.0"),
        ("reportExtensions", "1.0.0"),
    ]);
    for (k, v) in version_overrides {
        if parse_semver_triple(v).is_none() {
            bail!("Invalid target semver {v:?} for schema kind {k:?}");
        }
    }

    let mut upgraded = Vec::new();
    for jf in &report.all_json_files {
        let Some(ref cur_url) = jf.schema_url else {
            continue;
        };
        let Some(cap) = re.captures(cur_url) else {
            continue;
        };
        let prefix = &cap[1];
        let kind = &cap[2];
        let cur_ver = &cap[3];
        let target_ver = version_overrides
            .get(kind)
            .map(|s| s.as_str())
            .or_else(|| defaults.get(kind).copied());
        let Some(tver) = target_ver else {
            continue;
        };
        let (Some(cv), Some(tv)) = (parse_semver_triple(cur_ver), parse_semver_triple(tver)) else {
            continue;
        };
        // Never downgrade a newer version unless explicitly overridden
        if tv <= cv && !version_overrides.contains_key(kind) {
            continue;
        }
        if tv == cv {
            continue;
        }
        let new_url = format!("{prefix}{kind}/{tver}/schema.json");
        if !dry_run {
            let mut val = jf.value.clone();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("$schema".into(), json!(new_url));
                write_json_atomic(&report.root_dir, &jf.path, &val, jf.meta)?;
            }
        }
        upgraded.push(SchemaUpgradeEntry {
            file: jf.rel_path.clone(),
            old_schema: cur_url.clone(),
            new_schema: new_url,
        });
    }

    Ok(SchemaUpgradeReport { dry_run, upgraded })
}
