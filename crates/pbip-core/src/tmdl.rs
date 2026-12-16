use crate::fs_safe::{FileMeta, MAX_TEXT_FILE_BYTES, read_text_confined};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct TmdlSyntaxIssue {
    pub code: String,
    pub severity: String,
    pub file: String,
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlColumn {
    pub name: String,
    pub table: String,
    pub data_type: Option<String>,
    pub format_string: Option<String>,
    pub is_hidden: bool,
    pub sort_by_column: Option<String>,
    pub is_available_in_mdx: Option<bool>,
    pub source_column: Option<String>,
    pub expression: Option<String>,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlMeasure {
    pub name: String,
    pub table: String,
    pub expression: String,
    pub format_string: Option<String>,
    pub display_folder: Option<String>,
    pub is_hidden: bool,
    pub description: Option<String>,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlHierarchy {
    pub name: String,
    pub table: String,
    pub levels: Vec<String>,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlPartition {
    pub name: String,
    pub table: String,
    pub kind: String,
    pub mode: Option<String>,
    pub source: String,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlTable {
    pub name: String,
    pub is_hidden: bool,
    pub columns: Vec<TmdlColumn>,
    pub measures: Vec<TmdlMeasure>,
    pub hierarchies: Vec<TmdlHierarchy>,
    pub partitions: Vec<TmdlPartition>,
    pub file: PathBuf,
    pub rel_path: String,
    pub meta: FileMeta,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlRelationship {
    pub name: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub cross_filtering: Option<String>,
    pub is_active: bool,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlModel {
    pub model_dir: PathBuf,
    pub discourage_implicit_measures: bool,
    pub culture: Option<String>,
    pub tables: Vec<TmdlTable>,
    pub relationships: Vec<TmdlRelationship>,
    pub syntax_issues: Vec<TmdlSyntaxIssue>,
}

impl TmdlModel {
    /// Load a TMDL semantic model, confining all file reads strictly inside `semantic_model_dir`
    /// and rejecting symlinks or oversized files.
    pub fn load(semantic_model_dir: &Path) -> Result<Self> {
        let model_root = semantic_model_dir
            .canonicalize()
            .with_context(|| format!("SemanticModel dir not found: {}", semantic_model_dir.display()))?;
        let display_base = model_root.parent().unwrap_or(&model_root);
        let def_dir = model_root.join("definition");
        let mut syntax_issues = Vec::new();
        let mut discourage_implicit_measures = false;
        let mut culture = None;

        let model_tmdl = def_dir.join("model.tmdl");
        if model_tmdl.exists() {
            let (text, _) = read_text_confined(&model_root, &model_tmdl, MAX_TEXT_FILE_BYTES)?;
            for line in text.lines() {
                let t = line.trim();
                if t == "discourageImplicitMeasures" || t == "discourageImplicitMeasures: true" {
                    discourage_implicit_measures = true;
                } else if let Some(rest) = t.strip_prefix("culture:") {
                    culture = Some(rest.trim().to_string());
                }
            }
        }

        let mut relationships = Vec::new();
        let rel_path = def_dir.join("relationships.tmdl");
        if rel_path.exists() {
            let (text, _) = read_text_confined(&model_root, &rel_path, MAX_TEXT_FILE_BYTES)?;
            let rel_str = rel_path
                .strip_prefix(display_base)
                .unwrap_or(&rel_path)
                .to_string_lossy()
                .replace('\\', "/");
            parse_relationships(&text, &rel_str, &mut relationships);
        }

        let mut tables = Vec::new();
        let tables_dir = def_dir.join("tables");
        if tables_dir.is_dir() {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&tables_dir)
                .with_context(|| format!("Failed to read {}", tables_dir.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.symlink_metadata()
                        .map(|m| m.is_file() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                        && p.extension().and_then(|s| s.to_str()) == Some("tmdl")
                })
                .collect();
            files.sort();
            for tpath in files {
                let rel_str = tpath
                    .strip_prefix(display_base)
                    .unwrap_or(&tpath)
                    .to_string_lossy()
                    .replace('\\', "/");
                let (text, meta) = read_text_confined(&model_root, &tpath, MAX_TEXT_FILE_BYTES)?;
                let table = parse_table_tmdl(&text, &tpath, &rel_str, meta, &mut syntax_issues);
                tables.push(table);
            }
        }

        // Cross-model duplicate measure check (Power BI Desktop rejects duplicate measure names)
        let mut seen_measures: HashMap<String, (String, String, usize)> = HashMap::new();
        for tbl in &tables {
            for m in &tbl.measures {
                let key = m.name.to_ascii_lowercase();
                if let Some((prev_tbl, prev_file, prev_line)) = seen_measures.get(&key) {
                    syntax_issues.push(TmdlSyntaxIssue {
                        code: "TMDL_DUPLICATE_MEASURE".into(),
                        severity: "error".into(),
                        file: m.file.clone(),
                        line: m.line,
                        message: format!(
                            "Duplicate measure '{}' in table '{}' (already defined in '{}' at {}:{})",
                            m.name, tbl.name, prev_tbl, prev_file, prev_line
                        ),
                    });
                } else {
                    seen_measures.insert(key, (tbl.name.clone(), m.file.clone(), m.line));
                }
            }
            for p in &tbl.partitions {
                if p.kind == "entity" && p.source.contains("Table.RemoveColumns") {
                    syntax_issues.push(TmdlSyntaxIssue {
                        code: "TMDL_ENTITY_REMOVE_COLUMNS".into(),
                        severity: "error".into(),
                        file: p.file.clone(),
                        line: p.line,
                        message: format!(
                            "Entity partition '{}' on table '{}' contains Table.RemoveColumns, which breaks Power BI Desktop open",
                            p.name, tbl.name
                        ),
                    });
                }
            }
        }

        Ok(Self {
            model_dir: model_root,
            discourage_implicit_measures,
            culture,
            tables,
            relationships,
            syntax_issues,
        })
    }

    pub fn table_map(&self) -> BTreeMap<String, &TmdlTable> {
        self.tables.iter().map(|t| (t.name.clone(), t)).collect()
    }

    pub fn has_table(&self, entity: &str) -> bool {
        self.tables.iter().any(|t| t.name.eq_ignore_ascii_case(entity))
    }

    pub fn has_column(&self, entity: &str, col: &str) -> bool {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(entity))
            .is_some_and(|t| t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col)))
    }

    pub fn has_measure(&self, entity: &str, measure: &str) -> bool {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(entity))
            .is_some_and(|t| t.measures.iter().any(|m| m.name.eq_ignore_ascii_case(measure)))
    }

    pub fn has_hierarchy(&self, entity: &str, hierarchy: &str) -> bool {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(entity))
            .is_some_and(|t| t.hierarchies.iter().any(|h| h.name.eq_ignore_ascii_case(hierarchy)))
    }

    pub fn has_hierarchy_level(&self, entity: &str, level: &str) -> bool {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(entity))
            .is_some_and(|t| {
                t.hierarchies
                    .iter()
                    .any(|h| h.levels.iter().any(|l| l.eq_ignore_ascii_case(level)))
                    || t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(level))
            })
    }

    pub fn find_measure_anywhere(&self, measure: &str) -> Option<&TmdlMeasure> {
        self.tables
            .iter()
            .flat_map(|t| t.measures.iter())
            .find(|m| m.name.eq_ignore_ascii_case(measure))
    }
}

