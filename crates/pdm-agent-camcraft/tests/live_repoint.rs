//! A shop template made on another computer, against the CamCraft installed on this computer, with
//! no window (2026-12-04). The template names that computer's post and machine, and those files are
//! not on this computer. A sheet job built with this computer's shop folder names this computer's
//! copies. A job built without it still names the other computer's files, and it posts with this
//! computer's post for one run, byte for byte the same program.
//!
//! Skipped unless `PDM_LIVE_CAMCRAFT` is set, `PDM_TEST_SHOP_DIR` names a folder that holds the
//! shop post (`*.cps`), the machine (`*.mch`) and the tool library (`*.camtools`), and
//! `PDM_TEST_SHEET_DXF` names a nested sheet with STOCK and OUTLINE layers and its `.nest`
//! beside it, as a pulled nest sheet has (for the thickness). `PDM_TEST_SHEET_TOOL`
//! names the tool that cuts the parts out. `PDM_TEST_CAMCRAFT_CLI` names another camcraft-cli.
//!
//! The sheet, the allowance and the tool are test values, not shop data.
//!
//! The agent's built and posted records name the shop files by file name and project path, never by a folder on either computer.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::cam::{CamRecords, post_job, push_sheet_to_cam};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{CamEvent, Holder, MemoryServer};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod common;

fn slash(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The one file in `dir` with extension `ext`.
fn one(dir: &Path, ext: &str) -> PathBuf {
    let found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)))
        .collect();
    assert_eq!(found.len(), 1, "one .{ext} in {}: {found:?}", dir.display());
    found.into_iter().next().unwrap()
}

fn p(s: &str) -> ProjectPath {
    ProjectPath::new(s).unwrap()
}

/// A connector whose sheet template is `template`.
fn connector(state: &Path, template: &Path) -> CamCraftConnector {
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\n{cli}[connector.settings]\nstate_dir = \"{state}\"\n[connector.settings.sheet]\ntemplate = \"{template}\"\nzero = {{ x = \"max\", y = \"min\", z = \"min\" }}\nunits = \"in\"\nthrough_allowance_mm = 0.5\ncoolant = \"off\"\nhold = {{ tabs = {{ width = 0.25, height = 0.15 }}, by_size = [{{ up_to = 6, tabs = 4 }}, {{ tabs = 6 }}], vacuum_when = {{ longer_than = 18, wider_than = 6 }} }}\ncut_out = {{ ramp_angle = 3 }}\nplunge = {{ feed = 50 }}\n",
        state = slash(state),
        template = slash(template),
        cli = common::cli_line(),
    ))
    .unwrap();
    CamCraftConnector::from_config(&config.connectors[0])
}

