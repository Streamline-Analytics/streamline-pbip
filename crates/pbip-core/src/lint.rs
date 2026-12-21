use crate::fs_safe::{LineEnding, MAX_TEXT_FILE_BYTES, display_clean_path, read_text_confined};
use crate::pbir::{FieldRef, FieldRefKind, PbirReport, VisualInfo};
use crate::schema::SchemaRegistry;
use crate::tmdl::TmdlModel;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: Severity,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_pointer: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationStats {
    pub pages: usize,
    pub visuals: usize,
    pub bookmarks: usize,
    pub json_files: usize,
    pub tmdl_tables: usize,
    pub tmdl_measures: usize,
    pub schema_validated_files: usize,
    pub schema_skipped_files: usize,
    pub has_info_page: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    pub valid: bool,
    pub report_dir: String,
    pub semantic_model_dir: Option<String>,
    pub error_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub stats: ValidationStats,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone)]
pub struct ValidateOptions {
    pub check_schema: bool,
    pub check_fields: bool,
    pub check_layout: bool,
    pub check_tmdl: bool,
    pub check_contracts: bool,
    pub offline: bool,
}

impl Default for ValidateOptions {
    fn default() -> Self {
        Self {
            check_schema: true,
            check_fields: true,
            check_layout: true,
            check_tmdl: true,
            check_contracts: true,
            offline: false,
        }
    }
}