pub fn unquote_tmdl_name(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.to_string()
    }
}

fn detect_space_unit(text: &str) -> usize {
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('\t') {
            continue;
        }
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces > 0 {
            return if spaces <= 2 { 2 } else { 4 };
        }
    }
    4
}

fn indent_level(line: &str, space_unit: usize) -> usize {
    let mut tabs = 0usize;
    let mut spaces = 0usize;
    for ch in line.chars() {
        match ch {
            '\t' => tabs += 1,
            ' ' => spaces += 1,
            _ => break,
        }
    }
    tabs + (spaces / space_unit.max(1))
}

fn sanitize_preview(s: &str) -> String {
    let short: String = s.chars().take(40).collect();
    if s.chars().count() > 40 {
        format!("{short}...")
    } else {
        short
    }
}

fn is_known_member_property(trimmed: &str) -> bool {
    trimmed.starts_with("formatString:")
        || trimmed.starts_with("formatStringDefinition")
        || trimmed.starts_with("displayFolder:")
        || trimmed.starts_with("lineageTag:")
        || trimmed.starts_with("annotation ")
        || trimmed.starts_with("changedProperty")
        || trimmed.starts_with("dataType:")
        || trimmed.starts_with("sortByColumn:")
        || trimmed.starts_with("isAvailableInMdx:")
        || trimmed.starts_with("summarizeBy:")
        || trimmed.starts_with("sourceColumn:")
        || trimmed.starts_with("dataCategory:")
        || trimmed.starts_with("description:")
        || trimmed.starts_with("kpi")
        || matches!(
            trimmed,
            "isHidden"
                | "isHidden: true"
                | "isHidden: false"
                | "isKey"
                | "isNameInferred"
                | "isDataTypeInferred"
                | "isDefaultLabel"
                | "isDefaultImage"
        )
}

