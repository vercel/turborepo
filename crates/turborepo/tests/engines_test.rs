#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod common;

use std::fs;

use common::{run_turbo, setup};

fn set_engines(dir: &std::path::Path, node_version: &str) {
    let pkg_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["engines"] = serde_json::json!({ "node": node_version });
    fs::write(
        &pkg_path,
        serde_json::to_string_pretty(&pkg).unwrap() + "\n",
    )
    .unwrap();
}

fn set_dev_engines_runtime(dir: &std::path::Path, node_version: &str) {
    let pkg_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["devEngines"] = serde_json::json!({
        "runtime": { "name": "node", "version": node_version, "onFail": "download" }
    });
    fs::write(
        &pkg_path,
        serde_json::to_string_pretty(&pkg).unwrap() + "\n",
    )
    .unwrap();
}

#[test]
fn test_engines_affect_hash() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    // Set engines to >=12
    set_engines(tempdir.path(), ">=12");

    let output1 = run_turbo(tempdir.path(), &["build", "--dry=json", "--filter=my-app"]);
    let json1: serde_json::Value = serde_json::from_slice(&output1.stdout).unwrap();
    let hash1 = json1["tasks"].as_array().unwrap().last().unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_string();

    // Change engines to >=16
    set_engines(tempdir.path(), ">=16");

    let output2 = run_turbo(tempdir.path(), &["build", "--dry=json", "--filter=my-app"]);
    let json2: serde_json::Value = serde_json::from_slice(&output2.stdout).unwrap();
    let hash2 = json2["tasks"].as_array().unwrap().last().unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ne!(hash1, hash2, "hash should change when engines change");
}

#[test]
fn test_engines_in_global_cache_inputs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    set_engines(tempdir.path(), ">=16");

    let output = run_turbo(tempdir.path(), &["build", "--dry=json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    let engines = &json["globalCacheInputs"]["engines"];
    assert_eq!(
        engines,
        &serde_json::json!({ "node": ">=16" }),
        "engines should appear in global cache inputs"
    );
}

#[test]
fn test_dev_engines_runtime_affects_hash() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    set_dev_engines_runtime(tempdir.path(), "24.11.0");

    let output1 = run_turbo(tempdir.path(), &["build", "--dry=json", "--filter=my-app"]);
    let json1: serde_json::Value = serde_json::from_slice(&output1.stdout).unwrap();
    let hash1 = json1["tasks"].as_array().unwrap().last().unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_string();

    set_dev_engines_runtime(tempdir.path(), "24.12.0");

    let output2 = run_turbo(tempdir.path(), &["build", "--dry=json", "--filter=my-app"]);
    let json2: serde_json::Value = serde_json::from_slice(&output2.stdout).unwrap();
    let hash2 = json2["tasks"].as_array().unwrap().last().unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ne!(
        hash1, hash2,
        "hash should change when devEngines.runtime changes"
    );
}

#[test]
fn test_dev_engines_runtime_in_global_cache_inputs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    set_dev_engines_runtime(tempdir.path(), "24.11.0");

    let output = run_turbo(tempdir.path(), &["build", "--dry=json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    let engines = &json["globalCacheInputs"]["engines"];
    assert_eq!(
        engines,
        &serde_json::json!({ "devEngines.runtime": "node@24.11.0" }),
        "devEngines.runtime should appear in global cache inputs"
    );
}