/// Optional `.pbip-contract.toml` checked into a PBIP repo for domain-specific invariants.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct PbipContract {
    #[serde(default)]
    pub version_parity: bool,
    #[serde(default)]
    pub require_info_page: bool,
    #[serde(default)]
    pub measures: Vec<MeasureContractRule>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MeasureContractRule {
    pub name: String,
    #[serde(default)]
    pub must_contain: Vec<String>,
    #[serde(default)]
    pub must_not_contain: Vec<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Search for `.pbip-contract.toml` strictly inside `root_dir` (from `report_dir` up to `root_dir`).
pub fn load_contract(root_dir: &Path, report_dir: &Path) -> Option<PbipContract> {
    let canon_root = root_dir.canonicalize().ok()?;
    let mut cur = report_dir.canonicalize().ok();
    while let Some(dir) = cur {
        if !dir.starts_with(&canon_root) {
            break;
        }
        let candidate = dir.join(".pbip-contract.toml");
        if candidate.is_file() {
            if let Ok((txt, _)) = read_text_confined(&canon_root, &candidate, MAX_TEXT_FILE_BYTES) {
                if let Ok(c) = toml::from_str::<PbipContract>(&txt) {
                    return Some(c);
                }
            }
        }
        if dir == canon_root {
            break;
        }
        cur = dir.parent().map(|p| p.to_path_buf());
    }
    None
}

pub async fn validate_report(
    report: &PbirReport,
    model: Option<&TmdlModel>,
    opts: &ValidateOptions,
) -> Result<ValidationReport> {
    let mut reg = if opts.check_schema {
        Some(SchemaRegistry::new(opts.offline)?)
    } else {
        None
    };
    validate_report_with_registry(report, model, None, opts, reg.as_mut()).await
}

pub async fn validate_report_with_registry(
    report: &PbirReport,
    model: Option<&TmdlModel>,
    model_load_error: Option<&str>,
    opts: &ValidateOptions,
    mut registry: Option<&mut SchemaRegistry>,
) -> Result<ValidationReport> {
    let mut diags: Vec<Diagnostic> = Vec::new();
    let report_rel = report
        .report_dir
        .strip_prefix(&report.root_dir)
        .unwrap_or(&report.report_dir)
        .to_string_lossy()
        .replace('\\', "/");

    // 1. JSON parse failures & duplicate IDs
    for pf in &report.parse_failures {
        diags.push(Diagnostic {
            code: "JSON_PARSE_ERROR".into(),
            severity: Severity::Error,
            file: pf.rel_path.clone(),
            line: None,
            json_pointer: None,
            message: pf.message.clone(),
        });
    }
    for (file, msg) in &report.duplicate_ids {
        diags.push(Diagnostic {
            code: "DUPLICATE_PBIR_ID".into(),
            severity: Severity::Error,
            file: file.clone(),
            line: None,
            json_pointer: None,
            message: msg.clone(),
        });
    }
    if let Some(err) = model_load_error {
        diags.push(Diagnostic {
            code: "TMDL_LOAD_ERROR".into(),
            severity: Severity::Error,
            file: report
                .semantic_model_dir
                .as_ref()
                .and_then(|p| p.strip_prefix(&report.root_dir).ok())
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| report_rel.clone()),
            line: None,
            json_pointer: None,
            message: format!("Failed to load sibling TMDL semantic model: {err}"),
        });
    }

    // 2. Microsoft official $schema validation (with automatic minor-version fallback)
    let mut schema_validated = 0usize;
    let mut schema_skipped = 0usize;
    if opts.check_schema {
        if let Some(reg) = registry.as_deref_mut() {
            reg.set_offline(opts.offline);
            let mut warned_urls: HashSet<String> = HashSet::new();
            let mut fallback_noted_urls: HashSet<String> = HashSet::new();
            for jf in &report.all_json_files {
                if let Some(surl) = &jf.schema_url {
                    match reg.validate_with_fallback(surl, &jf.value).await {
                        Ok(outcome) => {
                            schema_validated += 1;
                            let used_fallback = outcome.fallback_url.is_some();
                            if let Some(fb) = &outcome.fallback_url {
                                if fallback_noted_urls.insert(surl.clone()) {
                                    diags.push(Diagnostic {
                                        code: "SCHEMA_FALLBACK".into(),
                                        severity: Severity::Info,
                                        file: jf.rel_path.clone(),
                                        line: None,
                                        json_pointer: None,
                                        message: format!(
                                            "Microsoft CDN has not published {surl}; validated against latest published {fb}"
                                        ),
                                    });
                                }
                            }
                            for err in outcome.errors {
                                let is_fallback_extra_prop = used_fallback
                                    && err.message.contains("Additional properties are not allowed");
                                diags.push(Diagnostic {
                                    code: if is_fallback_extra_prop {
                                        "SCHEMA_FALLBACK_EXTRA_PROP".into()
                                    } else {
                                        "SCHEMA_ERROR".into()
                                    },
                                    severity: if is_fallback_extra_prop {
                                        Severity::Warning
                                    } else {
                                        Severity::Error
                                    },
                                    file: jf.rel_path.clone(),
                                    line: None,
                                    json_pointer: if err.instance_path.is_empty() {
                                        None
                                    } else {
                                        Some(err.instance_path)
                                    },
                                    message: err.message,
                                });
                            }
                        }
                        Err(e) => {
                            schema_skipped += 1;
                            if warned_urls.insert(surl.clone()) {
                                diags.push(Diagnostic {
                                    code: "SCHEMA_UNAVAILABLE".into(),
                                    severity: Severity::Warning,
                                    file: jf.rel_path.clone(),
                                    line: None,
                                    json_pointer: None,
                                    message: format!("Could not load schema {surl}: {e}"),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. TMDL syntax & structural issues
    if opts.check_tmdl {
        if let Some(m) = model {
            for issue in &m.syntax_issues {
                diags.push(Diagnostic {
                    code: issue.code.clone(),
                    severity: if issue.severity == "error" {
                        Severity::Error
                    } else {
                        Severity::Warning
                    },
                    file: issue.file.clone(),
                    line: Some(issue.line),
                    json_pointer: None,
                    message: issue.message.clone(),
                });
            }
        }
    }

    // 4. Cross-layer --fields resolution (PBIR -> TMDL + reportExtensions)
    if opts.check_fields {
        if let Some(m) = model {
            if let Some(rj) = &report.report_json {
                check_field_refs(
                    &report.report_field_refs,
                    &rj.rel_path,
                    m,
                    &report.report_extension_measures,
                    &mut diags,
                );
            }
            for page in &report.pages {
                check_field_refs(
                    &page.field_refs,
                    &page.file.rel_path,
                    m,
                    &report.report_extension_measures,
                    &mut diags,
                );
                for vis in &page.visuals {
                    check_field_refs(
                        &vis.field_refs,
                        &vis.file.rel_path,
                        m,
                        &report.report_extension_measures,
                        &mut diags,
                    );
                }
            }
        }
    }

    // 5. Desktop-trap checks on report, pages, and visuals
    check_pbir_desktop_structure(report, &report_rel, &mut diags);
    if let Some(rj) = &report.report_json {
        if let Some(filters) = rj.value.pointer("/filterConfig/filters").and_then(|v| v.as_array()) {
            for (i, f) in filters.iter().enumerate() {
                check_filter_literals(f, &format!("/filterConfig/filters/{i}"), &rj.rel_path, &mut diags);
            }
        }
    }
    for page in &report.pages {
        if let Some(filters) = page.file.value.pointer("/filterConfig/filters").and_then(|v| v.as_array()) {
            for (i, f) in filters.iter().enumerate() {
                check_filter_literals(
                    f,
                    &format!("/filterConfig/filters/{i}"),
                    &page.file.rel_path,
                    &mut diags,
                );
            }
        }
        for vis in &page.visuals {
            check_visual_traps(vis, &mut diags);
        }
        if opts.check_layout {
            check_page_layout(page, report, &mut diags);
        }
    }

    // 6. Bookmark integrity checks
    check_bookmarks(report, &report_rel, &mut diags);

    // 7. Report Information page detection, prose & textbox consistency
    let info_page = report.pages.iter().find(|p| is_info_page_name(&p.display_name));
    if let Some(ip) = info_page {
        check_info_page_prose(ip, &mut diags);
    }

    // 8. Line-ending drift check
    check_line_ending_drift(report, &mut diags);

    // 9. Optional `.pbip-contract.toml` invariants + version parity
    let contract = if opts.check_contracts {
        load_contract(&report.root_dir, &report.report_dir)
    } else {
        None
    };
    if let Some(c) = &contract {
        if c.require_info_page && info_page.is_none() {
            diags.push(Diagnostic {
                code: "INFO_PAGE_MISSING".into(),
                severity: Severity::Warning,
                file: report_rel.clone(),
                line: None,
                json_pointer: None,
                message: "No Report Information / About page found (run `streamline-pbip release --init-info-page` to scaffold one)".into(),
            });
        }
        if let Some(m) = model {
            let model_rel = m
                .model_dir
                .strip_prefix(&report.root_dir)
                .unwrap_or(&m.model_dir)
                .to_string_lossy()
                .replace('\\', "/");
            for rule in &c.measures {
                match m.find_measure_anywhere(&rule.name) {
                    None => diags.push(Diagnostic {
                        code: "CONTRACT_MEASURE_MISSING".into(),
                        severity: Severity::Error,
                        file: model_rel.clone(),
                        line: None,
                        json_pointer: None,
                        message: format!("Contract requires measure '{}' which does not exist in TMDL", rule.name),
                    }),
                    Some(meas) => {
                        for req in &rule.must_contain {
                            if !meas.expression.contains(req) {
                                diags.push(Diagnostic {
                                    code: "CONTRACT_VIOLATION".into(),
                                    severity: Severity::Error,
                                    file: meas.file.clone(),
                                    line: Some(meas.line),
                                    json_pointer: None,
                                    message: format!(
                                        "Measure '{}' must contain {:?}{}",
                                        meas.name,
                                        req,
                                        rule.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
                                    ),
                                });
                            }
                        }
                        for forb in &rule.must_not_contain {
                            if meas.expression.contains(forb) {
                                diags.push(Diagnostic {
                                    code: "CONTRACT_VIOLATION".into(),
                                    severity: Severity::Error,
                                    file: meas.file.clone(),
                                    line: Some(meas.line),
                                    json_pointer: None,
                                    message: format!(
                                        "Measure '{}' must NOT contain {:?}{}",
                                        meas.name,
                                        forb,
                                        rule.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            if c.version_parity {
                check_version_parity(m, info_page, &mut diags);
            }
        }
    }

    let error_count = diags.iter().filter(|d| d.severity == Severity::Error).count();
    let warning_count = diags.iter().filter(|d| d.severity == Severity::Warning).count();
    let info_count = diags.iter().filter(|d| d.severity == Severity::Info).count();

    Ok(ValidationReport {
        valid: error_count == 0,
        report_dir: display_clean_path(&report.report_dir),
        semantic_model_dir: report.semantic_model_dir.as_deref().map(display_clean_path),
        error_count,
        warning_count,
        info_count,
        stats: ValidationStats {
            pages: report.pages.len(),
            visuals: report.total_visuals(),
            bookmarks: report.bookmarks.len(),
            json_files: report.all_json_files.len(),
            tmdl_tables: model.map(|m| m.tables.len()).unwrap_or(0),
            tmdl_measures: model.map(|m| m.tables.iter().map(|t| t.measures.len()).sum()).unwrap_or(0),
            schema_validated_files: schema_validated,
            schema_skipped_files: schema_skipped,
            has_info_page: info_page.is_some(),
        },
        diagnostics: diags,
    })
}

fn check_field_refs(
    refs: &[FieldRef],
    rel_file: &str,
    model: &TmdlModel,
    report_ext_measures: &HashSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    for r in refs {
        if r.entity.starts_with("LocalDateTable_") || r.entity.starts_with("DateTableTemplate_") {
            continue;
        }
        if r.kind == FieldRefKind::Measure
            && report_ext_measures.contains(&r.property.to_ascii_lowercase())
        {
            continue;
        }
        if !model.has_table(&r.entity) {
            diags.push(Diagnostic {
                code: "FIELD_TABLE_NOT_FOUND".into(),
                severity: Severity::Error,
                file: rel_file.to_string(),
                line: None,
                json_pointer: Some(r.json_pointer.clone()),
                message: format!(
                    "Table '{}' referenced by {:?} '{}' does not exist in TMDL semantic model",
                    r.entity, r.kind, r.property
                ),
            });
            continue;
        }
        let ok = match r.kind {
            FieldRefKind::Column => model.has_column(&r.entity, &r.property),
            FieldRefKind::Measure => {
                model.has_measure(&r.entity, &r.property)
                    || model.find_measure_anywhere(&r.property).is_some()
            }
            FieldRefKind::Hierarchy => model.has_hierarchy(&r.entity, &r.property),
            FieldRefKind::HierarchyLevel => model.has_hierarchy_level(&r.entity, &r.property),
        };
        if !ok {
            diags.push(Diagnostic {
                code: "FIELD_NOT_FOUND".into(),
                severity: Severity::Error,
                file: rel_file.to_string(),
                line: None,
                json_pointer: Some(r.json_pointer.clone()),
                message: format!(
                    "{:?} '{}[{}]' does not exist in TMDL semantic model",
                    r.kind, r.entity, r.property
                ),
            });
        }
    }
}

fn check_visual_traps(vis: &VisualInfo, diags: &mut Vec<Diagnostic>) {
    let val = &vis.file.value;

    if let Some(sorts) = val
        .pointer("/visual/query/sortDefinition/sort")
        .and_then(|v| v.as_array())
    {
        for (i, item) in sorts.iter().enumerate() {
            if item.get("displayName").is_some() {
                diags.push(Diagnostic {
                    code: "SORT_DISPLAY_NAME".into(),
                    severity: Severity::Error,
                    file: vis.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some(format!("/visual/query/sortDefinition/sort/{i}/displayName")),
                    message: "Illegal 'displayName' inside sortDefinition.sort item (Desktop rejects this)".into(),
                });
            }
        }
    }

    for prop in ["title", "subTitle"] {
        let ptr = format!("/visual/visualContainerObjects/{prop}/0/properties/text/expr/Literal/Value");
        if let Some(raw) = val.pointer(&ptr).and_then(|v| v.as_str()) {
            if !is_valid_pbir_string_literal(raw) {
                diags.push(Diagnostic {
                    code: "UNQUOTED_LITERAL".into(),
                    severity: Severity::Error,
                    file: vis.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some(ptr),
                    message: format!(
                        "Malformed {prop} literal {raw:?} — PBIR requires single-quoted literals with doubled internal quotes (e.g. \"'My Title'\")"
                    ),
                });
            }
        }
    }

    if let Some(filters) = val.pointer("/filterConfig/filters").and_then(|v| v.as_array()) {
        for (i, f) in filters.iter().enumerate() {
            check_filter_literals(
                f,
                &format!("/filterConfig/filters/{i}"),
                &vis.file.rel_path,
                diags,
            );
        }
    }

    if matches!(vis.visual_type.as_str(), "pivotTable" | "tableEx") {
        if let Some(objs) = val.pointer("/visual/objects").and_then(|v| v.as_object()) {
            for obj_name in ["values", "columnHeaders", "rowHeaders", "subTotals"] {
                if let Some(arr) = objs.get(obj_name).and_then(|v| v.as_array()) {
                    for (i, entry) in arr.iter().enumerate() {
                        let has_cf = entry
                            .get("properties")
                            .is_some_and(contains_conditional_formatting_expr);
                        if has_cf && entry.get("selector").is_none() {
                            diags.push(Diagnostic {
                                code: "CF_MISSING_SELECTOR".into(),
                                severity: Severity::Warning,
                                file: vis.file.rel_path.clone(),
                                line: None,
                                json_pointer: Some(format!("/visual/objects/{obj_name}/{i}")),
                                message: format!(
                                    "Conditional formatting in {obj_name}[{i}] on {} is missing 'selector' (Desktop silently ignores it without selector)",
                                    vis.visual_type
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    if vis.visual_type == "textbox" {
        check_textbox_consistency(vis, diags);
    }
}

fn contains_conditional_formatting_expr(val: &Value) -> bool {
    match val {
        Value::Object(m) => {
            if m.contains_key("FillRule") || m.contains_key("Conditional") {
                return true;
            }
            m.values().any(contains_conditional_formatting_expr)
        }
        Value::Array(a) => a.iter().any(contains_conditional_formatting_expr),
        _ => false,
    }
}

/// Validate PBIR single-quoted string literal (`'...'` with every internal `'` doubled as `''`).
fn is_valid_pbir_string_literal(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 || !t.starts_with('\'') || !t.ends_with('\'') {
        return false;
    }
    let inner = &t[1..t.len() - 1];
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                return false;
            }
        }
    }
    true
}

pub fn is_valid_pbir_typed_literal(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('\'') {
        return is_valid_pbir_string_literal(t);
    }
    if matches!(t, "true" | "false" | "null") {
        return true;
    }
    for prefix in ["datetimeoffset'", "datetime'", "date'", "time'"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest.len() >= 2 && rest.ends_with('\'');
        }
    }
    static NUM_RE: OnceLock<Regex> = OnceLock::new();
    let re = NUM_RE.get_or_init(|| Regex::new(r"^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?[DLMdlm]$").unwrap());
    re.is_match(t)
}

fn check_filter_literals(val: &Value, ptr: &str, rel_file: &str, diags: &mut Vec<Diagnostic>) {
    match val {
        Value::Object(map) => {
            if let Some(lit) = map.get("Literal").and_then(|v| v.as_object()) {
                if let Some(raw) = lit.get("Value").and_then(|v| v.as_str()) {
                    if !is_valid_pbir_typed_literal(raw) {
                        diags.push(Diagnostic {
                            code: "UNQUOTED_LITERAL".into(),
                            severity: Severity::Error,
                            file: rel_file.to_string(),
                            line: None,
                            json_pointer: Some(format!("{ptr}/Literal/Value")),
                            message: format!(
                                "Malformed filter Literal.Value {raw:?} (strings must be 'quoted' with doubled ''; numbers must end with D/L/M suffix)"
                            ),
                        });
                    }
                }
            }
            for (k, v) in map {
                let esc = k.replace('~', "~0").replace('/', "~1");
                check_filter_literals(v, &format!("{ptr}/{esc}"), rel_file, diags);
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                check_filter_literals(v, &format!("{ptr}/{i}"), rel_file, diags);
            }
        }
        _ => {}
    }
}

fn cover_is_opaque(vis: &VisualInfo) -> bool {
    let val = &vis.file.value;
    if vis.visual_type == "shape" || vis.visual_type == "basicShape" {
        if let Some(show) = val
            .pointer("/visual/objects/fill/0/properties/show/expr/Literal/Value")
            .and_then(|v| v.as_str())
        {
            if show.eq_ignore_ascii_case("false") {
                return false;
            }
        }
        if let Some(tr) = val
            .pointer("/visual/objects/fill/0/properties/transparency/expr/Literal/Value")
            .and_then(|v| v.as_str())
        {
            if let Ok(pct) = tr.trim_end_matches(['D', 'L', 'M', 'd', 'l', 'm']).parse::<f64>() {
                if pct >= 95.0 {
                    return false;
                }
            }
        }
        return true;
    }
    if vis.visual_type == "textbox" {
        // Textboxes without explicit background=false still intercept pointer clicks on slicers/buttons
        if let Some(show) = val
            .pointer("/visual/visualContainerObjects/background/0/properties/show/expr/Literal/Value")
            .and_then(|v| v.as_str())
        {
            if show.eq_ignore_ascii_case("false") {
                return false;
            }
        }
        return true;
    }
    vis.visual_type == "image"
}

fn check_page_layout(page: &crate::pbir::PageInfo, report: &PbirReport, diags: &mut Vec<Diagnostic>) {
    for vis in &page.visuals {
        if vis.is_group || vis.is_hidden || vis.parent_group_name.is_some() {
            continue;
        }
        let p = &vis.position;
        if p.x < -2.0
            || p.y < -2.0
            || (p.x + p.width) > (page.width + 2.0)
            || (p.y + p.height) > (page.height + 2.0)
        {
            diags.push(Diagnostic {
                code: "OFF_CANVAS".into(),
                severity: Severity::Warning,
                file: vis.file.rel_path.clone(),
                line: None,
                json_pointer: Some("/position".into()),
                message: format!(
                    "Visual '{}' ({}) extends outside page '{}' canvas ({}x{}): x={:.1}, y={:.1}, w={:.1}, h={:.1}",
                    vis.id, vis.visual_type, page.display_name, page.width, page.height, p.x, p.y, p.width, p.height
                ),
            });
        }
    }

    let bookmarked_visuals: HashSet<&str> = report
        .bookmarks
        .iter()
        .flat_map(|b| b.referenced_visual_ids.iter().map(|s| s.as_str()))
        .collect();

    let click_interactive = [
        "slicer",
        "advancedSlicerVisual",
        "actionButton",
        "pageNavigator",
        "bookmarkNavigator",
    ];
    let display_interactive = ["cardVisual", "kpi"];

    for low in &page.visuals {
        if low.is_group || low.is_hidden {
            continue;
        }
        let is_click = click_interactive.contains(&low.visual_type.as_str());
        let is_display = display_interactive.contains(&low.visual_type.as_str());
        if !is_click && !is_display {
            continue;
        }
        let low_area = (low.position.width * low.position.height).max(1.0);
        for high in &page.visuals {
            if high.id == low.id || high.is_group || high.is_hidden {
                continue;
            }
            // Compare only visuals sharing the same coordinate frame (root canvas or same group)
            if high.parent_group_name != low.parent_group_name {
                continue;
            }
            if high.position.z <= low.position.z {
                continue;
            }
            if !matches!(high.visual_type.as_str(), "shape" | "basicShape" | "textbox" | "image") {
                continue;
            }
            if !cover_is_opaque(high) {
                continue;
            }
            if bookmarked_visuals.contains(low.id.as_str()) && bookmarked_visuals.contains(high.id.as_str()) {
                continue;
            }
            let inter = rect_intersection_area(&low.position, &high.position);
            if inter / low_area >= 0.60 {
                diags.push(Diagnostic {
                    code: "Z_ORDER_OCCLUSION".into(),
                    severity: if is_click { Severity::Error } else { Severity::Warning },
                    file: low.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some("/position/z".into()),
                    message: format!(
                        "Interactive {} '{}' (z={}) is {:.0}% covered by higher-z {} '{}' (z={}) on page '{}'",
                        low.visual_type,
                        low.id,
                        low.position.z,
                        (inter / low_area) * 100.0,
                        high.visual_type,
                        high.id,
                        high.position.z,
                        page.display_name
                    ),
                });
            }
        }
    }
}

pub fn rect_intersection_area(a: &crate::pbir::VisualPosition, b: &crate::pbir::VisualPosition) -> f64 {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);
    if x2 > x1 && y2 > y1 {
        (x2 - x1) * (y2 - y1)
    } else {
        0.0
    }
}

fn check_bookmarks(report: &PbirReport, report_rel: &str, diags: &mut Vec<Diagnostic>) {
    if !report.bookmarks.is_empty() && report.bookmarks_meta.is_none() {
        diags.push(Diagnostic {
            code: "BOOKMARKS_INDEX_MISSING".into(),
            severity: Severity::Error,
            file: format!("{report_rel}/definition/bookmarks/bookmarks.json"),
            line: None,
            json_pointer: None,
            message: "Bookmark files exist but definition/bookmarks/bookmarks.json index is missing (Desktop refuses to open)".into(),
        });
    }

    let indexed: HashSet<&str> = report.bookmark_index_ids.iter().map(|s| s.as_str()).collect();
    let existing_bm_ids: HashSet<&str> = report.bookmarks.iter().map(|b| b.id.as_str()).collect();
    let page_visuals: HashMap<&str, HashSet<&str>> = report
        .pages
        .iter()
        .map(|p| {
            (
                p.id.as_str(),
                p.visuals.iter().map(|v| v.id.as_str()).collect(),
            )
        })
        .collect();

    // Reverse check: bookmarks.json references a missing .bookmark.json file (Desktop crash!)
    if let Some(bm_meta) = &report.bookmarks_meta {
        for idx_id in &report.bookmark_index_ids {
            if !existing_bm_ids.contains(idx_id.as_str()) {
                diags.push(Diagnostic {
                    code: "BOOKMARK_MISSING_FILE".into(),
                    severity: Severity::Error,
                    file: bm_meta.rel_path.clone(),
                    line: None,
                    json_pointer: None,
                    message: format!("bookmarks.json lists '{}' but no matching .bookmark.json file exists", idx_id),
                });
            }
        }
    }

    for bm in &report.bookmarks {
        if report.bookmarks_meta.is_some() && !indexed.contains(bm.id.as_str()) {
            diags.push(Diagnostic {
                code: "BOOKMARK_UNINDEXED".into(),
                severity: Severity::Warning,
                file: bm.file.rel_path.clone(),
                line: None,
                json_pointer: None,
                message: format!("Bookmark '{}' ({}) is not listed in bookmarks.json", bm.display_name, bm.id),
            });
        }
        if let Some(sec) = &bm.active_section {
            if !page_visuals.contains_key(sec.as_str()) {
                diags.push(Diagnostic {
                    code: "STALE_BOOKMARK_PAGE".into(),
                    severity: Severity::Warning,
                    file: bm.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some("/explorationState/activeSection".into()),
                    message: format!("Bookmark '{}' targets missing page ID '{}'", bm.display_name, sec),
                });
            }
        }
        for (sec_id, vids) in &bm.section_visual_ids {
            match page_visuals.get(sec_id.as_str()) {
                None => diags.push(Diagnostic {
                    code: "STALE_BOOKMARK_PAGE".into(),
                    severity: Severity::Warning,
                    file: bm.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some(format!("/explorationState/sections/{sec_id}")),
                    message: format!("Bookmark '{}' references deleted section/page ID '{}'", bm.display_name, sec_id),
                }),
                Some(valid_vids) => {
                    for vid in vids {
                        if !valid_vids.contains(vid.as_str()) {
                            diags.push(Diagnostic {
                                code: "STALE_BOOKMARK_VISUAL".into(),
                                severity: Severity::Warning,
                                file: bm.file.rel_path.clone(),
                                line: None,
                                json_pointer: None,
                                message: format!(
                                    "Bookmark '{}' references missing visual ID '{}' on page '{}'",
                                    bm.display_name, vid, sec_id
                                ),
                            });
                        }
                    }
                }
            }
        }
    }
}

fn check_textbox_consistency(vis: &VisualInfo, diags: &mut Vec<Diagnostic>) {
    let Some(paras) = vis
        .file
        .value
        .pointer("/visual/objects/general/0/properties/paragraphs")
        .and_then(|v| v.as_array())
    else {
        return;
    };

    struct EntrySig {
        index: usize,
        label: String,
        has_bold_lead: bool,
        has_bullet: bool,
    }

    let mut entries = Vec::new();
    for (idx, p) in paras.iter().enumerate() {
        let Some(runs) = p.get("textRuns").and_then(|v| v.as_array()) else {
            continue;
        };
        let full: String = runs
            .iter()
            .filter_map(|r| r.get("value").and_then(|v| v.as_str()))
            .collect();
        let trimmed = full.trim();
        let Some((lhs, rhs)) = trimmed.split_once(':') else {
            continue;
        };
        if lhs.is_empty() || lhs.chars().count() > 55 || rhs.trim().is_empty() {
            continue;
        }
        let clean_label = lhs
            .trim()
            .trim_start_matches(['•', '-', '*'])
            .trim();
        if let Some(repeated) = detect_duplicate_label_prefix(clean_label, rhs) {
            diags.push(Diagnostic {
                code: "DUPLICATE_LABEL_PREFIX".into(),
                severity: Severity::Warning,
                file: vis.file.rel_path.clone(),
                line: None,
                json_pointer: Some(format!("/visual/objects/general/0/properties/paragraphs/{idx}")),
                message: format!(
                    "Textbox paragraph repeats label prefix '{repeated}: {repeated}:'"
                ),
            });
        }
        let first_non_ws = runs.iter().find(|r| {
            r.get("value")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
        });
        let has_bold_lead = first_non_ws
            .and_then(|r| r.pointer("/textStyle/fontWeight").and_then(|v| v.as_str()))
            .is_some_and(|w| w.eq_ignore_ascii_case("bold"));
        let has_bullet = trimmed.starts_with('•')
            || trimmed.starts_with('-')
            || p.get("listType").is_some();
        entries.push(EntrySig {
            index: idx,
            label: lhs.trim().to_string(),
            has_bold_lead,
            has_bullet,
        });
    }

    if entries.len() < 4 {
        return;
    }

    let mut counts: HashMap<(bool, bool), usize> = HashMap::new();
    for e in &entries {
        *counts.entry((e.has_bold_lead, e.has_bullet)).or_insert(0) += 1;
    }
    let (&majority_sig, &majority_count) = counts.iter().max_by_key(|(_, c)| **c).unwrap();
    if majority_count * 100 / entries.len() < 70 {
        return;
    }
    for e in &entries {
        if (e.has_bold_lead, e.has_bullet) != majority_sig {
            diags.push(Diagnostic {
                code: "TEXTBOX_FORMAT_DRIFT".into(),
                severity: Severity::Warning,
                file: vis.file.rel_path.clone(),
                line: None,
                json_pointer: Some(format!("/visual/objects/general/0/properties/paragraphs/{}", e.index)),
                message: format!(
                    "Textbox entry '{}' formatting (bold={}, bullet={}) deviates from majority style (bold={}, bullet={})",
                    e.label, e.has_bold_lead, e.has_bullet, majority_sig.0, majority_sig.1
                ),
            });
        }
    }
}

pub fn is_info_page_name(name: &str) -> bool {
    let l = name.trim().to_ascii_lowercase();
    l == "report information"
        || l == "report info"
        || l == "about"
        || l == "information"
        || l.starts_with("report information")
}

fn check_info_page_prose(page: &crate::pbir::PageInfo, diags: &mut Vec<Diagnostic>) {
    let mut seen_sentences: HashMap<String, String> = HashMap::new();
    for vis in &page.visuals {
        if vis.visual_type != "textbox" {
            continue;
        }
        let Some(paras) = vis
            .file
            .value
            .pointer("/visual/objects/general/0/properties/paragraphs")
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for p in paras {
            let text: String = p
                .get("textRuns")
                .and_then(|v| v.as_array())
                .map(|runs| {
                    runs.iter()
                        .filter_map(|r| r.get("value").and_then(|v| v.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            for sentence in text.split('.') {
                let norm = sentence
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                if norm.chars().count() < 40 {
                    continue;
                }
                if let Some(prev_vis) = seen_sentences.get(&norm) {
                    let preview: String = norm.chars().take(70).collect();
                    diags.push(Diagnostic {
                        code: "DUPLICATE_PROSE".into(),
                        severity: Severity::Warning,
                        file: vis.file.rel_path.clone(),
                        line: None,
                        json_pointer: None,
                        message: format!(
                            "Duplicated prose sentence on '{}' (first seen in visual '{}'): {:?}",
                            page.display_name, prev_vis, preview
                        ),
                    });
                } else {
                    seen_sentences.insert(norm, vis.id.clone());
                }
            }
        }
    }
}

fn check_line_ending_drift(report: &PbirReport, diags: &mut Vec<Diagnostic>) {
    let multi_line: Vec<_> = report
        .all_json_files
        .iter()
        .filter(|f| f.meta.line_ending != LineEnding::None)
        .collect();
    if multi_line.len() < 4 {
        return;
    }
    let crlf = multi_line
        .iter()
        .filter(|f| f.meta.line_ending == LineEnding::Crlf)
        .count();
    let lf = multi_line.len() - crlf;
    if crlf == 0 || lf == 0 {
        return;
    }
    let dominant = if crlf >= lf { LineEnding::Crlf } else { LineEnding::Lf };
    let minority = crlf.min(lf);
    if minority * 100 / multi_line.len() > 15 {
        return;
    }
    for f in multi_line {
        if f.meta.line_ending != dominant {
            diags.push(Diagnostic {
                code: "LINE_ENDING_DRIFT".into(),
                severity: Severity::Info,
                file: f.rel_path.clone(),
                line: None,
                json_pointer: None,
                message: format!("File uses {:?} while report uses {:?}", f.meta.line_ending, dominant),
            });
        }
    }
}

fn check_version_parity(
    model: &TmdlModel,
    info_page: Option<&crate::pbir::PageInfo>,
    diags: &mut Vec<Diagnostic>,
) {
    static VER_RE: OnceLock<Regex> = OnceLock::new();
    let re = VER_RE.get_or_init(|| Regex::new(r"(?i)\bv(\d+\.\d+(?:\.\d+)?)\b").unwrap());
    static QUOTED_VER_RE: OnceLock<Regex> = OnceLock::new();
    let qre = QUOTED_VER_RE.get_or_init(|| Regex::new(r#""[vV]?(\d+\.\d+(?:\.\d+)?)""#).unwrap());

    let model_ver = model
        .find_measure_anywhere("Version")
        .or_else(|| model.find_measure_anywhere("Report Version"))
        .and_then(|m| {
            qre.captures(&m.expression)
                .or_else(|| re.captures(&m.expression))
                .map(|c| (m, c[1].to_string()))
        });

    let Some((meas, ver_num)) = model_ver else {
        return;
    };
    let Some(ip) = info_page else {
        return;
    };

    // Compare TMDL version strictly against the FIRST (newest) version entry in Release Notes
    for vis in &ip.visuals {
        if vis.visual_type != "textbox" {
            continue;
        }
        let Some(paras) = vis
            .file
            .value
            .pointer("/visual/objects/general/0/properties/paragraphs")
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        let all_txt: String = paras
            .iter()
            .filter_map(|p| p.get("textRuns").and_then(|v| v.as_array()))
            .flat_map(|runs| runs.iter().filter_map(|r| r.get("value").and_then(|v| v.as_str())))
            .collect::<Vec<_>>()
            .join("\n");
        let is_release_box = all_txt.to_ascii_lowercase().contains("release notes")
            || vis
                .title
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains("release notes"));
        if !is_release_box {
            continue;
        }
        if let Some(cap) = re.captures(&all_txt) {
            let newest_note_ver = cap[1].to_string();
            if newest_note_ver != ver_num {
                diags.push(Diagnostic {
                    code: "VERSION_PARITY_MISMATCH".into(),
                    severity: Severity::Error,
                    file: vis.file.rel_path.clone(),
                    line: None,
                    json_pointer: None,
                    message: format!(
                        "TMDL measure '{}' reports version '{}' ({}:{}), but newest Release Notes entry is '{}'",
                        meas.name, ver_num, meas.file, meas.line, newest_note_ver
                    ),
                });
            }
            break;
        }
    }
}

fn detect_duplicate_label_prefix<'a>(label: &'a str, rhs: &str) -> Option<&'a str> {
    if label.is_empty() {
        return None;
    }
    let rhs_trim = rhs.trim_start();
    let (next_lhs, rest) = rhs_trim.split_once(':')?;
    if next_lhs.trim().eq_ignore_ascii_case(label)
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        Some(label)
    } else {
        None
    }
}

const CORE_VISUAL_TYPES: &[&str] = &[
    "actionButton",
    "advancedSlicerVisual",
    "aiNarratives",
    "areaChart",
    "azureMap",
    "barChart",
    "basicShape",
    "bookmarkNavigator",
    "card",
    "cardVisual",
    "clusteredBarChart",
    "clusteredColumnChart",
    "columnChart",
    "decompositionTreeVisual",
    "donutChart",
    "filledMap",
    "funnel",
    "gauge",
    "hundredPercentStackedAreaChart",
    "hundredPercentStackedBarChart",
    "hundredPercentStackedColumnChart",
    "image",
    "keyDriversVisual",
    "kpi",
    "lineChart",
    "lineClusteredColumnComboChart",
    "lineStackedColumnComboChart",
    "listSlicer",
    "map",
    "matrix",
    "multiRowCard",
    "pageNavigator",
    "pieChart",
    "pivotTable",
    "powerAutomateButton",
    "powerApps",
    "pythonVisual",
    "qnaVisual",
    "ribbonChart",
    "scatterChart",
    "scriptVisual",
    "shape",
    "shapeMap",
    "slicer",
    "stackedAreaChart",
    "tableEx",
    "textSlicer",
    "textbox",
    "treemap",
    "visualGroup",
    "waterfallChart",
];

fn is_valid_page_slug(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn check_pbir_desktop_structure(report: &PbirReport, report_rel: &str, diags: &mut Vec<Diagnostic>) {
    // 1. definition.pbir datasetReference resolution
    if let Some(dp) = &report.definition_pbir {
        let ds = dp.value.get("datasetReference").and_then(|v| v.as_object());
        if let Some(ds) = ds {
            if let Some(bp) = ds.get("byPath") {
                let path_str = bp.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
                if path_str.is_empty() {
                    diags.push(Diagnostic {
                        code: "PBIR_BYPATH_MISSING".into(),
                        severity: Severity::Error,
                        file: dp.rel_path.clone(),
                        line: None,
                        json_pointer: Some("/datasetReference/byPath/path".into()),
                        message: "definition.pbir datasetReference.byPath.path is empty".into(),
                    });
                } else {
                    let resolved = crate::fs_safe::join_relative_components(&report.report_dir, path_str)
                        .ok()
                        .and_then(|p| crate::fs_safe::confine_existing_file(&report.root_dir, &p).ok())
                        .filter(|p| p.is_dir());
                    if resolved.is_none() {
                        diags.push(Diagnostic {
                            code: "PBIR_BYPATH_MISSING".into(),
                            severity: Severity::Error,
                            file: dp.rel_path.clone(),
                            line: None,
                            json_pointer: Some("/datasetReference/byPath/path".into()),
                            message: format!(
                                "datasetReference.byPath.path '{}' does not resolve to a semantic model directory",
                                path_str
                            ),
                        });
                    }
                }
            } else if let Some(bc) = ds.get("byConnection") {
                let cs = bc.get("connectionString").and_then(|v| v.as_str()).unwrap_or("").trim();
                if cs.is_empty() {
                    diags.push(Diagnostic {
                        code: "PBIR_BYCONNECTION_EMPTY".into(),
                        severity: Severity::Error,
                        file: dp.rel_path.clone(),
                        line: None,
                        json_pointer: Some("/datasetReference/byConnection/connectionString".into()),
                        message: "definition.pbir datasetReference.byConnection is missing connectionString".into(),
                    });
                }
            } else {
                diags.push(Diagnostic {
                    code: "PBIR_NO_DATASET_REF".into(),
                    severity: Severity::Error,
                    file: dp.rel_path.clone(),
                    line: None,
                    json_pointer: Some("/datasetReference".into()),
                    message: "definition.pbir datasetReference must contain byPath or byConnection".into(),
                });
            }
        }
    }

    // 2. Page folder slug regex, pageOrder parity, and orphan page folders
    // Note: Power BI Desktop matches `pages.json` `pageOrder` against each page's `page.json` `"name"`
    // field (not necessarily the directory name — human-readable folder names are valid in PBIR).
    let pages_dir = report.report_dir.join("definition").join("pages");
    let pages_meta_rel = report
        .pages_meta
        .as_ref()
        .map(|m| m.rel_path.clone())
        .unwrap_or_else(|| format!("{report_rel}/definition/pages/pages.json"));
    if pages_dir.is_dir() && !report.page_order.is_empty() {
        let mut known_page_ids: HashSet<String> = report.pages.iter().map(|p| p.id.clone()).collect();
        let mut folder_to_id: HashMap<String, Option<String>> = HashMap::new();
        for p in &report.pages {
            if let Some(fname) = p
                .file
                .path
                .parent()
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().to_string())
            {
                folder_to_id.insert(fname, Some(p.id.clone()));
            }
        }
        let mut on_disk_folders: Vec<(String, std::path::PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&pages_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                let slug = fname.strip_suffix(".Page").unwrap_or(&fname).to_string();
                if !is_valid_page_slug(&slug) {
                    let rel = p
                        .strip_prefix(&report.root_dir)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    diags.push(Diagnostic {
                        code: "PBIR_PAGE_NAME_INVALID".into(),
                        severity: Severity::Error,
                        file: rel,
                        line: None,
                        json_pointer: None,
                        message: format!(
                            "Page folder '{}' contains characters outside [A-Za-z0-9_-] — Power BI Desktop will silently ignore this page",
                            fname
                        ),
                    });
                }
                if !folder_to_id.contains_key(&fname) {
                    folder_to_id.insert(fname.clone(), None);
                } else {
                    known_page_ids.insert(slug.clone());
                }
                on_disk_folders.push((fname, p));
            }
        }
        let order_set: HashSet<&str> = report.page_order.iter().map(|s| s.as_str()).collect();
        for pid in &report.page_order {
            if !is_valid_page_slug(pid) {
                diags.push(Diagnostic {
                    code: "PBIR_PAGE_NAME_INVALID".into(),
                    severity: Severity::Error,
                    file: pages_meta_rel.clone(),
                    line: None,
                    json_pointer: Some("/pageOrder".into()),
                    message: format!(
                        "Page ID '{}' contains characters outside [A-Za-z0-9_-] — Power BI Desktop will silently ignore this page",
                        pid
                    ),
                });
            }
            if !known_page_ids.contains(pid) {
                diags.push(Diagnostic {
                    code: "PBIR_PAGE_FOLDER_MISSING".into(),
                    severity: Severity::Error,
                    file: pages_meta_rel.clone(),
                    line: None,
                    json_pointer: Some("/pageOrder".into()),
                    message: format!(
                        "pages.json pageOrder lists '{}' but no matching page.json exists under definition/pages/",
                        pid
                    ),
                });
            }
        }
        for (fname, folder) in &on_disk_folders {
            let slug = fname.strip_suffix(".Page").unwrap_or(fname);
            let page_id = folder_to_id.get(fname).and_then(|o| o.as_deref()).unwrap_or(slug);
            if !order_set.contains(page_id) && !order_set.contains(slug) {
                let rel = folder
                    .strip_prefix(&report.root_dir)
                    .unwrap_or(folder)
                    .to_string_lossy()
                    .replace('\\', "/");
                diags.push(Diagnostic {
                    code: "PBIR_ORPHAN_PAGE_FOLDER".into(),
                    severity: Severity::Warning,
                    file: rel,
                    line: None,
                    json_pointer: None,
                    message: format!(
                        "Page folder '{}' (id='{}') is not listed in pages.json pageOrder (delete it or add it to pageOrder)",
                        fname, page_id
                    ),
                });
            }
        }
    }

    // 3. report.json resourcePackages (StaticResources files + baseTheme registration) and custom visual ids
    let mut custom_visual_ids: HashSet<String> = HashSet::new();
    if let Some(rj) = &report.report_json {
        if let Some(pkgs) = rj.value.get("resourcePackages").and_then(|v| v.as_array()) {
            for (pi, pkg) in pkgs.iter().enumerate() {
                let ptype = pkg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ptype == "CustomVisual" {
                    if let Some(name) = pkg.get("name").and_then(|v| v.as_str()) {
                        custom_visual_ids.insert(name.to_string());
                    }
                }
                if ptype != "SharedResources" && ptype != "RegisteredResources" {
                    continue;
                }
                if let Some(items) = pkg.get("items").and_then(|v| v.as_array()) {
                    for (ii, item) in items.iter().enumerate() {
                        let Some(item_path) = item.get("path").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if item_path.is_empty() {
                            continue;
                        }
                        let target = report
                            .report_dir
                            .join("StaticResources")
                            .join(ptype)
                            .join(item_path);
                        if !target.exists() {
                            diags.push(Diagnostic {
                                code: "PBIR_RESOURCE_MISSING".into(),
                                severity: Severity::Error,
                                file: rj.rel_path.clone(),
                                line: None,
                                json_pointer: Some(format!("/resourcePackages/{pi}/items/{ii}/path")),
                                message: format!(
                                    "resourcePackages {} item '{}' references missing file StaticResources/{}/{}",
                                    ptype,
                                    item.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                                    ptype,
                                    item_path
                                ),
                            });
                        }
                    }
                }
            }
            if let Some(base) = rj.value.pointer("/themeCollection/baseTheme") {
                if base.get("type").and_then(|v| v.as_str()) == Some("SharedResources") {
                    if let Some(bname) = base.get("name").and_then(|v| v.as_str()) {
                        let matched = pkgs.iter().any(|pkg| {
                            pkg.get("type").and_then(|v| v.as_str()) == Some("SharedResources")
                                && pkg
                                    .get("items")
                                    .and_then(|v| v.as_array())
                                    .is_some_and(|items| {
                                        items.iter().any(|it| it.get("name").and_then(|v| v.as_str()) == Some(bname))
                                    })
                        });
                        if !matched {
                            diags.push(Diagnostic {
                                code: "PBIR_BASE_THEME_UNREGISTERED".into(),
                                severity: Severity::Error,
                                file: rj.rel_path.clone(),
                                line: None,
                                json_pointer: Some("/themeCollection/baseTheme/name".into()),
                                message: format!(
                                    "themeCollection.baseTheme '{}' has type SharedResources but is missing from resourcePackages",
                                    bname
                                ),
                            });
                        }
                    }
                }
            }
        }
        if let Some(cvs) = rj.value.get("publicCustomVisuals").and_then(|v| v.as_array()) {
            for cv in cvs {
                if let Some(s) = cv.as_str() {
                    custom_visual_ids.insert(s.to_string());
                }
            }
        }
    }

    // 4. Visual-level Desktop-frown structure checks (tableEx active parity, columnWidth selectors,
    //    expansionStates integrity, and core visualType catalog check)
    for page in &report.pages {
        for vis in &page.visuals {
            if vis.is_group {
                continue;
            }
            let Some(vobj) = vis.file.value.get("visual") else {
                continue;
            };

            // 4a. Unknown core visualType check (skipping registered custom visuals)
            if !vis.visual_type.is_empty()
                && !CORE_VISUAL_TYPES.contains(&vis.visual_type.as_str())
                && !custom_visual_ids.contains(&vis.visual_type)
            {
                diags.push(Diagnostic {
                    code: "PBIR_UNKNOWN_VISUAL_TYPE".into(),
                    severity: Severity::Warning,
                    file: vis.file.rel_path.clone(),
                    line: None,
                    json_pointer: Some("/visual/visualType".into()),
                    message: format!(
                        "visualType '{}' is not a standard Power BI core visual or registered custom visual (Desktop will ask to add a custom visual if misspelled)",
                        vis.visual_type
                    ),
                });
            }

            // 4b. tableEx / pivotTable / matrix mixed active:true projections
            if matches!(vis.visual_type.as_str(), "tableEx" | "pivotTable" | "matrix") {
                if let Some(projs) = vobj
                    .pointer("/query/queryState/Values/projections")
                    .and_then(|v| v.as_array())
                {
                    if projs.len() >= 2 {
                        let any_true = projs
                            .iter()
                            .any(|p| p.get("active").and_then(|v| v.as_bool()) == Some(true));
                        let all_true = projs
                            .iter()
                            .all(|p| p.get("active").and_then(|v| v.as_bool()) == Some(true));
                        if any_true && !all_true {
                            let off: Vec<String> = projs
                                .iter()
                                .filter(|p| p.get("active").and_then(|v| v.as_bool()) != Some(true))
                                .map(|p| {
                                    p.pointer("/field/Measure/Property")
                                        .or_else(|| p.pointer("/field/Column/Property"))
                                        .or_else(|| p.get("queryRef"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("?")
                                        .to_string()
                                })
                                .collect();
                            diags.push(Diagnostic {
                                code: "PBIR_TABLEEX_INACTIVE_PROJECTION".into(),
                                severity: Severity::Error,
                                file: vis.file.rel_path.clone(),
                                line: None,
                                json_pointer: Some("/visual/query/queryState/Values/projections".into()),
                                message: format!(
                                    "{} mixes active:true with omitted/false on Values projections ({}) — Desktop unchecks those fields",
                                    vis.visual_type,
                                    off.join(", ")
                                ),
                            });
                        }
                    }
                }
            }

            // 4c. columnWidth selector shape validation (e.g. `"total": true` Desktop frown)
            if let Some(entries) = vobj.pointer("/objects/columnWidth").and_then(|v| v.as_array()) {
                for (i, entry) in entries.iter().enumerate() {
                    let Some(sel) = entry.get("selector").and_then(|v| v.as_object()) else {
                        diags.push(Diagnostic {
                            code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                            severity: Severity::Error,
                            file: vis.file.rel_path.clone(),
                            line: None,
                            json_pointer: Some(format!("/visual/objects/columnWidth/{i}")),
                            message: format!("columnWidth[{i}] is missing a selector object"),
                        });
                        continue;
                    };
                    if let Some(meta) = sel.get("metadata") {
                        if !meta.is_string() {
                            diags.push(Diagnostic {
                                code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                                severity: Severity::Error,
                                file: vis.file.rel_path.clone(),
                                line: None,
                                json_pointer: Some(format!("/visual/objects/columnWidth/{i}/selector/metadata")),
                                message: format!("columnWidth[{i}].selector.metadata must be a string"),
                            });
                        }
                    }
                    if let Some(data_val) = sel.get("data") {
                        let Some(data_arr) = data_val.as_array() else {
                            diags.push(Diagnostic {
                                code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                                severity: Severity::Error,
                                file: vis.file.rel_path.clone(),
                                line: None,
                                json_pointer: Some(format!("/visual/objects/columnWidth/{i}/selector/data")),
                                message: format!("columnWidth[{i}].selector.data must be an array"),
                            });
                            continue;
                        };
                        for (j, d) in data_arr.iter().enumerate() {
                            let Some(dobj) = d.as_object() else {
                                diags.push(Diagnostic {
                                    code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                                    severity: Severity::Error,
                                    file: vis.file.rel_path.clone(),
                                    line: None,
                                    json_pointer: Some(format!("/visual/objects/columnWidth/{i}/selector/data/{j}")),
                                    message: format!("columnWidth[{i}].selector.data[{j}] must be an object"),
                                });
                                continue;
                            };
                            if let Some(tot) = dobj.get("total") {
                                if !tot.is_array() {
                                    diags.push(Diagnostic {
                                        code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                                        severity: Severity::Error,
                                        file: vis.file.rel_path.clone(),
                                        line: None,
                                        json_pointer: Some(format!(
                                            "/visual/objects/columnWidth/{i}/selector/data/{j}/total"
                                        )),
                                        message: format!(
                                            "columnWidth[{i}].selector.data[{j}].total must be an array of Column objects (got {}) — Desktop rejects boolean/scalar total",
                                            tot
                                        ),
                                    });
                                }
                            }
                            for key in dobj.keys() {
                                if key != "scopeId" && key != "total" {
                                    diags.push(Diagnostic {
                                        code: "PBIR_COLUMN_WIDTH_SELECTOR".into(),
                                        severity: Severity::Error,
                                        file: vis.file.rel_path.clone(),
                                        line: None,
                                        json_pointer: Some(format!(
                                            "/visual/objects/columnWidth/{i}/selector/data/{j}/{key}"
                                        )),
                                        message: format!(
                                            "columnWidth[{i}].selector.data[{j}] has unexpected key '{key}' (expected scopeId or total)"
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }
            }

            // 4d. expansionStates integrity (levels[].queryRefs and root.children[].identityValues)
            if let Some(states) = vobj.get("expansionStates").and_then(|v| v.as_array()) {
                for (si, st) in states.iter().enumerate() {
                    if let Some(levels) = st.get("levels").and_then(|v| v.as_array()) {
                        for (li, lvl) in levels.iter().enumerate() {
                            let empty = lvl
                                .get("queryRefs")
                                .and_then(|v| v.as_array())
                                .is_none_or(|a| a.is_empty());
                            if empty {
                                diags.push(Diagnostic {
                                    code: "PBIR_EXPANSION_STATE_INVALID".into(),
                                    severity: Severity::Error,
                                    file: vis.file.rel_path.clone(),
                                    line: None,
                                    json_pointer: Some(format!("/visual/expansionStates/{si}/levels/{li}")),
                                    message: format!(
                                        "expansionStates[{si}].levels[{li}] has empty/missing queryRefs"
                                    ),
                                });
                            }
                        }
                    }
                    if let Some(children) = st.pointer("/root/children").and_then(|v| v.as_array()) {
                        for (ci, child) in children.iter().enumerate() {
                            let empty = child
                                .get("identityValues")
                                .and_then(|v| v.as_array())
                                .is_none_or(|a| a.is_empty());
                            if empty {
                                diags.push(Diagnostic {
                                    code: "PBIR_EXPANSION_STATE_INVALID".into(),
                                    severity: Severity::Error,
                                    file: vis.file.rel_path.clone(),
                                    line: None,
                                    json_pointer: Some(format!(
                                        "/visual/expansionStates/{si}/root/children/{ci}"
                                    )),
                                    message: format!(
                                        "expansionStates[{si}].root.children[{ci}] has empty/missing identityValues"
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_duplicate_label_prefix_without_false_positives() {
        assert_eq!(
            detect_duplicate_label_prefix("Finance", " Finance: gl.vw_exec_pl_month"),
            Some("Finance")
        );
        assert_eq!(
            detect_duplicate_label_prefix("Debtors", " debtors: summary"),
            Some("Debtors")
        );
        // Should not flag URLs or normal colon prose
        assert_eq!(detect_duplicate_label_prefix("http", " http://example.com"), None);
        assert_eq!(detect_duplicate_label_prefix("Note", " see Section 1: overview"), None);
    }

    #[test]
    fn validates_pbir_literals_strictly() {
        assert!(is_valid_pbir_typed_literal("'Australia'"));
        assert!(is_valid_pbir_typed_literal("'O''Brien'"));
        assert!(is_valid_pbir_typed_literal("1D"));
        assert!(is_valid_pbir_typed_literal("1.5e-3D"));
        assert!(is_valid_pbir_typed_literal("42L"));
        assert!(is_valid_pbir_typed_literal("-3.14M"));
        assert!(is_valid_pbir_typed_literal("true"));
        assert!(is_valid_pbir_typed_literal("datetime'2026-01-01T00:00:00'"));
        assert!(is_valid_pbir_typed_literal("datetimeoffset'2026-01-01T00:00:00Z'"));
        // Desktop crash cases:
        assert!(!is_valid_pbir_typed_literal("1"));
        assert!(!is_valid_pbir_typed_literal("Australia"));
        assert!(!is_valid_pbir_typed_literal("'O'Brien'"));
        assert!(!is_valid_pbir_typed_literal("datetime'broken"));
        assert!(!is_valid_pbir_typed_literal(""));
    }
}
