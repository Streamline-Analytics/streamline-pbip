use crate::fs_safe::{
    MAX_TEXT_FILE_BYTES, read_text_confined, write_json_atomic, write_text_atomic,
};
use crate::pbir::{FieldRefKind, PbirReport};
use crate::tmdl::{
    TmdlModel, TmdlTable, quote_tmdl_ident, split_table_dot_col, unquote_tmdl_name,
};
use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct DaxRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct DaxLexState {
    in_block_comment: bool,
    in_string: bool,
}

/// Lexer-aware DAX reference extractor: skips `"..."` strings (`""` escapes),
/// `//` & `--` comments, and `/* ... */` block comments before extracting
/// `'Table'[Field]`, `Table[Field]`, and unqualified `[Measure]` references.
pub fn extract_dax_refs(dax: &str) -> Vec<DaxRef> {
    let bytes = dax.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        if i + 1 < len && ((b == b'/' && bytes[i + 1] == b'/') || (b == b'-' && bytes[i + 1] == b'-')) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            i += 1;
            let mut tbl = String::new();
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        tbl.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = dax[i..].chars().next().unwrap();
                tbl.push(ch);
                i += ch.len_utf8();
            }
            if i < len && bytes[i] == b'[' {
                if let Some((prop, next_i)) = parse_bracket_ident(dax, i) {
                    if !prop.is_empty() {
                        out.push(DaxRef {
                            table: Some(tbl),
                            name: prop,
                        });
                    }
                    i = next_i;
                }
            }
            continue;
        }
        if b == b'[' {
            let table_opt = scan_preceding_unquoted_table(dax, i);
            if let Some((prop, next_i)) = parse_bracket_ident(dax, i) {
                if !prop.is_empty() {
                    out.push(DaxRef {
                        table: table_opt,
                        name: prop,
                    });
                }
                i = next_i;
                continue;
            }
        }
        let ch = dax[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

/// Strip DAX comments (`//`, `--`, `/* ... */`) while preserving string literals.
fn strip_dax_comments(dax: &str) -> String {
    let bytes = dax.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len);
    while i < len {
        let b = bytes[i];
        if i + 1 < len && ((b == b'/' && bytes[i + 1] == b'/') || (b == b'-' && bytes[i + 1] == b'-')) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push(' ');
            continue;
        }
        if b == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    out.push('"');
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        out.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = dax[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        let ch = dax[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_outer_parens(mut s: &str) -> &str {
    while s.starts_with('(') && s.ends_with(')') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        let mut depth = 0i32;
        let mut balanced = true;
        for b in inner.bytes() {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth < 0 {
                    balanced = false;
                    break;
                }
            }
        }
        if balanced && depth == 0 {
            s = inner;
        } else {
            break;
        }
    }
    s
}

/// Returns true for trivial constant RLS predicates (`TRUE()`, `FALSE()`, `1 = 1`, etc.)
/// so full-access or deny-all role boilerplate never keeps genuinely dead tables alive.
fn is_constant_rls_predicate(expr: &str) -> bool {
    let compact: String = strip_dax_comments(expr)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let inner = strip_outer_parens(&compact);
    matches!(
        inner,
        "" | "true()" | "false()" | "true" | "false" | "1=1" | "1=0" | "0=1" | "0=0"
    )
}

/// Identifier-boundary check for bare table names in lowercased, comment/string-stripped DAX.
fn contains_dax_table_ident(stripped_lower: &str, table_lower: &str) -> bool {
    if table_lower.is_empty() {
        return false;
    }
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_' || c == '#';
    let mut search_from = 0usize;
    while let Some(rel_idx) = stripped_lower[search_from..].find(table_lower) {
        let start = search_from + rel_idx;
        let end = start + table_lower.len();
        let prev_ok = stripped_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let next_ok = stripped_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if prev_ok && next_ok {
            return true;
        }
        search_from = start + table_lower.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Collect the set of live tables reachable from `start` along `adj` without traversing *through*
/// any live table (i.e. stops as soon as a live table is reached).
fn reachable_live_boundary(
    start: &str,
    adj: &HashMap<String, Vec<String>>,
    live_tables: &HashSet<String>,
) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start.to_string());
    queue.push_back(start.to_string());
    while let Some(cur) = queue.pop_front() {
        if let Some(neighbors) = adj.get(&cur) {
            for next in neighbors {
                if live_tables.contains(next) {
                    found.insert(next.clone());
                } else if visited.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }
    found
}

/// Strip DAX comments and double-quoted string literals (for safe bare-table & pattern scans).
fn strip_dax_comments_and_strings(dax: &str) -> String {
    let bytes = dax.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len);
    while i < len {
        let b = bytes[i];
        if i + 1 < len && ((b == b'/' && bytes[i + 1] == b'/') || (b == b'-' && bytes[i + 1] == b'-')) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push(' ');
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        let ch = dax[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_bracket_ident(s: &str, open_idx: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = open_idx + 1;
    let mut name = String::new();
    while i < len {
        if bytes[i] == b']' {
            if i + 1 < len && bytes[i + 1] == b']' {
                name.push(']');
                i += 2;
                continue;
            }
            return Some((name, i + 1));
        }
        let ch = s[i..].chars().next()?;
        name.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn scan_preceding_unquoted_table(s: &str, bracket_idx: usize) -> Option<String> {
    if bracket_idx == 0 {
        return None;
    }
    let prefix = &s[..bracket_idx];
    let mut start = bracket_idx;
    for (idx, ch) in prefix.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' || ch == '#' {
            start = idx;
        } else {
            break;
        }
    }
    if start < bracket_idx {
        let ident = &s[start..bracket_idx];
        if matches!(
            ident.to_ascii_uppercase().as_str(),
            "RETURN" | "VAR" | "IN" | "NOT" | "AND" | "OR"
        ) {
            return None;
        }
        Some(ident.to_string())
    } else {
        None
    }
}

/// Stateful, multi-line-safe DAX identifier replacement.
/// Persists `in_block_comment` and `in_string` across lines so multi-line `/* ... */`
/// and multi-line `"..."` string literals are NEVER corrupted.
fn replace_dax_ref_stateful(
    dax: &str,
    target_table: &str,
    old_name: &str,
    new_name: &str,
    allow_unqualified: bool,
    state: &mut DaxLexState,
) -> (String, usize) {
    let bytes = dax.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len);
    let mut replacements = 0usize;

    while i < len {
        if state.in_block_comment {
            let start = i;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
                state.in_block_comment = false;
            } else {
                i = len;
            }
            out.push_str(&dax[start..i]);
            continue;
        }
        if state.in_string {
            let start = i;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    state.in_string = false;
                    break;
                }
                i += 1;
            }
            out.push_str(&dax[start..i]);
            continue;
        }

        let b = bytes[i];
        if i + 1 < len && ((b == b'/' && bytes[i + 1] == b'/') || (b == b'-' && bytes[i + 1] == b'-')) {
            out.push_str(&dax[i..]);
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            state.in_block_comment = true;
            out.push_str(&dax[start..i]);
            continue;
        }
        if b == b'"' {
            out.push('"');
            i += 1;
            state.in_string = true;
            continue;
        }
        if b == b'\'' {
            let qstart = i;
            i += 1;
            let mut tbl = String::new();
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        tbl.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = dax[i..].chars().next().unwrap();
                tbl.push(ch);
                i += ch.len_utf8();
            }
            out.push_str(&dax[qstart..i]);
            if i < len && bytes[i] == b'[' {
                if let Some((prop, next_i)) = parse_bracket_ident(dax, i) {
                    if tbl.eq_ignore_ascii_case(target_table) && prop.eq_ignore_ascii_case(old_name) {
                        out.push('[');
                        out.push_str(&new_name.replace(']', "]]"));
                        out.push(']');
                        replacements += 1;
                    } else {
                        out.push_str(&dax[i..next_i]);
                    }
                    i = next_i;
                }
            }
            continue;
        }
        if b == b'[' {
            let prec_tbl = scan_preceding_unquoted_table(dax, i);
            if let Some((prop, next_i)) = parse_bracket_ident(dax, i) {
                let matches_scope = match &prec_tbl {
                    Some(t) => t.eq_ignore_ascii_case(target_table),
                    None => allow_unqualified,
                };
                if matches_scope && prop.eq_ignore_ascii_case(old_name) {
                    out.push('[');
                    out.push_str(&new_name.replace(']', "]]"));
                    out.push(']');
                    replacements += 1;
                } else {
                    out.push_str(&dax[i..next_i]);
                }
                i = next_i;
                continue;
            }
        }
        let ch = dax[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, replacements)
}

pub fn replace_dax_ref(
    dax: &str,
    target_table: &str,
    old_name: &str,
    new_name: &str,
    allow_unqualified: bool,
) -> (String, usize) {
    let mut st = DaxLexState::default();
    replace_dax_ref_stateful(dax, target_table, old_name, new_name, allow_unqualified, &mut st)
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageHit {
    pub layer: String,
    pub location: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WhereUsedResult {
    pub query: String,
    pub total_hits: usize,
    pub visual_hits: Vec<UsageHit>,
    pub filter_hits: Vec<UsageHit>,
    pub dax_hits: Vec<UsageHit>,
    pub relationship_hits: Vec<UsageHit>,
}

enum WhereQuery {
    Qualified(String, String),
    BracketOnly(String),
    Bare(String),
}

fn parse_where_used_query(q: &str) -> WhereQuery {
    let t = q.trim();
    if let Some(after_q) = t.strip_prefix('\'') {
        let mut tbl = String::new();
        let mut idx = 0usize;
        let bytes = after_q.as_bytes();
        while idx < bytes.len() {
            if bytes[idx] == b'\'' {
                if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                    tbl.push('\'');
                    idx += 2;
                    continue;
                }
                idx += 1;
                break;
            }
            if let Some(ch) = after_q[idx..].chars().next() {
                tbl.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        let rem = after_q[idx..].trim();
        if rem.starts_with('[') && rem.ends_with(']') && rem.len() >= 2 {
            let prop = rem[1..rem.len() - 1].replace("]]", "]");
            return WhereQuery::Qualified(tbl, prop);
        }
        return WhereQuery::Bare(tbl);
    }
    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        return WhereQuery::BracketOnly(t[1..t.len() - 1].replace("]]", "]"));
    }
    if let Some(open) = t.find('[') {
        if t.ends_with(']') && t.len() > open + 1 {
            let tbl = t[..open].trim().to_string();
            let prop = t[open + 1..t.len() - 1].replace("]]", "]");
            if !tbl.is_empty() {
                return WhereQuery::Qualified(tbl, prop);
            }
            return WhereQuery::BracketOnly(prop);
        }
    }
    WhereQuery::Bare(t.to_string())
}

pub fn where_used(report: &PbirReport, model: Option<&TmdlModel>, query: &str) -> WhereUsedResult {
    let parsed = parse_where_used_query(query);
    let mut visual_hits = Vec::new();
    let mut filter_hits = Vec::new();
    let mut dax_hits = Vec::new();
    let mut relationship_hits = Vec::new();

    let matches_field = |entity: &str, prop: &str| -> bool {
        match &parsed {
            WhereQuery::Qualified(t, p) => entity.eq_ignore_ascii_case(t) && prop.eq_ignore_ascii_case(p),
            WhereQuery::BracketOnly(p) => prop.eq_ignore_ascii_case(p),
            WhereQuery::Bare(name) => entity.eq_ignore_ascii_case(name) || prop.eq_ignore_ascii_case(name),
        }
    };

    let matches_dax_ref = |r: &DaxRef| -> bool {
        match &parsed {
            WhereQuery::Qualified(t, p) => {
                r.name.eq_ignore_ascii_case(p)
                    && r.table.as_deref().is_none_or(|rt| rt.eq_ignore_ascii_case(t))
            }
            WhereQuery::BracketOnly(p) => r.name.eq_ignore_ascii_case(p),
            WhereQuery::Bare(name) => {
                r.name.eq_ignore_ascii_case(name)
                    || r.table.as_deref().is_some_and(|rt| rt.eq_ignore_ascii_case(name))
            }
        }
    };

    for r in &report.report_field_refs {
        if matches_field(&r.entity, &r.property) {
            filter_hits.push(UsageHit {
                layer: "report_filter".into(),
                location: format!("report.json ({})", r.json_pointer),
                detail: format!("{}[{}]", r.entity, r.property),
            });
        }
    }
    for page in &report.pages {
        for r in &page.field_refs {
            if matches_field(&r.entity, &r.property) {
                filter_hits.push(UsageHit {
                    layer: "page_filter".into(),
                    location: format!("{} ({})", page.display_name, r.json_pointer),
                    detail: format!("{}[{}]", r.entity, r.property),
                });
            }
        }
        for vis in &page.visuals {
            for r in &vis.field_refs {
                if matches_field(&r.entity, &r.property) {
                    let is_filter = r.json_pointer.contains("/filterConfig/");
                    let hit = UsageHit {
                        layer: if is_filter { "visual_filter" } else { "visual" }.into(),
                        location: format!(
                            "{} / {} ({})",
                            page.display_name,
                            vis.title.as_deref().unwrap_or(&vis.id),
                            vis.visual_type
                        ),
                        detail: format!("{}[{}] @ {}", r.entity, r.property, r.json_pointer),
                    };
                    if is_filter {
                        filter_hits.push(hit);
                    } else {
                        visual_hits.push(hit);
                    }
                }
            }
        }
    }

    if let Some(m) = model {
        for tbl in &m.tables {
            for meas in &tbl.measures {
                if extract_dax_refs(&meas.expression).iter().any(&matches_dax_ref) {
                    dax_hits.push(UsageHit {
                        layer: "dax_measure".into(),
                        location: format!("{}[{}] ({}:{})", tbl.name, meas.name, meas.file, meas.line),
                        detail: meas.expression.chars().take(100).collect(),
                    });
                }
            }
            for col in &tbl.columns {
                if let Some(sb) = &col.sort_by_column {
                    if matches_field(&tbl.name, sb) {
                        dax_hits.push(UsageHit {
                            layer: "sort_by_column".into(),
                            location: format!("{}[{}] ({}:{})", tbl.name, col.name, col.file, col.line),
                            detail: format!("sortByColumn: {sb}"),
                        });
                    }
                }
                if let Some(expr) = &col.expression {
                    if extract_dax_refs(expr).iter().any(&matches_dax_ref) {
                        dax_hits.push(UsageHit {
                            layer: "calc_column".into(),
                            location: format!("{}[{}] ({}:{})", tbl.name, col.name, col.file, col.line),
                            detail: expr.chars().take(100).collect(),
                        });
                    }
                }
            }
            for part in &tbl.partitions {
                if part.kind == "calculated"
                    && extract_dax_refs(&part.source).iter().any(&matches_dax_ref)
                {
                    dax_hits.push(UsageHit {
                        layer: "calc_table".into(),
                        location: format!("{} ({}:{})", tbl.name, part.file, part.line),
                        detail: part.source.chars().take(100).collect(),
                    });
                }
            }
        }
        for role in &m.roles {
            for tp in &role.table_permissions {
                let matched = extract_dax_refs(&tp.filter_expression).iter().any(|r| {
                    if matches_dax_ref(r) {
                        return true;
                    }
                    r.table.is_none()
                        && m.has_column(&tp.table, &r.name)
                        && matches_field(&tp.table, &r.name)
                });
                if matched {
                    dax_hits.push(UsageHit {
                        layer: "rls_role".into(),
                        location: format!(
                            "role {} / {} ({}:{})",
                            role.name, tp.table, tp.file, tp.line
                        ),
                        detail: tp.filter_expression.chars().take(100).collect(),
                    });
                }
            }
        }
        for rel in &m.relationships {
            if matches_field(&rel.from_table, &rel.from_column)
                || matches_field(&rel.to_table, &rel.to_column)
            {
                relationship_hits.push(UsageHit {
                    layer: "relationship".into(),
                    location: format!("{}:{}", rel.file, rel.line),
                    detail: format!(
                        "{}[{}] -> {}[{}]",
                        rel.from_table, rel.from_column, rel.to_table, rel.to_column
                    ),
                });
            }
        }
    }

    let total_hits = visual_hits.len() + filter_hits.len() + dax_hits.len() + relationship_hits.len();
    WhereUsedResult {
        query: query.to_string(),
        total_hits,
        visual_hits,
        filter_hits,
        dax_hits,
        relationship_hits,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UnusedItem {
    pub table: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnusedAuditResult {
    pub unused_tables: Vec<UnusedItem>,
    pub unused_measures: Vec<UnusedItem>,
    pub unused_columns: Vec<UnusedItem>,
    pub live_measure_count: usize,
    pub total_measure_count: usize,
    pub entity_partition_tables: Vec<String>,
}

/// Full fixpoint transitive dead-weight slimmer: traces live visuals, filters, bookmarks,
/// measures, calculated columns, calculated tables / Field Parameters (`NAMEOF(...)`),
/// `sortByColumn` chains, relationship bridge tables, and bare-table DAX expressions.
pub fn audit_unused(report: &PbirReport, model: &TmdlModel) -> UnusedAuditResult {
    let mut live_measures: HashSet<String> = HashSet::new();
    let mut live_cols: HashSet<(String, String)> = HashSet::new();
    let mut live_tables: HashSet<String> = HashSet::new();

    let all_refs = report
        .report_field_refs
        .iter()
        .chain(report.pages.iter().flat_map(|p| p.field_refs.iter()))
        .chain(
            report
                .pages
                .iter()
                .flat_map(|p| p.visuals.iter().flat_map(|v| v.field_refs.iter())),
        );

    for r in all_refs {
        let lt = r.entity.to_ascii_lowercase();
        let lp = r.property.to_ascii_lowercase();
        live_tables.insert(lt.clone());
        match r.kind {
            FieldRefKind::Measure => {
                live_measures.insert(lp);
            }
            FieldRefKind::Column | FieldRefKind::HierarchyLevel => {
                live_cols.insert((lt, lp));
            }
            FieldRefKind::Hierarchy => {
                if let Some(tbl) = model.tables.iter().find(|t| t.name.eq_ignore_ascii_case(&r.entity)) {
                    for h in &tbl.hierarchies {
                        if h.name.eq_ignore_ascii_case(&r.property) {
                            for lvl in &h.levels {
                                live_cols.insert((lt.clone(), lvl.to_ascii_lowercase()));
                            }
                        }
                    }
                }
            }
        }
    }

    for special in ["version", "report version"] {
        if model.find_measure_anywhere(special).is_some() {
            live_measures.insert(special.to_string());
        }
    }

    let mut meas_by_name: HashMap<String, (&TmdlTable, &crate::tmdl::TmdlMeasure)> = HashMap::new();
    let table_names_lower: HashSet<String> = model
        .tables
        .iter()
        .map(|t| t.name.to_ascii_lowercase())
        .collect();
    for tbl in &model.tables {
        for m in &tbl.measures {
            meas_by_name.insert(m.name.to_ascii_lowercase(), (tbl, m));
        }
    }

    let mut protected_rel_cols: HashSet<(String, String)> = HashSet::new();
    let mut filter_out: HashMap<String, Vec<String>> = HashMap::new();
    let mut filter_in: HashMap<String, Vec<String>> = HashMap::new();
    for rel in &model.relationships {
        let ft = rel.from_table.to_ascii_lowercase();
        let tt = rel.to_table.to_ascii_lowercase();
        protected_rel_cols.insert((ft.clone(), rel.from_column.to_ascii_lowercase()));
        protected_rel_cols.insert((tt.clone(), rel.to_column.to_ascii_lowercase()));
        let (to_filters_from, from_filters_to) = rel.filter_directions();
        if !ft.is_empty() && !tt.is_empty() && ft != tt {
            if to_filters_from {
                filter_out.entry(tt.clone()).or_default().push(ft.clone());
                filter_in.entry(ft.clone()).or_default().push(tt.clone());
            }
            if from_filters_to {
                filter_out.entry(ft.clone()).or_default().push(tt.clone());
                filter_in.entry(tt.clone()).or_default().push(ft.clone());
            }
        }
    }

    // Unified fixpoint loop across measures, calculated columns, calculated tables (Field Parameters),
    // sortByColumn chains, RLS tablePermission expressions, active filter-propagation bridges, and bare-table DAX refs
    let mut changed = true;
    while changed {
        changed = false;

        // A. Expand live measures
        let cur_measures: Vec<String> = live_measures.iter().cloned().collect();
        for mkey in cur_measures {
            if let Some((tbl, meas)) = meas_by_name.get(&mkey) {
                let home_lt = tbl.name.to_ascii_lowercase();
                if live_tables.insert(home_lt.clone()) {
                    changed = true;
                }
                for dr in extract_dax_refs(&meas.expression) {
                    let dname = dr.name.to_ascii_lowercase();
                    if let Some(dtbl) = &dr.table {
                        let ldt = dtbl.to_ascii_lowercase();
                        if live_tables.insert(ldt.clone()) {
                            changed = true;
                        }
                        if model.has_column(dtbl, &dr.name) {
                            if live_cols.insert((ldt, dname)) {
                                changed = true;
                            }
                        } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                            changed = true;
                        }
                    } else if meas_by_name.contains_key(&dname) {
                        if live_measures.insert(dname) {
                            changed = true;
                        }
                    } else if model.has_column(&tbl.name, &dr.name)
                        && live_cols.insert((home_lt.clone(), dname))
                    {
                        changed = true;
                    }
                }
                // Detect bare table references (e.g. COUNTROWS(Orders), ISEMPTY('Archive'))
                let stripped = strip_dax_comments_and_strings(&meas.expression).to_ascii_lowercase();
                for tname in &table_names_lower {
                    if !live_tables.contains(tname) && stripped.contains(tname.as_str()) {
                        live_tables.insert(tname.clone());
                        changed = true;
                    }
                }
            }
        }

        // B. Expand live tables -> calculated partitions (Field Parameters `NAMEOF(...)`) & live columns -> sortByColumn + calc columns
        for tbl in &model.tables {
            let lt = tbl.name.to_ascii_lowercase();
            if live_tables.contains(&lt) {
                for part in &tbl.partitions {
                    if part.kind == "calculated" {
                        for dr in extract_dax_refs(&part.source) {
                            let dname = dr.name.to_ascii_lowercase();
                            if let Some(dt) = &dr.table {
                                let ldt = dt.to_ascii_lowercase();
                                if live_tables.insert(ldt.clone()) {
                                    changed = true;
                                }
                                if model.has_measure(dt, &dr.name) || meas_by_name.contains_key(&dname) {
                                    if live_measures.insert(dname) {
                                        changed = true;
                                    }
                                } else if live_cols.insert((ldt, dname)) {
                                    changed = true;
                                }
                            } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                                changed = true;
                            }
                        }
                    }
                }
            }

            for col in &tbl.columns {
                let ckey = (lt.clone(), col.name.to_ascii_lowercase());
                let is_active_col = live_cols.contains(&ckey) || protected_rel_cols.contains(&ckey);
                if !is_active_col {
                    continue;
                }
                if let Some(sb) = &col.sort_by_column {
                    if live_cols.insert((lt.clone(), sb.to_ascii_lowercase())) {
                        changed = true;
                    }
                }
                if let Some(expr) = &col.expression {
                    for dr in extract_dax_refs(expr) {
                        let dname = dr.name.to_ascii_lowercase();
                        if let Some(dt) = &dr.table {
                            let ldt = dt.to_ascii_lowercase();
                            if live_tables.insert(ldt.clone()) {
                                changed = true;
                            }
                            if model.has_column(dt, &dr.name) {
                                if live_cols.insert((ldt, dname)) {
                                    changed = true;
                                }
                            } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                                changed = true;
                            }
                        } else if model.has_column(&tbl.name, &dr.name) {
                            if live_cols.insert((lt.clone(), dname)) {
                                changed = true;
                            }
                        } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                            changed = true;
                        }
                    }
                }
            }
        }

        // C. Expand active RLS role tablePermission expressions (`definition/roles/*.tmdl`).
        // Trivial constant predicates (`TRUE()` / `FALSE()`) never keep dead tables alive.
        // A non-constant predicate is active when its target table is live OR pushes filters
        // forward along active relationships to at least one live table (relationship-based dynamic RLS).
        for role in &model.roles {
            for tp in &role.table_permissions {
                if is_constant_rls_predicate(&tp.filter_expression) {
                    continue;
                }
                let tp_lt = tp.table.to_ascii_lowercase();
                let is_active_rls = live_tables.contains(&tp_lt)
                    || !reachable_live_boundary(&tp_lt, &filter_out, &live_tables).is_empty();
                if !is_active_rls {
                    continue;
                }
                if live_tables.insert(tp_lt.clone()) {
                    changed = true;
                }
                for dr in extract_dax_refs(&tp.filter_expression) {
                    let dname = dr.name.to_ascii_lowercase();
                    if let Some(dt) = &dr.table {
                        let ldt = dt.to_ascii_lowercase();
                        if live_tables.insert(ldt.clone()) {
                            changed = true;
                        }
                        if model.has_column(dt, &dr.name) {
                            if live_cols.insert((ldt, dname)) {
                                changed = true;
                            }
                        } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                            changed = true;
                        }
                    } else if model.has_column(&tp.table, &dr.name) {
                        if live_cols.insert((tp_lt.clone(), dname)) {
                            changed = true;
                        }
                    } else if meas_by_name.contains_key(&dname) && live_measures.insert(dname) {
                        changed = true;
                    }
                }
                let stripped = strip_dax_comments_and_strings(&tp.filter_expression).to_ascii_lowercase();
                for tname in &table_names_lower {
                    if !live_tables.contains(tname) && contains_dax_table_ident(&stripped, tname) {
                        live_tables.insert(tname.clone());
                        changed = true;
                    }
                }
            }
        }

        // D. Protect bridge & snowflake tables sitting on a directed active-relationship filter path
        // between two distinct live tables (`A ->+ X ->+ B`, without crossing other live tables).
        // Covers many-side bidirectional bridges (e.g. `dim_manager -> bridge <-> dim_employee`) and
        // single/multi-hop snowflake dimensions, while still catching dead fact tables (no outgoing
        // filter edge) and dangling single-neighbor bidirectional tables (`A <-> X` only reaches `A`).
        let mut newly_live_bridges: Vec<String> = Vec::new();
        for tname in &table_names_lower {
            if live_tables.contains(tname) {
                continue;
            }
            let live_sources = reachable_live_boundary(tname, &filter_in, &live_tables);
            if live_sources.is_empty() {
                continue;
            }
            let live_targets = reachable_live_boundary(tname, &filter_out, &live_tables);
            if live_targets.is_empty() {
                continue;
            }
            let bridges_two_distinct_live = live_sources.len() > 1
                || live_targets.len() > 1
                || live_sources != live_targets;
            if bridges_two_distinct_live {
                newly_live_bridges.push(tname.clone());
            }
        }
        for b in newly_live_bridges {
            if live_tables.insert(b) {
                changed = true;
            }
        }
    }

    let mut unused_tables = Vec::new();
    let mut unused_measures = Vec::new();
    let mut unused_columns = Vec::new();
    let mut entity_partition_tables = Vec::new();
    let mut total_measure_count = 0usize;

    for tbl in &model.tables {
        let lt = tbl.name.to_ascii_lowercase();
        if tbl.name.starts_with("LocalDateTable_") || tbl.name.starts_with("DateTableTemplate_") {
            continue;
        }
        let has_entity_part = tbl.partitions.iter().any(|p| p.kind == "entity");
        if has_entity_part {
            entity_partition_tables.push(tbl.name.clone());
        }
        if !live_tables.contains(&lt) {
            unused_tables.push(UnusedItem {
                table: tbl.name.clone(),
                name: None,
                file: tbl.rel_path.clone(),
                line: Some(1),
                note: Some("No column or measure from this table is used transitively by any visual, DAX expression, RLS role, or bridge relationship".into()),
            });
        }
        for m in &tbl.measures {
            total_measure_count += 1;
            if !live_measures.contains(&m.name.to_ascii_lowercase()) {
                unused_measures.push(UnusedItem {
                    table: tbl.name.clone(),
                    name: Some(m.name.clone()),
                    file: m.file.clone(),
                    line: Some(m.line),
                    note: None,
                });
            }
        }
        for c in &tbl.columns {
            let key = (lt.clone(), c.name.to_ascii_lowercase());
            if !live_cols.contains(&key) && !protected_rel_cols.contains(&key) {
                unused_columns.push(UnusedItem {
                    table: tbl.name.clone(),
                    name: Some(c.name.clone()),
                    file: c.file.clone(),
                    line: Some(c.line),
                    note: if has_entity_part {
                        Some("Entity partition: remove column from TMDL only — do NOT add Table.RemoveColumns".into())
                    } else {
                        None
                    },
                });
            }
        }
    }

    UnusedAuditResult {
        unused_tables,
        unused_measures,
        unused_columns,
        live_measure_count: live_measures.len(),
        total_measure_count,
        entity_partition_tables,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RenameOutcome {
    pub dry_run: bool,
    pub table: String,
    pub old_name: String,
    pub new_name: String,
    pub is_measure: bool,
    pub tmdl_changes: usize,
    pub pbir_changes: usize,
    pub files_touched: Vec<String>,
}

/// TMDL-block-aware, multi-line-comment-safe atomic cross-layer rename of a column or measure.
/// Only rewrites DAX expressions (never touches Power Query M partitions, annotations, or formatStrings).
pub fn rename_field(
    report: &PbirReport,
    model: &TmdlModel,
    table: &str,
    old_name: &str,
    new_name: &str,
    is_measure: bool,
    dry_run: bool,
) -> Result<RenameOutcome> {
    if new_name.trim().is_empty() || new_name.contains('\n') || new_name.contains('\r') {
        bail!("Invalid new_name: {new_name:?}");
    }
    let case_only = old_name.eq_ignore_ascii_case(new_name);
    if is_measure {
        if !model.has_measure(table, old_name) {
            bail!("Measure '{table}[{old_name}]' not found in TMDL model");
        }
        if !case_only && (model.find_measure_anywhere(new_name).is_some() || model.has_column(table, new_name)) {
            bail!("Target measure name '{new_name}' collides with an existing measure or column");
        }
    } else {
        if !model.has_column(table, old_name) {
            bail!("Column '{table}[{old_name}]' not found in TMDL model");
        }
        if !case_only && (model.has_column(table, new_name) || model.has_measure(table, new_name)) {
            bail!("Target column '{table}[{new_name}]' collides with an existing column or measure");
        }
    }

    let mut tmdl_changes = 0usize;
    let mut pbir_changes = 0usize;
    let mut files_touched = Vec::new();
    let decl_kw = if is_measure { "measure " } else { "column " };
    let formatted_new_decl = quote_tmdl_ident(new_name);

    // 1. TMDL-aware rewrite per table file (skips Power Query M partitions & metadata properties)
    for tbl in &model.tables {
        let (text, meta) = read_text_confined(&report.root_dir, &tbl.file, MAX_TEXT_FILE_BYTES)?;
        let is_target_table = tbl.name.eq_ignore_ascii_case(table);
        let space_unit = if text.lines().any(|l| l.starts_with("  ") && !l.starts_with("    ")) {
            2
        } else {
            4
        };
        let mut changed = 0usize;
        let mut new_lines = Vec::new();

        #[derive(PartialEq, Eq)]
        enum Block {
            Other,
            DaxMeasure,
            DaxCalcColumn,
            DaxCalcPartition,
            NonDaxPartition,
            Hierarchy,
        }
        let mut block = Block::Other;
        let mut in_fence = false;
        let mut in_dax_body = false;
        let mut dax_state = DaxLexState::default();

        for line in text.lines() {
            let trimmed = line.trim();
            let leading = &line[..line.len() - line.trim_start().len()];
            let ind = leading.bytes().filter(|&b| b == b'\t').count()
                + (leading.bytes().filter(|&b| b == b' ').count() / space_unit);

            if in_fence {
                if trimmed == "```" {
                    in_fence = false;
                    in_dax_body = false;
                    dax_state = DaxLexState::default();
                    new_lines.push(line.to_string());
                    continue;
                }
                if in_dax_body {
                    let allow_unq = if is_measure {
                        !(block == Block::DaxCalcColumn && tbl.columns.iter().any(|c| c.name.eq_ignore_ascii_case(old_name)))
                    } else {
                        is_target_table && block == Block::DaxCalcColumn
                    };
                    let (rep, n) = replace_dax_ref_stateful(line, table, old_name, new_name, allow_unq, &mut dax_state);
                    changed += n;
                    new_lines.push(rep);
                } else {
                    new_lines.push(line.to_string());
                }
                continue;
            }

            // Detect indent-1 declarations strictly outside fences
            if ind == 1 && !trimmed.is_empty() {
                in_dax_body = false;
                dax_state = DaxLexState::default();
                if let Some(rest) = trimmed.strip_prefix("measure ") {
                    block = Block::DaxMeasure;
                    let mut current_line = line.to_string();
                    if is_target_table && is_measure {
                        if let Some(after_old) = strip_tmdl_ident(rest, old_name) {
                            current_line = format!("{leading}{decl_kw}{formatted_new_decl}{after_old}");
                            changed += 1;
                        }
                    }
                    // Inline DAX after `=` on the measure declaration line
                    if let Some(eq_idx) = current_line.find('=') {
                        let rhs = current_line[eq_idx + 1..].trim();
                        if rhs == "```" {
                            in_fence = true;
                            in_dax_body = true;
                        } else if rhs.is_empty() {
                            in_dax_body = true;
                        } else {
                            let (rep_rhs, n) = replace_dax_ref_stateful(
                                &current_line[eq_idx + 1..],
                                table,
                                old_name,
                                new_name,
                                is_measure,
                                &mut dax_state,
                            );
                            if n > 0 {
                                changed += n;
                                current_line = format!("{}{rep_rhs}", &current_line[..=eq_idx]);
                            }
                        }
                    }
                    new_lines.push(current_line);
                    continue;
                } else if let Some(rest) = trimmed.strip_prefix("column ") {
                    let has_eq = rest.contains('=');
                    block = if has_eq { Block::DaxCalcColumn } else { Block::Other };
                    let mut current_line = line.to_string();
                    if is_target_table && !is_measure {
                        if let Some(after_old) = strip_tmdl_ident(rest, old_name) {
                            current_line = format!("{leading}{decl_kw}{formatted_new_decl}{after_old}");
                            changed += 1;
                        }
                    }
                    if has_eq {
                        if let Some(eq_idx) = current_line.find('=') {
                            let rhs = current_line[eq_idx + 1..].trim();
                            if rhs == "```" {
                                in_fence = true;
                                in_dax_body = true;
                            } else if rhs.is_empty() {
                                in_dax_body = true;
                            } else {
                                let allow_unq = if is_measure {
                                    !tbl.columns.iter().any(|c| c.name.eq_ignore_ascii_case(old_name))
                                } else {
                                    is_target_table
                                };
                                let (rep_rhs, n) = replace_dax_ref_stateful(
                                    &current_line[eq_idx + 1..],
                                    table,
                                    old_name,
                                    new_name,
                                    allow_unq,
                                    &mut dax_state,
                                );
                                if n > 0 {
                                    changed += n;
                                    current_line = format!("{}{rep_rhs}", &current_line[..=eq_idx]);
                                }
                            }
                        }
                    }
                    new_lines.push(current_line);
                    continue;
                } else if let Some(rest) = trimmed.strip_prefix("partition ") {
                    let is_calc = rest
                        .split_once('=')
                        .is_some_and(|(_, rhs)| rhs.trim().eq_ignore_ascii_case("calculated"));
                    block = if is_calc {
                        Block::DaxCalcPartition
                    } else {
                        Block::NonDaxPartition
                    };
                    new_lines.push(line.to_string());
                    continue;
                } else if trimmed.starts_with("hierarchy ") {
                    block = Block::Hierarchy;
                    new_lines.push(line.to_string());
                    continue;
                } else {
                    block = Block::Other;
                    if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
                        in_fence = true;
                        in_dax_body = false;
                    }
                    new_lines.push(line.to_string());
                    continue;
                }
            }

            // Indent >= 2 inside blocks
            if ind >= 2 {
                if trimmed.ends_with("= ```") || trimmed.ends_with("=```") {
                    in_fence = true;
                    in_dax_body = block == Block::DaxCalcPartition && trimmed.starts_with("source =");
                    new_lines.push(line.to_string());
                    continue;
                }
                if block == Block::DaxCalcPartition && trimmed.starts_with("source =") {
                    in_dax_body = true;
                    new_lines.push(line.to_string());
                    continue;
                }
                // Metadata property terminates multi-line DAX body
                if trimmed.starts_with("formatString:")
                    || trimmed.starts_with("displayFolder:")
                    || trimmed.starts_with("lineageTag:")
                    || trimmed.starts_with("annotation ")
                    || trimmed.starts_with("dataType:")
                    || trimmed.starts_with("summarizeBy:")
                    || trimmed.starts_with("sourceColumn:")
                    || trimmed == "isHidden"
                {
                    in_dax_body = false;
                    dax_state = DaxLexState::default();
                }
                if is_target_table && !is_measure {
                    if let Some(sb_rest) = trimmed.strip_prefix("sortByColumn:") {
                        if unquote_tmdl_name(sb_rest).eq_ignore_ascii_case(old_name) {
                            new_lines.push(format!("{leading}sortByColumn: {formatted_new_decl}"));
                            changed += 1;
                            continue;
                        }
                    }
                    if block == Block::Hierarchy {
                        if let Some(col_rest) = trimmed.strip_prefix("column:") {
                            if unquote_tmdl_name(col_rest).eq_ignore_ascii_case(old_name) {
                                new_lines.push(format!("{leading}column: {formatted_new_decl}"));
                                changed += 1;
                                continue;
                            }
                        }
                    }
                }
                if in_dax_body && matches!(block, Block::DaxMeasure | Block::DaxCalcColumn | Block::DaxCalcPartition) {
                    let allow_unq = if is_measure {
                        !(block == Block::DaxCalcColumn && tbl.columns.iter().any(|c| c.name.eq_ignore_ascii_case(old_name)))
                    } else {
                        is_target_table && block == Block::DaxCalcColumn
                    };
                    let (rep, n) = replace_dax_ref_stateful(line, table, old_name, new_name, allow_unq, &mut dax_state);
                    changed += n;
                    new_lines.push(rep);
                    continue;
                }
            }

            new_lines.push(line.to_string());
        }

        if changed > 0 {
            tmdl_changes += changed;
            files_touched.push(tbl.rel_path.clone());
            if !dry_run {
                let mut out = new_lines.join("\n");
                if text.ends_with('\n') {
                    out.push('\n');
                }
                write_text_atomic(&report.root_dir, &tbl.file, &out, meta)?;
            }
        }
    }

    // 2. Update relationships.tmdl using exact TMDL unquoting/quoting
    if !is_measure {
        let rel_path = model.model_dir.join("definition").join("relationships.tmdl");
        if rel_path.exists() {
            let (text, meta) = read_text_confined(&report.root_dir, &rel_path, MAX_TEXT_FILE_BYTES)?;
            let mut changed = 0usize;
            let mut new_lines = Vec::new();
            for line in text.lines() {
                let t = line.trim_start();
                let leading = &line[..line.len() - t.len()];
                let mut replaced_line = None;
                for kw in ["fromColumn:", "toColumn:"] {
                    if let Some(rhs) = t.strip_prefix(kw) {
                        if let Some((rtbl, rcol)) = split_table_dot_col(rhs.trim()) {
                            if rtbl.eq_ignore_ascii_case(table) && rcol.eq_ignore_ascii_case(old_name) {
                                replaced_line = Some(format!(
                                    "{leading}{kw} {}.{}",
                                    quote_tmdl_ident(&rtbl),
                                    formatted_new_decl
                                ));
                                changed += 1;
                            }
                        }
                    }
                }
                new_lines.push(replaced_line.unwrap_or_else(|| line.to_string()));
            }
            if changed > 0 {
                tmdl_changes += changed;
                let rel_str = rel_path
                    .strip_prefix(&report.root_dir)
                    .unwrap_or(&rel_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                files_touched.push(rel_str);
                if !dry_run {
                    let mut out = new_lines.join("\n");
                    if text.ends_with('\n') {
                        out.push('\n');
                    }
                    write_text_atomic(&report.root_dir, &rel_path, &out, meta)?;
                }
            }
        }
    }

    // 3. Update PBIR JSON files (Property, queryRef including Agg(Table.Col), nativeQueryRef)
    let kind_key = if is_measure { "Measure" } else { "Column" };
    for jf in &report.all_json_files {
        let mut val = jf.value.clone();
        let mut changed = 0usize;
        let aliases = HashMap::new();
        rename_pbir_recursive(&mut val, table, old_name, new_name, kind_key, &aliases, &mut changed);
        if changed > 0 {
            pbir_changes += changed;
            files_touched.push(jf.rel_path.clone());
            if !dry_run {
                write_json_atomic(&report.root_dir, &jf.path, &val, jf.meta)?;
            }
        }
    }

    Ok(RenameOutcome {
        dry_run,
        table: table.to_string(),
        old_name: old_name.to_string(),
        new_name: new_name.to_string(),
        is_measure,
        tmdl_changes,
        pbir_changes,
        files_touched,
    })
}

fn strip_tmdl_ident<'a>(rest: &'a str, target: &str) -> Option<&'a str> {
    if let Some(after_q) = rest.strip_prefix('\'') {
        let mut parsed = String::new();
        let mut idx = 0usize;
        let bytes = after_q.as_bytes();
        while idx < bytes.len() {
            if bytes[idx] == b'\'' {
                if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                    parsed.push('\'');
                    idx += 2;
                    continue;
                }
                idx += 1;
                break;
            }
            let ch = after_q[idx..].chars().next()?;
            parsed.push(ch);
            idx += ch.len_utf8();
        }
        if parsed.eq_ignore_ascii_case(target) {
            return Some(&after_q[idx..]);
        }
        return None;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(rest.len());
    if rest[..end].eq_ignore_ascii_case(target) {
        Some(&rest[end..])
    } else {
        None
    }
}

fn rename_pbir_recursive(
    val: &mut Value,
    table: &str,
    old_name: &str,
    new_name: &str,
    kind_key: &str,
    aliases: &HashMap<String, String>,
    changed: &mut usize,
) {
    match val {
        Value::Object(map) => {
            let local_aliases;
            let active = if let Some(from_arr) = map.get("From").and_then(|v| v.as_array()) {
                let mut m = aliases.clone();
                for item in from_arr {
                    if let (Some(n), Some(e)) = (
                        item.get("Name").and_then(|v| v.as_str()),
                        item.get("Entity").and_then(|v| v.as_str()),
                    ) {
                        m.insert(n.to_string(), e.to_string());
                    }
                }
                local_aliases = m;
                &local_aliases
            } else {
                aliases
            };

            if let Some(node) = map.get_mut(kind_key).and_then(|v| v.as_object_mut()) {
                let entity = node.get("Expression").and_then(|e| {
                    e.pointer("/SourceRef/Entity")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .or_else(|| {
                            e.pointer("/SourceRef/Source")
                                .and_then(|v| v.as_str())
                                .and_then(|s| active.get(s).cloned())
                        })
                });
                if entity.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(table)) {
                    if let Some(Value::String(prop)) = node.get_mut("Property") {
                        if prop.eq_ignore_ascii_case(old_name) {
                            *prop = new_name.to_string();
                            *changed += 1;
                        }
                    }
                }
            }

            let old_qref = format!("{table}.{old_name}");
            let new_qref = format!("{table}.{new_name}");
            let mut updated_qref = false;
            if let Some(Value::String(qr)) = map.get_mut("queryRef") {
                if qr.eq_ignore_ascii_case(&old_qref) {
                    *qr = new_qref.clone();
                    updated_qref = true;
                    *changed += 1;
                } else if let (Some(open), Some(close)) = (qr.find('('), qr.rfind(')')) {
                    if close > open && qr[open + 1..close].eq_ignore_ascii_case(&old_qref) {
                        *qr = format!("{}({}){}", &qr[..open], new_qref, &qr[close + 1..]);
                        updated_qref = true;
                        *changed += 1;
                    }
                }
            }
            if updated_qref {
                if let Some(Value::String(nqr)) = map.get_mut("nativeQueryRef") {
                    if nqr.eq_ignore_ascii_case(old_name) {
                        *nqr = new_name.to_string();
                    }
                }
            }

            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                if let Some(child) = map.get_mut(&k) {
                    rename_pbir_recursive(child, table, old_name, new_name, kind_key, active, changed);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                rename_pbir_recursive(item, table, old_name, new_name, kind_key, aliases, changed);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BpaFinding {
    pub rule: String,
    pub category: String,
    pub severity: String,
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PerfScorecard {
    pub score: u32,
    pub findings_count: usize,
    pub by_rule: BTreeMap<String, usize>,
    pub findings: Vec<BpaFinding>,
}

pub fn bpa_and_perf_audit(report: &PbirReport, model: Option<&TmdlModel>) -> PerfScorecard {
    let mut findings = Vec::new();

    for page in &report.pages {
        let data_visuals = page
            .visuals
            .iter()
            .filter(|v| {
                !v.is_group
                    && !v.is_hidden
                    && !matches!(v.visual_type.as_str(), "shape" | "basicShape" | "textbox" | "image")
            })
            .count();
        if data_visuals > 14 {
            findings.push(BpaFinding {
                rule: "PERF_VISUAL_DENSITY".into(),
                category: "performance".into(),
                severity: "warning".into(),
                location: format!("page:{}", page.display_name),
                message: format!(
                    "Page '{}' has {data_visuals} visible data visuals (recommended <= 14 for fast render latency)",
                    page.display_name
                ),
            });
        }
    }

    if let Some(m) = model {
        let fk_cols: BTreeSet<(String, String)> = m
            .relationships
            .iter()
            .map(|r| (r.from_table.to_ascii_lowercase(), r.from_column.to_ascii_lowercase()))
            .collect();

        for rel in &m.relationships {
            if rel
                .cross_filtering
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("bothDirections"))
            {
                findings.push(BpaFinding {
                    rule: "BPA_BIDI_RELATIONSHIP".into(),
                    category: "performance".into(),
                    severity: "warning".into(),
                    location: format!("{}:{}", rel.file, rel.line),
                    message: format!(
                        "Bi-directional relationship {}[{}] <-> {}[{}] can cause ambiguity and slow queries",
                        rel.from_table, rel.from_column, rel.to_table, rel.to_column
                    ),
                });
            }
        }

        for tbl in &m.tables {
            if tbl.name.starts_with("LocalDateTable_") {
                findings.push(BpaFinding {
                    rule: "BPA_AUTO_DATETIME_TABLE".into(),
                    category: "performance".into(),
                    severity: "warning".into(),
                    location: tbl.rel_path.clone(),
                    message: format!(
                        "Auto Date/Time table '{}' bloats VertiPaq memory — disable Auto Date/Time and use a shared Date dimension",
                        tbl.name
                    ),
                });
                continue;
            }
            for col in &tbl.columns {
                let is_fk = fk_cols.contains(&(tbl.name.to_ascii_lowercase(), col.name.to_ascii_lowercase()));
                if is_fk && !col.is_hidden && !tbl.is_hidden {
                    findings.push(BpaFinding {
                        rule: "BPA_UNHIDDEN_FK".into(),
                        category: "usability".into(),
                        severity: "info".into(),
                        location: format!("{}:{}", col.file, col.line),
                        message: format!(
                            "Foreign key column '{}[{}]' is visible — hide FK columns so users filter from the dimension",
                            tbl.name, col.name
                        ),
                    });
                }
                if col.is_hidden && col.is_available_in_mdx == Some(true) {
                    findings.push(BpaFinding {
                        rule: "BPA_MDX_ON_HIDDEN_COL".into(),
                        category: "performance".into(),
                        severity: "info".into(),
                        location: format!("{}:{}", col.file, col.line),
                        message: format!(
                            "Hidden column '{}[{}]' has isAvailableInMdx=true (set false to reduce attribute hierarchy memory)",
                            tbl.name, col.name
                        ),
                    });
                }
            }
            for meas in &tbl.measures {
                if !meas.is_hidden && meas.format_string.is_none() {
                    findings.push(BpaFinding {
                        rule: "BPA_MISSING_FORMAT_STRING".into(),
                        category: "formatting".into(),
                        severity: "info".into(),
                        location: format!("{}:{}", meas.file, meas.line),
                        message: format!("Visible measure '{}[{}]' has no formatString", tbl.name, meas.name),
                    });
                }
                let stripped_upper = strip_dax_comments_and_strings(&meas.expression).to_ascii_uppercase();
                let compact: String = stripped_upper.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.contains("FILTER(ALL(") || compact.contains("FILTER(ALLSELECTED(") {
                    findings.push(BpaFinding {
                        rule: "BPA_FILTER_ALL_ITERATOR".into(),
                        category: "dax".into(),
                        severity: "warning".into(),
                        location: format!("{}:{}", meas.file, meas.line),
                        message: format!(
                            "Measure '{}[{}]' uses FILTER(ALL(...)) — prefer filtering specific columns instead of full tables",
                            tbl.name, meas.name
                        ),
                    });
                }
            }
        }
    }

    let mut by_rule: BTreeMap<String, usize> = BTreeMap::new();
    let mut penalty = 0u32;
    for f in &findings {
        *by_rule.entry(f.rule.clone()).or_insert(0) += 1;
        penalty += match f.severity.as_str() {
            "error" => 10,
            "warning" => 3,
            _ => 1,
        };
    }
    let score = 100u32.saturating_sub(penalty.min(95));
    PerfScorecard {
        score,
        findings_count: findings.len(),
        by_rule,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dax_lexer_skips_strings_and_multiline_comments() {
        let dax = "/* start\n [MultiLineCommented] \n end */\nVAR s = \"[StringMeasure]\"\nRETURN [Net Revenue] + 'Dim Date'[Year]";
        let refs = extract_dax_refs(dax);
        assert_eq!(refs.len(), 2);
        let mut st = DaxLexState::default();
        let mut out = Vec::new();
        let mut total = 0;
        for line in dax.lines() {
            let (rep, n) = replace_dax_ref_stateful(line, "Sales", "MultiLineCommented", "NOPE", true, &mut st);
            total += n;
            out.push(rep);
        }
        assert_eq!(total, 0);
        assert!(out.join("\n").contains("[MultiLineCommented]"));
    }
}
