mod common;

use std::time::Duration;

use anyhow::{Result, bail};
use common::edge::{Plugin, Workspace, diff_summary, metric};
use serde_json::json;

async fn converged(plugin: &mut Plugin, ws: &Workspace, label: &str) -> Result<()> {
    let (ok, took) = plugin.converge(ws.root(), Duration::from_secs(5)).await;
    metric(label, took);
    if !ok {
        bail!("{label}: plugin never matched disk: {}", diff_summary(&plugin.files, &ws.scripts()));
    }
    Ok(())
}

fn names_in(ws: &Workspace, dir: &str) -> Vec<String> {
    std::fs::read_dir(ws.abs(dir))
        .map(|it| it.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_a_folder_on_disk_renames_every_child_in_the_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Old/A.luau", "return 'a'"),
        ("src/Old/B.server.luau", "print('b')"),
        ("src/Old/Sub/C.luau", "return 'c'"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Old"), ws.abs("src/New"))?;
    converged(&mut plugin, &ws, "folder_rename_converge").await?;
    assert_eq!(plugin.seen("file_renamed").len(), 3, "children should move as renames, not delete+create");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_folder_into_another_folder_on_disk_converges() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Feature/A.luau", "return 'a'"),
        ("src/Feature/Deep/B.luau", "return 'b'"),
        ("src/Systems/Keep.luau", "return 'k'"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Feature"), ws.abs("src/Systems/Feature"))?;
    converged(&mut plugin, &ws, "folder_move_converge").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_a_folder_then_editing_a_child_immediately_still_converges() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Old/A.luau", "return 'a'"),
        ("src/Old/B.luau", "return 'b'"),
        ("src/Old/C.luau", "return 'c'"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Old"), ws.abs("src/New"))?;
    ws.write("src/New/A.luau", b"return 'a edited right after the rename'");
    converged(&mut plugin, &ws, "folder_rename_plus_edit_converge").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_a_folder_twice_in_quick_succession_converges() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Old/A.luau", "return 'a'"), ("src/Old/B.luau", "return 'b'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Old"), ws.abs("src/New"))?;
    std::fs::rename(ws.abs("src/New"), ws.abs("src/Newer"))?;
    converged(&mut plugin, &ws, "double_folder_rename_converge").await?;
    assert_eq!(ws.scripts().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_files_between_directories_on_disk_always_arrives_as_renames() -> Result<()> {
    let files: Vec<(String, String)> = (0..10).map(|i| (format!("src/A/X{i}.luau"), format!("return 'x{i}'"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let ws = Workspace::with_text(&refs)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::create_dir_all(ws.abs("src/B"))?;
    for i in 0..10 {
        std::fs::rename(ws.abs(&format!("src/A/X{i}.luau")), ws.abs(&format!("src/B/X{i}.luau")))?;
        plugin.pump(Duration::from_millis(400), Duration::from_millis(800)).await;
    }
    converged(&mut plugin, &ws, "file_move_x10_converge").await?;
    let renames = plugin.seen("file_renamed").len();
    let recreated = plugin.seen("file_created").len();
    assert_eq!(renames, 10, "{recreated}/10 single-file moves reached Studio as delete+create instead of file_renamed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn case_only_rename_on_disk_keeps_the_file_and_updates_the_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo.luau", "return 'foo'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Foo.luau"), ws.abs("src/foo.luau"))?;
    converged(&mut plugin, &ws, "case_rename_disk_converge").await?;
    assert_eq!(names_in(&ws, "src"), vec!["foo.luau".to_owned()]);
    assert!(plugin.files.contains_key("src/foo.luau") && !plugin.files.contains_key("src/Foo.luau"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn case_only_rename_from_studio_renames_the_file_on_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo.luau", "return 'foo'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.rename("src/Foo.luau", "src/foo.luau", "return 'foo'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let names = names_in(&ws, "src");
    assert_eq!(names, vec!["foo.luau".to_owned()], "disk casing did not follow the Studio rename");
    assert_eq!(ws.read("src/foo.luau").as_deref(), Some("return 'foo'"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_siblings_differing_only_by_case_never_overwrite_each_other_on_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Keep.luau", "return 0")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/Data.luau", "return 'UPPER'").await?;
    plugin.create("src/data.luau", "return 'lower'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let disk: Vec<String> = ws.scripts().into_values().collect();
    let flagged = plugin
        .frames
        .iter()
        .any(|v| v["type"] == "name_collision" || (v["type"] == "sync_error" && v["path"].as_str().is_some_and(|p| p.eq_ignore_ascii_case("src/data.luau"))));
    let both = disk.iter().any(|c| c.contains("UPPER")) && disk.iter().any(|c| c.contains("lower"));
    assert!(both || flagged, "one of two case-colliding Studio scripts was silently overwritten on disk; disk has {disk:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn case_colliding_studio_siblings_are_never_deleted_in_studio_nor_lost_across_restart() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Keep.luau", "return 0")])?;
    let mut daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/Data.luau", "return 'UPPER'").await?;
    plugin.create("src/data.luau", "return 'lower'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let deleted_in_studio = plugin.seen_for("file_deleted", "src/Data.luau") + plugin.seen_for("file_deleted", "src/data.luau");
    let studio = plugin.files.clone();
    drop(plugin);
    daemon.kill();
    let daemon = ws.start()?;
    let mut again = daemon.plugin().await?;
    again.files = studio;
    let preview = again.report_snapshot().await?;
    let entries = preview["entries"].as_array().cloned().unwrap_or_default();
    let divergent: Vec<String> = entries.iter().map(|e| format!("{} {}", e["status"], e["path"])).collect();
    assert!(
        deleted_in_studio == 0 && divergent.is_empty(),
        "case-colliding pair: daemon deleted {deleted_in_studio} of them in Studio; after restart preview shows {divergent:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn promoting_a_module_to_init_luau_on_disk_converges() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo.luau", "return 'foo module'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::create_dir_all(ws.abs("src/Foo"))?;
    std::fs::rename(ws.abs("src/Foo.luau"), ws.abs("src/Foo/init.luau"))?;
    ws.write("src/Foo/Child.luau", b"return 'child'");
    converged(&mut plugin, &ws, "promote_disk_converge").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn demoting_init_luau_back_to_a_module_on_disk_converges() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo/init.luau", "return 'foo module'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Foo/init.luau"), ws.abs("src/Foo.luau"))?;
    std::fs::remove_dir(ws.abs("src/Foo"))?;
    converged(&mut plugin, &ws, "demote_disk_converge").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_promotion_to_init_luau_moves_the_file_on_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo.luau", "return 'foo'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.rename("src/Foo.luau", "src/Foo/init.luau", "return 'foo'").await?;
    plugin.create("src/Foo/Child.luau", "return 'child'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let disk = ws.scripts();
    assert_eq!(disk.get("src/Foo/init.luau").map(String::as_str), Some("return 'foo'"), "disk: {disk:?}");
    assert!(!disk.contains_key("src/Foo.luau"), "old module file left behind: {disk:?}");
    assert_eq!(plugin.files, disk);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_demotion_from_init_luau_moves_the_file_back_on_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo/init.luau", "return 'foo'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.rename("src/Foo/init.luau", "src/Foo.luau", "return 'foo'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let disk = ws.scripts();
    assert_eq!(disk.get("src/Foo.luau").map(String::as_str), Some("return 'foo'"), "disk: {disk:?}");
    assert!(!ws.abs("src/Foo").exists(), "empty Foo directory left behind");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_rename_moves_the_meta_json_sidecar() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Foo.luau", "return 'foo'"),
        ("src/Foo.meta.json", r#"{"attributes": {"Speed": {"type": "number", "value": 16}}}"#),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.rename("src/Foo.luau", "src/Bar.luau", "return 'foo'").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    assert!(ws.abs("src/Bar.meta.json").exists(), "sidecar did not follow the rename: {:?}", names_in(&ws, "src"));
    assert!(!ws.abs("src/Foo.meta.json").exists(), "old sidecar left behind");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_meta_json_on_disk_pushes_attributes_to_the_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Foo.luau", "return 'foo'")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/Foo.meta.json", br#"{"attributes": {"Speed": {"type": "number", "value": 32}}}"#);
    let v = plugin.wait_path("attributes_changed", "src/Foo.luau", Duration::from_secs(3)).await?;
    assert_eq!(v["attributes"]["Speed"]["value"], json!(32.0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_a_script_and_its_sidecar_on_disk_keeps_the_attributes() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/Foo.luau", "return 'foo'"),
        ("src/Foo.meta.json", r#"{"attributes": {"Speed": {"type": "number", "value": 16}}}"#),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Foo.luau"), ws.abs("src/Bar.luau"))?;
    std::fs::rename(ws.abs("src/Foo.meta.json"), ws.abs("src/Bar.meta.json"))?;
    plugin.pump(Duration::from_millis(500), Duration::from_secs(2)).await;
    let last_for_bar = plugin
        .frames
        .iter()
        .filter(|v| v["type"] == "attributes_changed" && v["path"] == "src/Bar.luau")
        .last()
        .cloned();
    let wiped = plugin
        .frames
        .iter()
        .any(|v| v["type"] == "attributes_changed" && v["path"] == "src/Foo.luau" && v["attributes"].as_object().is_some_and(|o| o.is_empty()));
    let ok = last_for_bar.as_ref().is_some_and(|v| v["attributes"]["Speed"]["value"] == json!(16.0));
    assert!(
        ok,
        "attributes lost after renaming Foo.luau+Foo.meta.json to Bar on disk (wipe sent for Foo: {wiped}); frames: {:?}",
        plugin.frames.iter().map(|v| format!("{} {}", v["type"], v["path"])).collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_echo_of_a_disk_file_rename_does_not_overwrite_a_disk_edit() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/A.luau"), ws.abs("src/B.luau"))?;
    plugin.wait_for(Duration::from_secs(3), |v| v["type"] == "file_renamed" && v["new_path"] == "src/B.luau").await?;
    ws.write("src/B.luau", b"return 'edited right after the rename'\n");
    plugin.rename("src/A.luau", "src/B.luau", "return 'a'\n").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let disk = ws.read("src/B.luau").unwrap_or_default();
    assert!(disk.contains("edited right after"), "the rename echo overwrote a disk edit: {disk:?}");
    assert!(ws.read("src/A.luau").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_echo_of_a_disk_folder_rename_does_not_overwrite_a_disk_edit() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Old/init.luau", "return 'old'\n"), ("src/Old/Child.luau", "return 'c'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::rename(ws.abs("src/Old"), ws.abs("src/New"))?;
    plugin.wait_for(Duration::from_secs(3), |v| v["type"] == "file_renamed" && v["new_path"] == "src/New/init.luau").await?;
    ws.write("src/New/init.luau", b"return 'edited right after the rename'\n");
    plugin.rename("src/Old/init.luau", "src/New/init.luau", "return 'old'\n").await?;
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let disk = ws.read("src/New/init.luau").unwrap_or_default();
    assert!(disk.contains("edited right after"), "the rename echo overwrote a disk edit: {disk:?}");
    assert!(!ws.abs("src/Old").exists(), "the echo recreated the old folder");
    Ok(())
}