fn is_known_table_keyword(trimmed: &str) -> bool {
    trimmed.starts_with("annotation ")
        || trimmed.starts_with("lineageTag:")
        || trimmed.starts_with("changedProperty")
        || trimmed.starts_with("calculationGroup")
        || trimmed.starts_with("dataCategory:")
        || trimmed.starts_with("description:")
        || matches!(
            trimmed,
            "isHidden"
                | "isHidden: true"
                | "isHidden: false"
                | "isPrivate"
                | "isPrivate: true"
                | "isPrivate: false"
                | "showAsVariationsOnly"
                | "showAsVariationsOnly: true"
                | "showAsVariationsOnly: false"
                | "excludeFromModelRefresh"
                | "excludeFromModelRefresh: true"
                | "excludeFromModelRefresh: false"
        )
}

fn split_tmdl_decl(rest: &str) -> (String, Option<String>) {
    let s = rest.trim();
    if let Some(after_quote) = s.strip_prefix('\'') {
        let mut name = String::new();
        let mut chars = after_quote.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    name.push('\'');
                } else {
                    break;
                }
            } else {
                name.push(c);
            }
        }
        let remainder: String = chars.collect();
        let rem_t = remainder.trim();
        let rhs = rem_t.strip_prefix('=').map(|r| r.trim().to_string());
        (name, rhs)
    } else if let Some((left, right)) = s.split_once('=') {
        (left.trim().to_string(), Some(right.trim().to_string()))
    } else {
        (s.to_string(), None)
    }
}

