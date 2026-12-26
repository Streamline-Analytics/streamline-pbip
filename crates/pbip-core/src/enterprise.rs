use crate::fs_safe::{MAX_TEXT_FILE_BYTES, read_user_file_safe};
use crate::graph::bpa_and_perf_audit;
use crate::lineage_docs::parse_partition_source;
use crate::pbir::PbirReport;
use crate::tmdl::TmdlModel;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const MAX_FLEET_WALK_ENTRIES: usize = 10_000;
const MAX_FLEET_REPORTS: usize = 200;

// ============================================================================
// 1. Live Warehouse Schema <-> TMDL Drift Detector
// ============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WarehouseColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WarehouseTableSchema {
    pub table: String,
    #[serde(default)]
    pub schema: Option<String>,
    pub columns: Vec<WarehouseColumn>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DriftFinding {
    pub severity: String,
    pub code: String,
    pub tmdl_table: String,
    pub warehouse_object: String,
    pub column: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemaDriftReport {
    pub tables_checked: usize,
    pub error_count: usize,
    pub warning_count: usize,
    pub findings: Vec<DriftFinding>,
}

/// Compare a TMDL semantic model against a live warehouse schema snapshot.
/// Qualifies schema.table first, skips calculated DAX tables, prefers TMDL `sourceColumn`,
/// and checks exact SQL base type families.
pub fn check_warehouse_drift(
    model: &TmdlModel,
    warehouse_tables: &[WarehouseTableSchema],
) -> SchemaDriftReport {
    let mut qualified_map: HashMap<String, &WarehouseTableSchema> = HashMap::new();
    let mut bare_map: HashMap<String, Option<&WarehouseTableSchema>> = HashMap::new();

    for wt in warehouse_tables {
        let bare_key = wt.table.to_ascii_lowercase();
        // Track ambiguity if multiple schemas share the same bare table name
        bare_map
            .entry(bare_key)
            .and_modify(|e| *e = None)
            .or_insert(Some(wt));
        if let Some(sc) = &wt.schema {
            qualified_map.insert(format!("{}.{}", sc, wt.table).to_ascii_lowercase(), wt);
        }
    }

    let mut findings = Vec::new();
    let mut tables_checked = 0usize;

    for tbl in &model.tables {
        // Skip calculated DAX tables (not backed by a warehouse table)
        if !tbl.partitions.is_empty() && tbl.partitions.iter().all(|p| p.kind == "calculated") {
            continue;
        }
        let parsed_src = tbl.partitions.first().map(parse_partition_source);
        let upstream_obj = parsed_src
            .as_ref()
            .and_then(|s| s.object_name.clone())
            .unwrap_or_else(|| tbl.name.clone());
        let upstream_schema = parsed_src
            .as_ref()
            .and_then(|s| s.database_or_schema.as_deref())
            .map(|ds| ds.rsplit('.').next().unwrap_or(ds).to_string());

        let matched = upstream_schema
            .as_deref()
            .and_then(|sc| qualified_map.get(&format!("{sc}.{upstream_obj}").to_ascii_lowercase()).copied())
            .or_else(|| bare_map.get(&upstream_obj.to_ascii_lowercase()).and_then(|o| *o))
            .or_else(|| bare_map.get(&tbl.name.to_ascii_lowercase()).and_then(|o| *o));

        let Some(wt) = matched else {
            continue;
        };
        tables_checked += 1;

        let wh_cols: HashMap<String, &WarehouseColumn> = wt
            .columns
            .iter()
            .map(|c| (c.name.to_ascii_lowercase(), c))
            .collect();

        let mut tmdl_source_cols: HashSet<String> = HashSet::new();
        for col in &tbl.columns {
            if col.expression.is_some() {
                continue;
            }
            // Prefer TMDL `sourceColumn` over display column name
            let physical_name = col.source_column.as_deref().unwrap_or(&col.name);
            let lc = physical_name.to_ascii_lowercase();
            tmdl_source_cols.insert(lc.clone());
            match wh_cols.get(&lc) {
                None => findings.push(DriftFinding {
                    severity: "error".into(),
                    code: "DRIFT_COLUMN_DROPPED".into(),
                    tmdl_table: tbl.name.clone(),
                    warehouse_object: wt.table.clone(),
                    column: physical_name.to_string(),
                    message: format!(
                        "TMDL column '{}[{}]' (source '{}') does not exist in warehouse object '{}' — next refresh will fail",
                        tbl.name, col.name, physical_name, wt.table
                    ),
                }),
                Some(wc) => {
                    if let Some(tmdl_dt) = &col.data_type {
                        if !types_compatible(tmdl_dt, &wc.data_type) {
                            findings.push(DriftFinding {
                                severity: "warning".into(),
                                code: "DRIFT_TYPE_MISMATCH".into(),
                                tmdl_table: tbl.name.clone(),
                                warehouse_object: wt.table.clone(),
                                column: physical_name.to_string(),
                                message: format!(
                                    "Type drift on '{}[{}]': TMDL expects '{}' but warehouse has '{}'",
                                    tbl.name, col.name, tmdl_dt, wc.data_type
                                ),
                            });
                        }
                    }
                }
            }
        }

        for wc in &wt.columns {
            if !tmdl_source_cols.contains(&wc.name.to_ascii_lowercase()) {
                findings.push(DriftFinding {
                    severity: "info".into(),
                    code: "DRIFT_NEW_WAREHOUSE_COLUMN".into(),
                    tmdl_table: tbl.name.clone(),
                    warehouse_object: wt.table.clone(),
                    column: wc.name.clone(),
                    message: format!(
                        "New warehouse column '{}.{}' ({}) is not yet mapped in TMDL table '{}'",
                        wt.table, wc.name, wc.data_type, tbl.name
                    ),
                });
            }
        }
    }

    let error_count = findings.iter().filter(|f| f.severity == "error").count();
    let warning_count = findings.iter().filter(|f| f.severity == "warning").count();
    SchemaDriftReport {
        tables_checked,
        error_count,
        warning_count,
        findings,
    }
}

fn normalize_sql_base_type(sql_type: &str) -> String {
    let lower = sql_type.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or(&lower).trim();
    base.split_whitespace().next().unwrap_or(base).to_string()
}

fn types_compatible(tmdl_type: &str, sql_type: &str) -> bool {
    let t = tmdl_type.to_ascii_lowercase();
    let base = normalize_sql_base_type(sql_type);
    match t.as_str() {
        "int64" => matches!(
            base.as_str(),
            "int" | "integer" | "int2" | "int4" | "int8" | "bigint" | "smallint" | "tinyint" | "long" | "short" | "byte" | "number"
        ),
        "double" | "decimal" | "currency" => matches!(
            base.as_str(),
            "decimal" | "numeric" | "number" | "float" | "float4" | "float8" | "double" | "real" | "money" | "smallmoney" | "int" | "integer" | "bigint" | "smallint" | "tinyint" | "long"
        ),
        "string" => matches!(
            base.as_str(),
            "varchar" | "nvarchar" | "char" | "nchar" | "text" | "ntext" | "string" | "clob" | "uuid" | "uniqueidentifier" | "xml" | "json" | "jsonb" | "variant" | "character"
        ),
        "boolean" => matches!(base.as_str(), "bool" | "boolean" | "bit"),
        "datetime" | "date" => matches!(
            base.as_str(),
            "date" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" | "timestamp" | "timestamptz" | "timestamp_ntz" | "timestamp_ltz" | "timestamp_tz" | "time"
        ),
        "binary" => matches!(base.as_str(), "binary" | "varbinary" | "bytea" | "blob" | "image"),
        _ => true,
    }
}

// ============================================================================
// 2. Import -> Direct Lake Migration Readiness Analyzer
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct DirectLakeBlocker {
    pub severity: String,
    pub code: String,
    pub table: String,
    pub object: String,
    pub message: String,
    pub remediation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectLakeReport {
    pub ready: bool,
    pub blocker_count: usize,
    pub warning_count: usize,
    pub total_tables: usize,
    pub blockers: Vec<DirectLakeBlocker>,
}

pub fn analyze_direct_lake_readiness(model: &TmdlModel) -> DirectLakeReport {
    let mut blockers = Vec::new();

    for tbl in &model.tables {
        if tbl.name.starts_with("LocalDateTable_") {
            blockers.push(DirectLakeBlocker {
                severity: "blocker".into(),
                code: "DL_AUTO_DATETIME".into(),
                table: tbl.name.clone(),
                object: tbl.name.clone(),
                message: "Auto Date/Time hidden calculated table is unsupported in pure Direct Lake".into(),
                remediation: "Disable Auto Date/Time and materialize a Lakehouse Delta DimDate table".into(),
            });
            continue;
        }

        for col in &tbl.columns {
            if col.expression.is_some() {
                blockers.push(DirectLakeBlocker {
                    severity: "blocker".into(),
                    code: "DL_CALCULATED_COLUMN".into(),
                    table: tbl.name.clone(),
                    object: col.name.clone(),
                    message: format!("Calculated column '{}[{}]' is not supported in Direct Lake tables", tbl.name, col.name),
                    remediation: format!("Materialize '{}' upstream in a Lakehouse Delta table or SQL view", col.name),
                });
            }
        }

        for part in &tbl.partitions {
            if part.kind == "calculated" {
                blockers.push(DirectLakeBlocker {
                    severity: "blocker".into(),
                    code: "DL_CALCULATED_TABLE".into(),
                    table: tbl.name.clone(),
                    object: part.name.clone(),
                    message: format!("Calculated DAX table '{}' cannot run in Direct Lake mode", tbl.name),
                    remediation: "Persist as a Delta table in Fabric Lakehouse via Spark/Dataflow".into(),
                });
            } else if part.kind == "m" {
                let m = &part.source;
                for (op, label) in [
                    ("Table.AddColumn", "Power Query custom column"),
                    ("Table.NestedJoin", "Power Query merge/join"),
                    ("Table.Group", "Power Query group-by"),
                    ("Table.Pivot", "Power Query pivot"),
                    ("Table.Unpivot", "Power Query unpivot"),
                    ("Value.NativeQuery", "Custom native SQL query"),
                ] {
                    if m.contains(op) {
                        blockers.push(DirectLakeBlocker {
                            severity: "warning".into(),
                            code: "DL_M_TRANSFORM".into(),
                            table: tbl.name.clone(),
                            object: part.name.clone(),
                            message: format!("M partition '{}' uses {op} ({label}) — Direct Lake reads Delta parquet directly with zero M execution", part.name),
                            remediation: "Move transformation into silver/gold Lakehouse Delta table before switching partition to Direct Lake entity mode".into(),
                        });
                    }
                }
            }
        }
    }

    for rel in &model.relationships {
        if rel
            .cross_filtering
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("bothDirections"))
        {
            blockers.push(DirectLakeBlocker {
                severity: "warning".into(),
                code: "DL_BIDI_RELATIONSHIP".into(),
                table: rel.from_table.clone(),
                object: rel.name.clone(),
                message: format!(
                    "Bi-directional relationship {}[{}] <-> {}[{}] can trigger DirectQuery fallback on Direct Lake",
                    rel.from_table, rel.from_column, rel.to_table, rel.to_column
                ),
                remediation: "Convert to single-direction relationship and use CROSSFILTER() inside specific measures if needed".into(),
            });
        }
    }

    let blocker_count = blockers.iter().filter(|b| b.severity == "blocker").count();
    let warning_count = blockers.iter().filter(|b| b.severity == "warning").count();

    DirectLakeReport {
        ready: blocker_count == 0,
        blocker_count,
        warning_count,
        total_tables: model.tables.len(),
        blockers,
    }
}

// ============================================================================
// 3. Multi-Report Workspace Fleet Governance & Metric-Drift Audit
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct FleetReportSummary {
    pub name: String,
    pub path: String,
    pub pages: usize,
    pub visuals: usize,
    pub measures: usize,
    pub bpa_score: u32,
    pub direct_lake_ready: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricDriftConflict {
    pub measure_name: String,
    pub definitions: Vec<(String, String)>, // (report_rel_path, normalized_dax_preview)
}

#[derive(Debug, Clone, Serialize)]
pub struct FleetAuditReport {
    pub root_dir: String,
    pub reports_scanned: usize,
    pub failed_reports: Vec<(String, String)>,
    pub total_pages: usize,
    pub total_visuals: usize,
    pub total_measures: usize,
    pub metric_drift_conflicts: Vec<MetricDriftConflict>,
    pub reports: Vec<FleetReportSummary>,
}

fn should_descend(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    !matches!(
        name.as_ref(),
        ".git" | "node_modules" | "target" | ".venv" | "__pycache__" | ".next" | "dist"
    )
}

pub fn audit_fleet(workspace_dir: &Path) -> Result<FleetAuditReport> {
    if workspace_dir
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("Refusing symlinked workspace root: {}", workspace_dir.display());
    }
    let canon = workspace_dir.canonicalize()?;
    let mut report_dirs: Vec<PathBuf> = Vec::new();
    let mut walked = 0usize;

    for entry in WalkDir::new(&canon)
        .follow_links(false)
        .max_depth(4)
        .into_iter()
        .filter_entry(should_descend)
        .filter_map(|e| e.ok())
    {
        walked += 1;
        if walked > MAX_FLEET_WALK_ENTRIES || report_dirs.len() >= MAX_FLEET_REPORTS {
            break;
        }
        let p = entry.path();
        if entry.file_type().is_dir()
            && p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".Report"))
            && p.join("definition").join("report.json").exists()
        {
            report_dirs.push(p.to_path_buf());
        }
    }
    report_dirs.sort();

    let mut summaries = Vec::new();
    let mut failed_reports = Vec::new();
    let mut measure_defs: BTreeMap<String, (String, Vec<(String, String, String)>)> = BTreeMap::new();
    let mut total_pages = 0usize;
    let mut total_visuals = 0usize;
    let mut total_measures = 0usize;

    for rdir in report_dirs {
        let rel = rdir
            .strip_prefix(&canon)
            .unwrap_or(&rdir)
            .to_string_lossy()
            .replace('\\', "/");
        let rep = match PbirReport::load(&rdir) {
            Ok(r) => r,
            Err(e) => {
                failed_reports.push((rel, e.to_string()));
                continue;
            }
        };
        let rname = rdir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Report")
            .trim_end_matches(".Report")
            .to_string();

        // Strictly confine sibling SemanticModel inside `canon` (prevents depth-0 parent escape)
        let model = rep
            .semantic_model_dir
            .as_deref()
            .filter(|d| d.canonicalize().map(|c| c.starts_with(&canon)).unwrap_or(false))
            .and_then(|d| TmdlModel::load(d).ok());

        let bpa = bpa_and_perf_audit(&rep, model.as_ref());
        let dl_ready = model.as_ref().map(|m| analyze_direct_lake_readiness(m).ready);

        let m_count = model
            .as_ref()
            .map(|m| m.tables.iter().map(|t| t.measures.len()).sum())
            .unwrap_or(0);
        if let Some(m) = &model {
            for tbl in &m.tables {
                for meas in &tbl.measures {
                    if meas.name.eq_ignore_ascii_case("version")
                        || meas.name.eq_ignore_ascii_case("report version")
                    {
                        continue;
                    }
                    let norm_dax = meas
                        .expression
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_ascii_lowercase();
                    let preview: String = meas.expression.trim().chars().take(120).collect();
                    let key = meas.name.to_ascii_lowercase();
                    let entry = measure_defs
                        .entry(key)
                        .or_insert_with(|| (meas.name.clone(), Vec::new()));
                    entry.1.push((rel.clone(), norm_dax, preview));
                }
            }
        }

        total_pages += rep.pages.len();
        total_visuals += rep.total_visuals();
        total_measures += m_count;
        summaries.push(FleetReportSummary {
            name: rname,
            path: rel,
            pages: rep.pages.len(),
            visuals: rep.total_visuals(),
            measures: m_count,
            bpa_score: bpa.score,
            direct_lake_ready: dl_ready,
        });
    }

    let mut conflicts = Vec::new();
    for (_key, (display_name, defs)) in measure_defs {
        let unique_norms: HashSet<&str> = defs.iter().map(|(_, n, _)| n.as_str()).collect();
        if unique_norms.len() > 1 {
            let distinct: Vec<(String, String)> = defs
                .into_iter()
                .map(|(r, _, prev)| (r, prev))
                .collect();
            conflicts.push(MetricDriftConflict {
                measure_name: display_name,
                definitions: distinct,
            });
        }
    }

    Ok(FleetAuditReport {
        root_dir: canon.file_name().and_then(|s| s.to_str()).unwrap_or(".").to_string(),
        reports_scanned: summaries.len(),
        failed_reports,
        total_pages,
        total_visuals,
        total_measures,
        metric_drift_conflicts: conflicts,
        reports: summaries,
    })
}

