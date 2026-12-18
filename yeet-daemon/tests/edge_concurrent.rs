mod common;

use std::time::{Duration, Instant};

use anyhow::Result;
use common::edge::{Plugin, Workspace, diff_summary, eventually, metric, sha};
use serde_json::json;

const SETTLE: Duration = Duration::from_millis(1500);

#[tokio::test(flavor = "multi_thread")]
async fn disk_edit_racing_a_plugin_edit_inside_the_debounce_window_is_never_silently_overwritten() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "local x = 0\nreturn x\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    ws.write("src/A.luau", b"local x = 1 -- from VS Code\nreturn x\n");
    plugin.edit("src/A.luau", "local x = 2 -- from Studio\nreturn x\n").await?;
    plugin.pump(Duration::from_millis(400), SETTLE).await;
    let disk = ws.read("src/A.luau").unwrap_or_default();
    let conflict = !plugin.seen("conflict_detected").is_empty();
    assert!(
        conflict || disk.contains("from VS Code"),
        "VS Code edit was silently overwritten by a concurrent Studio edit; disk now {disk:?}, no conflict_detected"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_conflict_resolution_does_not_overwrite_a_disk_edit_made_inside_the_debounce_window() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/A.luau", b"disk one\n");
    plugin.send(json!({"type": "file_changed", "path": "src/A.luau", "content": "studio one\n", "sha256": sha("studio one\n"), "bootstrap_diverge": true})).await?;
    plugin.wait_type("conflict_detected", Duration::from_secs(3)).await?;
    plugin.pump(Duration::from_millis(300), Duration::from_millis(600)).await;
    ws.write("src/A.luau", b"disk two, typed while the resolver was open\n");
    let merged = "merged by user\n";
    plugin.send(json!({"type": "conflict_resolved_manual", "path": "src/A.luau", "content": merged, "sha256": sha(merged)})).await?;
    plugin.pump(Duration::from_millis(400), SETTLE).await;
    let disk = ws.read("src/A.luau").unwrap_or_default();
    let reconflict = plugin.seen("conflict_detected").len() > 1;
    assert!(
        reconflict || disk.contains("disk two"),
        "disk edit made while the conflict dialog was open was overwritten by the resolution; disk={disk:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_edit_during_an_open_conflict_refreshes_the_conflict_view() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/A.luau", b"disk one\n");
    tokio::time::sleep(Duration::from_millis(400)).await;
    plugin.send(json!({"type": "file_changed", "path": "src/A.luau", "content": "studio one\n", "sha256": sha("studio one\n"), "bootstrap_diverge": true})).await?;
    plugin.wait_type("conflict_detected", Duration::from_secs(3)).await?;
    ws.write("src/A.luau", b"disk two\n");
    let refreshed = plugin
        .wait_for(Duration::from_secs(3), |v| {
            v["type"] == "conflict_detected" && v["conflicts"][0]["fs_content"] == "disk two\n"
        })
        .await;
    assert!(refreshed.is_ok(), "conflict view was not refreshed after a disk edit: {refreshed:?}");
    let merged = "merged\n";
    plugin.send(json!({"type": "conflict_resolved_manual", "path": "src/A.luau", "content": merged, "sha256": sha(merged)})).await?;
    plugin.pump(Duration::from_millis(300), SETTLE).await;
    assert_eq!(ws.read("src/A.luau").as_deref(), Some(merged));
    ws.write("src/A.luau", b"after resolution\n");
    let after = plugin.wait_for(Duration::from_secs(3), |v| v["type"] == "file_changed" && v["content"] == "after resolution\n").await;
    assert!(after.is_ok(), "path stayed frozen after the conflict was resolved: {after:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_edit_during_an_open_conflict_is_kept_in_the_conflict_view() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/A.luau", b"disk one\n");
    tokio::time::sleep(Duration::from_millis(400)).await;
    plugin.send(json!({"type": "file_changed", "path": "src/A.luau", "content": "studio one\n", "sha256": sha("studio one\n"), "bootstrap_diverge": true})).await?;
    plugin.wait_type("conflict_detected", Duration::from_secs(3)).await?;
    plugin.edit("src/A.luau", "studio two\n").await?;
    let refreshed = plugin
        .wait_for(Duration::from_secs(3), |v| {
            v["type"] == "conflict_detected" && v["conflicts"][0]["studio_content"] == "studio two\n"
        })
        .await;
    assert!(refreshed.is_ok(), "Studio edit during an open conflict vanished from the conflict view: {refreshed:?}");
    assert_eq!(ws.read("src/A.luau").as_deref(), Some("disk one\n"), "disk must stay frozen while the conflict is open");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_does_not_replay_frames_the_plugin_already_received_live() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "v0\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/A.luau", b"v1 from disk\n");
    plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    plugin.edit("src/A.luau", "v2 typed in Studio\n").await?;
    eventually(Duration::from_secs(3), || ws.read("src/A.luau").as_deref() == Some("v2 typed in Studio\n")).await;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    let session = plugin.session.clone();
    let mut studio = plugin.files.clone();
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = Plugin::connect(&daemon.url(), &daemon.token(), Some(&session)).await?;
    again.files = std::mem::take(&mut studio);
    let resumed = again.wait_type("resumed", Duration::from_secs(3)).await?;
    again.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    assert_eq!(
        again.files.get("src/A.luau").map(String::as_str),
        Some("v2 typed in Studio\n"),
        "resume replayed {} stale frame(s) and rolled Studio back to an old version (disk has {:?})",
        resumed["replayed"],
        ws.read("src/A.luau")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn long_session_with_over_1000_broadcasts_keeps_the_session_resumable() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "0")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..60 {
        let files: Vec<(String, String)> = (0..20).map(|j| (format!("src/Batch/F{j:02}.luau"), format!("return {i}"))).collect();
        for (p, c) in &files {
            ws.write(p, c.as_bytes());
        }
        plugin.pump(Duration::from_millis(250), Duration::from_secs(3)).await;
    }
    let live = plugin.seen("file_changed").len() + plugin.seen("file_created").len();
    let session = plugin.session.clone();
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = Plugin::connect(&daemon.url(), &daemon.token(), Some(&session)).await?;
    let first = again.wait_for(Duration::from_secs(10), |v| v["type"] == "resumed" || v["type"] == "project_opened").await?;
    println!("EDGE-INFO live_broadcasts={live}");
    assert_eq!(
        first["type"], "resumed",
        "after {live} live broadcasts with the plugin connected, a reconnect fell back to a full bootstrap"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn burst_of_600_studio_creates_all_reach_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/Seed.luau", "seed")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let t = Instant::now();
    for i in 0..600 {
        plugin.create(&format!("src/Bulk/Item{i:04}.luau"), &format!("return {i}")).await?;
    }
    let all = eventually(Duration::from_secs(20), || {
        (0..600).all(|i| ws.abs(&format!("src/Bulk/Item{i:04}.luau")).exists())
    })
    .await;
    let present = (0..600).filter(|i| ws.abs(&format!("src/Bulk/Item{i:04}.luau")).exists()).count();
    if all.is_some() {
        metric("burst_600_creates_to_disk", t.elapsed());
    }
    let dropped = daemon.log_lines("rate limit exceeded").len();
    assert_eq!(present, 600, "only {present}/600 Studio creates reached disk; daemon dropped {dropped} frame(s) to the rate limiter");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_edit_sent_right_after_acking_a_300_file_checkout_is_not_dropped() -> Result<()> {
    let files: Vec<(String, String)> = (0..300).map(|i| (format!("src/Many/F{i:03}.luau"), format!("return {i}"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let ws = Workspace::with_text(&refs)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for (p, _) in &files {
        ws.write(p, format!("return 'changed {p}'").as_bytes());
    }
    let t = Instant::now();
    while plugin.seen("file_changed").len() < 300 && t.elapsed() < Duration::from_secs(20) {
        plugin.recv(Duration::from_secs(2)).await;
    }
    metric("disk_300_changes_all_pushed", t.elapsed());
    plugin.edit("src/Many/F000.luau", "return 'typed in Studio right after the checkout'").await?;
    let landed = eventually(Duration::from_secs(3), || {
        ws.read("src/Many/F000.luau").as_deref() == Some("return 'typed in Studio right after the checkout'")
    })
    .await;
    let dropped = daemon.log_lines("rate limit exceeded").len();
    assert!(
        landed.is_some() && dropped == 0,
        "Studio edit landed={landed:?}; the daemon silently dropped {dropped} plugin frame(s) (file_applied acks / edits) to its 100 frames/s rate limiter"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_edit_is_not_echoed_back_to_the_same_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    let before = plugin.frames.len();
    plugin.edit("src/A.luau", "studio edit").await?;
    plugin.create("src/New.luau", "brand new").await?;
    plugin.pump(Duration::from_millis(800), Duration::from_secs(2)).await;
    let echoes: Vec<_> = plugin.frames[before..]
        .iter()
        .filter(|v| v["type"] != "pong")
        .cloned()
        .collect();
    assert!(echoes.is_empty(), "daemon echoed the plugin's own change back: {echoes:?}");
    assert_eq!(ws.read("src/A.luau").as_deref(), Some("studio edit"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rewriting_every_file_with_identical_bytes_sends_nothing_to_the_plugin() -> Result<()> {
    let files: Vec<(String, String)> = (0..200).map(|i| (format!("src/Same/F{i:03}.luau"), format!("return {i}\r\n"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let ws = Workspace::with_text(&refs)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    let before = plugin.frames.len();
    for (p, c) in &files {
        ws.write(p, c.as_bytes());
    }
    plugin.pump(Duration::from_millis(800), Duration::from_secs(3)).await;
    let noise: Vec<_> = plugin.frames[before..].iter().map(|v| v["type"].clone()).collect();
    assert!(noise.is_empty(), "same-content rewrite produced {} frame(s): {:?}", noise.len(), noise.iter().take(5).collect::<Vec<_>>());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_plugins_on_one_daemon_both_converge_to_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a0"), ("src/B.luau", "b0")])?;
    let daemon = ws.start()?;
    let mut one = daemon.plugin().await?;
    let mut two = daemon.plugin().await?;
    one.edit("src/A.luau", "a1 from studio one").await?;
    two.edit("src/B.luau", "b1 from studio two").await?;
    ws.write("src/C.luau", b"c from disk");
    one.converge(ws.root(), Duration::from_secs(3)).await;
    two.converge(ws.root(), Duration::from_secs(3)).await;
    let disk = ws.scripts();
    assert_eq!(disk.get("src/A.luau").map(String::as_str), Some("a1 from studio one"));
    assert_eq!(disk.get("src/B.luau").map(String::as_str), Some("b1 from studio two"));
    assert!(
        one.files == disk && two.files == disk,
        "studio one: {} | studio two: {}",
        diff_summary(&one.files, &disk),
        diff_summary(&two.files, &disk)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_studio_connecting_does_not_force_the_first_into_a_full_rebootstrap() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a0")])?;
    let daemon = ws.start()?;
    let one = daemon.plugin().await?;
    let session_one = one.session.clone();
    let _two = daemon.plugin().await?;
    drop(one);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut back = Plugin::connect(&daemon.url(), &daemon.token(), Some(&session_one)).await?;
    let first = back.wait_for(Duration::from_secs(5), |v| v["type"] == "resumed" || v["type"] == "project_opened").await?;
    assert_eq!(first["type"], "resumed", "studio one lost its resumable session because studio two connected");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_studio_snapshot_report_does_not_wipe_the_first_studios_tree() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a0"), ("src/B.luau", "b0")])?;
    let daemon = ws.start()?;
    let mut one = daemon.plugin().await?;
    one.report_snapshot().await?;
    let mut two = daemon.plugin().await?;
    two.files.retain(|k, _| k == "src/A.luau");
    two.report_snapshot().await?;
    one.edit("src/B.luau", "b1 edited in studio one").await?;
    one.pump(Duration::from_millis(400), SETTLE).await;
    let disk = ws.read("src/B.luau");
    assert_eq!(
        disk.as_deref(),
        Some("b1 edited in studio one"),
        "edit from studio one was not written after studio two reported a partial snapshot; conflicts={:?}",
        one.seen("conflict_detected").len()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_hello_snapshot_carrying_an_offline_studio_edit_reaches_disk() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "a0")])?;
    let daemon = ws.start()?;
    let plugin = daemon.plugin().await?;
    let session = plugin.session.clone();
    let mut snapshot_files = plugin.files.clone();
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(200)).await;
    snapshot_files.insert("src/A.luau".into(), "a1 typed while offline".into());
    let snapshot: Vec<_> = snapshot_files
        .iter()
        .map(|(p, c)| json!({"path": p, "kind": "module_script", "content": c, "sha256": sha(c)}))
        .collect();
    let mut again = Plugin::connect_with(&daemon.url(), &daemon.token(), Some(&session), snapshot).await?;
    again.wait_for(Duration::from_secs(3), |v| v["type"] == "resumed" || v["type"] == "project_opened").await?;
    again.pump(Duration::from_millis(300), SETTLE).await;
    let disk = ws.read("src/A.luau");
    let conflict = !again.seen("conflict_detected").is_empty();
    assert!(
        conflict || disk.as_deref() == Some("a1 typed while offline"),
        "offline Studio edit in the resume hello was ignored; disk={disk:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_revert_before_the_plugin_acks_the_previous_push_still_reaches_the_plugin() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "v0\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    ws.write("src/A.luau", b"v1\n");
    let push = plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await?;
    ws.write("src/A.luau", b"v0\n");
    plugin.pump(Duration::from_millis(600), Duration::from_secs(1)).await;
    plugin.send(json!({"type": "file_applied", "path": "src/A.luau", "sha256": push["sha256"]})).await?;
    plugin.ack = true;
    plugin.pump(Duration::from_millis(800), Duration::from_secs(2)).await;
    assert_eq!(
        plugin.files.get("src/A.luau").map(String::as_str),
        Some("v0\n"),
        "Studio kept v1 although disk went back to v0 while the v1 apply was unacknowledged"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_delete_then_recreate_inside_the_apply_ack_window_keeps_the_script_in_studio() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'a'\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.ack = false;
    std::fs::remove_file(ws.abs("src/A.luau"))?;
    plugin.wait_path("file_deleted", "src/A.luau", Duration::from_secs(3)).await?;
    ws.write("src/A.luau", b"return 'a'\n");
    plugin.pump(Duration::from_millis(600), Duration::from_secs(1)).await;
    plugin.send(json!({"type": "file_applied", "path": "src/A.luau", "sha256": ""})).await?;
    plugin.ack = true;
    plugin.pump(Duration::from_millis(800), Duration::from_secs(2)).await;
    assert!(
        plugin.files.contains_key("src/A.luau"),
        "script is on disk but was left deleted in Studio (recreated before the delete was acknowledged)"
    );
    Ok(())
}

async fn form_conflict(plugin: &mut Plugin, ws: &Workspace) -> Result<()> {
    ws.write("src/A.luau", b"disk one\n");
    tokio::time::sleep(Duration::from_millis(400)).await;
    plugin.send(json!({"type": "file_changed", "path": "src/A.luau", "content": "studio one\n", "sha256": sha("studio one\n"), "bootstrap_diverge": true})).await?;
    plugin.wait_type("conflict_detected", Duration::from_secs(3)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn open_conflict_is_sent_again_on_a_new_handshake() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    form_conflict(&mut plugin, &ws).await?;
    plugin.close().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = Plugin::connect(&daemon.url(), &daemon.token(), None).await?;
    again.pump(Duration::from_millis(400), Duration::from_secs(2)).await;
    let resent = again
        .seen("conflict_detected")
        .iter()
        .any(|v| v["conflicts"].as_array().into_iter().flatten().any(|c| c["path"] == "src/A.luau"));
    assert!(resent, "the open conflict was not sent to the reconnected plugin; the path silently stopped syncing");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_resolution_of_a_conflicted_path_lets_it_sync_again() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "base\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    form_conflict(&mut plugin, &ws).await?;
    plugin.files.insert("src/A.luau".into(), "studio one\n".into());
    let preview = plugin.report_snapshot().await?;
    plugin
        .send(json!({"type": "bulk_sync_confirm", "request_id": preview["request_id"], "resolutions": [{"path": "src/A.luau", "action": "keep_ide"}]}))
        .await?;
    plugin.pump(Duration::from_millis(400), SETTLE).await;
    assert_eq!(plugin.files.get("src/A.luau").map(String::as_str), Some("disk one\n"));
    let before = plugin.seen("conflict_detected").len();
    ws.write("src/A.luau", b"disk two\n");
    let pushed = plugin
        .wait_for(Duration::from_secs(3), |v| v["type"] == "file_changed" && v["content"] == "disk two\n")
        .await;
    assert!(
        pushed.is_ok(),
        "path stayed frozen after its conflict was resolved through the bulk preview; new conflict frames: {}",
        plugin.seen("conflict_detected").len() - before
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_edit_racing_a_plugin_delete_inside_the_debounce_window_is_never_silently_deleted() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "local x = 0\nreturn x\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    ws.write("src/A.luau", b"local x = 1 -- from VS Code\nreturn x\n");
    plugin.delete("src/A.luau").await?;
    plugin.pump(Duration::from_millis(400), SETTLE).await;
    let disk = ws.read("src/A.luau").unwrap_or_default();
    let conflict = !plugin.seen("conflict_detected").is_empty();
    assert!(
        conflict || disk.contains("from VS Code"),
        "VS Code edit was deleted by a concurrent Studio delete; disk now {disk:?}, no conflict_detected"
    );
    Ok(())
}
