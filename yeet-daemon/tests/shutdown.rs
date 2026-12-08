mod common;

use std::time::{Duration, Instant};

use anyhow::Result;
use common::{connect_as, send_json, spawn_test_daemon};
use serde_json::json;

fn port_of(daemon: &common::TestDaemon) -> String {
    daemon.addr.rsplit(':').next().unwrap_or_default().to_owned()
}

async fn wait_registered(daemon: &common::TestDaemon) -> bool {
    let needle = format!("\"port\": {}", port_of(daemon));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if daemon.registry_json().contains(&needle) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn extension_shutdown_exits_and_unregisters() -> Result<()> {
    let mut daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    assert!(wait_registered(&daemon).await, "daemon never registered");
    let mut extension = connect_as(&daemon, "extension").await?;
    send_json(&mut extension, json!({"type": "shutdown"})).await?;
    assert!(daemon.wait_exit(Duration::from_secs(5)), "daemon kept running after shutdown");
    let needle = format!("\"port\": {}", port_of(&daemon));
    assert!(!daemon.registry_json().contains(&needle), "shutdown left the registry row behind");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_cannot_shut_the_daemon_down() -> Result<()> {
    let mut daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let mut plugin = connect_as(&daemon, "plugin").await?;
    send_json(&mut plugin, json!({"type": "shutdown"})).await?;
    assert!(!daemon.wait_exit(Duration::from_secs(1)), "a plugin frame stopped the daemon");
    Ok(())
}
