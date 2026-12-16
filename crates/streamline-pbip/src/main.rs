mod mcp;

use anyhow::Result;
use clap::{Parser, Subcommand};
use pbip_core::edit;
use pbip_core::inspect;
use pbip_core::lint::{Severity, ValidateOptions, validate_report_with_registry};
use pbip_core::pbir::{PbirReport, VisualPosition};
use pbip_core::schema::SchemaRegistry;
use pbip_core::templates::DEFAULT_VISUAL_SCHEMA;
use pbip_core::tmdl::TmdlModel;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "streamline-pbip",
    version,
    about = "Pure-Rust Power BI PBIP/PBIR/TMDL validator, linter, editor, and MCP server"
)]
struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate a PBIP/PBIR report and sibling TMDL semantic model
    Validate {
        /// Path to .pbip file, *.Report folder, or parent directory
        path: PathBuf,
        /// Skip official Microsoft $schema JSON Schema validation
        #[arg(long)]
        no_schema: bool,
        /// Skip cross-layer PBIR -> TMDL field validation
        #[arg(long)]
        no_fields: bool,
        /// Skip layout / z-order / off-canvas checks
        #[arg(long)]
        no_layout: bool,
        /// Offline mode (use cached schemas only; never make network requests)
        #[arg(long)]
        offline: bool,
    },
    /// Inspect report overview or detailed page visuals
    Inspect {
        path: PathBuf,
        /// Optional page ID or display name
        #[arg(long)]
        page: Option<String>,
    },
    /// Move, resize, reorder z-index, or align visuals
    Layout {
        #[command(subcommand)]
        action: LayoutCmd,
    },
    /// Safe atomic PBIR mutations (title, style, textbox, page bg, create visual, recolour)
    Edit {
        #[command(subcommand)]
        action: EditCmd,
    },
    /// Atomic release version bumper (TMDL Version measure + Report Information Release Notes)
    Release {
        path: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        note: String,
        /// Scaffold the clean default Report Information page if none exists
        #[arg(long)]
        init_info_page: bool,
    },
    /// Describe valid properties from Microsoft's official PBIR JSON schema
    Schema {
        /// Optional property or definition substring filter (e.g. 'title', 'border')
        query: Option<String>,
        /// Custom Microsoft $schema URL (defaults to visualContainer 2.11.0)
        #[arg(long, default_value = DEFAULT_VISUAL_SCHEMA)]
        url: String,
        #[arg(long)]
        offline: bool,
    },
    /// Run the compact stdio JSON-RPC 2.0 MCP server
    Mcp {
        /// Optional workspace directory boundary (rejects paths outside this directory)
        #[arg(long)]
        workspace_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum LayoutCmd {
    Move {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
        #[arg(long)]
        width: Option<f64>,
        #[arg(long)]
        height: Option<f64>,
        #[arg(long)]
        z: Option<f64>,
    },
    Align {
        path: PathBuf,
        #[arg(long)]
        page: String,
        /// left|right|top|bottom|distribute_h|distribute_v
        #[arg(long)]
        mode: String,
        #[arg(required = true)]
        visuals: Vec<String>,
    },
}

#[derive(Subcommand)]
enum EditCmd {
    SetTitle {
        path: PathBuf,
        visual: String,
        title: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        hide: bool,
    },
    SetStyle {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        bg: Option<String>,
        #[arg(long)]
        border: Option<String>,
        #[arg(long)]
        radius: Option<f64>,
    },
    SetTextbox {
        path: PathBuf,
        visual: String,
        body: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        bold_colon_prefix: bool,
    },
    SetPageBg {
        path: PathBuf,
        page: String,
        hex: String,
        #[arg(long, default_value_t = 0.0)]
        transparency: f64,
    },
    CreatePage {
        path: PathBuf,
        name: String,
        #[arg(long, default_value_t = 1280.0)]
        width: f64,
        #[arg(long, default_value_t = 720.0)]
        height: f64,
        #[arg(long)]
        bg: Option<String>,
    },
    RenamePage {
        path: PathBuf,
        page: String,
        new_name: String,
    },
    CreateVisual {
        path: PathBuf,
        page: String,
        visual_type: String,
        #[arg(long, default_value_t = 24.0)]
        x: f64,
        #[arg(long, default_value_t = 96.0)]
        y: f64,
        #[arg(long, default_value_t = 1000.0)]
        z: f64,
        #[arg(long, default_value_t = 400.0)]
        width: f64,
        #[arg(long, default_value_t = 240.0)]
        height: f64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        property: Option<String>,
        #[arg(long)]
        column: bool,
        #[arg(long)]
        body: Option<String>,
    },
    Recolour {
        path: PathBuf,
        /// Pairs formatted as #OLDHEX=#NEWHEX
        #[arg(long = "map", required = true)]
        pairs: Vec<String>,
        #[arg(long)]
        role: Option<String>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Mcp { workspace_root } => {
            mcp::run_mcp_stdio(workspace_root).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Validate {
            path,
            no_schema,
            no_fields,
            no_layout,
            offline,
        } => {
            let report = PbirReport::load(&path)?;
            let (model, model_err) = match report.semantic_model_dir.as_deref() {
                Some(d) => match TmdlModel::load(d) {
                    Ok(m) => (Some(m), None),
                    Err(e) => (None, Some(e.to_string())),
                },
                None => (None, None),
            };
            let opts = ValidateOptions {
                check_schema: !no_schema,
                check_fields: !no_fields,
                check_layout: !no_layout,
                check_tmdl: true,
                check_contracts: true,
                offline,
            };
            let mut reg = if opts.check_schema {
                Some(SchemaRegistry::new(opts.offline)?)
            } else {
                None
            };
            let res = validate_report_with_registry(
                &report,
                model.as_ref(),
                model_err.as_deref(),
                &opts,
                reg.as_mut(),
            )
            .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let status = if res.valid { "VALID" } else { "INVALID" };
                println!(
                    "{status} — {} pages, {} visuals, {} bookmarks, {} TMDL tables ({} measures) | {} errors, {} warnings, {} info",
                    res.stats.pages,
                    res.stats.visuals,
                    res.stats.bookmarks,
                    res.stats.tmdl_tables,
                    res.stats.tmdl_measures,
                    res.error_count,
                    res.warning_count,
                    res.info_count,
                );
                for d in &res.diagnostics {
                    let tag = match d.severity {
                        Severity::Error => "ERROR",
                        Severity::Warning => "WARN ",
                        Severity::Info => "INFO ",
                    };
                    let loc = match (&d.line, &d.json_pointer) {
                        (Some(l), _) => format!("{}:{l}", d.file),
                        (_, Some(p)) => format!("{} ({p})", d.file),
                        _ => d.file.clone(),
                    };
                    println!("  [{tag}] {} @ {}: {}", d.code, loc, d.message);
                }
            }
            Ok(if res.valid { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::Inspect { path, page } => {
            let report = PbirReport::load(&path)?;
            if let Some(pq) = page {
                let detail = inspect::build_page_detail(&report, &pq)
                    .ok_or_else(|| anyhow::anyhow!("Page not found: {pq:?}"))?;
                println!("{}", serde_json::to_string_pretty(&detail)?);
            } else {
                let model = match report.semantic_model_dir.as_deref() {
                    Some(d) => Some(TmdlModel::load(d)?),
                    None => None,
                };
                let ov = inspect::build_overview(&report, model.as_ref());
                println!("{}", serde_json::to_string_pretty(&ov)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Layout { action } => {
            let out = match action {
                LayoutCmd::Move { path, visual, page, x, y, width, height, z } => {
                    let report = PbirReport::load(&path)?;
                    edit::move_resize_visual(&report, page.as_deref(), &visual, x, y, width, height, z)?
                }
                LayoutCmd::Align { path, page, mode, visuals } => {
                    let report = PbirReport::load(&path)?;
                    edit::align_visuals(&report, &page, &visuals, &mode)?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Edit { action } => {
            let out = match action {
                EditCmd::SetTitle { path, visual, title, page, hide } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_visual_title(&report, page.as_deref(), &visual, &title, !hide)?
                }
                EditCmd::SetStyle { path, visual, page, bg, border, radius } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_visual_style(&report, page.as_deref(), &visual, bg.as_deref(), border.as_deref(), radius)?
                }
                EditCmd::SetTextbox { path, visual, body, page, bold_colon_prefix } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_textbox_text(&report, page.as_deref(), &visual, &body, bold_colon_prefix)?
                }
                EditCmd::SetPageBg { path, page, hex, transparency } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_page_background(&report, &page, &hex, transparency)?
                }
                EditCmd::CreatePage { path, name, width, height, bg } => {
                    let report = PbirReport::load(&path)?;
                    edit::create_page(&report, &name, width, height, bg.as_deref())?
                }
                EditCmd::RenamePage { path, page, new_name } => {
                    let report = PbirReport::load(&path)?;
                    edit::rename_page(&report, &page, &new_name)?
                }
                EditCmd::CreateVisual {
                    path,
                    page,
                    visual_type,
                    x,
                    y,
                    z,
                    width,
                    height,
                    title,
                    entity,
                    property,
                    column,
                    body,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::create_visual(
                        &report,
                        &page,
                        &visual_type,
                        VisualPosition { x, y, z, width, height, tab_order: Some(0) },
                        title.as_deref(),
                        entity.as_deref(),
                        property.as_deref(),
                        !column,
                        body.as_deref(),
                    )?
                }
                EditCmd::Recolour { path, pairs, role } => {
                    let report = PbirReport::load(&path)?;
                    let mut map = HashMap::new();
                    for p in pairs {
                        let (k, v) = p
                            .split_once('=')
                            .ok_or_else(|| anyhow::anyhow!("Expected #OLD=#NEW pair, got {p:?}"))?;
                        map.insert(k.to_string(), v.to_string());
                    }
                    edit::recolour_hex(&report, &map, role.as_deref())?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Release { path, version, note, init_info_page } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            let out = edit::bump_release(&report, model.as_ref(), &version, &note, init_info_page)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Schema { query, url, offline } => {
            let mut reg = SchemaRegistry::new(offline)?;
            let desc = reg.describe(&url, query.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&desc)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}
