use crate::pbir::{VisualPosition, quote_pbir_literal};
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub const DEFAULT_VISUAL_SCHEMA: &str =
    "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json";
pub const DEFAULT_PAGE_SCHEMA: &str =
    "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/page/2.1.0/schema.json";

pub const SUPPORTED_VISUAL_TEMPLATES: &[&str] = &[
    "cardVisual",
    "kpi",
    "pivotTable",
    "tableEx",
    "clusteredBarChart",
    "clusteredColumnChart",
    "lineChart",
    "lineClusteredColumnComboChart",
    "slicer",
    "advancedSlicerVisual",
    "textbox",
    "shape",
    "actionButton",
    "pageNavigator",
    "bookmarkNavigator",
];

pub struct NewVisualSpec<'a> {
    pub id: &'a str,
    pub visual_type: &'a str,
    pub schema_url: Option<&'a str>,
    pub position: VisualPosition,
    pub title: Option<&'a str>,
    pub entity: Option<&'a str>,
    pub property: Option<&'a str>,
    pub is_measure: bool,
    pub text_body: Option<&'a str>,
}

/// Build a schema-valid `visual.json` for any of the 15 core Power BI visual types.
pub fn build_visual_template(spec: &NewVisualSpec<'_>) -> Result<Value> {
    if !SUPPORTED_VISUAL_TEMPLATES.contains(&spec.visual_type) {
        bail!(
            "Unsupported visual_type {:?}. Supported templates: {}",
            spec.visual_type,
            SUPPORTED_VISUAL_TEMPLATES.join(", ")
        );
    }

    let mut visual_obj = json!({
        "visualType": spec.visual_type,
        "drillFilterOtherVisuals": true
    });

    if let (Some(entity), Some(prop)) = (spec.entity, spec.property) {
        let bucket = match spec.visual_type {
            "cardVisual" => "Data",
            "kpi" => "Indicator",
            "pivotTable" | "tableEx" | "slicer" | "advancedSlicerVisual" => "Values",
            "clusteredBarChart" | "clusteredColumnChart" | "lineChart" => "Y",
            "lineClusteredColumnComboChart" => "ColumnY",
            _ => "Values",
        };
        let field_node = if spec.is_measure {
            json!({
                "Measure": {
                    "Expression": { "SourceRef": { "Entity": entity } },
                    "Property": prop
                }
            })
        } else {
            json!({
                "Column": {
                    "Expression": { "SourceRef": { "Entity": entity } },
                    "Property": prop
                }
            })
        };
        visual_obj["query"] = json!({
            "queryState": {
                bucket: {
                    "projections": [{
                        "field": field_node,
                        "queryRef": format!("{entity}.{prop}"),
                        "nativeQueryRef": prop
                    }]
                }
            }
        });
    }

    match spec.visual_type {
        "textbox" => {
            let body = spec.text_body.unwrap_or("Enter text");
            visual_obj["objects"] = json!({
                "general": [{
                    "properties": {
                        "paragraphs": build_paragraphs(body, false)
                    }
                }]
            });
        }
        "shape" => {
            visual_obj["objects"] = json!({
                "shape": [{
                    "properties": {
                        "tileShape": { "expr": { "Literal": { "Value": "'rectangle'" } } }
                    }
                }],
                "fill": [{
                    "properties": {
                        "fillColor": { "solid": { "color": { "expr": { "Literal": { "Value": "'#0F172A'" } } } } }
                    }
                }]
            });
        }
        "actionButton" => {
            let label = spec.title.unwrap_or("Action");
            visual_obj["objects"] = json!({
                "text": [{
                    "properties": {
                        "show": { "expr": { "Literal": { "Value": "true" } } },
                        "text": { "expr": { "Literal": { "Value": quote_pbir_literal(label) } } }
                    }
                }]
            });
        }
        _ => {}
    }

    if let Some(title) = spec.title {
        if spec.visual_type != "actionButton" {
            visual_obj["visualContainerObjects"] = json!({
                "title": [{
                    "properties": {
                        "show": { "expr": { "Literal": { "Value": "true" } } },
                        "text": { "expr": { "Literal": { "Value": quote_pbir_literal(title) } } }
                    }
                }]
            });
        }
    }

    Ok(json!({
        "$schema": spec.schema_url.unwrap_or(DEFAULT_VISUAL_SCHEMA),
        "name": spec.id,
        "position": {
            "x": spec.position.x,
            "y": spec.position.y,
            "z": spec.position.z,
            "height": spec.position.height,
            "width": spec.position.width,
            "tabOrder": spec.position.tab_order.unwrap_or(0)
        },
        "visual": visual_obj
    }))
}