#[test]
fn a_template_from_another_computer_builds_and_posts_with_this_computers_shop_files() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let shop_src = std::env::var_os("PDM_TEST_SHOP_DIR").map(PathBuf::from).filter(|p| p.is_dir());
    let dxf = std::env::var_os("PDM_TEST_SHEET_DXF").map(PathBuf::from).filter(|p| p.is_file());
    let (Some(shop_src), Some(dxf)) = (shop_src, dxf) else {
        eprintln!("skipped: PDM_TEST_SHOP_DIR must name a folder and PDM_TEST_SHEET_DXF a file");
        return;
    };
    let tool = std::env::var("PDM_TEST_SHEET_TOOL").expect("PDM_TEST_SHEET_TOOL names the cut-out tool");
    let (cps, mch, tools) = (one(&shop_src, "cps"), one(&shop_src, "mch"), one(&shop_src, "camtools"));

    // Two computers' local roots, each with its own Shop folder and copies of the shop files.
    let dir = tempfile::tempdir().unwrap();
    let (other, here) = (dir.path().join("OtherPC").join("Shop"), dir.path().join("ThisPC").join("Shop"));
    for shop in [&other, &here] {
        std::fs::create_dir_all(shop).unwrap();
        for f in [&cps, &mch, &tools] {
            std::fs::copy(f, shop.join(f.file_name().unwrap())).unwrap();
        }
    }
    let name = |p: &PathBuf| p.file_name().unwrap().to_owned();
    let (other_cps, other_mch) = (other.join(name(&cps)), other.join(name(&mch)));
    let (here_cps, here_mch) = (here.join(name(&cps)), here.join(name(&mch)));

    // The other computer makes the template in its own Shop folder, as the shop's template script does.
    let made = other.join("Router Sheet.camproj");
    let c = connector(&dir.path().join("state"), &made);
    let js = format!(
        "cam.call(\"add_setup\", {{ name: \"Sheet\" }});\ncam.call(\"load_machine\", {{ path: {mch} }});\ncam.call(\"set_setup_post\", {{ setup: \"Sheet\", post: {cps} }});\ncam.importTools({tools}, \"replace\");\ncam.save({out});\n({{ saved: true }})\n",
        mch = json!(slash(&other_mch)),
        cps = json!(slash(&other_cps)),
        tools = json!(slash(&other.join(name(&tools)))),
        out = json!(slash(&made)),
    );
    let run = c.programs().script(&js, &dir.path().join("scripts"), Duration::from_secs(120)).unwrap();
    assert!(run.code == Some(0) && made.is_file(), "the template script: {}", run.stderr_tail());
    // The template comes to this computer through the PDM. The other computer's files don't.
    let template = here.join("Router Sheet.camproj");
    std::fs::copy(&made, &template).unwrap();
    std::fs::remove_dir_all(dir.path().join("OtherPC")).unwrap();
    assert!(!other_cps.exists() && !other_mch.exists());

    let mut c = connector(&dir.path().join("state"), &template);
    let features = c.call(Operation::CamSheetFeatures, &json!({"dxf": slash(&dxf)})).unwrap();
    let outlines: Vec<Value> = features["chains"].as_array().unwrap().iter().filter(|c| c["role"] == "outline").map(|c| c["id"].clone()).collect();
    assert!(!outlines.is_empty(), "{features}");
    let plan = |job: &Path| json!({"dxf": slash(&dxf), "job": slash(job), "operations": [{"kind": "cut_out", "tool": tool, "chains": outlines}]});

    // Built with this computer's shop folder: the job names this computer's copies.
    let job = dir.path().join("ThisPC").join("CAM").join("Sheet 1").join("Sheet 1.camproj");
    let shop = json!({"folder": slash(&here), "dir": "Shop", "root": slash(&dir.path().join("ThisPC"))});
    let built = c.call(Operation::CamBuildSheetJob, &json!({"plan": plan(&job), "shop": shop})).unwrap();
    assert_eq!(
        built["repointed"],
        json!([
            {"what": "setup Sheet's post", "from": slash(&other_cps), "to": slash(&here_cps)},
            {"what": "the machine", "from": slash(&other_mch), "to": slash(&here_mch)},
        ]),
        "{built}"
    );
    let files = c.call(Operation::CamJobFiles, &json!({"job": slash(&job)})).unwrap();
    assert_eq!(files["posts"], json!([{"setup": "Sheet", "kind": "file", "path": slash(&here_cps)}]), "{files}");
    assert_eq!(files["machines"][0]["label"], json!(slash(&here_mch)), "{files}");
    let out = job.with_file_name("Sheet 1.sbp");
    c.call(Operation::CamPost, &json!({"job": slash(&job), "out": slash(&out)})).unwrap();
    common::keep(&out, "repoint-built-here.sbp");

    // Built without it, as on the other computer: the job names the other computer's files, which
    // are not here. It posts with this computer's post for this run, and the job is not changed.
    let elsewhere = dir.path().join("ThisPC").join("CAM").join("Sheet 2").join("Sheet 2.camproj");
    let built = c.call(Operation::CamBuildSheetJob, &json!({"plan": plan(&elsewhere)})).unwrap();
    assert_eq!(built["repointed"], json!([]), "{built}");
    let files = c.call(Operation::CamJobFiles, &json!({"job": slash(&elsewhere)})).unwrap();
    assert_eq!(files["posts"][0]["path"], json!(slash(&other_cps)), "{files}");
    let before = std::fs::read(&elsewhere).unwrap();
    let out2 = elsewhere.with_file_name("Sheet 2.sbp");
    c.call(Operation::CamPost, &json!({"job": slash(&elsewhere), "out": slash(&out2), "cps": slash(&here_cps)})).unwrap();
    common::keep(&out2, "repoint-posted-here.sbp");
    assert_eq!(std::fs::read(&elsewhere).unwrap(), before, "the post does not change the job");
    assert_eq!(std::fs::read(&out2).unwrap(), std::fs::read(&out).unwrap(), "the same program, byte for byte");

    // A post that names a file that isn't there is refused before CamCraft runs.
    let e = c.call(Operation::CamPost, &json!({"job": slash(&elsewhere), "out": slash(&out2), "cps": slash(&other_cps)})).unwrap_err().to_string();
    assert!(e.contains("isn't there"), "{e}");
}