fn parse_table_tmdl(
    text: &str,
    path: &Path,
    rel_path: &str,
    meta: FileMeta,
    issues: &mut Vec<TmdlSyntaxIssue>,
) -> TmdlTable {
    let space_unit = detect_space_unit(text);
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();

    let mut table_name = fallback_name;
    let mut table_hidden = false;
    let mut columns: Vec<TmdlColumn> = Vec::new();
    let mut measures: Vec<TmdlMeasure> = Vec::new();
    let mut hierarchies: Vec<TmdlHierarchy> = Vec::new();
    let mut partitions: Vec<TmdlPartition> = Vec::new();

    #[derive(PartialEq, Eq)]
    enum ActiveBlock {
        Table,
        Measure(usize),
        Column(usize),
        Hierarchy(usize),
        Partition(usize),
        Other,
    }

    #[derive(PartialEq, Eq)]
    enum FenceTarget {
        None,
        Active,
        Discard,
    }

    let mut active = ActiveBlock::Table;
    let mut fence = FenceTarget::None;
    let mut expecting_expr = false;
    let mut expr_min_indent: usize = 0;
    let mut pending_doc: Vec<String> = Vec::new();

    let lines: Vec<&str> = text.lines().collect();
    for (idx, raw_line) in lines.iter().enumerate() {
        let lineno = idx + 1;
        let trimmed = raw_line.trim();
        let ind = indent_level(raw_line, space_unit);

        if fence != FenceTarget::None {
            if trimmed == "```" {
                fence = FenceTarget::None;
                expecting_expr = false;
                continue;
            }
            if fence == FenceTarget::Active {
                match active {
                    ActiveBlock::Measure(mi) => {
                        if !measures[mi].expression.is_empty() {
                            measures[mi].expression.push('\n');
                        }
                        measures[mi].expression.push_str(raw_line);
                    }
                    ActiveBlock::Partition(pi) => {
                        if !partitions[pi].source.is_empty() {
                            partitions[pi].source.push('\n');
                        }
                        partitions[pi].source.push_str(raw_line);
                    }
                    ActiveBlock::Column(ci) => {
                        let e = columns[ci].expression.get_or_insert_with(String::new);
                        if !e.is_empty() {
                            e.push('\n');
                        }
                        e.push_str(raw_line);
                    }
                    _ => {}
                }
            }
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        if let Some(doc) = trimmed.strip_prefix("///") {
            pending_doc.push(doc.trim().to_string());
            continue;
        }

        // Dynamic multi-line expression collection: latch indent from first expression line
        if expecting_expr {
            let stop_for_prop = ind <= 2 && is_known_member_property(trimmed);
            if ind >= 2 && !stop_for_prop && (expr_min_indent == 0 || ind >= expr_min_indent) {
                if expr_min_indent == 0 {
                    expr_min_indent = ind;
                }
                match active {
                    ActiveBlock::Measure(mi) => {
                        if !measures[mi].expression.is_empty() {
                            measures[mi].expression.push('\n');
                        }
                        measures[mi].expression.push_str(trimmed);
                        continue;
                    }
                    ActiveBlock::Partition(pi) => {
                        if !partitions[pi].source.is_empty() {
                            partitions[pi].source.push('\n');
                        }
                        partitions[pi].source.push_str(raw_line);
                        continue;
                    }
                    ActiveBlock::Column(ci) => {
                        let e = columns[ci].expression.get_or_insert_with(String::new);
                        if !e.is_empty() {
                            e.push('\n');
                        }
                        e.push_str(trimmed);
                        continue;
                    }
                    _ => {}
                }
            } else {
                expecting_expr = false;
                expr_min_indent = 0;
            }
        }

        if ind == 0 {
            if let Some(rest) = trimmed.strip_prefix("table ") {
                let (name, _) = split_tmdl_decl(rest);
                table_name = name;
                active = ActiveBlock::Table;
                pending_doc.clear();
                continue;
            } else if !trimmed.starts_with("//") {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_ORPHAN_TOP_LEVEL".into(),
                    severity: "error".into(),
                    file: rel_path.to_string(),
                    line: lineno,
                    message: format!(
                        "Unexpected top-level line outside table block: {:?}",
                        sanitize_preview(trimmed)
                    ),
                });
                continue;
            }
        }

        if ind == 1 {
            if let Some(rest) = trimmed.strip_prefix("measure ") {
                let (name, rhs) = split_tmdl_decl(rest);
                let desc = if pending_doc.is_empty() {
                    None
                } else {
                    Some(pending_doc.join("\n"))
                };
                pending_doc.clear();
                let mut expr = String::new();
                if let Some(r) = rhs {
                    if r == "```" {
                        fence = FenceTarget::Active;
                    } else if r.is_empty() {
                        expecting_expr = true;
                        expr_min_indent = 0;
                    } else {
                        expr = r;
                    }
                }
                measures.push(TmdlMeasure {
                    name,
                    table: table_name.clone(),
                    expression: expr,
                    format_string: None,
                    display_folder: None,
                    is_hidden: false,
                    description: desc,
                    file: rel_path.to_string(),
                    line: lineno,
                });
                active = ActiveBlock::Measure(measures.len() - 1);
                continue;
            }

            if let Some(rest) = trimmed.strip_prefix("column ") {
                let (name, rhs) = split_tmdl_decl(rest);
                pending_doc.clear();
                let mut expr = None;
                if let Some(r) = rhs {
                    if r == "```" {
                        fence = FenceTarget::Active;
                        expr = Some(String::new());
                    } else if r.is_empty() {
                        expecting_expr = true;
                        expr_min_indent = 0;
                        expr = Some(String::new());
                    } else {
                        expr = Some(r);
                    }
                }
                columns.push(TmdlColumn {
                    name,
                    table: table_name.clone(),
                    data_type: None,
                    format_string: None,
                    is_hidden: false,
                    sort_by_column: None,
                    is_available_in_mdx: None,
                    source_column: None,
                    expression: expr,
                    file: rel_path.to_string(),
                    line: lineno,
                });
                active = ActiveBlock::Column(columns.len() - 1);
                continue;
            }

            if let Some(rest) = trimmed.strip_prefix("hierarchy ") {
                let (name, _) = split_tmdl_decl(rest);
                pending_doc.clear();
                hierarchies.push(TmdlHierarchy {
                    name,
                    table: table_name.clone(),
                    levels: Vec::new(),
                    file: rel_path.to_string(),
                    line: lineno,
                });
                active = ActiveBlock::Hierarchy(hierarchies.len() - 1);
                continue;
            }

            if let Some(rest) = trimmed.strip_prefix("partition ") {
                let (name, rhs) = split_tmdl_decl(rest);
                pending_doc.clear();
                let kind = rhs.unwrap_or_else(|| "m".to_string());
                partitions.push(TmdlPartition {
                    name,
                    table: table_name.clone(),
                    kind,
                    mode: None,
                    source: String::new(),
                    file: rel_path.to_string(),
                    line: lineno,
                });
                active = ActiveBlock::Partition(partitions.len() - 1);
                continue;
            }

            if trimmed == "isHidden" || trimmed == "isHidden: true" {
                table_hidden = true;
                active = ActiveBlock::Table;
                continue;
            }

            if is_known_table_keyword(trimmed) {
                if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
                    fence = FenceTarget::Discard;
                }
                active = ActiveBlock::Other;
                continue;
            }

            if !trimmed.contains(':') && !trimmed.starts_with("//") {
                if matches!(active, ActiveBlock::Measure(_)) {
                    issues.push(TmdlSyntaxIssue {
                        code: "TMDL_ORPHAN_LINE".into(),
                        severity: "error".into(),
                        file: rel_path.to_string(),
                        line: lineno,
                        message: format!(
                            "Stray line at table indent after measure (missing indentation or broken DAX block): {:?}",
                            sanitize_preview(trimmed)
                        ),
                    });
                }
            }
            continue;
        }

        // Indent >= 2: track nested fenced blocks on any non-expression property (e.g. formatStringDefinition / annotation)
        if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
            if matches!(active, ActiveBlock::Partition(_)) && trimmed.starts_with("source =") {
                fence = FenceTarget::Active;
            } else {
                fence = FenceTarget::Discard;
            }
            continue;
        }

        match active {
            ActiveBlock::Measure(mi) => {
                if let Some(v) = trimmed.strip_prefix("formatString:") {
                    measures[mi].format_string = Some(v.trim().to_string());
                } else if let Some(v) = trimmed.strip_prefix("displayFolder:") {
                    measures[mi].display_folder = Some(v.trim().to_string());
                } else if trimmed == "isHidden" || trimmed == "isHidden: true" {
                    measures[mi].is_hidden = true;
                }
            }
            ActiveBlock::Column(ci) => {
                if let Some(v) = trimmed.strip_prefix("dataType:") {
                    columns[ci].data_type = Some(v.trim().to_string());
                } else if let Some(v) = trimmed.strip_prefix("formatString:") {
                    columns[ci].format_string = Some(v.trim().to_string());
                } else if trimmed == "isHidden" || trimmed == "isHidden: true" {
                    columns[ci].is_hidden = true;
                } else if let Some(v) = trimmed.strip_prefix("sortByColumn:") {
                    columns[ci].sort_by_column = Some(unquote_tmdl_name(v));
                } else if let Some(v) = trimmed.strip_prefix("isAvailableInMdx:") {
                    columns[ci].is_available_in_mdx = Some(v.trim() == "true");
                } else if let Some(v) = trimmed.strip_prefix("sourceColumn:") {
                    columns[ci].source_column = Some(unquote_tmdl_name(v));
                }
            }
            ActiveBlock::Hierarchy(hi) => {
                if let Some(rest) = trimmed.strip_prefix("level ") {
                    let (lname, _) = split_tmdl_decl(rest);
                    hierarchies[hi].levels.push(lname);
                }
            }
            ActiveBlock::Partition(pi) => {
                if let Some(v) = trimmed.strip_prefix("mode:") {
                    partitions[pi].mode = Some(v.trim().to_string());
                } else if let Some(rhs) = trimmed.strip_prefix("source =") {
                    let r = rhs.trim();
                    if r == "```" {
                        fence = FenceTarget::Active;
                    } else if r.is_empty() {
                        expecting_expr = true;
                        expr_min_indent = ind + 1;
                    } else {
                        partitions[pi].source = r.to_string();
                    }
                } else if trimmed == "source" {
                    expecting_expr = true;
                    expr_min_indent = ind + 1;
                }
            }
            _ => {}
        }
    }

    if fence != FenceTarget::None {
        issues.push(TmdlSyntaxIssue {
            code: "TMDL_UNCLOSED_FENCE".into(),
            severity: "error".into(),
            file: rel_path.to_string(),
            line: lines.len(),
            message: "Unclosed triple-backtick (```) expression block in TMDL".into(),
        });
    }

    TmdlTable {
        name: table_name,
        is_hidden: table_hidden,
        columns,
        measures,
        hierarchies,
        partitions,
        file: path.to_path_buf(),
        rel_path: rel_path.to_string(),
        meta,
    }
}

