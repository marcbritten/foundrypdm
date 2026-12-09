//! A new model version reaches a CamCraft job, against the CamCraft installed on this computer, with
//! no window (2026-12-05). CamCraft keeps its own copy of the model in the job and imports a linked
//! model again only in its window. So `cam_refresh_model` imports the pinned copy again, under the
//! model's own name, when the job's copy is another version, and saves the job.
//!
//! Skipped unless `PDM_LIVE_CAMCRAFT` is set and `PDM_TEST_CAM_TEMPLATE` names a CamCraft job template
//! (a setup and the tool `T1 3/8 Flat`). The cubes, the margin, the operation and its tool are test
//! values, not shop data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_camcraft::cli::CamCraftPrograms;
use pdm_agent_camcraft::connector::CamCraftConnector;
use serde_json::json;
use std::path::{Path, PathBuf};

mod common;

/// A box 40 x 40 mm and `h` mm tall, as an OBJ mesh.
fn cube(h: u32) -> String {
    format!(
        "o cube\nv 0 0 0\nv 40 0 0\nv 40 40 0\nv 0 40 0\nv 0 0 {h}\nv 40 0 {h}\nv 40 40 {h}\nv 0 40 {h}\n\
         f 1 3 2\nf 1 4 3\nf 5 6 7\nf 5 7 8\nf 1 2 6\nf 1 6 5\nf 2 3 7\nf 2 7 6\nf 3 4 8\nf 3 8 7\nf 4 1 5\nf 4 5 8\n"
    )
}

fn toml(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The CamCraft job template that `PDM_TEST_CAM_TEMPLATE` names, when it names a file.
fn template() -> Option<PathBuf> {
    let t = PathBuf::from(std::env::var_os("PDM_TEST_CAM_TEMPLATE")?);
    t.is_file().then_some(t)
}

#[test]
fn a_new_model_version_is_imported_into_the_job_with_no_window() {
    if std::env::var_os("PDM_LIVE_CAMCRAFT").is_none() {
        eprintln!("skipped: set PDM_LIVE_CAMCRAFT=1 to run against the installed CamCraft");
        return;
    }
    if CamCraftPrograms::locate(common::cli_path().as_deref(), None).version().is_err() {
        eprintln!("skipped: no camcraft-cli here");
        return;
    }
    let Some(template) = template() else {
        eprintln!("skipped: set PDM_TEST_CAM_TEMPLATE to a CamCraft job template with a setup and the tool `T1 3/8 Flat`");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model").join("cube.obj");
    std::fs::create_dir_all(model.parent().unwrap()).unwrap();
    std::fs::write(&model, cube(40)).unwrap();
    let job = dir.path().join("cube.camproj");
    let config = AgentConfig::from_toml(&format!(
        r#"[[connector]]
id = "camcraft"
kind = "camcraft"
{cli}[connector.settings]
template = "{template}"
state_dir = "{state}"
build_steps = [
  {{ tool = "fit_stock", args = {{ margin = 2 }} }},
  {{ tool = "place_setup_origin", args = {{ source = "stock_box", point = "corner" }} }},
  {{ tool = "add_operation", args = {{ kind = "face", name = "Face1", tool = "T1 3/8 Flat" }} }},
  {{ tool = "edit_tool", args = {{ name = "T1 3/8 Flat", patch = {{ rpm = 18000 }} }} }},
]
"#,
        template = toml(&template),
        state = toml(&dir.path().join("state")),
        cli = common::cli_line(),
    ))
    .unwrap();
    let mut c = CamCraftConnector::from_config(&config.connectors[0]);
    assert!(c.operations().contains(&Operation::CamRefreshModel));
    c.call(Operation::CamBuildJob, &json!({"job": toml(&job), "model": toml(&model)})).unwrap();
    let v1 = sha256_file(&model).unwrap().0;
    let linked = |c: &mut CamCraftConnector| {
        let files = c.call(Operation::CamJobFiles, &json!({"job": toml(&job)})).unwrap();
        let models = files["models"].as_array().unwrap().clone();
        let m = models.iter().find(|m| m["source"]["path"].as_str().is_some_and(|p| p.eq_ignore_ascii_case(&toml(&model)))).cloned();
        m.unwrap_or_else(|| panic!("no model linked to the pinned copy: {files}"))
    };
    assert_eq!(linked(&mut c)["source"]["sha256"], v1, "the job's copy is the file CamCraft imported");

    // The current version: the same cube, 30 mm tall, in the pinned copy's place.
    std::fs::write(&model, cube(30)).unwrap();
    let v2 = sha256_file(&model).unwrap().0;
    assert_eq!(linked(&mut c)["source"]["sha256"], v1, "with no window CamCraft keeps its old copy");

    let saved = std::fs::read(&job).unwrap();
    let r = c.call(Operation::CamRefreshModel, &json!({"job": toml(&job), "model": toml(&model), "sha256": v2})).unwrap();
    assert_eq!((r["refreshed"].as_bool(), r["from_sha256"].as_str(), r["to_sha256"].as_str()), (Some(true), Some(v1.as_str()), Some(v2.as_str())), "{r}");
    assert_ne!(std::fs::read(&job).unwrap(), saved, "the job is saved with the new copy");
    let m = linked(&mut c);
    assert_eq!(m["source"]["sha256"], v2);
    assert_eq!(m["name"], r["model"], "imported again under its own name, not as a second model");

    // Nothing to do now: the job is not saved again.
    let saved = std::fs::read(&job).unwrap();
    let r = c.call(Operation::CamRefreshModel, &json!({"job": toml(&job), "model": toml(&model), "sha256": v2})).unwrap();
    assert_eq!(r["refreshed"], false, "{r}");
    assert_eq!(std::fs::read(&job).unwrap(), saved);

    // A pinned version the file is not: refused, and the job is not changed.
    let e = c.call(Operation::CamRefreshModel, &json!({"job": toml(&job), "model": toml(&model), "sha256": "0".repeat(64)})).unwrap_err().to_string();
    assert!(e.contains("isn't the version"), "{e}");
    assert_eq!(std::fs::read(&job).unwrap(), saved);

    // It posts with the new copy.
    let out = dir.path().join("cube.sbp");
    c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&out)})).unwrap();
    assert!(out.is_file());
}
