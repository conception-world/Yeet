mod common;

use std::time::Duration;

use anyhow::Result;
use common::edge::{Workspace, start_env};

fn registry(ws: &Workspace) -> serde_json::Value {
    let text = std::fs::read_to_string(ws.home.path().join(".yeet").join("daemons.json")).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
}

async fn registered_editor(ws: &Workspace) -> Option<serde_json::Value> {
    for _ in 0..100 {
        if let Some(row) = registry(ws)["daemons"].as_array().and_then(|d| d.first().cloned()) {
            return Some(row["editor"].clone());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_prints_a_progress_line_before_the_port() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let _ = daemon.plugin().await?;
    let logs = daemon.all_logs();
    let progress = logs.iter().position(|l| l.starts_with("yeet-progress: scanned ") && l.ends_with(" files"));
    let port = logs.iter().position(|l| l.starts_with("yeet-port: "));
    assert!(progress.is_some(), "no `yeet-progress: scanned N files` line on stdout: {logs:?}");
    assert!(port.is_some() && progress < port, "the progress line must come before the port line: {logs:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn extension_with_a_good_token_gets_auth_ok() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let (_ext, first) = daemon.extension().await?;
    assert_eq!(first["type"], "auth_ok", "first frame for an accepted extension: {first}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_flag_lands_in_the_registry() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let _daemon = start_env(ws.root(), ws.home.path(), &["--editor", "fluw"], &[("YEET_EDITOR", "vscode")], Duration::from_secs(30))?;
    assert_eq!(registered_editor(&ws).await, Some(serde_json::json!("fluw")), "the flag wins over the env var");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_env_var_lands_in_the_registry() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let _daemon = start_env(ws.root(), ws.home.path(), &[], &[("YEET_EDITOR", "vscode")], Duration::from_secs(30))?;
    assert_eq!(registered_editor(&ws).await, Some(serde_json::json!("vscode")));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn no_editor_leaves_the_registry_row_as_before() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let _daemon = ws.start()?;
    assert_eq!(registered_editor(&ws).await, Some(serde_json::Value::Null), "older readers expect no editor key");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fluw_atomic_saves_reach_studio_as_one_change_and_the_temp_file_never_does() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/.A.luau.fluw-tmp", b"return 2");
    std::fs::rename(ws.abs("src/.A.luau.fluw-tmp"), ws.abs("src/A.luau"))?;
    ws.write("src/.B.luau.fluw-tmp", b"return 'b'");
    std::fs::rename(ws.abs("src/.B.luau.fluw-tmp"), ws.abs("src/B.luau"))?;
    plugin.pump(Duration::from_millis(500), Duration::from_secs(3)).await;
    let mentions_tmp = plugin.frames.iter().any(|f| f.to_string().contains("fluw-tmp"));
    assert!(!mentions_tmp, "a .fluw-tmp file reached the plugin: {:?}", plugin.frames);
    assert_eq!(plugin.files.get("src/A.luau").map(String::as_str), Some("return 2"));
    assert_eq!(plugin.files.get("src/B.luau").map(String::as_str), Some("return 'b'"));
    assert_eq!(plugin.seen("file_deleted").len() + plugin.seen("file_renamed").len(), 0, "{:?}", plugin.frames);
    Ok(())
}
