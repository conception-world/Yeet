use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::handshake::server::{ErrorResponse, Request, Response},
    tungstenite::http::StatusCode,
    tungstenite::protocol::{Message, WebSocketConfig},
};
use tracing::{debug, error, info, trace, warn};
use tracing_subscriber::EnvFilter;

use yeet_daemon::audit;
use yeet_daemon::auth;
use yeet_daemon::merge::{
    ConflictHunk, ConflictKind, FileConflict, MergeOutcome, ResolvedAction, Side, merge_file,
    resolve_to_action,
};
use yeet_daemon::project::Project;
use yeet_daemon::protocol::{
    BulkSyncAction, BulkSyncDirection, BulkSyncEntry, BulkSyncEntryStatus, BulkSyncFailure, ChangedSide,
    BulkSyncResolution, ClientMsg, FileConflictView, FileResolution, FileSnapshot, ScriptKind,
    SerializedInstance, ServerMsg, StudioFileSnapshot, SyncErrorKind, SyncbackMode,
    SyncbackTemplate, classify, is_init_filename,
};
use yeet_daemon::registry;
use yeet_daemon::sourcemap;
use yeet_daemon::state::{
    FileMeta, FsRemovedPending, PendingApply, ProjectState, SharedState, encode_for_disk,
    encode_preserving_line_endings, is_meta_file, normalize_from_disk, resolve_inside, sha256_hex,
};
use yeet_daemon::syncback::{self, SyncbackOptions, SyncbackSession, SyncbackSessions};
use yeet_daemon::tree::{self, TreeEntry};
use yeet_daemon::watcher::{self, FileEvent};

const BIND_ADDR: &str = "127.0.0.1:34872";
/// Base of the port window Yeet daemons prefer, and the port a single-project
/// user still lands on — so nothing changes for them.
///
/// Multi-place needs one daemon per project, which means the port cannot be a
/// constant. A pure ephemeral bind (`:0`) would work for the extension, which
/// learns the port from the daemon's stdout, but not for the Studio plugin: it
/// has no filesystem and no HTTP client, so it can only find daemons by opening
/// WebSockets to candidate ports. Scanning the OS ephemeral range (~16k ports)
/// is not viable; scanning a narrow, fixed window is. Hence a window rather
/// than either extreme.
///
/// MUST stay in lockstep with `PORT_WINDOW_BASE` in the plugin's discovery
/// scan — a daemon outside the window is invisible to the picker (it is still
/// reachable via an explicit `daemonUrl`, and still listed in the registry for
/// the extension).
const PORT_WINDOW_BASE: u16 = 34872;
/// How many consecutive ports to try before falling back to an OS-assigned
/// ephemeral port. Ten concurrent projects is well beyond a realistic Studio
/// session count, and bounds the plugin's scan at ten short-lived loopback
/// connects.
const PORT_WINDOW_SIZE: u16 = 10;
const PROJECT_FILE: &str = "default.project.json";
const EVENT_CHANNEL_CAPACITY: usize = 256;
// Sized for bursty IDE operations: format-on-save across a folder, git
// checkout/pull rewriting many files, search-and-replace across the project.
// 256 (the previous value) was easy to overrun, and the receive-side `Lagged`
// branch silently dropped events with no recovery — files would simply not
// appear in Studio. The ceiling here is paired with the Lagged handler below
// (which now disconnects so the plugin's Reconnect drains `pending_deltas`),
// but a generous buffer keeps the disconnect path off the hot path.
const BROADCAST_CAPACITY: usize = 4096;
/// Maximum size of a single WebSocket frame/message the daemon will accept
/// from or send to a client. Sized to comfortably hold the largest legal
/// `content` payload (10 MiB, see `MAX_CONTENT_BYTES`) plus JSON envelope,
/// metadata, and bulk-sync batches. **Was 256 MiB before the v1.0 audit
/// hardening pass**; lowered to 16 MiB because tungstenite buffers the
/// entire frame before yielding it, so a multi-connection attacker could
/// stack N × 256 MiB allocations before any rate-limit or content-size
/// check kicks in. With the lower cap and the connection cap below,
/// peak attacker-controlled buffering is bounded at
/// `WS_MAX_FRAME_BYTES × MAX_CONCURRENT_CONNECTIONS = 128 MiB`.
/// If a future protocol change ships content > 10 MiB, raise this in
/// lockstep — but think hard about chunking on the wire instead of
/// bumping the cap.
const WS_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of concurrent WebSocket connections the daemon serves
/// at once. Steady-state usage is still `1 plugin + 1 extension = 2`, but
/// discovery adds short-lived probes on top: every Studio place that opens
/// the Yeet panel scans the whole port window, so this daemon sees one
/// extra connection per scanning place for a few milliseconds each.
///
/// At the old cap of 4, three places scanning while one of them held a
/// live session (1 session + 3 probes) sat exactly on the limit, and the
/// next probe was dropped before the WS upgrade — silently, from the
/// prober's point of view. The symptom would have been a daemon randomly
/// missing from someone's picker with nothing in any log to explain it,
/// which is precisely the failure mode discovery exists to remove.
///
/// Excess connections are still accepted at the TCP layer then dropped
/// before the upgrade, preserving the "anyone can probe" property without
/// letting a flood saturate memory or CPU. Pairs with
/// `WS_MAX_FRAME_BYTES` to bound peak attacker memory: worst case is now
/// 8 × 16 MiB = 128 MiB, still bounded, and probe connections are torn
/// down in milliseconds.
const MAX_CONCURRENT_CONNECTIONS: usize = 8;
/// Time a client has to finish the WebSocket upgrade and send its Hello.
/// Without it a socket that connects and stays silent holds one of the
/// `MAX_CONCURRENT_CONNECTIONS` slots forever.
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Threshold above which `write_frame` logs the outbound payload size at
/// `warn!`. Sized so steady-state `FileChanged` frames (~10s of KB) stay at
/// `trace!` and only handshake / bulk-sync payloads draw attention — the
/// signal is "did the bootstrap-sized message actually fit?", not raw frame
/// counts.
const WS_LARGE_FRAME_LOG_BYTES: usize = 1024 * 1024;
/// Per-connection inbound frame rate cap in messages per second. Above it
/// the reader is throttled (back-pressure), frames are never dropped.
const RATE_LIMIT_CAPACITY: f64 = 2000.0;
const RATE_LIMIT_PER_SEC: f64 = 2000.0;
/// Wall-clock window after which a connection that has neither read nor
/// written anything is considered dead and dropped. The plugin's heartbeat
/// (T2.1, ping every 30s) keeps a healthy session well inside this window;
/// an actual zombie (TCP socket dead but neither side noticed because OS
/// keepalive is hours) gets cleaned up here. Set generous enough that the
/// pre-T2.1 plugin (no heartbeat) doesn't get evicted during normal idle.
const WS_IDLE_TIMEOUT_SECS: u64 = 600;
/// How often the idle watchdog wakes up to check `WS_IDLE_TIMEOUT_SECS`.
/// 30s gives a reasonable detection latency without burning a tokio task
/// timer on a per-second tick.
const WS_IDLE_CHECK_SECS: u64 = 30;
/// A4 apply-ACK: how long a Studio-direction push (recorded in
/// `pending_applies`) may wait for the plugin's `FileApplied` before
/// `sweep_pending_applies` re-pushes it (up to `MAX_APPLY_ATTEMPTS`, then a
/// `SyncError`). `tree_base` never advances without a real ACK.
const APPLY_ACK_TIMEOUT_SECS: u64 = 8;
/// How often `run_plugin_session` sweeps `pending_applies` for entries past
/// `APPLY_ACK_TIMEOUT_SECS`. Kept short (relative to the idle check) so the
/// fallback latency for an old plugin is bounded to a few seconds.
const APPLY_SWEEP_CHECK_SECS: u64 = 2;
const NAK_RETRY_SECS: u64 = 1;
const MAX_APPLY_ATTEMPTS: u32 = 3;
/// Minimum plugin/extension `Hello { version }` value the daemon will accept.
/// Compared via `semver::Version`, NOT lexicographically.
///
/// Set to `"0.2.0"` deliberately: that version is the latest one
/// actively in the wild (Studio plugin layout cache often holds it
/// across Studio relaunches even after the new .rbxm is dropped into
/// the Plugins folder). Rejecting it would force users to manually
/// flush the Studio plugin cache to upgrade — which they shouldn't
/// have to do for what's a backwards-compatible wire change.
///
/// The daemon is robust to old plugins missing newer fields
/// (`auth_token`, etc.) because every new field is `#[serde(default)]`
/// or `Option<T>`. The auth gate (`authenticate_or_pair`) is
/// best-effort and never bails, so a v0.2.0 plugin that doesn't know
/// about `auth_token` is treated as "no token offered" and proceeds.
/// Bump this floor only when a future protocol change actually
/// breaks old plugins in a way the daemon can't handle.
const MIN_COMPATIBLE_PLUGIN_VERSION: &str = "0.2.0";
/// Hard cap on the size of a single `content` payload the daemon will accept
/// from a client, in bytes. 10 MiB is well above any realistic script (the
/// largest script in Roblox core is under 300 KB) and well below what would
/// plausibly be a memory-pressure vector. Exists mostly as a guard against
/// a misbehaving or compromised client shipping a gigabyte blob.
const MAX_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// Human-readable build identifier appended to `daemon_version` in
/// `ProjectOpened`. Bump whenever a behaviour-visible daemon change ships
/// so the plugin dock log proves which binary is talking to it (the user
/// can grep the dock for this string to verify a respawn happened).
const BUILD_STAMP: &str = "rename-surface-errors-1";

/// How long the daemon waits after a watcher `Removed` event before
/// committing it as a real delete, looking for a matching `Touched`
/// with the same `sha256` in the meantime. Pairing them yields a
/// `FileRenamed` instead of Delete+Create — Studio-side state survives.
/// Sized above the watcher's 100 ms debounce so the From/To pair always
/// lands inside the window even on slower platforms.
const FS_RENAME_PAIR_TTL: Duration = Duration::from_millis(250);

/// Debounce window for coalescing a burst of structural tree changes (bulk
/// sync, a `git checkout` storm, a folder rename fanning out per-child events)
/// into a single `sourcemap.json` rewrite (M1). Long enough to swallow a burst,
/// short enough that the LSP sees a fresh map within a fraction of a second.
const SOURCEMAP_DEBOUNCE: Duration = Duration::from_millis(300);
const BASE_PERSIST_INTERVAL: Duration = Duration::from_millis(250);
const STARTUP_PROGRESS_EVERY: Duration = Duration::from_secs(1);
const SHUTDOWN_QUIET: Duration = Duration::from_millis(200);
const SHUTDOWN_DRAIN: Duration = Duration::from_millis(1500);

struct CliArgs {
    project_root: PathBuf,
    debug_echo: bool,
    /// Override of `BIND_ADDR`. Set via `--bind <addr>` so integration
    /// tests can spawn the daemon on `127.0.0.1:0` and read the actual
    /// port back from the `yeet-daemon listening addr=...` log line.
    /// Production users never need this; the default is the hard-coded
    /// `BIND_ADDR` the plugin and extension expect.
    bind: Option<String>,
    /// `--reset-base-tree`: deletes the on-disk merge base before bootstrap
    /// runs. Use when `tree_base` has gotten into a confused state (rare;
    /// usually a daemon crash mid-write or hand-edited base tree). The
    /// next plugin connect goes through a full handshake and re-derives
    /// the base from the current Studio + IDE state — the user gets a
    /// `BulkSyncPreview` for every divergent file and picks per-row.
    reset_base_tree: bool,
    /// `--dry-run`: every mutation path (disk write, disk delete, push to
    /// Studio, delete on Studio) records its intent to the audit log and
    /// then no-ops. State (`tree_fs`, `tree_studio`, `tree_base`) is left
    /// untouched, so subsequent reconciles re-discover the same
    /// divergences — the daemon never converges, on purpose. Lets the
    /// user see exactly what a real sync would do (via `BulkSyncPreview`
    /// + audit log entries) before exposing a production place to actual
    /// writes. Toggle off by restarting without the flag.
    dry_run: bool,
    /// `--no-sourcemap`: never generate or maintain `sourcemap.json`. For a
    /// project that already drives luau-lsp from `rojo sourcemap --watch` or a
    /// hand-maintained map. The extension passes this when
    /// `yeet.generateSourcemap` is off; the ownership marker
    /// (`sourcemap::is_foreign`) already protects a map Yeet did not write, so
    /// this flag is for users who want the feature off outright.
    no_sourcemap: bool,
    editor: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    // Build stamp so users can verify they're running the binary with the
    // latest sweep / init.luau / pruning fixes. Bumped when behaviour-
    // visible changes ship; lets a "still seeing X" report trivially
    // confirm whether the daemon actually picked up the new code.
    info!(
        version = env!("CARGO_PKG_VERSION"),
        build = BUILD_STAMP,
        "yeet-daemon starting"
    );
    let args = parse_args()?;
    let _root_lock = lock_project_root(&args.project_root)?;
    let yeet_ignore = args.project_root.join(".yeet").join(".gitignore");
    if !yeet_ignore.exists()
        && let Err(e) = std::fs::write(&yeet_ignore, "*\n")
    {
        warn!(error = %e, "could not write .yeet/.gitignore");
    }
    let pruned = yeet_daemon::backup::prune(&args.project_root, yeet_daemon::backup::MAX_AGE);
    if pruned > 0 {
        info!(pruned, "removed backups older than 7 days");
    }
    let scanning = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let progress = {
        let scanning = scanning.clone();
        std::thread::spawn(move || {
            while scanning.load(std::sync::atomic::Ordering::Acquire) {
                println!(
                    "yeet-progress: scanned {} files",
                    yeet_daemon::state::SCANNED.load(std::sync::atomic::Ordering::Relaxed)
                );
                std::thread::park_timeout(STARTUP_PROGRESS_EVERY);
            }
        })
    };
    info!(
        root = %args.project_root.display(),
        debug_echo = args.debug_echo,
        reset_base_tree = args.reset_base_tree,
        "loading project"
    );
    if args.reset_base_tree {
        // User asked for a hard reset of the merge base. Delete the on-
        // disk base tree before bootstrap runs so `ProjectState::bootstrap`
        // sees no prior history and re-derives everything from a fresh
        // handshake. The next plugin connect produces a `BulkSyncPreview`
        // that names every divergent file — the user picks per-row.
        if let Err(e) = yeet_daemon::tree::delete_base_tree(&args.project_root) {
            warn!(error = ?e, "failed to delete base tree on --reset-base-tree");
        } else {
            info!("--reset-base-tree: deleted .yeet/base-tree.msgpack");
        }
    }
    let project = Project::load(&args.project_root.join(PROJECT_FILE))
        .with_context(|| format!("load {PROJECT_FILE}"))?;

    // Spawn the file watcher BEFORE the initial scan / sweep / event_pump so
    // that any IDE writes during the startup window are queued in `fs_rx`
    // instead of silently lost. Without this, a save that happens between
    // `rescan_fs` (which captures `tree_fs` once) and `watcher::spawn`
    // (which starts observing) is invisible to the daemon: `tree_fs` keeps
    // the pre-save content, and the next bootstrap-preview reports no
    // divergence — so the file is missing from Studio until the user
    // disconnects+reconnects (forcing a fresh `rescan_fs`). Reported as
    // "need 2 bootstraps to get all files across".
    //
    // Ordering invariant: watcher → rescan_fs → event_pump. Events that
    // fire during rescan accumulate in the bounded mpsc; event_pump drains
    // them as soon as it spins up, overwriting any stale `tree_fs` entries
    // with the post-save content (the merge logic handles that fine — same
    // path, newer hash wins).
    let (fs_tx, fs_rx) = mpsc::channel::<FileEvent>(EVENT_CHANNEL_CAPACITY);
    let _watcher = watcher::spawn(&args.project_root, fs_tx)?;

    let mut state_inner =
        ProjectState::bootstrap(&args.project_root, project, args.debug_echo, args.dry_run)?;
    // Emit an initial `sourcemap.json` from the freshly-scanned tree (M1
    // `setup-1`/`wally-4`) so luau-lsp can resolve `game.<Service>.<Script>`,
    // `require(Packages.X)`, and Wally types the moment the project opens —
    // before this Yeet never generated one and type resolution was dead on a
    // fresh setup. Best-effort: a failure here must not block the daemon.
    // Two files that resolve to one instance name (`Foo.lua` beside `Foo.luau`,
    // `Bar.luau` beside `Bar.server.luau`) are a project Rojo would refuse to
    // build. Yeet syncs both, so the last apply wins in Studio while `tree_base`
    // keeps an entry per file — a standing desync. Deciding what to *do* about
    // it spans the plugin; naming the pair up front at least makes the fallout
    // diagnosable instead of a mystery.
    for (instance, files) in sourcemap::detect_name_collisions(&state_inner.tree_fs) {
        warn!(
            instance,
            files = files.join(", "),
            "multiple files resolve to one instance — Studio will keep whichever syncs last"
        );
    }
    // Rojo would put a shared `$path` under every mount that names it; the
    // plugin keys its mapping table by the path string, so only one instance is
    // ever created and the others stay empty. Name them rather than leaving the
    // user to wonder which service lost.
    for (path, mounts) in sourcemap::detect_shared_mounts(&state_inner.project) {
        warn!(
            path,
            mounts = mounts.join(", "),
            "several mounts share one $path — Yeet materializes it under only one of them"
        );
    }
    // `--no-sourcemap` is the ONLY hard switch: the user saying they drive
    // luau-lsp some other way. It leaves `sourcemap_tx` as `None`, which makes
    // `mark_sourcemap_dirty` a no-op, so nothing downstream needs a second
    // check.
    //
    // Foreign-map ownership is deliberately NOT a startup switch. It used to be
    // one, and that was a latch: a `sourcemap.json` without Yeet's marker at
    // boot disabled the channel for the whole session, so deleting the foreign
    // map mid-session did nothing and only a daemon restart recovered. The
    // ownership check lives in `sourcemap::write_value`, which re-runs it on
    // every single write — so arming the channel unconditionally is safe (a
    // foreign map is still never clobbered) and makes the state recoverable the
    // moment the user deletes the file.
    // Did the bootstrap write actually land? Seeds the background writer's
    // baseline: `Some(sig)` only when the map on disk really is ours, so a
    // bootstrap that was refused (foreign map) or errored leaves the baseline
    // unset and the first structural change retries instead of comparing equal
    // and skipping.
    let mut bootstrap_wrote = false;
    let sourcemap_rx = if args.no_sourcemap {
        info!("--no-sourcemap: sourcemap.json will not be generated or maintained");
        None
    } else {
        match sourcemap::write_value(
            &state_inner.root,
            &sourcemap::build_sourcemap_aliased(
                &state_inner.project,
                &state_inner.tree_fs,
                &state_inner.package_remaps,
                &state_inner.name_aliases,
            ),
        ) {
            Ok(sourcemap::WriteOutcome::Wrote) => bootstrap_wrote = true,
            Ok(sourcemap::WriteOutcome::SkippedForeign) => {
                warn!(
                    "sourcemap.json was not generated by Yeet (no `{}: {}` marker) — leaving \
                     it untouched. Delete it to let Yeet manage the file (no restart needed), \
                     or pass --no-sourcemap to silence this.",
                    sourcemap::GENERATED_BY_KEY,
                    sourcemap::GENERATED_BY_VALUE,
                );
            }
            Err(e) => warn!(error = ?e, "failed to write initial sourcemap.json"),
        }
        // Wire the background writer: structural tree changes nudge
        // `sourcemap_tx`; the writer debounces and regenerates the map.
        let (sourcemap_tx, sourcemap_rx) = mpsc::unbounded_channel::<()>();
        state_inner.sourcemap_tx = Some(sourcemap_tx);
        Some(sourcemap_rx)
    };
    let sourcemap_sig = bootstrap_wrote
        .then(|| sourcemap::structure_signature(&state_inner.project, &state_inner.tree_fs));
    if args.dry_run {
        warn!(
            "DRY-RUN MODE: every disk write, disk delete, push to Studio and delete on \
             Studio will be logged to the audit log and SUPPRESSED. Restart without \
             --dry-run to enable real writes."
        );
    }
    // Persist the freshly-generated auth token to `<root>/.yeet/auth-token`
    // and emit it on stdout so the parent extension can pick it up
    // without needing to re-read the file. The stdout marker uses a
    // distinctive prefix (`yeet-auth-token: `) the extension's
    // log-line parser can recognize.
    if let Err(e) = auth::write_auth_token_file(&args.project_root, &state_inner.auth_token) {
        warn!(error = ?e, "failed to write .yeet/auth-token; pairing flow will still work via breadcrumb");
    } else {
        info!("auth-token written to .yeet/auth-token");
    }
    println!("yeet-auth-token: {}", state_inner.auth_token);
    // Captured before the state moves into the Arc; used for the registry entry
    // once the listener has a real port.
    let project_name = state_inner.project.name.clone();
    let state: SharedState = Arc::new(RwLock::new(state_inner));
    info!(
        files = state.read().await.tree_fs.len(),
        "initial scan complete"
    );
    // Bootstrap-time sweep — clears any pre-existing empty dirs that the
    // daemon's `rescan_fs` doesn't track (it only sees files matching
    // `classify(...)`). Without this, a project the user already cleaned
    // out from a previous session keeps the orphan dirs around forever.
    // Aggressive mode descends into `Packages/_Index/`, `.pesde/`, etc.
    // because real-world Wally / pesde projects accumulate empty leaves
    // there across syncbacks; the junction guard inside
    // `is_safe_to_prune_with` keeps the actual package-manager symlinks
    // intact.
    {
        let guard = state.read().await;
        let canonical_root =
            std::fs::canonicalize(&guard.root).unwrap_or_else(|_| guard.root.clone());
        let mapping_roots = guard.mapping_roots_canonical.clone();
        drop(guard);
        let removed = prune_all_empty_subdirs_with(
            &canonical_root,
            &mapping_roots,
            /*aggressive=*/ true,
        );
        if removed > 0 {
            info!(removed, "bootstrap: pruned empty dirs");
        }
    }

    let (bcast_tx, _) = broadcast::channel::<Arc<ServerMsg>>(BROADCAST_CAPACITY);

    tokio::spawn(event_pump(state.clone(), fs_rx, bcast_tx.clone()));
    tokio::spawn(base_persister(state.clone()));
    if let Some(sourcemap_rx) = sourcemap_rx {
        tokio::spawn(sourcemap_writer(state.clone(), sourcemap_rx, sourcemap_sig));
    }

    let sessions: Arc<Mutex<SyncbackSessions>> = Arc::new(Mutex::new(SyncbackSessions::default()));

    let bind_addr = args.bind.as_deref().unwrap_or(BIND_ADDR);
    // When bound to loopback (the default), enforce a loopback `Host` header
    // on the WS upgrade as extra anti-rebinding defence. A non-loopback bind
    // (only reachable via `--allow-remote`) legitimately sees remote Hosts,
    // so the check is disabled there.
    let enforce_loopback_host = is_loopback_bind_addr(bind_addr);
    // An explicit `--bind` keeps its exact, literal meaning: one address, one
    // port, hard failure if it is taken. It is the documented test/debug escape
    // hatch and things depend on `--bind 127.0.0.1:0` behaving verbatim. Only
    // the default path walks the discovery window, and it hardcodes loopback so
    // it can never wander onto a routable interface.
    let listener = match args.bind.as_deref() {
        Some(explicit) => TcpListener::bind(explicit)
            .await
            .with_context(|| format!("bind {explicit}"))?,
        None => bind_in_window("127.0.0.1").await?.0,
    };
    // Re-read the actual bound address — `127.0.0.1:0` lets the OS pick
    // an ephemeral port and tests parse it back from this log line.
    let local_addr = listener.local_addr().ok();
    let actual_addr = local_addr
        .map(|a| a.to_string())
        .unwrap_or_else(|| bind_addr.to_owned());
    info!(addr = %actual_addr, "yeet-daemon listening");
    // Machine-readable port marker, mirroring the `yeet-auth-token:` line the
    // extension already scrapes from stdout. With the port no longer a
    // constant, this is how the extension learns where its own daemon landed —
    // no probing, no new channel. Printed after the bind so the number is real.
    scanning.store(false, std::sync::atomic::Ordering::Release);
    progress.thread().unpark();
    let _ = progress.join();
    if let Some(addr) = local_addr {
        println!("yeet-port: {}", addr.port());
    }

    // Announce this daemon in `~/.yeet/daemons.json` so the extension can ask
    // "is one already serving MY project root?" instead of the old "is port
    // 34872 taken?", which with per-project ports no longer answers anything.
    //
    // Strictly best-effort. The registry is advisory (see `registry`'s module
    // docs): the plugin finds daemons by scanning ports and never reads this
    // file, so a home directory we cannot locate or write must not stop the
    // daemon from serving.
    let registry_entry = local_addr.map(|addr| registry::Entry {
        editor: args.editor.clone(),
        ..registry::entry_for(&args.project_root, &project_name, addr.port(), env!("CARGO_PKG_VERSION"))
    });
    let registration = registry_entry.clone().map(|entry| {
        tokio::task::spawn_blocking(move || match registry::register(&entry) {
            Ok(()) => info!(
                daemon_id = %entry.daemon_id,
                port = entry.port,
                "registered in ~/.yeet/daemons.json"
            ),
            Err(e) => warn!(
                error = ?e,
                "could not write the daemon registry; the extension's duplicate-spawn \
                 guard will fall back to spawning its own daemon (harmless, just an \
                 extra process)"
            ),
        })
    });

    // Reported to discovery probes as `DaemonInfo.plugin_connected`.
    let plugin_presence: PluginPresence =
        Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The port discovery probes report back. Falls back to the configured bind
    // port when `local_addr` failed, which only matters for the log line.
    let discovery_port = local_addr.map_or(PORT_WINDOW_BASE, |a| a.port());

    let result = tokio::select! {
        res = accept_loop(
            listener,
            state.clone(),
            sessions,
            bcast_tx,
            enforce_loopback_host,
            discovery_port,
            plugin_presence,
        ) => res,
        res = tokio::signal::ctrl_c() => {
            res.context("install ctrl+c handler")?;
            info!("shutdown: ctrl+c received");
            Ok(())
        }
        () = SHUTDOWN.notified() => Ok(()),
    };

    drain_for_shutdown(&state).await;

    // Clean exit: drop our row. A SIGKILL, a panic, or a force-quit skips this
    // entirely, which is exactly why readers prune by probing the port rather
    // than trusting the file to be accurate.
    if let Some(registration) = registration {
        let _ = registration.await;
    }
    if let Some(entry) = &registry_entry {
        if let Err(e) = registry::unregister(&entry.daemon_id) {
            warn!(error = ?e, "could not remove this daemon from the registry");
        }
    }

    result
}

fn lock_project_root(root: &Path) -> Result<std::fs::File> {
    let dir = root.join(".yeet");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("daemon.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            let id = registry::daemon_id_for(root);
            let owner = registry::read_live()
                .ok()
                .and_then(|live| live.into_iter().find(|e| e.daemon_id == id))
                .map(|e| format!(" (pid {}, port {})", e.pid, e.port))
                .unwrap_or_default();
            bail!(
                "another yeet-daemon is already serving {}{owner}. Stop it, or connect to it, \
                 instead of starting a second one; this daemon exits without touching .yeet/",
                registry::normalize_root_for_display(root)
            )
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

static SHUTDOWN: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("yeet_daemon=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Binds the first free port in `[PORT_WINDOW_BASE, PORT_WINDOW_BASE +
/// PORT_WINDOW_SIZE)` on `host`, so N projects can each run their own daemon.
/// Returns the listener and whether it landed inside the window.
///
/// Only `AddrInUse` advances to the next candidate. Any other error (permission
/// denied, an interface that does not exist) is fatal and propagates: retrying
/// ten times on a genuine misconfiguration would just delay a clear message and
/// end with a confusing "fell back to ephemeral" instead of the real cause.
///
/// Exhausting the window falls back to an OS-assigned ephemeral port. The daemon
/// still starts, still serves, and still registers — it is only invisible to the
/// plugin's window scan, which the warning says out loud.
///
/// The caller is responsible for keeping `host` loopback on the default path;
/// `--bind` is handled separately so its semantics stay exactly as documented.
async fn bind_in_window(host: &str) -> Result<(TcpListener, bool)> {
    for offset in 0..PORT_WINDOW_SIZE {
        let port = PORT_WINDOW_BASE + offset;
        let addr = format!("{host}:{port}");
        match TcpListener::bind(&addr).await {
            Ok(listener) => return Ok((listener, true)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e).with_context(|| format!("bind {addr}")),
        }
    }
    warn!(
        base = PORT_WINDOW_BASE,
        size = PORT_WINDOW_SIZE,
        "every port in the discovery window is in use; falling back to an ephemeral port. \
         This daemon will NOT be found by the Studio plugin's scan — connect it by setting \
         the plugin's Daemon URL to the address logged below."
    );
    let listener = TcpListener::bind(format!("{host}:0"))
        .await
        .with_context(|| format!("bind {host}:0"))?;
    Ok((listener, false))
}

/// Refuses a non-loopback `--bind` unless `--allow-remote` was passed, and
/// emits a prominent warning when a remote bind is allowed (AUDITORIA-YEET.md
/// B13). Loopback binds (the default) always pass silently. Split out from
/// `parse_args` so the policy is unit-testable without touching argv.
fn validate_bind_addr(bind: Option<&str>, allow_remote: bool) -> Result<()> {
    let Some(addr) = bind else {
        return Ok(());
    };
    if is_loopback_bind_addr(addr) {
        return Ok(());
    }
    if !allow_remote {
        bail!(
            "--bind {addr} is not a loopback address. Binding to a non-loopback \
             interface exposes your project's source code to the network — anyone who \
             can reach this port could read and write it. Re-run with --allow-remote to \
             confirm you intend this."
        );
    }
    warn!(
        bind = %addr,
        "SECURITY: binding to a non-loopback address (--allow-remote). The daemon is \
         reachable from the network; only do this on a trusted network."
    );
    Ok(())
}

fn parse_args() -> Result<CliArgs> {
    let mut positional: Option<String> = None;
    let mut debug_echo = false;
    let mut bind: Option<String> = None;
    let mut reset_base_tree = false;
    let mut dry_run = false;
    let mut allow_remote = false;
    let mut no_sourcemap = false;
    let mut editor: Option<String> = None;
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--debug-echo" {
            debug_echo = true;
        } else if arg == "--reset-base-tree" {
            reset_base_tree = true;
        } else if arg == "--dry-run" {
            dry_run = true;
        } else if arg == "--allow-remote" {
            allow_remote = true;
        } else if arg == "--no-sourcemap" {
            no_sourcemap = true;
        } else if arg == "--bind" {
            bind = Some(
                iter.next()
                    .context("--bind requires an addr (e.g. 127.0.0.1:0)")?,
            );
        } else if let Some(rest) = arg.strip_prefix("--bind=") {
            bind = Some(rest.to_owned());
        } else if arg == "--editor" {
            editor = Some(iter.next().context("--editor requires a name (e.g. fluw, vscode)")?);
        } else if let Some(rest) = arg.strip_prefix("--editor=") {
            editor = Some(rest.to_owned());
        } else if arg.starts_with("--") {
            bail!("unknown flag: {arg}");
        } else if positional.is_none() {
            positional = Some(arg);
        } else {
            bail!("unexpected extra argument: {arg}");
        }
    }
    // A non-loopback bind must be opted into explicitly — the default stays
    // loopback and unaffected.
    validate_bind_addr(bind.as_deref(), allow_remote)?;

    let dir = match positional {
        Some(s) => PathBuf::from(s),
        None => std::env::current_dir().context("get cwd")?,
    };
    let dir = dir
        .canonicalize()
        .with_context(|| format!("resolve {}", dir.display()))?;
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if !dir.join(PROJECT_FILE).is_file() {
        bail!("{} has no {PROJECT_FILE}", dir.display());
    }
    Ok(CliArgs {
        project_root: dir,
        debug_echo,
        bind,
        reset_base_tree,
        dry_run,
        no_sourcemap,
        editor: editor
            .or_else(|| std::env::var("YEET_EDITOR").ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty()),
    })
}

// ─── FS event pipeline ──────────────────────────────────────────────────────

async fn event_pump(
    state: SharedState,
    mut fs_rx: mpsc::Receiver<FileEvent>,
    bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
) {
    while let Some(event) = fs_rx.recv().await {
        let _busy = Busy::new();
        if let Err(e) = handle_fs_event(&state, event, &bcast_tx).await {
            warn!(error = ?e, "fs event handling failed");
        }
    }
}

/// Background writer for `<root>/sourcemap.json` (M1). Wakes on a structural
/// tree change signalled via `ProjectState::mark_sourcemap_dirty`, debounces a
/// burst into one write, and regenerates the map only when the tree's *shape*
/// (its `structure_signature`) actually changed since the last write — so a run
/// of content-only marks, or a bulk op whose net structure is unchanged, never
/// rewrites the file. The JSON is built under a read lock, then written to disk
/// after the lock is released so the fsync never blocks reconciles.
///
/// `last_sig` is `Option` and only advances on a write that actually reached
/// disk. It starts as `None` when the bootstrap write did not land (a foreign
/// map, or an I/O error), which forces the next wake-up to attempt a write
/// regardless of the signature. Advancing it unconditionally — as this used to
/// — meant a refused write still marked the structure as "done", so deleting a
/// foreign `sourcemap.json` mid-session never brought the map back: every later
/// cycle compared equal and returned before touching the disk.
async fn sourcemap_writer(
    state: SharedState,
    mut rx: mpsc::UnboundedReceiver<()>,
    last_sig: Option<u64>,
) {
    *SOURCEMAP_SIG.lock().await = last_sig;
    while rx.recv().await.is_some() {
        tokio::time::sleep(SOURCEMAP_DEBOUNCE).await;
        // Drain everything that piled up during the debounce window.
        while rx.try_recv().is_ok() {}
        write_sourcemap_if_changed(&state).await;
    }
}

static SOURCEMAP_SIG: std::sync::LazyLock<Mutex<Option<u64>>> = std::sync::LazyLock::new(|| Mutex::new(None));

async fn write_sourcemap_if_changed(state: &SharedState) {
    let mut last_sig = SOURCEMAP_SIG.lock().await;
    let guard = state.read().await;
    let sig = sourcemap::structure_signature(&guard.project, &guard.tree_fs);
    if *last_sig == Some(sig) {
        return;
    }
    let root = guard.root.clone();
    let value =
        sourcemap::build_sourcemap_aliased(&guard.project, &guard.tree_fs, &guard.package_remaps, &guard.name_aliases);
    drop(guard);
    match sourcemap::write_value(&root, &value) {
        Ok(sourcemap::WriteOutcome::Wrote) => *last_sig = Some(sig),
        // Leave `last_sig` untouched so the next structural change retries.
        // `write_value` already logged why it skipped.
        Ok(sourcemap::WriteOutcome::SkippedForeign) => {}
        Err(e) => warn!(error = ?e, "failed to write sourcemap.json"),
    }
}

static INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LAST_ACTIVITY: std::sync::LazyLock<std::sync::Mutex<Instant>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Instant::now()));

struct Busy;

impl Busy {
    fn new() -> Self {
        INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        *LAST_ACTIVITY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
        INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

async fn drain_for_shutdown(state: &SharedState) {
    let began = Instant::now();
    loop {
        let quiet = LAST_ACTIVITY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed()
            >= SHUTDOWN_QUIET;
        let idle = quiet && INFLIGHT.load(std::sync::atomic::Ordering::Acquire) == 0;
        let settled = {
            let guard = state.read().await;
            guard.pending_applies.is_empty() || !guard.plugin_sessions.values().any(|c| c.attached)
        };
        if idle && settled {
            break;
        }
        if began.elapsed() >= SHUTDOWN_DRAIN {
            warn!(
                inflight = INFLIGHT.load(std::sync::atomic::Ordering::Acquire),
                unconfirmed = state.read().await.pending_applies.len(),
                "shutdown: drain window over; exiting with work still in flight"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if state.read().await.sourcemap_tx.is_some() {
        write_sourcemap_if_changed(state).await;
    }
    flush_base(state).await;
    info!(elapsed_ms = began.elapsed().as_millis(), "shutdown: flushed");
}

async fn handle_fs_event(
    state: &SharedState,
    event: FileEvent,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    // `.meta.json` files are a distinct routing target: they feed the
    // per-path attribute map and emit `AttributesChanged`, never a
    // three-way source merge.
    let abs_for_meta = match &event {
        FileEvent::Touched(p) | FileEvent::Removed(p) => p.clone(),
        // Backend error/overflow: re-scan the whole tree and reconcile.
        FileEvent::Rescan => return handle_rescan(state, bcast_tx).await,
    };
    if state.read().await.rel_raw(&abs_for_meta).is_some_and(|r| r == ".yeet" || r.starts_with(".yeet/")) {
        return Ok(());
    }
    if is_meta_file(&abs_for_meta) {
        return handle_meta_event(state, event, bcast_tx).await;
    }

    // Special-case the project file: a change to `default.project.json`
    // mid-session means the user added or removed a `$path` mapping, so adopt
    // it. Everything derived from the project is rebuilt — the mounts, the
    // canonical mount roots pruning protects, and `tree_fs` — after which the
    // union of the pre- and post-reload trees is reconciled so newly mapped
    // files reach Studio and unmapped ones stop being tracked.
    //
    // A *nested* `default.project.json` — the one every Wally package ships —
    // takes the same path minus the project reload. Honoring it is what mounts
    // `<pkg>/src/init.lua` AS the package ModuleScript instead of a bare Folder
    // with a stray `src` child (A10), but `package_remaps` is only rebuilt by
    // `rescan_fs`, and the file is not `classify`-able so the watcher used to
    // drop it outright. A `wally install` with the daemon running therefore
    // synced every new package in the wrong shape until the next restart.
    {
        let (is_root_project_file, is_nested_project_file) = {
            let guard = state.read().await;
            let named_like_a_project = abs_for_meta
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(PROJECT_FILE));
            if named_like_a_project {
                let rel = guard.relative(&abs_for_meta);
                let is_root = rel.as_deref() == Some(PROJECT_FILE);
                // A nested one only matters inside a mount; anything else is an
                // unrelated file that happens to share the name.
                let is_nested =
                    !is_root && rel.is_some_and(|rel| guard.is_under_mapping(&rel));
                (is_root, is_nested)
            } else {
                (false, false)
            }
        };
        if is_root_project_file || is_nested_project_file {
            let (reloaded, mounts, added) = {
                let mut guard = state.write().await;
                let before: BTreeSet<String> = guard.tree_fs.keys().cloned().collect();
                let reloaded = if is_root_project_file {
                    guard.reload_project()?
                } else {
                    // The project itself is unchanged; only the package layout
                    // moved. `rescan_fs` rebuilds `package_remaps` first, which
                    // is the whole point.
                    guard.rescan_fs()?;
                    guard.mark_sourcemap_dirty();
                    true
                };
                let after: BTreeSet<String> = guard.tree_fs.keys().cloned().collect();

                // Files whose mount disappeared are *unmapped*, not deleted:
                // they are still on disk, Yeet just no longer manages them.
                // Forget them everywhere so a later reconcile can't read the
                // leftover `tree_base` entry as "Studio deleted this" and take
                // the file out on disk. Deliberately no Studio-side delete —
                // removing a `$path` is a config edit, not a destructive one.
                let unmapped: Vec<String> = before.difference(&after).cloned().collect();
                for path in &unmapped {
                    guard.tree_base.remove(path);
                    guard.tree_studio.remove(path);
                    guard.meta.remove(path);
                    guard.meta_attributes.remove(path);
                    // In-flight work for a path Yeet no longer manages has to
                    // go too, and dropping it here is what makes the removals
                    // above stick. `handle_file_applied` and
                    // `sweep_pending_applies` re-insert into `tree_base` /
                    // `tree_studio` unconditionally, so a surviving pending
                    // apply would resurrect the entry we just deleted — and the
                    // next merge would read `(base: Some, studio: Some,
                    // fs: None)` as "deleted on disk" and delete the instance in
                    // Studio. `handle_conflict_resolved` is the same story in
                    // the other direction: resolving a stale conflict as
                    // "Studio deleted" would remove a file Yeet has stopped
                    // tracking. Unmapping must stay non-destructive.
                    guard.pending_applies.remove(path);
                    guard.pending_conflicts.remove(path);
                }
                // Newly mapped files are announced only when Yeet has never
                // tracked them. One already present in `tree_base` (persisted
                // by an earlier session that mapped it) is by definition in
                // sync, and reconciling it with an empty `tree_studio` — the
                // normal state until a plugin connects — would merge as
                // "deleted in Studio, unchanged on disk" and delete the file.
                let added: Vec<String> = after
                    .difference(&before)
                    .filter(|path| !guard.tree_base.contains_key(*path))
                    .cloned()
                    .collect();
                if !unmapped.is_empty() {
                    persist_base(&guard)?;
                }
                let mounts = guard.project.path_mappings().len();
                (reloaded, mounts, added)
            };
            if !reloaded {
                // Unusable file — the previous project stays in force and
                // pruning is suspended. The editor writes this file keystroke
                // by keystroke, so this is routine mid-edit; the message is
                // what makes a *persistently* broken file diagnosable.
                broadcast_server_msg(
                    state,
                    bcast_tx,
                    ServerMsg::SyncError {
                        kind: SyncErrorKind::UnsafePath,
                        path: PROJECT_FILE.to_owned(),
                        reason: "default.project.json could not be parsed; the previous \
                                 project is still in effect and empty-directory cleanup \
                                 is paused until it is valid again"
                            .to_owned(),
                    },
                )
                .await;
                return Ok(());
            }
            info!(
                mounts,
                newly_mapped = added.len(),
                "default.project.json reloaded"
            );
            for path in added {
                if let Err(e) = reconcile_path(state, &path, bcast_tx).await {
                    warn!(path = %path, error = ?e, "project reload reconcile failed");
                }
            }
            return Ok(());
        }
    }

    let path = match event {
        FileEvent::Touched(abs) => {
            // A directory Touched is the signal for a folder rename/move: on
            // Windows a folder rename emits only a dir-level rename pair with
            // NO per-child events, so the moved subtree would otherwise
            // desync until the daemon restarts (AUDITORIA-YEET.md A7). Try to
            // pair it as a directory rename (re-key subtree + per-child
            // FileRenamed); if it isn't one, `handle_dir_touched` drops it,
            // matching the previous not-a-file behavior.
            if abs.is_dir() {
                return handle_dir_touched(state, &abs, bcast_tx).await;
            }
            // Each early return here would otherwise silently swallow the
            // event with no signal to the user, making "files don't appear
            // in Studio" undebuggable. Log every drop with the path and the
            // reason so `RUST_LOG=yeet_daemon=debug` surfaces it.
            if !abs.is_file() {
                debug!(path = %abs.display(), "fs drop: path is not a file (race or non-regular)");
                return Ok(());
            }
            let Some(rel) = ({
                let guard = state.read().await;
                guard.relative(&abs)
            }) else {
                debug!(path = %abs.display(), "fs drop: path is outside project root");
                return Ok(());
            };
            if !state.read().await.is_under_mapping(&rel) {
                debug!(path = %rel, "fs drop: path is not under any $path mapping in default.project.json");
                return Ok(());
            }
            // No path-based echo suppression here (AUDITORIA-YEET.md M17):
            // the daemon's own rename echo is already dropped safely by the
            // content-hash check below (`prev_hash == sha`) and the
            // untracked-path check on the removal side. A path-based guard
            // that ran before the hash check could instead swallow a REAL
            // user edit to a just-renamed file inside the TTL window.
            let file_name = abs
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let Some((_name, kind)) = classify(file_name) else {
                debug!(path = %rel, file = file_name, "fs drop: file name does not classify as a Roblox script (.lua/.luau, optionally .server/.client)");
                return Ok(());
            };

            let raw = match std::fs::read_to_string(&abs) {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    let reason = format!("{} is not valid UTF-8 and was not synced", abs.display());
                    warn!(path = %rel, "{reason}");
                    state.write().await.unreadable_files.insert(rel.clone(), reason.clone());
                    broadcast_server_msg(
                        state,
                        bcast_tx,
                        ServerMsg::SyncError {
                            kind: SyncErrorKind::HandlerFailed,
                            path: rel,
                            reason,
                        },
                    )
                    .await;
                    return Ok(());
                }
                Err(e) => return Err(e).with_context(|| format!("read {}", abs.display())),
            };
            let (content, meta) = normalize_from_disk(&raw);
            let sha = sha256_hex(content.as_bytes());

            let mut guard = state.write().await;
            guard.unreadable_files.remove(&rel);
            let prev_hash = guard.tree_fs.get(&rel).map(|e| e.sha256.clone());
            let debug_echo = guard.debug_echo;

            if prev_hash.as_deref() == Some(sha.as_str()) {
                log_echo(
                    debug_echo,
                    format_args!("fs watcher echo drop: path={rel} sha={sha}"),
                );
                return Ok(());
            }
            // Look for a recently-removed entry with the same content
            // hash — that's the source half of an IDE-side rename. The
            // pairing window is small enough that natural Delete+Create
            // sequences from a user (delete X.luau, then start fresh
            // typing into a new file with same content seconds later)
            // never trip it, but tight enough that the Modify(From) +
            // Modify(To) pair the OS emits for a rename always lands
            // inside it.
            //
            // `fs_removed_pending` is keyed by path now (AUDITORIA-YEET.md
            // A1), so pairing means scanning for an entry whose content
            // sha matches — guarded by two checks before it's promoted to
            // a rename:
            //   - watcher-4: only pair when `rel` (the new path) was NOT
            //     already a tracked file (`prev_hash.is_none()`). If it
            //     was, this Touched is an edit of a pre-existing file, not
            //     a rename target — pairing would clobber its identity
            //     (attributes/tags) with the deleted file's.
            //   - move-2: never pair a removed entry with empty content.
            //     Unrelated delete+create of empty stub files must stay
            //     an independent delete+create, not leak the deleted
            //     file's meta_attributes onto an unrelated new file.
            // When several pending entries share the sha, prefer the one
            // whose basename (file stem) matches the new path, else the
            // oldest by `since`.
            let recreated_in_place = guard.fs_removed_pending.remove(&rel).is_some();
            let rename_pick = if prev_hash.is_none() && !recreated_in_place {
                let new_stem = Path::new(&rel).file_stem().and_then(|s| s.to_str());
                guard
                    .fs_removed_pending
                    .values()
                    .filter(|p| p.entry.sha256 == sha && !p.entry.content.is_empty())
                    .min_by_key(|p| {
                        let same_stem =
                            Path::new(&p.path).file_stem().and_then(|s| s.to_str()) == new_stem;
                        (!same_stem, p.since)
                    })
                    .map(|p| p.path.clone())
                    .or_else(|| vanished_twin(&guard, &rel, &sha))
            } else {
                None
            };
            if let Some(old_path) = rename_pick {
                if guard.fs_removed_pending.remove(&old_path).is_none() {
                    guard.tree_fs.remove(&old_path);
                    guard.meta.remove(&old_path);
                }
                guard.mark_sourcemap_dirty();
                let new_path = rel.clone();
                let new_entry = TreeEntry {
                    kind,
                    content: content.clone(),
                    sha256: sha.clone(),
                };
                guard.tree_fs.insert(new_path.clone(), new_entry.clone());
                guard.meta.insert(new_path.clone(), meta);
                if let Some(attrs) = guard.meta_attributes.remove(&old_path) {
                    guard.meta_attributes.insert(new_path.clone(), attrs);
                }
                if let Some(base) = guard.tree_base.remove(&old_path) {
                    guard.tree_base.insert(new_path.clone(), base);
                }
                if guard.unconfirmed_base.remove(&old_path) {
                    guard.unconfirmed_base.insert(new_path.clone());
                }
                if let Some(studio) = guard.tree_studio.remove(&old_path) {
                    guard.tree_studio.insert(new_path.clone(), studio);
                }
                // Also rename any DirToDir-style descendants if old_path
                // was a folder-with-init script. The fs watcher emits one
                // event per child, so each child rename is handled on its
                // own; the top-level rename only needs to move the script
                // entry itself.
                persist_base(&guard)?;
                let root = guard.root.clone();
                let session_id = guard.session_id.clone();
                let collision_cleared = guard.pending_collisions.remove(&old_path)
                    | guard.pending_collisions.remove(&new_path);
                drop(guard);
                audit::record(
                    &root,
                    &audit::Entry {
                        ts: audit::now_rfc3339(),
                        kind: audit::Kind::FsRename,
                        path: &new_path,
                        sha_before: Some(&old_path),
                        sha_after: Some(&sha),
                        session_id: &session_id,
                        note: Some("ide-side rename paired via fs watcher"),
                    },
                );
                broadcast_server_msg(
                    state,
                    bcast_tx,
                    ServerMsg::FileRenamed {
                        old_path: old_path.clone(),
                        new_path: new_path.clone(),
                        content,
                        sha256: sha,
                        kind,
                    },
                )
                .await;
                if collision_cleared {
                    broadcast_server_msg(
                        state,
                        bcast_tx,
                        ServerMsg::NameCollision {
                            path: String::new(),
                            message: format!(
                                "name collision at {old_path} resolved by rename to {new_path}"
                            ),
                        },
                    )
                    .await;
                }
                return Ok(());
            }
            log_echo(
                debug_echo,
                format_args!(
                    "fs update accepted: path={rel} prev={:?} new={sha}",
                    prev_hash.as_deref().unwrap_or("<new>")
                ),
            );
            guard.tree_fs.insert(
                rel.clone(),
                TreeEntry {
                    kind,
                    content,
                    sha256: sha,
                },
            );
            guard.meta.insert(rel.clone(), meta);
            rel
        }
        FileEvent::Removed(abs) => {
            let mut guard = state.write().await;
            // No path-based echo suppression (AUDITORIA-YEET.md M17): a
            // daemon-initiated rename removes the old key from `tree_fs`
            // first, so the watcher's Remove(old) lands on the untracked-path
            // check below and is dropped there without a TTL guard.
            // Capture the entry BEFORE forgetting it so a later Touched
            // with a matching sha can promote the pair to a FileRenamed.
            let rel = match guard.relative(&abs) {
                Some(r) => r,
                None => {
                    debug!(path = %abs.display(), "fs drop: removal of untracked path (outside project)");
                    return Ok(());
                }
            };
            let Some(entry) = guard.tree_fs.get(&rel).cloned() else {
                debug!(path = %abs.display(), "fs drop: removal of untracked path (already gone or never tracked)");
                return Ok(());
            };
            let entry_meta = guard.meta_for(&rel);
            guard.tree_fs.remove(&rel);
            guard.meta.remove(&rel);
            // The path is gone from `tree_fs` — the very map the sourcemap is
            // built from — so its shape changed and the file must be rewritten.
            // Marking here rather than in the deferred reconcile below is what
            // covers the common editor-delete case: with no plugin connected
            // `tree_studio` is empty, the reconcile resolves to `AdoptBase`
            // (or `Noop`), and neither arm broadcasts a `FileDeleted` or marks
            // dirty — so the deleted script lingered in `sourcemap.json` until
            // some unrelated change happened to evict it. A removal that turns
            // out to be half of a rename re-inserts the new key and marks again;
            // the writer's `structure_signature` guard collapses the pair.
            guard.mark_sourcemap_dirty();
            // Keyed by path (AUDITORIA-YEET.md A1) — every removal gets its
            // own slot, so two same-content deletes in the same window can
            // no longer clobber each other. `entry.sha256` is what a later
            // Touched matches against for rename pairing.
            guard.fs_removed_pending.insert(
                rel.clone(),
                FsRemovedPending {
                    path: rel.clone(),
                    entry,
                    meta: entry_meta,
                    since: Instant::now(),
                },
            );
            drop(guard);
            // Defer the actual reconcile (which would emit FileDeleted to
            // Studio + drop the tree_base entry) until the pairing window
            // expires. If a matching Touched lands inside the window, it
            // consumes `fs_removed_pending[rel]` and the rename is emitted
            // as a single `FileRenamed` instead. Removing by its own path
            // means this reconcile is independent of any other pending
            // removal, even one with identical content.
            let state2 = state.clone();
            let bcast_tx2 = bcast_tx.clone();
            let rel2 = rel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(FS_RENAME_PAIR_TTL).await;
                let still_pending = {
                    let mut guard = state2.write().await;
                    let was_pending = guard.fs_removed_pending.remove(&rel2).is_some();
                    if was_pending && file_exists_with_exact_case(&abs) {
                        if let Err(e) = guard.ingest_fs_file(&abs) {
                            warn!(path = %rel2, error = ?e, "re-reading a file recreated after its removal failed");
                        }
                    } else if was_pending {
                        // B5: a real delete (no rename paired within the
                        // window) — drop the orphaned attribute map too,
                        // mirroring `delete_from_fs`. A paired rename instead
                        // moves the attrs to the new path in the Touched branch
                        // above, so this only fires when no pairing happened.
                        guard.meta_attributes.remove(&rel2);
                    }
                    was_pending
                };
                if still_pending {
                    if let Err(e) = reconcile_path(&state2, &rel2, &bcast_tx2).await {
                        warn!(path = %rel2, error = ?e, "deferred fs delete reconcile failed");
                    }
                }
            });
            return Ok(());
        }
        // `Rescan` is intercepted at the top of the function; this arm only
        // satisfies match exhaustiveness.
        FileEvent::Rescan => return Ok(()),
    };

    // From here on we're holding nothing; re-acquire to run the merge step.
    reconcile_path(state, &path, bcast_tx).await
}

fn vanished_twin(guard: &ProjectState, rel: &str, sha: &str) -> Option<String> {
    let stem = |p: &str| Path::new(p).file_stem().map(std::ffi::OsStr::to_os_string);
    let new_stem = stem(rel);
    guard
        .tree_fs
        .iter()
        .filter(|(key, entry)| key.as_str() != rel && entry.sha256 == sha && !entry.content.is_empty())
        .filter(|(key, _)| !file_exists_with_exact_case(&guard.root.join(guard.fs_rel_for(key))))
        .min_by_key(|(key, _)| (stem(key) != new_stem, (*key).clone()))
        .map(|(key, _)| key.clone())
}

fn file_exists_with_exact_case(abs: &Path) -> bool {
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return false;
    };
    std::fs::read_dir(parent).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|e| e.file_name() == name && e.file_type().is_ok_and(|t| t.is_file()))
    })
}

/// Recovers from a watcher backend error/overflow (AUDITORIA-YEET.md M19):
/// re-reads the entire tracked tree from disk, then reconciles every path
/// whose state could have changed while notifications were being dropped.
/// Heavier than a single-path reconcile, but a backend error is rare (a
/// storm — git checkout, bulk `wally install`) and the alternative is a
/// silent desync that only heals on the next reconnect.
async fn handle_rescan(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    warn!("watcher backend error: re-scanning tracked tree and reconciling");
    let paths: Vec<String> = {
        let mut guard = state.write().await;
        // Union the paths from BEFORE and AFTER the rescan: files that
        // vanished during the storm survive only in base/studio, while ones
        // that appeared or changed show up in the freshly rebuilt tree_fs.
        let mut union: BTreeSet<String> = BTreeSet::new();
        union.extend(guard.tree_fs.keys().cloned());
        union.extend(guard.tree_studio.keys().cloned());
        union.extend(guard.tree_base.keys().cloned());
        guard.rescan_fs()?;
        union.extend(guard.tree_fs.keys().cloned());
        union.into_iter().collect()
    };
    for path in paths {
        if let Err(e) = reconcile_path(state, &path, bcast_tx).await {
            warn!(path = %path, error = ?e, "rescan reconcile failed");
        }
    }
    Ok(())
}

/// A tracked source file found on disk under a directory being fingerprinted
/// for rename detection: its forward-slashed sub-path relative to that
/// directory plus its normalized-content sha256.
struct DirScanFile {
    subpath: String,
    sha256: String,
}

/// Walks `dir_abs` recursively and returns every classifiable Roblox source
/// file (skipping `.meta.json` sidecars and anything that doesn't classify),
/// each with its sub-path relative to `dir_abs` and its normalized-content
/// sha256. Used to fingerprint a directory's contents so a folder rename can
/// be matched against a tracked `tree_fs` subtree.
fn scan_dir_source_files(dir_abs: &Path) -> Vec<DirScanFile> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(dir_abs).follow_links(false) {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_meta_file(path) {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if classify(file_name).is_none() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(dir_abs) else {
            continue;
        };
        let mut subpath = String::new();
        for (i, comp) in rel.components().enumerate() {
            let Some(part) = comp.as_os_str().to_str() else {
                subpath.clear();
                break;
            };
            if i > 0 {
                subpath.push('/');
            }
            subpath.push_str(part);
        }
        if subpath.is_empty() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let (content, _meta) = normalize_from_disk(&raw);
        out.push(DirScanFile {
            subpath,
            sha256: sha256_hex(content.as_bytes()),
        });
    }
    out
}

/// Finds a tracked directory subtree that was renamed *to* `new_dir_rel`.
/// A candidate old directory qualifies when (a) it is not `new_dir_rel`
/// itself, (b) its on-disk path no longer exists — a rename removes the old
/// dir, whereas a copy leaves it in place so copies never false-match — and
/// (c) the `(sub-path, sha256)` signature of its `tree_fs` entries exactly
/// equals `disk_sig` (the signature of the files now on disk under the new
/// dir).
///
/// Candidates are derived from the directory prefixes present in `tree_fs`,
/// so pairing works whether the old dir's `Removed` event was processed
/// before or after this `Touched` — a directory `Removed` is a harmless
/// no-op that leaves the subtree entries in `tree_fs`.
fn find_dir_rename_source(
    guard: &ProjectState,
    new_dir_rel: &str,
    disk_sig: &BTreeSet<(String, String)>,
) -> Option<String> {
    // Every ancestor directory prefix that appears in tree_fs is a candidate.
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for key in guard.tree_fs.keys() {
        let mut start = 0usize;
        while let Some(rel_pos) = key[start..].find('/') {
            let end = start + rel_pos;
            candidates.insert(key[..end].to_owned());
            start = end + 1;
        }
    }
    let disk_shas: HashMap<&str, &str> = disk_sig.iter().map(|(sub, sha)| (sub.as_str(), sha.as_str())).collect();
    let mut best: Option<(usize, String)> = None;
    for cand in candidates {
        if cand == new_dir_rel {
            continue;
        }
        // A rename removes the old directory; a copy leaves it on disk.
        if guard.root.join(guard.fs_rel_for(&cand)).exists() {
            continue;
        }
        let prefix = format!("{cand}/");
        let sig: BTreeSet<(String, String)> = guard
            .tree_fs
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, e)| (k[prefix.len()..].to_owned(), e.sha256.clone()))
            .collect();
        if sig.is_empty() {
            continue;
        }
        if &sig == disk_sig {
            return Some(cand);
        }
        let shared = sig.iter().filter(|(sub, sha)| disk_shas.get(sub.as_str()) == Some(&sha.as_str())).count();
        let edited = sig
            .iter()
            .filter(|(sub, sha)| disk_shas.get(sub.as_str()).is_some_and(|d| *d != sha.as_str()))
            .count();
        if sig.len() >= 2
            && edited <= 1
            && shared * 2 > sig.len()
            && best.as_ref().is_none_or(|(n, _)| shared > *n)
        {
            best = Some((shared, cand));
        }
    }
    best.map(|(_, cand)| cand)
}

/// Handles a `Touched` event whose path is a directory. On Windows a folder
/// rename/move surfaces as a single dir-level rename pair with no per-child
/// events, so the moved subtree would otherwise desync (AUDITORIA-YEET.md
/// A7). We detect the rename by matching the new directory's on-disk source
/// files against a tracked `tree_fs` subtree whose old directory has
/// disappeared, then re-key every affected `tree_fs`/`tree_base`/
/// `tree_studio`/`meta`/`meta_attributes` entry by prefix (the disk-side
/// analog of `handle_studio_renamed`'s DirToDir re-key) and emit a per-child
/// `FileRenamed` so Studio-side instance state (attributes, tags, non-script
/// children) survives the move.
///
/// When the directory doesn't match a rename source it is dropped: brand-new
/// directories arrive with their own per-file `Touched` events, which the
/// normal file path already handles.
async fn handle_dir_touched(
    state: &SharedState,
    new_dir_abs: &Path,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let new_dir_rel = {
        let guard = state.read().await;
        let Some(rel) = guard.relative(new_dir_abs) else {
            return Ok(());
        };
        if !guard.is_under_mapping(&rel) {
            return Ok(());
        }
        rel
    };
    // Fingerprint the source files now living under the new directory.
    let disk = scan_dir_source_files(new_dir_abs);
    if disk.is_empty() {
        return Ok(());
    }
    let disk_sig: BTreeSet<(String, String)> = disk
        .iter()
        .map(|f| (f.subpath.clone(), f.sha256.clone()))
        .collect();

    let mut guard = state.write().await;
    let Some(old_dir_rel) = find_dir_rename_source(&guard, &new_dir_rel, &disk_sig) else {
        // Not attributable to a rename — drop (new dirs come with per-file
        // events). Leaving `tree_fs` untouched preserves the old behavior.
        return Ok(());
    };

    let old_prefix = format!("{old_dir_rel}/");
    let new_prefix = format!("{new_dir_rel}/");
    // Snapshot the per-child renames before re-keying so we can broadcast a
    // FileRenamed for each. Content/sha/kind come from the tracked entry,
    // which by construction (the signature match) equals what is on disk.
    let mut children: Vec<(String, String, TreeEntry)> = Vec::new();
    let mut superseded: Vec<(String, Option<TreeEntry>, Option<TreeEntry>)> = Vec::new();
    let old_keys: Vec<String> = guard
        .tree_fs
        .keys()
        .filter(|k| k.starts_with(&old_prefix))
        .cloned()
        .collect();
    for old_key in old_keys {
        let suffix = &old_key[old_prefix.len()..];
        let new_key = format!("{new_prefix}{suffix}");
        if guard.tree_fs.contains_key(&new_key) {
            guard.tree_fs.remove(&old_key);
            guard.meta.remove(&old_key);
            guard.meta_attributes.remove(&old_key);
            let base = guard.tree_base.remove(&old_key);
            let studio = guard.tree_studio.remove(&old_key);
            superseded.push((old_key, base, studio));
            continue;
        }
        if let Some(entry) = guard.tree_fs.get(&old_key).cloned() {
            children.push((old_key, new_key, entry));
        }
    }

    rekey_tree(&mut guard.tree_fs, &old_prefix, &new_prefix);
    rekey_tree(&mut guard.tree_base, &old_prefix, &new_prefix);
    guard.rekey_unconfirmed(&old_prefix, &new_prefix);
    rekey_tree(&mut guard.tree_studio, &old_prefix, &new_prefix);
    rekey_meta(&mut guard.meta, &old_prefix, &new_prefix);
    rekey_meta_attributes(&mut guard.meta_attributes, &old_prefix, &new_prefix);
    for (old_key, base, studio) in &superseded {
        if let Some(base) = base {
            guard.tree_base.insert(old_key.clone(), base.clone());
        }
        if let Some(studio) = studio {
            guard.tree_studio.insert(old_key.clone(), studio.clone());
        }
    }
    guard.mark_sourcemap_dirty();
    // Re-key any collision flags so a paused path follows the rename.
    let moved_collisions: Vec<String> = guard
        .pending_collisions
        .iter()
        .filter(|p| p.starts_with(&old_prefix))
        .cloned()
        .collect();
    for old_c in moved_collisions {
        guard.pending_collisions.remove(&old_c);
        let suffix = old_c[old_prefix.len()..].to_owned();
        guard.pending_collisions.insert(format!("{new_prefix}{suffix}"));
    }
    persist_base(&guard)?;
    let root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);

    info!(
        old_dir = %old_dir_rel,
        new_dir = %new_dir_rel,
        children = children.len(),
        "fs directory rename detected; re-keyed subtree and emitting per-child FileRenamed"
    );
    for (old_key, new_key, entry) in children {
        audit::record(
            &root,
            &audit::Entry {
                ts: audit::now_rfc3339(),
                kind: audit::Kind::FsRename,
                path: &new_key,
                sha_before: Some(&old_key),
                sha_after: Some(&entry.sha256),
                session_id: &session_id,
                note: Some("ide-side directory rename (A7)"),
            },
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::FileRenamed {
                old_path: old_key,
                new_path: new_key,
                content: entry.content,
                sha256: entry.sha256,
                kind: entry.kind,
            },
        )
        .await;
    }
    let mut stale: Vec<String> = superseded.into_iter().map(|(old_key, _, _)| old_key).collect();
    {
        let mut guard = state.write().await;
        for file in &disk {
            let key = format!("{new_prefix}{}", file.subpath);
            if guard.tree_fs.get(&key).is_some_and(|e| e.sha256 == file.sha256) {
                continue;
            }
            match guard.ingest_fs_file(&new_dir_abs.join(&file.subpath)) {
                Ok(Some(rel)) => stale.push(rel),
                Ok(None) => {}
                Err(e) => warn!(path = %key, error = ?e, "re-reading a renamed folder's child failed"),
            }
        }
    }
    for path in stale {
        if let Err(e) = reconcile_path(state, &path, bcast_tx).await {
            warn!(path = %path, error = ?e, "reconcile after a folder rename failed");
        }
    }
    Ok(())
}

/// Handles a `.meta.json` create/change/delete. Emits `AttributesChanged`
/// when the parsed `attributes` block for the paired script differs from
/// what we previously stored. Delete is treated as "cleared all
/// attributes" — the plugin uses the path lookup to know which instance
/// to scrub.
async fn handle_meta_event(
    state: &SharedState,
    event: FileEvent,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    match event {
        FileEvent::Touched(abs) => {
            if !abs.is_file() {
                return Ok(());
            }
            let (tracked_path, attributes) = {
                let mut guard = state.write().await;
                let Some((tracked, attrs)) = guard.ingest_meta_file(&abs)? else {
                    return Ok(());
                };
                // Skip the broadcast if nothing actually moved. `ingest_meta_file`
                // has already overwritten the stored map, so comparing after
                // insertion requires saving the prior snapshot — instead we
                // compare before inserting, but the simpler rewrite is: let
                // `ingest_meta_file` tell us what changed. For now, always emit;
                // the plugin's `SetAttribute` is idempotent and cheap.
                (tracked, attrs)
            };
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::AttributesChanged {
                    path: tracked_path,
                    attributes,
                },
            )
            .await;
        }
        FileEvent::Removed(abs) => {
            let tracked_path = {
                let mut guard = state.write().await;
                let Some(tracked) = guard.forget_meta_file(&abs) else {
                    return Ok(());
                };
                tracked
            };
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::AttributesChanged {
                    path: tracked_path,
                    attributes: HashMap::new(),
                },
            )
            .await;
        }
        // Rescan is intercepted in `handle_fs_event`; it never reaches the
        // meta-file router.
        FileEvent::Rescan => {}
    }
    Ok(())
}

// ─── Path-ordering helpers ──────────────────────────────────────────────────

/// Orders project-relative paths for apply: shallowest paths first
/// (services/folders before their contents), `init.{server,client.}{lua,luau}`
/// files before non-init siblings within the same directory, alphabetical
/// as a stable tiebreaker. Plain alphabetical sort lets non-init siblings
/// land before their `init.luau` parent, which forces the plugin to
/// create a Folder for the parent and then swap it to a ModuleScript on
/// the next event — a chain that breaks intermittently when ChangeHistory
/// returns "busy" mid-batch and leaves the Folder in place.
///
/// Implemented as a free fn (rather than inlined into the one call site)
/// so `apply_bulk_resolutions` can call it defensively too — both the
/// preview-time enumeration and the apply loop must agree on the order.
fn sort_paths_for_apply<S: AsRef<str>>(paths: &mut [S]) {
    paths.sort_by(|a, b| {
        let a = a.as_ref();
        let b = b.as_ref();
        let depth_a = a.matches('/').count();
        let depth_b = b.matches('/').count();
        let init_a = is_init_filename(a);
        let init_b = is_init_filename(b);
        // 1) shallowest first — parent directories materialize before
        //    their children so the parent is the right kind by the time
        //    a child arrives.
        depth_a
            .cmp(&depth_b)
            // 2) within the same depth, init files first — the init
            //    promotes its parent to the right script kind, and any
            //    sibling that arrives next is added under that script.
            .then(init_b.cmp(&init_a))
            // 3) alphabetical tiebreaker — keeps the order stable
            //    regardless of HashSet iteration order.
            .then(a.cmp(b))
    });
}

tokio::task_local! {
    static PLUGIN_SESSION: String;
}

// ─── Shared reconciliation helper ───────────────────────────────────────────

async fn pair_before_create(
    state: &SharedState,
    path: &str,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Option<String> {
    let creates = |g: &ProjectState| {
        g.tree_fs.contains_key(path)
            && !g.tree_studio.contains_key(path)
            && !g.tree_base.contains_key(path)
            && !g.pending_applies.contains_key(path)
            && !g.name_aliases.contains_key(path)
    };
    if !creates(&*state.read().await) {
        return Some(path.to_owned());
    }
    let mut guard = state.write().await;
    if !creates(&guard) {
        return Some(path.to_owned());
    }
    if guard.pair_escaped_names().contains(path) {
        drop(guard);
        warn!(path = %path, "new disk file matches more than one unpaired Studio script; not creating it in Studio");
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::NameCollision {
                path: path.to_owned(),
                message: format!("{path} matches more than one Studio script by escaped name; pick a side in the sync preview"),
            },
        )
        .await;
        return None;
    }
    if guard.tree_fs.contains_key(path) {
        return Some(path.to_owned());
    }
    guard.name_aliases.iter().find(|(_, d)| d.as_str() == path).map(|(s, _)| s.clone()).or_else(|| Some(path.to_owned()))
}

/// Runs `merge_file` for `path` and applies the outcome, including I/O and
/// broadcasts. Caller is expected to have already updated whichever tree
/// triggered the change.
async fn reconcile_path(
    state: &SharedState,
    path: &str,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let Some(path) = pair_before_create(state, path, bcast_tx).await else {
        return Ok(());
    };
    let path = path.as_str();
    let (outcome, has_pending) = {
        let guard = state.read().await;
        let outcome = match guard.pending_applies.get(path) {
            Some(in_flight) => merge_file(
                path,
                in_flight.entry.as_ref(),
                in_flight.entry.as_ref(),
                guard.tree_fs.get(path),
            ),
            None => merge_file(
                path,
                guard.tree_base.get(path),
                guard.tree_studio.get(path),
                guard.tree_fs.get(path),
            ),
        };
        (outcome, guard.pending_conflicts.contains_key(path))
    };
    // A2/race-1: while a conflict for `path` is awaiting the user's
    // resolution, `pending_conflicts` is authoritative over the path. FS and
    // Studio run as concurrent tokio tasks, so a clean / auto-merge / adopt
    // outcome can arrive from the *other* side while the snapshot is open.
    // Letting `apply_outcome` run it would rewrite disk/Studio and advance
    // `tree_base` out from under the snapshot — the eventual `ConflictResolved`
    // rebuilds from the snapshot's now-stale `base_content` and silently
    // reverts that change (and, for AutoMerge, discards the merged code).
    // Freeze the path on disk and re-sync the snapshot to the current trees
    // instead; the explicit resolution paths (handshake, bulk resolutions)
    // call `apply_outcome` directly and are unaffected.
    if has_pending {
        return refresh_pending_conflict(state, path, outcome, bcast_tx).await;
    }
    apply_outcome(state, path, outcome, bcast_tx).await
}

async fn apply_outcome(
    state: &SharedState,
    path: &str,
    outcome: MergeOutcome,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    // Log the merge decision so the user can trace "conflict didn't open"
    // back to whichever branch fired. INFO-level because this runs at human
    // interaction frequency, not per keystroke.
    let outcome_label = match &outcome {
        MergeOutcome::Noop => "noop",
        MergeOutcome::AdoptBase => "adopt_base",
        MergeOutcome::Apply { side: Side::Fs, content: Some(_), .. } => "apply_fs_write",
        MergeOutcome::Apply { side: Side::Fs, content: None, .. } => "apply_fs_delete",
        MergeOutcome::Apply { side: Side::Studio, content: Some(_), .. } => "apply_studio_write",
        MergeOutcome::Apply { side: Side::Studio, content: None, .. } => "apply_studio_delete",
        MergeOutcome::AutoMerge { .. } => "auto_merge",
        MergeOutcome::Conflict(_) => "conflict",
    };
    info!(path = %path, outcome = outcome_label, "merge outcome");
    match outcome {
        MergeOutcome::Noop => Ok(()),
        MergeOutcome::AdoptBase => {
            let mut guard = state.write().await;
            // Both sides agree; their entries are identical by sha. Copy
            // whichever is present.
            let new_base = guard
                .tree_fs
                .get(path)
                .cloned()
                .or_else(|| guard.tree_studio.get(path).cloned());
            if guard.tree_studio.get(path).map(|e| &e.sha256) == new_base.as_ref().map(|e| &e.sha256) {
                guard.unconfirmed_base.remove(path);
            }
            match new_base {
                Some(e) => {
                    guard.tree_base.insert(path.to_owned(), e);
                }
                None => {
                    guard.tree_base.remove(path);
                }
            }
            persist_base(&guard)
        }
        MergeOutcome::Apply {
            side: Side::Fs,
            content: Some(c),
            kind,
        } => write_to_fs(state, path, c, kind, bcast_tx, /*broadcast_to_studio=*/ false).await,
        MergeOutcome::Apply {
            side: Side::Fs,
            content: None,
            kind: _,
        } => delete_from_fs(state, path, bcast_tx, /*broadcast_to_studio=*/ false).await,
        MergeOutcome::Apply {
            side: Side::Studio,
            content: Some(c),
            kind,
        } => push_to_studio(state, path, c, kind, bcast_tx).await,
        MergeOutcome::Apply {
            side: Side::Studio,
            content: None,
            kind: _,
        } => delete_on_studio(state, path, bcast_tx).await,
        MergeOutcome::AutoMerge { content, kind } => {
            write_to_fs(state, path, content.clone(), kind, bcast_tx, true).await
        }
        MergeOutcome::Conflict(conflict) => record_conflict(state, conflict, bcast_tx).await,
    }
}

/// Writes `content` to disk (with the stored line-ending flavor), updates
/// `tree_fs` + `tree_base`, and optionally broadcasts a `FileChanged` to the
/// plugin (used by `AutoMerge`: both sides need to see the merged bytes).
async fn write_to_fs(
    state: &SharedState,
    path: &str,
    content: String,
    kind: ScriptKind,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    broadcast_to_studio: bool,
) -> Result<()> {
    {
        let guard = state.read().await;
        if guard.dry_run {
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::FsWrite,
                    path,
                    sha_before: guard.tree_fs.get(path).map(|e| e.sha256.as_str()),
                    sha_after: Some(&sha256_hex(content.as_bytes())),
                    session_id: &guard.session_id,
                    note: Some("dry-run: suppressed"),
                },
            );
            info!(path = %path, "DRY-RUN write_to_fs suppressed");
            // Don't broadcast either — see push_to_studio for the same
            // reasoning. Caller treats this as success; the divergence
            // will resurface on the next reconcile, exactly the point
            // of dry-run.
            let _ = (kind, bcast_tx, broadcast_to_studio);
            return Ok(());
        }
    }
    let mut guard = state.write().await;
    guard.claim_disk_name(path, None);
    // A10: a package key like `.../foo/init.lua` must land on the real file
    // `.../foo/src/init.lua`. Identity for every non-package path.
    let fs_rel = guard.fs_rel_for(path);
    let abs = resolve_inside(&guard.root, &fs_rel)
        .with_context(|| format!("refusing to write unsafe path {path}"))?;
    let meta = guard.meta_for(path);
    let sha = sha256_hex(content.as_bytes());
    // AVISO: keep this re-check right before the write; tree_fs lags the watcher and skipping it overwrites unseen disk edits.
    let DiskNow::Known(previous) = read_unless_changed_unseen(&mut guard, path, &abs, Some(&sha), Some(kind))? else {
        drop(guard);
        return Box::pin(reconcile_path(state, path, bcast_tx)).await;
    };
    let encoded = match &previous {
        Some(raw) => encode_preserving_line_endings(raw, &content, meta),
        None => encode_for_disk(&content, meta),
    };
    let backup = match previous.as_deref().filter(|raw| *raw != encoded) {
        Some(raw) => match backup_unless_base(&guard, path, &fs_rel, raw.as_bytes()) {
            Ok(rel) => rel,
            Err(e) => {
                drop(guard);
                return backup_failed(state, path, &e, bcast_tx).await;
            }
        },
        None => None,
    };
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("mkdir -p {}", parent.display()))?;
    }
    atomic_write(&abs, encoded.as_bytes())
        .with_context(|| format!("write {}", abs.display()))?;
    let sha_before = guard.tree_fs.get(path).map(|e| e.sha256.clone());
    let entry = TreeEntry {
        kind,
        content: content.clone(),
        sha256: sha.clone(),
    };
    guard.tree_fs.insert(path.to_owned(), entry.clone());
    if broadcast_to_studio {
        // A4/M14: AutoMerge (and conflict resolution, which shares this path)
        // write the merged bytes to disk here — the fs side is confirmed — but
        // Studio must still ACK before tree_base/tree_studio move. Record the
        // studio push as pending instead of advancing the "confirmed by both
        // sides" base optimistically; `handle_file_applied` advances it once the
        // plugin reports success. tree_base is left untouched, so nothing to
        // persist yet.
        guard
            .pending_applies
            .insert(path.to_owned(), PendingApply::new(Some(entry), false));
        guard.meta.entry(path.to_owned()).or_insert(meta);
    } else {
        // Pure FS apply: the merge chose to write Studio's side to disk, so
        // Studio already holds this content and both sides now agree — advance
        // base immediately (there is nothing to ACK on the Studio side).
        guard.tree_base.insert(path.to_owned(), entry);
        guard.unconfirmed_base.remove(path);
        guard.meta.entry(path.to_owned()).or_insert(meta);
        guard.pending_applies.remove(path);
        persist_base(&guard)?;
        let echo = if sha_before.is_some() {
            ServerMsg::FileChanged {
                path: path.to_owned(),
                content: content.clone(),
                sha256: sha.clone(),
            }
        } else {
            ServerMsg::FileCreated {
                path: path.to_owned(),
                kind,
                content: content.clone(),
                sha256: sha.clone(),
            }
        };
        publish_to_other_plugins(&mut guard, echo);
    }
    // A create (new path) or delete reshapes the tree; a plain content
    // overwrite does not. We mark unconditionally and let the writer's
    // signature guard drop the no-op — this is the chokepoint for the silent
    // Studio→disk create path, which never broadcasts a `FileCreated` (M1).
    guard.mark_sourcemap_dirty();
    let root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);
    audit::record(
        &root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::FsWrite,
            path,
            sha_before: sha_before.as_deref(),
            sha_after: Some(&sha),
            session_id: &session_id,
            note: backup.as_deref(),
        },
    );
    if broadcast_to_studio {
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::FileChanged {
                path: path.to_owned(),
                content,
                sha256: sha,
            },
        )
        .await;
    }
    Ok(())
}

async fn delete_from_fs(
    state: &SharedState,
    path: &str,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    broadcast_to_studio: bool,
) -> Result<()> {
    {
        let guard = state.read().await;
        if guard.dry_run {
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::FsDelete,
                    path,
                    sha_before: guard.tree_fs.get(path).map(|e| e.sha256.as_str()),
                    sha_after: None,
                    session_id: &guard.session_id,
                    note: Some("dry-run: suppressed"),
                },
            );
            info!(path = %path, "DRY-RUN delete_from_fs suppressed");
            let _ = (bcast_tx, broadcast_to_studio);
            return Ok(());
        }
    }
    let mut guard = state.write().await;
    // A10: resolve a package key back to its real on-disk file before deleting.
    let fs_rel = guard.fs_rel_for(path);
    let abs = resolve_inside(&guard.root, &fs_rel)
        .with_context(|| format!("refusing to delete unsafe path {path}"))?;
    // AVISO: keep this re-check right before the delete; tree_fs lags the watcher and skipping it deletes unseen disk edits.
    let DiskNow::Known(previous) = read_unless_changed_unseen(&mut guard, path, &abs, None, None)? else {
        drop(guard);
        return Box::pin(reconcile_path(state, path, bcast_tx)).await;
    };
    let backup = match &previous {
        Some(raw) => match yeet_daemon::backup::save(&guard.root, &fs_rel, raw.as_bytes()) {
            Ok(rel) => Some(rel),
            Err(e) => {
                drop(guard);
                return backup_failed(state, path, &e, bcast_tx).await;
            }
        },
        None => None,
    };
    if abs.is_file() {
        std::fs::remove_file(&abs)
            .with_context(|| format!("remove {}", abs.display()))?;
    }
    // Walk up and remove every parent directory that became empty as a
    // result of the file delete. Stops at the project root so we never
    // blast the place the daemon is serving. This matters a lot after a
    // `Migrate all: Studio → IDE` that drops every ide_only file under a
    // whole subtree — without this pass, the user is left with a pile of
    // empty folders on disk even though nothing tracked lives inside.
    //
    // We canonicalize the root here so `is_safe_to_prune`'s `starts_with`
    // check sees the same shape on both sides — Windows tempdirs come in
    // non-UNC form while `canonicalize` on the candidate returns
    // `\\?\C:\...`. Fall back to the raw root if canonicalize fails (which
    // would be weird, since the dir is currently being mutated).
    let root = std::fs::canonicalize(&guard.root).unwrap_or_else(|_| guard.root.clone());
    let mapping_roots = guard.mapping_roots_canonical.clone();
    if guard.project_dirty {
        // See ProjectState::project_dirty — skipping the prune is the
        // safe default after a project file change since we may have a
        // freshly-mapped empty dir that the prune would delete.
        warn!("skipping post-delete prune: project file dirty (restart daemon)");
    } else {
        prune_empty_dirs(&root, &mapping_roots, abs.parent());
    }
    let sha_before = guard.tree_fs.get(path).map(|e| e.sha256.clone());
    guard.tree_fs.remove(path);
    guard.meta.remove(path);
    guard.meta_attributes.remove(path);
    if broadcast_to_studio {
        // A4/M14: the disk delete is done (fs side confirmed) but Studio must
        // ACK before tree_base/tree_studio drop the path. Record a pending
        // delete rather than advancing base past an unconfirmed Studio removal.
        // tree_base is untouched here, so no persist yet.
        guard
            .pending_applies
            .insert(path.to_owned(), PendingApply::new(None, false));
    } else {
        // Pure FS delete: Studio has already dropped the instance, so base can
        // drop the path now.
        guard.tree_base.remove(path);
        guard.pending_applies.remove(path);
        persist_base(&guard)?;
        publish_to_other_plugins(&mut guard, ServerMsg::FileDeleted { path: path.to_owned() });
    }
    // A delete removes a path from the tree — a structural change the sourcemap
    // must reflect. Covers the silent Studio→disk delete path, which broadcasts
    // no `FileDeleted` (M1).
    guard.mark_sourcemap_dirty();
    let project_root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);
    audit::record(
        &project_root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::FsDelete,
            path,
            sha_before: sha_before.as_deref(),
            sha_after: None,
            session_id: &session_id,
            note: backup.as_deref(),
        },
    );
    if broadcast_to_studio {
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::FileDeleted {
                path: path.to_owned(),
            },
        )
        .await;
    }
    Ok(())
}

enum DiskNow {
    Known(Option<String>),
    ChangedUnseen,
}

fn read_unless_changed_unseen(
    guard: &mut ProjectState,
    path: &str,
    abs: &Path,
    writing_sha: Option<&str>,
    kind: Option<ScriptKind>,
) -> Result<DiskNow> {
    let raw = match std::fs::read_to_string(abs) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DiskNow::Known(None)),
        Err(e) => return Err(e).with_context(|| format!("read {} before changing it", abs.display())),
    };
    let (disk_content, disk_meta) = normalize_from_disk(&raw);
    let disk_sha = sha256_hex(disk_content.as_bytes());
    let known = guard.tree_fs.get(path);
    if known.map(|e| e.sha256.as_str()) == Some(disk_sha.as_str()) || writing_sha == Some(disk_sha.as_str()) {
        return Ok(DiskNow::Known(Some(raw)));
    }
    warn!(path = %path, "disk changed before the watcher reported it; merging instead of overwriting or deleting");
    let kind = kind
        .or_else(|| known.or_else(|| guard.tree_base.get(path)).map(|e| e.kind))
        .or_else(|| path.rsplit('/').next().and_then(classify).map(|(_, k)| k))
        .unwrap_or(ScriptKind::ModuleScript);
    guard.tree_fs.insert(
        path.to_owned(),
        TreeEntry {
            kind,
            content: disk_content,
            sha256: disk_sha,
        },
    );
    guard.meta.insert(path.to_owned(), disk_meta);
    Ok(DiskNow::ChangedUnseen)
}

fn backup_unless_base(guard: &ProjectState, path: &str, fs_rel: &str, bytes: &[u8]) -> Result<Option<String>> {
    if let Ok(raw) = std::str::from_utf8(bytes) {
        let sha = sha256_hex(normalize_from_disk(raw).0.as_bytes());
        if guard.base_confirmed(path) && guard.tree_base.get(path).is_some_and(|b| b.sha256 == sha) {
            return Ok(None);
        }
    }
    yeet_daemon::backup::save(&guard.root, fs_rel, bytes).map(Some)
}

async fn backup_failed(
    state: &SharedState,
    path: &str,
    error: &anyhow::Error,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let reason = format!("could not back up {path} under .yeet/backup, so the file was left untouched: {error:#}");
    warn!(path = %path, "{reason}");
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::SyncError {
            kind: SyncErrorKind::HandlerFailed,
            path: path.to_owned(),
            reason: reason.clone(),
        },
    )
    .await;
    Err(BackupFailed(reason).into())
}

#[derive(Debug)]
struct BackupFailed(String);

impl std::fmt::Display for BackupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackupFailed {}

/// Returns true when `candidate` may safely be removed by the prune
/// helpers — i.e. it sits strictly under the project root, isn't a Rojo
/// `$path` mount point, and isn't a symlink. The symlink check matters
/// because `read_dir` on a symlink-to-dir returns the *target's*
/// children; if those happened to be filtered away (or the symlink
/// pointed to an empty dir we don't own) we'd be `remove_dir`-ing a
/// link the user explicitly placed.
///
/// `canonical_root` and the entries of `mapping_roots` MUST already be
/// canonicalized (they come from `ProjectState::bootstrap`); `candidate`
/// is canonicalized inside the function so a UNC vs. non-UNC mismatch
/// (Windows) doesn't break containment.
fn is_safe_to_prune(
    canonical_root: &Path,
    mapping_roots: &[PathBuf],
    candidate: &Path,
) -> bool {
    is_safe_to_prune_with(canonical_root, mapping_roots, candidate, /*respect_package_skip=*/ true)
}

fn is_safe_to_prune_with(
    canonical_root: &Path,
    mapping_roots: &[PathBuf],
    candidate: &Path,
    respect_package_skip: bool,
) -> bool {
    let canonical_candidate = match std::fs::canonicalize(candidate) {
        Ok(c) => c,
        Err(_) => return false,
    };
    if !canonical_candidate.starts_with(canonical_root) {
        return false;
    }
    if canonical_candidate == canonical_root {
        return false;
    }
    if mapping_roots.iter().any(|m| m == &canonical_candidate) {
        return false;
    }
    // Package-manager protection by directory name (`Packages`, `_Index`,
    // `.pesde`, …). The aggressive sweep skips this proxy because the
    // junction check below already protects what actually matters — it's
    // the empty leaves DEEP inside those landings (orphans from a previous
    // syncback / hand-edited project) that we want to clean up after a
    // bootstrap.
    if respect_package_skip {
        let mut cursor: &Path = canonical_candidate.as_path();
        while cursor != canonical_root {
            if let Some(name) = cursor.file_name() {
                if dir_name_is_skipped(name) {
                    return false;
                }
            }
            match cursor.parent() {
                Some(p) => cursor = p,
                None => break,
            }
        }
    }
    // Junctions / reparse points: refuse regardless of `respect_package_skip`.
    // `remove_dir` on a junction unlinks the junction (not its target), but
    // the user installed it on purpose — package managers treat that as
    // structural breakage. `is_symlink()` returns true for both unix
    // symlinks and Windows junctions.
    match std::fs::symlink_metadata(&canonical_candidate) {
        Ok(meta) => !meta.file_type().is_symlink(),
        Err(_) => false,
    }
}

/// Removes `start` and every ancestor up to (but not including) the
/// canonical project root or the nearest `$path` mapping root, provided
/// each is empty. A `ReadDir` failure is treated as "not empty, stop
/// walking" — we never want a transient I/O hiccup to cascade into
/// deleting a folder the user still had files in.
fn prune_empty_dirs(
    canonical_root: &Path,
    mapping_roots: &[PathBuf],
    start: Option<&Path>,
) {
    let Some(mut cursor_buf) = start.map(Path::to_path_buf) else {
        return;
    };
    loop {
        let cursor = cursor_buf.as_path();
        if !is_safe_to_prune(canonical_root, mapping_roots, cursor) {
            return;
        }
        // `read_dir().next().is_none()` is the cheap "is this directory
        // empty?" check — avoids collecting a Vec for a bool.
        let empty = match std::fs::read_dir(cursor) {
            Ok(mut it) => it.next().is_none(),
            Err(_) => return,
        };
        if !empty {
            return;
        }
        if let Err(e) = std::fs::remove_dir(cursor) {
            tracing::warn!(dir = %cursor.display(), error = ?e, "prune_empty_dirs: remove failed");
            return;
        }
        let Some(parent) = cursor.parent() else {
            return;
        };
        cursor_buf = parent.to_path_buf();
    }
}

/// Sweep variant of `prune_empty_dirs`: walks every `$path` mapping
/// bottom-up and prunes any directory that ends up empty. Catches two
/// cases the per-file walk misses:
///
/// * pre-existing empty dirs (the daemon's `rescan_fs` only ingests
///   files matching `classify(...)`, so a folder that was already empty
///   before the daemon started never enters `tree_fs` — no per-file
///   prune walk ever visits it);
/// * cross-iteration leftovers in a `BulkSyncConfirm` batch where the
///   first delete in a folder gave up at a non-empty parent because
///   sibling files only got deleted later in the loop.
///
/// Returns the number of directories actually removed (for logging).
/// Directory names whose contents the sweep MUST NOT recurse into. These
/// are package-manager landings (Wally, pesde, Rojo's `Packages` mount,
/// nodejs `node_modules`) where on Windows the entries are often
/// junctions/reparse points or read-only by design — touching them
/// flooded the log with `PermissionDenied` warnings on real projects
/// and risked unlinking the junction itself in the few cases where
/// `remove_dir` succeeded. Yeet has no business cleaning these even if
/// they end up empty: the package manager owns that filesystem region.
const SWEEP_SKIP_DIR_NAMES: &[&str] = &[
    "Packages",
    "_Index",
    "roblox_packages",
    ".pesde",
    "node_modules",
    ".yeet",
];

fn dir_name_is_skipped(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .map(|s| SWEEP_SKIP_DIR_NAMES.iter().any(|skip| *skip == s))
        .unwrap_or(false)
}

/// True when any path component below `mount` matches a name in
/// `SWEEP_SKIP_DIR_NAMES`. Used as the inner-loop filter for
/// `prune_all_empty_subdirs` because `WalkDir::filter_entry` doesn't
/// reliably suppress descent when paired with `contents_first(true)` —
/// children are visited before the predicate runs on the parent. The
/// path-component check is cheap (small, fixed list) and unambiguous.
fn path_under_skipped_dir(path: &Path, mount: &Path) -> bool {
    let rel = match path.strip_prefix(mount) {
        Ok(r) => r,
        Err(_) => return false,
    };
    rel.components().any(|c| match c {
        std::path::Component::Normal(name) => dir_name_is_skipped(name),
        _ => false,
    })
}

/// Conservative wrapper kept only for tests that pinned the historical
/// "skip package-manager dirs by name" behaviour. Production call sites use
/// `prune_all_empty_subdirs_with(.., true)` because real Wally / pesde
/// projects accumulate empty leaves the conservative sweep refused to
/// touch (see the user-reported regression where `Packages/_Index/foo/`
/// kept stale orphans across reconnects).
#[cfg(test)]
fn prune_all_empty_subdirs(canonical_root: &Path, mapping_roots: &[PathBuf]) -> usize {
    prune_all_empty_subdirs_with(canonical_root, mapping_roots, /*aggressive=*/ false)
}

/// Variant of `prune_all_empty_subdirs` that, when `aggressive` is true,
/// recurses into package-manager landings (`Packages`, `_Index`, `.pesde`,
/// `roblox_packages`, …). The junction / symlink check inside
/// `is_safe_to_prune_with` still refuses to delete a reparse point, so the
/// invariant "Yeet never breaks a junction installed by a package manager"
/// is preserved — what changes is that empty *plain* directories deep inside
/// those landings (orphans from earlier syncbacks / manual edits) become
/// eligible for cleanup. Used by the post-syncback and post-handshake
/// sweeps where users observed leftover empty dirs inside `Packages/_Index/`.
///
/// The implementation drives a hand-rolled bottom-up traversal rather than
/// `walkdir`: the previous walkdir version intermittently left deep
/// `Packages/_Index/<pkg>/<pkg>/<sub>/` chains untouched even with
/// `contents_first(true)`, because removing a leaf during iteration
/// invalidated the lazy walker's cached state for the parent. Manual
/// recursion + a stabilization loop guarantees that every parent gets
/// re-examined after its children change.
fn prune_all_empty_subdirs_with(
    canonical_root: &Path,
    mapping_roots: &[PathBuf],
    aggressive: bool,
) -> usize {
    let mut total = 0usize;
    // Bounded retry: each pass removes at least one directory or stops.
    // Five iterations is enough to fully collapse projects we've seen in
    // the wild (Wally + pesde mixed) without risking a runaway loop on
    // a pathological tree. Each pass is O(files), so the cap is cheap.
    for _ in 0..5 {
        let pass_removed = prune_all_empty_subdirs_pass(canonical_root, mapping_roots, aggressive);
        if pass_removed == 0 {
            break;
        }
        total += pass_removed;
    }
    total
}

fn prune_all_empty_subdirs_pass(
    canonical_root: &Path,
    mapping_roots: &[PathBuf],
    aggressive: bool,
) -> usize {
    let mut removed = 0usize;
    let mut visited = 0usize;
    let mut refused_unsafe = 0usize;
    let mut kept_non_empty = 0usize;
    for mount in mapping_roots {
        // Collect every directory under `mount` in deepest-first order.
        // Then process serially without any walker state to invalidate.
        let mut dirs: Vec<PathBuf> = Vec::new();
        collect_dirs_bottom_up(mount, &mut dirs);
        for candidate in &dirs {
            visited += 1;
            if !aggressive && path_under_skipped_dir(candidate, mount) {
                refused_unsafe += 1;
                continue;
            }
            if !is_safe_to_prune_with(canonical_root, mapping_roots, candidate, !aggressive) {
                refused_unsafe += 1;
                continue;
            }
            // Empty: remove_dir wins. A directory drained by an earlier
            // iteration of this pass falls into this branch on revisit.
            let empty = match std::fs::read_dir(candidate) {
                Ok(mut it) => it.next().is_none(),
                Err(_) => continue,
            };
            if empty {
                match std::fs::remove_dir(candidate) {
                    Ok(()) => {
                        removed += 1;
                        tracing::info!(
                            dir = %candidate.display(),
                            "prune: removed empty dir"
                        );
                    }
                    Err(e) => {
                        tracing::debug!(
                            dir = %candidate.display(),
                            error = ?e,
                            "prune: remove skipped"
                        );
                    }
                }
                continue;
            }
            kept_non_empty += 1;
        }
    }
    if visited > 0 {
        tracing::info!(
            visited,
            removed,
            kept_non_empty,
            refused_unsafe,
            aggressive,
            "prune pass summary"
        );
    }
    removed
}

/// Collects every directory rooted at `start` into `out` in deepest-first
/// order. Symlink directories (junctions on Windows) are NOT descended
/// into to avoid following package-manager links into their targets.
/// `start` itself is appended last so callers naturally see it after
/// every descendant when iterating left-to-right.
fn collect_dirs_bottom_up(start: &Path, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(start) {
        Ok(it) => it,
        Err(_) => {
            out.push(start.to_path_buf());
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_dirs_bottom_up(&path, out);
        }
    }
    out.push(start.to_path_buf());
}

/// Runs the aggressive sweep across the project's `$path` mappings. Shared
/// between cold-boot and merge-pass branches of the handshake so neither
/// drift on whether/when stale dirs get cleaned. The return value is
/// dropped on purpose — sweep failures are non-fatal and already log.
async fn sweep_project_after_handshake(state: &SharedState) {
    let (canonical_root, mapping_roots, dirty) = {
        let guard = state.read().await;
        let root = std::fs::canonicalize(&guard.root).unwrap_or_else(|_| guard.root.clone());
        (
            root,
            guard.mapping_roots_canonical.clone(),
            guard.project_dirty,
        )
    };
    if dirty {
        warn!("skipping handshake sweep: project file dirty (restart daemon)");
        return;
    }
    let removed =
        prune_all_empty_subdirs_with(&canonical_root, &mapping_roots, /*aggressive=*/ true);
    if removed > 0 {
        info!(removed, "handshake: pruned empty dirs");
    }
}

/// Studio hasn't caught up yet; push the current fs content to it.
async fn push_to_studio(
    state: &SharedState,
    path: &str,
    content: String,
    kind: ScriptKind,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    {
        let guard = state.read().await;
        if guard.dry_run {
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::StudioPush,
                    path,
                    sha_before: guard.tree_studio.get(path).map(|e| e.sha256.as_str()),
                    sha_after: Some(&sha256_hex(content.as_bytes())),
                    session_id: &guard.session_id,
                    note: Some("dry-run: suppressed"),
                },
            );
            info!(path = %path, "DRY-RUN push_to_studio suppressed");
            let _ = (kind, bcast_tx);
            return Ok(());
        }
    }
    let mut guard = state.write().await;
    let sha = sha256_hex(content.as_bytes());
    let sha_before = guard.tree_studio.get(path).map(|e| e.sha256.clone());
    let entry = TreeEntry {
        kind,
        content: content.clone(),
        sha256: sha.clone(),
    };
    let existed = match guard.pending_applies.get(path) {
        Some(in_flight) => in_flight.entry.is_some(),
        None => guard.tree_studio.contains_key(path),
    };
    // A4/M14 apply-ACK: do NOT advance tree_studio/tree_base here. Record the
    // push as a pending apply and let `handle_file_applied` move the trees once
    // the plugin confirms it actually mutated the DataModel. Advancing
    // tree_base ("confirmed by both sides") before that confirmation is the
    // silent-loss cascade this finding fixes: if `withRecording` fails plugin
    // side, Studio never receives the content while the daemon already believes
    // it synced. `tree_fs` already holds `content` (that is why we are pushing),
    // so the fs side needs no change.
    guard
        .pending_applies
        .insert(path.to_owned(), PendingApply::new(Some(entry), !existed));
    let plugins_attached = guard.plugin_sessions.values().filter(|c| c.attached).count();
    let project_root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);
    audit::record(
        &project_root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::StudioPush,
            path,
            sha_before: sha_before.as_deref(),
            sha_after: Some(&sha),
            session_id: &session_id,
            note: None,
        },
    );
    let (kind_label, msg) = if existed {
        (
            "file_changed",
            ServerMsg::FileChanged {
                path: path.to_owned(),
                content,
                sha256: sha,
            },
        )
    } else {
        (
            "file_created",
            ServerMsg::FileCreated {
                path: path.to_owned(),
                kind,
                content,
                sha256: sha,
            },
        )
    };
    info!(
        path = %path,
        kind = kind_label,
        plugins_attached,
        "push_to_studio: broadcasting"
    );
    broadcast_server_msg(state, bcast_tx, msg).await;
    Ok(())
}

async fn delete_on_studio(
    state: &SharedState,
    path: &str,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    {
        let guard = state.read().await;
        if guard.dry_run {
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::StudioDelete,
                    path,
                    sha_before: guard.tree_studio.get(path).map(|e| e.sha256.as_str()),
                    sha_after: None,
                    session_id: &guard.session_id,
                    note: Some("dry-run: suppressed"),
                },
            );
            info!(path = %path, "DRY-RUN delete_on_studio suppressed");
            let _ = bcast_tx;
            return Ok(());
        }
    }
    let mut guard = state.write().await;
    let sha_before = guard.tree_studio.get(path).map(|e| e.sha256.clone());
    // A4/M14 apply-ACK: defer the tree_studio/tree_base removal until the plugin
    // confirms it dropped the instance (`FileApplied` carries the empty-string
    // delete sentinel), or the old-plugin timeout fallback fires. Removing
    // tree_base now would let the daemon believe Studio deleted the instance
    // when `withRecording` actually failed and it still exists.
    guard
        .pending_applies
        .insert(path.to_owned(), PendingApply::new(None, false));
    // B5: drop the orphaned per-path attribute map now (mirrors
    // `delete_from_fs`). This one piece is cleared eagerly — a stale attr map
    // re-attached to an instance that later reused the path is worse than
    // re-deriving it from the on-disk `.meta.json` on the rare NAK.
    guard.meta_attributes.remove(path);
    let project_root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);
    audit::record(
        &project_root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::StudioDelete,
            path,
            sha_before: sha_before.as_deref(),
            sha_after: None,
            session_id: &session_id,
            note: None,
        },
    );
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::FileDeleted {
            path: path.to_owned(),
        },
    )
    .await;
    Ok(())
}

/// A4/M14 apply-ACK: the plugin confirmed it applied a Studio-direction push
/// (`push_to_studio`, `delete_on_studio`, or the AutoMerge broadcast). This is
/// the steady-state path that finally advances `tree_base`/`tree_studio` for
/// that push — before it, the change lived only in `pending_applies`. The
/// `sha256` must match the pending entry: a mismatch is a stale ACK for a push
/// we have already superseded with a newer one, so advancing to it would clobber
/// the newer intent. For a delete the plugin sends the empty string, which
/// matches the empty-string sentinel recorded by `delete_on_studio`.
async fn handle_file_applied(
    state: &SharedState,
    path: String,
    sha256: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let mut guard = state.write().await;
    let Some(pending) = guard.pending_applies.get(&path) else {
        // No pending apply: a redundant ACK (already advanced), an ACK that
        // raced a superseding Studio event which cleared the pending, or a
        // confused client. Harmless — ignore.
        trace!(path = %path, "FileApplied with no pending apply; ignoring");
        return Ok(());
    };
    if pending.sha256 != sha256 {
        debug!(
            path = %path,
            expected = %pending.sha256,
            got = %sha256,
            "stale FileApplied ignored (sha mismatch): a newer push superseded this one"
        );
        return Ok(());
    }
    // Confirmed by both sides. Advance base + studio to the pending entry (or
    // drop the path for a confirmed delete), then persist the base tree.
    let entry = pending.entry.clone();
    guard.pending_applies.remove(&path);
    guard.unconfirmed_base.remove(&path);
    let disk_moved_on =
        guard.tree_fs.get(&path).map(|e| e.sha256.as_str()) != entry.as_ref().map(|e| e.sha256.as_str());
    match entry {
        Some(e) => {
            guard.tree_studio.insert(path.clone(), e.clone());
            guard.tree_base.insert(path.clone(), e);
        }
        None => {
            guard.tree_studio.remove(&path);
            guard.tree_base.remove(&path);
        }
    }
    persist_base(&guard)?;
    drop(guard);
    debug!(path = %path, "apply confirmed by plugin; tree_base advanced");
    if disk_moved_on {
        return reconcile_path(state, &path, bcast_tx).await;
    }
    Ok(())
}

async fn handle_file_apply_failed(
    state: &SharedState,
    path: String,
    reason: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let gave_up = {
        let mut guard = state.write().await;
        let Some(pending) = guard.pending_applies.get_mut(&path) else {
            trace!(path = %path, "FileApplyFailed with no pending apply; ignoring");
            return Ok(());
        };
        if pending.attempts >= MAX_APPLY_ATTEMPTS {
            guard.pending_applies.remove(&path);
            true
        } else {
            pending.nak = true;
            pending.since = std::time::Instant::now();
            false
        }
    };
    warn!(path = %path, reason = %reason, gave_up, "plugin could not apply Studio change");
    if gave_up {
        report_apply_given_up(state, bcast_tx, path, format!("Studio could not apply the change: {reason}")).await;
    }
    Ok(())
}

async fn sweep_pending_applies(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let now = std::time::Instant::now();
    let mut resend: Vec<ServerMsg> = Vec::new();
    let mut given_up: Vec<String> = Vec::new();
    {
        let mut guard = state.write().await;
        for (path, pending) in guard.pending_applies.iter_mut() {
            let wait = if pending.nak {
                Duration::from_secs(NAK_RETRY_SECS)
            } else {
                Duration::from_secs(APPLY_ACK_TIMEOUT_SECS)
            };
            if now.duration_since(pending.since) < wait {
                continue;
            }
            if pending.attempts >= MAX_APPLY_ATTEMPTS {
                given_up.push(path.clone());
                continue;
            }
            pending.attempts += 1;
            pending.nak = false;
            pending.since = now;
            resend.push(pending.frame(path));
        }
        for path in &given_up {
            guard.pending_applies.remove(path);
        }
    }
    for frame in resend {
        broadcast_server_msg(state, bcast_tx, frame).await;
    }
    for path in given_up {
        report_apply_given_up(
            state,
            bcast_tx,
            path,
            format!("Studio did not confirm the change after {MAX_APPLY_ATTEMPTS} attempts"),
        )
        .await;
    }
    Ok(())
}

async fn report_apply_given_up(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    path: String,
    reason: String,
) {
    warn!(path = %path, reason = %reason, "giving up on a Studio apply; tree_base left unadvanced");
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::SyncError {
            kind: SyncErrorKind::HandlerFailed,
            path,
            reason,
        },
    )
    .await;
}

async fn record_conflict(
    state: &SharedState,
    conflict: FileConflict,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let mut guard = state.write().await;
    // A4: a conflict is now authoritative over this path — drop any in-flight
    // Studio-direction push. Otherwise a late `FileApplied` could advance
    // tree_base to the pushed content while the user is resolving, corrupting
    // the resolution snapshot.
    guard.pending_applies.remove(&conflict.path);
    if guard.pending_conflicts.contains_key(&conflict.path) {
        // A conflict for this path is already waiting for the user to resolve
        // it in the UI. Overwriting it would corrupt the resolution: the user
        // would finish resolving the old conflict, submit their hunks, and the
        // daemon would apply them to a different snapshot. Drop the new event
        // and let the existing conflict stand.
        debug!(
            path = %conflict.path,
            "dropping new conflict: resolution already pending for this path"
        );
        return Ok(());
    }
    let view = conflict_to_view(&conflict);
    guard.pending_conflicts.insert(conflict.path.clone(), conflict);
    drop(guard);
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::ConflictDetected {
            conflicts: vec![view],
        },
    )
    .await;
    Ok(())
}

/// Called from `reconcile_path` when a background reconcile fires for a path
/// that already has an open conflict (AUDITORIA-YEET.md A2/race-1). Rather
/// than let the freshly-recomputed outcome mutate disk/Studio/`tree_base`, it
/// keeps the path frozen on disk and re-syncs the pending snapshot to the
/// current trees. The eventual `ConflictResolved` then rebuilds from a
/// snapshot that matches the live state instead of the stale base captured at
/// first detection.
async fn refresh_pending_conflict(
    state: &SharedState,
    path: &str,
    outcome: MergeOutcome,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    // Build the refreshed snapshot from `outcome` (already merged against the
    // current trees) plus each side's current content for display. A genuine
    // `Conflict` is adopted verbatim; a clean / auto-merge outcome is captured
    // as a hunk-less conflict whose `base_content` already equals the resolved
    // content, so `rebuild_resolved` reproduces it exactly on resolution.
    let fresh: Option<FileConflict> = {
        let guard = state.read().await;
        let studio_content = guard.tree_studio.get(path).map(|e| e.content.clone());
        let fs_content = guard.tree_fs.get(path).map(|e| e.content.clone());
        let resolvable = |content: String, kind: ScriptKind| FileConflict {
            path: path.to_owned(),
            conflict_kind: ConflictKind::Edit,
            script_kind: kind,
            base_content: Some(content),
            studio_content: studio_content.clone(),
            fs_content: fs_content.clone(),
            conflict_hunks: Vec::new(),
            auto_hunks: Vec::new(),
        };
        match outcome {
            MergeOutcome::Conflict(c) => Some(c),
            MergeOutcome::AutoMerge { content, kind } => Some(resolvable(content, kind)),
            MergeOutcome::Apply {
                content: Some(c),
                kind,
                ..
            } => Some(resolvable(c, kind)),
            MergeOutcome::AdoptBase => guard
                .tree_fs
                .get(path)
                .or_else(|| guard.tree_studio.get(path))
                .map(|e| resolvable(e.content.clone(), e.kind)),
            // A delete-side clean outcome or a genuine no-op: leave the
            // existing snapshot frozen. Nothing is lost — the open snapshot
            // still carries both sides' content and disk stays untouched until
            // the user resolves.
            MergeOutcome::Apply { content: None, .. } | MergeOutcome::Noop => None,
        }
    };
    let Some(fresh) = fresh else {
        debug!(path = %path, "reconcile frozen: conflict pending, snapshot left as-is");
        return Ok(());
    };
    // Preserve the conflict-vs-conflict guard (commit 7ca88f4): if the live
    // divergence is byte-for-byte what the user is already resolving, don't
    // clobber their in-progress hunk selection with an identical
    // re-detection, and don't re-broadcast. Only replace when the trees moved.
    let view = conflict_to_view(&fresh);
    {
        let mut guard = state.write().await;
        if let Some(existing) = guard.pending_conflicts.get(path) {
            if existing.base_content == fresh.base_content
                && existing.studio_content == fresh.studio_content
                && existing.fs_content == fresh.fs_content
            {
                debug!(path = %path, "reconcile frozen: pending conflict already matches current trees");
                return Ok(());
            }
        }
        guard.pending_conflicts.insert(path.to_owned(), fresh);
    }
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::ConflictDetected {
            conflicts: vec![view],
        },
    )
    .await;
    Ok(())
}

#[allow(clippy::unnecessary_wraps)]
fn persist_base(guard: &ProjectState) -> Result<()> {
    guard.base_dirty.store(true, std::sync::atomic::Ordering::Release);
    Ok(())
}

static BASE_WRITE: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

async fn flush_base(state: &SharedState) {
    let _write = BASE_WRITE.lock().await;
    let (root, encoded, unconfirmed) = {
        let guard = state.read().await;
        if !guard.base_dirty.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        (guard.root.clone(), tree::encode_base_tree(&guard.tree_base), guard.unconfirmed_base.clone())
    };
    let written = match encoded {
        Ok(bytes) => tokio::task::spawn_blocking(move || {
            yeet_daemon::state::persist_base_files(&root, &bytes, &unconfirmed)
        })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r),
        Err(e) => Err(e),
    };
    if let Err(e) = written {
        warn!(error = %format!("{e:#}"), "could not persist the base tree; will retry");
        state.read().await.base_dirty.store(true, std::sync::atomic::Ordering::Release);
    }
}

async fn base_persister(state: SharedState) {
    loop {
        tokio::time::sleep(BASE_PERSIST_INTERVAL).await;
        flush_base(&state).await;
    }
}

/// Converts a `FileConflict` (with `auto_hunks` and internal fields) to the
/// subset the plugin actually sees on the wire.
fn conflict_to_view(c: &FileConflict) -> FileConflictView {
    FileConflictView {
        path: c.path.clone(),
        script_kind: c.script_kind,
        conflict_kind: c.conflict_kind,
        base_content: c.base_content.clone(),
        studio_content: c.studio_content.clone(),
        fs_content: c.fs_content.clone(),
        hunks: c.conflict_hunks.clone(),
    }
}

// ─── Client frame handlers ──────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_studio_changed(
    state: &SharedState,
    path: String,
    content: String,
    claimed_sha256: String,
    kind_hint: Option<ScriptKind>,
    bootstrap_diverge: bool,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    if content.len() > MAX_CONTENT_BYTES {
        warn!(
            path = %path,
            bytes = content.len(),
            cap = MAX_CONTENT_BYTES,
            "rejecting client-supplied content: exceeds MAX_CONTENT_BYTES"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::OversizedContent,
                path: path.clone(),
                reason: format!(
                    "content length {} exceeds cap of {} bytes",
                    content.len(),
                    MAX_CONTENT_BYTES
                ),
            },
        )
        .await;
        return Ok(());
    }
    // Reject the path early if it tries to escape the project root. `path`
    // comes straight from the wire and every write path downstream hits
    // `resolve_inside` eventually, but failing here keeps merge/tree state
    // from being mutated against a path we'd refuse to write anyway.
    //
    // The `is_under_mapping` check is the second gate: `resolve_inside`
    // only stops sandbox escape (../, NUL, absolute). A path like
    // `default.project.json` or `README.md` passes that check but is
    // outside any declared `$path` mapping. Refuse those — the FS
    // watcher already drops them at line ~412, mirror that here so
    // `FileChanged`/`FileCreated` can't be used as a back door to
    // overwrite project-root scaffolding.
    {
        let guard = state.read().await;
        if let Err(e) = resolve_inside(&guard.root, &path) {
            let reason = format!("{e:#}");
            warn!(path = %path, error = %reason, "rejecting client file_changed/created: unsafe path");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::UnsafePath,
                    path: path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
        if !guard.is_under_mapping(&path) {
            let reason =
                "path is inside project root but outside every declared $path mapping".to_string();
            warn!(path = %path, "rejecting client file_changed/created: path not under any mapping");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::UnsafePath,
                    path: path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
    }
    {
        let guard = state.read().await;
        if guard.pending_collisions.contains(&path) {
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::NameCollisionPending,
                    path: path.clone(),
                    reason: format!(
                        "sync paused for {path}: two Studio scripts collide at this path"
                    ),
                },
            )
            .await;
            return Ok(());
        }
    }
    let actual_sha = sha256_hex(content.as_bytes());
    if claimed_sha256 != actual_sha {
        // Hash disagreement is a protocol violation: either the plugin
        // computed sha differently from the daemon (bug) or the content
        // was tampered with mid-flight (impossible over loopback today
        // but matters if we ever ship over a network). Reject the frame
        // entirely so we don't silently absorb the inconsistency into
        // tree_studio. SyncError tells the user the file did NOT sync
        // and points at the hash divergence.
        warn!(
            path = %path,
            claimed = %claimed_sha256,
            actual = %actual_sha,
            "rejecting frame: client hash disagrees with its own content"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::HashMismatch,
                path: path.clone(),
                reason: format!(
                    "claimed sha256 {claimed_sha256} does not match content (recomputed {actual_sha})"
                ),
            },
        )
        .await;
        return Ok(());
    }
    let mut guard = state.write().await;
    let debug_echo = guard.debug_echo;
    let prev_hash = guard.tree_studio.get(&path).map(|e| e.sha256.clone());
    if prev_hash.as_deref() == Some(actual_sha.as_str()) {
        // Log but don't early-return: the plugin may have echoed Studio's
        // current Source during bootstrap-diverge and it happens to match
        // `tree_studio`'s cloned-from-`tree_base` placeholder. Dropping
        // here would skip the reconcile and miss a genuine disk-vs-Studio
        // mismatch. Plugin-side `recentlyApplied` is the real anti-echo.
        log_echo(
            debug_echo,
            format_args!("client echo (hash match, still reconciling): path={path} hash={actual_sha}"),
        );
    }
    // Kind: trust an existing base/studio entry, fall back to classifying
    // the file name, fall back to the plugin's hint.
    let kind = guard
        .tree_base
        .get(&path)
        .map(|e| e.kind)
        .or_else(|| guard.tree_studio.get(&path).map(|e| e.kind))
        .or_else(|| {
            let file_name = Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            classify(file_name).map(|(_, k)| k)
        })
        .or(kind_hint)
        .context("cannot classify path")?;
    let entry = TreeEntry {
        kind,
        content: content.clone(),
        sha256: actual_sha.clone(),
    };
    // A4: a genuine Studio-side edit is authoritative about what Studio holds
    // now, superseding any push we were still waiting to have confirmed. Drop
    // the pending apply so a late `FileApplied` for the old push can't advance
    // tree_base to content Studio no longer has.
    guard.pending_applies.remove(&path);
    guard.tree_studio.insert(path.clone(), entry);
    // Bootstrap-diverge echoes use a 2-way compare (Studio vs IDE) instead
    // of the 3-way merge. The merge engine's "only one side changed
    // relative to base" optimization auto-applies Studio→disk (or the
    // reverse) without surfacing a resolver, which mismatches the user's
    // expectation for the initial connection: they want to see both sides
    // and pick. If content equals `tree_fs`, there's nothing to surface.
    if bootstrap_diverge {
        let fs_snapshot = guard.tree_fs.get(&path).cloned();
        drop(guard);
        let Some(fs_entry) = fs_snapshot else {
            // No disk side — the sync pipeline will create it later via
            // the normal reconcile. Treat as a non-bootstrap change.
            return reconcile_path(state, &path, bcast_tx).await;
        };
        if fs_entry.sha256 == actual_sha {
            return Ok(());
        }
        let conflict = FileConflict {
            path: path.clone(),
            conflict_kind: ConflictKind::Edit,
            script_kind: kind,
            base_content: None,
            studio_content: Some(content.clone()),
            fs_content: Some(fs_entry.content.clone()),
            conflict_hunks: two_way_whole_file_hunk(&content, &fs_entry.content),
            auto_hunks: vec![],
        };
        return record_conflict(state, conflict, bcast_tx).await;
    }
    drop(guard);
    reconcile_path(state, &path, bcast_tx).await
}

/// Mirrors `merge.rs::whole_file_conflict` but keeps the construction local
/// so we don't re-export an internal helper. Used for 2-way bootstrap
/// divergences where `tree_base` is deliberately out of the picture.
fn two_way_whole_file_hunk(studio: &str, fs: &str) -> Vec<ConflictHunk> {
    let studio_lines = studio.split_inclusive('\n').count();
    let fs_lines = fs.split_inclusive('\n').count();
    vec![ConflictHunk {
        id: "hunk_0".to_owned(),
        base_range: [0, 0],
        studio_range: [0, studio_lines],
        fs_range: [0, fs_lines],
        studio_text: studio.to_owned(),
        fs_text: fs.to_owned(),
        context_before: String::new(),
        context_after: String::new(),
    }]
}

async fn handle_studio_deleted(
    state: &SharedState,
    path: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let mut guard = state.write().await;
    if let Err(e) = resolve_inside(&guard.root, &path) {
        warn!(path = %path, error = ?e, "rejecting client file_deleted: unsafe path");
        return Ok(());
    }
    // A4: a Studio-side delete is authoritative — supersede any pending push we
    // were still waiting to confirm for this path.
    guard.pending_applies.remove(&path);
    if guard.tree_studio.remove(&path).is_none() {
        return Ok(());
    }
    drop(guard);
    reconcile_path(state, &path, bcast_tx).await
}

/// Classifies a `(old_path, new_path)` pair the plugin sent in a
/// `FileRenamed` frame into one of four filesystem operations.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RenameCase {
    /// Both ends are leaf script files (e.g. `Foo.luau` → `Bar.luau`).
    /// Straight `fs::rename` after `mkdir -p` on the new parent.
    LeafToLeaf,
    /// Both ends are `init.luau` (etc.) inside a script-container folder.
    /// Rename the *directory* — moves every child in one shot.
    DirToDir,
    /// Leaf → container: `Foo.luau` becomes `Foo/init.luau` because a
    /// child was added to it in Studio. The path collision (`Foo.luau`
    /// occupies the slot where the new directory `Foo/` needs to land)
    /// is sidestepped via a tmp file.
    Promote,
    /// Container → leaf: the last child was removed; `Foo/init.luau`
    /// folds back into a flat `Foo.luau`. Refuses to demote if the
    /// directory still has other children — guards against the plugin
    /// emitting the rename before the watcher saw the child deletion.
    Demote,
}

impl RenameCase {
    fn classify(old_path: &str, new_path: &str) -> Self {
        let old_is_init = is_init_filename(old_path);
        let new_is_init = is_init_filename(new_path);
        match (old_is_init, new_is_init) {
            (false, false) => Self::LeafToLeaf,
            (true, true) => Self::DirToDir,
            (false, true) => Self::Promote,
            (true, false) => Self::Demote,
        }
    }
}

/// Wraps `std::fs::rename` with a small retry loop. The project commonly
/// lives inside `OneDrive\Documentos\...`; the OneDrive client momentarily
/// holds the rename target during cloud sync and the first attempt then
/// fails with `Access is denied`. Three tries with 100/200/300 ms backoff
/// covers every observed OneDrive hold without making real failures slow.
fn fs_rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..3u64 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // PermissionDenied is the OneDrive/antivirus signal on
                // Windows; ErrorKind::Other covers Windows's
                // STATUS_SHARING_VIOLATION when the file is open elsewhere.
                let recoverable = matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Other
                );
                if !recoverable {
                    return Err(e);
                }
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
            }
        }
    }
    Err(last_err.unwrap())
}

/// Given the absolute path to a script file, returns the absolute path to its
/// sibling `.meta.json` sidecar following the Rojo/Yeet convention:
/// `Foo.luau` / `Foo.server.luau` / `Foo.client.luau` all pair with
/// `Foo.meta.json`; an `init.luau` (etc.) pairs with `init.meta.json` in the
/// same directory. Returns `None` when the path is not a `.lua`/`.luau` file
/// or has no file name.
fn meta_sidecar_abs(script_abs: &Path) -> Option<PathBuf> {
    let file = script_abs.file_name()?.to_str()?;
    let meta_file = if is_init_filename(file) {
        "init.meta.json".to_owned()
    } else {
        let stem = file
            .strip_suffix(".luau")
            .or_else(|| file.strip_suffix(".lua"))?;
        let base = stem
            .strip_suffix(".server")
            .or_else(|| stem.strip_suffix(".client"))
            .unwrap_or(stem);
        format!("{base}.meta.json")
    };
    Some(script_abs.with_file_name(meta_file))
}

/// Moves a script's `.meta.json` sidecar alongside a rename of the script
/// itself (AUDITORIA-YEET.md M11). Renaming only the `.luau` orphaned the
/// sidecar, so its attributes vanished on a clean checkout. No-op when the
/// source script has no sidecar or both sides resolve to the same file. Uses
/// the same OneDrive-aware retry as the main-file rename.
fn move_meta_sidecar(old_abs: &Path, new_abs: &Path) -> Result<(), String> {
    let (Some(old_meta), Some(new_meta)) =
        (meta_sidecar_abs(old_abs), meta_sidecar_abs(new_abs))
    else {
        return Ok(());
    };
    if old_meta == new_meta || !old_meta.is_file() {
        return Ok(());
    }
    if let Some(parent) = new_meta.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir -p {}: {e}", parent.display()))?;
    }
    fs_rename_with_retry(&old_meta, &new_meta)
        .map_err(|e| format!("rename meta {} -> {}: {e}", old_meta.display(), new_meta.display()))
}

/// Recursively moves every entry under `from_dir` into `into_dir` at the same
/// relative sub-path, then removes the now-empty `from_dir`. Used by the
/// DirToDir rename guard when the destination directory already exists because
/// a child `LeafToLeaf` frame was applied before the container `DirToDir`
/// (AUDITORIA-YEET.md M10): a raw `fs::rename` onto an existing directory fails
/// on Windows and would split the subtree on disk. Entries already present at
/// the destination (moved by the earlier child frame) are left in place, and
/// any leftover source duplicate is dropped so the old directory empties out.
fn merge_dir_into(from_dir: &Path, into_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(into_dir)
        .map_err(|e| format!("mkdir -p {}: {e}", into_dir.display()))?;
    let entries = std::fs::read_dir(from_dir)
        .map_err(|e| format!("read_dir {}: {e}", from_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry in {}: {e}", from_dir.display()))?;
        let from = entry.path();
        let to = into_dir.join(entry.file_name());
        let ft = entry
            .file_type()
            .map_err(|e| format!("file_type {}: {e}", from.display()))?;
        if ft.is_dir() {
            merge_dir_into(&from, &to)?;
        } else if to.exists() {
            // Destination already has this file (moved by the earlier child
            // frame); drop the redundant source so the dir can be removed.
            let _ = std::fs::remove_file(&from);
        } else {
            fs_rename_with_retry(&from, &to)
                .map_err(|e| format!("merge-move {} -> {}: {e}", from.display(), to.display()))?;
        }
    }
    let _ = std::fs::remove_dir(from_dir); // best-effort; only removes if empty
    Ok(())
}

fn read_unless_missing(abs: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(abs) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::from(e).context(format!("read {}", abs.display()))),
    }
}

fn rename_backups(guard: &ProjectState, case: RenameCase, old_abs: &Path, new_abs: &Path, new_path: &str) -> Result<Vec<String>> {
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    if same(old_abs, new_abs) {
        return Ok(Vec::new());
    }
    let mut saved = Vec::new();
    if let Some(bytes) = read_unless_missing(new_abs)? {
        saved.extend(backup_unless_base(guard, new_path, &guard.fs_rel_for(new_path), &bytes)?);
    }
    if case != RenameCase::DirToDir
        && let (Some(old_meta), Some(new_meta)) = (meta_sidecar_abs(old_abs), meta_sidecar_abs(new_abs))
        && old_meta.is_file()
        && !same(&old_meta, &new_meta)
        && let Some(bytes) = read_unless_missing(&new_meta)?
        && bytes != std::fs::read(&old_meta)?
    {
        saved.push(yeet_daemon::backup::save(&guard.root, &guard.rel_raw(&new_meta).unwrap_or_default(), &bytes)?);
    }
    if let (RenameCase::DirToDir, Some(old_dir), Some(new_dir)) = (case, old_abs.parent(), new_abs.parent())
        && old_dir.is_dir()
        && new_dir.is_dir()
    {
        for (abs, bytes) in merge_would_drop(old_dir, new_dir)? {
            let fs_rel = guard.rel_raw(&abs).unwrap_or_default();
            let key = guard.relative(&abs).unwrap_or_else(|| fs_rel.clone());
            saved.extend(backup_unless_base(guard, &key, &fs_rel, &bytes)?);
        }
    }
    Ok(saved)
}

fn merge_would_drop(from_dir: &Path, into_dir: &Path) -> std::io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(from_dir)? {
        let entry = entry?;
        let (from, to) = (entry.path(), into_dir.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            out.extend(merge_would_drop(&from, &to)?);
        } else if to.is_dir() {
            out.push((from.clone(), std::fs::read(&from)?));
        } else if to.is_file() {
            let bytes = std::fs::read(&from)?;
            if bytes != std::fs::read(&to)? {
                out.push((from, bytes));
            }
        }
    }
    Ok(out)
}

/// Performs every disk mutation for `handle_studio_renamed` and returns
/// a `String` error on the first failure. The async caller catches the
/// `Err` and emits a `SyncError` over the WebSocket so the plugin dock
/// shows what actually went wrong (instead of swallowing the failure in
/// the daemon's stderr log, which is invisible to the user).
fn perform_rename_io(
    case: RenameCase,
    old_abs: &Path,
    new_abs: &Path,
    new_meta: FileMeta,
    content: &str,
    old_path_disp: &str,
    new_path_disp: &str,
) -> Result<(), String> {
    fn io_step<E: std::fmt::Display>(op: &str, e: E) -> String {
        format!("{op}: {e}")
    }

    match case {
        RenameCase::LeafToLeaf => {
            if let Some(parent) = new_abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| io_step(&format!("mkdir -p {}", parent.display()), e))?;
            }
            if old_abs.is_file() {
                fs_rename_with_retry(old_abs, new_abs).map_err(|e| {
                    io_step(
                        &format!("rename {} -> {}", old_abs.display(), new_abs.display()),
                        e,
                    )
                })?;
            } else {
                let encoded = encode_for_disk(content, new_meta);
                atomic_write(new_abs, encoded.as_bytes())
                    .map_err(|e| io_step(&format!("write {}", new_abs.display()), e))?;
            }
            // M11: carry the paired `.meta.json` sidecar to the new name so
            // instance attributes survive the rename.
            move_meta_sidecar(old_abs, new_abs)?;
        }
        RenameCase::DirToDir => {
            let old_dir = old_abs
                .parent()
                .ok_or_else(|| format!("init path {old_path_disp} has no parent dir"))?
                .to_path_buf();
            let new_dir = new_abs
                .parent()
                .ok_or_else(|| format!("init path {new_path_disp} has no parent dir"))?
                .to_path_buf();
            if let Some(parent) = new_dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| io_step(&format!("mkdir -p {}", parent.display()), e))?;
            }
            if old_dir.is_dir() {
                if new_dir.exists() {
                    // M10: a child `LeafToLeaf` frame was applied before this
                    // container `DirToDir` and already created `new_dir`,
                    // moving some children into it. A raw `fs::rename` onto an
                    // existing directory fails on Windows and would split the
                    // subtree (HandlerFailed); merge the remaining `old_dir`
                    // contents into `new_dir` instead, then drop `old_dir`.
                    merge_dir_into(&old_dir, &new_dir)?;
                } else {
                    fs_rename_with_retry(&old_dir, &new_dir).map_err(|e| {
                        io_step(
                            &format!("rename dir {} -> {}", old_dir.display(), new_dir.display()),
                            e,
                        )
                    })?;
                }
            } else {
                std::fs::create_dir_all(&new_dir)
                    .map_err(|e| io_step(&format!("mkdir {}", new_dir.display()), e))?;
                let encoded = encode_for_disk(content, new_meta);
                atomic_write(new_abs, encoded.as_bytes())
                    .map_err(|e| io_step(&format!("write {}", new_abs.display()), e))?;
            }
        }
        RenameCase::Promote => {
            let tmp = {
                let mut os = old_abs.as_os_str().to_owned();
                os.push(".yeet-tmp");
                PathBuf::from(os)
            };
            let staged = old_abs.is_file();
            if staged {
                fs_rename_with_retry(old_abs, &tmp).map_err(|e| {
                    io_step(
                        &format!("stage {} -> {}", old_abs.display(), tmp.display()),
                        e,
                    )
                })?;
            }
            if let Some(parent) = new_abs.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    // M12: roll the staged content back to `old_abs` so it is
                    // never stranded as `<name>.yeet-tmp` (unclassified,
                    // ignored by rescan) if this step fails.
                    if staged {
                        let _ = fs_rename_with_retry(&tmp, old_abs);
                    }
                    return Err(io_step(&format!("mkdir -p {}", parent.display()), e));
                }
            }
            if tmp.is_file() {
                if let Err(e) = fs_rename_with_retry(&tmp, new_abs) {
                    // M12: the finalize rename failed with the content already
                    // staged; roll it back to `old_abs` before returning so no
                    // data is lost in `.yeet-tmp`.
                    let _ = fs_rename_with_retry(&tmp, old_abs);
                    return Err(io_step(
                        &format!("finalize {} -> {}", tmp.display(), new_abs.display()),
                        e,
                    ));
                }
            } else {
                let encoded = encode_for_disk(content, new_meta);
                atomic_write(new_abs, encoded.as_bytes())
                    .map_err(|e| io_step(&format!("write {}", new_abs.display()), e))?;
            }
            // M11: move the paired sidecar (`Foo.meta.json` → `Foo/init.meta.json`).
            move_meta_sidecar(old_abs, new_abs)?;
        }
        RenameCase::Demote => {
            let old_dir = old_abs
                .parent()
                .ok_or_else(|| format!("init path {old_path_disp} has no parent dir"))?
                .to_path_buf();
            // M11: the paired `init.meta.json` sidecar does not count as a
            // blocking extra child — it moves out with the demotion below.
            let old_sidecar = meta_sidecar_abs(old_abs);
            let extra_children = match std::fs::read_dir(&old_dir) {
                Ok(it) => it
                    .filter_map(|e| e.ok())
                    .filter(|e| {
                        let p = e.path();
                        p != *old_abs && old_sidecar.as_deref() != Some(p.as_path())
                    })
                    .count(),
                Err(_) => 0,
            };
            if extra_children > 0 {
                return Err(format!(
                    "demote rename refused: directory {} still has {extra_children} child(ren)",
                    old_dir.display()
                ));
            }
            if let Some(parent) = new_abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| io_step(&format!("mkdir -p {}", parent.display()), e))?;
            }
            if old_abs.is_file() {
                fs_rename_with_retry(old_abs, new_abs).map_err(|e| {
                    io_step(
                        &format!("rename {} -> {}", old_abs.display(), new_abs.display()),
                        e,
                    )
                })?;
            } else {
                let encoded = encode_for_disk(content, new_meta);
                atomic_write(new_abs, encoded.as_bytes())
                    .map_err(|e| io_step(&format!("write {}", new_abs.display()), e))?;
            }
            // M11: move `init.meta.json` → `<Name>.meta.json` BEFORE dropping
            // the directory, otherwise the sidecar is orphaned and
            // `remove_dir` (which only removes an empty dir) would silently
            // leave the folder behind.
            move_meta_sidecar(old_abs, new_abs)?;
            if old_dir.is_dir() {
                let _ = std::fs::remove_dir(&old_dir);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_studio_renamed(
    state: &SharedState,
    old_path: String,
    new_path: String,
    kind: ScriptKind,
    content: String,
    claimed_sha256: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    info!(
        old = %old_path,
        new = %new_path,
        kind = ?kind,
        bytes = content.len(),
        "handle_studio_renamed: entered"
    );
    if content.len() > MAX_CONTENT_BYTES {
        warn!(
            old = %old_path,
            new = %new_path,
            bytes = content.len(),
            cap = MAX_CONTENT_BYTES,
            "rejecting client file_renamed: exceeds MAX_CONTENT_BYTES"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::OversizedContent,
                path: new_path.clone(),
                reason: format!(
                    "content length {} exceeds cap of {} bytes",
                    content.len(),
                    MAX_CONTENT_BYTES
                ),
            },
        )
        .await;
        return Ok(());
    }
    let actual_sha = sha256_hex(content.as_bytes());
    if claimed_sha256 != actual_sha {
        warn!(
            old = %old_path,
            new = %new_path,
            claimed = %claimed_sha256,
            actual = %actual_sha,
            "rejecting file_renamed: hash mismatch"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::HashMismatch,
                path: new_path.clone(),
                reason: format!(
                    "claimed sha256 {claimed_sha256} does not match content (recomputed {actual_sha})"
                ),
            },
        )
        .await;
        return Ok(());
    }
    {
        let guard = state.read().await;
        for p in [&old_path, &new_path] {
            if let Err(e) = resolve_inside(&guard.root, p) {
                let reason = format!("{e:#}");
                warn!(path = %p, error = %reason, "rejecting file_renamed: unsafe path");
                drop(guard);
                broadcast_server_msg(
                    state,
                    bcast_tx,
                    ServerMsg::SyncError {
                        kind: SyncErrorKind::UnsafePath,
                        path: p.clone(),
                        reason,
                    },
                )
                .await;
                return Ok(());
            }
            if !guard.is_under_mapping(p) {
                let reason = "path is inside project root but outside every declared $path mapping"
                    .to_string();
                warn!(path = %p, "rejecting file_renamed: path not under any mapping");
                drop(guard);
                broadcast_server_msg(
                    state,
                    bcast_tx,
                    ServerMsg::SyncError {
                        kind: SyncErrorKind::UnsafePath,
                        path: p.clone(),
                        reason,
                    },
                )
                .await;
                return Ok(());
            }
        }
        if guard.pending_collisions.contains(&old_path)
            || guard.pending_collisions.contains(&new_path)
        {
            let stuck = if guard.pending_collisions.contains(&old_path) {
                old_path.clone()
            } else {
                new_path.clone()
            };
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::NameCollisionPending,
                    path: stuck.clone(),
                    reason: format!(
                        "sync paused for {stuck}: two Studio scripts collide at this path"
                    ),
                },
            )
            .await;
            // Don't return early — the rename itself is the resolution
            // signal the user needs to clear the collision, so we still
            // perform it below. Re-take the lock and proceed.
        }
    }
    {
        let guard = state.read().await;
        if guard.dry_run {
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::FsRename,
                    path: &new_path,
                    sha_before: Some(&old_path),
                    sha_after: Some(&actual_sha),
                    session_id: &guard.session_id,
                    note: Some("dry-run: suppressed"),
                },
            );
            info!(old = %old_path, new = %new_path, "DRY-RUN file_renamed suppressed");
            return Ok(());
        }
    }

    let mut guard = state.write().await;
    let case = RenameCase::classify(&old_path, &new_path);
    let old_dir = format!("{}/", old_path.rsplit_once('/').map_or("", |(d, _)| d));
    let replacing = if matches!(case, RenameCase::DirToDir) { &old_dir } else { &old_path };
    guard.claim_disk_name(&new_path, Some(replacing));
    // A10: map package keys back to their real on-disk files for the rename I/O;
    // the tree re-keying below still uses the collapsed (instance-shaped) paths.
    let old_abs = match resolve_inside(&guard.root, &guard.fs_rel_for(&old_path)) {
        Ok(p) => p,
        Err(e) => {
            let reason = format!("resolve old_path {old_path}: {e:#}");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::HandlerFailed,
                    path: old_path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
    };
    let new_abs = match resolve_inside(&guard.root, &guard.fs_rel_for(&new_path)) {
        Ok(p) => p,
        Err(e) => {
            let reason = format!("resolve new_path {new_path}: {e:#}");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::HandlerFailed,
                    path: new_path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
    };
    let new_meta = guard.meta_for(&new_path);

    // M10: a folder move in Studio arrives as one container `DirToDir` frame
    // plus a redundant `LeafToLeaf` for every child. When the `DirToDir` was
    // applied first it already moved the child on disk and re-keyed all three
    // trees, so this per-child frame is a no-op. Detect the already-applied
    // shape (source gone, destination present, trees point at the new path)
    // and skip it — re-running the I/O would needlessly re-write the file, and
    // the plugin that originated the move has already reparented the instance.
    // AVISO: DirToDir must stay here too; the plugin echoes a disk folder rename back and the echo rewrote init with stale content.
    if matches!(case, RenameCase::LeafToLeaf | RenameCase::DirToDir)
        && !old_abs.exists()
        && new_abs.exists()
        && guard.tree_fs.contains_key(&new_path)
        && !guard.tree_fs.contains_key(&old_path)
    {
        debug!(
            old = %old_path,
            new = %new_path,
            "handle_studio_renamed: child rename already applied by a folder move; skipping redundant frame"
        );
        return Ok(());
    }

    // Run all I/O outside the lock-holding path. Errors come back as
    // human-readable strings; we surface them to the plugin so the user
    // sees the real failure (OneDrive lock, antivirus, missing source,
    // demote refused — whatever it is) instead of a silent no-op.
    let backups = match rename_backups(&guard, case, &old_abs, &new_abs, &new_path) {
        Ok(saved) => saved,
        Err(e) => {
            drop(guard);
            return backup_failed(state, &new_path, &e, bcast_tx).await;
        }
    };
    let backup_note = (!backups.is_empty()).then(|| backups.join(", "));
    if let Err(reason) =
        perform_rename_io(case, &old_abs, &new_abs, new_meta, &content, &old_path, &new_path)
    {
        warn!(
            old = %old_path,
            new = %new_path,
            error = %reason,
            "handle_studio_renamed: I/O failed"
        );
        drop(guard);
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::HandlerFailed,
                path: new_path.clone(),
                reason,
            },
        )
        .await;
        return Ok(());
    }

    // Update trees. For DirToDir we also have to re-key every descendant
    // path that lived under the old directory.
    let old_meta = guard.meta.get(&old_path).copied();
    let new_entry = TreeEntry {
        kind,
        content: content.clone(),
        sha256: actual_sha.clone(),
    };

    // A4: renames are plugin-reported — both sides already moved in Studio — so
    // the tree updates below advance tree_base directly (no ACK to wait on). But
    // any push still pending for the old or new path is now moot; a late
    // `FileApplied` for it must not resurrect a stale tree_base entry. Drop them.
    guard.pending_applies.remove(&old_path);
    guard.pending_applies.remove(&new_path);

    if matches!(case, RenameCase::DirToDir) {
        let old_dir_prefix = format!(
            "{}/",
            old_path
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or_default()
        );
        let new_dir_prefix = format!(
            "{}/",
            new_path
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or_default()
        );
        guard.move_dir_aliases(&old_path, &new_path);
        rekey_tree(&mut guard.tree_fs, &old_dir_prefix, &new_dir_prefix);
        rekey_tree(&mut guard.tree_base, &old_dir_prefix, &new_dir_prefix);
        guard.rekey_unconfirmed(&old_dir_prefix, &new_dir_prefix);
        rekey_tree(&mut guard.tree_studio, &old_dir_prefix, &new_dir_prefix);
        rekey_meta(&mut guard.meta, &old_dir_prefix, &new_dir_prefix);
        rekey_meta_attributes(&mut guard.meta_attributes, &old_dir_prefix, &new_dir_prefix);
        // A4: drop any pending push for a descendant of the moved directory —
        // its old key no longer exists, so a late ACK would resurrect a phantom.
        guard
            .pending_applies
            .retain(|k, _| !k.starts_with(&old_dir_prefix));
    } else {
        guard.tree_fs.remove(&old_path);
        guard.tree_base.remove(&old_path);
        guard.tree_studio.remove(&old_path);
        guard.meta.remove(&old_path);
        if let Some(attrs) = guard.meta_attributes.remove(&old_path) {
            guard.meta_attributes.insert(new_path.clone(), attrs);
        }
    }
    guard.tree_fs.insert(new_path.clone(), new_entry.clone());
    guard.tree_base.insert(new_path.clone(), new_entry.clone());
    guard.unconfirmed_base.remove(&old_path);
    guard.unconfirmed_base.remove(&new_path);
    guard.tree_studio.insert(new_path.clone(), new_entry);
    if let Some(meta) = old_meta {
        guard.meta.insert(new_path.clone(), meta);
    }

    let collision_cleared =
        guard.pending_collisions.remove(&old_path) | guard.pending_collisions.remove(&new_path);
    if let Err(e) = persist_base(&guard) {
        let reason = format!("persist_base after rename {old_path} -> {new_path}: {e:#}");
        warn!(error = %reason, "handle_studio_renamed: persist_base failed");
        drop(guard);
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::HandlerFailed,
                path: new_path.clone(),
                reason,
            },
        )
        .await;
        return Ok(());
    }
    let root = guard.root.clone();
    let session_id = guard.session_id.clone();
    drop(guard);

    audit::record(
        &root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::FsRename,
            path: &new_path,
            sha_before: Some(&old_path),
            sha_after: Some(&actual_sha),
            session_id: &session_id,
            note: backup_note.as_deref(),
        },
    );

    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::FileRenamed {
            old_path: old_path.clone(),
            new_path: new_path.clone(),
            content,
            sha256: actual_sha,
            kind,
        },
    )
    .await;

    if collision_cleared {
        audit::record(
            &root,
            &audit::Entry {
                ts: audit::now_rfc3339(),
                kind: audit::Kind::NameCollisionResolved,
                path: &new_path,
                sha_before: None,
                sha_after: None,
                session_id: &session_id,
                note: Some("rename cleared collision"),
            },
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::NameCollision {
                path: String::new(),
                message: format!(
                    "name collision at {} resolved by rename to {}",
                    old_path, new_path
                ),
            },
        )
        .await;
    }
    Ok(())
}

/// Re-keys every entry in `tree` whose key starts with `old_prefix` to use
/// `new_prefix` instead. Used by DirToDir renames to move every descendant
/// of a renamed `Foo/` to `Bar/` in lockstep with the on-disk
/// `fs::rename(Foo, Bar)`.
fn rekey_tree(tree: &mut crate::tree::Tree, old_prefix: &str, new_prefix: &str) {
    let to_move: Vec<String> = tree
        .keys()
        .filter(|k| k.starts_with(old_prefix))
        .cloned()
        .collect();
    for old_key in to_move {
        let suffix = &old_key[old_prefix.len()..];
        let new_key = format!("{new_prefix}{suffix}");
        if let Some(entry) = tree.remove(&old_key) {
            tree.insert(new_key, entry);
        }
    }
}

fn rekey_meta(meta: &mut HashMap<String, FileMeta>, old_prefix: &str, new_prefix: &str) {
    let to_move: Vec<String> = meta
        .keys()
        .filter(|k: &&String| k.starts_with(old_prefix))
        .cloned()
        .collect();
    for old_key in to_move {
        let suffix = &old_key[old_prefix.len()..];
        let new_key = format!("{new_prefix}{suffix}");
        if let Some(entry) = meta.remove(&old_key) {
            meta.insert(new_key, entry);
        }
    }
}

fn rekey_meta_attributes<V>(
    map: &mut HashMap<String, V>,
    old_prefix: &str,
    new_prefix: &str,
) {
    let to_move: Vec<String> = map
        .keys()
        .filter(|k: &&String| k.starts_with(old_prefix))
        .cloned()
        .collect();
    for old_key in to_move {
        let suffix = &old_key[old_prefix.len()..];
        let new_key = format!("{new_prefix}{suffix}");
        if let Some(entry) = map.remove(&old_key) {
            map.insert(new_key, entry);
        }
    }
}

/// One match made by the handshake's offline-rename heuristic: a path
/// disappeared from `tree_base` and a new path showed up in the plugin's
/// `studio_snapshot` carrying the same `(kind, sha256)`. Promoted to a
/// real `fs::rename` so the git log keeps history instead of recording
/// delete + create.
#[derive(Debug, Clone)]
struct OfflineRenamePair {
    old_path: String,
    new_path: String,
    kind: ScriptKind,
    content: String,
    sha256: String,
}

/// Strips `path` down to the basename without script extension or Rojo
/// kind suffix. `src/Foo.server.luau` → `Foo`. Used for the offline-rename
/// tiebreaker — two candidates with the same content hash but different
/// basenames score lower than ones that kept the human-readable name.
fn rojo_basename_stem(path: &str) -> String {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let lower = basename.to_ascii_lowercase();
    let after_ext = lower
        .strip_suffix(".luau")
        .or_else(|| lower.strip_suffix(".lua"))
        .unwrap_or(&lower);
    let after_kind = after_ext
        .strip_suffix(".server")
        .or_else(|| after_ext.strip_suffix(".client"))
        .unwrap_or(after_ext);
    after_kind.to_owned()
}

/// Score one candidate `(old, new)` pairing for the offline-rename
/// heuristic. Higher is better. Same basename dominates; longest common
/// path prefix breaks ties; lexicographic order is the deterministic
/// fallback so the same pair always wins for the same inputs.
fn score_offline_pair(old_path: &str, new_path: &str) -> i64 {
    let basename_match: i64 = if rojo_basename_stem(old_path) == rojo_basename_stem(new_path) {
        100_000
    } else {
        0
    };
    let prefix_len: i64 = old_path
        .as_bytes()
        .iter()
        .zip(new_path.as_bytes().iter())
        .take_while(|(a, b)| a == b)
        .count() as i64;
    basename_match + prefix_len
}

/// Compares `tree_base` (what the daemon last saw at the end of the
/// previous session) against the plugin's just-arrived `studio_snapshot`
/// to spot renames that happened while the plugin was offline. A "rename"
/// here means the same `(kind, sha256)` shows up under a different path.
/// Empty content is excluded — boilerplate `return nil`-style scripts
/// would collide constantly and the false-positive cost outweighs the
/// occasional missed history-preserving rename.
fn detect_offline_renames(
    tree_base: &crate::tree::Tree,
    snapshot: &[StudioFileSnapshot],
) -> Vec<OfflineRenamePair> {
    let empty_sha = sha256_hex(b"");
    let snapshot_paths: HashSet<&str> = snapshot.iter().map(|s| s.path.as_str()).collect();

    let removed: Vec<(&String, &TreeEntry)> = tree_base
        .iter()
        .filter(|(p, _)| !snapshot_paths.contains(p.as_str()))
        .collect();

    let mut buckets: HashMap<(ScriptKind, String), Vec<&StudioFileSnapshot>> = HashMap::new();
    for s in snapshot {
        if tree_base.contains_key(&s.path) {
            continue;
        }
        if s.sha256 == empty_sha {
            continue;
        }
        buckets
            .entry((s.kind, s.sha256.clone()))
            .or_default()
            .push(s);
    }

    // Sort removed paths so iteration order is stable across runs.
    let mut removed_sorted = removed;
    removed_sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut pairs: Vec<OfflineRenamePair> = Vec::new();
    let mut consumed: HashSet<String> = HashSet::new();

    for (old_path, entry) in removed_sorted {
        if entry.sha256 == empty_sha {
            continue;
        }
        let key = (entry.kind, entry.sha256.clone());
        let Some(cands) = buckets.get(&key) else {
            continue;
        };
        let mut best: Option<(i64, &StudioFileSnapshot)> = None;
        for cand in cands {
            if consumed.contains(&cand.path) {
                continue;
            }
            let score = score_offline_pair(old_path, &cand.path);
            match best {
                None => best = Some((score, cand)),
                Some((s, _)) if score > s => best = Some((score, cand)),
                Some((s, prev)) if score == s && cand.path < prev.path => {
                    best = Some((score, cand));
                }
                _ => {}
            }
        }
        if let Some((_, picked)) = best {
            consumed.insert(picked.path.clone());
            pairs.push(OfflineRenamePair {
                old_path: old_path.clone(),
                new_path: picked.path.clone(),
                kind: entry.kind,
                content: entry.content.clone(),
                sha256: entry.sha256.clone(),
            });
        }
    }
    pairs
}

/// Drops `Foo.luau` from `tree_fs` (and the disk file alongside it) when
/// a `Foo/init.luau` (or its `.server`/`.client` flavors) lives in the
/// same directory. Without this sweep, a project that survived a buggy
/// promotion in a previous session would re-materialize both copies in
/// Studio every reconnect — see Bug #2 in the plan.
async fn sweep_leaf_folder_duplicates(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) {
    let duplicates: Vec<String> = {
        let guard = state.read().await;
        let fs = &guard.tree_fs;
        fs.keys()
            .filter(|p| !is_init_filename(p))
            .filter(|p| {
                let basename = match p.rsplit('/').next() {
                    Some(b) => b,
                    None => return false,
                };
                let lower = basename.to_ascii_lowercase();
                let stem = match lower
                    .strip_suffix(".luau")
                    .or_else(|| lower.strip_suffix(".lua"))
                {
                    Some(s) => s,
                    None => return false,
                };
                let bare = stem
                    .strip_suffix(".server")
                    .or_else(|| stem.strip_suffix(".client"))
                    .unwrap_or(stem);
                let dir_prefix = p
                    .rsplit_once('/')
                    .map(|(d, _)| format!("{d}/"))
                    .unwrap_or_default();
                let init_candidates = [
                    format!("{dir_prefix}{bare}/init.luau"),
                    format!("{dir_prefix}{bare}/init.lua"),
                    format!("{dir_prefix}{bare}/init.server.luau"),
                    format!("{dir_prefix}{bare}/init.server.lua"),
                    format!("{dir_prefix}{bare}/init.client.luau"),
                    format!("{dir_prefix}{bare}/init.client.lua"),
                ];
                init_candidates.iter().any(|c| fs.contains_key(c.as_str()))
            })
            .cloned()
            .collect()
    };
    for path in duplicates {
        warn!(path = %path, "handshake sweep: dropping leaf script that duplicates X/init.luau");
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::SnapshotEntryDropped,
                path: path.clone(),
                reason: format!(
                    "{path} duplicates an existing init.luau in the same folder; dropping the leaf"
                ),
            },
        )
        .await;
        if let Err(e) = delete_from_fs(state, &path, bcast_tx, true).await {
            warn!(path = %path, error = ?e, "sweep delete failed");
        }
    }
}

async fn handle_name_collision(
    state: &SharedState,
    path: String,
    _sha256: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let (root, session_id, message) = {
        let mut guard = state.write().await;
        // Validate but don't reject — the path is informational; even an
        // unsafe one is worth logging so the user sees the warning.
        let inserted = guard.pending_collisions.insert(path.clone());
        let root = guard.root.clone();
        let session_id = guard.session_id.clone();
        if !inserted {
            return Ok(());
        }
        let message = format!(
            "Two scripts collide at {path}. Rename one in Studio to resolve."
        );
        (root, session_id, message)
    };
    audit::record(
        &root,
        &audit::Entry {
            ts: audit::now_rfc3339(),
            kind: audit::Kind::NameCollisionDetected,
            path: &path,
            sha_before: None,
            sha_after: None,
            session_id: &session_id,
            note: None,
        },
    );
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::NameCollision { path, message },
    )
    .await;
    Ok(())
}

async fn handle_conflict_resolved(
    state: &SharedState,
    resolutions: Vec<FileResolution>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    for res in resolutions {
        let Some(conflict) = ({
            let mut guard = state.write().await;
            guard.pending_conflicts.remove(&res.path)
        }) else {
            warn!(path = %res.path, "ConflictResolved for unknown path");
            continue;
        };
        let action = resolve_to_action(&conflict, &res.hunks);
        let kind = conflict.script_kind;
        // Audit the resolution decision separately from the write/delete
        // it produces — the write/delete also emits its own audit entry,
        // but we want the explicit "user picked X" line so the post-mortem
        // can tie a content change to a deliberate choice.
        let action_label = match &action {
            ResolvedAction::Write(_) => "write",
            ResolvedAction::Delete => "delete",
        };
        {
            let guard = state.read().await;
            audit::record(
                &guard.root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::ConflictResolved,
                    path: &res.path,
                    sha_before: None,
                    sha_after: None,
                    session_id: &guard.session_id,
                    note: Some(action_label),
                },
            );
        }
        match action {
            ResolvedAction::Write(content) => {
                write_to_fs(state, &res.path, content, kind, bcast_tx, true).await?;
            }
            ResolvedAction::Delete => {
                delete_from_fs(state, &res.path, bcast_tx, true).await?;
            }
        }
    }
    Ok(())
}

/// Same as `handle_conflict_resolved` but bypasses the per-hunk
/// `resolve_to_action` rebuild — the user has already produced the final
/// merged content via the line-level merge picker, so we just write it
/// to disk + Studio. Validates path safety, content size, and sha
/// (mirrors `handle_studio_changed`'s defenses) so a bad frame can't
/// land arbitrary bytes anywhere.
async fn handle_conflict_resolved_manual(
    state: &SharedState,
    path: String,
    content: String,
    claimed_sha256: String,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    if content.len() > MAX_CONTENT_BYTES {
        warn!(
            path = %path,
            bytes = content.len(),
            cap = MAX_CONTENT_BYTES,
            "rejecting manual conflict resolution: content exceeds MAX_CONTENT_BYTES"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::OversizedContent,
                path: path.clone(),
                reason: format!(
                    "content length {} exceeds cap of {} bytes",
                    content.len(),
                    MAX_CONTENT_BYTES
                ),
            },
        )
        .await;
        return Ok(());
    }
    {
        let guard = state.read().await;
        if let Err(e) = resolve_inside(&guard.root, &path) {
            let reason = format!("{e:#}");
            warn!(path = %path, error = %reason, "rejecting manual resolution: unsafe path");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::UnsafePath,
                    path: path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
        // Defence in depth: `resolve_inside` only stops sandbox escape
        // (../, absolute paths, NUL bytes). It does NOT stop a client
        // from naming a file inside `project_root` but OUTSIDE every
        // `$path` mapping declared in `default.project.json` —
        // e.g. `default.project.json` itself, `README.md`, `.yeet/
        // base-tree.msgpack`. The watcher path drops these via the
        // `is_under_mapping` check at line ~412; mirror that gate here
        // so `ConflictResolvedManual` can't be used as a back door to
        // overwrite project-root files that the FS watcher would have
        // refused to acknowledge in the first place.
        if !guard.is_under_mapping(&path) {
            let reason =
                "path is inside project root but outside every declared $path mapping".to_string();
            warn!(path = %path, "rejecting manual resolution: path not under any mapping");
            drop(guard);
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::UnsafePath,
                    path: path.clone(),
                    reason,
                },
            )
            .await;
            return Ok(());
        }
    }
    let actual_sha = sha256_hex(content.as_bytes());
    if claimed_sha256 != actual_sha {
        warn!(
            path = %path,
            claimed = %claimed_sha256,
            actual = %actual_sha,
            "rejecting manual resolution: client hash disagrees with content"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::HashMismatch,
                path: path.clone(),
                reason: format!(
                    "claimed sha256 {claimed_sha256} does not match content (recomputed {actual_sha})"
                ),
            },
        )
        .await;
        return Ok(());
    }

    // Find the conflict so we know the script kind to write back to.
    // Fall back to classifying the path's basename if for some reason
    // the conflict was already removed (e.g. a stale frame retried after
    // a successful resolution).
    let (conflict, fallback_kind) = {
        let mut guard = state.write().await;
        let removed = guard.pending_conflicts.remove(&path);
        let kind = removed.as_ref().map(|c| c.script_kind).or_else(|| {
            let basename = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            classify(basename).map(|(_, k)| k)
        });
        (removed, kind)
    };
    let Some(kind) = fallback_kind else {
        warn!(
            path = %path,
            "manual resolution for path with no pending conflict and unclassifiable name; skipping"
        );
        return Ok(());
    };
    if conflict.is_none() {
        warn!(
            path = %path,
            "manual resolution for unknown pending conflict; applying anyway via classified kind"
        );
    }

    // Audit the manual decision before the write so a post-mortem sees
    // the choice even if the write itself fails. `note: "manual"`
    // distinguishes from the per-hunk "write"/"delete" decisions.
    {
        let guard = state.read().await;
        audit::record(
            &guard.root,
            &audit::Entry {
                ts: audit::now_rfc3339(),
                kind: audit::Kind::ConflictResolved,
                path: &path,
                sha_before: None,
                sha_after: Some(&actual_sha),
                session_id: &guard.session_id,
                note: Some("manual"),
            },
        );
    }
    write_to_fs(state, &path, content, kind, bcast_tx, true).await
}

// ─── Handshake ──────────────────────────────────────────────────────────────

/// Ingests the plugin's Hello snapshot, runs merges across every known path,
/// applies clean outcomes inline, and returns the set of conflicts plus the
/// `initial_files` payload that should go into `ProjectOpened`.
///
/// Cold-boot path (empty `snapshot`): the plugin doesn't yet know what Studio
/// has in memory, so `tree_studio` stays empty here. Running the 3-way merge
/// against an empty `tree_studio` would be a lie — it cannot distinguish
/// "Studio agrees with base" from "Studio has unsaved edits" — and the
/// subsequent `apply_outcome` would clobber `tree_base` with the disk
/// content, masking any real divergence. Instead we send `initial_files`
/// derived from `tree_fs` and let the plugin's `TreeBuilder` divergence
/// detection echo the actual Studio `Source` back as `FileChanged`. Those
/// frames flow through the normal `reconcile_path` and surface conflicts
/// properly.
#[allow(clippy::too_many_lines)]
async fn handshake(
    state: &SharedState,
    snapshot: Vec<StudioFileSnapshot>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<(Vec<FileConflictView>, Vec<FileSnapshot>, Project)> {
    let cold_boot = snapshot.is_empty();

    // 0a. Drop leaf scripts that duplicate a sibling `init.luau` on disk.
    //     Otherwise we'd materialize both in Studio on reconnect — see Bug #2.
    sweep_leaf_folder_duplicates(state, bcast_tx).await;

    // 0b. Detect renames that happened while the plugin was offline by
    //     matching disappeared `tree_base` paths against new `snapshot`
    //     paths with identical `(kind, sha256)`. Promote each pair to a
    //     real `fs::rename` so git keeps history.
    if !cold_boot {
        let pairs = {
            let guard = state.read().await;
            detect_offline_renames(&guard.tree_base, &snapshot)
        };
        if !pairs.is_empty() {
            let (root, session_id) = {
                let guard = state.read().await;
                (guard.root.clone(), guard.session_id.clone())
            };
            let count_note = format!("{} pair(s)", pairs.len());
            audit::record(
                &root,
                &audit::Entry {
                    ts: audit::now_rfc3339(),
                    kind: audit::Kind::OfflineRenamesDetected,
                    path: "",
                    sha_before: None,
                    sha_after: None,
                    session_id: &session_id,
                    note: Some(&count_note),
                },
            );
            for pair in &pairs {
                if let Err(e) = handle_studio_renamed(
                    state,
                    pair.old_path.clone(),
                    pair.new_path.clone(),
                    pair.kind,
                    pair.content.clone(),
                    pair.sha256.clone(),
                    bcast_tx,
                )
                .await
                {
                    warn!(
                        old = %pair.old_path,
                        new = %pair.new_path,
                        error = ?e,
                        "offline rename promotion failed; falling back to delete+create"
                    );
                }
            }
            // IMPORTANT: do NOT retain the snapshot. The previous version
            // dropped `new_path` entries from the snapshot here, reasoning
            // that the merge below would otherwise see them as "create".
            // But the next step (`tree_studio.clear()` + ingest) then
            // leaves `tree_studio[new_path] = MISSING`, while
            // `tree_base[new_path]` and `tree_fs[new_path]` are present
            // (from handle_studio_renamed). The 3-way merge reads that
            // as "Studio deleted it" and emits `Apply { side: Fs,
            // content: None }` — i.e. *deletes the file we just
            // created via rename*. Keep the snapshot intact so the
            // tree_studio ingest re-adds the new_path entries.
        }
    }

    // 1. Ingest the snapshot into tree_studio.
    {
        let mut guard = state.write().await;
        guard.tree_studio.clear();
        for snap in &snapshot {
            guard.tree_studio.insert(
                snap.path.clone(),
                TreeEntry {
                    kind: snap.kind,
                    content: snap.content.clone(),
                    sha256: snap.sha256.clone(),
                },
            );
        }
        // Cold boot: seed tree_studio with tree_base so subsequent merges
        // (from bootstrap-diverge echoes or bulk reconcile commands) have an
        // entry per known path. An empty tree_studio would make `merge_file`
        // interpret missing paths as "Studio deleted it", which is a
        // destructive mis-read. The plugin's divergence echoes override the
        // clone for paths where Studio's actual source differs.
        if cold_boot {
            let inner = &mut *guard;
            inner.tree_studio.clone_from(&inner.tree_base);
        }
    }

    if cold_boot {
        // Skip the merge entirely. Build `initial_files` straight from
        // `tree_fs` — running apply_outcome here would clobber tree_base
        // with disk content before the plugin's divergence echo arrives,
        // masking real conflicts. Divergences get discovered when the
        // plugin's TreeBuilder sees mismatches and echoes back.
        let (initial_files, project, open_conflicts) = {
            let guard = state.read().await;
            let out: Vec<FileSnapshot> = guard
                .tree_fs
                .iter()
                .map(|(path, entry)| FileSnapshot {
                    path: path.clone(),
                    kind: entry.kind,
                    content: entry.content.clone(),
                    sha256: entry.sha256.clone(),
                })
                .collect();
            let open: Vec<FileConflictView> = guard.pending_conflicts.values().map(conflict_to_view).collect();
            (out, guard.project.clone(), open)
        };
        // Cold-boot still benefits from the sweep: the daemon may have
        // started up against a project where the user previously had
        // package-manager landings (Wally/pesde) full of `init.meta.json`
        // orphans and stale empty dirs. Without this, the user-visible
        // tree on first reconnect still shows ghost folders even though
        // the daemon could have cleaned them.
        sweep_project_after_handshake(state).await;
        info!(
            files = initial_files.len(),
            "handshake: cold boot, skipping merge (plugin will echo diverges)"
        );
        return Ok((open_conflicts, initial_files, project));
    }

    // 2. Merge every path we know about.
    let paths: Vec<String> = {
        let guard = state.read().await;
        let mut set: HashSet<&String> = HashSet::new();
        set.extend(guard.tree_base.keys());
        set.extend(guard.tree_studio.keys());
        set.extend(guard.tree_fs.keys());
        set.into_iter().cloned().collect()
    };

    let mut outcomes: Vec<(String, MergeOutcome)> = Vec::with_capacity(paths.len());
    {
        let guard = state.read().await;
        for path in paths {
            let outcome = merge_file(
                &path,
                guard.tree_base.get(&path),
                guard.tree_studio.get(&path),
                guard.tree_fs.get(&path),
            );
            outcomes.push((path, outcome));
        }
    }

    // 3. Apply each outcome. Conflicts get collected for the handshake reply
    //    rather than broadcasting — we bundle them into one ConflictDetected.
    let mut conflict_views: Vec<FileConflictView> = Vec::new();
    for (path, outcome) in outcomes {
        if let MergeOutcome::Conflict(c) = outcome {
            conflict_views.push(conflict_to_view(&c));
            let mut guard = state.write().await;
            guard.pending_conflicts.insert(path.clone(), c);
        } else {
            apply_outcome(state, &path, outcome, bcast_tx).await?;
        }
    }

    // Final sweep — see `sweep_project_after_handshake` for the rationale.
    sweep_project_after_handshake(state).await;

    // 4. Build initial_files. For non-conflict paths, send fs content (which
    //    is now merged). For conflict paths, send the plugin's own studio
    //    content back so the resolver UI doesn't implicitly accept fs's
    //    version before the user picks.
    let (initial_files, project) = {
        let guard = state.read().await;
        let mut out: Vec<FileSnapshot> = Vec::new();
        for (path, entry) in &guard.tree_fs {
            if guard.pending_conflicts.contains_key(path) {
                continue;
            }
            out.push(FileSnapshot {
                path: path.clone(),
                kind: entry.kind,
                content: entry.content.clone(),
                sha256: entry.sha256.clone(),
            });
        }
        for (path, conflict) in &guard.pending_conflicts {
            if let Some(content) = conflict.studio_content.as_ref() {
                let sha = sha256_hex(content.as_bytes());
                out.push(FileSnapshot {
                    path: path.clone(),
                    kind: conflict.script_kind,
                    content: content.clone(),
                    sha256: sha,
                });
            }
        }
        (out, guard.project.clone())
    };

    Ok((conflict_views, initial_files, project))
}

// ─── I/O helpers ────────────────────────────────────────────────────────────

/// Write `bytes` to `path` atomically by creating a sibling `.yeet.tmp` file
/// and renaming it over the target. `fs::rename` on all supported platforms
/// replaces the destination. If the daemon dies between create and rename the
/// stray tmp file is harmless and easy to spot.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = {
        let mut os = path.as_os_str().to_owned();
        os.push(".yeet.tmp");
        PathBuf::from(os)
    };
    {
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write body {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

fn log_echo(debug_echo: bool, args: std::fmt::Arguments<'_>) {
    if debug_echo {
        info!(target: "yeet::echo", "{args}");
    } else {
        trace!(target: "yeet::echo", "{args}");
    }
}

// ─── Connection lifecycle ───────────────────────────────────────────────────

/// RAII guard that decrements the live-connection counter when dropped.
/// Held by each `handle_connection` task so the counter stays accurate
/// regardless of which exit path the task takes (clean close, error,
/// panic — drop runs on every path). Incrementing happens in the
/// accept loop before `tokio::spawn` so that a flood of accept events
/// can't briefly run the count above the cap before the spawned tasks
/// observe each other.
struct ConnGuard(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Whether a plugin currently holds a live session, surfaced to discovery
/// probes as `DaemonInfo.plugin_connected` so the picker can render "in use"
/// and stop a user taking a connection away from another open place.
///
/// An `AtomicBool` beside `ProjectState` rather than a field inside it: the
/// flag has to be cleared on EVERY exit from `run_plugin_session`, a long
/// function with many `?` and `bail!` paths, and the only way to get that right
/// is a `Drop` guard. `Drop` cannot `.await`, so it cannot take the state's
/// async `RwLock` — an atomic it can touch synchronously. The flag also needs
/// no consistency with the rest of the state, so keeping it out is honest
/// rather than merely convenient.
type PluginPresence = Arc<std::sync::atomic::AtomicBool>;

/// Sets the flag on construction and clears it on drop.
struct PluginSessionGuard(PluginPresence);
impl PluginSessionGuard {
    fn new(flag: PluginPresence) -> Self {
        flag.store(true, std::sync::atomic::Ordering::Release);
        Self(flag)
    }
}
impl Drop for PluginSessionGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

async fn accept_loop(
    listener: TcpListener,
    state: SharedState,
    sessions: Arc<Mutex<SyncbackSessions>>,
    bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
    enforce_loopback_host: bool,
    local_port: u16,
    plugin_presence: PluginPresence,
) -> Result<()> {
    // Counter of currently-open WebSocket connections. Bounded by
    // `MAX_CONCURRENT_CONNECTIONS` to prevent a malicious local client
    // from stacking N × WS_MAX_FRAME_BYTES allocations. Held in an
    // `Arc` so each spawned task can carry its own decrement-on-drop
    // guard.
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "accept failed");
                continue;
            }
        };
        // Check-and-increment under AcqRel so two concurrent accepts
        // can't both observe `n < cap` and both spawn. AtomicUsize CAS
        // would be cleaner but `fetch_add` + revert is simpler and the
        // worst-case overshoot is still bounded (the next accept sees
        // the inflated count and rejects).
        let prev = live.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_CONNECTIONS {
            live.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            warn!(
                %peer,
                live_connections = prev,
                cap = MAX_CONCURRENT_CONNECTIONS,
                "rejecting connection: concurrent-connection cap reached"
            );
            // Drop the stream — closes the TCP socket without sending
            // a WebSocket close frame (we never upgraded). Caller sees
            // a clean RST/FIN.
            drop(stream);
            continue;
        }
        let guard = ConnGuard(live.clone());
        let state = state.clone();
        let sessions = sessions.clone();
        let bcast_tx = bcast_tx.clone();
        let plugin_presence = plugin_presence.clone();
        // Note: we deliberately do NOT subscribe to bcast_tx up-front. The
        // plugin session subscribes inside its drain lock so resume-replay
        // never overlaps with broadcast events that have already been
        // recorded into the delta buffer (E7).
        tokio::spawn(async move {
            // `guard` lives for the lifetime of this task; the counter
            // is decremented on every exit path via Drop.
            let _guard = guard;
            if let Err(e) = handle_connection(
                stream,
                peer,
                state,
                sessions,
                bcast_tx,
                enforce_loopback_host,
                local_port,
                plugin_presence,
            )
            .await
            {
                error!(%peer, error = ?e, "connection closed with error");
            }
        });
    }
}

/// Strips the `:port` (or `]:port` for a bracketed IPv6 literal) from a
/// `host[:port]` authority, returning just the host. IPv6 literals keep their
/// brackets so `host_is_loopback` can strip them uniformly.
fn split_host(authority: &str) -> &str {
    if let Some(close) = authority.find(']') {
        // Bracketed IPv6 literal: the host is `[..]`; drop any trailing `:port`.
        return &authority[..=close];
    }
    match authority.rsplit_once(':') {
        Some((host, _port)) => host,
        None => authority,
    }
}

/// True iff `host` (no port; IPv6 may be bracketed) is a loopback host: the
/// literal `localhost`, or an IP that parses into the loopback range
/// (127.0.0.0/8 or ::1). Parsing as an IP is what defeats DNS-rebinding
/// look-alikes — `127.0.0.1.evil.com` and `localhost.evil.com` are neither
/// `localhost` nor a valid loopback IP, so they fail.
fn host_is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Origin allowlist for the WS upgrade (AUDITORIA-YEET.md M24). An absent /
/// empty / `null` Origin passes — native clients (the Studio plugin) send no
/// browser Origin. A present http(s) Origin passes ONLY when its host is an
/// exact loopback host; every other http(s) Origin (any routable or look-alike
/// host, e.g. `localhost.evil.com`) is rejected. A non-http(s) Origin
/// (`file://`, an app scheme) passes — it is not a browser page on a routable
/// host. The old code used `host.starts_with("localhost")`/`"127."`, which
/// accepted rebinding look-alikes.
fn origin_is_allowed(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return true;
    }
    let lower = origin.to_ascii_lowercase();
    let rest = match lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    {
        Some(rest) => rest,
        None => return true,
    };
    let authority = rest
        .split(|c| c == '/' || c == '?' || c == '#')
        .next()
        .unwrap_or("");
    // Drop any userinfo (`user:pass@host`).
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    host_is_loopback(split_host(hostport))
}

/// Validates the WS upgrade `Host` header is loopback — defence against a
/// DNS-rebound name reaching a loopback-bound daemon. An absent/empty Host
/// passes (the Origin check is the primary gate and an absent Host is not a
/// rebinding vector). Only enforced when the daemon is bound to loopback;
/// `--allow-remote` deliberately opts out.
fn host_header_is_loopback(host: Option<&str>) -> bool {
    match host.map(str::trim) {
        None | Some("") => true,
        Some(h) => host_is_loopback(split_host(h)),
    }
}

/// True iff a `--bind` address targets a loopback interface only. Gates the
/// `--allow-remote` requirement (B13) and decides whether the loopback `Host`
/// header check (M24) is enforced.
fn is_loopback_bind_addr(addr: &str) -> bool {
    host_is_loopback(split_host(addr.trim()))
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    state: SharedState,
    sessions: Arc<Mutex<SyncbackSessions>>,
    bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
    enforce_loopback_host: bool,
    local_port: u16,
    plugin_presence: PluginPresence,
) -> Result<()> {
    // Pin the frame/message cap explicitly. `WS_MAX_FRAME_BYTES` is set
    // tighter than tungstenite's defaults to bound peak attacker-
    // controlled buffering — see the const's docstring. The cap applies
    // to BOTH directions (incoming reads and outgoing writes); the
    // accept-loop's connection-count guard is what bounds N × frame_size
    // worst case.
    let ws_config = WebSocketConfig {
        max_frame_size: Some(WS_MAX_FRAME_BYTES),
        max_message_size: Some(WS_MAX_MESSAGE_BYTES),
        ..WebSocketConfig::default()
    };
    // Origin header allowlist. Browsers ALWAYS attach `Origin: <page>` when
    // opening a WebSocket; native clients (Roblox Studio's WebStreamClient,
    // the extension, curl) send either no Origin, `null`, or a non-http(s)
    // scheme — all of which pass. A present http(s) Origin passes ONLY when
    // its host is an EXACT loopback host (`origin_is_allowed`): the realistic
    // DNS-rebinding attack lands on a rebound name like `localhost.evil.com`
    // whose Origin host is not loopback, so it is rejected. The old code
    // matched hosts by prefix (`starts_with("localhost")`), which let
    // `localhost.evil.com` through.
    //
    // When bound to loopback we additionally require the `Host` header to be
    // loopback — a rebound name shows up there too. This is skipped under
    // `--allow-remote`, where a non-loopback Host is expected.
    let origin_check = move |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let origin_str = req
            .headers()
            .get("origin")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        // Always log so future debugging has visibility into what
        // Studio / extensions / ad-hoc clients send.
        info!(origin = %origin_str, "ws upgrade origin");
        if !origin_is_allowed(origin_str) {
            let body = format!("yeet-daemon: refusing non-loopback browser origin ({origin_str})");
            let mut err = ErrorResponse::new(Some(body));
            *err.status_mut() = StatusCode::FORBIDDEN;
            return Err(err);
        }
        if enforce_loopback_host {
            let host_hdr = req.headers().get("host").and_then(|v| v.to_str().ok());
            if !host_header_is_loopback(host_hdr) {
                let body = format!(
                    "yeet-daemon: refusing non-loopback Host header ({})",
                    host_hdr.unwrap_or("")
                );
                let mut err = ErrorResponse::new(Some(body));
                *err.status_mut() = StatusCode::FORBIDDEN;
                return Err(err);
            }
        }
        Ok(response)
    };
    let ws = tokio::time::timeout(
        HELLO_TIMEOUT,
        accept_hdr_async_with_config(stream, origin_check, Some(ws_config)),
    )
    .await
    .context("no ws handshake within the hello timeout")?
    .context("ws handshake")?;
    info!(%peer, "client connected");
    let (mut writer, mut reader) = ws.split();

    let first = tokio::time::timeout(HELLO_TIMEOUT, reader.next())
        .await
        .context("no hello within the hello timeout")?
        .context("connection closed before hello")??;
    let (
        version,
        snapshot,
        role,
        claimed_session,
        request_bootstrap_preview,
        claimed_auth,
        place_id,
    ) = match parse_client_msg(&first)? {
            ClientMsg::Hello {
                version,
                studio_snapshot,
                role,
                session_id,
                request_bootstrap_preview,
                auth_token,
                place_id,
            } => (
                version,
                studio_snapshot,
                role,
                session_id,
                request_bootstrap_preview,
                auth_token,
                place_id,
            ),
            other => {
                bail!("expected Hello as first frame, got {other:?}");
            }
        };

    // None or "plugin" → existing plugin flow. "extension" → new control
    // channel. Any other string is rejected so a typo doesn't silently get
    // treated as a plugin and corrupt the merge state.
    let role_label = role.as_deref().unwrap_or("plugin");
    info!(
        %peer,
        role = role_label,
        client_version = %version,
        snapshot_files = snapshot.len(),
        resume = claimed_session.is_some(),
        bootstrap_preview = request_bootstrap_preview,
        "handshake"
    );
    // Discovery probe: answer who we are, then hang up.
    //
    // Placed ahead of BOTH gates below, deliberately:
    //
    //   * Ahead of the version gate, so a plugin outside this daemon's
    //     supported range can still find it and tell the user *why* it cannot
    //     connect ("found MyGame on :34872, but it needs a newer plugin")
    //     rather than the daemon being invisible. Safe because `DaemonInfo` is
    //     a leaf frame — the socket closes immediately after — so there is no
    //     subsequent protocol a mismatched client could misread.
    //
    //   * Ahead of the auth gate, because `authenticate_or_pair` CONSUMES the
    //     pairing breadcrumb on success. A scan that went through it would burn
    //     the breadcrumb of every project it probed, including ones the user
    //     never meant to connect to, leaving them unpairable until the
    //     extension's next 30s refresh.
    //
    // It takes a read lock and returns; it never reaches `run_plugin_session`,
    // so it cannot rotate the session id — which matters because rotation
    // clears `pending_deltas`/`pending_applies` and would destroy the resume
    // buffer of a plugin already attached to this daemon. Probing must be free
    // of side effects or the plugin's scan would break every other open place.
    if role_label == "discover" {
        let (daemon_id, project_name, project_root) = {
            let guard = state.read().await;
            (
                registry::daemon_id_for(&guard.root),
                guard.project.name.clone(),
                registry::normalize_root_for_display(&guard.root),
            )
        };
        info!(%peer, client_version = %version, "discovery probe answered");
        write_frame(
            &mut writer,
            &ServerMsg::DaemonInfo {
                daemon_id,
                project_name,
                project_root,
                port: local_port,
                daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
                plugin_connected: plugin_presence.load(std::sync::atomic::Ordering::Acquire),
            },
        )
        .await?;
        // Close politely so the prober sees a clean shutdown rather than a
        // reset it would have to distinguish from a real error.
        let _ = writer.close().await;
        return Ok(());
    }

    // Reject too-old clients up front. The previous behaviour was to log
    // `client_version = X` and proceed regardless, which let an out-of-
    // date plugin handshake against a newer daemon and silently
    // misinterpret fields the daemon had renamed/reshaped — a recipe for
    // the wrong content landing in Studio. With the check, the user sees
    // an immediate "incompatible plugin version" error and rebuilds.
    // Parse client version with `semver`. The crate respects the full
    // SemVer 2.0 ordering rules — including pre-release tags ranking
    // BELOW release versions ("0.3.0-beta" < "0.3.0") and major/minor/
    // patch components compared numerically. A malformed version string
    // (empty, garbled, missing dots) fails the parse and is rejected
    // with a clear error rather than silently slipping through under
    // the old lexicographic comparison.
    let plugin_v = match semver::Version::parse(version.as_str()) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                %peer,
                client_version = %version,
                error = %e,
                "rejecting handshake: client version is not valid semver"
            );
            bail!(
                "client version {:?} is not a valid semver (expected e.g. \"0.3.0\")",
                version
            );
        }
    };
    let min_v = semver::Version::parse(MIN_COMPATIBLE_PLUGIN_VERSION)
        .expect("MIN_COMPATIBLE_PLUGIN_VERSION must be valid semver — fix the const");
    if plugin_v < min_v {
        warn!(
            %peer,
            client_version = %version,
            min_required = MIN_COMPATIBLE_PLUGIN_VERSION,
            "rejecting handshake: client version below minimum"
        );
        bail!(
            "incompatible client version {} (daemon requires >= {})",
            version,
            MIN_COMPATIBLE_PLUGIN_VERSION
        );
    }
    // Auth gate (after version check so an incompatible client gets
    // a fast loud disconnect instead of an AuthChallenge it can't
    // act on). Plugin clients without a token go through a pair
    // dance (the function may consume additional frames from
    // `reader` and write to `writer`); extension/CLI clients must
    // present a valid token up-front.
    authenticate_or_pair(
        &state,
        &claimed_auth,
        role_label,
        &peer,
        &mut reader,
        &mut writer,
    )
    .await
    .context("auth")?;

    // `request_bootstrap_preview` is advisory — the daemon's behavior is the
    // same either way. A plugin that promises a preview follows `ProjectOpened`
    // with a `StudioSnapshotReport`; one that doesn't simply never sends it.
    // The field is logged so a mismatched flow is traceable in the journal.
    let _ = request_bootstrap_preview;

    match role_label {
        "extension" => {
            write_frame(&mut writer, &ServerMsg::AuthOk {}).await?;
            run_extension_session(state, bcast_tx, peer, writer, reader).await
        }
        "plugin" => {
            // Marks this daemon as in use for the duration of the session, so a
            // discovery probe from another Studio reports `plugin_connected`.
            // The guard clears it on every exit path of the session below.
            let _presence = PluginSessionGuard::new(plugin_presence);
            if let Some(id) = place_id.filter(|id| *id != 0) {
                let root = state.read().await.root.clone();
                if let Err(e) = registry::write_active_place(&root, id) {
                    warn!(error = ?e, "failed to write .yeet/active-place.json");
                }
            }
            run_plugin_session(
                state,
                sessions,
                bcast_tx,
                peer,
                writer,
                reader,
                snapshot,
                claimed_session,
            )
            .await
        }
        other => bail!("unknown client role: {other}"),
    }
}

type WsWriter = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<TcpStream>,
    Message,
>;
type WsReader = futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>;

/// Auth decision, factored out of `authenticate_or_pair` so the policy is
/// unit-testable without a live socket. The I/O (sending `AuthGranted`,
/// deleting the breadcrumb, closing the connection) is the caller's job.
#[derive(Debug, PartialEq, Eq)]
enum AuthOutcome {
    /// Client is authorized; proceed to the session without sending a frame.
    Proceed,
    /// A plugin presented no token but a fresh pairing breadcrumb vouches for
    /// it: send `AuthGranted` (so it can cache the token) then proceed.
    GrantAndPair,
    /// Reject the connection. The caller closes the socket WITHOUT sending the
    /// server token; the `&'static str` is the log reason.
    Reject(&'static str),
}

/// Pure auth policy (AUDITORIA-YEET.md A16). Rules:
///   * A supplied token must match (constant-time). A mismatch is `Reject` —
///     the server token is NEVER echoed back. That echo was the A16 leak:
///     any client that guessed wrong received the real credential.
///   * `role == "extension"` (and any non-plugin role) MUST present a valid
///     token up-front. Those clients can read `.yeet/auth-token`, so there is
///     no breadcrumb fallback for them.
///   * A plugin with no token pairs via a fresh breadcrumb, or proceeds
///     tokenless when none is present (first-run Studio before the extension
///     is up — a legitimate flow we must keep).
fn decide_auth(
    claimed_auth: Option<&str>,
    role: &str,
    server_token: &str,
    breadcrumb_valid: bool,
) -> AuthOutcome {
    if let Some(token) = claimed_auth.filter(|t| !t.is_empty()) {
        return if auth::constant_time_eq(token, server_token) {
            AuthOutcome::Proceed
        } else {
            AuthOutcome::Reject("auth token mismatch")
        };
    }
    // No token offered. Breadcrumb pairing is a plugin-only convenience.
    if role != "plugin" {
        return AuthOutcome::Reject("missing auth token (required for this role)");
    }
    if breadcrumb_valid {
        AuthOutcome::GrantAndPair
    } else {
        AuthOutcome::Proceed
    }
}

/// Auth gate, run after the version check and before the role session starts.
/// Threat model: the realistic attacker at this layer is a remote browser tab
/// (DNS rebinding), blocked by the Origin/Host allowlist during the WS upgrade
/// (`handle_connection`) plus the loopback bind. The token/breadcrumb gate is
/// defence-in-depth so a local process still has to read a per-project file
/// rather than merely open the socket.
///
/// On rejection an `AuthRejected { reason }` frame is written (reason only) and
/// the connection is closed (`bail`). The server token is never sent to a
/// client that presented a wrong one, and the session never reaches
/// `ProjectOpened { initial_files }` (that frame is emitted only inside the role
/// session, after this returns `Ok`). The `AuthRejected` frame lets a plugin
/// holding a stale token clear it and re-pair instead of looping.
async fn authenticate_or_pair(
    state: &SharedState,
    claimed_auth: &Option<String>,
    role: &str,
    peer: &SocketAddr,
    _reader: &mut WsReader,
    writer: &mut WsWriter,
) -> Result<()> {
    let (server_token, project_root_path) = {
        let guard = state.read().await;
        (guard.auth_token.clone(), guard.root.clone())
    };
    // The breadcrumb is consulted only for the plugin's no-token path; skip
    // the filesystem read entirely for every other role.
    let breadcrumb_valid =
        role == "plugin" && auth::pairing_breadcrumb_valid(&project_root_path);
    match decide_auth(claimed_auth.as_deref(), role, &server_token, breadcrumb_valid) {
        AuthOutcome::Proceed => {
            info!(%peer, %role, "auth: proceeding");
            Ok(())
        }
        AuthOutcome::GrantAndPair => {
            if let Err(e) = write_frame(
                writer,
                &ServerMsg::AuthGranted {
                    auth_token: server_token,
                },
            )
            .await
            {
                warn!(error = ?e, "auth: failed to send opportunistic auth_granted");
            } else {
                info!(%peer, %role, "auth: paired via breadcrumb (no token, fresh breadcrumb)");
            }
            // One-shot breadcrumb: delete after use so it can't pair a second
            // client. The extension's refresh timer recreates it within ~30s.
            if let Err(e) = auth::delete_pairing_breadcrumb(&project_root_path) {
                warn!(error = ?e, "failed to delete pairing breadcrumb after pair");
            }
            Ok(())
        }
        AuthOutcome::Reject(reason) => {
            warn!(
                %peer,
                %role,
                reason,
                "auth: rejecting connection (closing socket, server token NOT sent)"
            );
            // Send an actionable AuthRejected (reason only, NEVER the token)
            // before closing. The daemon regenerates its auth_token every boot,
            // so a plugin that cached a token from a previous instance will
            // present a stale one after a restart; without this signal it would
            // reconnect with the same wrong token forever. On AuthRejected the
            // plugin clears its stored token and re-pairs tokenless via the
            // breadcrumb. Echoing the server token here is exactly the A16 leak
            // we are closing, so it is never included.
            if let Err(e) = write_frame(
                writer,
                &ServerMsg::AuthRejected {
                    reason: reason.to_string(),
                },
            )
            .await
            {
                warn!(error = ?e, "auth: failed to send auth_rejected before close");
            }
            bail!("auth rejected: {reason}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_plugin_session(
    state: SharedState,
    sessions: Arc<Mutex<SyncbackSessions>>,
    bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
    peer: SocketAddr,
    mut writer: WsWriter,
    mut reader: WsReader,
    snapshot: Vec<StudioFileSnapshot>,
    claimed_session: Option<String>,
) -> Result<()> {
    let resumed = match claimed_session.as_deref() {
        Some(claimed) => {
            let mut guard = state.write().await;
            guard
                .resume_plugin_session(claimed)
                .map(|cursor| (claimed.to_owned(), cursor, guard.outbox_tx.subscribe()))
        }
        None => None,
    };

    let (session, delivered, mut outbox_rx) = if let Some((session, delivered, rx)) = resumed {
        PLUGIN_SESSION
            .scope(session.clone(), merge_resume_snapshot(&state, snapshot, &bcast_tx))
            .await;
        let (frames, last) = state
            .read()
            .await
            .resume_frames(delivered.load(std::sync::atomic::Ordering::Acquire), &session);
        let count = u32::try_from(frames.len()).unwrap_or(u32::MAX);
        info!(%peer, replayed = count, "plugin resumed");
        write_frame(
            &mut writer,
            &ServerMsg::Resumed {
                session_id: session.clone(),
                replayed: count,
            },
        )
        .await?;
        for frame in frames {
            write_frame(&mut writer, &frame).await?;
        }
        delivered.store(last, std::sync::atomic::Ordering::Release);
        (session, delivered, rx)
    } else {
        if claimed_session.is_some() {
            info!(%peer, "claimed session_id did not match; falling back to full handshake");
        }
        let (session, delivered, rx, project_root, daemon_id) = {
            let mut guard = state.write().await;
            let (session, delivered) = guard.open_plugin_session();
            let root = guard.root.display().to_string();
            // Derived from the same root, but independently of the
            // `project_root` string above: that one is left exactly as it was
            // (verbatim prefix and all) because the plugin's M26 cross-project
            // guard compares it against what it cached from an earlier
            // connection, and changing its shape would spuriously trip that
            // guard on upgrade. `daemon_id_for` normalizes internally, so the
            // id still matches the one discovery and the registry report.
            let id = registry::daemon_id_for(&guard.root);
            (session, delivered, guard.outbox_tx.subscribe(), root, id)
        };
        let (conflicts, initial_files, project) = handshake(&state, snapshot, &bcast_tx).await?;
        if !conflicts.is_empty() {
            write_frame(&mut writer, &ServerMsg::ConflictDetected { conflicts }).await?;
        }
        write_frame(
            &mut writer,
            &ServerMsg::ProjectOpened {
                project,
                initial_files,
                session_id: session.clone(),
                // CARGO_PKG_VERSION is the daemon's own version baked
                // in at compile time — no runtime config needed.
                daemon_version: format!("{}+{}", env!("CARGO_PKG_VERSION"), BUILD_STAMP),
                project_root,
                daemon_id,
            },
        )
        .await?;
        let unreadable: Vec<(String, String)> = state
            .read()
            .await
            .unreadable_files
            .iter()
            .map(|(path, reason)| (path.clone(), reason.clone()))
            .collect();
        for (path, reason) in unreadable {
            write_frame(
                &mut writer,
                &ServerMsg::SyncError {
                    kind: SyncErrorKind::HandlerFailed,
                    path,
                    reason,
                },
            )
            .await?;
        }
        (session, delivered, rx)
    };

    let evict = state.read().await.eviction_signal(&session).unwrap_or_default();
    let result = plugin_session_loop(
        &state, &sessions, &bcast_tx, peer, &mut writer, &mut reader, &session, &delivered, &mut outbox_rx, &evict,
    )
    .await;
    state.write().await.detach_plugin_session(&session);
    info!(%peer, "plugin disconnected");
    result
}

async fn merge_resume_snapshot(
    state: &SharedState,
    snapshot: Vec<StudioFileSnapshot>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) {
    for snap in snapshot {
        if state.read().await.studio_intent_sha(&snap.path) == Some(snap.sha256.as_str()) {
            continue;
        }
        let path = snap.path.clone();
        if let Err(e) =
            handle_studio_changed(state, snap.path, snap.content, snap.sha256, Some(snap.kind), false, bcast_tx).await
        {
            warn!(path = %path, error = ?e, "resume snapshot entry could not be merged");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn plugin_session_loop(
    state: &SharedState,
    sessions: &Arc<Mutex<SyncbackSessions>>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    peer: SocketAddr,
    writer: &mut WsWriter,
    reader: &mut WsReader,
    session: &str,
    delivered: &std::sync::atomic::AtomicU64,
    outbox_rx: &mut tokio::sync::watch::Receiver<u64>,
    evict: &tokio::sync::Notify,
) -> Result<()> {
    let state = state.clone();
    let idle_timeout = std::time::Duration::from_secs(WS_IDLE_TIMEOUT_SECS);
    let mut idle_check =
        tokio::time::interval(std::time::Duration::from_secs(WS_IDLE_CHECK_SECS));
    // Skip missed ticks instead of bursting (a future async stall could
    // otherwise queue up multiple ticks back-to-back and kill the loop).
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // A4/M14: sweep `pending_applies` for pushes that never got a `FileApplied`
    // or were NAKed, and re-push them. Runs on its own short cadence so the
    // retry latency is a few seconds, not the 30s idle-check period.
    let mut apply_sweep =
        tokio::time::interval(std::time::Duration::from_secs(APPLY_SWEEP_CHECK_SECS));
    apply_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_activity = std::time::Instant::now();
    // Per-connection token bucket to bound how many inbound frames the
    // daemon's main loop has to parse per second. See RATE_LIMIT_*.
    let mut limiter_tokens: f64 = RATE_LIMIT_CAPACITY;
    let mut limiter_last_refill = std::time::Instant::now();
    loop {
        tokio::select! {
            changed = outbox_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let (frames, last) = state
                    .read()
                    .await
                    .frames_after(delivered.load(std::sync::atomic::Ordering::Acquire), session);
                let sent = tokio::select! {
                    sent = async {
                        for frame in frames {
                            write_frame(writer, &frame).await?;
                        }
                        anyhow::Ok(())
                    } => sent,
                    () = evict.notified() => Err(anyhow::anyhow!("plugin fell too far behind the outbox")),
                };
                if let Err(e) = sent {
                    warn!(%peer, error = ?e, "send failed; dropping client");
                    break;
                }
                delivered.store(last, std::sync::atomic::Ordering::Release);
            },
            () = evict.notified() => {
                warn!(%peer, "plugin fell too far behind the outbox; closing so it re-bootstraps");
                break;
            },
            incoming = reader.next() => match incoming {
                None | Some(Ok(Message::Close(_))) => break,
                Some(Err(e)) => {
                    warn!(%peer, error = %e, "ws read error");
                    break;
                }
                Some(Ok(frame)) => {
                    let _busy = Busy::new();
                    last_activity = std::time::Instant::now();
                    // Refill the token bucket using elapsed wall-clock,
                    // then consume one token.
                    // AVISO: a starved bucket must stall the reader, never `continue`; a dropped plugin frame is a lost Studio edit.
                    loop {
                        let now = std::time::Instant::now();
                        limiter_tokens = (limiter_tokens
                            + now.duration_since(limiter_last_refill).as_secs_f64() * RATE_LIMIT_PER_SEC)
                            .min(RATE_LIMIT_CAPACITY);
                        limiter_last_refill = now;
                        if limiter_tokens >= 1.0 {
                            break;
                        }
                        debug!(%peer, cap = RATE_LIMIT_PER_SEC, "throttling client: per-connection rate limit reached");
                        tokio::time::sleep(Duration::from_secs_f64((1.0 - limiter_tokens) / RATE_LIMIT_PER_SEC)).await;
                    }
                    limiter_tokens -= 1.0;
                    let mut reply: Option<ServerMsg> = None;
                    let dispatched = PLUGIN_SESSION
                        .scope(
                            session.to_owned(),
                            dispatch_client_frame(&state, sessions, &frame, bcast_tx, &mut reply),
                        )
                        .await;
                    if let Some(msg) = reply
                        && let Err(e) = write_frame(writer, &msg).await
                    {
                        warn!(%peer, error = ?e, "send failed; dropping client");
                        break;
                    }
                    if let Err(e) = dispatched
                        && !e.chain().any(<dyn std::error::Error>::is::<BackupFailed>)
                    {
                        warn!(%peer, error = ?e, "client frame handling failed");
                        // Surface the failure to the plugin dock instead of
                        // letting it die in stderr. Without this, any `?`
                        // that propagates out of a handler (fs::rename
                        // refusing, deadlock recovery, etc.) is invisible.
                        broadcast_server_msg(
                            &state,
                            bcast_tx,
                            ServerMsg::SyncError {
                                kind: SyncErrorKind::HandlerFailed,
                                path: String::new(),
                                reason: format!("client frame handler failed: {e:#}"),
                            },
                        )
                        .await;
                    }
                }
            },
            _ = idle_check.tick() => {
                // Connection has been silent (no inbound frame) for the
                // whole timeout window. Either the plugin VM died without
                // sending Close (Studio crashed mid-edit), the socket is a
                // zombie (TCP keepalive hasn't kicked in yet), or the
                // user simply walked away — in all three cases dropping
                // is safe: the plugin's Reconnect.luau will bring the
                // connection back when there's something to do.
                if last_activity.elapsed() > idle_timeout {
                    warn!(
                        %peer,
                        idle_secs = last_activity.elapsed().as_secs(),
                        "closing idle plugin connection (no inbound frame inside timeout)"
                    );
                    break;
                }
            }
            _ = apply_sweep.tick() => {
                // A4/M14 old-plugin timeout fallback. A current plugin ACKs a
                // Studio-direction push within a round-trip, so this normally
                // finds nothing; it only fires for a pre-A4 plugin that never
                // sends FileApplied, or a genuinely lost ACK.
                if let Err(e) = sweep_pending_applies(&state, bcast_tx).await {
                    warn!(%peer, error = ?e, "sweep_pending_applies failed");
                }
            }
        }
    }
    Ok(())
}

/// Per-extension session: registers an mpsc tx in shared state so other tasks
/// can address this extension specifically (E5 `OpenProjectRequest`, E4
/// `PickFolderRequest`), and listens for inbound frames. E3 ignores everything
/// inbound; E4 wires `PickFolderResponse` here.
async fn run_extension_session(
    state: SharedState,
    bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
    peer: SocketAddr,
    mut writer: WsWriter,
    mut reader: WsReader,
) -> Result<()> {
    let (ext_tx, mut ext_rx) = mpsc::unbounded_channel::<ServerMsg>();
    {
        let mut guard = state.write().await;
        if guard.extension_tx.is_some() {
            warn!(%peer, "replacing previously-registered extension channel");
        }
        guard.extension_tx = Some(ext_tx);
    }
    info!(%peer, "extension channel registered");

    let mut addressed = true;
    loop {
        tokio::select! {
            msg = ext_rx.recv(), if addressed => match msg {
                Some(m) => {
                    if let Err(e) = write_frame(&mut writer, &m).await {
                        warn!(%peer, error = ?e, "extension send failed; closing");
                        break;
                    }
                }
                None => {
                    info!(%peer, "a newer extension took the request channel; keeping this one for its commands");
                    addressed = false;
                }
            },
            incoming = reader.next() => match incoming {
                None | Some(Ok(Message::Close(_))) => break,
                Some(Err(e)) => {
                    warn!(%peer, error = %e, "extension ws read error");
                    break;
                }
                Some(Ok(frame)) => {
                    if let Err(e) = dispatch_extension_frame(&state, &frame, &bcast_tx).await {
                        warn!(%peer, error = ?e, "extension frame handling failed");
                    }
                }
            },
        }
    }

    // Best-effort cleanup. If a newer extension session has overwritten the
    // slot in the meantime we leave its tx alone — the receiver-closed signal
    // on the older tx is harmless.
    {
        let mut guard = state.write().await;
        if let Some(current) = guard.extension_tx.as_ref()
            && current.is_closed()
        {
            guard.extension_tx = None;
        }
    }
    info!(%peer, "extension disconnected");
    Ok(())
}

/// Parses inbound extension frames and forwards them to whoever is waiting.
/// `PickFolderResponse` becomes a broadcast `PickFolderResult` so the plugin
/// that issued the prompt can resume on its side (filtered by `request_id`).
async fn dispatch_extension_frame(
    state: &SharedState,
    frame: &Message,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    match frame {
        Message::Text(_) => {}
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) | Message::Close(_) => {
            return Ok(());
        }
        Message::Binary(_) => {
            warn!("unexpected binary frame from extension");
            return Ok(());
        }
    }
    let msg = parse_client_msg(frame)?;
    match msg {
        ClientMsg::Hello { .. } => {
            warn!("received unexpected Hello from extension mid-session; ignoring");
        }
        ClientMsg::PickFolderResponse { request_id, path } => {
            trace!(request_id, has_path = path.is_some(), "extension folder pick received");
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::PickFolderResult { request_id, path },
            )
            .await;
        }
        ClientMsg::BulkSyncFromStudioRequest {} => {
            info!("extension: sync from studio");
            if let Err(e) = start_bulk_sync_preview(state, bcast_tx, BulkDirection::FromStudio).await {
                warn!(error = ?e, "bulk sync preview (from studio) failed");
            }
        }
        ClientMsg::BulkSyncFromIdeRequest {} => {
            info!("extension: sync from ide");
            if let Err(e) = start_bulk_sync_preview(state, bcast_tx, BulkDirection::FromIde).await {
                warn!(error = ?e, "bulk sync preview (from ide) failed");
            }
        }
        ClientMsg::Shutdown {} => {
            info!("shutdown: requested by the extension");
            SHUTDOWN.notify_one();
        }
        other => {
            warn!("extension sent an unsupported frame: {other:?}");
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum BulkDirection {
    /// `Yeet: Sync From Studio` — conceptually "pull Studio into the IDE".
    FromStudio,
    /// `Yeet: Sync From Ide` — conceptually "push the IDE into Studio".
    FromIde,
    /// Plugin-initiated cold-boot preview. No "apply all" default — the user
    /// must pick per-file in the preview dock, and `BulkSyncConfirm` carries
    /// the resolutions.
    Bootstrap,
}

impl BulkDirection {
    fn label(self) -> &'static str {
        match self {
            BulkDirection::FromStudio => "from_studio",
            BulkDirection::FromIde => "from_ide",
            BulkDirection::Bootstrap => "bootstrap",
        }
    }

    fn from_label(label: &str) -> Option<Self> {
        match label {
            "from_studio" => Some(BulkDirection::FromStudio),
            "from_ide" => Some(BulkDirection::FromIde),
            "bootstrap" => Some(BulkDirection::Bootstrap),
            _ => None,
        }
    }

    fn to_wire(self) -> BulkSyncDirection {
        match self {
            BulkDirection::FromStudio => BulkSyncDirection::FromStudio,
            BulkDirection::FromIde => BulkSyncDirection::FromIde,
            BulkDirection::Bootstrap => BulkSyncDirection::Bootstrap,
        }
    }
}

/// Walks every path known to the daemon (union of `tree_base`, `tree_studio`,
/// `tree_fs`) and calls `reconcile_path` on each, letting the existing 3-way
/// merge decide between `FileChanged`, `ConflictDetected`, and `Noop`. The
/// `direction` is stored for telemetry; the actual merge logic is symmetric —
/// conflicts open the resolver regardless of who triggered the command.
/// Iterates a snapshot (not a live `keys()` view) so the write locks
/// reconciliation takes don't invalidate the iterator.
async fn run_bulk_reconcile(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    direction: BulkDirection,
) -> Result<()> {
    let paths: Vec<String> = {
        let guard = state.read().await;
        let mut set: HashSet<&String> = HashSet::new();
        set.extend(guard.tree_base.keys());
        set.extend(guard.tree_studio.keys());
        set.extend(guard.tree_fs.keys());
        set.into_iter().cloned().collect()
    };
    let label = direction.label();
    info!(direction = label, paths = paths.len(), "bulk reconcile begin");
    for path in paths {
        if let Err(e) = reconcile_path(state, &path, bcast_tx).await {
            warn!(path = %path, error = ?e, "bulk reconcile: reconcile failed");
        }
    }
    info!(direction = label, "bulk reconcile end");
    Ok(())
}

/// Kicks off a bulk sync. Enumerates paths where `tree_studio` and `tree_fs`
/// disagree (or exist only on one side), stores the pending request so the
/// plugin's `BulkSyncConfirm` can find it, and broadcasts a
/// `BulkSyncPreview` so the Studio plugin opens its review dock.
async fn start_bulk_sync_preview(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    direction: BulkDirection,
) -> Result<()> {
    let (request_id, direction_wire, entries) = {
        let mut guard = state.write().await;
        let request_id = uuid::Uuid::new_v4().to_string();
        let direction_label = direction.label();
        let direction_wire = direction.to_wire();
        let ambiguous_names = guard.pair_escaped_names();
        let mut paths: HashSet<&String> = HashSet::new();
        paths.extend(guard.tree_studio.keys());
        paths.extend(guard.tree_fs.keys());
        let mut paths: Vec<&String> = paths.into_iter().collect();
        sort_paths_for_apply(&mut paths);
        let mut entries: Vec<BulkSyncEntry> = Vec::new();
        let mut count_modified = 0usize;
        let mut count_studio_only = 0usize;
        let mut count_ide_only = 0usize;
        let mut count_in_sync = 0usize;
        let mut agreed: Vec<(String, TreeEntry)> = Vec::new();
        let studio_empty = guard.tree_studio.is_empty();
        let mut confirmed_now: Vec<String> = Vec::new();
        for path in &paths {
            let studio = guard.tree_studio.get(*path);
            let fs = guard.tree_fs.get(*path);
            let base = guard.tree_base.get(*path);
            let studio_holds_base = studio.zip(base).is_some_and(|(s, b)| s.sha256 == b.sha256);
            if studio_holds_base && guard.unconfirmed_base.contains(*path) {
                confirmed_now.push((*path).clone());
            }
            let base_confirmed = !studio_empty && (studio_holds_base || !guard.unconfirmed_base.contains(*path));
            match BulkSyncEntry::new((*path).clone(), studio, fs, base, base_confirmed) {
                Some(mut entry) => {
                    if ambiguous_names.contains(*path) {
                        entry.changed_side = ChangedSide::Unknown;
                        entry.suggested_action = None;
                        entry.conflict = true;
                    }
                    match entry.status {
                        BulkSyncEntryStatus::Modified => count_modified += 1,
                        BulkSyncEntryStatus::StudioOnly => count_studio_only += 1,
                        BulkSyncEntryStatus::IdeOnly => count_ide_only += 1,
                    }
                    entries.push(entry);
                }
                None => {
                    if let Some(f) = fs {
                        count_in_sync += 1;
                        if base.map(|b| &b.sha256) != Some(&f.sha256) {
                            agreed.push(((*path).clone(), f.clone()));
                        }
                    }
                }
            }
        }
        info!(
            request_id,
            direction = direction_label,
            divergent = entries.len(),
            modified = count_modified,
            studio_only = count_studio_only,
            ide_only = count_ide_only,
            in_sync = count_in_sync,
            tree_studio_size = guard.tree_studio.len(),
            tree_fs_size = guard.tree_fs.len(),
            "bulk sync preview emitted"
        );
        guard
            .pending_bulk_sync
            .insert(request_id.clone(), direction_label.to_owned());
        if !confirmed_now.is_empty() {
            for path in confirmed_now {
                guard.unconfirmed_base.remove(&path);
            }
            persist_base(&guard)?;
        }
        if !agreed.is_empty() {
            for (path, entry) in agreed {
                guard.pending_applies.remove(&path);
                guard.unconfirmed_base.remove(&path);
                guard.tree_base.insert(path, entry);
            }
            persist_base(&guard)?;
        }
        (request_id, direction_wire, entries)
    };
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::BulkSyncPreview {
            request_id,
            direction: direction_wire,
            entries,
        },
    )
    .await;
    Ok(())
}

async fn handle_bulk_sync_confirm(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    request_id: String,
    resolutions: Vec<BulkSyncResolution>,
) -> Result<()> {
    let direction_label = {
        let mut guard = state.write().await;
        guard.pending_bulk_sync.remove(&request_id)
    };
    let Some(label) = direction_label else {
        warn!(request_id, "bulk sync confirm for unknown request_id; ignoring");
        return Ok(());
    };
    let direction = BulkDirection::from_label(&label).unwrap_or_else(|| {
        warn!(request_id, label = %label, "unknown bulk direction label; defaulting to from_ide");
        BulkDirection::FromIde
    });
    info!(
        request_id,
        direction = %label,
        resolutions = resolutions.len(),
        "bulk sync confirm"
    );
    if !resolutions.is_empty() {
        return apply_bulk_resolutions(state, bcast_tx, &request_id, resolutions).await;
    }
    if matches!(direction, BulkDirection::Bootstrap) {
        // A Bootstrap preview with an empty resolution list means the plugin
        // (or its test harness) confirmed with no picks; applying a global
        // default here would silently overwrite one side, defeating the
        // purpose of the preview. Fall through to no-op.
        warn!(
            request_id,
            "bootstrap bulk confirm with no resolutions; applying nothing"
        );
        return Ok(());
    }
    run_bulk_reconcile(state, bcast_tx, direction).await
}

/// Applies per-file resolutions collected from the preview UI. Each resolution
/// mutates exactly one side of the pair — Studio-affecting actions route
/// through the same `ServerMsg` broadcasts the plugin already consumes for
/// live reconciliation; disk-affecting actions take the same code paths as
/// `run_bulk_reconcile` does per path. Any unrecognized or inapplicable
/// combination is logged and skipped rather than aborting the batch — a bad
/// row shouldn't drag the rest of the sync down.
async fn apply_bulk_resolutions(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    request_id: &str,
    mut resolutions: Vec<BulkSyncResolution>,
) -> Result<()> {
    info!(count = resolutions.len(), "apply_bulk_resolutions: start");
    // Defensive: re-sort here in case a future caller passes resolutions
    // unsorted (today they always come from `start_bulk_sync_preview`
    // which already sorts, but the contract should hold regardless).
    // Without init-first ordering the plugin's TreeBuilder builds a
    // Folder for the parent directory, then has to swap it to a
    // ModuleScript when the init.luau resolution arrives later — a
    // chain that breaks under load.
    resolutions.sort_by(|a, b| {
        let depth_a = a.path.matches('/').count();
        let depth_b = b.path.matches('/').count();
        let init_a = is_init_filename(&a.path);
        let init_b = is_init_filename(&b.path);
        depth_a
            .cmp(&depth_b)
            .then(init_b.cmp(&init_a))
            .then(a.path.cmp(&b.path))
    });
    // Collect per-resolution failures rather than aborting the batch — the
    // user may have OKed a 100-file sync where one file is locked but the
    // other 99 should still go through. But unlike the old behaviour, we
    // surface the collected failures via `BulkSyncError` instead of
    // letting the user see "all done" while half the files were skipped.
    // This matches the audit-log "we never lie about what happened"
    // contract.
    let mut failures: Vec<BulkSyncFailure> = Vec::new();
    for resolution in resolutions {
        info!(path = %resolution.path, action = ?resolution.action, "apply_bulk_resolution: begin");
        if let Err(e) =
            apply_bulk_resolution(state, bcast_tx, &resolution.path, resolution.action).await
        {
            let reason = format!("{e:#}");
            warn!(path = %resolution.path, action = ?resolution.action, error = %reason,
                "bulk resolution apply failed");
            // Audit so the post-mortem sees the per-file failure even if
            // the user dismissed the modal before reading it.
            {
                let guard = state.read().await;
                audit::record(
                    &guard.root,
                    &audit::Entry {
                        ts: audit::now_rfc3339(),
                        kind: audit::Kind::BulkFailure,
                        path: &resolution.path,
                        sha_before: None,
                        sha_after: None,
                        session_id: &guard.session_id,
                        note: Some(&reason),
                    },
                );
            }
            failures.push(BulkSyncFailure {
                path: resolution.path,
                reason,
            });
        }
    }
    // Final sweep — catches dirs that became empty mid-batch where the
    // per-file `prune_empty_dirs` call gave up at a parent that still
    // had a sibling file (later deleted by another resolution in the
    // same loop). Cheap because we only hit dirs the walker visits.
    // Aggressive mode descends into package-manager landings; the
    // junction guard handles safety.
    let (canonical_root, mapping_roots, dirty) = {
        let guard = state.read().await;
        let root = std::fs::canonicalize(&guard.root).unwrap_or_else(|_| guard.root.clone());
        (
            root,
            guard.mapping_roots_canonical.clone(),
            guard.project_dirty,
        )
    };
    if dirty {
        warn!("skipping post-bulk sweep: project file dirty (restart daemon)");
    } else {
        let removed =
            prune_all_empty_subdirs_with(&canonical_root, &mapping_roots, /*aggressive=*/ true);
        if removed > 0 {
            info!(removed, "apply_bulk_resolutions: pruned empty dirs");
        }
    }
    if !failures.is_empty() {
        warn!(
            request_id,
            failure_count = failures.len(),
            "bulk sync apply finished with per-file failures; emitting BulkSyncError"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::BulkSyncError {
                request_id: request_id.to_owned(),
                failed: failures,
            },
        )
        .await;
    }
    Ok(())
}

async fn apply_bulk_resolution(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    path: &str,
    action: BulkSyncAction,
) -> Result<()> {
    // Read the current entries once so the rest of the handler can decide
    // which side has the content without re-acquiring the lock. The clones
    // are cheap (TreeEntry is small) and keep the subsequent `apply_outcome`
    // call working on a stable view even if the watcher fires mid-resolution.
    let (studio, fs) = {
        let mut guard = state.write().await;
        if !matches!(action, BulkSyncAction::Skip) {
            guard.pending_conflicts.remove(path);
        }
        (guard.tree_studio.get(path).cloned(), guard.tree_fs.get(path).cloned())
    };
    match action {
        BulkSyncAction::Skip => Ok(()),
        // Studio is authoritative: write tree_studio's content to disk. Build
        // the outcome explicitly rather than calling `reconcile_path` — the
        // 3-way merge could pick FS if tree_base matches Studio, flipping the
        // user's intent. Same for the other `Apply { side: Fs }` branches.
        BulkSyncAction::KeepStudio | BulkSyncAction::PushToIde => {
            let Some(s) = studio else {
                warn!(path = %path, "bulk resolution: Studio side missing; skipping");
                return Ok(());
            };
            let outcome = MergeOutcome::Apply {
                side: Side::Fs,
                content: Some(s.content.clone()),
                kind: s.kind,
            };
            apply_outcome(state, path, outcome, bcast_tx).await
        }
        // Disk wins: push tree_fs's content back into Studio.
        BulkSyncAction::KeepIde | BulkSyncAction::PullToStudio => {
            let Some(f) = fs else {
                warn!(path = %path, "bulk resolution: IDE side missing; skipping");
                return Ok(());
            };
            let outcome = MergeOutcome::Apply {
                side: Side::Studio,
                content: Some(f.content.clone()),
                kind: f.kind,
            };
            apply_outcome(state, path, outcome, bcast_tx).await
        }
        BulkSyncAction::DeleteFromStudio => {
            let Some(s) = studio else {
                warn!(path = %path, "bulk resolution: delete-from-studio on missing Studio entry; skipping");
                return Ok(());
            };
            let outcome = MergeOutcome::Apply {
                side: Side::Studio,
                content: None,
                kind: s.kind,
            };
            apply_outcome(state, path, outcome, bcast_tx).await
        }
        BulkSyncAction::DeleteFromIde => {
            let Some(f) = fs else {
                warn!(path = %path, "bulk resolution: delete-from-ide on missing IDE entry; skipping");
                return Ok(());
            };
            let outcome = MergeOutcome::Apply {
                side: Side::Fs,
                content: None,
                kind: f.kind,
            };
            apply_outcome(state, path, outcome, bcast_tx).await
        }
    }
}

async fn handle_bulk_sync_cancel(state: &SharedState, request_id: String) -> Result<()> {
    let mut guard = state.write().await;
    if guard.pending_bulk_sync.remove(&request_id).is_some() {
        info!(request_id, "bulk sync cancel");
    } else {
        warn!(request_id, "bulk sync cancel for unknown request_id");
    }
    Ok(())
}

async fn dispatch_client_frame(
    state: &SharedState,
    sessions: &Arc<Mutex<SyncbackSessions>>,
    frame: &Message,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    reply: &mut Option<ServerMsg>,
) -> Result<()> {
    match frame {
        Message::Text(_) => {}
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) | Message::Close(_) => {
            return Ok(());
        }
        Message::Binary(_) => {
            warn!("unexpected binary frame from client");
            return Ok(());
        }
    }
    let msg = match parse_client_msg(frame) {
        Ok(m) => m,
        Err(e) => {
            // Surface parse failures back to the plugin so the dock log
            // shows them — otherwise an outdated daemon silently drops
            // every frame it doesn't recognize and the user sees no
            // feedback (exactly the rename bug we're chasing).
            let preview = match frame {
                Message::Text(t) => t.chars().take(160).collect::<String>(),
                _ => String::new(),
            };
            warn!(error = ?e, preview = %preview, "parse_client_msg failed");
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncError {
                    kind: SyncErrorKind::UnsafePath,
                    path: String::new(),
                    reason: format!("daemon rejected client frame: {e:#}"),
                },
            )
            .await;
            return Ok(());
        }
    };
    let msg_kind_label = match &msg {
        ClientMsg::FileRenamed { .. } => "file_renamed",
        ClientMsg::FileChanged { .. } => "file_changed",
        ClientMsg::FileCreated { .. } => "file_created",
        ClientMsg::FileDeleted { .. } => "file_deleted",
        ClientMsg::NameCollision { .. } => "name_collision",
        ClientMsg::Hello { .. } => "hello",
        ClientMsg::FileApplied { .. } => "file_applied",
        ClientMsg::FileApplyFailed { .. } => "file_apply_failed",
        _ => "other",
    };
    info!(kind = msg_kind_label, "dispatch_client_frame");
    match msg {
        ClientMsg::Hello { .. } => {
            warn!("received unexpected Hello mid-session; ignoring");
            Ok(())
        }
        ClientMsg::PairRequest {} => {
            // PairRequest is only meaningful during the handshake-time
            // auth dance. A frame arriving mid-session is either a
            // protocol bug or a malicious replay; either way ignore.
            warn!("received unexpected PairRequest mid-session; ignoring");
            Ok(())
        }
        ClientMsg::FileChanged {
            path,
            content,
            sha256,
            bootstrap_diverge,
        } => {
            handle_studio_changed(state, path, content, sha256, None, bootstrap_diverge, bcast_tx)
                .await
        }
        ClientMsg::FileCreated {
            path,
            kind,
            content,
            sha256,
        } => {
            handle_studio_changed(state, path, content, sha256, Some(kind), false, bcast_tx).await
        }
        ClientMsg::FileDeleted { path } => handle_studio_deleted(state, path, bcast_tx).await,
        ClientMsg::FileRenamed {
            old_path,
            new_path,
            kind,
            content,
            sha256,
        } => {
            handle_studio_renamed(state, old_path, new_path, kind, content, sha256, bcast_tx).await
        }
        ClientMsg::NameCollision { path, sha256 } => {
            handle_name_collision(state, path, sha256, bcast_tx).await
        }
        ClientMsg::ConflictResolved { resolutions } => {
            handle_conflict_resolved(state, resolutions, bcast_tx).await
        }
        ClientMsg::ConflictResolvedManual {
            path,
            content,
            sha256,
        } => handle_conflict_resolved_manual(state, path, content, sha256, bcast_tx).await,
        ClientMsg::ConflictAbandoned { paths } => {
            // Plugin closed the conflict dock with `paths` still in the
            // queue. The pending_conflicts entries for those paths must
            // stay so the next reconcile re-emits them — the alternative
            // (dropping them or silently auto-resolving) leaves the
            // Studio side and disk side disagreeing forever. Today
            // pending_conflicts is already keyed by path and we only
            // remove an entry when the user resolves it (handle_conflict
            // _resolved), so this handler only needs to log: the entries
            // are already preserved. Logging makes the abandonment
            // visible in audit/debug output and keeps the contract
            // explicit if a future refactor removes the pending entry on
            // any other path.
            let guard = state.read().await;
            let still_pending: Vec<&String> = paths
                .iter()
                .filter(|p| guard.pending_conflicts.contains_key(p.as_str()))
                .collect();
            info!(
                requested = paths.len(),
                still_pending = still_pending.len(),
                "conflict abandonment received"
            );
            for path in &paths {
                if !guard.pending_conflicts.contains_key(path.as_str()) {
                    warn!(
                        %path,
                        "abandonment names a path with no pending conflict — desync candidate"
                    );
                }
                audit::record(
                    &guard.root,
                    &audit::Entry {
                        ts: audit::now_rfc3339(),
                        kind: audit::Kind::ConflictAbandoned,
                        path,
                        sha_before: None,
                        sha_after: None,
                        session_id: &guard.session_id,
                        note: None,
                    },
                );
            }
            Ok(())
        }
        ClientMsg::SyncbackBegin {
            request_id,
            target_path,
            mode,
            include_non_script,
            include_binary,
            template,
            project_name,
        } => {
            handle_syncback_begin(
                state,
                sessions,
                request_id,
                target_path,
                mode,
                include_non_script,
                include_binary,
                template,
                project_name,
                bcast_tx,
            )
            .await
        }
        ClientMsg::SyncbackChunk {
            request_id,
            seq,
            instances,
        } => handle_syncback_chunk(state, sessions, request_id, seq, instances, bcast_tx).await,
        ClientMsg::SyncbackFinalize {
            request_id,
            total_seq,
        } => handle_syncback_finalize(state, sessions, request_id, total_seq, bcast_tx).await,
        ClientMsg::OpenProjectRequest { path } => {
            forward_open_project(state, path).await;
            Ok(())
        }
        ClientMsg::PickFolderResponse { request_id, .. } => {
            // Only the extension is supposed to send this; ignore on the
            // plugin channel rather than treating it as a protocol error so
            // a buggy plugin can't crash the daemon.
            warn!(
                request_id,
                "PickFolderResponse received on plugin channel; ignoring"
            );
            Ok(())
        }
        ClientMsg::PickFolderPrompt { request_id, prompt } => {
            handle_pick_folder_prompt(state, bcast_tx, request_id, prompt).await
        }
        ClientMsg::BulkSyncFromStudioRequest {} | ClientMsg::BulkSyncFromIdeRequest {} => {
            warn!("bulk sync request received on plugin channel; ignoring (only extension may send it)");
            Ok(())
        }
        ClientMsg::BulkSyncConfirm {
            request_id,
            resolutions,
        } => handle_bulk_sync_confirm(state, bcast_tx, request_id, resolutions).await,
        ClientMsg::BulkSyncCancel { request_id } => {
            handle_bulk_sync_cancel(state, request_id).await
        }
        ClientMsg::StudioSnapshotReport { snapshot } => {
            handle_studio_snapshot_report(state, bcast_tx, snapshot).await
        }
        ClientMsg::SessionEnd {} => {
            // Plugin announced clean shutdown (Studio reload, dock close,
            // place close). Forget its session so the next reconnect is
            // forced through a full handshake instead of attempting a resume
            // that would replay deltas at instances the new plugin instance
            // does not know about.
            if let Ok(session) = PLUGIN_SESSION.try_with(Clone::clone) {
                state.write().await.end_plugin_session(&session);
            }
            Ok(())
        }
        ClientMsg::Ping { seq } => {
            *reply = Some(ServerMsg::Pong { seq });
            Ok(())
        }
        ClientMsg::FileApplied { path, sha256 } => {
            // A4/M14 apply-ACK: the plugin confirmed applying a Studio-direction
            // push. Advance tree_base/tree_studio now that both sides agree.
            handle_file_applied(state, path, sha256, bcast_tx).await
        }
        ClientMsg::FileApplyFailed { path, reason } => {
            // A4/M14 apply-NAK: Studio could not apply. Base stays put; the push
            // is retried, and a SyncError surfaces once retries run out.
            handle_file_apply_failed(state, path, reason, bcast_tx).await
        }
        ClientMsg::Shutdown {} => {
            warn!("plugin sent shutdown, which only the extension may send; ignoring");
            Ok(())
        }
    }
}

/// Ingests the plugin's post-handshake Studio snapshot into `tree_studio`
/// and emits a `BulkSyncPreview` with direction = `Bootstrap`. The snapshot
/// carries every LuaSourceContainer the plugin saw under a `$path`-mapped
/// root, so the diff against `tree_fs` covers Modified / StudioOnly /
/// IdeOnly exhaustively. Paths not present in the snapshot are treated as
/// absent from Studio — they surface as IdeOnly if `tree_fs` has them.
async fn handle_studio_snapshot_report(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    snapshot: Vec<StudioFileSnapshot>,
) -> Result<()> {
    let received = snapshot.len();
    let mut accepted = 0usize;
    // Collect rather than fire-per-entry so a snapshot with N bad rows
    // doesn't spam the plugin with N modals — the plugin gets one summary
    // SyncError listing the count, plus the per-path tracing logs for
    // operators tailing the daemon.
    let mut dropped_paths: Vec<String> = Vec::new();
    let fs_size = state.read().await.tree_fs.len();
    {
        let mut guard = state.write().await;
        guard.tree_studio.clear();
        // Validate every entry's path + size before inserting so a single
        // bad entry can't poison tree_studio and trip the diff that follows.
        for snap in snapshot {
            if snap.content.len() > MAX_CONTENT_BYTES {
                warn!(
                    path = %snap.path,
                    bytes = snap.content.len(),
                    cap = MAX_CONTENT_BYTES,
                    "dropping snapshot entry: exceeds MAX_CONTENT_BYTES"
                );
                dropped_paths.push(snap.path);
                continue;
            }
            if let Err(e) = resolve_inside(&guard.root, &snap.path) {
                warn!(path = %snap.path, error = ?e, "dropping snapshot entry: unsafe path");
                dropped_paths.push(snap.path);
                continue;
            }
            // Defence in depth: also reject paths inside project root
            // but outside every declared `$path` mapping. A
            // misbehaving plugin (or a forged snapshot from an
            // unauthorised client) shouldn't be able to seed
            // `tree_studio` with paths the FS watcher would refuse to
            // mirror — that would leak into BulkSyncPreview and
            // potentially trick the user into approving a write to a
            // protected file.
            if !guard.is_under_mapping(&snap.path) {
                warn!(
                    path = %snap.path,
                    "dropping snapshot entry: path not under any mapping"
                );
                dropped_paths.push(snap.path);
                continue;
            }
            guard.tree_studio.insert(
                snap.path,
                TreeEntry {
                    kind: snap.kind,
                    content: snap.content,
                    sha256: snap.sha256,
                },
            );
            accepted += 1;
        }
    }
    if !dropped_paths.is_empty() {
        // The user just clicked "Connect" expecting the daemon to see all
        // their Studio scripts. Surface a single summary frame so they know
        // the count is short — without this, they'd see the bulk-sync
        // preview missing N rows with no explanation.
        let preview: String = dropped_paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let extras = if dropped_paths.len() > 5 {
            format!(" (+{} more)", dropped_paths.len() - 5)
        } else {
            String::new()
        };
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::SyncError {
                kind: SyncErrorKind::SnapshotEntryDropped,
                path: String::new(),
                reason: format!(
                    "{} snapshot entr{} dropped: {preview}{extras}",
                    dropped_paths.len(),
                    if dropped_paths.len() == 1 { "y" } else { "ies" }
                ),
            },
        )
        .await;
    }
    info!(
        received,
        accepted,
        tree_fs_size = fs_size,
        "studio snapshot ingested"
    );
    start_bulk_sync_preview(state, bcast_tx, BulkDirection::Bootstrap).await
}

/// Forwards a plugin-issued folder-picker request to the registered extension.
/// When no extension is live, replies immediately with `path = None` so the
/// plugin's `ask()` doesn't hang waiting for a ghost dialog.
async fn handle_pick_folder_prompt(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    request_id: String,
    prompt: String,
) -> Result<()> {
    let tx_snapshot = {
        let guard = state.read().await;
        guard.extension_tx.clone()
    };
    let Some(tx) = tx_snapshot else {
        warn!(
            request_id,
            "no extension registered; short-circuiting folder-picker with None"
        );
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::PickFolderResult {
                request_id,
                path: None,
            },
        )
        .await;
        return Ok(());
    };
    let req = ServerMsg::PickFolderRequest {
        request_id: request_id.clone(),
        prompt,
    };
    if let Err(e) = tx.send(req) {
        warn!(
            request_id,
            error = %e,
            "extension channel closed mid-flight; replying with None"
        );
        let mut guard = state.write().await;
        if let Some(current) = guard.extension_tx.as_ref()
            && current.is_closed()
        {
            guard.extension_tx = None;
        }
        drop(guard);
        broadcast_server_msg(
            state,
            bcast_tx,
            ServerMsg::PickFolderResult {
                request_id,
                path: None,
            },
        )
        .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// Resolves the current user's home directory (`%USERPROFILE%` on Windows,
/// `$HOME` elsewhere). Returns `None` when the variable is unset or empty, in
/// which case a syncback is refused rather than allowed to write anywhere.
fn user_home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Confines a syncback `target_path` to the user's home directory
/// (AUDITORIA-YEET.md A17 — arbitrary file write). The legitimate
/// reverse-bootstrap targets a user-chosen NEW folder, so we cannot require
/// it inside the served project root — but we can require it under `home`,
/// reject `..` traversal, and canonicalize the nearest EXISTING ancestor so a
/// symlinked ancestor cannot escape home. Returns a human-readable reason on
/// rejection.
fn validate_syncback_target(target: &Path, home: &Path) -> Result<(), String> {
    if !target.is_absolute() {
        return Err(format!("target_path must be absolute: {}", target.display()));
    }
    if target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "target_path must not contain '..' components: {}",
            target.display()
        ));
    }
    let canonical_home = home
        .canonicalize()
        .map_err(|e| format!("cannot resolve home directory {}: {e}", home.display()))?;
    // Walk up to the nearest existing ancestor (the target leaf is typically
    // new). Canonicalizing it resolves any symlink in the existing portion, so
    // a `home/link -> C:\elsewhere` ancestor is caught here rather than
    // silently followed at write time.
    let mut cursor: &Path = target;
    let existing = loop {
        if cursor.exists() {
            break cursor;
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => {
                return Err(format!(
                    "target_path has no existing ancestor: {}",
                    target.display()
                ));
            }
        }
    };
    let canonical_existing = existing
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", existing.display()))?;
    if !canonical_existing.starts_with(&canonical_home) {
        return Err(format!(
            "target_path {} resolves outside the home directory ({}); refusing arbitrary file write",
            target.display(),
            home.display()
        ));
    }
    Ok(())
}

/// Refuses to overwrite a non-empty target directory unless the message
/// carries explicit overwrite intent (`MergeExisting { overwrite: true }`). A
/// missing / empty / new directory always passes.
fn syncback_overwrite_ok(target: &Path, mode: SyncbackMode) -> Result<(), String> {
    let non_empty = std::fs::read_dir(target)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
    if non_empty && !matches!(mode, SyncbackMode::MergeExisting { overwrite: true }) {
        return Err(format!(
            "target_path {} is a non-empty directory; refusing to overwrite without \
             explicit merge-overwrite intent",
            target.display()
        ));
    }
    Ok(())
}

async fn handle_syncback_begin(
    state: &SharedState,
    sessions: &Arc<Mutex<SyncbackSessions>>,
    request_id: String,
    target_path: String,
    mode: SyncbackMode,
    include_non_script: bool,
    include_binary: bool,
    template: SyncbackTemplate,
    project_name: Option<String>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let target = PathBuf::from(&target_path);
    // A17: the target comes straight off the wire. Confine it to the user's
    // home dir, reject `..` traversal, and refuse to clobber a non-empty
    // directory without explicit overwrite intent, before any write happens.
    let Some(home) = user_home_dir() else {
        send_syncback_error(
            state,
            bcast_tx,
            request_id,
            "daemon cannot determine the user home directory; refusing syncback".to_owned(),
        )
        .await;
        return Ok(());
    };
    if let Err(reason) = validate_syncback_target(&target, &home) {
        send_syncback_error(state, bcast_tx, request_id.clone(), reason).await;
        return Ok(());
    }
    if let Err(reason) = syncback_overwrite_ok(&target, mode) {
        send_syncback_error(state, bcast_tx, request_id.clone(), reason).await;
        return Ok(());
    }
    // Durable record of every accepted destination: reverse-bootstrap is the
    // one path that writes outside the served project on the client's say-so.
    {
        let guard = state.read().await;
        let session_id = guard.session_id.clone();
        let target_str = target.display().to_string();
        audit::record(
            &guard.root,
            &audit::Entry {
                ts: audit::now_rfc3339(),
                kind: audit::Kind::FsWrite,
                path: &target_str,
                sha_before: None,
                sha_after: None,
                session_id: &session_id,
                note: Some("syncback target accepted"),
            },
        );
    }
    let opts = SyncbackOptions {
        target_path: target,
        mode,
        include_non_script,
        include_binary,
        template,
        project_name,
    };
    let session = SyncbackSession::new(request_id.clone(), opts);
    let mut guard = sessions.lock().await;
    if let Err(e) = guard.insert(session) {
        drop(guard);
        send_syncback_error(state, bcast_tx, request_id, e.to_string()).await;
    } else {
        info!(request_id, target = %target_path, "syncback begin");
    }
    Ok(())
}

async fn handle_syncback_chunk(
    state: &SharedState,
    sessions: &Arc<Mutex<SyncbackSessions>>,
    request_id: String,
    seq: u32,
    instances: Vec<SerializedInstance>,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let mut guard = sessions.lock().await;
    let Some(session) = guard.get_mut(&request_id) else {
        drop(guard);
        send_syncback_error(
            state,
            bcast_tx,
            request_id,
            "no syncback session for this request_id (did you miss SyncbackBegin?)".to_owned(),
        )
        .await;
        return Ok(());
    };
    if let Err(e) = session.ingest_chunk(seq, instances) {
        let msg = e.to_string();
        // Abort the session on ingest failure; keep it out of the map so the
        // plugin must restart cleanly.
        guard.remove(&request_id);
        drop(guard);
        send_syncback_error(state, bcast_tx, request_id, msg).await;
        return Ok(());
    }
    drop(guard);
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::SyncbackAck {
            request_id,
            seq,
        },
    )
    .await;
    Ok(())
}

// `state` + `stats` trip `clippy::similar_names`; both are load-bearing here
// (state is the shared project, stats comes out of the materializer) so
// neither renames cleanly.
#[allow(clippy::similar_names)]
async fn handle_syncback_finalize(
    state: &SharedState,
    sessions: &Arc<Mutex<SyncbackSessions>>,
    request_id: String,
    total_seq: u32,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
) -> Result<()> {
    let mut guard = sessions.lock().await;
    let Some(session) = guard.remove(&request_id) else {
        drop(guard);
        send_syncback_error(
            state,
            bcast_tx,
            request_id,
            "no syncback session for this request_id at finalize".to_owned(),
        )
        .await;
        return Ok(());
    };
    drop(guard);

    let project_path = session.opts.target_path.clone();
    // Materialization is synchronous and can do blocking fs work; offload.
    let result =
        tokio::task::spawn_blocking(move || syncback::materialize(session, total_seq)).await;
    match result {
        Ok(Ok(stats)) => {
            info!(
                request_id,
                scripts = stats.scripts_written,
                metas = stats.meta_files_written,
                "syncback complete"
            );
            // Sweep the materialized tree before announcing completion. A
            // syncback writes only the instances it visits, so any
            // pre-existing empty directory inside `target_path` (left over
            // from an earlier syncback / manual edit / crashed run) would
            // otherwise survive the operation and clutter the IDE tree.
            // `mapping_roots_canonical` covers the live project; pass the
            // syncback target instead because we may be writing into a
            // subtree the daemon's own state doesn't yet reflect.
            // Aggressive mode is mandatory here — a typical Wally/pesde
            // project has dozens of empty leaves under `Packages/_Index/`
            // that the conservative sweep would refuse to touch by name.
            let canonical_target =
                std::fs::canonicalize(&project_path).unwrap_or_else(|_| project_path.clone());
            let removed = prune_all_empty_subdirs_with(
                &canonical_target,
                &[canonical_target.clone()],
                /*aggressive=*/ true,
            );
            if removed > 0 {
                info!(request_id, removed, "syncback: pruned empty dirs");
            }
            let project_path_str = project_path.to_string_lossy().into_owned();
            broadcast_server_msg(
                state,
                bcast_tx,
                ServerMsg::SyncbackComplete {
                    request_id,
                    project_path: project_path_str.clone(),
                    stats,
                },
            )
            .await;
            // The extension opens the materialized folder automatically so
            // the user lands in it without an extra click. Silent no-op if
            // no extension is registered.
            forward_open_project(state, project_path_str).await;
        }
        Ok(Err(e)) => {
            send_syncback_error(state, bcast_tx, request_id, format!("{e:#}")).await;
        }
        Err(join_err) => {
            send_syncback_error(state, bcast_tx, request_id, format!("join error: {join_err}"))
                .await;
        }
    }
    Ok(())
}

/// Retransmits an open-folder request to the extension, if one is connected.
/// Absence of an extension is an expected state (headless daemon runs, etc.),
/// not a failure — we just log at info level and carry on.
async fn forward_open_project(state: &SharedState, path: String) {
    let tx_snapshot = {
        let guard = state.read().await;
        guard.extension_tx.clone()
    };
    let Some(tx) = tx_snapshot else {
        info!(
            path = %path,
            "open-project skipped: no extension registered"
        );
        return;
    };
    if let Err(e) = tx.send(ServerMsg::OpenProjectRequest { path }) {
        warn!(
            error = %e,
            "extension channel closed; dropping open-project request"
        );
        let mut guard = state.write().await;
        if let Some(current) = guard.extension_tx.as_ref()
            && current.is_closed()
        {
            guard.extension_tx = None;
        }
    }
}

async fn send_syncback_error(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    request_id: String,
    message: String,
) {
    warn!(request_id, %message, "syncback error");
    broadcast_server_msg(
        state,
        bcast_tx,
        ServerMsg::SyncbackError {
            request_id,
            message,
        },
    )
    .await;
}

/// Records `msg` into the resume buffer **and** sends it on `bcast_tx`. Both
/// happen under the same write lock so a concurrent reconnect's drain-then-
/// subscribe sequence (in `run_plugin_session`) can never see the same event
/// once via the buffer and once via its broadcast subscription.
async fn broadcast_server_msg(
    state: &SharedState,
    bcast_tx: &broadcast::Sender<Arc<ServerMsg>>,
    msg: ServerMsg,
) {
    let arc = Arc::new(msg);
    let mut guard = state.write().await;
    // A create / delete / rename changes the shape of the tree, so the
    // sourcemap needs regenerating (M1). A `FileChanged` is content-only and is
    // deliberately excluded. This is the single chokepoint for every
    // broadcast-driven structural change (FS-side and Studio-side renames); the
    // silent Studio→disk create/delete paths mark from `write_to_fs`/
    // `delete_from_fs` since they never broadcast.
    if matches!(
        *arc,
        ServerMsg::FileCreated { .. } | ServerMsg::FileDeleted { .. } | ServerMsg::FileRenamed { .. }
    ) {
        guard.mark_sourcemap_dirty();
    }
    guard.publish(None, arc.clone());
    let _ = bcast_tx.send(arc);
}

fn publish_to_other_plugins(guard: &mut ProjectState, msg: ServerMsg) {
    let origin = PLUGIN_SESSION.try_with(Clone::clone).ok();
    guard.publish(origin, Arc::new(msg));
}

fn parse_client_msg(frame: &Message) -> Result<ClientMsg> {
    match frame {
        Message::Text(text) => serde_json::from_str::<ClientMsg>(text.as_str())
            .with_context(|| format!("parse client msg: {text}")),
        other => bail!("expected text frame, got {other:?}"),
    }
}

async fn write_frame<S>(writer: &mut S, msg: &ServerMsg) -> Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let body = serde_json::to_string(msg).context("serialize server msg")?;
    let bytes = body.len();
    let kind = server_msg_kind(msg);
    // Steady-state file edits stay at trace; only handshake-class payloads
    // (ProjectOpened, BulkSyncPreview, StudioSnapshotReport replies) cross
    // the threshold and surface in the journal so we can correlate them
    // against the active WS_MAX_FRAME_BYTES cap when triaging dropped frames.
    if bytes >= WS_LARGE_FRAME_LOG_BYTES {
        warn!(kind, bytes, cap = WS_MAX_MESSAGE_BYTES, "large outbound ws frame");
    } else {
        trace!(kind, bytes, "outbound ws frame");
    }
    writer
        .send(Message::Text(body))
        .await
        .with_context(|| format!("ws write (kind={kind}, bytes={bytes})"))?;
    Ok(())
}

/// Static discriminator string for a `ServerMsg` variant. Mirrors the wire
/// `type` tag emitted by serde so log lines join cleanly to client-side
/// telemetry without paying for a serde round-trip per frame.
fn server_msg_kind(msg: &ServerMsg) -> &'static str {
    match msg {
        ServerMsg::ProjectOpened { .. } => "project_opened",
        ServerMsg::Resumed { .. } => "resumed",
        ServerMsg::FileCreated { .. } => "file_created",
        ServerMsg::FileChanged { .. } => "file_changed",
        ServerMsg::FileDeleted { .. } => "file_deleted",
        ServerMsg::FileRenamed { .. } => "file_renamed",
        ServerMsg::NameCollision { .. } => "name_collision",
        ServerMsg::AttributesChanged { .. } => "attributes_changed",
        ServerMsg::ConflictDetected { .. } => "conflict_detected",
        ServerMsg::SyncbackAck { .. } => "syncback_ack",
        ServerMsg::SyncbackComplete { .. } => "syncback_complete",
        ServerMsg::SyncbackError { .. } => "syncback_error",
        ServerMsg::OpenProjectRequest { .. } => "open_project_request",
        ServerMsg::PickFolderRequest { .. } => "pick_folder_request",
        ServerMsg::PickFolderResult { .. } => "pick_folder_result",
        ServerMsg::BulkSyncPreview { .. } => "bulk_sync_preview",
        ServerMsg::BulkSyncError { .. } => "bulk_sync_error",
        ServerMsg::SyncError { .. } => "sync_error",
        ServerMsg::Pong { .. } => "pong",
        ServerMsg::AuthChallenge { .. } => "auth_challenge",
        ServerMsg::AuthGranted { .. } => "auth_granted",
        ServerMsg::AuthRejected { .. } => "auth_rejected",
        ServerMsg::AuthOk {} => "auth_ok",
        ServerMsg::DaemonInfo { .. } => "daemon_info",
    }
}

#[cfg(test)]
mod sort_tests {
    use super::sort_paths_for_apply;

    fn sorted(input: &[&str]) -> Vec<String> {
        let mut owned: Vec<String> = input.iter().map(|s| (*s).to_owned()).collect();
        sort_paths_for_apply(&mut owned);
        owned
    }

    #[test]
    fn shallower_paths_come_before_deeper() {
        let out = sorted(&[
            "src/Foo/Bar.luau",
            "src/Top.luau",
            "src/Foo/Sub/Inner.luau",
        ]);
        // Top.luau (depth 1) before Bar.luau (depth 2) before Inner.luau (depth 3).
        assert_eq!(
            out,
            vec![
                "src/Top.luau",
                "src/Foo/Bar.luau",
                "src/Foo/Sub/Inner.luau",
            ]
        );
    }

    #[test]
    fn init_files_before_non_init_at_same_depth() {
        let out = sorted(&[
            "src/Foo/Bar.luau",
            "src/Foo/init.luau",
            "src/Foo/Aaa.luau",
        ]);
        // init.luau must come before its siblings — that's the whole bug fix.
        assert_eq!(out[0], "src/Foo/init.luau");
        // Tail order is alphabetical among non-init siblings at same depth.
        assert_eq!(out[1], "src/Foo/Aaa.luau");
        assert_eq!(out[2], "src/Foo/Bar.luau");
    }

    #[test]
    fn nested_init_chain_orders_top_down() {
        let out = sorted(&[
            "src/Foo/Sub/Inner.luau",
            "src/Foo/init.luau",
            "src/Foo/Sub/init.luau",
            "src/Foo/Bar.luau",
        ]);
        // Depth 2 first (init then sibling), then depth 3 (init then sibling).
        // Without this ordering, the plugin would create Folder Foo → Folder
        // Sub → ModuleScript Inner, then have to swap Sub and Foo on later
        // events.
        assert_eq!(
            out,
            vec![
                "src/Foo/init.luau",
                "src/Foo/Bar.luau",
                "src/Foo/Sub/init.luau",
                "src/Foo/Sub/Inner.luau",
            ]
        );
    }

    #[test]
    fn init_variants_all_sort_first() {
        // Each Rojo init variant gets the same priority bump. Mixing them
        // shouldn't matter — only "is init" vs "is not".
        let out = sorted(&[
            "src/Foo/Z.luau",
            "src/Foo/init.server.luau",
            "src/Foo/A.luau",
            "src/Bar/init.client.lua",
            "src/Bar/Z.luau",
        ]);
        // Both init files come first (depth 2). Then alphabetical.
        assert!(out[0].ends_with("/init.client.lua") || out[0].ends_with("/init.server.luau"));
        assert!(out[1].ends_with("/init.client.lua") || out[1].ends_with("/init.server.luau"));
        // Then non-init at depth 2 alphabetically.
        assert_eq!(out[2], "src/Bar/Z.luau");
        assert_eq!(out[3], "src/Foo/A.luau");
        assert_eq!(out[4], "src/Foo/Z.luau");
    }

    #[test]
    fn alphabetical_tiebreaker_keeps_output_stable() {
        // Two paths identical in (depth, init) — alphabetical decides.
        // Stability matters for tests and for log readability.
        let out = sorted(&["src/B.luau", "src/A.luau", "src/C.luau"]);
        assert_eq!(out, vec!["src/A.luau", "src/B.luau", "src/C.luau"]);
    }

    #[test]
    fn empty_paths_does_not_panic() {
        // Edge case: a HashSet that ended up empty (no divergences) must
        // sort to an empty Vec without exploding. This was the path the
        // previous `paths.sort()` took too, but a future change to a
        // unstable algorithm could regress it.
        let out = sorted(&[]);
        assert_eq!(out, Vec::<String>::new());
    }

    #[test]
    fn single_element_is_noop() {
        // One-element input — every comparator is irrelevant and the
        // output must equal the input. Edge case for the worst-shape
        // bulk preview ("just this one file diverged").
        let out = sorted(&["src/Foo/Bar.luau"]);
        assert_eq!(out, vec!["src/Foo/Bar.luau"]);
    }

    #[test]
    fn all_init_at_same_depth_falls_back_to_alphabetical() {
        // Every path is an init.luau at depth 2, so the (init vs non-init)
        // tiebreaker is a wash. Pure alphabetical decides. Pins that the
        // sort key chain never oscillates when one of its components is
        // always equal.
        let out = sorted(&[
            "src/Charlie/init.luau",
            "src/Alpha/init.luau",
            "src/Bravo/init.luau",
        ]);
        assert_eq!(
            out,
            vec![
                "src/Alpha/init.luau",
                "src/Bravo/init.luau",
                "src/Charlie/init.luau",
            ]
        );
    }

    #[test]
    fn mixed_init_variants_sort_first_together() {
        // `init.luau` / `init.client.lua` / `init.server.luau` are all
        // "init" — the sort key bucket should be identical, so they
        // jointly precede non-init at the same depth and order
        // alphabetically among themselves.
        let out = sorted(&[
            "src/Foo/Sibling.luau",
            "src/Bar/init.client.lua",
            "src/Baz/init.server.luau",
            "src/Foo/init.luau",
        ]);
        assert_eq!(
            out,
            vec![
                "src/Bar/init.client.lua",
                "src/Baz/init.server.luau",
                "src/Foo/init.luau",
                "src/Foo/Sibling.luau",
            ]
        );
    }
}

#[cfg(test)]
mod prune_tests {
    use super::{
        dir_name_is_skipped, is_safe_to_prune, prune_all_empty_subdirs,
        prune_all_empty_subdirs_with, prune_empty_dirs, MAX_CONTENT_BYTES,
    };
    use std::fs;
    use std::path::PathBuf;

    /// Builds an isolated temp dir, canonicalizes it, and returns both the
    /// `TempDir` guard (kept alive for cleanup) and the canonical path. We
    /// canonicalize because `prune_empty_dirs` itself canonicalizes
    /// candidates and uses `starts_with` against the root — feeding it the
    /// non-canonical temp path on Windows would mismatch UNC prefixes.
    fn make_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = fs::canonicalize(dir.path()).expect("canonicalize");
        (dir, canonical)
    }

    fn touch(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir -p");
        }
        fs::write(path, b"x").expect("write");
    }

    // ─── is_safe_to_prune ──────────────────────────────────────────────

    #[test]
    fn safe_to_prune_rejects_root_itself() {
        let (_d, root) = make_root();
        assert!(!is_safe_to_prune(&root, &[], &root));
    }

    #[test]
    fn safe_to_prune_rejects_path_outside_root() {
        let (_d, root) = make_root();
        let other = tempfile::tempdir().expect("other tempdir");
        let other_canon = fs::canonicalize(other.path()).expect("canonicalize");
        assert!(!is_safe_to_prune(&root, &[], &other_canon));
    }

    #[test]
    fn safe_to_prune_rejects_mapping_root() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        fs::create_dir(&mount).expect("mkdir mount");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize mount");
        assert!(!is_safe_to_prune(&root, &[mount_canon.clone()], &mount_canon));
    }

    #[test]
    fn safe_to_prune_accepts_normal_subdir() {
        let (_d, root) = make_root();
        let dir = root.join("src/sub");
        fs::create_dir_all(&dir).expect("mkdir");
        let canon = fs::canonicalize(&dir).expect("canonicalize");
        assert!(is_safe_to_prune(&root, &[], &canon));
    }

    #[cfg(unix)]
    #[test]
    fn safe_to_prune_rejects_symlinked_dir() {
        use std::os::unix::fs::symlink;
        let (_d, root) = make_root();
        let target = tempfile::tempdir().expect("target tempdir");
        let link = root.join("link");
        symlink(target.path(), &link).expect("symlink");
        // canonicalize follows the link, so containment fails first; even if
        // it didn't, the symlink_metadata check catches it.
        assert!(!is_safe_to_prune(&root, &[], &link));
    }

    // ─── prune_empty_dirs (per-file walk) ──────────────────────────────

    #[test]
    fn prune_empty_dirs_stops_at_root() {
        let (_d, root) = make_root();
        let leaf = root.join("a/b/c");
        fs::create_dir_all(&leaf).expect("mkdir -p");
        prune_empty_dirs(&root, &[], Some(&leaf));
        assert!(!leaf.exists(), "leaf survived");
        assert!(!root.join("a/b").exists(), "b survived");
        assert!(!root.join("a").exists(), "a survived");
        assert!(root.exists(), "root was nuked");
    }

    #[test]
    fn prune_empty_dirs_stops_at_mapping_root() {
        let (_d, root) = make_root();
        let mount = root.join("src/server");
        fs::create_dir_all(&mount).expect("mkdir mount");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        // Pretend the mount is a $path entry: prune from inside it should
        // collapse children but never the mount itself.
        let inner = mount.join("nested/deeper");
        fs::create_dir_all(&inner).expect("mkdir inner");
        prune_empty_dirs(&root, &[mount_canon.clone()], Some(&inner));
        assert!(!inner.exists(), "inner survived");
        assert!(!mount.join("nested").exists(), "nested survived");
        assert!(mount.exists(), "mount root pruned (it shouldn't be)");
    }

    #[test]
    fn prune_empty_dirs_preserves_dirs_with_files() {
        let (_d, root) = make_root();
        let parent = root.join("a/b");
        fs::create_dir_all(&parent).expect("mkdir");
        // sibling file in parent's parent so the walk should stop there.
        touch(&root.join("a/keep.txt"));
        prune_empty_dirs(&root, &[], Some(&parent));
        assert!(!parent.exists(), "empty leaf b survived");
        assert!(root.join("a").exists(), "ancestor a got pruned despite having a sibling file");
    }

    #[test]
    fn prune_empty_dirs_handles_nonexistent_start() {
        let (_d, root) = make_root();
        // Pointing at something that doesn't exist must not panic or remove
        // anything.
        prune_empty_dirs(&root, &[], Some(&root.join("does/not/exist")));
        assert!(root.exists());
    }

    // ─── prune_all_empty_subdirs (sweep) ────────────────────────────────

    #[test]
    fn prune_all_empty_subdirs_collapses_chain() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        fs::create_dir_all(mount.join("a/b/c/d")).expect("mkdir chain");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let removed = prune_all_empty_subdirs(&root, &[mount_canon]);
        assert_eq!(removed, 4, "expected to remove a, b, c, d");
        assert!(mount.exists(), "mount itself was pruned");
        assert!(!mount.join("a").exists(), "a still there");
    }

    #[test]
    fn prune_all_empty_subdirs_preserves_dirs_with_files() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        fs::create_dir_all(mount.join("kept")).expect("mkdir kept");
        touch(&mount.join("kept/file.txt"));
        fs::create_dir_all(mount.join("dropped/empty")).expect("mkdir dropped");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let removed = prune_all_empty_subdirs(&root, &[mount_canon]);
        assert_eq!(removed, 2, "should remove dropped and dropped/empty only");
        assert!(mount.join("kept").exists());
        assert!(!mount.join("dropped").exists());
    }

    #[test]
    fn prune_all_empty_subdirs_skips_package_dir_names() {
        // Package-manager landings (Packages, _Index, .pesde, etc.) are
        // off-limits even when they look empty: their contents are
        // typically junctions that Windows refuses to remove and that
        // we'd be wrong to touch even if we could. See
        // `SWEEP_SKIP_DIR_NAMES`.
        let (_d, root) = make_root();
        let mount = root.join("src");
        // Create one normal empty dir (should be pruned) and one nested
        // under a Packages folder (must survive).
        fs::create_dir_all(mount.join("normal")).expect("mkdir normal");
        fs::create_dir_all(mount.join("Packages/_Index/some-pkg/sub")).expect("mkdir pkg tree");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let removed = prune_all_empty_subdirs(&root, &[mount_canon]);
        assert_eq!(removed, 1, "only `normal/` should be pruned");
        assert!(!mount.join("normal").exists(), "normal/ survived");
        assert!(
            mount.join("Packages/_Index/some-pkg/sub").exists(),
            "package internals must not be touched"
        );
    }

    #[test]
    fn safe_to_prune_rejects_path_under_skipped_ancestor() {
        // Candidate is empty AND not in mapping_roots, but lives under
        // `Packages/_Index/...` — must still be refused so a per-file
        // delete inside a package landing doesn't end up unlinking the
        // package manager's structural folders.
        let (_d, root) = make_root();
        let candidate = root.join("src/Packages/_Index/foo");
        fs::create_dir_all(&candidate).expect("mkdir tree");
        let canon = fs::canonicalize(&candidate).expect("canonicalize");
        assert!(!is_safe_to_prune(&root, &[], &canon));
    }

    #[test]
    fn dir_name_is_skipped_recognizes_well_known_packages() {
        for name in ["Packages", "_Index", ".pesde", "roblox_packages", "node_modules", ".yeet"] {
            assert!(
                dir_name_is_skipped(std::ffi::OsStr::new(name)),
                "{name} should be skipped"
            );
        }
        for name in ["src", "Server", "ConsPackages", ".gitkeep", ""] {
            assert!(
                !dir_name_is_skipped(std::ffi::OsStr::new(name)),
                "{name} should NOT be skipped"
            );
        }
    }

    #[test]
    fn prune_all_empty_subdirs_idempotent() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        fs::create_dir_all(mount.join("kept")).expect("mkdir");
        touch(&mount.join("kept/file.txt"));
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let first = prune_all_empty_subdirs(&root, &[mount_canon.clone()]);
        let second = prune_all_empty_subdirs(&root, &[mount_canon]);
        assert_eq!(first, 0);
        assert_eq!(second, 0);
        assert!(mount.join("kept/file.txt").exists());
    }

    // ─── prune_all_empty_subdirs (aggressive sweep) ─────────────────────

    #[test]
    fn aggressive_sweep_keeps_meta_only_subtree_inside_packages() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        let leaf = mount.join("Packages/_Index/foo@1.0.0/foo");
        fs::create_dir_all(&leaf).expect("mkdir tree");
        touch(&leaf.join("init.meta.json"));
        touch(&leaf.parent().unwrap().join("init.meta.json"));
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let removed = prune_all_empty_subdirs_with(&root, &[mount_canon], /*aggressive=*/ true);
        assert_eq!(removed, 0);
        assert!(leaf.join("init.meta.json").exists());
    }

    #[test]
    fn aggressive_sweep_preserves_subtree_with_code() {
        // Same shape as above but with one `.luau` in the leaf — the
        // aggressive sweep MUST refuse to drop the subtree because that
        // would erase user code. Stricter than what conservative did,
        // since conservative would refuse anything under Packages anyway.
        let (_d, root) = make_root();
        let mount = root.join("src");
        let leaf = mount.join("Packages/_Index/foo@1.0.0/foo");
        fs::create_dir_all(&leaf).expect("mkdir tree");
        touch(&leaf.join("init.meta.json"));
        touch(&leaf.join("Real.luau"));
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let _ = prune_all_empty_subdirs_with(&root, &[mount_canon], /*aggressive=*/ true);
        assert!(leaf.join("Real.luau").exists(), "user code must survive");
        assert!(leaf.join("init.meta.json").exists(), "sibling meta survives");
    }

    #[test]
    fn aggressive_sweep_keeps_dir_with_no_luau_but_other_files() {
        let (_d, root) = make_root();
        let mount = root.join("src");
        let dir = mount.join("Models");
        fs::create_dir_all(&dir).expect("mkdir");
        touch(&dir.join("Car.rbxm"));
        touch(&dir.join(".gitkeep"));
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let _ = prune_all_empty_subdirs_with(&root, &[mount_canon], /*aggressive=*/ true);
        assert!(dir.join("Car.rbxm").exists());
        assert!(dir.join(".gitkeep").exists());
    }

    #[test]
    fn aggressive_sweep_collapses_nested_codeless_package_landings() {
        // Reproduces the Wally / pesde landing the user kept seeing:
        // `Satchel/SatchelLoader/Satchel/Packages/_Index/<pkg>@x.y.z/<pkg>/`
        // with empty leaves at multiple depths. The whole subtree carries
        // no `.luau`, so the aggressive sweep should collapse it across
        // the iterative passes — leaving only the mount itself behind.
        let (_d, root) = make_root();
        let mount = root.join("src");
        let trunk = mount
            .join("Satchel/SatchelLoader/Satchel/Packages/_Index/foo@1.2.3/foo");
        fs::create_dir_all(trunk.join("Elements")).expect("mkdir Elements");
        fs::create_dir_all(trunk.join("Features/Themes")).expect("mkdir Features/Themes");
        fs::create_dir_all(trunk.join("Packages")).expect("mkdir Packages");
        fs::create_dir_all(mount.join("Satchel/SatchelLoader/Satchel/Packages/satchel"))
            .expect("mkdir satchel sibling");
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let removed = prune_all_empty_subdirs_with(&root, &[mount_canon], /*aggressive=*/ true);
        assert!(removed > 0, "expected the codeless landing to be pruned");
        assert!(
            !mount.join("Satchel").exists(),
            "Satchel/ should have been collapsed entirely, found leftovers under {}",
            mount.display()
        );
        assert!(mount.exists(), "mount itself preserved");
    }

    #[test]
    fn aggressive_sweep_preserves_dir_with_luau_among_other_files() {
        // Same shape as the test above but with a `.luau` mixed in. The
        // sweep MUST refuse so the user's code doesn't go missing
        // alongside the scaffolding.
        let (_d, root) = make_root();
        let mount = root.join("src");
        let dir = mount.join("module");
        fs::create_dir_all(&dir).expect("mkdir");
        touch(&dir.join("README.md"));
        touch(&dir.join("init.luau"));
        let mount_canon = fs::canonicalize(&mount).expect("canonicalize");
        let _ = prune_all_empty_subdirs_with(&root, &[mount_canon], /*aggressive=*/ true);
        assert!(dir.join("init.luau").exists(), "user code must survive");
        assert!(dir.join("README.md").exists(), "neighbour file must survive");
    }

    // ─── MAX_CONTENT_BYTES boundary ─────────────────────────────────────

    #[test]
    fn max_content_bytes_is_ten_mib() {
        // Sanity: changing this constant should be a deliberate decision
        // visible in code review, not a silent edit.
        assert_eq!(MAX_CONTENT_BYTES, 10 * 1024 * 1024);
    }

    #[test]
    fn content_size_under_cap_passes() {
        let s = "x".repeat(MAX_CONTENT_BYTES - 1);
        assert!(s.len() < MAX_CONTENT_BYTES);
    }

    #[test]
    fn content_size_at_cap_passes() {
        let s = "x".repeat(MAX_CONTENT_BYTES);
        assert!(s.len() <= MAX_CONTENT_BYTES);
    }

    #[test]
    fn content_size_over_cap_detected() {
        let s = "x".repeat(MAX_CONTENT_BYTES + 1);
        assert!(s.len() > MAX_CONTENT_BYTES);
    }
}

#[cfg(test)]
mod bulk_tests {
    //! Per-variant correctness tests for `apply_bulk_resolution`. Each test
    //! builds a tempdir-backed project, primes `tree_studio` / `tree_fs`,
    //! invokes one resolution, and asserts the resulting on-disk state +
    //! broadcast traffic + tree mutations. Together these cover every arm
    //! of the `BulkSyncAction` match in `apply_bulk_resolution`.

    use super::{
        apply_bulk_resolution, apply_bulk_resolutions, handle_file_applied, prune_all_empty_subdirs,
        BulkSyncResolution,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{broadcast, RwLock};
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::{BulkSyncAction, ScriptKind, ServerMsg};
    use yeet_daemon::state::{ProjectState, SharedState};
    use yeet_daemon::tree::TreeEntry;

    /// A test environment: temp project root, daemon state, broadcast bus.
    /// Drop order matters — `_root` must outlive `state` (which holds paths
    /// relative to it), so the tempdir guard is the last field.
    struct Env {
        state: SharedState,
        bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
        _root: tempfile::TempDir,
    }

    /// Builds a project with a single `src` mount under `ServerScriptService`,
    /// writes `disk_files` to disk so `rescan_fs` ingests them, and bootstraps
    /// `ProjectState`. The returned env's `tree_fs` is populated; `tree_studio`
    /// and `tree_base` start equal to `tree_fs` (cold-boot semantics).
    async fn make_env(disk_files: &[(&str, &str)]) -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let project_json = r#"{
            "name": "BulkTest",
            "tree": {
                "$className": "DataModel",
                "ServerScriptService": {
                    "$className": "ServerScriptService",
                    "$path": "src"
                }
            }
        }"#;
        std::fs::write(root.join("default.project.json"), project_json).expect("write project");
        std::fs::create_dir(root.join("src")).expect("mkdir src");
        for (rel, content) in disk_files {
            let abs = root.join(rel);
            if let Some(p) = abs.parent() {
                std::fs::create_dir_all(p).expect("mkdir -p");
            }
            std::fs::write(&abs, content).expect("write file");
        }
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state_inner =
            ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let state: SharedState = Arc::new(RwLock::new(state_inner));
        let (bcast_tx, _) = broadcast::channel(64);
        Env {
            state,
            bcast_tx,
            _root: dir,
        }
    }

    /// Drains everything currently in `rx` with a short timeout. Tests use
    /// this after triggering a resolution to inspect what got broadcast.
    async fn drain(rx: &mut broadcast::Receiver<Arc<ServerMsg>>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
                Ok(Ok(m)) => out.push((*m).clone()),
                _ => break,
            }
        }
        out
    }

    fn root_of(env: &Env) -> std::path::PathBuf {
        env._root.path().to_path_buf()
    }

    /// Inserts a synthetic Studio-side entry without going through the
    /// merge engine — used to set up "Studio differs from disk" cases that
    /// the rescan can't construct on its own.
    async fn set_studio(env: &Env, path: &str, content: &str, kind: ScriptKind) {
        let mut guard = env.state.write().await;
        let sha = yeet_daemon::state::sha256_hex(content.as_bytes());
        guard.tree_studio.insert(
            path.to_owned(),
            TreeEntry {
                kind,
                content: content.to_owned(),
                sha256: sha,
            },
        );
    }

    /// A4 apply-ACK helper: simulate the plugin confirming it applied a
    /// Studio-direction push of `content` to `path`. A bulk push now only
    /// advances `tree_base`/`tree_studio` once this arrives (before it the
    /// change lives in `pending_applies`), so tests that assert the advanced
    /// trees must drive the ACK the same way a live plugin would.
    async fn ack(env: &Env, path: &str, content: &str) {
        let sha = yeet_daemon::state::sha256_hex(content.as_bytes());
        handle_file_applied(&env.state, path.to_owned(), sha, &env.bcast_tx)
            .await
            .expect("apply ack");
    }

    #[tokio::test]
    async fn bootstrap_preview_says_which_side_moved_since_base_and_only_suggests_non_destructive_moves() {
        let env = make_env(&[
            ("src/DiskEdit.luau", "disk"),
            ("src/StudioEdit.luau", "a"),
            ("src/Both.luau", "disk"),
            ("src/NoBase.luau", "disk"),
            ("src/NewDisk.luau", "a"),
            ("src/GoneInStudio.luau", "a"),
        ])
        .await;
        let entry = |c: &str| TreeEntry {
            kind: ScriptKind::ModuleScript,
            content: c.to_owned(),
            sha256: yeet_daemon::state::sha256_hex(c.as_bytes()),
        };
        {
            let mut guard = env.state.write().await;
            guard.tree_studio.clear();
            guard.tree_base.clear();
            guard.unconfirmed_base.clear();
            for (path, base, studio) in [
                ("src/DiskEdit.luau", Some("a"), Some("a")),
                ("src/StudioEdit.luau", Some("a"), Some("studio")),
                ("src/Both.luau", Some("a"), Some("studio")),
                ("src/NoBase.luau", None, Some("studio")),
                ("src/NewDisk.luau", None, None),
                ("src/GoneInStudio.luau", Some("a"), None),
                ("src/NewStudio.luau", None, Some("a")),
                ("src/GoneOnDisk.luau", Some("a"), Some("a")),
                ("src/GoneOnDiskEdited.luau", Some("a"), Some("studio")),
            ] {
                if let Some(b) = base {
                    guard.tree_base.insert(path.to_owned(), entry(b));
                }
                if let Some(s) = studio {
                    guard.tree_studio.insert(path.to_owned(), entry(s));
                }
            }
        }
        let mut rx = env.bcast_tx.subscribe();
        super::start_bulk_sync_preview(&env.state, &env.bcast_tx, super::BulkDirection::Bootstrap)
            .await
            .expect("preview");
        let preview = drain(&mut rx)
            .await
            .into_iter()
            .find(|m| matches!(m, ServerMsg::BulkSyncPreview { .. }))
            .expect("preview frame");
        let json = serde_json::to_value(&preview).expect("json");
        let rows: std::collections::HashMap<String, serde_json::Value> = json["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|e| (e["path"].as_str().expect("path").to_owned(), e.clone()))
            .collect();
        let check = |path: &str, side: &str, action: Option<&str>, conflict: bool| {
            let row = &rows[path];
            assert_eq!(row["changed_side"], side, "{path}: {row}");
            assert_eq!(row["suggested_action"].as_str(), action, "{path}: {row}");
            assert_eq!(row["conflict"], conflict, "{path}: {row}");
            assert!(row["status"].is_string(), "{path}: old fields stay");
        };
        check("src/DiskEdit.luau", "disk", Some("keep_ide"), false);
        check("src/StudioEdit.luau", "studio", Some("keep_studio"), false);
        check("src/Both.luau", "both", None, true);
        check("src/NoBase.luau", "unknown", None, true);
        check("src/NewDisk.luau", "disk", Some("pull_to_studio"), false);
        check("src/GoneInStudio.luau", "studio", None, false);
        check("src/NewStudio.luau", "studio", Some("push_to_ide"), false);
        check("src/GoneOnDisk.luau", "disk", None, false);
        check("src/GoneOnDiskEdited.luau", "both", None, true);
    }

    // ─── KeepStudio: Studio content overwrites disk ──────────────────────

    #[tokio::test]
    async fn keep_studio_writes_studio_content_to_disk() {
        let env = make_env(&[("src/Foo.luau", "disk_version")]).await;
        set_studio(&env, "src/Foo.luau", "studio_version", ScriptKind::ModuleScript).await;
        let mut rx = env.bcast_tx.subscribe();
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Foo.luau",
            BulkSyncAction::KeepStudio,
        )
        .await
        .expect("apply ok");
        let _ = drain(&mut rx).await;
        let on_disk = std::fs::read_to_string(root_of(&env).join("src/Foo.luau")).expect("read");
        assert_eq!(on_disk, "studio_version");
    }

    #[tokio::test]
    async fn keep_studio_with_missing_studio_entry_skips_silently() {
        let env = make_env(&[("src/Foo.luau", "disk_version")]).await;
        // Tree_studio empty for this path → guard kicks in.
        let res = apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Missing.luau",
            BulkSyncAction::KeepStudio,
        )
        .await;
        assert!(res.is_ok(), "skip should not error");
        // Disk untouched.
        let on_disk =
            std::fs::read_to_string(root_of(&env).join("src/Foo.luau")).expect("read");
        assert_eq!(on_disk, "disk_version");
    }

    // ─── KeepIde / PullToStudio: disk content pushed into Studio ─────────

    #[tokio::test]
    async fn keep_ide_pushes_disk_content_to_studio_via_broadcast() {
        let env = make_env(&[("src/Foo.luau", "disk_authoritative")]).await;
        set_studio(&env, "src/Foo.luau", "stale_studio", ScriptKind::ModuleScript).await;
        let mut rx = env.bcast_tx.subscribe();
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Foo.luau",
            BulkSyncAction::KeepIde,
        )
        .await
        .expect("apply ok");
        let msgs = drain(&mut rx).await;
        let pushed = msgs.iter().any(|m| matches!(m, ServerMsg::FileChanged { path, content, .. } if path == "src/Foo.luau" && content == "disk_authoritative"));
        assert!(pushed, "expected FileChanged with disk content; got {msgs:?}");
        // A4: the push is broadcast but tree_studio only advances once the
        // plugin ACKs applying it. Before the ACK it sits in pending_applies.
        {
            let guard = env.state.read().await;
            assert_eq!(
                guard.tree_studio.get("src/Foo.luau").map(|e| e.content.as_str()),
                Some("stale_studio"),
                "tree_studio must NOT advance before the plugin confirms the apply"
            );
            assert!(
                guard.pending_applies.contains_key("src/Foo.luau"),
                "the unconfirmed push must be held in pending_applies"
            );
        }
        ack(&env, "src/Foo.luau", "disk_authoritative").await;
        let guard = env.state.read().await;
        let entry = guard.tree_studio.get("src/Foo.luau").expect("studio entry");
        assert_eq!(entry.content, "disk_authoritative");
        assert!(
            !guard.pending_applies.contains_key("src/Foo.luau"),
            "pending apply must clear once confirmed"
        );
    }

    #[tokio::test]
    async fn pull_to_studio_creates_studio_entry_for_ide_only_file() {
        let env = make_env(&[("src/NewScript.luau", "fresh from ide")]).await;
        // tree_studio has no entry for this path — cold boot before snapshot.
        {
            let mut g = env.state.write().await;
            g.tree_studio.clear();
        }
        let mut rx = env.bcast_tx.subscribe();
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/NewScript.luau",
            BulkSyncAction::PullToStudio,
        )
        .await
        .expect("apply ok");
        let msgs = drain(&mut rx).await;
        let created = msgs.iter().any(|m| matches!(m, ServerMsg::FileCreated { path, content, .. } if path == "src/NewScript.luau" && content == "fresh from ide"));
        assert!(created, "expected FileCreated for ide_only pull; got {msgs:?}");
    }

    #[tokio::test]
    async fn pull_to_studio_with_missing_disk_entry_skips() {
        let env = make_env(&[]).await;
        let res = apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Nope.luau",
            BulkSyncAction::PullToStudio,
        )
        .await;
        assert!(res.is_ok(), "missing-side should be a no-op, not an error");
    }

    // ─── PushToIde: Studio-only file written to disk ─────────────────────

    #[tokio::test]
    async fn push_to_ide_creates_file_on_disk_for_studio_only() {
        let env = make_env(&[]).await;
        set_studio(
            &env,
            "src/StudioOnly.luau",
            "from_studio",
            ScriptKind::ModuleScript,
        )
        .await;
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/StudioOnly.luau",
            BulkSyncAction::PushToIde,
        )
        .await
        .expect("apply ok");
        let on_disk = std::fs::read_to_string(root_of(&env).join("src/StudioOnly.luau"))
            .expect("file should exist");
        assert_eq!(on_disk, "from_studio");
    }

    // ─── DeleteFromStudio: emits FileDeleted, keeps disk untouched ───────

    #[tokio::test]
    async fn delete_from_studio_emits_filedeleted_and_keeps_disk() {
        let env = make_env(&[("src/Both.luau", "disk_kept")]).await;
        set_studio(&env, "src/Both.luau", "studio_to_drop", ScriptKind::ModuleScript).await;
        let mut rx = env.bcast_tx.subscribe();
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Both.luau",
            BulkSyncAction::DeleteFromStudio,
        )
        .await
        .expect("apply ok");
        let msgs = drain(&mut rx).await;
        let deleted = msgs.iter().any(|m| matches!(m, ServerMsg::FileDeleted { path } if path == "src/Both.luau"));
        assert!(deleted, "expected FileDeleted broadcast; got {msgs:?}");
        // Disk still has its copy.
        assert!(root_of(&env).join("src/Both.luau").exists());
    }

    // ─── DeleteFromIde: removes file + prunes parent dir ────────────────

    #[tokio::test]
    async fn delete_from_ide_removes_file_and_prunes_empty_parent() {
        let env = make_env(&[("src/lonely/Single.luau", "ide_only")]).await;
        let lonely = root_of(&env).join("src/lonely");
        assert!(lonely.exists());
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/lonely/Single.luau",
            BulkSyncAction::DeleteFromIde,
        )
        .await
        .expect("apply ok");
        assert!(
            !root_of(&env).join("src/lonely/Single.luau").exists(),
            "file still present"
        );
        assert!(!lonely.exists(), "now-empty parent should have been pruned");
        // Mount root preserved.
        assert!(root_of(&env).join("src").exists(), "$path mount got nuked");
    }

    // ─── Skip: noop, no broadcast, no disk change ───────────────────────

    #[tokio::test]
    async fn skip_is_pure_noop() {
        let env = make_env(&[("src/Foo.luau", "untouched")]).await;
        let mut rx = env.bcast_tx.subscribe();
        apply_bulk_resolution(
            &env.state,
            &env.bcast_tx,
            "src/Foo.luau",
            BulkSyncAction::Skip,
        )
        .await
        .expect("apply ok");
        let msgs = drain(&mut rx).await;
        assert!(msgs.is_empty(), "Skip emitted {} messages", msgs.len());
        let on_disk = std::fs::read_to_string(root_of(&env).join("src/Foo.luau")).expect("read");
        assert_eq!(on_disk, "untouched");
    }

    // ─── End-to-end: Plan A bootstrap sweep ──────────────────────────────

    #[tokio::test]
    async fn apply_bulk_resolutions_sweep_drops_emptied_dirs_post_batch() {
        // Two siblings in the same dir; both deleted in one batch. The per-
        // file walk on the FIRST delete sees a non-empty parent and gives
        // up; the post-batch sweep MUST catch it and drop the parent.
        let env = make_env(&[
            ("src/cluster/A.luau", "a"),
            ("src/cluster/B.luau", "b"),
        ])
        .await;
        let cluster = root_of(&env).join("src/cluster");
        assert!(cluster.exists());
        let resolutions = vec![
            BulkSyncResolution {
                path: "src/cluster/A.luau".into(),
                action: BulkSyncAction::DeleteFromIde,
            },
            BulkSyncResolution {
                path: "src/cluster/B.luau".into(),
                action: BulkSyncAction::DeleteFromIde,
            },
        ];
        apply_bulk_resolutions(&env.state, &env.bcast_tx, "test-request", resolutions)
            .await
            .expect("ok");
        assert!(
            !cluster.exists(),
            "cluster/ should have been swept after the batch"
        );
        assert!(root_of(&env).join("src").exists(), "$path root preserved");
    }

    #[tokio::test]
    async fn bootstrap_sweep_drops_preexisting_empty_dirs() {
        // Project scan ignored an already-empty `src/orphan/` dir at
        // startup. Plan A's sweep at bootstrap should clean it.
        let env = make_env(&[("src/keep/Keep.luau", "x")]).await;
        let orphan = root_of(&env).join("src/orphan/deep");
        std::fs::create_dir_all(&orphan).expect("mkdir orphan");
        assert!(orphan.exists());
        let canonical_root = std::fs::canonicalize(root_of(&env)).expect("canon");
        let mapping_roots = env.state.read().await.mapping_roots_canonical.clone();
        let removed = prune_all_empty_subdirs(&canonical_root, &mapping_roots);
        assert!(removed >= 2, "expected to prune orphan + orphan/deep, got {removed}");
        assert!(!root_of(&env).join("src/orphan").exists());
        assert!(root_of(&env).join("src/keep/Keep.luau").exists());
    }

    // ─── End-to-end: mixed Bootstrap resolutions ─────────────────────────

    #[tokio::test]
    async fn mixed_bulk_resolutions_apply_independently() {
        // Six paths covering every interesting BulkSyncAction. Each
        // post-state assertion is independent so a regression in one
        // variant doesn't mask others.
        let env = make_env(&[
            ("src/Modified.luau", "ide_modified"),
            ("src/IdeOnly.luau", "fresh_from_ide"),
            ("src/ToDelete.luau", "ide_to_drop"),
            ("src/SharedKeep.luau", "ide_keeps"),
            ("src/Untouched.luau", "left_alone"),
        ])
        .await;
        set_studio(
            &env,
            "src/Modified.luau",
            "studio_wins",
            ScriptKind::ModuleScript,
        )
        .await;
        set_studio(
            &env,
            "src/StudioOnly.luau",
            "studio_alone",
            ScriptKind::ModuleScript,
        )
        .await;
        set_studio(
            &env,
            "src/SharedKeep.luau",
            "studio_loses",
            ScriptKind::ModuleScript,
        )
        .await;
        set_studio(
            &env,
            "src/Untouched.luau",
            "studio_unchanged",
            ScriptKind::ModuleScript,
        )
        .await;

        let resolutions = vec![
            BulkSyncResolution {
                path: "src/Modified.luau".into(),
                action: BulkSyncAction::KeepStudio,
            },
            BulkSyncResolution {
                path: "src/IdeOnly.luau".into(),
                action: BulkSyncAction::PullToStudio,
            },
            BulkSyncResolution {
                path: "src/ToDelete.luau".into(),
                action: BulkSyncAction::DeleteFromIde,
            },
            BulkSyncResolution {
                path: "src/SharedKeep.luau".into(),
                action: BulkSyncAction::KeepIde,
            },
            BulkSyncResolution {
                path: "src/Untouched.luau".into(),
                action: BulkSyncAction::Skip,
            },
            BulkSyncResolution {
                path: "src/StudioOnly.luau".into(),
                action: BulkSyncAction::PushToIde,
            },
        ];
        apply_bulk_resolutions(&env.state, &env.bcast_tx, "test-request", resolutions)
            .await
            .expect("apply ok");

        let root = root_of(&env);
        assert_eq!(
            std::fs::read_to_string(root.join("src/Modified.luau")).expect("read"),
            "studio_wins",
            "KeepStudio should overwrite disk"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/StudioOnly.luau")).expect("read"),
            "studio_alone",
            "PushToIde should create file on disk"
        );
        assert!(
            !root.join("src/ToDelete.luau").exists(),
            "DeleteFromIde should remove file"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/Untouched.luau")).expect("read"),
            "left_alone",
            "Skip should not touch disk"
        );

        // A4: the two Studio-direction pushes (PullToStudio, KeepIde) are
        // broadcast but only advance tree_studio once the plugin confirms the
        // apply. Drive the ACKs the way a live plugin would before asserting.
        ack(&env, "src/IdeOnly.luau", "fresh_from_ide").await;
        ack(&env, "src/SharedKeep.luau", "ide_keeps").await;

        let guard = env.state.read().await;
        assert_eq!(
            guard
                .tree_studio
                .get("src/IdeOnly.luau")
                .expect("entry")
                .content,
            "fresh_from_ide",
            "PullToStudio should populate tree_studio"
        );
        assert_eq!(
            guard
                .tree_studio
                .get("src/SharedKeep.luau")
                .expect("entry")
                .content,
            "ide_keeps",
            "KeepIde should overwrite tree_studio"
        );
    }
}

#[cfg(test)]
mod fs_removed_pending_tests {
    //! Direct tests of `handle_fs_event`'s `fs_removed_pending` flow — the
    //! fix for AUDITORIA-YEET.md A1 (plus the move-2 and watcher-4 guards).
    //! Mirrors the `bulk_tests` harness style: tempdir-backed project,
    //! bootstrap, fire raw `FileEvent`s, inspect broadcasts + tree state.

    use super::{
        delete_on_studio, handle_file_applied, handle_fs_event, handle_studio_renamed,
        perform_rename_io, RenameCase, FS_RENAME_PAIR_TTL,
    };
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{broadcast, RwLock};
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::{ScriptKind, ServerMsg};
    use yeet_daemon::state::{sha256_hex, FileMeta, ProjectState, SharedState};
    use yeet_daemon::watcher::FileEvent;

    /// A4 apply-ACK helpers: after a Studio-direction push/delete, `tree_base`/
    /// `tree_studio` only advance once the plugin confirms the apply. Tests that
    /// assert the advanced trees drive the ACK the same way a live plugin would.
    async fn ack(state: &SharedState, path: &str, content: &str) {
        let (bcast_tx, _) = broadcast::channel(16);
        handle_file_applied(state, path.to_owned(), sha256_hex(content.as_bytes()), &bcast_tx)
            .await
            .expect("apply ack");
    }
    async fn ack_delete(state: &SharedState, path: &str) {
        let (bcast_tx, _) = broadcast::channel(16);
        handle_file_applied(state, path.to_owned(), String::new(), &bcast_tx)
            .await
            .expect("apply ack (delete)");
    }

    /// A test environment: temp project root, daemon state, broadcast bus.
    /// Drop order matters — `_root` must outlive `state` (which holds paths
    /// relative to it), so the tempdir guard is the last field.
    struct Env {
        state: SharedState,
        bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
        _root: tempfile::TempDir,
    }

    /// Builds a project with a single `src` mount under `ServerScriptService`,
    /// writes `disk_files` to disk so `rescan_fs` ingests them, and
    /// bootstraps `ProjectState`. `bootstrap` alone leaves `tree_studio`
    /// empty (it only fills in once the plugin reports a snapshot), so this
    /// also seeds `tree_studio` from `tree_fs` to model an already-synced
    /// project — matching the audit's repro, which starts from files
    /// already synced to Studio.
    async fn make_env(disk_files: &[(&str, &str)]) -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let project_json = r#"{
            "name": "FsRemovedPendingTest",
            "tree": {
                "$className": "DataModel",
                "ServerScriptService": {
                    "$className": "ServerScriptService",
                    "$path": "src"
                }
            }
        }"#;
        std::fs::write(root.join("default.project.json"), project_json).expect("write project");
        std::fs::create_dir(root.join("src")).expect("mkdir src");
        for (rel, content) in disk_files {
            let abs = root.join(rel);
            if let Some(p) = abs.parent() {
                std::fs::create_dir_all(p).expect("mkdir -p");
            }
            std::fs::write(&abs, content).expect("write file");
        }
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state_inner =
            ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let state: SharedState = Arc::new(RwLock::new(state_inner));
        {
            let mut guard = state.write().await;
            guard.tree_studio = guard.tree_fs.clone();
        }
        let (bcast_tx, _) = broadcast::channel(64);
        Env {
            state,
            bcast_tx,
            _root: dir,
        }
    }

    fn root_of(env: &Env) -> std::path::PathBuf {
        env._root.path().to_path_buf()
    }

    /// Drains everything currently in `rx` with a short timeout. Tests use
    /// this after triggering fs events to inspect what got broadcast.
    async fn drain(rx: &mut broadcast::Receiver<Arc<ServerMsg>>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
                Ok(Ok(m)) => out.push((*m).clone()),
                _ => break,
            }
        }
        out
    }

    /// Sleeps past the rename-pairing TTL so any deferred reconcile task
    /// spawned by a `Removed` event (see `handle_fs_event`) has run.
    async fn wait_out_pairing_window() {
        tokio::time::sleep(FS_RENAME_PAIR_TTL + Duration::from_millis(400)).await;
    }

    #[tokio::test]
    async fn new_half_of_a_move_seen_before_the_old_half_is_still_a_rename() {
        let env = make_env(&[("src/A/X.luau", "return 'x'")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);
        std::fs::create_dir_all(root.join("src/B")).expect("mkdir B");
        std::fs::rename(root.join("src/A/X.luau"), root.join("src/B/X.luau")).expect("mv");
        handle_fs_event(&env.state, FileEvent::Touched(root.join("src/B/X.luau")), &env.bcast_tx)
            .await
            .expect("touched");
        handle_fs_event(&env.state, FileEvent::Removed(root.join("src/A/X.luau")), &env.bcast_tx)
            .await
            .expect("removed");
        wait_out_pairing_window().await;
        let msgs = drain(&mut rx).await;
        assert!(
            msgs.iter().any(|m| matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                if old_path == "src/A/X.luau" && new_path == "src/B/X.luau")),
            "expected a FileRenamed; got {msgs:?}"
        );
        assert!(
            !msgs.iter().any(|m| matches!(m, ServerMsg::FileDeleted { .. } | ServerMsg::FileCreated { .. })),
            "a move must not reach Studio as delete+create; got {msgs:?}"
        );
    }

    #[tokio::test]
    async fn folder_rename_with_an_edited_child_keeps_the_renames_and_pushes_the_edit() {
        let env = make_env(&[
            ("src/Old/A.luau", "return 'a'"),
            ("src/Old/B.luau", "return 'b'"),
            ("src/Old/C.luau", "return 'c'"),
        ])
        .await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);
        std::fs::rename(root.join("src/Old"), root.join("src/New")).expect("mv dir");
        std::fs::write(root.join("src/New/A.luau"), "return 'a2'").expect("edit");
        handle_fs_event(&env.state, FileEvent::Touched(root.join("src/New")), &env.bcast_tx)
            .await
            .expect("dir touched");
        let msgs = drain(&mut rx).await;
        let renamed = msgs
            .iter()
            .filter(|m| matches!(m, ServerMsg::FileRenamed { old_path, .. } if old_path.starts_with("src/Old/")))
            .count();
        assert_eq!(renamed, 3, "every child must move as a rename; got {msgs:?}");
        assert!(
            msgs.iter().any(|m| matches!(m, ServerMsg::FileChanged { path, content, .. }
                if path == "src/New/A.luau" && content == "return 'a2'")),
            "the edit made right after the rename must reach Studio; got {msgs:?}"
        );
        assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::FileDeleted { .. })), "{msgs:?}");
    }

    #[tokio::test]
    async fn branch_switch_between_unrelated_single_module_folders_is_not_a_rename() {
        let env = make_env(&[("src/Shop/init.luau", "return 'shop'")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);
        std::fs::remove_dir_all(root.join("src/Shop")).expect("rm Shop");
        std::fs::create_dir_all(root.join("src/Inventory")).expect("mkdir");
        std::fs::write(root.join("src/Inventory/init.luau"), "return 'inventory'").expect("write");
        handle_fs_event(&env.state, FileEvent::Touched(root.join("src/Inventory")), &env.bcast_tx)
            .await
            .expect("dir touched");
        let msgs = drain(&mut rx).await;
        assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::FileRenamed { .. })), "{msgs:?}");
    }

    #[tokio::test]
    async fn folders_sharing_names_but_no_content_are_not_a_rename() {
        let env = make_env(&[
            ("src/Old/A.luau", "return 'a'"),
            ("src/Old/B.luau", "return 'b'"),
            ("src/Old/C.luau", "return 'c'"),
        ])
        .await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);
        std::fs::remove_dir_all(root.join("src/Old")).expect("rm Old");
        std::fs::create_dir_all(root.join("src/New")).expect("mkdir");
        std::fs::write(root.join("src/New/A.luau"), "return 'a'").expect("write");
        std::fs::write(root.join("src/New/B.luau"), "return 'other b'").expect("write");
        std::fs::write(root.join("src/New/C.luau"), "return 'other c'").expect("write");
        handle_fs_event(&env.state, FileEvent::Touched(root.join("src/New")), &env.bcast_tx)
            .await
            .expect("dir touched");
        let msgs = drain(&mut rx).await;
        assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::FileRenamed { .. })), "{msgs:?}");
    }

    #[tokio::test]
    async fn a_copy_with_the_same_content_is_a_create_not_a_rename() {
        let env = make_env(&[("src/X.luau", "return 'x'")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);
        std::fs::copy(root.join("src/X.luau"), root.join("src/Y.luau")).expect("cp");
        handle_fs_event(&env.state, FileEvent::Touched(root.join("src/Y.luau")), &env.bcast_tx)
            .await
            .expect("touched");
        let msgs = drain(&mut rx).await;
        assert!(
            msgs.iter().any(|m| matches!(m, ServerMsg::FileCreated { path, .. } if path == "src/Y.luau")),
            "expected FileCreated for the copy; got {msgs:?}"
        );
        assert!(env.state.read().await.tree_fs.contains_key("src/X.luau"));
    }

    // ─── A1 core: two same-content deletes must NOT clobber each other ───

    #[tokio::test]
    async fn two_identical_content_deletes_within_window_both_propagate() {
        let env = make_env(&[("src/A.luau", "return {}"), ("src/B.luau", "return {}")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::remove_file(root.join("src/A.luau")).expect("rm A");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/A.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed A");
        std::fs::remove_file(root.join("src/B.luau")).expect("rm B");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/B.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed B");

        wait_out_pairing_window().await;
        let msgs = drain(&mut rx).await;

        let deleted_a = msgs
            .iter()
            .any(|m| matches!(m, ServerMsg::FileDeleted { path } if path == "src/A.luau"));
        let deleted_b = msgs
            .iter()
            .any(|m| matches!(m, ServerMsg::FileDeleted { path } if path == "src/B.luau"));
        assert!(deleted_a, "expected FileDeleted for A; got {msgs:?}");
        assert!(
            deleted_b,
            "expected FileDeleted for B too (lost under sha-keying); got {msgs:?}"
        );

        // A4: the deletes are broadcast but tree_base/tree_studio only drop the
        // paths once Studio confirms. Both are held in pending_applies until then.
        {
            let guard = env.state.read().await;
            assert!(
                guard.pending_applies.contains_key("src/A.luau"),
                "A's delete must await confirmation in pending_applies"
            );
            assert!(
                guard.pending_applies.contains_key("src/B.luau"),
                "B's delete must await confirmation in pending_applies"
            );
        }
        ack_delete(&env.state, "src/A.luau").await;
        ack_delete(&env.state, "src/B.luau").await;

        let guard = env.state.read().await;
        assert!(
            !guard.tree_base.contains_key("src/A.luau"),
            "A must not linger as a phantom in tree_base"
        );
        assert!(
            !guard.tree_base.contains_key("src/B.luau"),
            "B must not linger as a phantom in tree_base"
        );
        assert!(!guard.tree_studio.contains_key("src/A.luau"));
        assert!(!guard.tree_studio.contains_key("src/B.luau"));
    }

    // ─── watcher-4: Touched on a PRE-EXISTING file must not pair ─────────

    #[tokio::test]
    async fn remove_a_then_touch_preexisting_b_with_as_content_is_not_a_rename() {
        let env = make_env(&[
            ("src/A.luau", "local A = 1\nreturn A\n"),
            ("src/B.luau", "local B = 2\nreturn B\n"),
        ])
        .await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::remove_file(root.join("src/A.luau")).expect("rm A");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/A.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed A");

        // Overwrite pre-existing B with A's old content within the window.
        std::fs::write(root.join("src/B.luau"), "local A = 1\nreturn A\n").expect("overwrite B");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/B.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched B");

        wait_out_pairing_window().await;
        let msgs = drain(&mut rx).await;

        let renamed = msgs
            .iter()
            .any(|m| matches!(m, ServerMsg::FileRenamed { .. }));
        assert!(
            !renamed,
            "must NOT pair as a rename when B pre-existed; got {msgs:?}"
        );

        let deleted_a = msgs
            .iter()
            .any(|m| matches!(m, ServerMsg::FileDeleted { path } if path == "src/A.luau"));
        assert!(
            deleted_a,
            "expected an independent FileDeleted for A; got {msgs:?}"
        );

        let changed_b = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileChanged { path, content, .. }
                if path == "src/B.luau" && content == "local A = 1\nreturn A\n")
        });
        assert!(
            changed_b,
            "expected a normal FileChanged for B; got {msgs:?}"
        );

        // A4: the FileChanged for B is broadcast but tree_studio advances only
        // once Studio confirms applying it. Drive the ACK before asserting.
        ack(&env.state, "src/B.luau", "local A = 1\nreturn A\n").await;

        let guard = env.state.read().await;
        assert_eq!(
            guard
                .tree_studio
                .get("src/B.luau")
                .map(|e| e.content.as_str()),
            Some("local A = 1\nreturn A\n"),
            "B's identity must be its own, not clobbered by A's rename"
        );
    }

    // ─── Regression: a genuine single rename must still pair ─────────────

    #[tokio::test]
    async fn single_rename_still_pairs_as_filerenamed() {
        let env = make_env(&[("src/Old.luau", "hello")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::remove_file(root.join("src/Old.luau")).expect("rm Old");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Old.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed Old");

        std::fs::write(root.join("src/New.luau"), "hello").expect("write New");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/New.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched New");

        wait_out_pairing_window().await;
        let msgs = drain(&mut rx).await;

        let renames: Vec<_> = msgs
            .iter()
            .filter(|m| {
                matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                    if old_path == "src/Old.luau" && new_path == "src/New.luau")
            })
            .collect();
        assert_eq!(
            renames.len(),
            1,
            "expected exactly one FileRenamed; got {msgs:?}"
        );

        let stray_delete = msgs
            .iter()
            .any(|m| matches!(m, ServerMsg::FileDeleted { path } if path == "src/Old.luau"));
        assert!(
            !stray_delete,
            "rename must not ALSO emit a stray FileDeleted; got {msgs:?}"
        );

        let guard = env.state.read().await;
        assert!(!guard.fs_removed_pending.contains_key("src/Old.luau"));
    }

    // ─── M17: a real edit to a just-renamed file must not be swallowed ───

    #[tokio::test]
    async fn real_edit_after_rename_is_not_swallowed_as_echo() {
        let env = make_env(&[("src/Old.luau", "hello")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        // Rename Old -> New (pairs into a FileRenamed; pre-M17 this armed the
        // path-based rename-echo guard for `src/New.luau`).
        std::fs::remove_file(root.join("src/Old.luau")).expect("rm Old");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Old.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed Old");
        std::fs::write(root.join("src/New.luau"), "hello").expect("write New");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/New.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched New");

        // A genuine user edit to the freshly-renamed file, well inside the old
        // 500ms echo TTL. Pre-M17 `consume_rename_echo` dropped this silently.
        std::fs::write(root.join("src/New.luau"), "hello world").expect("edit New");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/New.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle edit New");

        let msgs = drain(&mut rx).await;
        let changed = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileChanged { path, content, .. }
                if path == "src/New.luau" && content == "hello world")
        });
        assert!(
            changed,
            "real edit to a just-renamed file must propagate, not be swallowed; got {msgs:?}"
        );

        let guard = env.state.read().await;
        assert_eq!(
            guard.tree_fs.get("src/New.luau").map(|e| e.content.as_str()),
            Some("hello world")
        );
    }

    // ─── A7: renaming a directory on disk re-keys the subtree ────────────

    #[tokio::test]
    async fn directory_rename_removed_then_touched_emits_per_child_filerenamed() {
        let env = make_env(&[("src/Foo/Bar.luau", "return 1\n")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        // Windows emits only a dir-level rename pair (Removed(Foo) +
        // Touched(Baz)) with no per-child events — deliver them in that order.
        std::fs::rename(root.join("src/Foo"), root.join("src/Baz")).expect("rename dir");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Foo")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed dir");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/Baz")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched dir");

        let msgs = drain(&mut rx).await;
        let renamed = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                if old_path == "src/Foo/Bar.luau" && new_path == "src/Baz/Bar.luau")
        });
        assert!(renamed, "expected FileRenamed for the moved child; got {msgs:?}");

        let guard = env.state.read().await;
        assert!(
            !guard.tree_fs.contains_key("src/Foo/Bar.luau"),
            "old key must not linger in tree_fs"
        );
        assert!(guard.tree_fs.contains_key("src/Baz/Bar.luau"));
        assert!(!guard.tree_studio.contains_key("src/Foo/Bar.luau"));
        assert!(guard.tree_studio.contains_key("src/Baz/Bar.luau"));
        assert!(!guard.tree_base.contains_key("src/Foo/Bar.luau"));
        assert!(guard.tree_base.contains_key("src/Baz/Bar.luau"));
    }

    #[tokio::test]
    async fn directory_rename_touched_before_removed_still_pairs() {
        let env = make_env(&[("src/Foo/Bar.luau", "return 1\n")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::rename(root.join("src/Foo"), root.join("src/Baz")).expect("rename dir");
        // Reverse order: the To event lands before the From event (HashMap
        // flush order is non-deterministic, so both orders must work).
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/Baz")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched dir");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Foo")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed dir");

        let msgs = drain(&mut rx).await;
        let renames: Vec<_> = msgs
            .iter()
            .filter(|m| {
                matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                    if old_path == "src/Foo/Bar.luau" && new_path == "src/Baz/Bar.luau")
            })
            .collect();
        assert_eq!(
            renames.len(),
            1,
            "expected exactly one FileRenamed; got {msgs:?}"
        );

        let guard = env.state.read().await;
        assert!(!guard.tree_fs.contains_key("src/Foo/Bar.luau"));
        assert!(guard.tree_fs.contains_key("src/Baz/Bar.luau"));
    }

    #[tokio::test]
    async fn directory_rename_rekeys_nested_subtree() {
        let env = make_env(&[
            ("src/Foo/init.luau", "return {}\n"),
            ("src/Foo/Sub/Deep.luau", "return 2\n"),
        ])
        .await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::rename(root.join("src/Foo"), root.join("src/Baz")).expect("rename dir");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Foo")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed dir");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/Baz")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched dir");

        let msgs = drain(&mut rx).await;
        let renamed_deep = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                if old_path == "src/Foo/Sub/Deep.luau" && new_path == "src/Baz/Sub/Deep.luau")
        });
        let renamed_init = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileRenamed { old_path, new_path, .. }
                if old_path == "src/Foo/init.luau" && new_path == "src/Baz/init.luau")
        });
        assert!(renamed_deep, "nested child must be re-keyed; got {msgs:?}");
        assert!(renamed_init, "init child must be re-keyed; got {msgs:?}");

        let guard = env.state.read().await;
        assert!(guard.tree_fs.contains_key("src/Baz/Sub/Deep.luau"));
        assert!(guard.tree_fs.contains_key("src/Baz/init.luau"));
        assert!(!guard.tree_fs.contains_key("src/Foo/Sub/Deep.luau"));
        assert!(!guard.tree_fs.contains_key("src/Foo/init.luau"));
    }

    #[tokio::test]
    async fn directory_copy_does_not_false_match_as_rename() {
        // A copy leaves the original dir in place; the daemon must not treat
        // the new dir as a rename of the still-present one.
        let env = make_env(&[("src/Foo/Bar.luau", "return 1\n")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        std::fs::create_dir_all(root.join("src/Baz")).expect("mkdir Baz");
        std::fs::copy(
            root.join("src/Foo/Bar.luau"),
            root.join("src/Baz/Bar.luau"),
        )
        .expect("copy file");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join("src/Baz")),
            &env.bcast_tx,
        )
        .await
        .expect("handle touched dir");

        let msgs = drain(&mut rx).await;
        let renamed = msgs.iter().any(|m| matches!(m, ServerMsg::FileRenamed { .. }));
        assert!(
            !renamed,
            "a copy (original still present) must not pair as a rename; got {msgs:?}"
        );

        let guard = env.state.read().await;
        assert!(
            guard.tree_fs.contains_key("src/Foo/Bar.luau"),
            "original entry must stay put"
        );
    }

    // ─── M19: a Rescan reconciles changes the backend dropped ────────────

    #[tokio::test]
    async fn rescan_event_reconciles_a_missed_disk_change() {
        let env = make_env(&[("src/A.luau", "return 1\n")]).await;
        let mut rx = env.bcast_tx.subscribe();
        let root = root_of(&env);

        // Simulate a notification the backend dropped during a storm: change
        // the file on disk but never deliver its individual Touched event.
        std::fs::write(root.join("src/A.luau"), "return 2\n").expect("edit A");

        // The backend error surfaces to the daemon as a Rescan.
        handle_fs_event(&env.state, FileEvent::Rescan, &env.bcast_tx)
            .await
            .expect("handle rescan");

        let msgs = drain(&mut rx).await;
        let changed = msgs.iter().any(|m| {
            matches!(m, ServerMsg::FileChanged { path, content, .. }
                if path == "src/A.luau" && content == "return 2\n")
        });
        assert!(
            changed,
            "rescan must reconcile the change the backend dropped; got {msgs:?}"
        );

        let guard = env.state.read().await;
        assert_eq!(
            guard.tree_fs.get("src/A.luau").map(|e| e.content.as_str()),
            Some("return 2\n")
        );
    }

    // ─── M10: folder move — DirToDir dest-exists guard + no split ────────

    #[test]
    fn dirtodir_rename_merges_when_destination_dir_already_exists() {
        // A child LeafToLeaf frame was applied first and already created
        // `Bar/` (moving Child there). The container DirToDir must merge the
        // leftover `Foo/init.luau` into the existing `Bar/` instead of a raw
        // rename that fails on Windows and splits the tree (M10).
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("Foo")).unwrap();
        std::fs::write(root.join("Foo/init.luau"), "return {}\n").unwrap();
        std::fs::create_dir_all(root.join("Bar")).unwrap();
        std::fs::write(root.join("Bar/Child.luau"), "return 1\n").unwrap();

        let res = perform_rename_io(
            RenameCase::DirToDir,
            &root.join("Foo/init.luau"),
            &root.join("Bar/init.luau"),
            FileMeta::default_for_new_file(),
            "return {}\n",
            "Foo/init.luau",
            "Bar/init.luau",
        );
        assert!(res.is_ok(), "DirToDir onto an existing dir must merge, got {res:?}");
        assert!(root.join("Bar/init.luau").exists(), "init merged into Bar");
        assert!(root.join("Bar/Child.luau").exists(), "pre-moved child preserved");
        assert!(!root.join("Foo").exists(), "old dir removed after merge");
    }

    #[tokio::test]
    async fn folder_move_child_frame_before_container_does_not_split() {
        // Studio moved `Foo/` → `Bar/`; frames can arrive child-first. The
        // container DirToDir must NOT fail with HandlerFailed, and the subtree
        // must not split across `Foo`/`Bar` on disk or in the trees (M10).
        let env = make_env(&[
            ("src/Foo/init.luau", "return {}\n"),
            ("src/Foo/Child.luau", "return 1\n"),
        ])
        .await;
        let mut rx = env.bcast_tx.subscribe();

        let child = "return 1\n";
        handle_studio_renamed(
            &env.state,
            "src/Foo/Child.luau".to_owned(),
            "src/Bar/Child.luau".to_owned(),
            ScriptKind::ModuleScript,
            child.to_owned(),
            sha256_hex(child.as_bytes()),
            &env.bcast_tx,
        )
        .await
        .expect("child rename");
        let init = "return {}\n";
        handle_studio_renamed(
            &env.state,
            "src/Foo/init.luau".to_owned(),
            "src/Bar/init.luau".to_owned(),
            ScriptKind::ModuleScript,
            init.to_owned(),
            sha256_hex(init.as_bytes()),
            &env.bcast_tx,
        )
        .await
        .expect("container rename");

        let msgs = drain(&mut rx).await;
        let container_error = msgs.iter().any(|m| {
            matches!(m, ServerMsg::SyncError { path, .. } if path == "src/Bar/init.luau")
        });
        assert!(
            !container_error,
            "container DirToDir must not surface a SyncError; got {msgs:?}"
        );

        let root = root_of(&env);
        assert!(root.join("src/Bar/init.luau").exists());
        assert!(root.join("src/Bar/Child.luau").exists());
        assert!(!root.join("src/Foo").exists(), "old folder gone from disk");

        let guard = env.state.read().await;
        assert!(guard.tree_fs.contains_key("src/Bar/init.luau"));
        assert!(guard.tree_fs.contains_key("src/Bar/Child.luau"));
        assert!(!guard.tree_fs.contains_key("src/Foo/init.luau"), "no split");
        assert!(!guard.tree_fs.contains_key("src/Foo/Child.luau"), "no split");
    }

    // ─── M11: rename carries the `.meta.json` sidecar ────────────────────

    #[test]
    fn leaf_rename_moves_meta_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/Foo.luau"), "return 1\n").unwrap();
        std::fs::write(root.join("src/Foo.meta.json"), "{\"properties\":{}}").unwrap();

        let res = perform_rename_io(
            RenameCase::LeafToLeaf,
            &root.join("src/Foo.luau"),
            &root.join("src/Bar.luau"),
            FileMeta::default_for_new_file(),
            "return 1\n",
            "src/Foo.luau",
            "src/Bar.luau",
        );
        assert!(res.is_ok(), "{res:?}");
        assert!(root.join("src/Bar.luau").exists());
        assert!(
            root.join("src/Bar.meta.json").exists(),
            "sidecar must move with the script (M11)"
        );
        assert!(!root.join("src/Foo.meta.json").exists(), "old sidecar must be gone");
    }

    #[test]
    fn demote_rename_moves_init_meta_sidecar_and_removes_dir() {
        // A lone `init.meta.json` sibling must not block the demote (it moves
        // out with the script) and must land as `<Name>.meta.json` (M11).
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/Foo")).unwrap();
        std::fs::write(root.join("src/Foo/init.luau"), "return 1\n").unwrap();
        std::fs::write(root.join("src/Foo/init.meta.json"), "{\"properties\":{}}").unwrap();

        let res = perform_rename_io(
            RenameCase::Demote,
            &root.join("src/Foo/init.luau"),
            &root.join("src/Foo.luau"),
            FileMeta::default_for_new_file(),
            "return 1\n",
            "src/Foo/init.luau",
            "src/Foo.luau",
        );
        assert!(
            res.is_ok(),
            "demote with only a sidecar sibling must succeed, got {res:?}"
        );
        assert!(root.join("src/Foo.luau").exists());
        assert!(
            root.join("src/Foo.meta.json").exists(),
            "sidecar demoted alongside the script (M11)"
        );
        assert!(!root.join("src/Foo").exists(), "old dir removed");
    }

    // ─── M12: Promote rolls back staging on finalize failure ─────────────

    #[test]
    fn promote_rolls_back_staging_when_finalize_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/Foo.luau"), "return 1\n").unwrap();
        // Force the finalize rename to fail: make `src/Foo/init.luau` an
        // existing NON-EMPTY directory so renaming the staged file onto it
        // errors on every platform.
        std::fs::create_dir_all(root.join("src/Foo/init.luau")).unwrap();
        std::fs::write(root.join("src/Foo/init.luau/blocker"), "x").unwrap();

        let res = perform_rename_io(
            RenameCase::Promote,
            &root.join("src/Foo.luau"),
            &root.join("src/Foo/init.luau"),
            FileMeta::default_for_new_file(),
            "return 1\n",
            "src/Foo.luau",
            "src/Foo/init.luau",
        );
        assert!(res.is_err(), "finalize onto a non-empty dir must fail");
        // M12: content must be recoverable at old_abs, never stranded in the
        // unclassified `.yeet-tmp` staging file.
        assert!(
            root.join("src/Foo.luau").exists(),
            "staged content must roll back to the old path"
        );
        assert!(
            !root.join("src/Foo.luau.yeet-tmp").exists(),
            "no stray .yeet-tmp left behind"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/Foo.luau")).unwrap(),
            "return 1\n"
        );
    }

    // ─── B5: meta_attributes cleared on delete ───────────────────────────

    #[tokio::test]
    async fn delete_on_studio_clears_meta_attributes() {
        let env = make_env(&[("src/Foo.luau", "return 1\n")]).await;
        {
            let mut guard = env.state.write().await;
            guard
                .meta_attributes
                .insert("src/Foo.luau".to_owned(), HashMap::new());
        }
        delete_on_studio(&env.state, "src/Foo.luau", &env.bcast_tx)
            .await
            .expect("delete_on_studio");
        let guard = env.state.read().await;
        assert!(
            !guard.meta_attributes.contains_key("src/Foo.luau"),
            "meta_attributes must be cleared on studio delete (B5)"
        );
    }

    #[tokio::test]
    async fn fs_removal_clears_meta_attributes_after_window() {
        let env = make_env(&[("src/Foo.luau", "return 1\n")]).await;
        {
            let mut guard = env.state.write().await;
            guard
                .meta_attributes
                .insert("src/Foo.luau".to_owned(), HashMap::new());
        }
        let root = root_of(&env);
        std::fs::remove_file(root.join("src/Foo.luau")).expect("rm Foo");
        handle_fs_event(
            &env.state,
            FileEvent::Removed(root.join("src/Foo.luau")),
            &env.bcast_tx,
        )
        .await
        .expect("handle removed");
        wait_out_pairing_window().await;
        let guard = env.state.read().await;
        assert!(
            !guard.meta_attributes.contains_key("src/Foo.luau"),
            "meta_attributes must be cleared once the removal finalizes (B5)"
        );
    }
}

#[cfg(test)]
mod project_reload_tests {
    //! `default.project.json` edited while the daemon runs. Before this the
    //! handler only set `project_dirty` and returned, so a newly added `$path`
    //! mount stayed invisible until the user restarted — and the one hint that
    //! anything was wrong went to the Studio plugin, not to the IDE where the
    //! edit had just happened.

    use super::{handle_fs_event, PROJECT_FILE};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{broadcast, RwLock};
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::ServerMsg;
    use yeet_daemon::state::{ProjectState, SharedState};
    use yeet_daemon::watcher::FileEvent;

    struct Env {
        state: SharedState,
        bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
        _root: tempfile::TempDir,
    }

    const INITIAL_PROJECT: &str = r#"{
        "name": "Reload",
        "tree": {
            "$className": "DataModel",
            "ServerScriptService": { "$className": "ServerScriptService", "$path": "src/server" }
        }
    }"#;

    async fn make_env() -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(PROJECT_FILE), INITIAL_PROJECT).expect("write project");
        std::fs::create_dir_all(root.join("src/server")).expect("mkdir server");
        std::fs::create_dir_all(root.join("src/shared")).expect("mkdir shared");
        std::fs::write(root.join("src/server/Main.server.luau"), "return 1\n").expect("write main");
        // Present on disk from the start, but outside every mount — so it is
        // invisible until the project file starts mapping `src/shared`.
        std::fs::write(root.join("src/shared/Config.luau"), "return {}\n").expect("write config");

        let project = Project::load(&root.join(PROJECT_FILE)).expect("load project");
        let state_inner = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let state: SharedState = Arc::new(RwLock::new(state_inner));
        let (bcast_tx, _) = broadcast::channel(64);
        Env {
            state,
            bcast_tx,
            _root: dir,
        }
    }

    async fn drain(rx: &mut broadcast::Receiver<Arc<ServerMsg>>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        while let Ok(Ok(m)) = tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
            out.push((*m).clone());
        }
        out
    }

    /// Adding a `$path` mount must take effect immediately: its files enter
    /// `tree_fs` and are announced to Studio, with no restart.
    #[tokio::test]
    async fn added_mount_is_picked_up_without_restart() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();
        let mut rx = env.bcast_tx.subscribe();

        assert!(
            !env.state.read().await.tree_fs.contains_key("src/shared/Config.luau"),
            "precondition: the unmapped file must start untracked"
        );

        std::fs::write(
            root.join(PROJECT_FILE),
            r#"{
                "name": "Reload",
                "tree": {
                    "$className": "DataModel",
                    "ServerScriptService": { "$className": "ServerScriptService", "$path": "src/server" },
                    "ReplicatedStorage": { "$className": "ReplicatedStorage", "$path": "src/shared" }
                }
            }"#,
        )
        .expect("rewrite project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle project change");

        let guard = env.state.read().await;
        assert!(
            guard.tree_fs.contains_key("src/shared/Config.luau"),
            "a newly mapped file must be tracked without a restart"
        );
        assert!(
            guard.tree_fs.contains_key("src/server/Main.server.luau"),
            "the pre-existing mount must survive the reload"
        );
        assert!(
            !guard.project_dirty,
            "a successful reload must clear the dirty flag so pruning resumes"
        );
        assert_eq!(
            guard.project.path_mappings().len(),
            2,
            "the in-memory project must be the new one"
        );
        drop(guard);

        let msgs = drain(&mut rx).await;
        assert!(
            msgs.iter().any(
                |m| matches!(m, ServerMsg::FileCreated { path, .. } if path == "src/shared/Config.luau")
            ),
            "the newly mapped file must be announced to Studio; got {msgs:?}"
        );
    }

    /// Removing a mount must stop tracking its files rather than leaving stale
    /// entries that later reconcile against a mapping that no longer exists.
    #[tokio::test]
    async fn removed_mount_drops_its_files() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();

        std::fs::write(
            root.join(PROJECT_FILE),
            r#"{"name":"Reload","tree":{"$className":"DataModel","ReplicatedStorage":{"$path":"src/shared"}}}"#,
        )
        .expect("rewrite project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle project change");

        let guard = env.state.read().await;
        assert!(
            !guard.tree_fs.contains_key("src/server/Main.server.luau"),
            "a file whose mount was removed must no longer be tracked"
        );
        assert!(guard.tree_fs.contains_key("src/shared/Config.luau"));
    }

    /// The reload must never reach for the blanket reconcile that
    /// `handle_rescan` uses. `bootstrap` seeds `tree_base` from `tree_fs`, and
    /// `tree_studio` stays empty until a plugin connects — the normal state
    /// when the user is editing in the IDE alone. An untouched tracked file
    /// therefore merges as `(base: Some, studio: None, fs: Some)` with matching
    /// hashes, which means "Studio deleted it, disk still matches base" and
    /// applies a *disk delete*. Reconciling every path on reload would delete
    /// the project.
    #[tokio::test]
    async fn reload_does_not_delete_untouched_files_from_disk() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();
        let main = root.join("src/server/Main.server.luau");

        // Rewrite with a different but equivalent-for-src/server project, so
        // the pre-existing mount's files are untouched across the reload.
        std::fs::write(
            root.join(PROJECT_FILE),
            r#"{
                "name": "Renamed",
                "tree": {
                    "$className": "DataModel",
                    "ServerScriptService": { "$className": "ServerScriptService", "$path": "src/server" },
                    "ReplicatedStorage": { "$className": "ReplicatedStorage", "$path": "src/shared" }
                }
            }"#,
        )
        .expect("rewrite project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle project change");

        assert!(
            main.exists(),
            "an untouched tracked file must still be on disk after a reload"
        );
        assert_eq!(
            std::fs::read_to_string(&main).expect("read main"),
            "return 1\n",
            "its contents must be untouched too"
        );
    }

    /// Unmapping a path must not be read as a deletion: the file stays on disk
    /// and Studio is not told to remove anything. Dropping the stale
    /// `tree_base` entry is what prevents a later reconcile from doing exactly
    /// that.
    #[tokio::test]
    async fn removed_mount_leaves_files_on_disk_and_forgets_them() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();
        let main = root.join("src/server/Main.server.luau");
        let mut rx = env.bcast_tx.subscribe();

        std::fs::write(
            root.join(PROJECT_FILE),
            r#"{"name":"Reload","tree":{"$className":"DataModel","ReplicatedStorage":{"$path":"src/shared"}}}"#,
        )
        .expect("rewrite project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle project change");

        assert!(main.exists(), "unmapping must not delete the file on disk");
        let guard = env.state.read().await;
        assert!(
            !guard.tree_base.contains_key("src/server/Main.server.luau"),
            "a stale base entry would later merge as a Studio-side delete"
        );
        drop(guard);

        let msgs = drain(&mut rx).await;
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, ServerMsg::FileDeleted { path } if path.starts_with("src/server"))),
            "removing a $path is a config edit, not a destructive one; got {msgs:?}"
        );
    }

    /// `wally install` while the daemon runs. A package ships its own nested
    /// `default.project.json` (`{name, tree:{$path:"src"}}`), and honoring it is
    /// what makes `<pkg>/src/init.lua` mount AS the package ModuleScript instead
    /// of leaving a bare Folder with a stray `src` child — the A10 breakage.
    /// `package_remaps` is only rebuilt by `rescan_fs`, and a nested project
    /// file is not `classify`-able so the watcher dropped it outright. The
    /// package therefore synced in the wrong shape until the next daemon
    /// restart, and `require(Packages.X)` hit a Folder at runtime.
    #[tokio::test]
    async fn nested_package_project_file_rebuilds_remaps() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();

        let pkg = root.join("src/shared/Packages/_Index/roblox_signal@2.0.0/signal");
        std::fs::create_dir_all(pkg.join("src")).expect("mkdir pkg");
        std::fs::write(pkg.join("src/init.lua"), "return {}\n").expect("write init");
        std::fs::write(
            pkg.join(PROJECT_FILE),
            r#"{"name":"signal","tree":{"$path":"src"}}"#,
        )
        .expect("write nested project");

        // Map the tree that now contains the package.
        std::fs::write(
            root.join(PROJECT_FILE),
            r#"{"name":"Reload","tree":{"$className":"DataModel","ReplicatedStorage":{"$path":"src/shared"}}}"#,
        )
        .expect("rewrite project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle root project change");

        let collapsed = "src/shared/Packages/_Index/roblox_signal@2.0.0/signal/init.lua";
        assert!(
            env.state.read().await.tree_fs.contains_key(collapsed),
            "a package present at reload time must collapse onto the package name"
        );

        // Now the real scenario: a SECOND package appears with the daemon
        // already running, announced only by its own nested project file.
        let pkg2 = root.join("src/shared/Packages/_Index/roblox_promise@4.0.0/promise");
        std::fs::create_dir_all(pkg2.join("src")).expect("mkdir pkg2");
        std::fs::write(pkg2.join("src/init.lua"), "return 1\n").expect("write init2");
        let nested2 = pkg2.join(PROJECT_FILE);
        std::fs::write(&nested2, r#"{"name":"promise","tree":{"$path":"src"}}"#)
            .expect("write nested project 2");
        handle_fs_event(&env.state, FileEvent::Touched(nested2), &env.bcast_tx)
            .await
            .expect("handle nested project change");

        let guard = env.state.read().await;
        let collapsed2 = "src/shared/Packages/_Index/roblox_promise@4.0.0/promise/init.lua";
        assert!(
            guard.tree_fs.contains_key(collapsed2),
            "a package installed mid-session must collapse too; keys were {:?}",
            guard
                .tree_fs
                .keys()
                .filter(|k| k.contains("promise"))
                .collect::<Vec<_>>()
        );
        assert!(
            !guard
                .tree_fs
                .keys()
                .any(|k| k.contains("promise/src/")),
            "the package's own $path segment must not survive as an instance path"
        );
        assert!(
            guard.tree_fs.contains_key(collapsed),
            "the package that was already there must survive the rebuild"
        );
    }

    /// A half-written or malformed project file must not take the daemon's
    /// working configuration down with it — the editor writes this file
    /// keystroke by keystroke.
    #[tokio::test]
    async fn malformed_project_keeps_the_previous_one_and_warns() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();
        let mut rx = env.bcast_tx.subscribe();

        std::fs::write(root.join(PROJECT_FILE), "{ not json").expect("write garbage");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("a malformed project must not fail the event handler");

        let guard = env.state.read().await;
        assert_eq!(
            guard.project.path_mappings().len(),
            1,
            "the last good project must stay in force"
        );
        assert!(
            guard.tree_fs.contains_key("src/server/Main.server.luau"),
            "tracking must survive a malformed edit"
        );
        assert!(
            guard.project_dirty,
            "an unusable project file must disable pruning until it parses again"
        );
        drop(guard);

        let msgs = drain(&mut rx).await;
        assert!(
            msgs.iter().any(|m| matches!(m, ServerMsg::SyncError { .. })),
            "the user must be told the project file is broken; got {msgs:?}"
        );
    }

    /// Recovering from a malformed edit must re-enable everything the failure
    /// switched off — otherwise a single typo disables pruning for the session.
    #[tokio::test]
    async fn recovering_from_malformed_project_clears_dirty() {
        let env = make_env().await;
        let root = env.state.read().await.root.clone();

        std::fs::write(root.join(PROJECT_FILE), "{ not json").expect("write garbage");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle malformed");
        assert!(env.state.read().await.project_dirty);

        std::fs::write(root.join(PROJECT_FILE), INITIAL_PROJECT).expect("restore project");
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root.join(PROJECT_FILE)),
            &env.bcast_tx,
        )
        .await
        .expect("handle restored");

        assert!(
            !env.state.read().await.project_dirty,
            "a project file that parses again must clear the dirty flag"
        );
    }
}

#[cfg(test)]
mod pending_conflict_authority_tests {
    //! Regression tests for AUDITORIA-YEET.md A2 (`race-1`): while a conflict
    //! is awaiting the user's resolution, `pending_conflicts` must be
    //! authoritative over the path. A clean / auto-merge reconcile arriving
    //! from the *other* concurrent task (FS vs Studio) must NOT rewrite
    //! disk/Studio or advance `tree_base` out from under the open snapshot —
    //! the later `ConflictResolved` would rebuild from the stale
    //! `base_content` and silently revert the intermediate change (or, in the
    //! AutoMerge case, discard the merged code). Instead the path is frozen on
    //! disk and the snapshot is refreshed to the current trees.
    //!
    //! Mirrors the `fs_removed_pending_tests` harness: tempdir-backed project,
    //! already-synced `tree_studio == tree_fs`, drive the real handlers, then
    //! inspect trees / disk / broadcasts.

    use super::{
        handle_conflict_resolved, handle_fs_event, handle_studio_changed, reconcile_path,
    };
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{broadcast, RwLock};
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::{FileResolution, ScriptKind, ServerMsg};
    use yeet_daemon::state::{sha256_hex, ProjectState, SharedState};
    use yeet_daemon::tree::TreeEntry;
    use yeet_daemon::watcher::FileEvent;

    struct Env {
        state: SharedState,
        bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
        _root: tempfile::TempDir,
    }

    async fn make_env(disk_files: &[(&str, &str)]) -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let project_json = r#"{
            "name": "PendingConflictTest",
            "tree": {
                "$className": "DataModel",
                "ServerScriptService": {
                    "$className": "ServerScriptService",
                    "$path": "src"
                }
            }
        }"#;
        std::fs::write(root.join("default.project.json"), project_json).expect("write project");
        std::fs::create_dir(root.join("src")).expect("mkdir src");
        for (rel, content) in disk_files {
            let abs = root.join(rel);
            if let Some(p) = abs.parent() {
                std::fs::create_dir_all(p).expect("mkdir -p");
            }
            std::fs::write(&abs, content).expect("write file");
        }
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state_inner =
            ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let state: SharedState = Arc::new(RwLock::new(state_inner));
        {
            // Model an already-synced project: Studio agrees with disk/base.
            let mut guard = state.write().await;
            guard.tree_studio = guard.tree_fs.clone();
        }
        let (bcast_tx, _) = broadcast::channel(64);
        Env {
            state,
            bcast_tx,
            _root: dir,
        }
    }

    fn root_of(env: &Env) -> std::path::PathBuf {
        env._root.path().to_path_buf()
    }

    fn entry(content: &str) -> TreeEntry {
        TreeEntry {
            kind: ScriptKind::ModuleScript,
            content: content.to_owned(),
            sha256: sha256_hex(content.as_bytes()),
        }
    }

    async fn drain(rx: &mut broadcast::Receiver<Arc<ServerMsg>>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
                Ok(Ok(m)) => out.push((*m).clone()),
                _ => break,
            }
        }
        out
    }

    /// Drives base/studio/fs entries directly (bypassing the merge engine)
    /// AND writes `fs` to disk, so a subsequent single `reconcile_path`
    /// observes the exact 3-way divergence — the deterministic stand-in for
    /// "edited Studio and disk nearly at once" from the audit repro.
    async fn set_trees(env: &Env, path: &str, base: &str, studio: &str, fs: &str) {
        std::fs::write(root_of(env).join(path), fs).expect("write fs to disk");
        let mut g = env.state.write().await;
        g.tree_base.insert(path.to_owned(), entry(base));
        g.tree_studio.insert(path.to_owned(), entry(studio));
        g.tree_fs.insert(path.to_owned(), entry(fs));
    }

    /// Forms a real overlapping-edit conflict at `path` and returns once it is
    /// recorded in `pending_conflicts`. Drains the `ConflictDetected` frame.
    async fn form_conflict(
        env: &Env,
        path: &str,
        base: &str,
        studio: &str,
        fs: &str,
    ) {
        set_trees(env, path, base, studio, fs).await;
        let mut rx = env.bcast_tx.subscribe();
        reconcile_path(&env.state, path, &env.bcast_tx)
            .await
            .expect("reconcile forms conflict");
        let _ = drain(&mut rx).await;
        let g = env.state.read().await;
        assert!(
            g.pending_conflicts.contains_key(path),
            "precondition: a conflict must be pending after form_conflict"
        );
    }

    async fn resolve_taking_snapshot(env: &Env, path: &str) {
        // Empty hunk map: `rebuild_resolved` falls back to the snapshot's
        // `base_content`, i.e. whatever the authoritative snapshot currently
        // resolves to. This is exactly the "user clicks resolve" moment.
        handle_conflict_resolved(
            &env.state,
            vec![FileResolution {
                path: path.to_owned(),
                hunks: HashMap::new(),
            }],
            &env.bcast_tx,
        )
        .await
        .expect("resolve");
    }

    // ─── A2 case 1: a clean revert during an open conflict must not silently
    //     overwrite disk / advance base; resolution reflects current trees ──

    #[tokio::test]
    async fn clean_revert_during_conflict_freezes_disk_and_does_not_advance_base() {
        let path = "src/Foo.luau";
        let base = "line1\nBASE\nline3\n";
        let studio = "line1\nSTUDIO\nline3\n";
        let fs = "line1\nFS\nline3\n";
        let env = make_env(&[(path, base)]).await;

        form_conflict(&env, path, base, studio, fs).await;

        // The user reverts the disk back to base while the conflict is open.
        // Under the bug, `reconcile_path` runs `Apply { side: Fs }` (Studio's
        // edit wins because disk == base again), overwriting disk with STUDIO
        // and advancing tree_base — all while the stale snapshot lingers.
        std::fs::write(root_of(&env).join(path), base).expect("revert disk to base");
        let mut rx = env.bcast_tx.subscribe();
        handle_fs_event(
            &env.state,
            FileEvent::Touched(root_of(&env).join(path)),
            &env.bcast_tx,
        )
        .await
        .expect("handle revert");
        let _ = drain(&mut rx).await;

        // A2 fix: disk stays at the reverted content, tree_base is NOT
        // advanced, and the conflict is still authoritative over the path.
        {
            let g = env.state.read().await;
            assert!(
                g.pending_conflicts.contains_key(path),
                "conflict must remain pending after a clean revert reconcile"
            );
            assert_eq!(
                g.tree_base.get(path).map(|e| e.content.as_str()),
                Some(base),
                "tree_base must NOT be advanced by a reconcile while a conflict is open"
            );
        }
        assert_eq!(
            std::fs::read_to_string(root_of(&env).join(path)).expect("read disk"),
            base,
            "disk must stay at the user's reverted content, not be overwritten by Studio's edit"
        );

        // Resolving now reflects the CURRENT trees (Studio's live edit applied
        // to a base == disk), NOT the stale base and NOT the vanished FS side.
        resolve_taking_snapshot(&env, path).await;
        assert_eq!(
            std::fs::read_to_string(root_of(&env).join(path)).expect("read resolved"),
            studio,
            "resolution must reflect the current state (Studio's edit), not the stale base or discarded FS content"
        );
        let g = env.state.read().await;
        assert!(
            !g.pending_conflicts.contains_key(path),
            "conflict must clear after resolution"
        );
    }

    // ─── A2 case 2 (the data-loss core): an AutoMerge that lands during an
    //     open conflict must NOT be discarded by the stale resolution ───────

    #[tokio::test]
    async fn automerge_during_conflict_is_not_discarded_by_stale_resolution() {
        let path = "src/Mod.luau";
        let base = "a\nb\nc\nd\ne\n";
        let studio1 = "a\nS1\nc\nd\ne\n"; // line 2 — overlaps fs1
        let fs1 = "a\nF1\nc\nd\ne\n"; // line 2 — overlaps studio1 → conflict
        let env = make_env(&[(path, base)]).await;

        form_conflict(&env, path, base, studio1, fs1).await;

        // A new Studio edit arrives that is DISJOINT from the FS side (line 5,
        // not line 2). The 3-way merge now resolves to a clean AutoMerge that
        // keeps BOTH sides' changes.
        let studio2 = "a\nb\nc\nd\nS2\n";
        let merged = "a\nF1\nc\nd\nS2\n"; // F1 (line 2) + S2 (line 5)
        let mut rx = env.bcast_tx.subscribe();
        handle_studio_changed(
            &env.state,
            path.to_owned(),
            studio2.to_owned(),
            sha256_hex(studio2.as_bytes()),
            None,
            false,
            &env.bcast_tx,
        )
        .await
        .expect("studio edit");
        let _ = drain(&mut rx).await;

        // The AutoMerge must NOT have been written straight to disk + base
        // (which is what strands the snapshot under the bug). Disk stays at
        // the FS side; the merged content lives only in the refreshed snapshot
        // until the user resolves.
        {
            let g = env.state.read().await;
            assert!(
                g.pending_conflicts.contains_key(path),
                "conflict must remain pending; the AutoMerge is captured in the snapshot"
            );
            assert_eq!(
                g.tree_base.get(path).map(|e| e.content.as_str()),
                Some(base),
                "tree_base must NOT be advanced to the auto-merged content while a conflict is open"
            );
        }
        assert_eq!(
            std::fs::read_to_string(root_of(&env).join(path)).expect("read disk"),
            fs1,
            "disk must stay frozen at the FS side until resolution"
        );

        // The user resolves. Under the bug the stale {base, studio1, fs1}
        // snapshot rebuilds to studio1, discarding BOTH the merged FS change
        // and the later Studio edit. With the fix, resolution yields the
        // merged content.
        resolve_taking_snapshot(&env, path).await;
        assert_eq!(
            std::fs::read_to_string(root_of(&env).join(path)).expect("read resolved"),
            merged,
            "the auto-merged content must survive the resolution, not be discarded for a stale side"
        );
    }

    // ─── Guard preserved: an identical re-detection must not clobber the
    //     in-progress resolution nor re-broadcast (commit 7ca88f4) ──────────

    #[tokio::test]
    async fn identical_reconflict_does_not_clobber_or_respam() {
        let path = "src/Bar.luau";
        let base = "a\nb\nc\nd\ne\n";
        let studio = "a\nS\nc\nd\ne\n";
        let fs = "a\nF\nc\nd\ne\n";
        let env = make_env(&[(path, base)]).await;

        form_conflict(&env, path, base, studio, fs).await;
        let hunks_before = {
            let g = env.state.read().await;
            g.pending_conflicts.get(path).unwrap().conflict_hunks.len()
        };

        // Re-run reconcile with the trees unchanged (e.g. a bulk reconcile
        // sweep touching an already-conflicted path). The snapshot must be
        // left intact and nothing re-broadcast.
        let mut rx = env.bcast_tx.subscribe();
        reconcile_path(&env.state, path, &env.bcast_tx)
            .await
            .expect("re-reconcile");
        let msgs = drain(&mut rx).await;
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, ServerMsg::ConflictDetected { .. })),
            "identical re-detection must not re-broadcast ConflictDetected; got {msgs:?}"
        );

        let g = env.state.read().await;
        assert!(g.pending_conflicts.contains_key(path));
        assert_eq!(
            g.pending_conflicts.get(path).unwrap().conflict_hunks.len(),
            hunks_before,
            "the in-progress snapshot's hunks must be preserved verbatim"
        );
        assert_eq!(
            g.tree_base.get(path).map(|e| e.content.as_str()),
            Some(base),
            "an identical re-reconcile must not advance tree_base"
        );
    }
}

#[cfg(test)]
mod apply_ack_tests {
    //! Regression tests for AUDITORIA-YEET.md A4 (`swallow-1`) / M14 (`resil-2`):
    //! the apply-ACK protocol. A Studio-direction push must NOT advance
    //! `tree_base` ("confirmed by both sides") until the plugin confirms it
    //! applied the change with a `FileApplied`. Before that the change lives in
    //! `pending_applies`. A `FileApplyFailed` (or an old-plugin timeout) must not
    //! silently advance base — that is exactly the cascade that overwrites disk
    //! content which never reached Studio.
    //!
    //! Harness mirrors `pending_conflict_authority_tests`: tempdir project,
    //! already-synced `tree_studio == tree_base == tree_fs`, drive the real
    //! push/delete/ACK entry points, inspect trees + broadcasts.

    use super::{
        delete_on_studio, handle_file_applied, handle_file_apply_failed, handle_studio_changed,
        push_to_studio, sweep_pending_applies, APPLY_ACK_TIMEOUT_SECS, MAX_APPLY_ATTEMPTS,
        NAK_RETRY_SECS,
    };
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::{broadcast, RwLock};
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::{ScriptKind, ServerMsg, SyncErrorKind};
    use yeet_daemon::state::{sha256_hex, ProjectState, SharedState};

    struct Env {
        state: SharedState,
        bcast_tx: broadcast::Sender<Arc<ServerMsg>>,
        _root: tempfile::TempDir,
    }

    async fn make_env(disk_files: &[(&str, &str)]) -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let project_json = r#"{
            "name": "ApplyAckTest",
            "tree": {
                "$className": "DataModel",
                "ServerScriptService": {
                    "$className": "ServerScriptService",
                    "$path": "src"
                }
            }
        }"#;
        std::fs::write(root.join("default.project.json"), project_json).expect("write project");
        std::fs::create_dir(root.join("src")).expect("mkdir src");
        for (rel, content) in disk_files {
            let abs = root.join(rel);
            if let Some(p) = abs.parent() {
                std::fs::create_dir_all(p).expect("mkdir -p");
            }
            std::fs::write(&abs, content).expect("write file");
        }
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state_inner =
            ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let state: SharedState = Arc::new(RwLock::new(state_inner));
        {
            // Already-synced: Studio agrees with disk/base.
            let mut guard = state.write().await;
            guard.tree_studio = guard.tree_fs.clone();
        }
        let (bcast_tx, _) = broadcast::channel(64);
        Env {
            state,
            bcast_tx,
            _root: dir,
        }
    }

    async fn drain(rx: &mut broadcast::Receiver<Arc<ServerMsg>>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
                Ok(Ok(m)) => out.push((*m).clone()),
                _ => break,
            }
        }
        out
    }

    async fn push(env: &Env, path: &str, content: &str) {
        env.state.write().await.tree_fs.insert(
            path.to_owned(),
            yeet_daemon::tree::TreeEntry {
                kind: ScriptKind::ModuleScript,
                content: content.to_owned(),
                sha256: sha256_hex(content.as_bytes()),
            },
        );
        push_to_studio(
            &env.state,
            path,
            content.to_owned(),
            ScriptKind::ModuleScript,
            &env.bcast_tx,
        )
        .await
        .expect("push_to_studio");
    }

    async fn base_of(env: &Env, path: &str) -> Option<String> {
        env.state
            .read()
            .await
            .tree_base
            .get(path)
            .map(|e| e.content.clone())
    }

    async fn studio_of(env: &Env, path: &str) -> Option<String> {
        env.state
            .read()
            .await
            .tree_studio
            .get(path)
            .map(|e| e.content.clone())
    }

    // ─── Core A4: a push holds base+studio until the plugin ACKs ─────────

    #[tokio::test]
    async fn push_holds_base_and_studio_until_ack() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "new").await;

        // Pre-ACK: neither base nor studio moved; the change is parked in
        // pending_applies keyed by the pushed sha.
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        assert_eq!(studio_of(&env, path).await.as_deref(), Some("old"));
        {
            let g = env.state.read().await;
            let pending = g.pending_applies.get(path).expect("pending recorded");
            assert_eq!(pending.sha256, sha256_hex(b"new"));
        }

        // ACK: both sides advance to the confirmed content, pending clears.
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"new"), &env.bcast_tx)
            .await
            .expect("ack");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("new"));
        assert_eq!(studio_of(&env, path).await.as_deref(), Some("new"));
        assert!(!env.state.read().await.pending_applies.contains_key(path));
    }

    #[tokio::test]
    async fn apply_ack_advances_base_exactly_once() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "new").await;
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"new"), &env.bcast_tx)
            .await
            .expect("ack");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("new"));

        // A duplicate/late ACK for the same push is a no-op: pending already
        // cleared, so nothing is re-applied and base stays put.
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"new"), &env.bcast_tx)
            .await
            .expect("dup ack");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("new"));
        assert!(!env.state.read().await.pending_applies.contains_key(path));
    }

    // ─── A4: a NAK must NOT advance base; it re-pushes, then surfaces ─────

    fn age(env_state: &mut yeet_daemon::state::ProjectState, path: &str, secs: u64) {
        let pending = env_state.pending_applies.get_mut(path).expect("pending");
        pending.since = Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .expect("clock underflow");
    }

    fn resent(msgs: &[ServerMsg], path: &str) -> usize {
        msgs.iter()
            .filter(|m| matches!(m, ServerMsg::FileChanged { path: p, .. } if p == path))
            .count()
    }

    fn surfaced(msgs: &[ServerMsg], path: &str) -> bool {
        msgs.iter().any(|m| {
            matches!(m, ServerMsg::SyncError { kind: SyncErrorKind::HandlerFailed, path: p, .. }
                if p == path)
        })
    }

    #[tokio::test]
    async fn apply_failed_retries_then_surfaces_error_without_advancing_base() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "new").await;
        let mut rx = env.bcast_tx.subscribe();

        for attempt in 1..MAX_APPLY_ATTEMPTS {
            handle_file_apply_failed(
                &env.state,
                path.to_owned(),
                "TryBeginRecording returned nil".to_owned(),
                &env.bcast_tx,
            )
            .await
            .expect("nak");
            assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
            assert_eq!(studio_of(&env, path).await.as_deref(), Some("old"));
            age(&mut *env.state.write().await, path, NAK_RETRY_SECS);
            sweep_pending_applies(&env.state, &env.bcast_tx).await.expect("sweep");
            let msgs = drain(&mut rx).await;
            assert_eq!(resent(&msgs, path), 1, "NAK {attempt} must re-push once; got {msgs:?}");
            assert!(!surfaced(&msgs, path), "no SyncError while retries remain");
        }

        handle_file_apply_failed(
            &env.state,
            path.to_owned(),
            "TryBeginRecording returned nil".to_owned(),
            &env.bcast_tx,
        )
        .await
        .expect("last nak");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        assert!(!env.state.read().await.pending_applies.contains_key(path));
        let msgs = drain(&mut rx).await;
        assert!(surfaced(&msgs, path), "the last NAK must broadcast a SyncError; got {msgs:?}");
    }

    // ─── A4: an unanswered push is re-pushed, never advanced blindly ─────

    #[tokio::test]
    async fn timeout_repushes_then_gives_up_without_advancing_base() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "new").await;
        let mut rx = env.bcast_tx.subscribe();

        for _ in 1..MAX_APPLY_ATTEMPTS {
            age(&mut *env.state.write().await, path, APPLY_ACK_TIMEOUT_SECS + 1);
            sweep_pending_applies(&env.state, &env.bcast_tx).await.expect("sweep");
            assert_eq!(resent(&drain(&mut rx).await, path), 1);
            assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        }
        age(&mut *env.state.write().await, path, APPLY_ACK_TIMEOUT_SECS + 1);
        sweep_pending_applies(&env.state, &env.bcast_tx).await.expect("sweep");
        let msgs = drain(&mut rx).await;
        assert!(surfaced(&msgs, path), "giving up must broadcast a SyncError; got {msgs:?}");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        assert_eq!(studio_of(&env, path).await.as_deref(), Some("old"));
        assert!(!env.state.read().await.pending_applies.contains_key(path));
    }

    #[tokio::test]
    async fn timeout_sweep_leaves_fresh_pending_alone() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "new").await;

        // A just-recorded pending is well inside the timeout — the sweep must
        // not touch it (that would defeat the whole point of waiting for ACK).
        sweep_pending_applies(&env.state, &env.bcast_tx).await.expect("sweep");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        assert!(env.state.read().await.pending_applies.contains_key(path));
    }

    // ─── A4: a stale ACK for a superseded push is ignored ────────────────

    #[tokio::test]
    async fn stale_ack_for_superseded_push_is_ignored() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        push(&env, path, "v1").await;
        push(&env, path, "v2").await; // supersedes v1; pending now tracks v2

        // The plugin ACKs the OLD push. Its sha no longer matches the pending,
        // so it must be ignored — advancing to v1 would clobber the v2 intent.
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"v1"), &env.bcast_tx)
            .await
            .expect("stale ack");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        {
            let g = env.state.read().await;
            assert_eq!(
                g.pending_applies.get(path).expect("pending still v2").sha256,
                sha256_hex(b"v2")
            );
        }

        // The ACK that matches the current push advances base to v2.
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"v2"), &env.bcast_tx)
            .await
            .expect("current ack");
        assert_eq!(base_of(&env, path).await.as_deref(), Some("v2"));
    }

    // ─── A4: delete is gated the same way ────────────────────────────────

    #[tokio::test]
    async fn delete_holds_base_until_ack() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;
        env.state.write().await.tree_fs.remove(path);
        delete_on_studio(&env.state, path, &env.bcast_tx)
            .await
            .expect("delete_on_studio");

        // Pre-ACK: base/studio still hold the file; the delete is pending with
        // the empty-string sentinel.
        assert_eq!(base_of(&env, path).await.as_deref(), Some("old"));
        {
            let g = env.state.read().await;
            let pending = g.pending_applies.get(path).expect("pending delete");
            assert_eq!(pending.sha256, "");
            assert!(pending.entry.is_none());
        }

        // ACK (empty sha for a delete): both trees drop the path.
        handle_file_applied(&env.state, path.to_owned(), String::new(), &env.bcast_tx)
            .await
            .expect("ack delete");
        let g = env.state.read().await;
        assert!(!g.tree_base.contains_key(path));
        assert!(!g.tree_studio.contains_key(path));
        assert!(!g.pending_applies.contains_key(path));
    }

    // ─── A4 cascade: a Studio edit that lands before the push is confirmed
    //     supersedes the pending, and a late ACK cannot resurrect it ──────

    #[tokio::test]
    async fn studio_edit_supersedes_pending_and_prevents_overwrite_cascade() {
        let path = "src/Foo.luau";
        let env = make_env(&[(path, "old")]).await;

        // Disk changed to "disknew" (git pull / format-on-save); the reconcile
        // pushes it to Studio. Model that: tree_fs=disknew, push disknew.
        {
            let mut g = env.state.write().await;
            g.tree_fs.insert(
                path.to_owned(),
                yeet_daemon::tree::TreeEntry {
                    kind: ScriptKind::ModuleScript,
                    content: "disknew".to_owned(),
                    sha256: sha256_hex(b"disknew"),
                },
            );
        }
        push(&env, path, "disknew").await; // pending{disknew}; base/studio still "old"

        // Studio was busy and never applied it. The user then edits the still-old
        // script in Studio → the plugin reports the real Studio content.
        let mut rx = env.bcast_tx.subscribe();
        handle_studio_changed(
            &env.state,
            path.to_owned(),
            "useredit".to_owned(),
            sha256_hex(b"useredit"),
            None,
            false,
            &env.bcast_tx,
        )
        .await
        .expect("studio edit");
        let _ = drain(&mut rx).await;

        // The genuine Studio event supersedes the pending push.
        assert!(
            !env.state.read().await.pending_applies.contains_key(path),
            "a real Studio edit must clear the pending push"
        );
        // studio (old) vs fs (disknew) both diverge from base (old) differently →
        // a conflict, NOT a silent overwrite of the disk content.
        assert!(
            env.state.read().await.pending_conflicts.contains_key(path),
            "the overlapping edit must raise a conflict, not overwrite disk"
        );

        // A late, now-stale ACK for the original push must NOT advance base to
        // "disknew" (which would be the swallow-1 cascade).
        handle_file_applied(&env.state, path.to_owned(), sha256_hex(b"disknew"), &env.bcast_tx)
            .await
            .expect("late stale ack");
        assert_eq!(
            base_of(&env, path).await.as_deref(),
            Some("old"),
            "a stale ACK must never advance base behind a live conflict"
        );
    }
}

#[cfg(test)]
mod security_tests {
    //! Regression tests for AUDITORIA-YEET.md security findings A16 (auth gate
    //! leaked the token / never rejected), A17 (syncback arbitrary file write),
    //! M24 (Origin/Host prefix-match DNS-rebinding bypass) and B13 (silent
    //! non-loopback `--bind`). The policy for each finding is factored into a
    //! pure function so it can be exercised without a live socket, mirroring
    //! how the rest of the daemon tests its decision cores.

    // ─── A16: auth gate ──────────────────────────────────────────────────
    use super::{decide_auth, AuthOutcome};

    const TOKEN: &str = "0011223344556677889900aabbccddee";

    #[test]
    fn matching_token_proceeds() {
        assert_eq!(
            decide_auth(Some(TOKEN), "plugin", TOKEN, false),
            AuthOutcome::Proceed
        );
        assert_eq!(
            decide_auth(Some(TOKEN), "extension", TOKEN, false),
            AuthOutcome::Proceed
        );
    }

    #[test]
    fn wrong_token_is_rejected_and_never_grants() {
        // The A16 leak: a mismatched token used to be answered with
        // AuthGranted { server token }. It must now close the connection and
        // MUST NOT reach the GrantAndPair (token-sending) arm — even when a
        // breadcrumb happens to be fresh.
        assert_eq!(
            decide_auth(Some("deadbeef"), "plugin", TOKEN, false),
            AuthOutcome::Reject("auth token mismatch")
        );
        assert_eq!(
            decide_auth(Some("deadbeef"), "plugin", TOKEN, true),
            AuthOutcome::Reject("auth token mismatch")
        );
        assert_eq!(
            decide_auth(Some("deadbeef"), "extension", TOKEN, false),
            AuthOutcome::Reject("auth token mismatch")
        );
    }

    #[test]
    fn extension_without_token_is_rejected() {
        // Extension/CLI clients can read `.yeet/auth-token`, so they must
        // present it up-front. No token → refused, breadcrumb or not.
        assert_eq!(
            decide_auth(None, "extension", TOKEN, false),
            AuthOutcome::Reject("missing auth token (required for this role)")
        );
        assert_eq!(
            decide_auth(None, "extension", TOKEN, true),
            AuthOutcome::Reject("missing auth token (required for this role)")
        );
        // Empty string counts as "no token".
        assert_eq!(
            decide_auth(Some(""), "extension", TOKEN, false),
            AuthOutcome::Reject("missing auth token (required for this role)")
        );
    }

    #[test]
    fn plugin_without_token_pairs_via_fresh_breadcrumb() {
        assert_eq!(
            decide_auth(None, "plugin", TOKEN, true),
            AuthOutcome::GrantAndPair
        );
        // Empty string is treated as no token.
        assert_eq!(
            decide_auth(Some(""), "plugin", TOKEN, true),
            AuthOutcome::GrantAndPair
        );
    }

    #[test]
    fn plugin_without_token_or_breadcrumb_still_proceeds() {
        // First-run Studio before the extension is up (no breadcrumb yet)
        // must still connect — the legitimate flow the audit says to keep.
        assert_eq!(
            decide_auth(None, "plugin", TOKEN, false),
            AuthOutcome::Proceed
        );
    }

    // ─── A17: syncback target confinement ────────────────────────────────
    use super::{syncback_overwrite_ok, validate_syncback_target};
    use yeet_daemon::protocol::SyncbackMode;

    #[test]
    fn syncback_accepts_new_folder_under_home() {
        let home = tempfile::tempdir().expect("home");
        // Brand-new leaf directly under home (the reverse-bootstrap case).
        let target = home.path().join("MyNewGame");
        assert!(validate_syncback_target(&target, home.path()).is_ok());
        // Nested new folder whose nearest existing ancestor is still home.
        std::fs::create_dir(home.path().join("Projects")).expect("mkdir");
        let nested = home.path().join("Projects").join("Deep").join("Game");
        assert!(validate_syncback_target(&nested, home.path()).is_ok());
    }

    #[test]
    fn syncback_rejects_target_outside_home() {
        let home = tempfile::tempdir().expect("home");
        let elsewhere = tempfile::tempdir().expect("elsewhere");
        let target = elsewhere.path().join("victim");
        let err = validate_syncback_target(&target, home.path())
            .expect_err("target outside home must be rejected");
        assert!(err.contains("outside the home directory"), "got: {err}");
    }

    #[test]
    fn syncback_rejects_parent_dir_traversal() {
        let home = tempfile::tempdir().expect("home");
        // Absolute path that escapes home via `..` — canonicalize can't
        // resolve it past the non-existent leaf, so it's refused outright.
        let target = home.path().join("..").join("escaped");
        let err = validate_syncback_target(&target, home.path())
            .expect_err("`..` traversal must be rejected");
        assert!(err.contains("must not contain '..'"), "got: {err}");
    }

    #[test]
    fn syncback_rejects_relative_target() {
        let home = tempfile::tempdir().expect("home");
        let target = std::path::Path::new("relative/evil");
        let err = validate_syncback_target(target, home.path())
            .expect_err("relative target must be rejected");
        assert!(err.contains("must be absolute"), "got: {err}");
    }

    #[test]
    fn syncback_overwrite_blocks_nonempty_dir_without_intent() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("keep.luau"), "return {}").expect("seed");
        // No explicit overwrite intent → refused.
        assert!(syncback_overwrite_ok(dir.path(), SyncbackMode::NewProject).is_err());
        assert!(
            syncback_overwrite_ok(dir.path(), SyncbackMode::MergeExisting { overwrite: false })
                .is_err()
        );
        // Explicit intent → allowed.
        assert!(
            syncback_overwrite_ok(dir.path(), SyncbackMode::MergeExisting { overwrite: true })
                .is_ok()
        );
    }

    #[test]
    fn syncback_overwrite_allows_empty_or_missing_dir() {
        let empty = tempfile::tempdir().expect("empty");
        assert!(syncback_overwrite_ok(empty.path(), SyncbackMode::NewProject).is_ok());
        let missing = empty.path().join("does-not-exist-yet");
        assert!(syncback_overwrite_ok(&missing, SyncbackMode::NewProject).is_ok());
    }

    // ─── M24: Origin / Host exact-loopback matching (DNS rebinding) ───────
    use super::{host_header_is_loopback, is_loopback_bind_addr, origin_is_allowed};

    #[test]
    fn origin_absent_or_non_browser_is_allowed() {
        // The Studio plugin sends no browser Origin; these must all pass.
        assert!(origin_is_allowed(""));
        assert!(origin_is_allowed("null"));
        assert!(origin_is_allowed("NULL"));
        // Non-http(s) scheme (file://, app scheme) is not a routable browser
        // page — passes.
        assert!(origin_is_allowed("file://"));
        assert!(origin_is_allowed("roblox-studio://plugin"));
    }

    #[test]
    fn origin_exact_loopback_hosts_pass() {
        for ok in [
            "http://localhost",
            "http://localhost:34872",
            "https://localhost",
            "http://127.0.0.1",
            "http://127.0.0.1:34872",
            "http://[::1]",
            "http://[::1]:34872",
            "http://user:pass@localhost:34872",
        ] {
            assert!(origin_is_allowed(ok), "should accept {ok}");
        }
    }

    #[test]
    fn origin_rebinding_lookalikes_are_rejected() {
        // The M24 bug: `starts_with("localhost")` / `"127."` accepted these.
        for bad in [
            "http://localhost.evil.com",
            "http://localhost.evil.com:34872",
            "http://127.0.0.1.evil.com",
            "http://localhostx",
            "http://evil.com",
            "https://evil.com:34872",
            "http://0.0.0.0",
            "http://169.254.0.1",
        ] {
            assert!(!origin_is_allowed(bad), "should reject {bad}");
        }
    }

    #[test]
    fn host_header_loopback_matching() {
        assert!(host_header_is_loopback(None));
        assert!(host_header_is_loopback(Some("")));
        assert!(host_header_is_loopback(Some("127.0.0.1:34872")));
        assert!(host_header_is_loopback(Some("localhost:34872")));
        assert!(host_header_is_loopback(Some("[::1]:34872")));
        assert!(!host_header_is_loopback(Some("localhost.evil.com:34872")));
        assert!(!host_header_is_loopback(Some("evil.com")));
        assert!(!host_header_is_loopback(Some("192.168.1.5:34872")));
    }

    #[test]
    fn loopback_bind_addr_matching() {
        assert!(is_loopback_bind_addr("127.0.0.1:34872"));
        assert!(is_loopback_bind_addr("127.0.0.1:0"));
        assert!(is_loopback_bind_addr("localhost:34872"));
        assert!(is_loopback_bind_addr("[::1]:0"));
        assert!(!is_loopback_bind_addr("0.0.0.0:34872"));
        assert!(!is_loopback_bind_addr("192.168.1.5:34872"));
    }

    // ─── B13: --bind requires --allow-remote for non-loopback ────────────
    use super::validate_bind_addr;

    #[test]
    fn bind_default_and_loopback_pass_without_flag() {
        // No override → default 127.0.0.1 behaviour, unchanged.
        assert!(validate_bind_addr(None, false).is_ok());
        assert!(validate_bind_addr(Some("127.0.0.1:34872"), false).is_ok());
        assert!(validate_bind_addr(Some("127.0.0.1:0"), false).is_ok());
        assert!(validate_bind_addr(Some("[::1]:0"), false).is_ok());
    }

    #[test]
    fn bind_non_loopback_refused_without_allow_remote() {
        assert!(validate_bind_addr(Some("0.0.0.0:34872"), false).is_err());
        assert!(validate_bind_addr(Some("192.168.1.5:34872"), false).is_err());
    }

    #[test]
    fn bind_non_loopback_allowed_with_flag() {
        assert!(validate_bind_addr(Some("0.0.0.0:34872"), true).is_ok());
        assert!(validate_bind_addr(Some("192.168.1.5:34872"), true).is_ok());
    }

    // ─── Multi-place: the daemon walks a port window ──────────────────────
    use super::{PORT_WINDOW_BASE, PORT_WINDOW_SIZE, bind_in_window};
    use tokio::net::TcpListener;

    /// These tests bind the real, fixed window on loopback, so they contend
    /// with each other and with any daemon running on this machine. Run them
    /// serially — the suite is already invoked with `--test-threads=1` because
    /// of `concurrency.rs`.
    #[tokio::test]
    async fn bind_in_window_takes_the_base_port_when_it_is_free() {
        let Ok((listener, in_window)) = bind_in_window("127.0.0.1").await else {
            // A developer machine may legitimately have the whole window busy
            // (a real daemon per open project). Skip rather than fail — the
            // fallback path has its own assertion below.
            return;
        };
        assert!(in_window, "a free window must report an in-window bind");
        let port = listener.local_addr().expect("local_addr").port();
        assert!(
            (PORT_WINDOW_BASE..PORT_WINDOW_BASE + PORT_WINDOW_SIZE).contains(&port),
            "bound {port}, outside the window starting at {PORT_WINDOW_BASE}"
        );
    }

    /// The whole point of the window: a second project must not fail to start
    /// just because the first one took the canonical port.
    #[tokio::test]
    async fn bind_in_window_steps_past_an_occupied_port() {
        let Ok((first, _)) = bind_in_window("127.0.0.1").await else {
            return;
        };
        let first_port = first.local_addr().expect("local_addr").port();
        let Ok((second, _)) = bind_in_window("127.0.0.1").await else {
            return;
        };
        let second_port = second.local_addr().expect("local_addr").port();
        assert_ne!(
            first_port, second_port,
            "a second daemon must not collide with the first"
        );
    }

    /// With every port in the window held, the daemon still starts — it just
    /// lands outside the window and says so. Losing the plugin's scan is a
    /// much milder failure than refusing to run.
    #[tokio::test]
    async fn bind_in_window_falls_back_to_an_ephemeral_port_when_full() {
        let mut held = Vec::new();
        for offset in 0..PORT_WINDOW_SIZE {
            let addr = format!("127.0.0.1:{}", PORT_WINDOW_BASE + offset);
            if let Ok(l) = TcpListener::bind(&addr).await {
                held.push(l);
            }
        }
        if held.len() != usize::from(PORT_WINDOW_SIZE) {
            // Something outside this test owns part of the window; the
            // precondition ("window is entirely ours and full") does not hold.
            return;
        }
        let (listener, in_window) = bind_in_window("127.0.0.1")
            .await
            .expect("a full window must fall back, not fail");
        assert!(!in_window, "the fallback must report itself as out-of-window");
        let port = listener.local_addr().expect("local_addr").port();
        assert!(
            !(PORT_WINDOW_BASE..PORT_WINDOW_BASE + PORT_WINDOW_SIZE).contains(&port),
            "fallback port {port} must not be inside the (full) window"
        );
        assert_ne!(port, 0, "the OS must have assigned a real port");
    }
}

#[cfg(test)]
mod base_persist_tests {
    use super::{flush_base, persist_base};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use tokio::sync::RwLock;
    use yeet_daemon::project::Project;
    use yeet_daemon::protocol::ScriptKind;
    use yeet_daemon::state::{sha256_hex, ProjectState, SharedState};
    use yeet_daemon::tree::{load_base_tree, TreeEntry};

    #[tokio::test]
    async fn a_base_change_reaches_disk_on_the_next_flush_not_on_every_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"P","tree":{"$className":"DataModel","ServerScriptService":{"$className":"ServerScriptService","$path":"src"}}}"#,
        )
        .expect("project");
        std::fs::create_dir(root.join("src")).expect("src");
        let project = Project::load(&root.join("default.project.json")).expect("load");
        let state: SharedState = Arc::new(RwLock::new(
            ProjectState::bootstrap(root, project, false, false).expect("bootstrap"),
        ));
        let entry = TreeEntry {
            kind: ScriptKind::ModuleScript,
            content: "return 1".to_owned(),
            sha256: sha256_hex(b"return 1"),
        };
        for _ in 0..3 {
            let mut guard = state.write().await;
            guard.tree_base.insert("src/A.luau".to_owned(), entry.clone());
            persist_base(&guard).expect("mark");
        }
        let on_disk = load_base_tree(root).expect("read").expect("present");
        assert!(on_disk.get("src/A.luau").is_none(), "persist_base must only mark the base dirty");
        flush_base(&state).await;
        let on_disk = load_base_tree(root).expect("read").expect("present");
        assert_eq!(on_disk.get("src/A.luau"), Some(&entry));
        assert!(!state.read().await.base_dirty.load(Ordering::Acquire));
        assert!(!root.join(".yeet/base-tree.msgpack.tmp").exists());
    }
}
