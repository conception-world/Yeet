mod common;

use std::time::Duration;

use anyhow::Result;
use common::edge::{Daemon, Plugin, Workspace, eventually};

async fn studio_with(daemon: &Daemon, files: &[(&str, &str)]) -> Result<Plugin> {
    let mut plugin = daemon.plugin().await?;
    plugin.files = files.iter().map(|(p, c)| ((*p).to_owned(), (*c).to_owned())).collect();
    Ok(plugin)
}

fn created_paths(plugin: &Plugin) -> Vec<String> {
    plugin
        .frames
        .iter()
        .filter(|v| matches!(v["type"].as_str(), Some("file_created" | "file_changed" | "file_renamed")))
        .filter_map(|v| v["path"].as_str().or(v["new_path"].as_str()).map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn escaped_name_comes_back_under_its_studio_name_after_a_branch_round_trip() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/Gun: AK47.luau", "return 'gun'\n").await?;
    let written = eventually(Duration::from_secs(3), || ws.read("src/Gun_ AK47.luau").is_some()).await;
    assert!(written.is_some(), "escaped file never reached disk");
    plugin.pump(Duration::from_millis(300), Duration::from_millis(800)).await;

    std::fs::remove_file(ws.abs("src/Gun_ AK47.luau"))?;
    plugin.wait_path("file_deleted", "src/Gun: AK47.luau", Duration::from_secs(3)).await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1200)).await;

    ws.write("src/Gun_ AK47.luau", b"return 'gun'\n");
    plugin.pump(Duration::from_millis(400), Duration::from_secs(2)).await;
    let seen = created_paths(&plugin);
    assert!(seen.iter().any(|p| p == "src/Gun: AK47.luau"), "script did not come back under its Studio name: {seen:?}");
    assert!(!seen.iter().any(|p| p == "src/Gun_ AK47.luau"), "Studio got a renamed duplicate: {seen:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_clone_pairs_escaped_disk_names_with_the_studio_scripts_they_came_from() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/_CON.luau", "return 'con'\n"),
        ("src/Gun_ AK47.luau", "return 'gun'\n"),
        ("src/Data.luau", "return 'upper'\n"),
        ("src/data_1.luau", "return 'lower'\n"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = studio_with(&daemon, &[
        ("src/CON.luau", "return 'con'\n"),
        ("src/Gun: AK47.luau", "return 'gun'\n"),
        ("src/Data.luau", "return 'upper'\n"),
        ("src/data.luau", "return 'lower'\n"),
    ])
    .await?;
    let preview = plugin.report_snapshot().await?;
    let rows: Vec<String> = preview["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| format!("{} {}", e["status"], e["path"]))
        .collect();
    assert!(rows.is_empty(), "every escaped disk name should pair with its Studio script: {rows:?}");

    plugin.edit("src/CON.luau", "return 'con edited'\n").await?;
    let landed = eventually(Duration::from_secs(3), || ws.read("src/_CON.luau").as_deref() == Some("return 'con edited'\n")).await;
    assert!(landed.is_some(), "Studio edit did not reach the paired file; src: {:?}", ws.scripts().keys().collect::<Vec<_>>());
    assert!(ws.read("src/_CON_1.luau").is_none(), "a second disk file was created for CON");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ambiguous_collision_suffixes_are_surfaced_not_auto_created() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Data.luau", "return 'upper'\n"),
        ("src/data_1.luau", "return 'one'\n"),
        ("src/data_2.luau", "return 'two'\n"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = studio_with(&daemon, &[
        ("src/Data.luau", "return 'upper'\n"),
        ("src/data.luau", "return 'x'\n"),
        ("src/DATA.luau", "return 'y'\n"),
    ])
    .await?;
    let preview = plugin.report_snapshot().await?;
    let entries = preview["entries"].as_array().cloned().unwrap_or_default();
    assert_eq!(entries.len(), 4, "{entries:?}");
    for e in &entries {
        assert!(e["suggested_action"].is_null(), "an ambiguous escaped name must not be auto-resolved: {e}");
        assert_eq!(e["changed_side"], "unknown", "{e}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pulled_escaped_name_pairs_with_the_unpaired_studio_script_instead_of_duplicating_it() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n")])?;
    let daemon = ws.start()?;
    let mut plugin = studio_with(&daemon, &[("src/A.luau", "return 1\n"), ("src/Gun: AK47.luau", "return 'gun'\n")]).await?;
    plugin.report_snapshot().await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(800)).await;
    plugin.frames.clear();

    ws.write("src/Gun_ AK47.luau", b"return 'gun from the branch'\n");
    plugin.pump(Duration::from_millis(400), Duration::from_secs(2)).await;
    let seen = created_paths(&plugin);
    assert!(!seen.iter().any(|p| p == "src/Gun_ AK47.luau"), "Studio got a duplicate of Gun: AK47: {seen:?}");
    let conflict = plugin.frames.iter().any(|v| {
        v["type"] == "conflict_detected"
            && v["conflicts"].as_array().is_some_and(|c| c.iter().any(|c| c["path"] == "src/Gun: AK47.luau"))
    });
    assert!(conflict, "the paired script should surface as a conflict: {:?}", plugin.frames);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn names_that_differ_only_in_case_are_not_paired_as_escapes() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n"), ("src/Stringutil.luau", "return 'branch'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = studio_with(&daemon, &[("src/A.luau", "return 1\n"), ("src/StringUtil.luau", "return 'place'\n")]).await?;
    let preview = plugin.report_snapshot().await?;
    let paths: Vec<&str> = preview["entries"].as_array().into_iter().flatten().filter_map(|e| e["path"].as_str()).collect();
    assert!(paths.contains(&"src/Stringutil.luau") && paths.contains(&"src/StringUtil.luau"), "{paths:?}");
    Ok(())
}
