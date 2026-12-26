use crate::fs_safe::{FileMeta, MAX_TEXT_FILE_BYTES, read_text_confined};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_cardinality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_cardinality: Option<String>,
    pub cross_filtering: Option<String>,
    pub is_active: bool,
    pub file: String,
    pub line: usize,
}

impl TmdlRelationship {
    /// Returns `(to_filters_from, from_filters_to)` for active relationships,
    /// matching Power BI / Tabular filter-propagation semantics (including 1:1 and M:M defaults).
    pub fn filter_directions(&self) -> (bool, bool) {
        if !self.is_active {
            return (false, false);
        }
        let from_one = self
            .from_cardinality
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("one"));
        let to_many = self
            .to_cardinality
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("many"));
        let to_one = !to_many;
        let from_many = !from_one;
        if let Some(cf) = self.cross_filtering.as_deref() {
            if cf.eq_ignore_ascii_case("bothDirections") {
                return (true, true);
            }
            if cf.eq_ignore_ascii_case("oneDirection") {
                return if from_one && to_many {
                    (false, true)
                } else {
                    (true, false)
                };
            }
        }
        if (from_one && to_one) || (from_many && to_many) {
            (true, true)
        } else if from_one && to_many {
            (false, true)
        } else {
            (true, false)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlTablePermission {
    pub table: String,
    pub filter_expression: String,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlRole {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_permission: Option<String>,
    pub table_permissions: Vec<TmdlTablePermission>,
    pub file: PathBuf,
    pub rel_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TmdlModel {
    pub model_dir: PathBuf,
    pub discourage_implicit_measures: bool,
    pub culture: Option<String>,
    pub tables: Vec<TmdlTable>,
    pub relationships: Vec<TmdlRelationship>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<TmdlRole>,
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

        let mut has_value_filter_behavior = false;
        let mut ref_tables: Vec<(String, usize)> = Vec::new();
        let model_tmdl = def_dir.join("model.tmdl");
        let model_tmdl_rel = model_tmdl
            .strip_prefix(display_base)
            .unwrap_or(&model_tmdl)
            .to_string_lossy()
            .replace('\\', "/");
        if model_tmdl.exists() {
            let (text, _) = read_text_confined(&model_root, &model_tmdl, MAX_TEXT_FILE_BYTES)?;
            for (idx, line) in text.lines().enumerate() {
                let t = line.trim();
                if t == "discourageImplicitMeasures" || t == "discourageImplicitMeasures: true" {
                    discourage_implicit_measures = true;
                } else if let Some(rest) = t.strip_prefix("culture:") {
                    culture = Some(rest.trim().to_string());
                } else if t.starts_with("valueFilterBehavior:") {
                    has_value_filter_behavior = true;
                } else if let Some(rest) = line.strip_prefix("ref table ") {
                    let name = unquote_tmdl_name(rest.trim());
                    if !name.is_empty() {
                        ref_tables.push((name, idx + 1));
                    }
                }
            }
        }

        // Check TMDL vs legacy model.bim coexistence
        if model_tmdl.exists() && model_root.join("model.bim").exists() {
            syntax_issues.push(TmdlSyntaxIssue {
                code: "TMDL_BOTH_TMDL_AND_BIM".into(),
                severity: "error".into(),
                file: model_tmdl_rel.clone(),
                line: 1,
                message: "Both definition/model.tmdl (TMDL) and model.bim (TMSL) exist — Power BI Desktop treats them as mutually exclusive".into(),
            });
        }

        // Check culture != en-US (Desktop creates empty AS DB as en-US)
        if let Some(ref c) = culture {
            if c != "en-US" {
                syntax_issues.push(TmdlSyntaxIssue {
                    code: "TMDL_CULTURE_NON_EN_US".into(),
                    severity: "warning".into(),
                    file: model_tmdl_rel.clone(),
                    line: 1,
                    message: format!(
                        "Model culture is '{}' (Power BI Desktop creates empty models as 'en-US' and rejects culture changes after tables exist; keep sourceQueryCulture for regional formatting)",
                        c
                    ),
                });
            }
        }

        // Check database.tmdl compatibilityLevel >= 1606 (required for ValueFilterBehavior)
        let db_tmdl = def_dir.join("database.tmdl");
        if db_tmdl.exists() {
            let (text, _) = read_text_confined(&model_root, &db_tmdl, MAX_TEXT_FILE_BYTES)?;
            let db_rel = db_tmdl
                .strip_prefix(display_base)
                .unwrap_or(&db_tmdl)
                .to_string_lossy()
                .replace('\\', "/");
            for (idx, line) in text.lines().enumerate() {
                if let Some(rest) = line.trim().strip_prefix("compatibilityLevel:") {
                    if let Ok(level) = rest.trim().parse::<u32>() {
                        if level < 1606 {
                            syntax_issues.push(TmdlSyntaxIssue {
                                code: "TMDL_COMPAT_TOO_LOW".into(),
                                severity: if has_value_filter_behavior {
                                    "error".into()
                                } else {
                                    "warning".into()
                                },
                                file: db_rel.clone(),
                                line: idx + 1,
                                message: format!(
                                    "database.tmdl compatibilityLevel is {} (< 1606 required by Power BI Desktop for ValueFilterBehavior)",
                                    level
                                ),
                            });
                        }
                    }
                    break;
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
            for (idx, line) in text.lines().enumerate() {
                let t = line.trim();
                let (key, val) = if let Some(v) = t.strip_prefix("fromColumn:") {
                    ("fromColumn", v.trim())
                } else if let Some(v) = t.strip_prefix("toColumn:") {
                    ("toColumn", v.trim())
                } else {
                    continue;
                };
                if !val.contains('\'') {
                    if let Some((tbl_part, col_part)) = val.split_once('.') {
                        if col_part.contains(' ') {
                            syntax_issues.push(TmdlSyntaxIssue {
                                code: "TMDL_REL_COLUMN_UNQUOTED".into(),
                                severity: "error".into(),
                                file: rel_str.clone(),
                                line: idx + 1,
                                message: format!(
                                    "{key} '{val}' has a space without single quotes (Desktop: TMDL Format Error / InvalidName). Use {tbl_part}.'{col_part}'"
                                ),
                            });
                        }
                    }
                }
            }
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
                check_tmdl_precommit_hygiene(&text, &rel_str, &table, &mut syntax_issues);
                tables.push(table);
            }
        }

        // Cross-model ref table <-> tables/*.tmdl parity check
        if !ref_tables.is_empty() && tables_dir.is_dir() {
            let table_names_low: HashSet<String> = tables
                .iter()
                .flat_map(|t| {
                    let stem = t
                        .file
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    [t.name.to_ascii_lowercase(), stem]
                })
                .collect();
            let ref_names_low: HashSet<String> =
                ref_tables.iter().map(|(n, _)| n.to_ascii_lowercase()).collect();
            for (rname, rline) in &ref_tables {
                if !table_names_low.contains(&rname.to_ascii_lowercase()) {
                    syntax_issues.push(TmdlSyntaxIssue {
                        code: "TMDL_REF_TABLE_MISSING_FILE".into(),
                        severity: "error".into(),
                        file: model_tmdl_rel.clone(),
                        line: *rline,
                        message: format!(
                            "model.tmdl declares 'ref table {}' but no matching tables/*.tmdl exists",
                            rname
                        ),
                    });
                }
            }
            for tbl in &tables {
                let stem_low = tbl
                    .file
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if !ref_names_low.contains(&tbl.name.to_ascii_lowercase())
                    && !ref_names_low.contains(&stem_low)
                {
                    syntax_issues.push(TmdlSyntaxIssue {
                        code: "TMDL_TABLE_FILE_NOT_REFERENCED".into(),
                        severity: "error".into(),
                        file: tbl.rel_path.clone(),
                        line: 1,
                        message: format!(
                            "Table '{}' exists in {} but model.tmdl has no 'ref table' entry for it",
                            tbl.name, tbl.rel_path
                        ),
                    });
                }
            }
        }

        // M shared expression vs table name collision check (Desktop: 'duplicate member <name>')
        let expr_path = def_dir.join("expressions.tmdl");
        if expr_path.exists() {
            let (text, _) = read_text_confined(&model_root, &expr_path, MAX_TEXT_FILE_BYTES)?;
            let expr_rel = expr_path
                .strip_prefix(display_base)
                .unwrap_or(&expr_path)
                .to_string_lossy()
                .replace('\\', "/");
            let table_names: HashMap<String, String> = tables
                .iter()
                .map(|t| (t.name.to_ascii_lowercase(), t.name.clone()))
                .collect();
            for (idx, line) in text.lines().enumerate() {
                if let Some(rest) = line.strip_prefix("expression ") {
                    let raw_name = rest.split('=').next().unwrap_or("").trim();
                    let ename = unquote_tmdl_name(raw_name);
                    if let Some(tname) = table_names.get(&ename.to_ascii_lowercase()) {
                        syntax_issues.push(TmdlSyntaxIssue {
                            code: "TMDL_M_TABLE_COLLISION".into(),
                            severity: "error".into(),
                            file: expr_rel.clone(),
                            line: idx + 1,
                            message: format!(
                                "M expression '{}' collides with table '{}' (Desktop fatal: 'duplicate member {}')",
                                ename, tname, ename
                            ),
                        });
                    }
                }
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

        let mut roles = Vec::new();
        let roles_dir = def_dir.join("roles");
        if roles_dir.is_dir() {
            let mut rfiles: Vec<PathBuf> = std::fs::read_dir(&roles_dir)
                .with_context(|| format!("Failed to read {}", roles_dir.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.symlink_metadata()
                        .map(|m| m.is_file() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                        && p.extension().and_then(|s| s.to_str()) == Some("tmdl")
                })
                .collect();
            rfiles.sort();
            for rpath in rfiles {
                let rel_str = rpath
                    .strip_prefix(display_base)
                    .unwrap_or(&rpath)
                    .to_string_lossy()
                    .replace('\\', "/");
                let (text, _) = read_text_confined(&model_root, &rpath, MAX_TEXT_FILE_BYTES)?;
                roles.push(parse_role_tmdl(&text, &rpath, &rel_str));
            }
        }

        Ok(Self {
            model_dir: model_root,
            discourage_implicit_measures,
            culture,
            tables,
            relationships,
            roles,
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
                from_cardinality: None,
                to_cardinality: None,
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
            } else if let Some(v) = t.strip_prefix("fromCardinality:") {
                r.from_cardinality = Some(v.trim().to_string());
            } else if let Some(v) = t.strip_prefix("toCardinality:") {
                r.to_cardinality = Some(v.trim().to_string());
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

fn parse_role_tmdl(text: &str, path: &Path, rel_path: &str) -> TmdlRole {
    let space_unit = detect_space_unit(text);
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();

    let mut role_name = fallback_name;
    let mut model_permission = None;
    let mut table_permissions: Vec<TmdlTablePermission> = Vec::new();

    #[derive(PartialEq, Eq)]
    enum FenceTarget {
        None,
        Active,
        Discard,
    }

    let mut cur_perm: Option<usize> = None;
    let mut fence = FenceTarget::None;
    let mut expecting_expr = false;
    let mut expr_min_indent: usize = 0;

    for (idx, raw_line) in text.lines().enumerate() {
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
                if let Some(pi) = cur_perm {
                    if !table_permissions[pi].filter_expression.is_empty() {
                        table_permissions[pi].filter_expression.push('\n');
                    }
                    table_permissions[pi].filter_expression.push_str(raw_line);
                }
            }
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with("///") {
            continue;
        }

        if expecting_expr {
            let stop_for_prop = ind <= 2
                && (trimmed.starts_with("metadataPermission:")
                    || trimmed.starts_with("annotation ")
                    || trimmed.starts_with("changedProperty")
                    || trimmed.starts_with("filterExpression"));
            if ind >= 2 && !stop_for_prop && (expr_min_indent == 0 || ind >= expr_min_indent) {
                if expr_min_indent == 0 {
                    expr_min_indent = ind;
                }
                if let Some(pi) = cur_perm {
                    if !table_permissions[pi].filter_expression.is_empty() {
                        table_permissions[pi].filter_expression.push('\n');
                    }
                    table_permissions[pi].filter_expression.push_str(trimmed);
                    continue;
                }
            } else {
                expecting_expr = false;
                expr_min_indent = 0;
            }
        }

        if ind == 0 {
            if let Some(rest) = trimmed.strip_prefix("role ") {
                let (name, _) = split_tmdl_decl(rest);
                if !name.is_empty() {
                    role_name = name;
                }
                cur_perm = None;
            }
            continue;
        }

        if ind == 1 {
            cur_perm = None;
            if let Some(v) = trimmed.strip_prefix("modelPermission:") {
                model_permission = Some(v.trim().to_string());
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("tablePermission ") {
                let (tname, rhs) = split_tmdl_decl(rest);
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
                table_permissions.push(TmdlTablePermission {
                    table: tname,
                    filter_expression: expr,
                    file: rel_path.to_string(),
                    line: lineno,
                });
                cur_perm = Some(table_permissions.len() - 1);
                continue;
            }
            if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
                fence = FenceTarget::Discard;
            }
            continue;
        }

        // Indent >= 2 inside tablePermission block (e.g. `filterExpression = ...`)
        if let Some(pi) = cur_perm {
            if let Some(rest) = trimmed.strip_prefix("filterExpression") {
                let rem = rest.trim_start();
                if let Some(after_eq) = rem.strip_prefix('=') {
                    let r = after_eq.trim();
                    if r == "```" {
                        fence = FenceTarget::Active;
                    } else if r.is_empty() {
                        expecting_expr = true;
                        expr_min_indent = 0;
                    } else {
                        table_permissions[pi].filter_expression = r.to_string();
                    }
                    continue;
                }
            }
        }
        if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
            fence = FenceTarget::Discard;
        }
    }

    TmdlRole {
        name: role_name,
        model_permission,
        table_permissions,
        file: path.to_path_buf(),
        rel_path: rel_path.to_string(),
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

/// Pre-commit Desktop-frown hygiene rules for TMDL table files:
/// - `TMDL_DOC_COMMENT_INDENT`: `///` doc comments at >=2 tabs orphan the next object on load
/// - `TMDL_ORPHAN_PROPERTY`: property lines directly after a blank line inside a property list
/// - `TMDL_SORT_BY_MISSING`: `sortByColumn` referencing a column absent from this table
/// - `TMDL_SELECT_COLUMNS_MISSING`: `sourceColumn` missing from M `Table.SelectColumns` list
/// - `TMDL_STRAY_LINE_COMMENT`: free-standing `//` comments outside 4-tab M blocks
/// - `TMDL_DUPLICATE_OBJECT`: duplicate column/partition/hierarchy declarations in the same table
fn check_tmdl_precommit_hygiene(
    text: &str,
    rel_file: &str,
    table: &TmdlTable,
    issues: &mut Vec<TmdlSyntaxIssue>,
) {
    let lines: Vec<&str> = text.lines().collect();

    // 1. Duplicate column/partition/hierarchy names inside the same table
    let mut seen_cols: HashMap<String, usize> = HashMap::new();
    for c in &table.columns {
        let key = c.name.to_ascii_lowercase();
        if let Some(prev) = seen_cols.insert(key, c.line) {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_DUPLICATE_OBJECT".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: c.line,
                message: format!(
                    "Duplicate column '{}' in table '{}' (first declared at line {})",
                    c.name, table.name, prev
                ),
            });
        }
    }
    let mut seen_parts: HashMap<String, usize> = HashMap::new();
    for p in &table.partitions {
        let key = p.name.to_ascii_lowercase();
        if let Some(prev) = seen_parts.insert(key, p.line) {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_DUPLICATE_OBJECT".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: p.line,
                message: format!(
                    "Duplicate partition '{}' in table '{}' (first declared at line {})",
                    p.name, table.name, prev
                ),
            });
        }
    }
    let mut seen_hiers: HashMap<String, usize> = HashMap::new();
    for h in &table.hierarchies {
        let key = h.name.to_ascii_lowercase();
        if let Some(prev) = seen_hiers.insert(key, h.line) {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_DUPLICATE_OBJECT".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: h.line,
                message: format!(
                    "Duplicate hierarchy '{}' in table '{}' (first declared at line {})",
                    h.name, table.name, prev
                ),
            });
        }
    }

    // 1b. Measure vs column collision on the same table (TOM is case-insensitive)
    for m in &table.measures {
        let key = m.name.to_ascii_lowercase();
        if let Some(col) = table.columns.iter().find(|c| c.name.to_ascii_lowercase() == key) {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_MEASURE_COLUMN_COLLISION".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: m.line,
                message: format!(
                    "Measure '{}' collides with column '{}' in table '{}' (TOM is case-insensitive; Desktop: PFE_XL_MEASURE_COLUMN_ALREADY_EXIST)",
                    m.name, col.name, table.name
                ),
            });
        }
    }

    // 1c. Every data table (with columns, and not a calculationGroup) must have at least one Full DataView partition
    let has_calc_group = lines.iter().any(|l| l.trim() == "calculationGroup");
    let has_full_partition = table.partitions.iter().any(|p| {
        matches!(
            p.kind.as_str(),
            "m" | "calculated" | "entity" | "policyRange" | "calculationGroup"
        )
    });
    if !has_full_partition && !has_calc_group && !table.columns.is_empty() {
        issues.push(TmdlSyntaxIssue {
            code: "TMDL_TABLE_NO_PARTITION".into(),
            severity: "error".into(),
            file: rel_file.into(),
            line: 1,
            message: format!(
                "Table '{}' has columns but no Full DataView partition (m/calculated/entity/policyRange/calculationGroup) — Power BI Desktop will refuse to load the model",
                table.name
            ),
        });
    }

    // 1d. Calculated table plain columns must declare sourceColumn
    let is_calc_table = table.partitions.iter().any(|p| p.kind == "calculated");
    if is_calc_table {
        for c in &table.columns {
            if c.expression.is_none() && c.source_column.is_none() {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_CALCTABLE_NO_SOURCECOLUMN".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: c.line,
                    message: format!(
                        "Column '{}' in calculated table '{}' is missing sourceColumn (Desktop: PFE_TM_METADATA_CALCTABLE_COLUMN_MISSING_SOURCECOLUMN)",
                        c.name, table.name
                    ),
                });
            }
        }
    }

    // 2. Line-by-line Desktop-frown indentation, structure & residue checks
    let mut prev_blank = false;
    let mut prev_prop: Option<&str> = None;
    let mut in_m_partition = false;
    let mut in_fenced_expr = false;
    let mut in_fsd = false;
    let mut cur_measure: Option<(String, usize, bool, bool)> = None; // (name, line, has_fs, has_fsd)
    let mut cur_obj_owner: Option<String> = None;
    let mut cur_obj_props: HashMap<String, usize> = HashMap::new();

    let flush_measure_xor = |cur: &mut Option<(String, usize, bool, bool)>,
                             issues: &mut Vec<TmdlSyntaxIssue>| {
        if let Some((mname, mline, has_fs, has_fsd)) = cur.take() {
            if has_fs && has_fsd {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_FORMATSTRING_XOR_FSD".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: mline,
                    message: format!(
                        "Measure '{}' declares both formatString and formatStringDefinition (Desktop: PFE_TM_MEASURE_FORMAT_STRING_DEFINITION_CONFLICT)",
                        mname
                    ),
                });
            }
        }
    };

    let declared_cols: HashSet<String> = table
        .columns
        .iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();

    for (idx, line) in lines.iter().enumerate() {
        let lineno = idx + 1;
        let trimmed = line.trim();

        if in_fenced_expr {
            if trimmed == "```" {
                in_fenced_expr = false;
                prev_blank = false;
                prev_prop = None;
            }
            continue;
        }

        // Track 1-tab object headers BEFORE checking fenced expressions so `measure X = ````
        // properly resets cur_obj_owner/cur_obj_props instead of inheriting the previous object.
        let tab_depth = line.bytes().take_while(|b| *b == b'\t').count();
        if !trimmed.is_empty()
            && tab_depth <= 1
            && !trimmed.starts_with("///")
            && !trimmed.starts_with("//")
            && !trimmed.starts_with("```")
        {
            flush_measure_xor(&mut cur_measure, issues);
            if tab_depth == 1 {
                if let Some(rest) = line.strip_prefix("\tmeasure ") {
                    let mname = unquote_tmdl_name(rest.split('=').next().unwrap_or("").trim());
                    cur_measure = Some((mname, lineno, false, false));
                }
                if line.starts_with("\tmeasure ")
                    || line.starts_with("\tcolumn ")
                    || line.starts_with("\tpartition ")
                    || line.starts_with("\thierarchy ")
                    || line.starts_with("\tcalculationItem ")
                {
                    cur_obj_owner = Some(trimmed.to_string());
                    cur_obj_props.clear();
                } else if !line.starts_with("\tdataType:")
                    && !line.starts_with("\tformatString:")
                    && !line.starts_with("\tdisplayFolder:")
                {
                    cur_obj_owner = None;
                    cur_obj_props.clear();
                }
            } else {
                cur_obj_owner = None;
                cur_obj_props.clear();
            }
        }

        if trimmed.starts_with("```") || trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
            in_fenced_expr = true;
            in_fsd = false;
            prev_blank = false;
            prev_prop = None;
            continue;
        }

        // Table-level (1-tab) Desktop-frown property indent traps
        if line.starts_with("\tdataType:") {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_DATATYPE_TABLE_INDENT".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: lineno,
                message: "dataType is indented at 1 tab (table scope); column/measure dataType must be 2 tabs (Desktop: UnknownKeyword)".into(),
            });
        }
        if line.starts_with("\tformatString:") || line.starts_with("\tdisplayFolder:") {
            let prop_name = trimmed.split(':').next().unwrap_or("");
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_MEASURE_PROP_TABLE_INDENT".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: lineno,
                message: format!(
                    "{prop_name} is indented at 1 tab (table scope); measure properties must be 2 tabs (Desktop: Invalid indentation)"
                ),
            });
        }
        // Nested calc-column `=` at 2-tab indent after properties
        if line.starts_with("\t\t=") && line[3..].trim().is_empty() {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_CALC_EQUALS_NESTED".into(),
                severity: "error".into(),
                file: rel_file.into(),
                line: lineno,
                message: "Nested 2-tab '=' after column properties (Desktop: Invalid indentation). Put 'column Name =' then 3-tab DAX then 2-tab properties".into(),
            });
        }

        // Track formatStringDefinition must be last property on a measure
        if in_fsd {
            if line.starts_with("\t\t\t") || trimmed.is_empty() {
                // still inside FSD DAX body
            } else if line.starts_with("\t\t") && !line.starts_with("\t\t\t") {
                let prop_name = trimmed.split([':', '=']).next().unwrap_or("").trim();
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_FSD_NOT_LAST".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: lineno,
                    message: format!(
                        "Property '{}' follows formatStringDefinition (Desktop: Invalid indentation; place formatStringDefinition last on the measure)",
                        prop_name
                    ),
                });
                in_fsd = false;
            } else {
                in_fsd = false;
            }
        }

        if line.starts_with("\tpartition ") {
            in_m_partition = trimmed.contains("= m");
            prev_blank = false;
            prev_prop = None;
            continue;
        }
        if line.starts_with('\t') && !line.starts_with("\t\t") && !trimmed.is_empty() {
            if !line.starts_with("\t///") && !line.starts_with("\tannotation") {
                in_m_partition = false;
            }
        }

        // /// doc comment indentation & orphan checks
        if trimmed.starts_with("///") {
            let tab_indent = tab_depth;
            let next_is_nested_item = tab_indent == 2
                && lines[idx + 1..]
                    .iter()
                    .find(|l| !l.trim().is_empty() && !l.trim().starts_with("///"))
                    .is_some_and(|l| {
                        l.starts_with("\t\tlevel ") || l.starts_with("\t\tcalculationItem ")
                    });
            if tab_indent >= 2 && !next_is_nested_item {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_DOC_COMMENT_INDENT".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: lineno,
                    message: format!(
                        "Doc comment '///' at {} tabs orphans the following object in Power BI Desktop (indent to 1 tab above object header)",
                        tab_indent
                    ),
                });
            }
            // Orphaned /// doc comment followed by blank line or EOF (check on last line of a /// run)
            let next_line = lines.get(idx + 1).map(|l| l.trim());
            if !next_line.is_some_and(|n| n.starts_with("///"))
                && next_line.is_none_or(|n| n.is_empty())
            {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_DOC_COMMENT_ORPHANED".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: lineno,
                    message: "Doc comment '///' is followed by a blank line or EOF instead of an object declaration (Desktop: Unexpected line type: Empty!)".into(),
                });
            }
            prev_blank = false;
            prev_prop = None;
            continue;
        }

        // Track formatString / formatStringDefinition on active measure
        if tab_depth == 2 {
            let is_fsd_start = trimmed
                .strip_prefix("formatStringDefinition")
                .is_some_and(|r| r.trim_start().starts_with('='));
            if is_fsd_start {
                in_fsd = true;
                if let Some((_, _, _, ref mut has_fsd)) = cur_measure {
                    *has_fsd = true;
                }
            } else if trimmed.starts_with("formatString:") {
                if let Some((_, _, ref mut has_fs, _)) = cur_measure {
                    *has_fs = true;
                }
            }

            // Duplicate scalar property key on the same 1-tab object (e.g. duplicate formatStringDefinition/expression)
            if let Some(ref owner) = cur_obj_owner {
                let prop_key = trimmed
                    .split_once(':')
                    .map(|(k, _)| k.trim())
                    .or_else(|| trimmed.split_once('=').map(|(k, _)| k.trim()))
                    .unwrap_or("");
                if matches!(
                    prop_key,
                    "formatStringDefinition"
                        | "formatString"
                        | "expression"
                        | "dataType"
                        | "lineageTag"
                        | "summarizeBy"
                        | "sourceColumn"
                        | "sortByColumn"
                        | "displayFolder"
                        | "source"
                        | "mode"
                        | "dataCategory"
                        | "isHidden"
                        | "isNameInferred"
                        | "isDataTypeInferred"
                        | "isAvailableInMdx"
                        | "encodingHint"
                        | "defaultLabel"
                        | "dataView"
                        | "queryGroup"
                ) {
                    if let Some(&first_line) = cur_obj_props.get(prop_key) {
                        issues.push(TmdlSyntaxIssue {
                            code: "TMDL_DUPLICATE_PROPERTY".into(),
                            severity: "error".into(),
                            file: rel_file.into(),
                            line: lineno,
                            message: format!(
                                "Object '{}' declares property '{}' twice (first at line {}) — Desktop refuses to merge duplicate TMDL properties",
                                owner, prop_key, first_line
                            ),
                        });
                    } else {
                        cur_obj_props.insert(prop_key.to_string(), lineno);
                    }
                }
            }
        }

        // Free-standing // line comment at table/object declaration indent (0 or 1 tab) outside M blocks
        if trimmed.starts_with("//")
            && !trimmed.starts_with("///")
            && !in_m_partition
            && !line.starts_with("\t\t")
        {
            issues.push(TmdlSyntaxIssue {
                code: "TMDL_STRAY_LINE_COMMENT".into(),
                severity: "warning".into(),
                file: rel_file.into(),
                line: lineno,
                message: "Free-standing '//' comment outside DAX/M expression block".into(),
            });
        }

        // Orphaned property line after a blank line inside a property list (edit residue)
        if trimmed.is_empty() {
            prev_blank = true;
            continue;
        }
        if line.starts_with("\t\t") && !line.starts_with("\t\t\t") && trimmed.contains(':') {
            let prop = trimmed.split(':').next().unwrap_or("").trim();
            if prev_blank
                && prev_prop.is_some()
                && matches!(
                    prop,
                    "dataType"
                        | "isHidden"
                        | "lineageTag"
                        | "summarizeBy"
                        | "sourceColumn"
                        | "formatString"
                        | "sortByColumn"
                )
            {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_ORPHAN_PROPERTY".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: lineno,
                    message: format!(
                        "Property '{}' appears after a blank line inside a property list (likely edit residue)",
                        prop
                    ),
                });
            }
            // sortByColumn target check (must match a declared model column name in this table)
            if prop == "sortByColumn" {
                let target = unquote_tmdl_name(trimmed.split_once(':').map(|x| x.1).unwrap_or(""));
                let low = target.to_ascii_lowercase();
                if !low.is_empty() && !declared_cols.contains(&low) {
                    issues.push(TmdlSyntaxIssue {
                        code: "TMDL_SORT_BY_MISSING".into(),
                        severity: "error".into(),
                        file: rel_file.into(),
                        line: lineno,
                        message: format!(
                            "sortByColumn target '{}' does not exist in table '{}'",
                            target, table.name
                        ),
                    });
                }
            }
            prev_prop = Some(prop);
            prev_blank = false;
        } else if !line.starts_with("\t\t") {
            prev_prop = None;
            prev_blank = false;
        }
    }
    flush_measure_xor(&mut cur_measure, issues);

    // 2b. Unbalanced curly braces `{`/`}` in DAX/M expression bodies (ignoring string literals & line comments)
    {
        let mut i = 0usize;
        while i < lines.len() {
            let line = lines[i];
            let trimmed = line.trim();
            let is_expr_start = trimmed.starts_with("source =")
                || ((trimmed.starts_with("measure ") || trimmed.starts_with("column "))
                    && trimmed.trim_end().ends_with('='));
            if !is_expr_start {
                i += 1;
                continue;
            }
            let start_line = i + 1;
            let base_indent = line.bytes().take_while(|b| *b == b'\t').count();
            let mut opens = 0usize;
            let mut closes = 0usize;
            let count_braces = |s: &str, opens: &mut usize, closes: &mut usize| {
                let mut in_str = false;
                let mut prev_slash = false;
                for ch in s.chars() {
                    if !in_str && prev_slash && ch == '/' {
                        break;
                    }
                    prev_slash = !in_str && ch == '/';
                    if ch == '"' {
                        in_str = !in_str;
                    } else if !in_str {
                        if ch == '{' {
                            *opens += 1;
                        } else if ch == '}' {
                            *closes += 1;
                        }
                    }
                }
            };
            count_braces(line, &mut opens, &mut closes);
            i += 1;
            while i < lines.len() {
                let nxt = lines[i];
                let nxt_indent = nxt.bytes().take_while(|b| *b == b'\t').count();
                if !nxt.trim().is_empty() && nxt_indent <= base_indent {
                    break;
                }
                count_braces(nxt, &mut opens, &mut closes);
                i += 1;
            }
            if opens != closes {
                issues.push(TmdlSyntaxIssue {
                    code: "TMDL_BRACE_UNBALANCED".into(),
                    severity: "error".into(),
                    file: rel_file.into(),
                    line: start_line,
                    message: format!(
                        "Expression starting at line {} has unbalanced braces ({} '{{' vs {} '}}') — Desktop will reject the DAX/M syntax",
                        start_line, opens, closes
                    ),
                });
            }
        }
    }

    // 3. M partition Table.SelectColumns parity check
    // Skip when the M query also synthesizes/renames/expands columns after SelectColumns.
    for p in &table.partitions {
        if p.kind != "m"
            || !p.source.contains("Table.SelectColumns")
            || p.source.contains("Table.AddColumn")
            || p.source.contains("Table.RenameColumns")
            || p.source.contains("Table.ExpandTableColumn")
        {
            continue;
        }
        let Some(start_idx) = p.source.find("Table.SelectColumns") else {
            continue;
        };
        let rest = &p.source[start_idx..];
        let Some(open_brace) = rest.find('{') else {
            continue;
        };
        let after_open = &rest[open_brace + 1..];
        let Some(close_brace) = after_open.find('}') else {
            continue;
        };
        let list_blob = &after_open[..close_brace];
        let mut selected: HashSet<String> = HashSet::new();
        let mut in_q = false;
        let mut cur = String::new();
        for ch in list_blob.chars() {
            if ch == '"' {
                if in_q {
                    if !cur.is_empty() {
                        selected.insert(cur.clone());
                        cur.clear();
                    }
                    in_q = false;
                } else {
                    in_q = true;
                }
            } else if in_q {
                cur.push(ch);
            }
        }
        if !selected.is_empty() {
            for c in &table.columns {
                if let Some(ref sc) = c.source_column {
                    if !selected.contains(sc) {
                        issues.push(TmdlSyntaxIssue {
                            code: "TMDL_SELECT_COLUMNS_MISSING".into(),
                            severity: "error".into(),
                            file: rel_file.into(),
                            line: c.line,
                            message: format!(
                                "Column '{}' sources '{}' which is missing from M Table.SelectColumns — Fabric refresh will fail",
                                c.name, sc
                            ),
                        });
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

    #[test]
    fn tmdl_precommit_hygiene_catches_desktop_frown_classes() {
        let bad = "table Demo\r\n\t\t/// bad 2-tab doc comment\r\n\tcolumn ColA\r\n\t\tdataType: string\r\n\r\n\t\tsourceColumn: missing_col\r\n\t\tsortByColumn: NoSuchCol\r\n\tcolumn ColA\r\n\t\tdataType: string\r\n\t// stray comment\r\n\tpartition Demo = m\r\n\t\tmode: import\r\n\t\tsource =\r\n\t\t\tlet\r\n\t\t\t\tS = Table.SelectColumns(Src, {\"other_col\"})\r\n\t\t\tin\r\n\t\t\t\tS\r\n";
        let mut issues = Vec::new();
        let tbl = parse_table_tmdl(
            bad,
            Path::new("Demo.tmdl"),
            "tables/Demo.tmdl",
            FileMeta::default(),
            &mut issues,
        );
        check_tmdl_precommit_hygiene(bad, "tables/Demo.tmdl", &tbl, &mut issues);
        let codes: Vec<&str> = issues.iter().map(|i| i.code.as_str()).collect();
        assert!(codes.contains(&"TMDL_DOC_COMMENT_INDENT"), "got {:?}", codes);
        assert!(codes.contains(&"TMDL_ORPHAN_PROPERTY"), "got {:?}", codes);
        assert!(codes.contains(&"TMDL_SORT_BY_MISSING"), "got {:?}", codes);
        assert!(codes.contains(&"TMDL_DUPLICATE_OBJECT"), "got {:?}", codes);
        assert!(codes.contains(&"TMDL_STRAY_LINE_COMMENT"), "got {:?}", codes);
        assert!(codes.contains(&"TMDL_SELECT_COLUMNS_MISSING"), "got {:?}", codes);
    }
}
