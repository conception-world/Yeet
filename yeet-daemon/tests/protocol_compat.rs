//! Integration tests for protocol versioning (T1.7) and rate limiting
//! (T2.8).

mod common;

use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

use common::{connect_as, next_matching, send_json, spawn_test_daemon};

/// Plugin reporting a `version` below `MIN_COMPATIBLE_PLUGIN_VERSION`
/// must be rejected at the handshake — the daemon closes the socket
/// instead of silently accepting frames it might misinterpret.
#[tokio::test(flavor = "multi_thread")]
async fn pre_compat_version_rejected_at_handshake() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let request = daemon.ws_url().into_client_request().context("uri")?;
    let (mut ws, _resp) = connect_async(request).await.context("ws connect")?;

    // "0.1.99" is below the current floor of "0.2.0" by semver
    // precedence (minor 1 < minor 2). The daemon should bail and
    // close the socket. The floor was lowered to 0.2.0 to accept
    // the plugin layout cached by Studio across reloads; anything
    // truly below that range is still rejected.
    let hello = json!({
        "type": "hello",
        "version": "0.1.99",
        "role": "plugin",
        "studio_snapshot": [],
    });
    ws.send(Message::Text(hello.to_string()))
        .await
        .context("send hello")?;

    // The daemon's handshake bails via `?`, which propagates up and the
    // tokio task closes the WebSocket. From the client perspective the
    // stream returns either Close or None within a short window.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let step = Duration::from_millis(200);
        match tokio::time::timeout(step, ws.next()).await {
            Ok(None) | Ok(Some(Ok(Message::Close(_)))) => return Ok(()),
            Ok(Some(Err(_))) => return Ok(()),
            // Daemon emits "client connected" log and bails — no text
            // frames should reach us. Anything else is a regression.
            Ok(Some(Ok(Message::Text(t)))) => {
                panic!("expected disconnect, got text frame: {t}");
            }
            Ok(Some(Ok(_))) | Err(_) => continue,
        }
    }
    panic!("daemon did not close the socket after pre-compat hello");
}

/// Regression test for the lex-vs-semver bug. Lexically `"0.10.0" <
/// "0.3.0"` (because '1' < '3'), but semver-wise 0.10.0 is GREATER —
/// the daemon's first minor bump past 0.9.x would have locked out
/// every newer plugin under the old comparison. This pins that the
/// daemon now compares with the `semver` crate.
#[tokio::test(flavor = "multi_thread")]
async fn future_minor_version_is_accepted_by_semver() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let request = daemon.ws_url().into_client_request().context("uri")?;
    let (mut ws, _resp) = connect_async(request).await.context("ws connect")?;
    // 0.10.0 is lex-less than 0.3.0 but semver-greater. Must be accepted.
    let hello = json!({
        "type": "hello",
        "version": "0.10.0",
        "role": "plugin",
        "studio_snapshot": [],
        "auth_token": daemon.auth_token(),
    });
    ws.send(Message::Text(hello.to_string()))
        .await
        .context("send hello")?;
    let opened = next_matching(&mut ws, Duration::from_secs(3), |v| {
        v.get("type").and_then(|t| t.as_str()) == Some("project_opened")
    })
    .await?;
    assert!(opened.get("daemon_version").and_then(|v| v.as_str()).is_some());
    assert!(opened.get("project_root").and_then(|v| v.as_str()).is_some());
    Ok(())
}

/// Malformed version strings (missing dots, empty, garbage) are
/// rejected at the parse step — the daemon refuses to guess what the
/// client meant. Without this, the old lex comparison silently
/// accepted "" because empty < anything.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_version_rejected() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    for bad in ["", "garbage", "0", "0.3", "1.0.0.1.beta"] {
        let request = daemon.ws_url().into_client_request().context("uri")?;
        let (mut ws, _resp) = connect_async(request).await.context("ws connect")?;
        let hello = json!({
            "type": "hello",
            "version": bad,
            "role": "plugin",
            "studio_snapshot": [],
        });
        ws.send(Message::Text(hello.to_string()))
            .await
            .context("send hello")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut closed = false;
        while std::time::Instant::now() < deadline {
            let step = Duration::from_millis(150);
            match tokio::time::timeout(step, ws.next()).await {
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) => {
                    closed = true;
                    break;
                }
                Ok(Some(Ok(Message::Text(t)))) => {
                    panic!("expected disconnect for version {bad:?}, got {t}");
                }
                _ => continue,
            }
        }
        assert!(closed, "daemon did not close socket for malformed version {bad:?}");
    }
    Ok(())
}

/// Sanity: the current advertised version "0.3.0" is accepted, and
/// `ProjectOpened` carries the new `daemon_version` + `project_root`
/// fields the plugin needs.
#[tokio::test(flavor = "multi_thread")]
async fn floor_version_is_accepted() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let mut plugin = connect_as(&daemon, "plugin").await?;
    let opened = next_matching(&mut plugin, Duration::from_secs(3), |v| {
        v.get("type").and_then(|t| t.as_str()) == Some("project_opened")
    })
    .await?;
    assert!(opened.get("session_id").is_some());
    // Pin the new wire fields so a future protocol change can't drop
    // them silently — the plugin relies on both for project-identity
    // and version-mismatch detection.
    let dv = opened
        .get("daemon_version")
        .and_then(|v| v.as_str())
        .expect("project_opened must carry daemon_version");
    assert!(!dv.is_empty(), "daemon_version must not be empty");
    let pr = opened
        .get("project_root")
        .and_then(|v| v.as_str())
        .expect("project_opened must carry project_root");
    assert!(!pr.is_empty(), "project_root must not be empty");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn burst_above_the_rate_limit_is_throttled_not_dropped() -> Result<()> {
    let daemon = spawn_test_daemon(&[("src/A.luau", "v1")])?;
    let mut plugin = connect_as(&daemon, "plugin").await?;
    let _ = next_matching(&mut plugin, Duration::from_secs(3), |v| {
        v.get("type").and_then(|t| t.as_str()) == Some("project_opened")
    })
    .await?;

    let burst_size = 3000_u64;
    let (mut tx, mut plugin) = plugin.split();
    let sender = tokio::spawn(async move {
        for seq in 0..burst_size {
            tx.send(Message::Text(json!({"type": "ping", "seq": seq}).to_string())).await?;
        }
        anyhow::Ok(tx)
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut got = 0_u64;
    while got < burst_size && std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(2), plugin.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                if serde_json::from_str::<serde_json::Value>(&t)
                    .is_ok_and(|v| v.get("type").and_then(|s| s.as_str()) == Some("pong"))
                {
                    got += 1;
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
        }
    }
    sender.await??;
    assert_eq!(got, burst_size, "rate limiter dropped {} of {burst_size} frames", burst_size - got);
    Ok(())
}