// ============================================================================
// 4. SQL-to-Visual Reconciliation QA Evaluator
// ============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReconciliationRule {
    pub name: String,
    pub page: String,
    pub visual_label: String,
    pub sql_value: f64,
    pub visual_value: f64,
    #[serde(default = "default_tolerance")]
    pub tolerance_pct: f64,
}

fn default_tolerance() -> f64 {
    0.01
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconciliationItemResult {
    pub name: String,
    pub page: String,
    pub visual_label: String,
    pub sql_value: f64,
    pub visual_value: f64,
    pub delta: f64,
    pub delta_pct: Option<f64>,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconciliationReport {
    pub passed: bool,
    pub total: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    pub results: Vec<ReconciliationItemResult>,
}

/// Evaluate SQL-vs-rendered-visual assertions loaded from a JSON spec file.
/// Validates finite floats, non-negative tolerance, and non-empty specs.
pub fn evaluate_reconciliation(spec_path: &Path) -> Result<ReconciliationReport> {
    let (txt, _) = read_user_file_safe(spec_path, MAX_TEXT_FILE_BYTES)?;
    let rules: Vec<ReconciliationRule> = serde_json::from_str(&txt)?;
    if rules.is_empty() {
        bail!("Reconciliation spec contains 0 rules (refusing vacuous pass)");
    }

    let mut results = Vec::with_capacity(rules.len());
    for (idx, r) in rules.into_iter().enumerate() {
        if !r.sql_value.is_finite() || !r.visual_value.is_finite() {
            bail!("Rule #{idx} '{}' has non-finite sql_value or visual_value", r.name);
        }
        if !r.tolerance_pct.is_finite() || r.tolerance_pct < 0.0 {
            bail!("Rule #{idx} '{}' has invalid tolerance_pct: {}", r.name, r.tolerance_pct);
        }
        let raw_delta = r.visual_value - r.sql_value;
        if !raw_delta.is_finite() {
            bail!("Rule #{idx} '{}' delta overflowed f64", r.name);
        }
        let (delta_pct, passed) = if r.sql_value.abs() < 1e-9 {
            let ok = raw_delta.abs() <= 1e-6;
            (if ok { Some(0.0) } else { None }, ok)
        } else {
            let pct = (raw_delta.abs() / r.sql_value.abs()) * 100.0;
            if pct.is_finite() {
                (Some(pct), pct <= r.tolerance_pct)
            } else {
                (None, false)
            }
        };
        results.push(ReconciliationItemResult {
            name: r.name,
            page: r.page,
            visual_label: r.visual_label,
            sql_value: r.sql_value,
            visual_value: r.visual_value,
            delta: raw_delta,
            delta_pct,
            passed,
        });
    }
    let passed_count = results.iter().filter(|r| r.passed).count();
    let failed_count = results.len() - passed_count;
    Ok(ReconciliationReport {
        passed: failed_count == 0,
        total: results.len(),
        passed_count,
        failed_count,
        results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdl::{TmdlColumn, TmdlPartition, TmdlTable};

    #[test]
    fn detects_warehouse_drift_and_direct_lake_blockers() {
        let model = TmdlModel {
            model_dir: PathBuf::from("Demo.SemanticModel"),
            discourage_implicit_measures: true,
            culture: None,
            relationships: vec![],
            roles: vec![],
            syntax_issues: vec![],
            tables: vec![TmdlTable {
                name: "Sales".into(),
                is_hidden: false,
                columns: vec![
                    TmdlColumn {
                        name: "Total Amount".into(),
                        table: "Sales".into(),
                        data_type: Some("decimal".into()),
                        format_string: None,
                        is_hidden: false,
                        sort_by_column: None,
                        is_available_in_mdx: None,
                        source_column: Some("Amount".into()),
                        expression: None,
                        file: "tables/Sales.tmdl".into(),
                        line: 2,
                    },
                    TmdlColumn {
                        name: "DeletedCol".into(),
                        table: "Sales".into(),
                        data_type: Some("string".into()),
                        format_string: None,
                        is_hidden: false,
                        sort_by_column: None,
                        is_available_in_mdx: None,
                        source_column: None,
                        expression: None,
                        file: "tables/Sales.tmdl".into(),
                        line: 5,
                    },
                    TmdlColumn {
                        name: "CalcFlag".into(),
                        table: "Sales".into(),
                        data_type: Some("string".into()),
                        format_string: None,
                        is_hidden: false,
                        sort_by_column: None,
                        is_available_in_mdx: None,
                        source_column: None,
                        expression: Some("IF(Sales[Amount] > 0, \"Pos\", \"Neg\")".into()),
                        file: "tables/Sales.tmdl".into(),
                        line: 8,
                    },
                ],
                measures: vec![],
                hierarchies: vec![],
                partitions: vec![TmdlPartition {
                    name: "Sales".into(),
                    table: "Sales".into(),
                    kind: "m".into(),
                    mode: Some("import".into()),
                    source: "let Source = Table.AddColumn(Prev, \"X\", each 1) in Source".into(),
                    file: "tables/Sales.tmdl".into(),
                    line: 12,
                }],
                file: PathBuf::from("tables/Sales.tmdl"),
                rel_path: "tables/Sales.tmdl".into(),
                meta: Default::default(),
            }],
        };

        let wh = vec![WarehouseTableSchema {
            table: "Sales".into(),
            schema: Some("dbo".into()),
            columns: vec![
                WarehouseColumn { name: "Amount".into(), data_type: "varchar(50)".into() },
                WarehouseColumn { name: "Region".into(), data_type: "varchar(50)".into() },
            ],
        }];

        assert!(!types_compatible("int64", "interval"));
        assert!(!types_compatible("int64", "point"));
        assert!(types_compatible("int64", "bigint"));

        let drift = check_warehouse_drift(&model, &wh);
        assert_eq!(drift.error_count, 1); // DeletedCol dropped; Total Amount matched via sourceColumn="Amount"!
        assert_eq!(drift.warning_count, 1); // Amount decimal vs varchar(50)!
        assert!(drift.findings.iter().any(|f| f.code == "DRIFT_NEW_WAREHOUSE_COLUMN"));

        let dl = analyze_direct_lake_readiness(&model);
        assert!(!dl.ready);
        assert_eq!(dl.blocker_count, 1);
        assert_eq!(dl.warning_count, 1);
    }
}
