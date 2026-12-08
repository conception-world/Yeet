mod common;

use std::time::Duration;

use anyhow::Result;
use common::{connect_as, next_matching, spawn_test_daemon};

#[tokio::test(flavor = "multi_thread")]
async fn silent_sockets_release_their_slot_after_the_hello_timeout() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let mut silent = Vec::new();
    for _ in 0..8 {
        silent.push(tokio::net::TcpStream::connect(&daemon.addr).await?);
    }
    tokio::time::sleep(Duration::from_secs(7)).await;
    let mut plugin = connect_as(&daemon, "plugin").await?;
    next_matching(&mut plugin, Duration::from_secs(3), |v| {
        v.get("type").and_then(|t| t.as_str()) == Some("project_opened")
    })
    .await?;
    drop(silent);
    Ok(())
}
