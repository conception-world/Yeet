mod common;

use std::time::Duration;

use anyhow::Result;
use common::edge::{Plugin, Workspace, eventually, metric, start_at};
use futures_util::SinkExt;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_base_tree_does_not_stop_the_daemon_from_starting() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    ws.write(".yeet/base-tree.msgpack", b"\x00\x01garbage written by a crash");
    let started = ws.start();
    assert!(started.is_ok(), "daemon refused to start on a corrupt .yeet/base-tree.msgpack: {:?}", started.err());
    let daemon = started?;
    let plugin = daemon.plugin().await?;
    assert_eq!(plugin.files.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn truncated_base_tree_does_not_stop_the_daemon_from_starting() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1"), ("src/B.luau", "return 2")])?;
    {
        let mut d = ws.start()?;
        d.plugin().await?;
        d.kill();
    }
    let path = ws.abs(".yeet/base-tree.msgpack");
    let bytes = std::fs::read(&path)?;
    std::fs::write(&path, &bytes[..bytes.len() / 2])?;
    let started = ws.start();
    assert!(started.is_ok(), "daemon refused to start on a truncated base tree: {:?}", started.err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_script_on_disk_does_not_stop_the_daemon_from_starting() -> Result<()> {
    let ws = Workspace::new(&[
        ("src/Good.luau", b"return 'ok'"),
        ("src/Latin1.luau", b"-- caf\xe9 com a\xe7\xfacar\nreturn 1\n"),
    ])?;
    let started = ws.start();
    assert!(started.is_ok(), "one Latin-1 .luau file kept the whole daemon from starting: {:?}", started.err());
    let daemon = started?;
    let plugin = daemon.plugin().await?;
    assert!(plugin.files.contains_key("src/Good.luau"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_daemon_before_the_plugin_acks_does_not_cause_a_false_conflict_after_restart() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "local speed = 1\nreturn speed\n")])?;
    let mut daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/A.luau", b"local speed = 2\nreturn speed\n");
    plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    let studio = plugin.files.clone();
    drop(plugin);
    daemon.kill();
    let daemon = ws.start()?;
    let mut plugin = Plugin::connect(&daemon.url(), &daemon.token(), None).await?;
    plugin.wait_type("project_opened", Duration::from_secs(5)).await?;
    plugin.files = studio;
    let preview = plugin.report_snapshot().await?;
    assert_eq!(preview["entries"].as_array().map_or(0, Vec::len), 0, "Studio and disk agree, preview must be empty");
    ws.write("src/A.luau", b"local speed = 3\nreturn speed\n");
    plugin.pump(Duration::from_millis(500), Duration::from_secs(2)).await;
    let conflicts = plugin.seen("conflict_detected").len();
    assert_eq!(
        conflicts, 0,
        "a plain disk edit after the restart raised a conflict (stale base tree); plugin got {:?}",
        plugin.files.get("src/A.luau")
    );
    assert_eq!(plugin.files.get("src/A.luau").map(String::as_str), Some("local speed = 3\nreturn speed\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_daemon_mid_burst_of_studio_edits_loses_nothing_after_restart() -> Result<()> {
    let files: Vec<(String, String)> = (0..120).map(|i| (format!("src/M/F{i:03}.luau"), format!("return {i}"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let ws = Workspace::with_text(&refs)?;
    let mut daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..120 {
        plugin.edit(&format!("src/M/F{i:03}.luau"), &format!("return 'studio {i}'")).await?;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    daemon.kill();
    let written_before_kill = ws.scripts().values().filter(|c| c.contains("studio")).count();
    println!("EDGE-INFO written_before_kill={written_before_kill}/120");
    let studio = plugin.files.clone();
    drop(plugin);
    let daemon = ws.start()?;
    let mut plugin = Plugin::connect(&daemon.url(), &daemon.token(), None).await?;
    plugin.wait_type("project_opened", Duration::from_secs(5)).await?;
    plugin.files = studio.clone();
    let preview = plugin.report_snapshot().await?;
    let entries = preview["entries"].as_array().cloned().unwrap_or_default();
    let resolutions: Vec<_> = entries.iter().map(|e| json!({"path": e["path"], "action": "keep_studio"})).collect();
    plugin
        .send(json!({"type": "bulk_sync_confirm", "request_id": preview["request_id"], "resolutions": resolutions}))
        .await?;
    let done = eventually(Duration::from_secs(10), || ws.scripts() == studio).await;
    metric("crash_recovery_keep_studio", done.unwrap_or_default());
    let leftovers: Vec<String> = walkdir::WalkDir::new(ws.abs("src"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .map(|e| e.path().display().to_string())
        .collect();
    assert!(done.is_some(), "disk never matched Studio after crash recovery");
    assert!(leftovers.is_empty(), "temp files left in the project after the crash: {leftovers:?}");
    ws.write("src/M/F000.luau", b"return 'disk after recovery'");
    plugin.pump(Duration::from_millis(500), Duration::from_secs(2)).await;
    assert_eq!(plugin.seen("conflict_detected").len(), 0, "false conflict after crash recovery");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_daemon_on_the_same_folder_refuses_to_start_and_leaves_yeet_state_alone() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let first = ws.start()?;
    let mut plugin = first.plugin().await?;
    plugin.edit("src/A.luau", "return 2").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    let token = first.token();
    let base = std::fs::read(ws.abs(".yeet/base-tree.msgpack"))?;
    let session = std::fs::read(ws.abs(".yeet/session.json"))?;
    let second = start_at(ws.root(), ws.home.path(), &[], Duration::from_secs(10));
    let Err(refused) = second else {
        panic!("a second daemon started on a folder another daemon already serves");
    };
    assert!(
        format!("{refused:#}").contains("already serving"),
        "the refusal must say another daemon owns the folder: {refused:#}"
    );
    assert_eq!(first.token(), token, "the refused daemon rotated the auth token");
    assert_eq!(std::fs::read(ws.abs(".yeet/base-tree.msgpack"))?, base, "the refused daemon rewrote the base tree");
    assert_eq!(std::fs::read(ws.abs(".yeet/session.json"))?, session, "the refused daemon rewrote session.json");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_left_by_a_killed_daemon_is_taken_over() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let mut first = ws.start()?;
    let old = first.token();
    first.kill();
    assert!(ws.abs(".yeet/daemon.lock").exists(), "the lock file should outlive a killed daemon");
    let second = ws.start()?;
    assert_ne!(second.token(), old);
    let plugin = second.plugin().await?;
    assert_eq!(plugin.files.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_daemon_on_the_same_folder_does_not_lock_clients_out_of_the_first() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let first = ws.start()?;
    let token_first = first.token();
    let second = start_at(ws.root(), ws.home.path(), &[], Duration::from_secs(10));
    let token_now = first.token();
    let mut plugin = Plugin::connect(&first.url(), &token_now, None).await?;
    let reply = plugin
        .wait_for(Duration::from_secs(5), |v| v["type"] == "project_opened" || v["type"] == "auth_rejected")
        .await;
    let rejected = reply.as_ref().map_or(true, |v| v["type"] == "auth_rejected");
    assert!(
        second.is_err() || !rejected,
        "a second daemon started on the same folder (token rotated: {}) and the first daemon now rejects the token on disk: {reply:?}",
        token_first != token_now
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_daemons_on_the_same_folder_do_not_fight_over_disk_writes() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a0"), ("src/B.luau", "b0")])?;
    let first = ws.start()?;
    let mut one = first.plugin().await?;
    let second = start_at(ws.root(), ws.home.path(), &[], Duration::from_secs(10));
    let Ok(second) = second else {
        return Ok(());
    };
    let mut two = Plugin::connect(&second.url(), &second.token(), None).await?;
    two.wait_type("project_opened", Duration::from_secs(5)).await?;
    one.edit("src/A.luau", "a1 from studio one").await?;
    two.edit("src/B.luau", "b1 from studio two").await?;
    one.pump(Duration::from_millis(400), Duration::from_secs(2)).await;
    two.pump(Duration::from_millis(400), Duration::from_secs(2)).await;
    let disk = ws.scripts();
    let flip_flops = one.seen("conflict_detected").len() + two.seen("conflict_detected").len();
    assert!(
        disk.get("src/A.luau").map(String::as_str) == Some("a1 from studio one")
            && disk.get("src/B.luau").map(String::as_str) == Some("b1 from studio two")
            && flip_flops == 0,
        "two daemons on one folder: disk={disk:?} conflicts={flip_flops}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_flushes_edits_still_in_flight_and_persists_the_base() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'")])?;
    let mut daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.report_snapshot().await?;
    let (mut ext, _) = daemon.extension().await?;
    for i in 0..40 {
        plugin.create(&format!("src/New{i:02}.luau"), &format!("return {i}")).await?;
    }
    ws.write("src/A.luau", b"return 'disk edit right before shutdown'");
    ext.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type": "shutdown"}).to_string()))
        .await?;
    let began = std::time::Instant::now();
    plugin.pump(Duration::from_millis(1500), Duration::from_secs(4)).await;
    let exited = eventually(Duration::from_secs(4), || daemon.exited()).await;
    assert!(exited.is_some(), "daemon did not exit after shutdown");
    metric("shutdown_flush", began.elapsed());
    let disk = ws.scripts();
    let landed = (0..40).filter(|i| disk.get(&format!("src/New{i:02}.luau")) == Some(&format!("return {i}"))).count();
    assert_eq!(landed, 40, "only {landed}/40 Studio creates sent right before shutdown reached disk");
    let sourcemap = std::fs::read_to_string(ws.abs("sourcemap.json")).unwrap_or_default();
    assert!(sourcemap.contains("New39"), "sourcemap.json was not flushed on shutdown");
    let base = yeet_daemon::tree::load_base_tree(ws.root())?.unwrap_or_default();
    assert!(base.contains_key("src/New39.luau"), "the base tree was not persisted on shutdown");
    assert_eq!(
        base.get("src/A.luau").map(|e| e.content.as_str()),
        Some("return 'disk edit right before shutdown'"),
        "the disk edit in the watcher's debounce window was not pushed, acknowledged and persisted before exit"
    );
    Ok(())
}

