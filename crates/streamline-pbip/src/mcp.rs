use anyhow::{Result, bail};
use pbip_core::diff_harvest;
use pbip_core::edit;
use pbip_core::enterprise;
use pbip_core::fs_safe::confine_path;
use pbip_core::graph;
use pbip_core::inspect;
use pbip_core::lineage_docs;
use pbip_core::lint::{ValidateOptions, validate_report_with_registry};
use pbip_core::pbir::{PbirReport, VisualPosition};
use pbip_core::sarif;
use pbip_core::schema::SchemaRegistry;
use pbip_core::templates::{DEFAULT_VISUAL_SCHEMA, SUPPORTED_VISUAL_TEMPLATES};
use pbip_core::tmdl::TmdlModel;
use pbip_core::wireframe;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_MSG_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
const MAX_HEADER_LINES: usize = 32;
const SUPPORTED_PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Ndjson,
    ContentLength,
}

#[derive(Debug, Serialize)]
struct ToolDef {
    name: &'static str,
    description: &'static str,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn looks_like_rpc(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        m.get("jsonrpc").and_then(|x| x.as_str()) == Some("2.0")
            && (m.contains_key("method") || m.contains_key("result") || m.contains_key("error"))
    })
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                reader.consume(take);
                bail!("Line exceeded max limit of {max_bytes} bytes");
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = avail.len();
        if total + len > max_bytes {
            reader.consume(len);
            bail!("Line exceeded max limit of {max_bytes} bytes");
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
        total += len;
    }
}

enum ReadOutcome {
    Eof,
    Message(Value, Framing),
    ParseError(String, Framing),
}

async fn read_mcp_message<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<ReadOutcome> {
    let mut line_buf = Vec::with_capacity(4096);
    loop {
        let n = match read_bounded_line(reader, &mut line_buf, MAX_MSG_BYTES).await {
            Ok(n) => n,
            Err(e) => return Ok(ReadOutcome::ParseError(e.to_string(), Framing::Ndjson)),
        };
        if n == 0 {
            return Ok(ReadOutcome::Eof);
        }
        let line_lossy = String::from_utf8_lossy(&line_buf);
        let trimmed = line_lossy.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("content-length:") {
            let len_str = trimmed.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            let content_len: usize = match len_str.parse() {
                Ok(l) => l,
                Err(_) => {
                    return Ok(ReadOutcome::ParseError(
                        format!("Invalid Content-Length: {len_str:?}"),
                        Framing::ContentLength,
                    ));
                }
            };
            if content_len > MAX_MSG_BYTES {
                return Ok(ReadOutcome::ParseError(
                    format!("Content-Length {content_len} exceeds limit {MAX_MSG_BYTES}"),
                    Framing::ContentLength,
                ));
            }
            let mut hbuf = Vec::new();
            let mut header_count = 0usize;
            loop {
                header_count += 1;
                if header_count > MAX_HEADER_LINES {
                    return Ok(ReadOutcome::ParseError(
                        format!("Header count exceeded maximum of {MAX_HEADER_LINES}"),
                        Framing::ContentLength,
                    ));
                }
                let h = match read_bounded_line(reader, &mut hbuf, MAX_HEADER_LINE_BYTES).await {
                    Ok(h) => h,
                    Err(e) => return Ok(ReadOutcome::ParseError(e.to_string(), Framing::ContentLength)),
                };
                if h == 0 {
                    return Ok(ReadOutcome::Eof);
                }
                if hbuf == b"\r\n" || hbuf == b"\n" {
                    break;
                }
            }
            if content_len == 0 {
                continue;
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).await?;
            let slice = body.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&body);
            match serde_json::from_slice::<Value>(slice) {
                Ok(v) if looks_like_rpc(&v) => return Ok(ReadOutcome::Message(v, Framing::ContentLength)),
                Ok(_) => {
                    return Ok(ReadOutcome::ParseError(
                        "Invalid JSON-RPC 2.0 envelope".into(),
                        Framing::ContentLength,
                    ));
                }
                Err(e) => {
                    return Ok(ReadOutcome::ParseError(
                        format!("JSON parse error: {e}"),
                        Framing::ContentLength,
                    ));
                }
            }
        }
        if trimmed.starts_with('{') {
            let slice = line_buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&line_buf);
            match serde_json::from_slice::<Value>(slice) {
                Ok(v) if looks_like_rpc(&v) => return Ok(ReadOutcome::Message(v, Framing::Ndjson)),
                Ok(_) => {
                    return Ok(ReadOutcome::ParseError(
                        "Invalid JSON-RPC 2.0 envelope".into(),
                        Framing::Ndjson,
                    ));
                }
                Err(e) => {
                    return Ok(ReadOutcome::ParseError(
                        format!("JSON parse error: {e}"),
                        Framing::Ndjson,
                    ));
                }
            }
        }
    }
}

