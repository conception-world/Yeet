mod common;

use std::time::Duration;

use anyhow::{Context, Result};
use common::{next_matching, spawn_test_daemon};
use futures_util::SinkExt as _;
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

async fn plugin_hello(daemon: &common::TestDaemon, place_id: Option<u64>) -> Result<()> {
    let request = daemon.ws_url().into_client_request().context("uri")?;
    let (mut ws, _resp) = connect_async(request).await.context("ws connect")?;
    let mut hello = json!({
        "type": "hello",
        "version": "0.3.0",
        "role": "plugin",
        "studio_snapshot": [],
        "auth_token": daemon.auth_token(),
    });
    if let Some(id) = place_id {
        hello["place_id"] = Value::from(id);
    }
    ws.send(Message::Text(hello.to_string())).await.context("send hello")?;
    next_matching(&mut ws, Duration::from_secs(3), |_| true).await?;
    Ok(())
}

#[tokio::test]
async fn plugin_hello_with_place_id_writes_active_place() -> Result<()> {
    let daemon = spawn_test_daemon(&[])?;
    plugin_hello(&daemon, Some(1234567890)).await?;
    let path = daemon.project_root.path().join(".yeet").join("active-place.json");
    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    assert_eq!(parsed["placeId"], 1234567890u64);
    Ok(())
}

#[tokio::test]
async fn plugin_hello_without_or_zero_place_id_writes_nothing() -> Result<()> {
    let daemon = spawn_test_daemon(&[])?;
    plugin_hello(&daemon, None).await?;
    plugin_hello(&daemon, Some(0)).await?;
    let path = daemon.project_root.path().join(".yeet").join("active-place.json");
    assert!(!path.exists());
    Ok(())
}
