mod common;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use common::edge::{Workspace, eventually};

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
async fn studio_edit_keeps_a_copy_of_the_disk_bytes_it_overwrites() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 'disk'\r\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.edit("src/A.luau", "return 'studio'\n").await?;
    let landed = eventually(Duration::from_secs(3), || {
        ws.read("src/A.luau").is_some_and(|t| t.contains("studio"))
    })
    .await;
    assert!(landed.is_some(), "Studio edit never reached disk");
    let copies = backups_of(&ws, "src/A.luau");
    assert_eq!(copies.len(), 1, "expected one backup of the overwritten bytes, found {copies:?}");
    assert_eq!(copies[0].1, "return 'disk'\r\n", "backup must hold the exact old bytes");
    let audit = audit_lines(&ws, "\"fs_write\"");
    assert!(audit.iter().any(|l| l.contains(".yeet/backup/")), "audit entry does not name the backup: {audit:?}");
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
