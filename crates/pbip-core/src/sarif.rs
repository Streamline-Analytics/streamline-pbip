use crate::lint::{Severity, ValidationReport};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// RFC 3986 percent-encode a single URI path segment (preserving unreserved chars `A-Za-z0-9-._~`).
fn encode_uri_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Sanitize and RFC 3986 percent-encode a relative file path into a valid SARIF 2.1.0 URI
/// (strips Windows `\\?\` / drive letters, removes `..` / `.`, encodes spaces/special chars).
fn sanitize_sarif_uri(file: &str, prefix: Option<&str>) -> String {
    let mut norm = file.replace('\\', "/");
    if let Some(rest) = norm.strip_prefix("//?/") {
        norm = rest.to_string();
    }
    // Strip Windows drive prefix (e.g. `C:/...`) so SARIF consumers don't see `c:` as a URI scheme
    if norm.len() >= 2 && norm.as_bytes()[0].is_ascii_alphabetic() && norm.as_bytes()[1] == b':' {
        norm = norm[2..].to_string();
    }
    let mut segs: Vec<String> = Vec::new();
    if let Some(pref) = prefix {
        for s in pref.replace('\\', "/").split('/') {
            if !s.is_empty() && s != "." && s != ".." {
                segs.push(encode_uri_segment(s));
            }
        }
    }
    for s in norm.split('/') {
        if !s.is_empty() && s != "." && s != ".." {
            segs.push(encode_uri_segment(s));
        }
    }
    if segs.is_empty() {
        ".".to_string()
    } else {
        segs.join("/")
    }
}

pub fn to_sarif(report: &ValidationReport) -> Value {
    to_sarif_with_prefix(report, None)
}

/// Convert a `ValidationReport` into a standard SARIF 2.1.0 JSON document with optional
/// repo-relative `uri_prefix` for accurate inline PR annotations.
pub fn to_sarif_with_prefix(report: &ValidationReport, uri_prefix: Option<&str>) -> Value {
    let mut rules_map: BTreeMap<String, (&'static str, &'static str)> = BTreeMap::new();
    let mut results: Vec<Value> = Vec::with_capacity(report.diagnostics.len());

    for d in &report.diagnostics {
        let level = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "note",
        };
        rules_map
            .entry(d.code.clone())
            .or_insert_with(|| rule_meta(&d.code));

        let uri = sanitize_sarif_uri(&d.file, uri_prefix);
        let start_line = d.line.unwrap_or(1).max(1);
        let loc = json!({
            "physicalLocation": {
                "artifactLocation": { "uri": uri },
                "region": { "startLine": start_line }
            }
        });
        let mut res = json!({
            "ruleId": d.code,
            "level": level,
            "message": { "text": d.message },
            "locations": [loc]
        });
        if let Some(ptr) = &d.json_pointer {
            res["properties"] = json!({ "jsonPointer": ptr });
        }
        results.push(res);
    }

    let rules: Vec<Value> = rules_map
        .into_iter()
        .map(|(id, (default_level, desc))| {
            json!({
                "id": id,
                "shortDescription": { "text": desc },
                "defaultConfiguration": { "level": default_level }
            })
        })
        .collect();

    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "streamline-pbip",
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://github.com/Streamline-Analytics/streamline-pbip",
                    "rules": rules
                }
            },
            "results": results
        }]
    })
}

