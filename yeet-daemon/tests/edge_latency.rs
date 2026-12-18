mod common;

use std::time::{Duration, Instant};

use anyhow::Result;
use common::edge::{Plugin, Workspace, eventually, metric};

fn big_project(n: usize) -> Result<Workspace> {
    let body = "local M = {}\n".to_owned() + &"function M.f() return 1 end\n".repeat(36) + "return M\n";
    let files: Vec<(String, String)> = (0..n)
        .map(|i| (format!("src/Dir{:02}/Mod{i:04}.luau", i % 25), format!("-- {i}\n{body}")))
        .collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    Workspace::with_text(&refs)
}

fn stats(samples: &mut [Duration]) -> (Duration, Duration) {
    samples.sort();
    (samples[samples.len() / 2], samples[samples.len() - 1])
}

#[tokio::test(flavor = "multi_thread")]
async fn cold_start_with_2200_scripts_reaches_project_opened_within_2s() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = big_project(2200)?;
    let began = Instant::now();
    let daemon = ws.start()?;
    metric("startup_spawn_to_listening_2200", daemon.startup);
    let connect = Instant::now();
    let mut plugin = daemon.plugin().await?;
    let opened = began.elapsed();
    metric("startup_connect_to_project_opened_2200", connect.elapsed());
    metric("startup_spawn_to_project_opened_2200", opened);
    assert_eq!(plugin.files.len(), 2200, "project_opened must list every script");
    let report = Instant::now();
    let preview = plugin.report_snapshot().await?;
    metric("startup_snapshot_report_to_preview_2200", report.elapsed());
    assert_eq!(preview["entries"].as_array().map_or(0, Vec::len), 0, "in-sync snapshot must yield an empty preview");
    assert!(
        opened < Duration::from_millis(2000),
        "daemon start -> project_opened took {opened:?} for 2200 scripts (budget 2000ms)"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "BUG: fixed 400ms sleep before the daemon binds"]
async fn daemon_waits_a_fixed_400ms_before_listening_on_an_empty_project() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    metric("startup_spawn_to_listening_1file", daemon.startup);
    assert!(
        daemon.startup < Duration::from_millis(300),
        "one-file project took {:?} to listen (budget 300ms)",
        daemon.startup
    );
    Ok(())
}

async fn disk_to_plugin_samples(ws: &Workspace, plugin: &mut Plugin, path: &str, n: usize) -> Result<Vec<Duration>> {
    let mut samples = Vec::new();
    for i in 0..n {
        let content = format!("return {i} -- edit");
        let t = Instant::now();
        ws.write(path, content.as_bytes());
        let c = content.clone();
        plugin
            .wait_for(Duration::from_secs(5), |v| v["type"] == "file_changed" && v["path"] == path && v["content"] == c.as_str())
            .await?;
        samples.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(samples)
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_edit_reaches_plugin_within_500ms() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = Workspace::with_text(&[("src/A.luau", "return 0")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let mut samples = disk_to_plugin_samples(&ws, &mut plugin, "src/A.luau", 10).await?;
    let (median, max) = stats(&mut samples);
    metric("disk_to_plugin_median_small", median);
    metric("disk_to_plugin_max_small", max);
    assert!(max < Duration::from_millis(500), "disk edit -> plugin max {max:?} (budget 500ms)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_edit_reaches_plugin_within_500ms_in_a_2200_script_project() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = big_project(2200)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let mut samples = disk_to_plugin_samples(&ws, &mut plugin, "src/Dir03/Mod0003.luau", 10).await?;
    let (median, max) = stats(&mut samples);
    metric("disk_to_plugin_median_2200", median);
    metric("disk_to_plugin_max_2200", max);
    assert!(max < Duration::from_millis(500), "disk edit -> plugin max {max:?} (budget 500ms)");
    Ok(())
}

async fn plugin_to_disk_samples(ws: &Workspace, plugin: &mut Plugin, path: &str, n: usize) -> Result<Vec<Duration>> {
    let mut samples = Vec::new();
    for i in 0..n {
        let content = format!("return {i} -- studio");
        let t = Instant::now();
        plugin.edit(path, &content).await?;
        let got = eventually(Duration::from_secs(5), || ws.read(path).as_deref() == Some(content.as_str())).await;
        let Some(_) = got else {
            anyhow::bail!("plugin edit {i} never reached disk");
        };
        samples.push(t.elapsed());
        plugin.pump(Duration::from_millis(30), Duration::from_millis(60)).await;
    }
    Ok(samples)
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_edit_reaches_disk_within_200ms() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = Workspace::with_text(&[("src/A.luau", "return 0")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let mut samples = plugin_to_disk_samples(&ws, &mut plugin, "src/A.luau", 10).await?;
    let (median, max) = stats(&mut samples);
    metric("plugin_to_disk_median_small", median);
    metric("plugin_to_disk_max_small", max);
    assert!(max < Duration::from_millis(200), "plugin edit -> disk max {max:?} (budget 200ms)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_edit_reaches_disk_within_200ms_in_a_2200_script_project() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = big_project(2200)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let mut samples = plugin_to_disk_samples(&ws, &mut plugin, "src/Dir04/Mod0004.luau", 10).await?;
    let (median, max) = stats(&mut samples);
    metric("plugin_to_disk_median_2200", median);
    metric("plugin_to_disk_max_2200", max);
    assert!(max < Duration::from_millis(200), "plugin edit -> disk max {max:?} (budget 200ms)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_after_socket_drop_resumes_within_300ms_and_replays_missed_edit() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = big_project(2200)?;
    let daemon = ws.start()?;
    let plugin = daemon.plugin().await?;
    let session = plugin.session.clone();
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(100)).await;
    ws.write("src/Dir01/Mod0001.luau", b"return 'while away'");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let t = Instant::now();
    let mut again = Plugin::connect(&daemon.url(), &daemon.token(), Some(&session)).await?;
    let first = again
        .wait_for(Duration::from_secs(30), |v| v["type"] == "resumed" || v["type"] == "project_opened")
        .await?;
    let took = t.elapsed();
    metric("reconnect_to_resumed_2200", took);
    assert_eq!(first["type"], "resumed", "reconnect with the live session id fell back to a full bootstrap");
    again
        .wait_for(Duration::from_secs(2), |v| v["path"] == "src/Dir01/Mod0001.luau" && v["content"] == "return 'while away'")
        .await?;
    assert!(took < Duration::from_millis(300), "reconnect took {took:?} (budget 300ms)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn full_rebootstrap_after_daemon_restart_with_2200_scripts_within_2s() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = big_project(2200)?;
    let mut daemon = ws.start()?;
    let first = daemon.plugin().await?;
    drop(first);
    daemon.kill();
    let t = Instant::now();
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let preview = plugin.report_snapshot().await?;
    let took = t.elapsed();
    metric("restart_to_preview_2200", took);
    assert_eq!(preview["entries"].as_array().map_or(0, Vec::len), 0);
    assert!(took < Duration::from_millis(2000), "restart -> bootstrap preview took {took:?} (budget 2000ms)");
    Ok(())
}
