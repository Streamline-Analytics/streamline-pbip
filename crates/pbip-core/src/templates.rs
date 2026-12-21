use crate::pbir::{VisualPosition, quote_pbir_literal};
use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

pub const DEFAULT_VISUAL_SCHEMA: &str =
    "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json";
pub const DEFAULT_PAGE_SCHEMA: &str =
    "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/page/2.1.0/schema.json";

pub const SUPPORTED_VISUAL_TEMPLATES: &[&str] = &[
    "cardVisual",
    "card",
    "multiRowCard",
    "kpi",
    "gauge",
    "pivotTable",
    "tableEx",
    "clusteredBarChart",
    "clusteredColumnChart",
    "barChart",
    "columnChart",
    "hundredPercentStackedBarChart",
    "hundredPercentStackedColumnChart",
    "lineChart",
    "areaChart",
    "stackedAreaChart",
    "lineClusteredColumnComboChart",
    "lineStackedColumnComboChart",
    "ribbonChart",
    "waterfallChart",
    "funnel",
    "scatterChart",
    "pieChart",
    "donutChart",
    "treemap",
    "slicer",
    "advancedSlicerVisual",
    "listSlicer",
    "textSlicer",
    "textbox",
    "shape",
    "actionButton",
    "pageNavigator",
    "bookmarkNavigator",
    "image",
];

#[derive(Debug, Clone, Serialize)]
pub struct VisualTypeSpec {
    pub visual_type: &'static str,
    pub category: &'static str,
    pub roles: &'static [&'static str],
    pub default_value_role: Option<&'static str>,
    pub has_template: bool,
}

/// Canonical Power BI core visual types and their PBIR `queryState` data roles.
pub fn visual_type_catalog() -> Vec<VisualTypeSpec> {
    let entries: &[(&str, &str, &[&str], Option<&str>)] = &[
        ("cardVisual", "kpi", &["Data", "Tooltips"], Some("Data")),
        ("card", "kpi", &["Values"], Some("Values")),
        ("multiRowCard", "kpi", &["Values"], Some("Values")),
        ("kpi", "kpi", &["Indicator", "TrendAxis", "TargetGoals"], Some("Indicator")),
        ("gauge", "kpi", &["Y", "MinValue", "MaxValue", "TargetValue", "Tooltips"], Some("Y")),
        ("pivotTable", "table", &["Rows", "Columns", "Values", "Tooltips"], Some("Values")),
        ("matrix", "table", &["Rows", "Columns", "Values", "Tooltips"], Some("Values")),
        ("tableEx", "table", &["Values"], Some("Values")),
        ("clusteredBarChart", "bar_column", &["Category", "Series", "Y", "Tooltips", "Rows"], Some("Y")),
        ("clusteredColumnChart", "bar_column", &["Category", "Series", "Y", "Tooltips", "Rows"], Some("Y")),
        ("barChart", "bar_column", &["Category", "Series", "Y", "Tooltips", "Rows"], Some("Y")),
        ("columnChart", "bar_column", &["Category", "Series", "Y", "Tooltips", "Rows"], Some("Y")),
        ("hundredPercentStackedBarChart", "bar_column", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("hundredPercentStackedColumnChart", "bar_column", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("lineChart", "line_area", &["Category", "Series", "Y", "Y2", "Tooltips", "Rows"], Some("Y")),
        ("areaChart", "line_area", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("stackedAreaChart", "line_area", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("hundredPercentStackedAreaChart", "line_area", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("lineClusteredColumnComboChart", "combo", &["Category", "Series", "Y", "Y2", "Tooltips"], Some("Y")),
        ("lineStackedColumnComboChart", "combo", &["Category", "Series", "Y", "Y2", "Tooltips"], Some("Y")),
        ("ribbonChart", "combo", &["Category", "Series", "Y", "Tooltips"], Some("Y")),
        ("waterfallChart", "combo", &["Category", "Breakdown", "Y", "Tooltips"], Some("Y")),
        ("funnel", "part_to_whole", &["Category", "Y", "Tooltips"], Some("Y")),
        ("pieChart", "part_to_whole", &["Category", "Y", "Details", "Tooltips"], Some("Y")),
        ("donutChart", "part_to_whole", &["Category", "Y", "Details", "Tooltips"], Some("Y")),
        ("treemap", "part_to_whole", &["Group", "Details", "Values", "Tooltips"], Some("Values")),
        ("scatterChart", "distribution", &["Details", "Series", "X", "Y", "Size", "Play", "Tooltips"], Some("Y")),
        ("map", "geo", &["Category", "Series", "Size", "Y", "X", "Tooltips"], Some("Size")),
        ("filledMap", "geo", &["Category", "Series", "Tooltips"], Some("Category")),
        ("azureMap", "geo", &["Category", "Series", "Size", "Y", "X", "Tooltips"], Some("Size")),
        ("shapeMap", "geo", &["Category", "Series", "Color", "Tooltips"], Some("Category")),
        ("slicer", "slicer", &["Values"], Some("Values")),
        ("advancedSlicerVisual", "slicer", &["Values"], Some("Values")),
        ("listSlicer", "slicer", &["Values"], Some("Values")),
        ("textSlicer", "slicer", &["Values"], Some("Values")),
        ("decompositionTreeVisual", "ai", &["Analyze", "ExplainBy", "Tooltips"], Some("Analyze")),
        ("keyDriversVisual", "ai", &["Analyze", "ExplainBy", "ExpandBy"], Some("Analyze")),
        ("aiNarratives", "ai", &["Values"], Some("Values")),
        ("qnaVisual", "ai", &[], None),
        ("textbox", "element", &[], None),
        ("shape", "element", &[], None),
        ("basicShape", "element", &[], None),
        ("image", "element", &[], None),
        ("actionButton", "navigation", &[], None),
        ("pageNavigator", "navigation", &[], None),
        ("bookmarkNavigator", "navigation", &[], None),
        ("powerAutomateButton", "navigation", &["Values"], Some("Values")),
        ("powerApps", "integration", &["Values"], Some("Values")),
        ("pythonVisual", "script", &["Values"], Some("Values")),
        ("scriptVisual", "script", &["Values"], Some("Values")),
        ("visualGroup", "container", &[], None),
    ];
    entries
        .iter()
        .map(|(vt, cat, roles, def_role)| VisualTypeSpec {
            visual_type: vt,
            category: cat,
            roles,
            default_value_role: *def_role,
            has_template: SUPPORTED_VISUAL_TEMPLATES.contains(vt),
        })
        .collect()
}

pub fn describe_visual_roles(visual_type: &str) -> Option<VisualTypeSpec> {
    visual_type_catalog()
        .into_iter()
        .find(|s| s.visual_type.eq_ignore_ascii_case(visual_type))
}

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
        let bucket = describe_visual_roles(spec.visual_type)
            .and_then(|s| s.default_value_role)
            .unwrap_or("Values");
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
