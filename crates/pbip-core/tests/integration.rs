use pbip_core::edit;
use pbip_core::lint::{ValidateOptions, validate_report};
use pbip_core::pbir::{PbirReport, VisualPosition};
use pbip_core::tmdl::TmdlModel;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn scaffold_synthetic_pbip(root: &Path) {
    let report = root.join("Demo.Report");
    let model = root.join("Demo.SemanticModel");
    fs::create_dir_all(report.join("definition/pages/page001/visuals/vis001")).unwrap();
    fs::create_dir_all(report.join("definition/bookmarks")).unwrap();
    fs::create_dir_all(model.join("definition/tables")).unwrap();

    fs::write(
        root.join("Demo.pbip"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/pbip/pbipProperties/1.0.0/schema.json",
  "version": "1.0",
  "artifacts": [{ "report": { "path": "Demo.Report" } }]
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition.pbir"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definitionProperties/2.0.0/schema.json",
  "version": "4.0",
  "datasetReference": { "byPath": { "path": "../Demo.SemanticModel" } }
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/report.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/report/3.3.0/schema.json",
  "themeCollection": { "baseTheme": { "name": "CY24SU10", "reportVersionAtImport": "5.59", "type": "SharedResources" } }
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/pages.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/pagesMetadata/1.1.0/schema.json",
  "pageOrder": ["page001"],
  "activePageName": "page001"
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/page001/page.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/page/2.1.0/schema.json",
  "name": "page001",
  "displayName": "Executive Summary",
  "displayOption": "FitToPage",
  "width": 1280,
  "height": 720
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/page001/visuals/vis001/visual.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json",
  "name": "vis001",
  "position": { "x": 24, "y": 96, "z": 1000, "width": 300, "height": 140, "tabOrder": 0 },
  "visual": {
    "visualType": "cardVisual",
    "query": {
      "queryState": {
        "Data": {
          "projections": [{
            "field": {
              "Measure": {
                "Expression": { "SourceRef": { "Entity": "Sales" } },
                "Property": "Net Revenue"
              }
            },
            "queryRef": "Sales.Net Revenue"
          }]
        }
      }
    },
    "visualContainerObjects": {
      "title": [{
        "properties": {
          "show": { "expr": { "Literal": { "Value": "true" } } },
          "text": { "expr": { "Literal": { "Value": "'Net Revenue'" } } }
        }
      }]
    }
  }
}"#,
    )
    .unwrap();

    fs::write(
        model.join("definition/tables/Sales.tmdl"),
        "table Sales\r\n\tcolumn Amount\r\n\t\tdataType: double\r\n\tmeasure 'Net Revenue' = SUM(Sales[Amount])\r\n\t\tformatString: $#,0\r\n\tmeasure Version = \"v1.0.0\"\r\n",
    )
    .unwrap();
}

#[tokio::test]
async fn end_to_end_validate_edit_and_release_flow() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();

    let opts = ValidateOptions {
        check_schema: false, // offline unit test
        ..ValidateOptions::default()
    };
    let res = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res.valid, "diagnostics: {:?}", res.diagnostics);
    assert!(!res.stats.has_info_page);

    // 1. Release without --init-info-page explicitly reports no Report Info page
    let rel1 = edit::bump_release(&report, Some(&model), "1.1.0", "Initial metrics", false).unwrap();
    assert!(!rel1.info_page_found);
    assert!(!rel1.info_page_created);
    assert!(rel1.tmdl_version_updated);
    assert!(rel1.message.contains("No Report Information page found"));

    // 2. Release with --init-info-page scaffolds default Report Information page
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let rel2 = edit::bump_release(&report, Some(&model), "1.2.0", "Added info page", true).unwrap();
    assert!(rel2.info_page_created);
    assert!(rel2.release_notes_updated);

    // 3. Reload and verify has_info_page = true and still valid
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let res2 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res2.valid, "diagnostics: {:?}", res2.diagnostics);
    assert!(res2.stats.has_info_page);
    assert_eq!(report.pages.len(), 2);

    // 4. Create a slicer + an overlapping higher-z shape -> must trigger Z_ORDER_OCCLUSION!
    let slicer = edit::create_visual(
        &report,
        "Executive Summary",
        "slicer",
        VisualPosition { x: 400.0, y: 100.0, z: 500.0, width: 200.0, height: 60.0, tab_order: Some(1) },
        Some("Year"),
        Some("Sales"),
        Some("Amount"),
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let _cover = edit::create_visual(
        &report,
        "Executive Summary",
        "shape",
        VisualPosition { x: 390.0, y: 90.0, z: 5000.0, width: 240.0, height: 80.0, tab_order: Some(2) },
        None,
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let res3 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(!res3.valid);
    assert!(res3.diagnostics.iter().any(|d| d.code == "Z_ORDER_OCCLUSION"));

    // 5. Fix z-order by lifting slicer above shape -> valid again!
    edit::move_resize_visual(&report, Some("Executive Summary"), slicer.created_id.as_deref().unwrap(), None, None, None, None, Some(6000.0)).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let res4 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res4.valid, "diagnostics: {:?}", res4.diagnostics);

    // 6. Test solid page background + role-aware recolour
    edit::set_page_background(&report, "Executive Summary", "#F8FAFC", 0.0).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let mut cmap = HashMap::new();
    cmap.insert("#F8FAFC".into(), "#EFF6FF".into());
    let rec = edit::recolour_hex(&report, &cmap, None).unwrap();
    assert!(!rec.modified_files.is_empty());
}