fn parse_relationships(text: &str, rel_path: &str, out: &mut Vec<TmdlRelationship>) {
    let mut cur: Option<TmdlRelationship> = None;
    for (idx, raw) in text.lines().enumerate() {
        let lineno = idx + 1;
        let t = raw.trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        if let Some(rest) = t.strip_prefix("relationship ") {
            if let Some(r) = cur.take() {
                out.push(r);
            }
            cur = Some(TmdlRelationship {
                name: rest.trim().to_string(),
                from_table: String::new(),
                from_column: String::new(),
                to_table: String::new(),
                to_column: String::new(),
                cross_filtering: None,
                is_active: true,
                file: rel_path.to_string(),
                line: lineno,
            });
            continue;
        }
        if let Some(r) = cur.as_mut() {
            if let Some(v) = t.strip_prefix("fromColumn:") {
                if let Some((tb, col)) = split_table_dot_col(v.trim()) {
                    r.from_table = tb;
                    r.from_column = col;
                }
            } else if let Some(v) = t.strip_prefix("toColumn:") {
                if let Some((tb, col)) = split_table_dot_col(v.trim()) {
                    r.to_table = tb;
                    r.to_column = col;
                }
            } else if let Some(v) = t.strip_prefix("crossFilteringBehavior:") {
                r.cross_filtering = Some(v.trim().to_string());
            } else if t == "isActive: false" {
                r.is_active = false;
            }
        }
    }
    if let Some(r) = cur {
        out.push(r);
    }
}