async fn write_mcp_message<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &Value,
    framing: Framing,
) -> Result<()> {
    let body = serde_json::to_string(msg)?;
    match framing {
        Framing::Ndjson => {
            writer.write_all(body.as_bytes()).await?;
            writer.write_all(b"\n").await?;
        }
        Framing::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", body.len());
            writer.write_all(header.as_bytes()).await?;
            writer.write_all(body.as_bytes()).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "pbip_validate",
            description: "Validate a Power BI PBIP/PBIR report + sibling TMDL semantic model: official Microsoft $schema validation, cross-layer --fields check, TMDL syntax, Desktop-trap linter (z-order occlusion, overlaps, unquoted literals, stale bookmarks, textbox drift), and .pbip-contract.toml invariants.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to .pbip file, *.Report folder, or parent directory" },
                    "check_schema": { "type": "boolean", "default": true },
                    "check_fields": { "type": "boolean", "default": true },
                    "check_layout": { "type": "boolean", "default": true },
                    "offline": { "type": "boolean", "default": false }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "pbip_inspect",
            description: "Inspect a PBIP report in compact structured JSON: overview of pages/visuals/TMDL, or detailed visuals + coordinates + bound fields for one page.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to .pbip, *.Report, or parent folder" },
                    "page": { "type": "string", "description": "Optional page ID or displayName for per-visual breakdown" }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "pbip_edit",
            description: "Safely edit a PBIP report atomically (preserving CRLF/BOM): title, style, textbox, page bg, create/rename/clone/delete/configure/copy page, drillthrough/tooltip, create/clone/move/delete visual, bind/replace visual fields, sort, cardVisual reference labels, visual interactions, clear overrides, list/add/remove filters, filter pane, list/delete bookmarks, audit/replace fonts, theme colors, rebind model, generic JSON Pointer set_property, or role-aware hex recolour.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "operation": {
                        "type": "string",
                        "enum": [
                            "set_title", "set_style", "set_textbox", "set_page_bg", "set_page_wallpaper",
                            "create_page", "rename_page", "clone_page", "copy_page_from", "delete_page", "set_page",
                            "set_drillthrough", "set_tooltip",
                            "create_visual", "clone_visual", "move_visual", "delete_visual",
                            "bind_field", "replace_field", "set_sort", "set_card_reference",
                            "list_interactions", "set_interaction", "clear_overrides",
                            "list_filters", "add_filter", "remove_filter", "set_filter_pane",
                            "list_bookmarks", "create_bookmark", "update_bookmark", "delete_bookmark",
                            "add_image", "remove_image",
                            "audit_fonts", "replace_font", "set_theme_colors", "set_theme_fonts", "push_visual_to_theme",
                            "upsert_extension_measure", "delete_extension_measure",
                            "upgrade_schemas", "rebind",
                            "set_property", "recolour"
                        ]
                    },
                    "scope": { "type": "string", "enum": ["all", "report", "page", "visual"] },
                    "page": { "type": "string" },
                    "target_page": { "type": "string" },
                    "source_path": { "type": "string" },
                    "source_page": { "type": "string" },
                    "visual": { "type": "string" },
                    "source_visual": { "type": "string" },
                    "target_visual": { "type": "string" },
                    "interaction_type": { "type": "string", "enum": ["NoFilter", "DataFilter", "HighlightFilter"] },
                    "title": { "type": "string" },
                    "show": { "type": "boolean", "default": true },
                    "bg_hex": { "type": "string" },
                    "transparency": { "type": "number", "default": 0.0 },
                    "border_hex": { "type": "string" },
                    "border_radius": { "type": "number" },
                    "body": { "type": "string" },
                    "bold_colon_prefix": { "type": "boolean", "default": false },
                    "new_name": { "type": "string" },
                    "visibility": { "type": "string", "enum": ["Visible", "HiddenInViewMode"] },
                    "set_landing": { "type": "boolean", "default": false },
                    "order_index": { "type": "integer", "minimum": 0 },
                    "expanded": { "type": "boolean", "default": false },
                    "visual_type": { "type": "string", "enum": SUPPORTED_VISUAL_TEMPLATES },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "z": { "type": "number" },
                    "width": { "type": "number" },
                    "height": { "type": "number" },
                    "role": { "type": "string" },
                    "entity": { "type": "string" },
                    "property": { "type": "string" },
                    "old_entity": { "type": "string" },
                    "old_property": { "type": "string" },
                    "new_entity": { "type": "string" },
                    "new_property": { "type": "string" },
                    "is_measure": { "type": "boolean", "default": true },
                    "descending": { "type": "boolean", "default": true },
                    "display_name": { "type": "string" },
                    "replace_index": { "type": "integer", "minimum": 0 },
                    "remove_index": { "type": "integer", "minimum": 0 },
                    "selector_metadata": { "type": "string" },
                    "selector_id": { "type": "string" },
                    "font_size": { "type": "number" },
                    "bold": { "type": "boolean" },
                    "color_entity": { "type": "string" },
                    "color_property": { "type": "string" },
                    "clear_fonts": { "type": "boolean", "default": false },
                    "clear_colors": { "type": "boolean", "default": false },
                    "clear": { "type": "boolean", "default": false },
                    "enable": { "type": "boolean", "default": true },
                    "bookmark": { "type": "string" },
                    "by_path": { "type": "string" },
                    "connection_string": { "type": "string" },
                    "semantic_model_id": { "type": "string" },
                    "values": { "type": "array", "items": { "type": "string" } },
                    "numeric": { "type": "boolean", "default": false },
                    "exclude": { "type": "boolean", "default": false },
                    "hidden": { "type": "boolean", "default": false },
                    "locked": { "type": "boolean", "default": false },
                    "filter_selector": { "type": "string" },
                    "old_font": { "type": "string" },
                    "new_font": { "type": "string" },
                    "data_colors": { "type": "array", "items": { "type": "string" } },
                    "foreground": { "type": "string" },
                    "table_accent": { "type": "string" },
                    "good": { "type": "string" },
                    "neutral": { "type": "string" },
                    "bad": { "type": "string" },
                    "json_pointer": { "type": "string" },
                    "value": {},
                    "image_path": { "type": "string" },
                    "image_name": { "type": "string" },
                    "capture_data": { "type": "boolean" },
                    "capture_display": { "type": "boolean" },
                    "capture_current_page": { "type": "boolean" },
                    "hidden_visuals": { "type": "array", "items": { "type": "string" } },
                    "text_class": { "type": "string" },
                    "font_face": { "type": "string" },
                    "color": { "type": "string" },
                    "expression": { "type": "string" },
                    "format_string": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false },
                    "schema_overrides": { "type": "object", "additionalProperties": { "type": "string" } },
                    "color_map": { "type": "object", "additionalProperties": { "type": "string" } },
                    "role_filter": { "type": "string" }
                },
                "required": ["path", "operation"]
            }),
        },
        ToolDef {
            name: "pbip_layout",
            description: "Move, resize, reorder z-index, or align/distribute visuals on a PBIR page atomically.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "operation": { "type": "string", "enum": ["move_resize", "align"] },
                    "page": { "type": "string" },
                    "visual": { "type": "string" },
                    "visuals": { "type": "array", "items": { "type": "string" } },
                    "align_mode": { "type": "string", "enum": ["left", "right", "top", "bottom", "distribute_h", "distribute_v"] },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "z": { "type": "number" },
                    "width": { "type": "number" },
                    "height": { "type": "number" }
                },
                "required": ["path", "operation"]
            }),
        },
        ToolDef {
            name: "pbip_release",
            description: "Atomically bump report release version across TMDL Version measure + Report Information Release Notes. Explicitly notifies if no Report Information page exists, and optionally scaffolds a clean default Report Information page (inheriting active theme).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "version": { "type": "string", "description": "Semver string e.g. '1.2.0'" },
                    "note": { "type": "string", "description": "Concise release note summary" },
                    "init_info_page": { "type": "boolean", "default": false, "description": "Scaffold default Report Information page if none exists" }
                },
                "required": ["path", "version", "note"]
            }),
        },
        ToolDef {
            name: "pbip_analyze",
            description: "Phase 2 intelligence suite: where_used (blast radius), audit_unused (transitive model slimmer), rename_field (atomic TMDL+PBIR rename), bpa (TMDL BPA + perf scorecard), wireframe (SVG page layout), diff (semantic git diff), harvest (Desktop save JSON delta), lineage (SQL/M->TMDL->Visuals + Mermaid), export_docs (Markdown data dictionary), space (structure-aware uniform spacing), and bookmark_switch.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "operation": {
                        "type": "string",
                        "enum": ["where_used", "audit_unused", "rename_field", "bpa", "wireframe", "diff", "harvest", "lineage", "export_docs", "space", "bookmark_switch"]
                    },
                    "query": { "type": "string", "description": "Field/table/measure for where_used (e.g. 'Sales[Net Revenue]' or '[Net Revenue]')" },
                    "table": { "type": "string" },
                    "old_name": { "type": "string" },
                    "new_name": { "type": "string" },
                    "is_measure": { "type": "boolean", "default": true },
                    "dry_run": { "type": "boolean", "default": true },
                    "page": { "type": "string" },
                    "dark_mode": { "type": "boolean", "default": true },
                    "base_ref": { "type": "string", "default": "HEAD" },
                    "gap_px": { "type": "number", "default": 12.0 },
                    "fit": { "type": "boolean", "default": false, "description": "For space: proportionally scale visual widths & heights to fill the page canvas cleanly" },
                    "visual_a": { "type": "string" },
                    "visual_b": { "type": "string" },
                    "label_a": { "type": "string" },
                    "label_b": { "type": "string" }
                },
                "required": ["path", "operation"]
            }),
        },
        ToolDef {
            name: "pbip_enterprise",
            description: "Enterprise governance & QA suite: direct_lake (Import->Direct Lake readiness analyzer), fleet_audit (multi-report workspace governance & cross-report metric drift), warehouse_drift (live SQL warehouse schema vs TMDL drift check), reconcile (SQL-to-visual assertion evaluator), and sarif (SARIF 2.1.0 validation output).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "PBIP path (or workspace directory for fleet_audit, or JSON spec path for reconcile)" },
                    "operation": {
                        "type": "string",
                        "enum": ["direct_lake", "fleet_audit", "warehouse_drift", "reconcile", "sarif", "check_update"]
                    },
                    "warehouse_schema": {
                        "type": "array",
                        "description": "Array of {table, schema?, columns: [{name, data_type}]} for warehouse_drift"
                    },
                    "offline": { "type": "boolean", "default": false },
                    "force": { "type": "boolean", "default": false, "description": "Bypass 24h update-check cache for check_update" }
                },
                "required": ["operation"]
            }),
        },
        ToolDef {
            name: "pbip_schema",
            description: "Query valid properties from Microsoft's official cached PBIR JSON schemas, or list canonical Power BI core visual types and their PBIR queryState data roles.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "schema_url": { "type": "string", "description": "Microsoft Fabric PBIR $schema URL (defaults to visualContainer 2.11.0)" },
                    "query": { "type": "string", "description": "Optional property or definition name filter (e.g. 'title', 'border', 'position')" },
                    "offline": { "type": "boolean", "default": false },
                    "list_types": { "type": "boolean", "default": false, "description": "List all canonical Power BI core visual types and their PBIR data roles" },
                    "roles_for": { "type": "string", "description": "Return canonical PBIR data roles for a specific visualType (e.g. 'lineClusteredColumnComboChart')" }
                }
            }),
        },
    ]
}