#[test]
fn the_agent_records_a_repointed_build_and_post_with_no_local_folder() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    let shop_src = std::env::var_os("PDM_TEST_SHOP_DIR").map(PathBuf::from).filter(|p| p.is_dir());
    let dxf = std::env::var_os("PDM_TEST_SHEET_DXF").map(PathBuf::from).filter(|p| p.is_file());
    let (Some(shop_src), Some(dxf)) = (shop_src, dxf) else {
        eprintln!("skipped: PDM_TEST_SHOP_DIR must name a folder and PDM_TEST_SHEET_DXF a file");
        return;
    };
    let tool = std::env::var("PDM_TEST_SHEET_TOOL").expect("PDM_TEST_SHEET_TOOL names the cut-out tool");
    let (cps, mch, tools) = (one(&shop_src, "cps"), one(&shop_src, "mch"), one(&shop_src, "camtools"));
    let name = |f: &PathBuf| f.file_name().unwrap().to_string_lossy().into_owned();
    let (cps_name, mch_name, tools_name) = (name(&cps), name(&mch), name(&tools));

    // Two computers' local roots, each with its own Shop folder and copies of the shop files.
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("OtherPC").join("Shop");
    let root = dir.path().join("ThisPC");
    let here = root.join("Shop");
    for shop in [&other, &here] {
        std::fs::create_dir_all(shop).unwrap();
        for f in [&cps, &mch, &tools] {
            std::fs::copy(f, shop.join(f.file_name().unwrap())).unwrap();
        }
    }

    // The other computer makes the template in its own Shop folder, as the shop's template script does.
    let made = other.join("Router Sheet.camproj");
    let c = connector(&dir.path().join("state"), &made);
    let js = format!(
        "cam.call(\"add_setup\", {{ name: \"Sheet\" }});\ncam.call(\"load_machine\", {{ path: {mch} }});\ncam.call(\"set_setup_post\", {{ setup: \"Sheet\", post: {cps} }});\ncam.importTools({tools}, \"replace\");\ncam.save({out});\n({{ saved: true }})\n",
        mch = json!(slash(&other.join(&mch_name))),
        cps = json!(slash(&other.join(&cps_name))),
        tools = json!(slash(&other.join(&tools_name))),
        out = json!(slash(&made)),
    );
    let run = c.programs().script(&js, &dir.path().join("scripts"), Duration::from_secs(120)).unwrap();
    assert!(run.code == Some(0) && made.is_file(), "the template script: {}", run.stderr_tail());
    // The template comes to this computer through the PDM. The other computer's files don't.
    std::fs::copy(&made, here.join("Router Sheet.camproj")).unwrap();
    std::fs::remove_dir_all(dir.path().join("OtherPC")).unwrap();
    assert!(!other.join(&cps_name).exists() && !other.join(&mch_name).exists());

    // Project A's sheet, with its nest sidecar beside it.
    let sheet = root.join("Project A").join("Nests").join("Sheet 1.dxf");
    std::fs::create_dir_all(sheet.parent().unwrap()).unwrap();
    std::fs::copy(&dxf, &sheet).unwrap();
    let nest = dxf.with_extension("nest");
    let nest_json = dxf.with_extension("nest.json");
    if nest.is_file() {
        std::fs::copy(&nest, sheet.with_extension("nest")).unwrap();
    } else if nest_json.is_file() {
        std::fs::copy(&nest_json, sheet.with_extension("nest.json")).unwrap();
    }

    // This computer's workspace holds the shop files, the template and the sheet.
    let server = MemoryServer::new();
    let mut ws = Workspace::open(&root, &server, Holder { user: "pe".into(), host: "PC3".into() }).unwrap();
    for f in [
        format!("Shop/{cps_name}"),
        format!("Shop/{mch_name}"),
        format!("Shop/{tools_name}"),
        "Shop/Router Sheet.camproj".to_string(),
        "Project A/Nests/Sheet 1.dxf".to_string(),
    ] {
        ws.add(&p(&f)).unwrap();
    }

    let mut c = connector(&dir.path().join("state"), &here.join("Router Sheet.camproj"));
    let features = c.call(Operation::CamSheetFeatures, &json!({"dxf": slash(&sheet)})).unwrap();
    let outlines: Vec<Value> = features["chains"].as_array().unwrap().iter().filter(|c| c["role"] == "outline").map(|c| c["id"].clone()).collect();
    assert!(!outlines.is_empty(), "{features}");
    let plan = json!({"operations": [{"kind": "cut_out", "tool": tool, "chains": outlines}]});
    let connectors: Vec<Box<dyn Connector>> = vec![Box::new(c)];
    let mut reg = Registry::new(connectors);

    // Built with this computer's shop folder: the Built record names this computer's copies.
    push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &p("CAM/Sheets/Sheet 1/Sheet 1.camproj"), plan.clone(), Some(&p("Shop"))).unwrap();
    let records = CamRecords::load(&root).unwrap();
    let built = records
        .outbox
        .iter()
        .map(|o| &o.record)
        .rfind(|r| matches!(r.event, CamEvent::Built { .. }))
        .expect("the Built record");
    let w_post = format!("the template names another computer's file {cps_name} as setup Sheet's post, so the job uses this computer's copy Shop/{cps_name}");
    let w_machine = format!("the template names another computer's file {mch_name} as the machine, so the job uses this computer's copy Shop/{mch_name}");
    assert!(built.warnings.iter().any(|w| w == &w_post), "{:?}", built.warnings);
    assert!(built.warnings.iter().any(|w| w == &w_machine), "{:?}", built.warnings);

    // Built without the shop folder, so the job names the other computer's post. Posted with this computer's shop folder.
    push_sheet_to_cam(&mut ws, &mut reg, &p("CAM"), &p("Project A/Nests/Sheet 1.dxf"), &p("CAM/Sheets/Sheet 2/Sheet 2.camproj"), plan.clone(), None).unwrap();
    let outcome = post_job(&ws, &mut reg, Some(&p("Shop")), &p("CAM/Sheets/Sheet 2/Sheet 2.camproj"), &root.join("Sheet 2.sbp"), None, None).unwrap();
    assert_eq!(outcome.shop.as_ref().unwrap().repointed.len(), 1);
    common::keep(&outcome.out, "repoint-agent-posted.sbp");
    let records = CamRecords::load(&root).unwrap();
    let posted = records
        .outbox
        .iter()
        .map(|o| &o.record)
        .rfind(|r| matches!(r.event, CamEvent::Posted { .. }))
        .expect("the Posted record");
    let w_posted = format!("the job names another computer's file {cps_name}, so it was posted with this computer's copy Shop/{cps_name} v1");
    assert!(posted.warnings.iter().any(|w| w == &w_posted), "{:?}", posted.warnings);

    // The records name files by name and project path only, never by a folder on either computer.
    let foreign = dir.path().display().to_string();
    for w in built.warnings.iter().chain(posted.warnings.iter()) {
        assert!(!w.contains(&foreign) && !w.contains("OtherPC") && !w.contains(":/") && !w.contains(":\\"), "{w}");
    }
}