pub fn quote_tmdl_ident(name: &str) -> String {
    let needs_quote = name.is_empty()
        || name.chars().next().is_some_and(|c| c.is_ascii_digit())
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "table" | "column" | "measure" | "partition" | "hierarchy" | "level" | "relationship" | "model" | "annotation"
        );
    if needs_quote {
        format!("'{}'", name.replace('\'', "''"))
    } else {
        name.to_string()
    }
}

pub fn split_table_dot_col(s: &str) -> Option<(String, String)> {
    let s = s.trim();
    if let Some(after) = s.strip_prefix('\'') {
        let mut tbl = String::new();
        let mut chars = after.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    tbl.push('\'');
                } else {
                    break;
                }
            } else {
                tbl.push(c);
            }
        }
        let rem: String = chars.collect();
        let col = rem.trim().strip_prefix('.')?.trim();
        return Some((tbl, unquote_tmdl_name(col)));
    }
    let (tb, col) = s.split_once('.')?;
    Some((unquote_tmdl_name(tb), unquote_tmdl_name(col)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tabs_and_two_space_indented_tmdl_cleanly() {
        let tmdl = "table Sales\n  column 'Order Date'\n    dataType: dateTime\n    isHidden\n  measure 'Net Revenue' =\n    \"Ratio: \" & SUM(Sales[Amount])\n    formatString: $#,0\n  showAsVariationsOnly\n";
        let mut issues = Vec::new();
        let tbl = parse_table_tmdl(
            tmdl,
            Path::new("Sales.tmdl"),
            "tables/Sales.tmdl",
            FileMeta::default(),
            &mut issues,
        );
        assert_eq!(tbl.name, "Sales");
        assert_eq!(tbl.columns.len(), 1);
        assert_eq!(tbl.measures.len(), 1);
        assert!(tbl.measures[0].expression.contains("\"Ratio: \""));
        assert!(issues.is_empty(), "issues: {:?}", issues);
    }
}