#[derive(Debug, Clone)]
struct WorkspaceRoot {
    orig: PathBuf,
    canon: PathBuf,
}

fn check_workspace_boundary(workspace_roots: &[WorkspaceRoot], raw_path: &str) -> Result<PathBuf> {
    let p = Path::new(raw_path);
    if workspace_roots.is_empty() {
        return Ok(p.to_path_buf());
    }
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        bail!("Path traversal component '..' rejected: {raw_path:?}");
    }
    if p.is_absolute() {
        for root in workspace_roots {
            if p == root.orig {
                return Ok(root.canon.clone());
            }
            if let Ok(rel) = p.strip_prefix(&root.orig) {
                if let Ok(confined) = confine_path(&root.canon, rel) {
                    return Ok(confined);
                }
            }
            if let Ok(confined) = confine_path(&root.canon, p) {
                return Ok(confined);
            }
        }
        let allowed: Vec<String> = workspace_roots
            .iter()
            .map(|r| r.canon.display().to_string())
            .collect();
        bail!(
            "Path {} is outside allowed workspace roots [{}]",
            p.display(),
            allowed.join(", ")
        );
    }

    // Relative path: prefer the first root where the confined path already exists, else primary root.
    let mut first_valid: Option<PathBuf> = None;
    for root in workspace_roots {
        if let Ok(confined) = confine_path(&root.canon, p) {
            if confined.exists() {
                return Ok(confined);
            }
            if first_valid.is_none() {
                first_valid = Some(confined);
            }
        }
    }
    first_valid.ok_or_else(|| anyhow::anyhow!("Path {} is outside allowed workspace roots", p.display()))
}

