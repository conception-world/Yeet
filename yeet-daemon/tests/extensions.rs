mod common;

use std::time::Duration;

use anyhow::Result;
use common::{connect_as, spawn_test_daemon};
use futures_util::StreamExt;

async fn still_open(ws: &mut common::Ws) -> bool {
    match tokio::time::timeout(Duration::from_millis(800), ws.next()).await {
        Err(_) => true,
        Ok(Some(Ok(frame))) => !frame.is_close(),
        Ok(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_extension_does_not_disconnect_the_first() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let mut first = connect_as(&daemon, "extension").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut second = connect_as(&daemon, "extension").await?;
    assert!(still_open(&mut first).await, "the first extension was dropped");
    assert!(still_open(&mut second).await, "the second extension was dropped");
    Ok(())
}