fn rule_meta(code: &str) -> (&'static str, &'static str) {
    match code {
        "JSON_PARSE_ERROR" => ("error", "Malformed JSON in PBIR file"),
        "SCHEMA_ERROR" => ("error", "PBIR JSON violates official Microsoft Fabric schema"),
        "SCHEMA_UNAVAILABLE" => ("warning", "Microsoft Fabric schema could not be loaded"),
        "FIELD_NOT_FOUND" | "FIELD_TABLE_NOT_FOUND" => ("error", "PBIR visual/filter references missing TMDL field or table"),
        "TMDL_LOAD_ERROR" => ("error", "Sibling TMDL semantic model failed to load"),
        "TMDL_DUPLICATE_MEASURE" => ("error", "Duplicate measure name across semantic model"),
        "TMDL_ENTITY_REMOVE_COLUMNS" => ("error", "Entity partition contains Table.RemoveColumns"),
        "TMDL_ORPHAN_LINE" | "TMDL_ORPHAN_TOP_LEVEL" | "TMDL_UNCLOSED_FENCE" => ("error", "Malformed TMDL structure"),
        "TMDL_DOC_COMMENT_INDENT" => ("error", "TMDL /// doc comment indented at >=2 tabs orphans next object"),
        "TMDL_ORPHAN_PROPERTY" => ("error", "TMDL property line after blank line inside property list"),
        "TMDL_SORT_BY_MISSING" => ("error", "TMDL sortByColumn target column does not exist in table"),
        "TMDL_SELECT_COLUMNS_MISSING" => ("error", "TMDL sourceColumn missing from M Table.SelectColumns list"),
        "TMDL_DUPLICATE_OBJECT" => ("error", "Duplicate column/object declaration in TMDL table"),
        "TMDL_STRAY_LINE_COMMENT" => ("warning", "Free-standing // comment outside DAX/M expression block"),
        "DUPLICATE_PBIR_ID" => ("error", "Duplicate PBIR page or visual ID"),
        "Z_ORDER_OCCLUSION" => ("error", "Interactive visual occluded by higher-z visual"),
        "OFF_CANVAS" => ("warning", "Visual extends outside page canvas"),
        "UNQUOTED_LITERAL" => ("error", "Malformed or unquoted PBIR literal"),
        "SORT_DISPLAY_NAME" => ("error", "Illegal displayName inside sortDefinition"),
        "CF_MISSING_SELECTOR" => ("warning", "Conditional formatting missing selector"),
        "BOOKMARKS_INDEX_MISSING" | "BOOKMARK_MISSING_FILE" => ("error", "Missing bookmarks.json index or referenced bookmark file"),
        "STALE_BOOKMARK_PAGE" | "STALE_BOOKMARK_VISUAL" | "BOOKMARK_UNINDEXED" => ("warning", "Bookmark integrity or index mismatch"),
        "TEXTBOX_FORMAT_DRIFT" | "DUPLICATE_PROSE" => ("warning", "Report Information / textbox formatting or duplicate prose issue"),
        "LINE_ENDING_DRIFT" => ("note", "Mixed CRLF/LF line endings across PBIP files"),
        "CONTRACT_VIOLATION" | "CONTRACT_MEASURE_MISSING" | "VERSION_PARITY_MISMATCH" => ("error", "Semantic contract or version parity violation"),
        "INFO_PAGE_MISSING" => ("warning", "Report Information page is missing"),
        _ => ("warning", "PBIP/PBIR/TMDL validation finding"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::{Diagnostic, ValidationStats};

    #[test]
    fn emits_valid_sarif_2_1_0_with_encoded_sanitized_paths() {
        let rep = ValidationReport {
            valid: false,
            report_dir: "Demo.Report".into(),
            semantic_model_dir: None,
            error_count: 1,
            warning_count: 0,
            info_count: 0,
            stats: ValidationStats {
                pages: 1,
                visuals: 1,
                bookmarks: 0,
                json_files: 2,
                tmdl_tables: 0,
                tmdl_measures: 0,
                schema_validated_files: 0,
                schema_skipped_files: 0,
                has_info_page: false,
            },
            diagnostics: vec![Diagnostic {
                code: "Z_ORDER_OCCLUSION".into(),
                severity: Severity::Error,
                file: "C:\\..\\My Report\\definition\\pages\\p1\\visuals\\v1\\visual.json".into(),
                line: None,
                json_pointer: Some("/position/z".into()),
                message: "Buried slicer".into(),
            }],
        };
        let s = to_sarif(&rep);
        assert_eq!(s["version"], "2.1.0");
        let uri = s["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .unwrap();
        assert!(!uri.contains(".."));
        assert!(!uri.contains('\\'));
        assert!(!uri.contains("C:"));
        assert_eq!(uri, "My%20Report/definition/pages/p1/visuals/v1/visual.json");
        assert_eq!(s["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"], 1);
    }
}