async fn handle_tool(
    name: &str,
    args: &Value,
    workspace_roots: &[WorkspaceRoot],
    registry: &mut SchemaRegistry,
) -> Result<Value> {
    match name {
        "pbip_validate" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let report = PbirReport::load(&path)?;
            let (model, model_err) = match report.semantic_model_dir.as_deref() {
                Some(d) => match TmdlModel::load(d) {
                    Ok(m) => (Some(m), None),
                    Err(e) => (None, Some(e.to_string())),
                },
                None => (None, None),
            };
            let opts = ValidateOptions {
                check_schema: args.get("check_schema").and_then(|v| v.as_bool()).unwrap_or(true),
                check_fields: args.get("check_fields").and_then(|v| v.as_bool()).unwrap_or(true),
                check_layout: args.get("check_layout").and_then(|v| v.as_bool()).unwrap_or(true),
                check_tmdl: true,
                check_contracts: true,
                offline: args.get("offline").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            let res = validate_report_with_registry(
                &report,
                model.as_ref(),
                model_err.as_deref(),
                &opts,
                Some(registry),
            )
            .await?;
            Ok(serde_json::to_value(res)?)
        }
        "pbip_inspect" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let report = PbirReport::load(&path)?;
            if let Some(page) = args.get("page").and_then(|v| v.as_str()) {
                let detail = inspect::build_page_detail(&report, page)
                    .ok_or_else(|| anyhow::anyhow!("Page not found: {page:?}"))?;
                Ok(serde_json::to_value(detail)?)
            } else {
                let model = match report.semantic_model_dir.as_deref() {
                    Some(d) => Some(TmdlModel::load(d)?),
                    None => None,
                };
                let ov = inspect::build_overview(&report, model.as_ref());
                Ok(serde_json::to_value(ov)?)
            }
        }
        "pbip_edit" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let op = args.get("operation").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("operation required"))?;
            let report = PbirReport::load(&path)?;
            let page = args.get("page").and_then(|v| v.as_str());
            let visual = args.get("visual").and_then(|v| v.as_str());
            let out = match op {
                "set_title" => edit::set_visual_title(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("title").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("title required"))?,
                    args.get("show").and_then(|v| v.as_bool()).unwrap_or(true),
                )?,
                "set_style" => edit::set_visual_style(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("bg_hex").and_then(|v| v.as_str()),
                    args.get("border_hex").and_then(|v| v.as_str()),
                    args.get("border_radius").and_then(|v| v.as_f64()),
                )?,
                "set_textbox" => edit::set_textbox_text(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("body").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("body required"))?,
                    args.get("bold_colon_prefix").and_then(|v| v.as_bool()).unwrap_or(false),
                )?,
                "set_page_bg" => edit::set_page_background(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("bg_hex").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("bg_hex required"))?,
                    args.get("transparency").and_then(|v| v.as_f64()).unwrap_or(0.0),
                )?,
                "create_page" => edit::create_page(
                    &report,
                    args.get("new_name").or_else(|| args.get("title")).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name required"))?,
                    args.get("width").and_then(|v| v.as_f64()).unwrap_or(1280.0),
                    args.get("height").and_then(|v| v.as_f64()).unwrap_or(720.0),
                    args.get("bg_hex").and_then(|v| v.as_str()),
                )?,
                "rename_page" => edit::rename_page(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("new_name").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name required"))?,
                )?,
                "create_visual" => edit::create_visual(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("visual_type").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("visual_type required"))?,
                    VisualPosition {
                        x: args.get("x").and_then(|v| v.as_f64()).unwrap_or(24.0),
                        y: args.get("y").and_then(|v| v.as_f64()).unwrap_or(96.0),
                        z: args.get("z").and_then(|v| v.as_f64()).unwrap_or(1000.0),
                        width: args.get("width").and_then(|v| v.as_f64()).unwrap_or(400.0),
                        height: args.get("height").and_then(|v| v.as_f64()).unwrap_or(240.0),
                        tab_order: Some(0),
                    },
                    args.get("title").and_then(|v| v.as_str()),
                    args.get("entity").and_then(|v| v.as_str()),
                    args.get("property").and_then(|v| v.as_str()),
                    args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(true),
                    args.get("body").and_then(|v| v.as_str()),
                )?,
                "recolour" => {
                    let cmap_obj = args
                        .get("color_map")
                        .and_then(|v| v.as_object())
                        .ok_or_else(|| anyhow::anyhow!("color_map object required"))?;
                    let mut map = HashMap::new();
                    for (k, v) in cmap_obj {
                        let s = v.as_str().ok_or_else(|| {
                            anyhow::anyhow!("color_map[{k:?}] must be a hex colour string")
                        })?;
                        map.insert(k.clone(), s.to_string());
                    }
                    edit::recolour_hex(&report, &map, args.get("role_filter").and_then(|v| v.as_str()))?
                }
                "clone_page" => edit::clone_page(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("new_name").or_else(|| args.get("title")).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name required"))?,
                )?,
                "delete_page" => edit::delete_page(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                )?,
                "set_page" => edit::set_page_meta(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("visibility").and_then(|v| v.as_str()),
                    args.get("width").and_then(|v| v.as_f64()),
                    args.get("height").and_then(|v| v.as_f64()),
                    args.get("set_landing").and_then(|v| v.as_bool()).unwrap_or(false),
                    args.get("order_index").and_then(|v| v.as_u64()).map(|n| n as usize),
                )?,
                "clone_visual" => edit::clone_visual(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("target_page").and_then(|v| v.as_str()),
                    args.get("x").and_then(|v| v.as_f64()),
                    args.get("y").and_then(|v| v.as_f64()),
                )?,
                "delete_visual" => edit::delete_visual(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                )?,
                "bind_field" => edit::bind_visual_field(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("role").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("role required"))?,
                    args.get("entity").and_then(|v| v.as_str()),
                    args.get("property").and_then(|v| v.as_str()),
                    args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(true),
                    args.get("display_name").and_then(|v| v.as_str()),
                    args.get("replace_index").and_then(|v| v.as_u64()).map(|n| n as usize),
                    args.get("remove_index").and_then(|v| v.as_u64()).map(|n| n as usize),
                )?,
                "set_filter_pane" => edit::set_filter_pane(
                    &report,
                    args.get("expanded").and_then(|v| v.as_bool()).unwrap_or(false),
                )?,
                "move_visual" => edit::move_visual_to_page(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("target_page").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("target_page required"))?,
                    args.get("x").and_then(|v| v.as_f64()),
                    args.get("y").and_then(|v| v.as_f64()),
                )?,
                "add_filter" => {
                    let vals: Vec<String> = args
                        .get("values")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    edit::add_filter(
                        &report,
                        args.get("scope").and_then(|v| v.as_str()).unwrap_or("page"),
                        page,
                        visual,
                        args.get("entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("entity required"))?,
                        args.get("property").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("property required"))?,
                        args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(false),
                        &vals,
                        args.get("numeric").and_then(|v| v.as_bool()).unwrap_or(false),
                        args.get("exclude").and_then(|v| v.as_bool()).unwrap_or(false),
                        args.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false),
                        args.get("locked").and_then(|v| v.as_bool()).unwrap_or(false),
                    )?
                }
                "remove_filter" => edit::remove_filter(
                    &report,
                    args.get("scope").and_then(|v| v.as_str()).unwrap_or("page"),
                    page,
                    visual,
                    args.get("filter_selector").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("filter_selector required"))?,
                )?,
                "audit_fonts" => {
                    return Ok(serde_json::to_value(edit::audit_fonts(&report))?);
                }
                "replace_font" => edit::replace_font(
                    &report,
                    args.get("old_font").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("old_font required"))?,
                    args.get("new_font").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_font required"))?,
                )?,
                "set_theme_colors" => {
                    let dc: Option<Vec<String>> = args.get("data_colors").and_then(|v| v.as_array()).map(|a| {
                        a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
                    });
                    edit::set_theme_colors(
                        &report,
                        dc.as_deref(),
                        args.get("bg_hex").and_then(|v| v.as_str()),
                        args.get("foreground").and_then(|v| v.as_str()),
                        args.get("table_accent").and_then(|v| v.as_str()),
                        args.get("good").and_then(|v| v.as_str()),
                        args.get("neutral").and_then(|v| v.as_str()),
                        args.get("bad").and_then(|v| v.as_str()),
                    )?
                }
                "set_property" => edit::set_property(
                    &report,
                    args.get("scope").and_then(|v| v.as_str()).unwrap_or("visual"),
                    page,
                    visual,
                    args.get("json_pointer").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("json_pointer required"))?,
                    args.get("value").cloned().ok_or_else(|| anyhow::anyhow!("value required"))?,
                )?,
                "list_interactions" => {
                    let list = edit::list_interactions(
                        &report,
                        page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    )?;
                    return Ok(serde_json::to_value(list)?);
                }
                "set_interaction" => edit::set_interaction(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("source_visual").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("source_visual required"))?,
                    args.get("target_visual").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("target_visual required"))?,
                    args.get("interaction_type").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("interaction_type required"))?,
                )?,
                "set_card_reference" => edit::set_card_reference(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("selector_metadata").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("selector_metadata required"))?,
                    args.get("selector_id").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("selector_id required"))?,
                    args.get("entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("entity required"))?,
                    args.get("property").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("property required"))?,
                    args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(true),
                    args.get("font_size").and_then(|v| v.as_f64()),
                    args.get("bold").and_then(|v| v.as_bool()),
                    args.get("color_entity").and_then(|v| v.as_str()),
                    args.get("color_property").and_then(|v| v.as_str()),
                )?,
                "set_sort" => edit::set_sort(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("entity required"))?,
                    args.get("property").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("property required"))?,
                    args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(true),
                    args.get("descending").and_then(|v| v.as_bool()).unwrap_or(true),
                )?,
                "clear_overrides" => edit::clear_overrides(
                    &report,
                    page,
                    visual,
                    args.get("clear_fonts").and_then(|v| v.as_bool()).unwrap_or(false),
                    args.get("clear_colors").and_then(|v| v.as_bool()).unwrap_or(false),
                )?,
                "replace_field" => edit::replace_field_refs(
                    &report,
                    args.get("scope").and_then(|v| v.as_str()).unwrap_or("visual"),
                    page,
                    visual,
                    args.get("old_entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("old_entity required"))?,
                    args.get("old_property").and_then(|v| v.as_str()),
                    args.get("new_entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_entity required"))?,
                    args.get("new_property").and_then(|v| v.as_str()),
                )?,
                "list_filters" => {
                    let list = edit::list_filters(
                        &report,
                        args.get("scope").and_then(|v| v.as_str()),
                        page,
                        visual,
                    )?;
                    return Ok(serde_json::to_value(list)?);
                }
                "list_bookmarks" => {
                    return Ok(serde_json::to_value(edit::list_bookmarks(&report))?);
                }
                "delete_bookmark" => edit::delete_bookmark(
                    &report,
                    args.get("bookmark").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("bookmark required"))?,
                )?,
                "set_drillthrough" => edit::set_drillthrough(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("entity").and_then(|v| v.as_str()),
                    args.get("property").and_then(|v| v.as_str()),
                    args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(false),
                    args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false),
                )?,
                "set_tooltip" => edit::set_tooltip(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("enable").and_then(|v| v.as_bool()).unwrap_or(true),
                    args.get("width").and_then(|v| v.as_f64()),
                    args.get("height").and_then(|v| v.as_f64()),
                )?,
                "copy_page_from" => {
                    let raw_src = args.get("source_path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("source_path required"))?;
                    let src_path = check_workspace_boundary(workspace_roots, raw_src)?;
                    let src_report = PbirReport::load(&src_path)?;
                    edit::copy_page_between_reports(
                        &src_report,
                        args.get("source_page").and_then(|v| v.as_str()).or(page).ok_or_else(|| anyhow::anyhow!("source_page required"))?,
                        &report,
                        args.get("new_name").and_then(|v| v.as_str()),
                    )?
                }
                "rebind" => edit::rebind_model(
                    &report,
                    args.get("by_path").and_then(|v| v.as_str()),
                    args.get("connection_string").and_then(|v| v.as_str()),
                    args.get("semantic_model_id").and_then(|v| v.as_str()),
                )?,
                "add_image" => {
                    let raw_img = args.get("image_path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("image_path required"))?;
                    let img_path = check_workspace_boundary(workspace_roots, raw_img)?;
                    edit::add_image(&report, &img_path, args.get("image_name").and_then(|v| v.as_str()))?
                }
                "remove_image" => edit::remove_image(
                    &report,
                    args.get("image_name").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("image_name required"))?,
                )?,
                "set_page_wallpaper" => edit::set_page_wallpaper(
                    &report,
                    page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                    args.get("bg_hex").and_then(|v| v.as_str()),
                    args.get("transparency").and_then(|v| v.as_f64()),
                    args.get("image_name").and_then(|v| v.as_str()),
                )?,
                "create_bookmark" => {
                    let hidden: Vec<String> = args
                        .get("hidden_visuals")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    edit::create_bookmark(
                        &report,
                        args.get("new_name").or_else(|| args.get("title")).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name required"))?,
                        page.ok_or_else(|| anyhow::anyhow!("page required"))?,
                        args.get("capture_data").and_then(|v| v.as_bool()).unwrap_or(true),
                        args.get("capture_display").and_then(|v| v.as_bool()).unwrap_or(true),
                        args.get("capture_current_page").and_then(|v| v.as_bool()).unwrap_or(true),
                        &hidden,
                    )?
                }
                "update_bookmark" => edit::update_bookmark(
                    &report,
                    args.get("bookmark").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("bookmark required"))?,
                    args.get("new_name").and_then(|v| v.as_str()),
                    args.get("capture_data").and_then(|v| v.as_bool()),
                    args.get("capture_display").and_then(|v| v.as_bool()),
                    args.get("capture_current_page").and_then(|v| v.as_bool()),
                )?,
                "set_theme_fonts" => edit::set_theme_fonts(
                    &report,
                    args.get("text_class").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("text_class required"))?,
                    args.get("font_face").and_then(|v| v.as_str()),
                    args.get("font_size").and_then(|v| v.as_f64()),
                    args.get("color").or_else(|| args.get("bg_hex")).and_then(|v| v.as_str()),
                )?,
                "push_visual_to_theme" => edit::push_visual_to_theme(
                    &report,
                    page,
                    visual.ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
                )?,
                "upsert_extension_measure" => edit::upsert_extension_measure(
                    &report,
                    args.get("entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("entity required"))?,
                    args.get("new_name").or_else(|| args.get("property")).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name (measure name) required"))?,
                    args.get("expression").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("expression required"))?,
                    args.get("format_string").and_then(|v| v.as_str()),
                )?,
                "delete_extension_measure" => edit::delete_extension_measure(
                    &report,
                    args.get("entity").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("entity required"))?,
                    args.get("new_name").or_else(|| args.get("property")).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name (measure name) required"))?,
                )?,
                "upgrade_schemas" => {
                    let mut overrides = HashMap::new();
                    if let Some(obj) = args.get("schema_overrides").and_then(|v| v.as_object()) {
                        for (k, v) in obj {
                            if let Some(s) = v.as_str() {
                                overrides.insert(k.clone(), s.to_string());
                            }
                        }
                    }
                    let res = edit::upgrade_schemas(
                        &report,
                        &overrides,
                        args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
                    )?;
                    return Ok(serde_json::to_value(res)?);
                }
                other => bail!("Unknown pbip_edit operation: {other:?}"),
            };
            Ok(serde_json::to_value(out)?)
        }
        "pbip_layout" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let op = args.get("operation").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("operation required"))?;
            let report = PbirReport::load(&path)?;
            let out = match op {
                "move_resize" => edit::move_resize_visual(
                    &report,
                    args.get("page").and_then(|v| v.as_str()),
                    args.get("visual").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("visual required"))?,
                    args.get("x").and_then(|v| v.as_f64()),
                    args.get("y").and_then(|v| v.as_f64()),
                    args.get("width").and_then(|v| v.as_f64()),
                    args.get("height").and_then(|v| v.as_f64()),
                    args.get("z").and_then(|v| v.as_f64()),
                )?,
                "align" => {
                    let page = args.get("page").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("page required"))?;
                    let mode = args.get("align_mode").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("align_mode required"))?;
                    let raw_arr = args
                        .get("visuals")
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| anyhow::anyhow!("visuals array required"))?;
                    let mut ids = Vec::with_capacity(raw_arr.len());
                    for item in raw_arr {
                        let s = item
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("All entries in visuals array must be strings"))?;
                        ids.push(s.to_string());
                    }
                    edit::align_visuals(&report, page, &ids, mode)?
                }
                other => bail!("Unknown pbip_layout operation: {other:?}"),
            };
            Ok(serde_json::to_value(out)?)
        }
        "pbip_release" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let version = args.get("version").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("version required"))?;
            let note = args.get("note").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("note required"))?;
            let init = args.get("init_info_page").and_then(|v| v.as_bool()).unwrap_or(false);
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            let out = edit::bump_release(&report, model.as_ref(), version, note, init)?;
            Ok(serde_json::to_value(out)?)
        }
        "pbip_analyze" => {
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            let op = args.get("operation").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("operation required"))?;
            let report = PbirReport::load(&path)?;
            let load_model_required = || -> Result<TmdlModel> {
                let d = report
                    .semantic_model_dir
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel required"))?;
                TmdlModel::load(d)
            };
            let load_model_optional = || -> Option<TmdlModel> {
                report.semantic_model_dir.as_deref().and_then(|d| TmdlModel::load(d).ok())
            };
            match op {
                "where_used" => {
                    let q = args.get("query").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("query required"))?;
                    let model = load_model_optional();
                    Ok(serde_json::to_value(graph::where_used(&report, model.as_ref(), q))?)
                }
                "audit_unused" => {
                    let m = load_model_required()?;
                    Ok(serde_json::to_value(graph::audit_unused(&report, &m))?)
                }
                "rename_field" => {
                    let m = load_model_required()?;
                    let table = args.get("table").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("table required"))?;
                    let old_name = args.get("old_name").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("old_name required"))?;
                    let new_name = args.get("new_name").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("new_name required"))?;
                    let is_measure = args.get("is_measure").and_then(|v| v.as_bool()).unwrap_or(true);
                    let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
                    Ok(serde_json::to_value(graph::rename_field(
                        &report, &m, table, old_name, new_name, is_measure, dry_run,
                    )?)?)
                }
                "bpa" => {
                    let model = load_model_optional();
                    Ok(serde_json::to_value(graph::bpa_and_perf_audit(&report, model.as_ref()))?)
                }
                "wireframe" => {
                    let pq = args.get("page").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("page required"))?;
                    let page = report.find_page(pq).ok_or_else(|| anyhow::anyhow!("Page not found: {pq:?}"))?;
                    let dark = args.get("dark_mode").and_then(|v| v.as_bool()).unwrap_or(true);
                    let model = load_model_optional();
                    let opts = ValidateOptions {
                        check_schema: false,
                        offline: true,
                        ..ValidateOptions::default()
                    };
                    let val = validate_report_with_registry(&report, model.as_ref(), None, &opts, None).await?;
                    let svg = wireframe::render_page_svg(page, &val.diagnostics, dark);
                    Ok(json!({ "page": page.display_name, "svg": svg }))
                }
                "diff" => {
                    let base_ref = args.get("base_ref").and_then(|v| v.as_str()).unwrap_or("HEAD");
                    Ok(serde_json::to_value(diff_harvest::semantic_diff(&report, base_ref)?)?)
                }
                "harvest" => {
                    let base_ref = args.get("base_ref").and_then(|v| v.as_str()).unwrap_or("HEAD");
                    Ok(serde_json::to_value(diff_harvest::harvest_desktop_save(&report, base_ref)?)?)
                }
                "lineage" => {
                    let model = load_model_optional();
                    Ok(serde_json::to_value(lineage_docs::build_lineage(&report, model.as_ref()))?)
                }
                "export_docs" => {
                    let model = load_model_optional();
                    let md = lineage_docs::export_docs_markdown(&report, model.as_ref());
                    Ok(json!({ "markdown": md }))
                }
                "space" => {
                    let pq = args.get("page").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("page required"))?;
                    let gap = args.get("gap_px").and_then(|v| v.as_f64()).unwrap_or(12.0);
                    let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
                    let fit = args.get("fit").and_then(|v| v.as_bool()).unwrap_or(false);
                    Ok(serde_json::to_value(lineage_docs::space_page_visuals(&report, pq, gap, dry_run, fit)?)?)
                }
                "bookmark_switch" => {
                    let pq = args.get("page").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("page required"))?;
                    let va = args.get("visual_a").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("visual_a required"))?;
                    let vb = args.get("visual_b").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("visual_b required"))?;
                    let la = args.get("label_a").and_then(|v| v.as_str()).unwrap_or("View A");
                    let lb = args.get("label_b").and_then(|v| v.as_str()).unwrap_or("View B");
                    Ok(serde_json::to_value(lineage_docs::create_bookmark_switch(&report, pq, va, vb, la, lb)?)?)
                }
                other => bail!("Unknown pbip_analyze operation: {other:?}"),
            }
        }
        "pbip_enterprise" => {
            let op = args.get("operation").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("operation required"))?;
            if op == "check_update" {
                let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                let info = crate::update::check_for_update(force).await?;
                return Ok(serde_json::to_value(info)?);
            }
            let raw = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("path required"))?;
            let path = check_workspace_boundary(workspace_roots, raw)?;
            match op {
                "direct_lake" => {
                    let report = PbirReport::load(&path)?;
                    let md = report
                        .semantic_model_dir
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
                    let model = TmdlModel::load(md)?;
                    Ok(serde_json::to_value(enterprise::analyze_direct_lake_readiness(&model))?)
                }
                "fleet_audit" => Ok(serde_json::to_value(enterprise::audit_fleet(&path)?)?),
                "warehouse_drift" => {
                    let report = PbirReport::load(&path)?;
                    let md = report
                        .semantic_model_dir
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
                    let model = TmdlModel::load(md)?;
                    let wh_val = args
                        .get("warehouse_schema")
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("warehouse_schema array required"))?;
                    let tables: Vec<enterprise::WarehouseTableSchema> = serde_json::from_value(wh_val)?;
                    Ok(serde_json::to_value(enterprise::check_warehouse_drift(&model, &tables))?)
                }
                "reconcile" => Ok(serde_json::to_value(enterprise::evaluate_reconciliation(&path)?)?),
                "sarif" => {
                    let report = PbirReport::load(&path)?;
                    let (model, model_err) = match report.semantic_model_dir.as_deref() {
                        Some(d) => match TmdlModel::load(d) {
                            Ok(m) => (Some(m), None),
                            Err(e) => (None, Some(e.to_string())),
                        },
                        None => (None, None),
                    };
                    let opts = ValidateOptions {
                        offline: args.get("offline").and_then(|v| v.as_bool()).unwrap_or(false),
                        ..ValidateOptions::default()
                    };
                    let res = validate_report_with_registry(
                        &report,
                        model.as_ref(),
                        model_err.as_deref(),
                        &opts,
                        Some(registry),
                    )
                    .await?;
                    Ok(sarif::to_sarif(&res))
                }
                other => bail!("Unknown pbip_enterprise operation: {other:?}"),
            }
        }
        "pbip_schema" => {
            if let Some(vt) = args.get("roles_for").and_then(|v| v.as_str()) {
                let spec = pbip_core::templates::describe_visual_roles(vt)
                    .ok_or_else(|| anyhow::anyhow!("Unknown core visualType: {vt:?}"))?;
                return Ok(serde_json::to_value(spec)?);
            }
            if args.get("list_types").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Ok(serde_json::to_value(pbip_core::templates::visual_type_catalog())?);
            }
            let url = args
                .get("schema_url")
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_VISUAL_SCHEMA);
            let query = args.get("query").and_then(|v| v.as_str());
            let offline = args.get("offline").and_then(|v| v.as_bool()).unwrap_or(false);
            registry.set_offline(offline);
            let desc = registry.describe(url, query).await?;
            Ok(serde_json::to_value(desc)?)
        }
        other => bail!("Unknown tool: {other}"),
    }
}