/// Convert newline-separated text into PBIR textbox `paragraphs` (always >= 1 paragraph).
pub fn build_paragraphs(body: &str, bold_colon_prefix: bool) -> Value {
    if body.is_empty() {
        return json!([{ "textRuns": [{ "value": "" }] }]);
    }
    let paras: Vec<Value> = body
        .lines()
        .map(|line| {
            if bold_colon_prefix {
                if let Some((lhs, rhs)) = line.split_once(':') {
                    if !lhs.trim().is_empty() && lhs.chars().count() <= 55 && !rhs.trim().is_empty() {
                        return json!({
                            "textRuns": [
                                {
                                    "value": format!("{lhs}:"),
                                    "textStyle": { "fontWeight": "bold" }
                                },
                                {
                                    "value": rhs
                                }
                            ]
                        });
                    }
                }
            }
            json!({
                "textRuns": [{ "value": line }]
            })
        })
        .collect();
    if paras.is_empty() {
        json!([{ "textRuns": [{ "value": "" }] }])
    } else {
        Value::Array(paras)
    }
}

pub fn build_page_json(
    page_id: &str,
    display_name: &str,
    width: f64,
    height: f64,
    bg_hex: Option<&str>,
    schema_url: Option<&str>,
) -> Value {
    let mut page = json!({
        "$schema": schema_url.unwrap_or(DEFAULT_PAGE_SCHEMA),
        "name": page_id,
        "displayName": display_name,
        "displayOption": "FitToPage",
        "height": height,
        "width": width
    });
    if let Some(hex) = bg_hex {
        page["objects"] = json!({
            "background": [{
                "properties": {
                    "color": { "solid": { "color": { "expr": { "Literal": { "Value": quote_pbir_literal(hex) } } } } },
                    "transparency": { "expr": { "Literal": { "Value": "0D" } } }
                }
            }]
        });
    }
    page
}

pub struct InfoPageTheme {
    pub canvas_bg: String,
    pub header_bg: String,
    pub card_bg: String,
    pub border_hex: String,
    pub accent_hex: String,
}

impl Default for InfoPageTheme {
    fn default() -> Self {
        Self {
            canvas_bg: "#F8FAFC".into(),
            header_bg: "#0F172A".into(),
            card_bg: "#FFFFFF".into(),
            border_hex: "#E2E8F0".into(),
            accent_hex: "#0EA5E9".into(),
        }
    }
}

fn is_valid_hex(s: &str) -> bool {
    let t = s.trim();
    t.starts_with('#')
        && (t.len() == 7 || t.len() == 9)
        && t[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn theme_from_report_json(theme_val: Option<&Value>) -> InfoPageTheme {
    let mut t = InfoPageTheme::default();
    if let Some(tv) = theme_val {
        if let Some(arr) = tv.get("dataColors").and_then(|v| v.as_array()) {
            if let Some(c0) = arr.first().and_then(|v| v.as_str()).filter(|s| is_valid_hex(s)) {
                t.header_bg = c0.trim().to_ascii_uppercase();
            }
            if let Some(c1) = arr.get(1).and_then(|v| v.as_str()).filter(|s| is_valid_hex(s)) {
                t.accent_hex = c1.trim().to_ascii_uppercase();
            }
        }
        if let Some(bg) = tv.get("background").and_then(|v| v.as_str()).filter(|s| is_valid_hex(s)) {
            t.card_bg = bg.trim().to_ascii_uppercase();
        }
    }
    t
}
