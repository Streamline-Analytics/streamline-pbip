use crate::fs_safe::display_clean_path;
use crate::lint::is_info_page_name;
use crate::pbir::{PbirReport, VisualPosition};
use crate::tmdl::TmdlModel;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct PageSummary {
    pub id: String,
    pub display_name: String,
    pub width: f64,
    pub height: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    pub visual_count: usize,
    pub is_info_page: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReportOverview {
    pub report_dir: String,
    pub semantic_model_dir: Option<String>,
    pub page_count: usize,
    pub visual_count: usize,
    pub bookmark_count: usize,
    pub theme_count: usize,
    pub has_info_page: bool,
    pub pages: Vec<PageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmdl: Option<TmdlOverview>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlOverview {
    pub tables: usize,
    pub columns: usize,
    pub measures: usize,
    pub relationships: usize,
    pub discourage_implicit_measures: bool,
    pub table_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisualSummary {
    pub id: String,
    pub visual_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub is_hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_group: Option<String>,
    pub position: VisualPosition,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageDetail {
    pub id: String,
    pub display_name: String,
    pub width: f64,
    pub height: f64,
    pub visibility: Option<String>,
    pub visuals: Vec<VisualSummary>,
}

pub fn build_overview(report: &PbirReport, model: Option<&TmdlModel>) -> ReportOverview {
    let pages: Vec<PageSummary> = report
        .pages
        .iter()
        .map(|p| PageSummary {
            id: p.id.clone(),
            display_name: p.display_name.clone(),
            width: p.width,
            height: p.height,
            visibility: p.visibility.clone(),
            visual_count: p.visuals.len(),
            is_info_page: is_info_page_name(&p.display_name),
        })
        .collect();
    let has_info_page = pages.iter().any(|p| p.is_info_page);
    let tmdl = model.map(|m| TmdlOverview {
        tables: m.tables.len(),
        columns: m.tables.iter().map(|t| t.columns.len()).sum(),
        measures: m.tables.iter().map(|t| t.measures.len()).sum(),
        relationships: m.relationships.len(),
        discourage_implicit_measures: m.discourage_implicit_measures,
        table_names: m.tables.iter().map(|t| t.name.clone()).collect(),
    });

    ReportOverview {
        report_dir: display_clean_path(&report.report_dir),
        semantic_model_dir: report.semantic_model_dir.as_deref().map(display_clean_path),
        page_count: pages.len(),
        visual_count: report.total_visuals(),
        bookmark_count: report.bookmarks.len(),
        theme_count: report.themes.len(),
        has_info_page,
        pages,
        tmdl,
    }
}

pub fn build_page_detail(report: &PbirReport, page_query: &str) -> Option<PageDetail> {
    let p = report.find_page(page_query)?;
    let mut visuals: Vec<VisualSummary> = p
        .visuals
        .iter()
        .map(|v| {
            let mut fields: Vec<String> = v
                .field_refs
                .iter()
                .map(|r| format!("{}[{}]", r.entity, r.property))
                .collect();
            fields.sort();
            fields.dedup();
            VisualSummary {
                id: v.id.clone(),
                visual_type: v.visual_type.clone(),
                title: v.title.clone(),
                is_hidden: v.is_hidden,
                parent_group: v.parent_group_name.clone(),
                position: v.position.clone(),
                fields,
            }
        })
        .collect();
    visuals.sort_by(|a, b| {
        a.position
            .y
            .total_cmp(&b.position.y)
            .then_with(|| a.position.x.total_cmp(&b.position.x))
    });
    Some(PageDetail {
        id: p.id.clone(),
        display_name: p.display_name.clone(),
        width: p.width,
        height: p.height,
        visibility: p.visibility.clone(),
        visuals,
    })
}