pub async fn run_mcp_stdio(workspace_roots: Vec<PathBuf>) -> Result<()> {
    let mut canon_roots = Vec::with_capacity(workspace_roots.len());
    for orig in workspace_roots {
        let canon = orig.canonicalize()?;
        canon_roots.push(WorkspaceRoot { orig, canon });
    }
    let tools = tool_defs();
    let mut registry = SchemaRegistry::new(false)?;
    crate::update::spawn_mcp_update_notice();
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();

    loop {
        let (raw, framing) = match read_mcp_message(&mut reader).await? {
            ReadOutcome::Eof => break,
            ReadOutcome::ParseError(msg, framing) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": msg }
                });
                write_mcp_message(&mut stdout, &err_resp, framing).await?;
                continue;
            }
            ReadOutcome::Message(v, framing) => (v, framing),
        };

        let req_id_fallback = raw.get("id").cloned();
        let req: JsonRpcRequest = match serde_json::from_value(raw) {
            Ok(r) => r,
            Err(e) => {
                if let Some(id) = req_id_fallback {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32600, "message": format!("Invalid request: {e}") }
                    });
                    write_mcp_message(&mut stdout, &err_resp, framing).await?;
                }
                continue;
            }
        };
        let Some(id) = req.id else {
            continue;
        };

        let resp = match req.method.as_str() {
            "initialize" => {
                let requested = req
                    .params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                let negotiated = if SUPPORTED_PROTOCOLS.contains(&requested) {
                    requested
                } else {
                    "2024-11-05"
                };
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "streamline-pbip",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools }
            }),
            "resources/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } }),
            "prompts/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }),
            "tools/call" => {
                let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match handle_tool(name, &args, &canon_roots, &mut registry).await {
                    Ok(val) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val)? }],
                            "isError": false
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("Error: {e}") }],
                            "isError": true
                        }
                    }),
                }
            }
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {other}") }
            }),
        };

        write_mcp_message(&mut stdout, &resp, framing).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeatable_workspace_roots_confine_paths_and_reject_escapes() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let sub_a = dir_a.path().join("repoA");
        let sub_b = dir_b.path().join("worktreeB");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();

        let roots = vec![
            WorkspaceRoot {
                orig: dir_a.path().to_path_buf(),
                canon: dir_a.path().canonicalize().unwrap(),
            },
            WorkspaceRoot {
                orig: dir_b.path().to_path_buf(),
                canon: dir_b.path().canonicalize().unwrap(),
            },
        ];

        assert!(check_workspace_boundary(&roots, sub_a.to_str().unwrap()).is_ok());
        assert!(check_workspace_boundary(&roots, sub_b.to_str().unwrap()).is_ok());
        assert!(check_workspace_boundary(&roots, "/etc/passwd").is_err());
        assert!(check_workspace_boundary(&roots, "../etc/passwd").is_err());
    }
}
