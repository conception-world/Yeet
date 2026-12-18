mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use common::edge::{Workspace, eventually, sha};
use serde_json::{Value, json};

fn backups_of(ws: &Workspace, rel: &str) -> Vec<(PathBuf, String)> {
    let root = ws.abs(".yeet/backup");
    let mut out = Vec::new();
    let Ok(stamps) = std::fs::read_dir(&root) else { return out };
    for stamp in stamps.filter_map(Result::ok) {
        let p = stamp.path().join(rel);
        if let Ok(text) = std::fs::read_to_string(&p) {
            out.push((p, text));
        }
    }
    out
}

fn audit_lines(ws: &Workspace, needle: &str) -> Vec<String> {
    std::fs::read_to_string(ws.abs(".yeet/audit.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(needle))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_delete_keeps_a_copy_of_the_file_under_yeet_backup() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'precious'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.delete("src/A.luau").await?;
    let gone = eventually(Duration::from_secs(3), || ws.read("src/A.luau").is_none()).await;
    assert!(gone.is_some(), "Studio delete never reached disk");
    let copies = backups_of(&ws, "src/A.luau");
    assert_eq!(copies.len(), 1, "expected one backup of the deleted file, found {copies:?}");
    assert_eq!(copies[0].1, "return 'precious'\n");
    let audit = audit_lines(&ws, "\"fs_delete\"");
    assert!(
        audit.iter().any(|l| l.contains(".yeet/backup/") && l.contains("src/A.luau")),
        "audit entry for the delete does not name the backup: {audit:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resolving_a_conflict_keeps_a_copy_of_the_unsynced_disk_side_it_overwrites() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/A.luau", b"disk one\r\n");
    plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    plugin
        .send(json!({"type": "file_changed", "path": "src/A.luau", "content": "studio one\n", "sha256": sha("studio one\n"), "bootstrap_diverge": true}))
        .await?;
    plugin.wait_type("conflict_detected", Duration::from_secs(3)).await?;
    let merged = "merged by user\n";
    plugin.send(json!({"type": "conflict_resolved_manual", "path": "src/A.luau", "content": merged, "sha256": sha(merged)})).await?;
    let landed = eventually(Duration::from_secs(3), || {
        ws.read("src/A.luau").is_some_and(|t| t.contains("merged by user"))
    })
    .await;
    assert!(landed.is_some(), "resolution never reached disk");
    let copies = backups_of(&ws, "src/A.luau");
    assert_eq!(copies.len(), 1, "expected one backup of the overwritten disk side, found {copies:?}");
    assert_eq!(copies[0].1, "disk one\r\n", "backup must hold the exact old bytes");
    let audit = audit_lines(&ws, "\"fs_write\"");
    assert!(audit.iter().any(|l| l.contains(".yeet/backup/")), "audit entry does not name the backup: {audit:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_studio_edit_over_an_in_sync_file_makes_no_backup() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\r\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'disk'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert!(preview.is_empty(), "{preview:?}");
    plugin.edit("src/A.luau", "return 'studio'\n").await?;
    let landed = eventually(Duration::from_secs(3), || {
        ws.read("src/A.luau").is_some_and(|t| t.contains("studio"))
    })
    .await;
    assert!(landed.is_some(), "Studio edit never reached disk");
    plugin.pump(Duration::from_millis(300), Duration::from_millis(600)).await;
    assert!(!ws.abs(".yeet/backup").exists(), "a Studio edit over an in-sync file must not back anything up");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_rename_onto_an_existing_disk_file_keeps_a_copy_of_it() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/B.luau", b"return 'precious b'\n");
    plugin.rename("src/A.luau", "src/B.luau", "return 'a'\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(1200)).await;
    let copies = backups_of(&ws, "src/B.luau");
    assert_eq!(copies.len(), 1, "the replaced file was not backed up; disk B = {:?}, found {copies:?}", ws.read("src/B.luau"));
    assert_eq!(copies[0].1, "return 'precious b'\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_folder_rename_onto_an_existing_folder_keeps_a_copy_of_the_dropped_child() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A/init.luau", "return 'a'\n"), ("src/A/Child.luau", "return 'a child'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/B/Child.luau", b"return 'precious b child'\n");
    ws.write("src/A/Child.luau", b"return 'unsynced a child'\n");
    plugin.rename("src/A/init.luau", "src/B/init.luau", "return 'a'\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(1200)).await;
    let copies = backups_of(&ws, "src/A/Child.luau");
    assert_eq!(
        copies.len(),
        1,
        "the dropped source child was not backed up; disk A/Child = {:?}, B/Child = {:?}, found {copies:?}",
        ws.read("src/A/Child.luau"),
        ws.read("src/B/Child.luau")
    );
    assert_eq!(copies[0].1, "return 'unsynced a child'\n");
    assert_eq!(ws.read("src/B/Child.luau").as_deref(), Some("return 'precious b child'\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_rename_onto_an_existing_file_keeps_a_copy_of_its_meta_sidecar() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n"), ("src/A.meta.json", "{\"attributes\":{\"From\":\"a\"}}")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/B.luau", b"return 'b'\n");
    ws.write("src/B.meta.json", b"{\"attributes\":{\"Precious\":true}}");
    plugin.rename("src/A.luau", "src/B.luau", "return 'a'\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(1200)).await;
    let copies = backups_of(&ws, "src/B.meta.json");
    assert_eq!(copies.len(), 1, "the replaced sidecar was not backed up; disk = {:?}, found {copies:?}", ws.read("src/B.meta.json"));
    assert_eq!(copies[0].1, "{\"attributes\":{\"Precious\":true}}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_folder_rename_onto_a_folder_holding_a_directory_of_the_same_name_keeps_the_child() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A/init.luau", "return 'a'\n"), ("src/A/Child.luau", "return 'a child'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/B/Child.luau/Inner.luau", b"return 'inner'\n");
    ws.write("src/A/Child.luau", b"return 'unsynced a child'\n");
    plugin.rename("src/A/init.luau", "src/B/init.luau", "return 'a'\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(1200)).await;
    let copies = backups_of(&ws, "src/A/Child.luau");
    let kept = ws.read("src/A/Child.luau").is_some();
    assert!(kept || copies.iter().any(|(_, t)| t == "return 'unsynced a child'\n"), "the source child was dropped without a backup: {copies:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn files_under_the_yeet_folder_never_reach_the_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.frames.clear();
    ws.write(".yeet/backup/2026-01-01T00-00-00.000Z/src/Foo.luau", b"return 'foo'\n");
    ws.write(".yeet/backup/2026-01-01T00-00-00.000Z/src/Foo.meta.json", br#"{"attributes": {"Speed": {"type": "number", "value": 16}}}"#);
    plugin.pump(Duration::from_millis(400), Duration::from_millis(1500)).await;
    let leaked: Vec<&Value> = plugin.frames.iter().filter(|v| v.to_string().contains(".yeet")).collect();
    assert!(leaked.is_empty(), "{leaked:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn creating_a_new_file_makes_no_backup() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'same'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/B.luau", "return 'new'\n").await?;
    let landed = eventually(Duration::from_secs(3), || ws.read("src/B.luau").is_some()).await;
    assert!(landed.is_some());
    plugin.pump(Duration::from_millis(300), Duration::from_millis(800)).await;
    assert!(backups_of(&ws, "src/B.luau").is_empty(), "creating a new file must not back anything up");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_backup_keeps_the_file_and_reports_a_sync_error() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'precious'\n"), (".yeet/backup", "not a folder")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.delete("src/A.luau").await?;
    let err = plugin
        .wait_for(Duration::from_secs(3), |v| v["type"] == "sync_error" && v["path"] == "src/A.luau")
        .await;
    assert!(err.is_ok(), "no sync_error for the delete whose backup failed");
    plugin.pump(Duration::from_millis(300), Duration::from_millis(600)).await;
    let errors: Vec<&Value> = plugin.frames.iter().filter(|v| v["type"] == "sync_error").collect();
    assert_eq!(errors.len(), 1, "one failed backup must raise one sync_error: {errors:?}");
    assert_eq!(ws.read("src/A.luau").as_deref(), Some("return 'precious'\n"), "file deleted without a backup");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_prunes_backups_older_than_seven_days_and_nothing_else() -> Result<()> {
    let ws = Workspace::with_text(&[
        ("src/A.luau", "return 1\n"),
        (".yeet/backup/2020-01-01T00-00-00.000Z/src/Old.luau", "old\n"),
        (".yeet/backup/2999-01-01T00-00-00.000Z/src/New.luau", "new\n"),
        (".yeet/backup/src/FromSyncback.luau", "syncback\n"),
    ])?;
    let _daemon = ws.start()?;
    assert!(!ws.abs(".yeet/backup/2020-01-01T00-00-00.000Z").exists(), "old backup was not pruned");
    assert!(ws.abs(".yeet/backup/2999-01-01T00-00-00.000Z/src/New.luau").exists());
    assert!(ws.abs(".yeet/backup/src/FromSyncback.luau").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn yeet_folder_ignores_itself_in_git() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n")])?;
    let _daemon = ws.start()?;
    assert_eq!(ws.read(".yeet/.gitignore").as_deref(), Some("*\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_yeet_gitignore_is_left_alone() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n"), (".yeet/.gitignore", "auth-token\n")])?;
    let _daemon = ws.start()?;
    assert_eq!(ws.read(".yeet/.gitignore").as_deref(), Some("auth-token\n"));
    Ok(())
}

fn rows(preview: &Value) -> HashMap<String, (String, Option<String>)> {
    preview["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            (
                e["path"].as_str().unwrap_or_default().to_owned(),
                (
                    e["changed_side"].as_str().unwrap_or_default().to_owned(),
                    e["suggested_action"].as_str().map(str::to_owned),
                ),
            )
        })
        .collect()
}

fn row(side: &str, action: Option<&str>) -> (String, Option<String>) {
    (side.to_owned(), action.map(str::to_owned))
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_studio_after_a_cold_boot_is_missing_the_files_not_deleting_them() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n"), ("src/B.luau", "return 'b'\n")])?;
    let mut first = ws.start()?;
    first.plugin().await?.close().await;
    first.kill();
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("unknown", Some("pull_to_studio"))), "{preview:?}");
    assert_eq!(preview.get("src/B.luau"), Some(&row("unknown", Some("pull_to_studio"))), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn base_seeded_from_disk_does_not_claim_which_side_studio_changed() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\n"), ("src/B.luau", "return 'b'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'studio'\n".into());
    plugin.files.insert("src/C.luau".into(), "return 'c'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("unknown", None)), "{preview:?}");
    assert_eq!(preview.get("src/B.luau"), Some(&row("unknown", Some("pull_to_studio"))), "{preview:?}");
    assert_eq!(preview.get("src/C.luau"), Some(&row("studio", Some("push_to_ide"))), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_studio_never_confirmed_stays_unconfirmed_across_a_restart() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\n"), ("src/B.luau", "return 'b'\n")])?;
    let mut first = ws.start()?;
    first.kill();
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'studio'\n".into());
    plugin.files.insert("src/B.luau".into(), "return 'b'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("unknown", None)), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn picking_studio_over_an_unconfirmed_base_keeps_a_copy_of_the_disk_side() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'uncommitted disk work'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'older studio'\n".into());
    let preview = plugin.report_snapshot().await?;
    plugin
        .send(json!({"type": "bulk_sync_confirm", "request_id": preview["request_id"], "resolutions": [{"path": "src/A.luau", "action": "keep_studio"}]}))
        .await?;
    let landed = eventually(Duration::from_secs(3), || ws.read("src/A.luau").as_deref() == Some("return 'older studio'\n")).await;
    assert!(landed.is_some(), "keep_studio never reached disk");
    let copies = backups_of(&ws, "src/A.luau");
    assert_eq!(copies.len(), 1, "the unconfirmed disk side was overwritten without a backup: {copies:?}");
    assert_eq!(copies[0].1, "return 'uncommitted disk work'\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_studio_once_held_and_then_lost_is_still_reported_as_changed_in_studio() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n"), ("src/B.luau", "return 'b'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let first = rows(&plugin.report_snapshot().await?);
    assert!(first.is_empty(), "{first:?}");
    plugin.files.remove("src/A.luau");
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("studio", None)), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn push_log_counts_the_plugin_that_receives_the_frame() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/A.luau", b"return 2\n");
    plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    let lines = daemon.log_lines("push_to_studio: broadcasting");
    assert!(!lines.is_empty());
    assert!(lines.iter().all(|l| l.contains("plugins_attached=1")), "{lines:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn once_a_studio_edit_lands_the_base_counts_as_confirmed() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..3 {
        let content = format!("return 'studio {i}'\n");
        plugin.edit("src/A.luau", &content).await?;
        let landed = eventually(Duration::from_secs(3), || ws.read("src/A.luau").as_deref() == Some(content.as_str())).await;
        assert!(landed.is_some(), "edit {i} never reached disk");
        plugin.pump(Duration::from_millis(200), Duration::from_millis(500)).await;
    }
    let copies = backups_of(&ws, "src/A.luau");
    assert_eq!(copies.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), vec!["return 'disk'\n"], "{copies:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_a_file_on_disk_keeps_its_base_unconfirmed() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\n"), ("src/Other.luau", "return 'o'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    std::fs::rename(ws.abs("src/A.luau"), ws.abs("src/B.luau"))?;
    plugin.wait_for(Duration::from_secs(3), |v| v["type"] == "file_renamed" && v["new_path"] == "src/B.luau").await?;
    plugin.files.clear();
    plugin.files.insert("src/B.luau".into(), "return 'studio'\n".into());
    plugin.files.insert("src/Other.luau".into(), "return 'o'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/B.luau"), Some(&row("unknown", None)), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_left_by_an_older_daemon_counts_as_unconfirmed() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\n"), ("src/B.luau", "return 'b'\n")])?;
    let mut first = ws.start()?;
    first.kill();
    std::fs::remove_file(ws.abs(".yeet/unconfirmed-base.json"))?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'studio'\n".into());
    plugin.files.insert("src/B.luau".into(), "return 'b'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("unknown", None)), "{preview:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_and_disk_agreeing_on_new_content_confirms_the_base() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'seed'\n"), ("src/B.luau", "return 'b'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/A.luau", b"return 'both'\n");
    plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    plugin.edit("src/A.luau", "return 'both'\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(1000)).await;
    let adopted = daemon.log_lines("outcome=\"adopt_base\"");
    assert!(!adopted.is_empty(), "setup did not reach AdoptBase: {:?}", daemon.log_lines("merge outcome"));
    plugin.files.clear();
    plugin.files.insert("src/A.luau".into(), "return 'studio later'\n".into());
    plugin.files.insert("src/B.luau".into(), "return 'b'\n".into());
    let preview = rows(&plugin.report_snapshot().await?);
    assert_eq!(preview.get("src/A.luau"), Some(&row("studio", Some("keep_studio"))), "{preview:?}");
    Ok(())
}
