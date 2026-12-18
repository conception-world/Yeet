use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::sync::{RwLock, mpsc, watch};

use crate::merge::FileConflict;
use crate::project::Project;
use crate::protocol::{SerializedProperty, ServerMsg, classify};
use crate::tree::{self, Tree, TreeEntry};

const SESSION_FILE: &str = ".yeet/session.json";

const MAX_PENDING_DELTAS: usize = 1000;
const MAX_ATTACHED_LAG: usize = 10_000;

pub static SCANNED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[derive(Debug)]
pub struct Delta {
    pub seq: u64,
    pub origin: Option<String>,
    pub msg: Arc<ServerMsg>,
}

#[derive(Debug)]
pub struct PluginCursor {
    pub delivered: Arc<AtomicU64>,
    pub attached: bool,
    pub evict: Arc<tokio::sync::Notify>,
}

/// A `tree_fs` entry that just disappeared from the watcher's point of
/// view but might be the source half of a rename. Held briefly so a
/// matching `Touched` (with the same `sha256`) can promote the pair into
/// a `ServerMsg::FileRenamed` instead of a destructive delete + create.
#[derive(Debug, Clone)]
pub struct FsRemovedPending {
    pub path: String,
    pub entry: TreeEntry,
    pub meta: FileMeta,
    pub since: Instant,
}

/// A Studio-direction change the daemon has broadcast but the plugin has not
/// yet confirmed applying (AUDITORIA-YEET.md A4 / M14 `resil-2`). Held in
/// `ProjectState::pending_applies` between `push_to_studio`/`delete_on_studio`/
/// the AutoMerge broadcast and the plugin's `FileApplied`. `tree_base` and
/// `tree_studio` are NOT advanced while an entry is pending — only a matching
/// `FileApplied` (or the old-plugin timeout fallback) advances them. This is
/// what stops the daemon from believing Studio synced when `withRecording`
/// silently failed, which used to cascade into overwriting disk content that
/// never reached Studio.
#[derive(Debug, Clone)]
pub struct PendingApply {
    /// The sha the plugin must echo in `FileApplied` for the confirmation to
    /// count. Equals `entry.sha256` for a write; the empty string for a delete
    /// (there is no content to hash). A `FileApplied` whose sha does not match
    /// is a stale ACK for a superseded push and is ignored.
    pub sha256: String,
    /// The tree entry to install into `tree_base`/`tree_studio` once confirmed.
    /// `None` means the pending op is a delete — confirmation removes the path
    /// from both trees instead.
    pub entry: Option<TreeEntry>,
    /// When the change was last sent (or NAKed); drives the re-push in
    /// `sweep_pending_applies`.
    pub since: Instant,
    pub created: bool,
    pub attempts: u32,
    pub nak: bool,
}

impl PendingApply {
    pub fn new(entry: Option<TreeEntry>, created: bool) -> Self {
        Self {
            sha256: entry.as_ref().map(|e| e.sha256.clone()).unwrap_or_default(),
            entry,
            since: Instant::now(),
            created,
            attempts: 1,
            nak: false,
        }
    }

    pub fn frame(&self, path: &str) -> ServerMsg {
        match &self.entry {
            None => ServerMsg::FileDeleted { path: path.to_owned() },
            Some(e) if self.created => ServerMsg::FileCreated {
                path: path.to_owned(),
                kind: e.kind,
                content: e.content.clone(),
                sha256: e.sha256.clone(),
            },
            Some(e) => ServerMsg::FileChanged {
                path: path.to_owned(),
                content: e.content.clone(),
                sha256: e.sha256.clone(),
            },
        }
    }
}

/// How the file encoded line endings on disk. We canonicalize to LF internally;
/// this is kept per-file so we can write back in the same flavor the file was
/// originally in, rather than forcing one on the user.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

#[derive(Debug, Clone, Copy)]
pub struct FileMeta {
    pub line_ending: LineEnding,
    pub has_bom: bool,
}

impl FileMeta {
    /// Reasonable default for files we are about to create fresh — the user
    /// hasn't established a flavor preference yet, so we pick the portable one.
    pub const fn default_for_new_file() -> Self {
        Self {
            line_ending: LineEnding::Lf,
            has_bom: false,
        }
    }
}

/// One honored nested `default.project.json` (AUDITORIA-YEET.md A10 `wally-1`).
/// Every source file under `fs_prefix` (the package's `$path` dir on disk) is
/// re-keyed onto `instance_prefix` (the package folder renamed to the nested
/// project's `name`), eliding the `$path`/`src` segment so the package folder
/// becomes the `ModuleScript` instead of `src`. The transform is a pure prefix
/// swap so it round-trips: `collapse` rewrites disk→instance, `fs_rel_for`
/// rewrites instance→disk.
#[derive(Debug, Clone)]
pub struct PackageRemap {
    /// Project-relative, forward-slashed dir the nested project's `$path`
    /// resolves to, e.g. `Packages/_Index/foo@1.0.0/foo/src`.
    pub fs_prefix: String,
    /// Project-relative, forward-slashed instance path the package mounts at,
    /// e.g. `Packages/_Index/foo@1.0.0/foo`.
    pub instance_prefix: String,
}

#[derive(Debug)]
pub struct ProjectState {
    pub root: PathBuf,
    pub project: Project,
    /// What the plugin last told us about the Studio `DataModel`.
    pub tree_studio: Tree,
    /// What the filesystem currently holds.
    pub tree_fs: Tree,
    /// Last state confirmed by both sides; persisted to `.yeet/base-tree.msgpack`.
    pub tree_base: Tree,
    /// Line-ending/BOM flavor per path, mirrored from disk. Paths missing
    /// from this map get `FileMeta::default_for_new_file` when we have to
    /// write something new.
    pub meta: HashMap<String, FileMeta>,
    /// Files currently waiting for a `ConflictResolved` from the plugin.
    pub pending_conflicts: HashMap<String, FileConflict>,
    /// When true, echo-detection decisions are promoted from trace-level to
    /// info-level so they show up without a custom `RUST_LOG` filter.
    pub debug_echo: bool,
    /// Channel of the currently-registered extension client, if any. Last
    /// extension to send `Hello { role = "extension" }` wins. Cleared on
    /// disconnect (or on the next failed send, whichever comes first).
    pub extension_tx: Option<mpsc::UnboundedSender<ServerMsg>>,
    /// Identifier of this daemon run, used to tag audit entries and persisted
    /// to `.yeet/session.json` as a debugging breadcrumb. Plugin sessions have
    /// their own ids in `plugin_sessions`.
    pub session_id: String,
    /// Set when `default.project.json` changed on disk but could not be
    /// adopted — it does not parse, or is mid-write by the editor. The old
    /// project stays in force, and pruning is suspended while the flag is up:
    /// a mount the user is in the middle of adding has no files yet, and the
    /// next aggressive sweep would delete the directory out from under them.
    /// `reload_project` clears it as soon as the file parses again.
    pub project_dirty: bool,
    /// Set by `--dry-run` at startup. When true, every mutation path
    /// (write_to_fs, delete_from_fs, push_to_studio, delete_on_studio)
    /// records its intended change to the audit log and then returns
    /// without touching disk, Studio, or in-memory tree state. The
    /// daemon never converges in dry-run mode — every reconcile cycle
    /// rediscovers the same divergences and re-emits the same "would
    /// have done X" audit entries — which is the point.
    pub dry_run: bool,
    pub outbox: VecDeque<Delta>,
    pub outbox_seq: u64,
    pub outbox_tx: watch::Sender<u64>,
    pub plugin_sessions: HashMap<String, PluginCursor>,
    /// Last known attribute map per script path (E8). Keyed by the
    /// *associated tracked entry*, not the `.meta.json` path — e.g. for
    /// `src/Foo.meta.json` paired with `src/Foo.luau`, the key is
    /// `src/Foo.luau`. Used to diff on disk changes so we only emit
    /// `AttributesChanged` when something actually moved.
    pub meta_attributes: HashMap<String, HashMap<String, SerializedProperty>>,
    /// In-flight bulk-sync sessions, keyed by `request_id`. Inserted when
    /// the extension triggers `Yeet: Sync From *`, removed on the plugin's
    /// `BulkSyncConfirm` or `BulkSyncCancel`. The stored direction label
    /// lets the daemon know which wording to surface in logs on confirm.
    pub pending_bulk_sync: HashMap<String, String>,
    /// Canonicalized absolute paths of every directory the project's tree
    /// declares as a `$path` mount point. Empty-folder cleanup
    /// (`prune_empty_dirs`, `prune_all_empty_subdirs` in main.rs) refuses
    /// to delete any of these even when they end up empty — they're
    /// first-class project structure and Rojo expects them to exist for
    /// the mapping to keep resolving.
    ///
    /// Mappings whose disk path doesn't exist at startup are skipped (with
    /// a `warn!`); they re-enter the list on the next bootstrap if the
    /// user creates the directory.
    pub mapping_roots_canonical: Vec<PathBuf>,
    /// Random hex token (256 bits, 64 hex chars) generated at daemon
    /// startup and written to `<root>/.yeet/auth-token` (perm 0o600).
    /// Clients prove they have local-FS read access by reading the
    /// file and echoing the token in `Hello.auth_token`. Plugin-side
    /// clients that lack file access go through the `AuthChallenge` →
    /// `PairRequest` dance, which validates a `<root>/yeet-pairing.txt`
    /// breadcrumb the extension writes for them.
    ///
    /// Held as a String (not zeroized on drop) because the token is
    /// also reachable from the on-disk file with the same lifetime —
    /// process-memory zeroization gives no extra protection here.
    pub auth_token: String,
    /// Paths currently flagged as colliding (two Studio instances resolving
    /// to the same project-relative path). Sync for these paths is paused
    /// until the plugin notifies a rename that clears the collision. Used
    /// by the studio-side mutation handlers to reject incoming `FileChanged`
    /// / `FileRenamed` with `SyncErrorKind::NameCollisionPending`.
    pub pending_collisions: HashSet<String>,
    /// Recently observed filesystem removes, indexed by **path** (not by
    /// `sha256` of the content — see AUDITORIA-YEET.md finding A1). Keying
    /// by content hash let two same-content deletes clobber each other's
    /// entry (losing one deletion) and let unrelated delete+create pairs
    /// of identical content pair up as a false rename. Each removal now
    /// owns its own slot and reconciles independently by its own path.
    /// When a `Touched` event later carries a matching `entry.sha256`
    /// (subject to the watcher-4 / move-2 guards in `handle_fs_event`),
    /// the pair is promoted to a `FileRenamed` instead of a destructive
    /// Delete+Create — preserves Studio-side state (attributes, tags,
    /// non-script children) across IDE-side renames.
    pub fs_removed_pending: HashMap<String, FsRemovedPending>,
    /// Studio-direction changes broadcast to the plugin but not yet confirmed
    /// applied (AUDITORIA-YEET.md A4 / M14). Keyed by path. `tree_base`/
    /// `tree_studio` for a path stay at their old value while an entry sits
    /// here; the plugin's `FileApplied` (or the timeout fallback in
    /// `sweep_pending_applies`) is what advances them. Cleared on a real
    /// Studio-side event for the path (a genuine `FileChanged`/`FileDeleted`/
    /// `FileRenamed` supersedes the optimistic push) and on a fresh plugin
    /// handshake while no other plugin is attached (it re-syncs the whole tree).
    pub pending_applies: HashMap<String, PendingApply>,
    pub unconfirmed_base: HashSet<String>,
    /// Honored nested `default.project.json` package mounts (A10 `wally-1`).
    /// Rebuilt from disk on every `rescan_fs`. Empty for projects without Wally
    /// packages, in which case `relative`/`fs_rel_for` are exact identities and
    /// every path behaves exactly as before A10.
    pub package_remaps: Vec<PackageRemap>,
    /// Nudges the background `sourcemap.json` writer (M1 `setup-1`/`wally-4`)
    /// after a *structural* tree change — a path added, removed, or renamed.
    /// `None` until `main` wires the writer task in (unit tests and syncback
    /// construct state without it, so `mark_sourcemap_dirty` is a no-op there).
    /// The writer debounces and only rewrites when the tree's shape actually
    /// changed, so a content-only edit never touches the file.
    pub sourcemap_tx: Option<mpsc::UnboundedSender<()>>,
    pub unreadable_files: HashMap<String, String>,
    pub name_aliases: BTreeMap<String, String>,
    pub base_dirty: AtomicBool,
}

pub type SharedState = Arc<RwLock<ProjectState>>;

impl ProjectState {
    pub fn bootstrap(
        root: &Path,
        project: Project,
        debug_echo: bool,
        dry_run: bool,
    ) -> Result<Self> {
        // The session id from disk is only meaningful while the daemon's
        // event buffer is intact — and that buffer lives in memory, so a
        // restart wipes it. We always rotate to a fresh id on bootstrap;
        // the persisted file is more of a debugging breadcrumb than a
        // resume primitive across daemon restarts.
        let session_id = uuid::Uuid::new_v4().to_string();
        let mapping_roots_canonical = Self::canonical_mapping_roots(root, &project);
        // Auth token: 256 bits of entropy (two stacked v4 UUIDs).
        // `Uuid::new_v4()` uses `getrandom` under the hood, which on
        // every supported OS pulls from a CSPRNG (Windows BCrypt,
        // Linux /dev/urandom, macOS arc4random). Two UUIDs give ~244
        // bits of randomness which clears every realistic
        // brute-force threshold. Persisted to disk by the caller in
        // main.rs (so this constructor stays platform-neutral and the
        // file path remains a `main.rs` concern).
        let auth_token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let mut state = Self {
            root: root.to_path_buf(),
            project,
            tree_studio: Tree::new(),
            tree_fs: Tree::new(),
            tree_base: Tree::new(),
            unconfirmed_base: HashSet::new(),
            meta: HashMap::new(),
            pending_conflicts: HashMap::new(),
            debug_echo,
            extension_tx: None,
            session_id: session_id.clone(),
            project_dirty: false,
            dry_run,
            outbox: VecDeque::new(),
            outbox_seq: 0,
            outbox_tx: watch::Sender::new(0),
            plugin_sessions: HashMap::new(),
            meta_attributes: HashMap::new(),
            pending_bulk_sync: HashMap::new(),
            mapping_roots_canonical,
            auth_token,
            pending_collisions: HashSet::new(),
            fs_removed_pending: HashMap::new(),
            pending_applies: HashMap::new(),
            package_remaps: Vec::new(),
            sourcemap_tx: None,
            unreadable_files: HashMap::new(),
            name_aliases: load_name_aliases(root),
            base_dirty: AtomicBool::new(false),
        };
        let persisted = match tree::load_base_tree(root) {
            Ok(persisted) => persisted,
            Err(e) => {
                let backup = tree::quarantine_base_tree(root);
                tracing::warn!(
                    error = %format!("{e:#}"),
                    backup = ?backup,
                    "base tree unreadable; moved aside and rebuilding it from disk"
                );
                None
            }
        };
        let has_base = persisted.is_some();
        state.tree_base = persisted.unwrap_or_default();
        state.rescan_fs()?;
        if has_base {
            if let Some(keys) = load_unconfirmed_base(root) {
                state.unconfirmed_base = keys;
            } else {
                state.unconfirmed_base = state.tree_base.keys().cloned().collect();
                if let Err(e) = save_unconfirmed_base(root, &state.unconfirmed_base) {
                    tracing::warn!(error = ?e, "could not persist the unconfirmed base");
                }
            }
        } else {
            // First run: trust whatever's on disk as the canonical base.
            state.tree_base.clone_from(&state.tree_fs);
            state.unconfirmed_base = state.tree_base.keys().cloned().collect();
            save_unconfirmed_base(root, &state.unconfirmed_base).context("initial unconfirmed-base write")?;
            tree::save_base_tree(root, &state.tree_base)
                .context("initial base-tree write")?;
        }
        if let Err(e) = persist_session_id(root, &session_id) {
            tracing::warn!(error = ?e, "could not persist session id");
        }
        Ok(state)
    }

    pub fn publish(&mut self, origin: Option<String>, msg: Arc<ServerMsg>) {
        self.outbox_seq += 1;
        self.outbox.push_back(Delta {
            seq: self.outbox_seq,
            origin,
            msg,
        });
        self.trim_outbox();
        self.outbox_tx.send_replace(self.outbox_seq);
    }

    fn trim_outbox(&mut self) {
        loop {
            let floor = self
                .plugin_sessions
                .values()
                .map(|c| c.delivered.load(Ordering::Acquire))
                .min()
                .unwrap_or(self.outbox_seq);
            while self.outbox.front().is_some_and(|d| d.seq <= floor) {
                self.outbox.pop_front();
            }
            if self.outbox.len() <= MAX_PENDING_DELTAS {
                return;
            }
            let attached_too = self.outbox.len() > MAX_ATTACHED_LAG;
            let Some(victim) = self
                .plugin_sessions
                .iter()
                .filter(|(_, c)| attached_too || !c.attached)
                .min_by_key(|(_, c)| (c.attached, c.delivered.load(Ordering::Acquire)))
                .map(|(id, _)| id.clone())
            else {
                return;
            };
            tracing::info!(session = %victim, "plugin session fell too far behind; it will re-bootstrap");
            if let Some(cursor) = self.plugin_sessions.remove(&victim) {
                cursor.evict.notify_one();
            }
        }
    }

    pub fn open_plugin_session(&mut self) -> (String, Arc<AtomicU64>) {
        if !self.plugin_sessions.values().any(|c| c.attached) {
            self.pending_applies.clear();
        }
        let id = uuid::Uuid::new_v4().to_string();
        let delivered = Arc::new(AtomicU64::new(self.outbox_seq));
        self.plugin_sessions.insert(
            id.clone(),
            PluginCursor {
                delivered: delivered.clone(),
                attached: true,
                evict: Arc::new(tokio::sync::Notify::new()),
            },
        );
        (id, delivered)
    }

    pub fn resume_plugin_session(&mut self, id: &str) -> Option<Arc<AtomicU64>> {
        let cursor = self.plugin_sessions.get_mut(id)?;
        cursor.attached = true;
        Some(cursor.delivered.clone())
    }

    pub fn eviction_signal(&self, id: &str) -> Option<Arc<tokio::sync::Notify>> {
        self.plugin_sessions.get(id).map(|c| c.evict.clone())
    }

    pub fn detach_plugin_session(&mut self, id: &str) {
        if let Some(cursor) = self.plugin_sessions.get_mut(id) {
            cursor.attached = false;
        }
        self.trim_outbox();
    }

    pub fn end_plugin_session(&mut self, id: &str) {
        self.plugin_sessions.remove(id);
        self.trim_outbox();
    }

    pub fn frames_after(&self, delivered: u64, session: &str) -> (Vec<Arc<ServerMsg>>, u64) {
        let frames = self
            .outbox
            .iter()
            .filter(|d| d.seq > delivered && d.origin.as_deref() != Some(session))
            .map(|d| d.msg.clone())
            .collect();
        (frames, self.outbox_seq.max(delivered))
    }

    pub fn studio_intent_sha(&self, path: &str) -> Option<&str> {
        match self.pending_applies.get(path) {
            Some(pending) => pending.entry.as_ref().map(|e| e.sha256.as_str()),
            None => self.tree_studio.get(path).map(|e| e.sha256.as_str()),
        }
    }

    pub fn resume_frames(&self, delivered: u64, session: &str) -> (Vec<Arc<ServerMsg>>, u64) {
        let (frames, last) = self.frames_after(delivered, session);
        let mut covered: HashSet<String> = HashSet::new();
        let mut out: Vec<Arc<ServerMsg>> = Vec::new();
        for frame in frames {
            let current = match &*frame {
                ServerMsg::FileChanged { path, sha256, .. } | ServerMsg::FileCreated { path, sha256, .. } => {
                    Some((path, self.studio_intent_sha(path) == Some(sha256.as_str())))
                }
                ServerMsg::FileDeleted { path } => Some((path, self.studio_intent_sha(path).is_none())),
                _ => None,
            };
            match current {
                Some((_, false)) => continue,
                Some((path, true)) => {
                    covered.insert(path.clone());
                }
                None => {}
            }
            out.push(frame);
        }
        let mut unconfirmed: Vec<(&String, &PendingApply)> = self
            .pending_applies
            .iter()
            .filter(|(path, _)| !covered.contains(*path))
            .collect();
        unconfirmed.sort_by(|a, b| a.0.cmp(b.0));
        out.extend(unconfirmed.into_iter().map(|(path, pending)| Arc::new(pending.frame(path))));
        (out, last)
    }

    /// Walks every `$path`-mapped directory and seeds `tree_fs` + `meta`.
    /// `tree_base` and `tree_studio` are left untouched. Public so the FS
    /// event pipeline can re-run a full scan after a watcher backend
    /// error/overflow dropped notifications (AUDITORIA-YEET.md M19).
    /// Re-reads `default.project.json` and adopts it, rebuilding everything
    /// derived from it: the `$path` mounts, the canonical mount roots pruning
    /// refuses to delete, and — via `rescan_fs` — `tree_fs` itself, since a
    /// changed mount set changes which files are tracked at all.
    ///
    /// Returns `Ok(false)` and leaves the previous project untouched when the
    /// file does not parse. An editor writes this file keystroke by keystroke,
    /// so a transiently invalid read is normal and must not take the daemon's
    /// working configuration down with it; `project_dirty` goes up instead, and
    /// clears on the next read that parses.
    ///
    /// The caller still owns reconciliation: `tree_fs` moves here, but
    /// `tree_base`/`tree_studio` are left alone so the merge can see the
    /// difference and tell Studio about it.
    pub fn reload_project(&mut self) -> Result<bool> {
        let path = self.root.join(crate::project::PROJECT_FILE_NAME);
        let project = match Project::load(&path) {
            Ok(project) => project,
            Err(e) => {
                tracing::warn!(error = ?e, "default.project.json is unusable; keeping the previous one");
                self.project_dirty = true;
                return Ok(false);
            }
        };
        // `rescan_fs` clears `tree_fs` before repopulating it, and propagates
        // any read error mid-walk — a real risk here, since the classic trigger
        // for a project-file change is a `git checkout` that rewrites the source
        // files at the same time (sharing violations on Windows). Aborting on a
        // half-filled tree would make the next reconcile read every unread file
        // as deleted. Keep the old project and tree, and stay dirty, so the
        // situation is recoverable by saving the file again.
        let previous_project = std::mem::replace(&mut self.project, project);
        let previous_roots = std::mem::replace(
            &mut self.mapping_roots_canonical,
            Self::canonical_mapping_roots(&self.root, &self.project),
        );
        let previous_tree = self.tree_fs.clone();
        let previous_meta = self.meta.clone();
        let previous_attributes = self.meta_attributes.clone();
        if let Err(e) = self.rescan_fs() {
            tracing::warn!(error = ?e, "rescan after project reload failed; restoring previous state");
            self.project = previous_project;
            self.mapping_roots_canonical = previous_roots;
            self.tree_fs = previous_tree;
            self.meta = previous_meta;
            self.meta_attributes = previous_attributes;
            self.project_dirty = true;
            return Ok(false);
        }
        // A mount whose directory does not exist yet cannot be canonicalized,
        // so it is absent from `mapping_roots_canonical` and the next aggressive
        // sweep would happily delete it the moment the user creates it empty.
        // That is the original reason this flag latched. Keep it up while any
        // declared mount is missing; it clears on the reload that finds them all.
        let missing_mounts =
            self.project.path_mappings().len() != self.mapping_roots_canonical.len();
        if missing_mounts {
            tracing::warn!(
                "some $path mounts are not on disk yet; empty-directory cleanup stays paused \
                 until they exist"
            );
        }
        self.project_dirty = missing_mounts;
        self.mark_sourcemap_dirty();
        Ok(true)
    }

    /// Canonical absolute path of every `$path` mount that exists on disk. We
    /// canonicalize so prune-time `strip_prefix` checks compare like shapes
    /// (Windows UNC vs non-UNC bites otherwise). Missing mounts are skipped —
    /// `rescan_fs` already warns about them.
    fn canonical_mapping_roots(root: &Path, project: &Project) -> Vec<PathBuf> {
        project
            .path_mappings()
            .into_iter()
            .filter_map(|(_, rel)| {
                let abs = root.join(&rel);
                match std::fs::canonicalize(&abs) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        tracing::warn!(
                            path = %abs.display(),
                            error = ?e,
                            "mapping root not on disk; pruning will not protect it"
                        );
                        None
                    }
                }
            })
            .collect()
    }

    pub fn rescan_fs(&mut self) -> Result<()> {
        self.tree_fs.clear();
        self.meta.clear();
        self.meta_attributes.clear();
        self.unreadable_files.clear();
        // A10 (wally-1): discover honored nested `default.project.json` package
        // mounts first so `relative()` — called for every file just below — can
        // collapse each package's `$path` subtree onto the package name. The
        // remaps MUST exist before the first package source file is keyed.
        self.rebuild_package_remaps();
        for (_, rel_dir) in self.project.path_mappings() {
            let dir = self.root.join(&rel_dir);
            if !dir.exists() {
                tracing::warn!(path = %dir.display(), "project $path not found on disk, skipping");
                continue;
            }
            for entry in walkdir::WalkDir::new(&dir) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::warn!(error = %e, "rescan: skipping unreadable entry");
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                SCANNED.fetch_add(1, Ordering::Relaxed);
                let path = entry.path();
                let ingested = if is_meta_file(path) {
                    // Capture the starting state so the first watcher tick
                    // that changes a meta file can diff against something.
                    self.ingest_meta_file(path).map(|_| ())
                } else {
                    self.ingest_fs_file(path).map(|_| ())
                };
                if let Err(e) = ingested {
                    self.skip_unreadable(path, &e);
                }
            }
        }
        Ok(())
    }

    /// Rebuilds `package_remaps` by scanning every mapped `$path` dir for nested
    /// `default.project.json` files (A10 `wally-1`). Best-effort: a package
    /// whose project file is unreadable, or richer than the simple
    /// `{name, tree:{$path}}` shape, is skipped and keeps the plain
    /// directory-structure mapping. `Packages/_Index` is still walked in full
    /// (M7) — this only refines how the package's own subtree maps.
    fn rebuild_package_remaps(&mut self) {
        let mut remaps: Vec<PackageRemap> = Vec::new();
        for (_, rel_dir) in self.project.path_mappings() {
            let dir = self.root.join(&rel_dir);
            if !dir.exists() {
                continue;
            }
            for entry in walkdir::WalkDir::new(&dir)
                .into_iter()
                .filter_map(Result::ok)
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                if path.file_name().and_then(|s| s.to_str())
                    != Some(crate::project::PROJECT_FILE_NAME)
                {
                    continue;
                }
                let Some(pkg_dir) = path.parent() else {
                    continue;
                };
                // The project root's own `default.project.json` is never a
                // package mount.
                if pkg_dir == self.root {
                    continue;
                }
                if let Some(remap) = self.build_package_remap(pkg_dir, path) {
                    remaps.push(remap);
                }
            }
        }
        // Longest `fs_prefix` first so a package nested inside another package's
        // subtree (pathological but cheap to be correct about) matches before
        // its ancestor.
        remaps.sort_by(|a, b| b.fs_prefix.len().cmp(&a.fs_prefix.len()));
        self.package_remaps = remaps;
    }

    /// Builds the `PackageRemap` for the `default.project.json` at
    /// `project_json` inside `pkg_dir`, or `None` when it isn't the honored
    /// Wally shape or its `$path` dir is missing on disk.
    fn build_package_remap(&self, pkg_dir: &Path, project_json: &Path) -> Option<PackageRemap> {
        let nested = crate::project::Project::load_nested_package(project_json)?;
        let pkg_rel = self.rel_raw(pkg_dir)?;
        if pkg_rel.is_empty() {
            return None;
        }
        let fs_prefix = format!("{pkg_rel}/{}", nested.src);
        if !self.root.join(&fs_prefix).is_dir() {
            return None;
        }
        // instance_prefix = parent(pkg_dir) + package name: the `$path` segment
        // is elided and the package directory is renamed to the project name.
        let instance_prefix = match pkg_rel.rsplit_once('/') {
            Some((parent, _)) => format!("{parent}/{}", nested.name),
            None => nested.name.clone(),
        };
        Some(PackageRemap {
            fs_prefix,
            instance_prefix,
        })
    }

    /// Reads a file, classifies it, stores it in `tree_fs` + `meta`, and
    /// returns the project-relative path. Returns `Ok(None)` if the file is
    /// not a supported source or lives outside every mapped `$path`.
    pub fn ingest_fs_file(&mut self, abs: &Path) -> Result<Option<String>> {
        let Some(rel) = self.relative(abs) else {
            return Ok(None);
        };
        let file_name = abs
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let Some((_name, kind)) = classify(file_name) else {
            return Ok(None);
        };

        let raw = std::fs::read_to_string(abs)
            .with_context(|| format!("read {}", abs.display()))?;
        let (content, meta) = normalize_from_disk(&raw);
        let sha256 = sha256_hex(content.as_bytes());
        self.tree_fs.insert(
            rel.clone(),
            TreeEntry {
                kind,
                content,
                sha256,
            },
        );
        self.meta.insert(rel.clone(), meta);
        Ok(Some(rel))
    }

    pub fn skip_unreadable(&mut self, abs: &Path, error: &anyhow::Error) {
        let reason = format!("{error:#}");
        tracing::warn!(path = %abs.display(), error = %reason, "skipping unreadable file");
        let Some(rel) = self.relative(abs) else {
            return;
        };
        if let Some(base) = self.tree_base.get(&rel) {
            self.tree_fs.insert(rel.clone(), base.clone());
        }
        self.unreadable_files.insert(rel, reason);
    }

    /// Removes the entry for `abs` from `tree_fs` + `meta`. Returns the
    /// path we removed, if any.
    pub fn forget_fs_file(&mut self, abs: &Path) -> Option<String> {
        let rel = self.relative(abs)?;
        self.meta.remove(&rel);
        self.meta_attributes.remove(&rel);
        self.tree_fs.remove(&rel).map(|_| rel)
    }

    /// Parses `abs` as a `.meta.json`, resolves the *tracked-entry path*
    /// (e.g. the paired script), stores the attributes map, and returns
    /// `(tracked_path, new_attributes)`. Returns `Ok(None)` when the file
    /// does not pair with any tracked entry (for example `init.meta.json`
    /// in a folder with no scripts — tracked instance maps don't cover
    /// folders yet, so we simply ignore the meta in that case).
    pub fn ingest_meta_file(
        &mut self,
        abs: &Path,
    ) -> Result<Option<(String, HashMap<String, SerializedProperty>)>> {
        let Some((tracked_rel, attributes)) = self.resolve_meta(abs)? else {
            return Ok(None);
        };
        self.meta_attributes.insert(tracked_rel.clone(), attributes.clone());
        Ok(Some((tracked_rel, attributes)))
    }

    /// Drops the attribute record for the entry associated with `abs` and
    /// returns the tracked-entry path it was keyed under. When the meta
    /// file was never pairable (unknown sibling script), returns `None`.
    pub fn forget_meta_file(&mut self, abs: &Path) -> Option<String> {
        let tracked_rel = self.tracked_path_for_meta(abs)?;
        self.meta_attributes.remove(&tracked_rel);
        Some(tracked_rel)
    }

    fn resolve_meta(
        &self,
        abs: &Path,
    ) -> Result<Option<(String, HashMap<String, SerializedProperty>)>> {
        let Some(tracked_rel) = self.tracked_path_for_meta(abs) else {
            return Ok(None);
        };
        let raw = std::fs::read_to_string(abs)
            .with_context(|| format!("read {}", abs.display()))?;
        let attributes = parse_meta_attributes(&raw)
            .with_context(|| format!("parse {}", abs.display()))?;
        Ok(Some((tracked_rel, attributes)))
    }

    /// Maps a `.meta.json` on disk back to the project-relative *tracked*
    /// entry it describes — currently only a paired sibling script, since
    /// that's what the plugin's Applier can resolve. `Foo.meta.json` pairs
    /// with `Foo.luau` / `Foo.server.luau` / `Foo.client.luau` in the
    /// same directory; `init.meta.json` pairs with `init.luau` in its
    /// directory. Non-script instance meta (e.g. `init.meta.json` in a
    /// scriptless folder) returns `None` and the event is dropped — we
    /// can't apply it without a broader instance-path tracker.
    fn tracked_path_for_meta(&self, abs: &Path) -> Option<String> {
        let file_name = abs.file_name().and_then(|s| s.to_str())?;
        let stem = file_name.strip_suffix(".meta.json")?;
        if stem.is_empty() {
            return None;
        }
        let parent = abs.parent()?;
        // Probe each supported script suffix in order. We short-circuit on
        // the first sibling that exists and classifies as a source file.
        let suffixes = [
            "luau",
            "lua",
            "server.luau",
            "server.lua",
            "client.luau",
            "client.lua",
        ];
        for suffix in suffixes {
            let candidate = parent.join(format!("{stem}.{suffix}"));
            if !candidate.is_file() {
                continue;
            }
            let candidate_name = candidate.file_name()?.to_str()?;
            if classify(candidate_name).is_some() {
                return self.relative(&candidate);
            }
        }
        None
    }

    /// Absolute path → project-relative forward-slashed string, WITHOUT the A10
    /// package collapse. Internal: `relative` layers the collapse on top. Remap
    /// discovery needs the raw form because a package dir and its project file
    /// sit above the `$path` prefix (so collapsing them would be a no-op) —
    /// keeping this separate avoids depending on that coincidence.
    pub fn rel_raw(&self, abs: &Path) -> Option<String> {
        let rel = abs.strip_prefix(&self.root).ok()?;
        let mut s = String::with_capacity(rel.as_os_str().len());
        for (i, comp) in rel.components().enumerate() {
            if i > 0 {
                s.push('/');
            }
            s.push_str(comp.as_os_str().to_str()?);
        }
        Some(s)
    }

    /// Converts an absolute path into a project-relative, forward-slashed path,
    /// or `None` if the path is outside the project root. Honored nested-package
    /// `$path` subtrees are collapsed onto the package name here (A10 `wally-1`)
    /// so `tree_fs`/`tree_base`/`tree_studio` and the watcher all key a package
    /// file by the same instance-shaped path.
    pub fn relative(&self, abs: &Path) -> Option<String> {
        let rel = self.canonicalize_mount_case(self.rel_raw(abs)?);
        let rel = self.collapse_package_path(rel);
        Some(map_through_aliases(&rel, self.name_aliases.iter().map(|(k, d)| (d.as_str(), k.as_str()))))
    }

    pub fn move_dir_aliases(&mut self, old_init: &str, new_init: &str) {
        let parent = |p: &str| format!("{}/", p.rsplit_once('/').map_or("", |(d, _)| d));
        let disk = |k: &str| self.name_aliases.get(k).map_or(k, String::as_str).to_owned();
        let (old_dir, new_dir) = (parent(old_init), parent(new_init));
        let (old_disk_dir, new_disk_dir) = (parent(&disk(old_init)), parent(&disk(new_init)));
        let moved: Vec<(String, String, String)> = self
            .tree_fs
            .keys()
            .filter_map(|k| {
                let rest = k.strip_prefix(&old_dir)?;
                let disk_rest = disk(k).strip_prefix(&old_disk_dir)?.to_owned();
                Some((k.clone(), format!("{new_dir}{rest}"), format!("{new_disk_dir}{disk_rest}")))
            })
            .collect();
        for (old_key, new_key, new_disk) in moved {
            self.name_aliases.remove(&old_key);
            if new_key == new_disk {
                self.name_aliases.remove(&new_key);
            } else {
                self.name_aliases.insert(new_key, new_disk);
            }
        }
        if let Err(e) = save_name_aliases(&self.root, &self.name_aliases) {
            tracing::warn!(error = ?e, "could not persist name aliases");
        }
    }

    fn alias_is_live(&self, key: &str) -> bool {
        self.tree_fs.contains_key(key)
            || self.tree_studio.contains_key(key)
            || self.tree_base.contains_key(key)
            || self.pending_applies.contains_key(key)
            || self.fs_removed_pending.contains_key(key)
    }

    fn release_disk_name(&mut self, key: &str, disk: &str) -> bool {
        let folded = disk.to_lowercase();
        let disk_segs: Vec<&str> = folded.split('/').collect();
        let key_segs: Vec<&str> = key.split('/').collect();
        let stale: Vec<String> = self
            .name_aliases
            .iter()
            .filter(|(k, d)| {
                let d = d.to_lowercase();
                let depth = d.split('/').zip(&disk_segs).take_while(|(a, b)| a == *b).count();
                depth > 0
                    && k.split('/').take(depth).ne(key_segs.iter().copied().take(depth))
                    && !self.alias_is_live(k)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &stale {
            self.name_aliases.remove(k);
        }
        !stale.is_empty()
    }

    pub fn pair_escaped_names(&mut self) -> HashSet<String> {
        let studio_only: Vec<String> =
            self.tree_studio.keys().filter(|k| !self.tree_fs.contains_key(*k)).cloned().collect();
        let ide_only: Vec<String> = self
            .tree_fs
            .keys()
            .filter(|k| !self.tree_studio.contains_key(*k) && !self.name_aliases.contains_key(*k))
            .cloned()
            .collect();
        if studio_only.is_empty() || ide_only.is_empty() {
            return HashSet::new();
        }
        let mut fs_prefixes: HashSet<String> = HashSet::new();
        for key in self.tree_fs.keys() {
            let lower = key.to_lowercase();
            let mut end = 0;
            for seg in lower.split('/') {
                end += seg.len();
                fs_prefixes.insert(lower[..end].to_owned());
                end += 1;
            }
        }
        let mut by_lookup: HashMap<String, Vec<&str>> = HashMap::new();
        for d in &ide_only {
            let lower = d.to_lowercase();
            let stripped = lower.split('/').map(strip_collision_suffix).collect::<Vec<_>>().join("/");
            if stripped != lower {
                by_lookup.entry(stripped).or_default().push(d);
            }
            by_lookup.entry(lower).or_default().push(d);
        }
        let mut matches: Vec<(String, String)> = Vec::new();
        for s in &studio_only {
            let portable: Vec<String> = s.split('/').map(portable_segment).collect();
            let Some(found) = by_lookup.get(&portable.join("/").to_lowercase()) else { continue };
            for d in found {
                if escaped_from(&portable, d, &fs_prefixes) && !matches.iter().any(|(ms, md)| ms == s && md == d) {
                    matches.push((s.clone(), (*d).to_owned()));
                }
            }
        }
        let count = |pick: fn(&(String, String)) -> &String, v: &String| matches.iter().filter(|m| pick(m) == v).count();
        let mut ambiguous = HashSet::new();
        let mut paired = false;
        for (s, d) in &matches {
            if count(|m| &m.0, s) != 1 || count(|m| &m.1, d) != 1 {
                ambiguous.insert(s.clone());
                ambiguous.insert(d.clone());
                continue;
            }
            tracing::info!(studio = %s, disk = %d, "paired an escaped disk name with its Studio script");
            for tree in [&mut self.tree_fs, &mut self.tree_base] {
                if let Some(e) = tree.remove(d) {
                    tree.insert(s.clone(), e);
                }
            }
            if let Some(m) = self.meta.remove(d) {
                self.meta.insert(s.clone(), m);
            }
            if let Some(a) = self.meta_attributes.remove(d) {
                self.meta_attributes.insert(s.clone(), a);
            }
            if self.unconfirmed_base.remove(d) {
                self.unconfirmed_base.insert(s.clone());
            }
            self.base_dirty.store(true, Ordering::Release);
            self.name_aliases.insert(s.clone(), d.clone());
            paired = true;
        }
        if paired {
            self.mark_sourcemap_dirty();
            if let Err(e) = save_name_aliases(&self.root, &self.name_aliases) {
                tracing::warn!(error = ?e, "could not persist name aliases");
            }
        }
        ambiguous
    }

    pub fn claim_disk_name(&mut self, key: &str, replacing: Option<&str>) {
        let file = key.rsplit('/').next().unwrap_or(key);
        if classify(file).is_none() || self.name_aliases.contains_key(key) || self.tree_fs.contains_key(key) {
            return;
        }
        let others: Vec<(&str, &str)> = self
            .tree_fs
            .keys()
            .filter(|k| match replacing {
                Some(dir) if dir.ends_with('/') => !k.starts_with(dir),
                Some(old) => k.as_str() != old,
                None => true,
            })
            .filter(|k| k.as_str() != key)
            .map(|k| (k.as_str(), self.name_aliases.get(k).map_or(k.as_str(), String::as_str)))
            .collect();
        let segments: Vec<&str> = key.split('/').collect();
        let mut disk_dirs: Vec<String> = Vec::new();
        for depth in 1..segments.len() {
            let key_dir = segments[..depth].join("/");
            let parent = disk_dirs.last().map_or(String::new(), |p| format!("{p}/"));
            let reused = others.iter().find_map(|(k, d)| {
                let rest = k.strip_prefix(&key_dir)?.strip_prefix('/')?;
                let disk_depth = d.split('/').count() - rest.split('/').count();
                (disk_depth == depth).then(|| d.split('/').take(depth).collect::<Vec<_>>().join("/"))
            });
            let dir = reused.unwrap_or_else(|| {
                let taken: HashSet<String> = others
                    .iter()
                    .filter(|(_, d)| d.split('/').count() > depth)
                    .map(|(_, d)| d.split('/').take(depth).collect::<Vec<_>>().join("/").to_lowercase())
                    .collect();
                let portable = format!("{parent}{}", portable_segment(segments[depth - 1]));
                if !taken.contains(&portable.to_lowercase()) {
                    return portable;
                }
                (1..)
                    .map(|i| format!("{portable}_{i}"))
                    .find(|c| !taken.contains(&c.to_lowercase()))
                    .unwrap_or(portable)
            });
            disk_dirs.push(dir);
        }
        let prefix = disk_dirs.last().map_or(String::new(), |p| format!("{p}/"));
        let portable = format!("{prefix}{}", portable_segment(file));
        let taken: HashSet<String> = others.iter().map(|(_, d)| d.to_lowercase()).collect();
        let mut candidate = portable.clone();
        if taken.contains(&candidate.to_lowercase()) {
            let (dir, file) = portable.rsplit_once('/').unwrap_or(("", portable.as_str()));
            let stem = classify(file).map_or(file.len(), |(name, _)| name.len());
            let (stem, suffix) = file.split_at(stem);
            let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
            candidate = (1..)
                .map(|i| format!("{prefix}{stem}_{i}{suffix}"))
                .find(|c| !taken.contains(&c.to_lowercase()))
                .unwrap_or(portable);
        }
        let released = self.release_disk_name(key, &candidate);
        if candidate == key {
            if released && let Err(e) = save_name_aliases(&self.root, &self.name_aliases) {
                tracing::warn!(error = ?e, "could not persist name aliases");
            }
            return;
        }
        tracing::warn!(key = %key, disk = %candidate, "studio name is not a portable or unique file name; writing it under an escaped name");
        self.name_aliases.insert(key.to_owned(), candidate);
        if let Err(e) = save_name_aliases(&self.root, &self.name_aliases) {
            tracing::warn!(error = ?e, "could not persist name aliases");
        }
    }

    /// Rewrites a raw project-relative path's mount prefix to the casing
    /// `default.project.json` declares, leaving every deeper segment untouched.
    ///
    /// Windows and macOS filesystems are case-preserving but case-insensitive,
    /// so the same physical directory reaches us spelled two ways: the boot scan
    /// walks `root.join($path)` and therefore yields the *project's* casing,
    /// while every watcher event carries the *disk's*. Keying `tree_fs` by both
    /// meant one file occupied two slots, and the lookups that must find an
    /// existing entry silently missed — a delete of a boot-scanned file was
    /// dropped as "removal of untracked path", so it never reached Studio and
    /// never left `sourcemap.json`. `is_under_mapping` already folds case for
    /// the same reason; this makes the key itself canonical so every consumer
    /// agrees without each having to fold on its own.
    ///
    /// Only the prefix is normalized: `filePaths` in the sourcemap and every
    /// disk write below the mount need the real on-disk casing.
    fn canonicalize_mount_case(&self, rel: String) -> String {
        // Longest match wins, not first. `path_mappings()` yields DFS/BTreeMap
        // order, so a shallower mount (`src`) is seen before a deeper one
        // (`src/Shared`) that also matches — taking the first would apply the
        // wrong mount's casing and leave one physical file under two keys,
        // which is the exact defect this function exists to prevent.
        let mut best: Option<&str> = None;
        let mounts: Vec<String> = self
            .project
            .path_mappings()
            .into_iter()
            .map(|(_, dir)| dir.to_string_lossy().replace('\\', "/"))
            .collect();
        for dir in &mounts {
            let dir = dir.trim_end_matches('/');
            if dir.is_empty() || dir == "." {
                continue;
            }
            // The separator check also guarantees `dir.len()` is a char
            // boundary — `/` is ASCII, never a UTF-8 continuation byte — and
            // keeps a mount `src` from claiming a sibling `srcextra`.
            let matches = rel.eq_ignore_ascii_case(dir)
                || (rel.len() > dir.len()
                    && rel.as_bytes()[dir.len()] == b'/'
                    && rel[..dir.len()].eq_ignore_ascii_case(dir));
            if matches && best.is_none_or(|b| dir.len() > b.len()) {
                best = Some(dir);
            }
        }
        match best {
            Some(dir) if rel.len() > dir.len() => format!("{dir}{}", &rel[dir.len()..]),
            Some(dir) => dir.to_owned(),
            None => rel,
        }
    }

    /// Disk→instance half of a `PackageRemap`: rewrites a raw project-relative
    /// path so a package's `$path` subtree maps onto the package name. Identity
    /// for any path outside every honored package (i.e. every path when there
    /// are no Wally packages).
    fn collapse_package_path(&self, rel: String) -> String {
        for remap in &self.package_remaps {
            if rel == remap.fs_prefix {
                return remap.instance_prefix.clone();
            }
            if let Some(sub) = strip_dir_prefix(&rel, &remap.fs_prefix) {
                return format!("{}/{sub}", remap.instance_prefix);
            }
        }
        rel
    }

    /// Instance→disk inverse of `relative`'s collapse: a tree key re-homed onto
    /// a package name is rewritten back to the real on-disk path (re-inserting
    /// the `$path`/`src` segment) so writes and deletes land on the actual file
    /// (A10 `wally-1`). Identity for non-package keys, so every existing write
    /// path is byte-for-byte unchanged.
    pub fn fs_rel_for(&self, key: &str) -> String {
        fs_rel_with(
            &self.package_remaps,
            &map_through_aliases(key, self.name_aliases.iter().map(|(k, d)| (k.as_str(), d.as_str()))),
        )
    }

    pub fn is_under_mapping(&self, rel: &str) -> bool {
        // Case-insensitive: Windows and macOS filesystems are case-preserving
        // but case-insensitive. If `default.project.json` declares `"src"` and
        // the disk directory is actually `Src/` (e.g. user renamed it via
        // explorer, or git checked out a branch with different casing), the
        // file lives at the same physical location but the literal string
        // comparison would drop it. Linux is case-sensitive so distinct dirs
        // `src` and `Src` could exist — but no real project does that, and
        // accepting both is the friendlier failure mode.
        let rel_lower = rel.to_ascii_lowercase();
        self.project.path_mappings().iter().any(|(_, dir)| {
            let dir_lower = dir
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            rel_lower == dir_lower || rel_lower.starts_with(&format!("{dir_lower}/"))
        })
    }

    pub fn rekey_unconfirmed(&mut self, old_prefix: &str, new_prefix: &str) {
        let moved: Vec<String> = self.unconfirmed_base.iter().filter(|k| k.starts_with(old_prefix)).cloned().collect();
        for key in moved {
            self.unconfirmed_base.remove(&key);
            self.unconfirmed_base.insert(format!("{new_prefix}{}", &key[old_prefix.len()..]));
        }
    }

    pub fn base_confirmed(&self, path: &str) -> bool {
        !self.unconfirmed_base.contains(path)
            || self.tree_studio.get(path).zip(self.tree_base.get(path)).is_some_and(|(s, b)| s.sha256 == b.sha256)
    }

    /// Signals the background writer that the tracked file set changed shape
    /// (M1). Cheap and best-effort: a full/closed channel just means a rewrite
    /// is already scheduled or the daemon is shutting down. Callers already
    /// holding the write lock invoke this for free; a content-only edit must
    /// NOT call it — the writer's signature guard would skip the rewrite anyway,
    /// but keeping the trigger structural avoids waking it needlessly.
    pub fn mark_sourcemap_dirty(&self) {
        if let Some(tx) = &self.sourcemap_tx {
            let _ = tx.send(());
        }
    }

    /// Convenience accessor: meta for `path`, or a sensible default if the
    /// file has never been on disk (delete-vs-edit resolution, for instance).
    pub fn meta_for(&self, path: &str) -> FileMeta {
        self.meta
            .get(path)
            .copied()
            .unwrap_or_else(FileMeta::default_for_new_file)
    }
}

/// Strips a UTF-8 BOM and collapses CRLF to LF, recording what was there so
/// we can round-trip when writing back.
pub fn normalize_from_disk(raw: &str) -> (String, FileMeta) {
    let (body, has_bom) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => (rest, true),
        None => (raw, false),
    };
    let line_ending = if body.contains("\r\n") {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };
    let content = match line_ending {
        LineEnding::Crlf => body.replace("\r\n", "\n"),
        LineEnding::Lf => body.to_owned(),
    };
    (
        content,
        FileMeta {
            line_ending,
            has_bom,
        },
    )
}

/// Inverse of `normalize_from_disk`: re-applies BOM + the file's original line
/// ending flavor to canonical (LF, no BOM) content.
pub fn encode_for_disk(canonical: &str, meta: FileMeta) -> String {
    let body = match meta.line_ending {
        LineEnding::Crlf => canonical.replace('\n', "\r\n"),
        LineEnding::Lf => canonical.to_owned(),
    };
    if meta.has_bom {
        let mut out = String::with_capacity(body.len() + 3);
        out.push('\u{feff}');
        out.push_str(&body);
        out
    } else {
        body
    }
}

pub fn encode_preserving_line_endings(previous_raw: &str, canonical: &str, meta: FileMeta) -> String {
    let previous = previous_raw.strip_prefix('\u{feff}').unwrap_or(previous_raw);
    let previous_lines: Vec<&str> = previous.split_inclusive('\n').collect();
    let ending_of = |line: &str| -> &'static str {
        if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        }
    };
    let previous_canonical: String = previous_lines
        .iter()
        .map(|line| match ending_of(line) {
            "\r\n" => format!("{}\n", &line[..line.len() - 2]),
            _ => (*line).to_owned(),
        })
        .collect();
    let new_lines: Vec<&str> = canonical.split_inclusive('\n').collect();
    let default_ending = match meta.line_ending {
        LineEnding::Crlf => "\r\n",
        LineEnding::Lf => "\n",
    };
    let mut endings: Vec<&str> = vec![default_ending; new_lines.len()];
    let diff = similar::TextDiff::from_lines(previous_canonical.as_str(), canonical);
    for op in diff.ops() {
        let (old_start, old_len, new_start, new_len) = match *op {
            similar::DiffOp::Equal { old_index, new_index, len } => (old_index, len, new_index, len),
            similar::DiffOp::Replace { old_index, old_len, new_index, new_len } => (old_index, old_len, new_index, new_len),
            _ => continue,
        };
        for k in 0..old_len.min(new_len) {
            let ending = ending_of(previous_lines[old_start + k]);
            if !ending.is_empty() {
                endings[new_start + k] = ending;
            }
        }
    }
    let mut out = String::with_capacity(canonical.len() + new_lines.len() + 3);
    if meta.has_bom {
        out.push('\u{feff}');
    }
    for (line, ending) in new_lines.iter().zip(endings) {
        match line.strip_suffix('\n') {
            Some(text) => {
                out.push_str(text);
                out.push_str(ending);
            }
            None => out.push_str(line),
        }
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Returns the tail of `s` strictly below `prefix` (i.e. after `prefix/`), or
/// `None` when `s` equals `prefix` or is unrelated. The trailing-slash check
/// keeps a `PackageRemap` for `foo` from matching a sibling `foobar`.
/// Free-standing form of `ProjectState::fs_rel_for` — a tree key (instance
/// path) rewritten back to its real on-disk path. Split out so `sourcemap`,
/// which is pure over `(project, tree, remaps)` and holds no `ProjectState`,
/// applies the exact same inverse rather than reimplementing it.
#[must_use]
pub fn fs_rel_with(remaps: &[PackageRemap], key: &str) -> String {
    for remap in remaps {
        if key == remap.instance_prefix {
            return remap.fs_prefix.clone();
        }
        if let Some(sub) = strip_dir_prefix(key, &remap.instance_prefix) {
            return format!("{}/{sub}", remap.fs_prefix);
        }
    }
    key.to_owned()
}

fn strip_dir_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.strip_prefix(prefix)?.strip_prefix('/')
}

/// Returns true for files ending in `.meta.json` (case-sensitive, matches
/// what `syncback.rs` writes). Used by FS event routing to split the
/// meta-attributes path from the source-file path.
/// Resolves a project-relative path to an absolute `PathBuf` under `root`,
/// rejecting any attempt to escape the project sandbox. Accepts only
/// `Normal` (filename) and `CurDir` (`.`) components — absolute paths,
/// parent-dir traversals (`..`), Windows prefix components, and embedded
/// NUL bytes are all rejected.
///
/// This is the single chokepoint every client-supplied `path` must go
/// through before it reaches `std::fs`. A malicious or buggy client
/// sending `../../etc/passwd` gets a hard error here instead of having
/// the daemon happily write outside the project tree.
pub fn resolve_inside(root: &Path, rel: &str) -> Result<PathBuf> {
    use std::path::Component;
    if rel.as_bytes().contains(&0) {
        anyhow::bail!("rejected path with NUL byte: {rel:?}");
    }
    if rel.is_empty() {
        anyhow::bail!("rejected empty path");
    }
    let requested = PathBuf::from(rel);
    let mut out = root.to_path_buf();
    for component in requested.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                anyhow::bail!("rejected traversal (..) in path: {rel}");
            }
            Component::RootDir => {
                anyhow::bail!("rejected absolute path: {rel}");
            }
            Component::Prefix(_) => {
                anyhow::bail!("rejected Windows prefix in path: {rel}");
            }
        }
    }
    // Defensive: `root.join(…)` with only Normal/CurDir components should
    // already stay inside `root`, but a canonicalized check catches
    // symlinks inside the tree that point elsewhere. We can't canonicalize
    // `out` because it may not exist yet (writes create new files), so we
    // only canonicalize root and assert `out`'s ancestor chain includes
    // it. `strip_prefix` is the cheap way to assert containment.
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalize root {}", root.display()))?;
    let check_base = canonical_root.clone();
    // For the target, walk up to the first existing ancestor and
    // canonicalize that — catches any symlink shenanigans anywhere along
    // the chain while tolerating not-yet-created leaves.
    let mut existing = out.as_path();
    loop {
        if existing.exists() {
            break;
        }
        match existing.parent() {
            Some(p) if p != existing => existing = p,
            _ => break,
        }
    }
    if existing.as_os_str().is_empty() {
        return Ok(out);
    }
    let canonical_existing = std::fs::canonicalize(existing)
        .with_context(|| format!("canonicalize {}", existing.display()))?;
    if canonical_existing.strip_prefix(&check_base).is_err() {
        anyhow::bail!(
            "resolved path {} escapes project root {}",
            canonical_existing.display(),
            canonical_root.display()
        );
    }
    Ok(out)
}

pub fn is_meta_file(abs: &Path) -> bool {
    abs.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.ends_with(".meta.json"))
}

/// Extracts the `attributes` block from a `.meta.json` body. Missing blocks
/// parse as empty — an instance with no attributes is indistinguishable
/// from "user removed the `attributes` key", which is the behavior we
/// want: both cases should apply as `SetAttribute(name, nil)` for any
/// previously-known attribute.
pub fn parse_meta_attributes(body: &str) -> Result<HashMap<String, SerializedProperty>> {
    #[derive(serde::Deserialize)]
    struct PartialMeta {
        #[serde(default)]
        attributes: Option<HashMap<String, SerializedProperty>>,
    }
    let parsed: PartialMeta = serde_json::from_str(body).context("meta.json deserialize")?;
    Ok(parsed.attributes.unwrap_or_default())
}

fn portable_segment(segment: &str) -> String {
    let rest = segment.trim_start_matches('.');
    let clean = crate::syncback::sanitize_name(rest);
    if rest.is_empty() || clean == rest {
        segment.to_owned()
    } else {
        format!("{}{clean}", &segment[..segment.len() - rest.len()])
    }
}

fn strip_collision_suffix(segment: &str) -> String {
    let (stem, ext) = match classify(segment) {
        Some((name, _)) => segment.split_at(name.len()),
        None => (segment, ""),
    };
    match stem.rsplit_once('_') {
        Some((base, n)) if !base.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => format!("{base}{ext}"),
        _ => segment.to_owned(),
    }
}

fn escaped_from(portable: &[String], disk: &str, fs_prefixes: &HashSet<String>) -> bool {
    let disk_segs: Vec<&str> = disk.split('/').collect();
    if disk_segs.len() != portable.len() {
        return false;
    }
    let mut prefix = String::new();
    for (p, d) in portable.iter().zip(&disk_segs) {
        let wanted = format!("{prefix}{}", p.to_lowercase());
        let lower = d.to_lowercase();
        let stripped = strip_collision_suffix(&lower);
        let ok = *d == p.as_str() || (stripped != lower && stripped == p.to_lowercase() && fs_prefixes.contains(&wanted));
        if !ok {
            return false;
        }
        prefix = format!("{prefix}{}/", d.to_lowercase());
    }
    true
}

const NAME_ALIASES_FILE: &str = ".yeet/name-aliases.json";

pub fn map_through_aliases<'a>(path: &str, pairs: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let segs: Vec<&str> = path.split('/').collect();
    let mut best: Option<(usize, &str)> = None;
    for (from, to) in pairs {
        let from_segs: Vec<&str> = from.split('/').collect();
        if from_segs.len() != to.split('/').count() {
            continue;
        }
        let depth = from_segs.iter().zip(&segs).take_while(|(a, b)| a == b).count();
        let usable = if depth == from_segs.len() { depth == segs.len() } else { depth > 0 };
        if usable && best.is_none_or(|(d, _)| depth > d) {
            best = Some((depth, to));
        }
    }
    match best {
        Some((depth, to)) => to.split('/').take(depth).chain(segs[depth..].iter().copied()).collect::<Vec<_>>().join("/"),
        None => path.to_owned(),
    }
}

fn load_name_aliases(root: &Path) -> BTreeMap<String, String> {
    let path = root.join(NAME_ALIASES_FILE);
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        let aside = path.with_extension("json.corrupt");
        tracing::warn!(error = %e, aside = %aside.display(), "name aliases unreadable; set aside and starting empty");
        let _ = std::fs::rename(&path, &aside);
        BTreeMap::new()
    })
}

fn save_name_aliases(root: &Path, aliases: &BTreeMap<String, String>) -> Result<()> {
    write_json_atomic(root, NAME_ALIASES_FILE, aliases)
}

fn write_json_atomic(root: &Path, rel: &str, value: &impl serde::Serialize) -> Result<()> {
    let path = root.join(rel);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
}

const UNCONFIRMED_BASE_FILE: &str = ".yeet/unconfirmed-base.json";

pub fn save_unconfirmed_base(root: &Path, keys: &HashSet<String>) -> Result<()> {
    write_json_atomic(root, UNCONFIRMED_BASE_FILE, &keys.iter().collect::<std::collections::BTreeSet<_>>())
}

pub fn persist_base_files(root: &Path, base_bytes: &[u8], unconfirmed: &HashSet<String>) -> Result<()> {
    let mut widened = load_unconfirmed_base(root).unwrap_or_default();
    widened.extend(unconfirmed.iter().cloned());
    save_unconfirmed_base(root, &widened)?;
    tree::write_base_tree_bytes(root, base_bytes)?;
    save_unconfirmed_base(root, unconfirmed)
}

fn load_unconfirmed_base(root: &Path) -> Option<HashSet<String>> {
    match std::fs::read(root.join(UNCONFIRMED_BASE_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(error = %e, "unconfirmed base unreadable; treating every base entry as unconfirmed");
            None
        }
        Ok(bytes) => serde_json::from_slice(&bytes)
            .inspect_err(|e| tracing::warn!(error = %e, "unconfirmed base unreadable; treating every base entry as unconfirmed"))
            .ok(),
    }
}

/// Writes `id` to `<root>/.yeet/session.json`. Failure is non-fatal — the
/// session id only matters for the current daemon process; the file is a
/// breadcrumb for `rg` debugging and tooling that wants to verify a
/// reconnect attached to the right backend.
fn persist_session_id(root: &Path, id: &str) -> Result<()> {
    let path = root.join(SESSION_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    }
    let body = format!("{{\"session_id\":\"{id}\"}}\n");
    std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_before_the_base_tree_write_never_leaves_fewer_keys_unconfirmed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let before: HashSet<String> = ["src/A.luau".to_owned(), "src/B.luau".to_owned()].into();
        save_unconfirmed_base(root, &before).expect("seed set");
        std::fs::create_dir_all(root.join(".yeet/base-tree.msgpack.tmp/blocker")).expect("block the base write");
        let after: HashSet<String> = ["src/B.luau".to_owned(), "src/C.luau".to_owned()].into();
        assert!(persist_base_files(root, b"base", &after).is_err());
        let on_disk = load_unconfirmed_base(root).expect("set readable");
        assert!(on_disk.is_superset(&before) && on_disk.is_superset(&after), "{on_disk:?}");
    }

    #[test]
    fn outbox_holds_frames_for_a_detached_session_until_it_falls_too_far_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let mut state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let ping = |seq| Arc::new(ServerMsg::Pong { seq });

        let (live, live_cursor) = state.open_plugin_session();
        let (away, _) = state.open_plugin_session();
        state.detach_plugin_session(&away);
        for seq in 0..10 {
            state.publish(None, ping(seq));
            live_cursor.store(state.outbox_seq, Ordering::Release);
        }
        assert_eq!(state.outbox.len(), 10, "frames the detached session has not seen are kept");
        assert_eq!(state.frames_after(0, &away).0.len(), 10);

        state.end_plugin_session(&away);
        assert!(state.outbox.is_empty(), "nothing is kept once every session has seen it");

        let (away, _) = state.open_plugin_session();
        state.detach_plugin_session(&away);
        for seq in 0..(MAX_PENDING_DELTAS as u64 + 5) {
            state.publish(Some(live.clone()), ping(seq));
            live_cursor.store(state.outbox_seq, Ordering::Release);
        }
        assert!(state.resume_plugin_session(&away).is_none(), "an overflowed session must re-bootstrap");
        assert!(state.resume_plugin_session(&live).is_some());
        assert!(state.frames_after(0, &live).0.is_empty(), "a session never gets its own frames");
    }

    #[test]
    fn an_attached_session_that_stops_reading_is_evicted_instead_of_growing_the_outbox() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let mut state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let ping = |seq| Arc::new(ServerMsg::Pong { seq });

        let (stalled, _) = state.open_plugin_session();
        let evicted = state.eviction_signal(&stalled).expect("signal");
        let (healthy, healthy_cursor) = state.open_plugin_session();
        for seq in 0..(MAX_ATTACHED_LAG as u64 + 5) {
            state.publish(None, ping(seq));
            healthy_cursor.store(state.outbox_seq, Ordering::Release);
        }
        assert!(state.outbox.len() <= MAX_ATTACHED_LAG, "outbox grew to {}", state.outbox.len());
        assert!(state.resume_plugin_session(&stalled).is_none(), "an evicted session must re-bootstrap");
        assert!(state.resume_plugin_session(&healthy).is_some());
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("rt");
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(100), evicted.notified())
                .await
                .expect("the stalled session's loop is told to close");
        });
    }

    #[test]
    fn claim_disk_name_escapes_unportable_and_case_colliding_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/Data.luau"), "return 1\n").expect("write Data");
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let mut state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");

        for key in ["src/data.luau", "src/CON.server.luau", "src/Left\\Right.luau", "src/Gun: AK47.luau", "src/.pesde/Ok.luau", "src/Plain.luau", "src/Data.luau"] {
            state.claim_disk_name(key, None);
        }
        let expected: BTreeMap<String, String> = [
            ("src/data.luau", "src/data_1.luau"),
            ("src/CON.server.luau", "src/_CON.server.luau"),
            ("src/Left\\Right.luau", "src/Left_Right.luau"),
            ("src/Gun: AK47.luau", "src/Gun_ AK47.luau"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(state.name_aliases, expected);
        assert_eq!(state.fs_rel_for("src/data.luau"), "src/data_1.luau");
        assert_eq!(state.relative(&root.join("src/data_1.luau")).as_deref(), Some("src/data.luau"));
        assert_eq!(load_name_aliases(root), expected);

        state.name_aliases.clear();
        state.claim_disk_name("src/data.luau", Some("src/Data.luau"));
        assert!(state.name_aliases.is_empty(), "a case-only rename must keep the plain name");
    }

    #[test]
    fn studio_folders_get_one_portable_disk_dir_each_and_their_aliases_follow_renames_and_deletes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src/Data")).expect("mkdir src/Data");
        std::fs::write(root.join("src/Data/A.luau"), "return 1\n").expect("write A");
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let mut state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        let track = |state: &mut ProjectState, key: &str| {
            state.tree_fs.insert(key.to_owned(), state.tree_fs["src/Data/A.luau"].clone());
        };
        let claim = |state: &mut ProjectState, key: &str, replacing: Option<&str>| {
            state.claim_disk_name(key, replacing);
            state.fs_rel_for(key)
        };

        assert_eq!(claim(&mut state, "src/data/B.luau", None), "src/data_1/B.luau");
        track(&mut state, "src/data/B.luau");
        assert_eq!(claim(&mut state, "src/data/C.luau", None), "src/data_1/C.luau");
        assert_eq!(claim(&mut state, "src/Data/D.luau", None), "src/Data/D.luau");
        assert_eq!(claim(&mut state, "src/data/init.luau", Some("src/Data/")), "src/data_1/init.luau");
        assert_eq!(claim(&mut state, "src/DATA/init.luau", Some("src/Data/")), "src/DATA/init.luau");

        assert_eq!(claim(&mut state, "src/CON/A.luau", None), "src/_CON/A.luau");
        track(&mut state, "src/CON/A.luau");
        assert_eq!(claim(&mut state, "src/CON/B.luau", None), "src/_CON/B.luau");

        state.tree_fs.insert("src/Kit/init.luau".to_owned(), state.tree_fs["src/Data/A.luau"].clone());
        track(&mut state, "src/Kit/Child.luau");
        assert_eq!(claim(&mut state, "src/AUX/init.luau", Some("src/Kit/")), "src/_AUX/init.luau");
        state.move_dir_aliases("src/Kit/init.luau", "src/AUX/init.luau");
        assert_eq!(state.fs_rel_for("src/AUX/Child.luau"), "src/_AUX/Child.luau");
        assert_eq!(state.relative(&root.join("src/_AUX/Child.luau")).as_deref(), Some("src/AUX/Child.luau"));

        state.tree_fs.remove("src/CON/A.luau");
        assert_eq!(state.relative(&root.join("src/_CON/A.luau")).as_deref(), Some("src/CON/A.luau"), "a gone key keeps its alias for when the file comes back");
        assert_eq!(claim(&mut state, "src/_CON/A.luau", None), "src/_CON/A.luau");
        assert!(!state.name_aliases.contains_key("src/CON/A.luau"), "a new owner of the disk name releases the old alias");
        assert!(!load_name_aliases(root).contains_key("src/CON/A.luau"), "the release is persisted");
        assert_eq!(state.relative(&root.join("src/_CON/A.luau")).as_deref(), Some("src/_CON/A.luau"));
        assert!(state.name_aliases.contains_key("src/data/B.luau"), "a live key keeps its alias");
    }

    #[test]
    fn a_corrupt_alias_file_is_set_aside_not_silently_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join(".yeet")).expect("mkdir .yeet");
        std::fs::write(root.join(NAME_ALIASES_FILE), "{ \"src/CON.luau\": ").expect("write aliases");
        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let mut state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");
        state.claim_disk_name("src/AUX.luau", None);
        let kept = std::fs::read_to_string(root.join(".yeet/name-aliases.json.corrupt")).expect("corrupt file kept");
        assert_eq!(kept, "{ \"src/CON.luau\": ");
        assert!(load_name_aliases(root).contains_key("src/AUX.luau"));
    }

    #[test]
    fn encode_preserving_line_endings_keeps_untouched_lines() {
        let crlf = FileMeta { line_ending: LineEnding::Crlf, has_bom: false };
        let lf = FileMeta { line_ending: LineEnding::Lf, has_bom: true };
        let previous = "local a = 1\r\nlocal b = 2\nreturn a + b\r\n";
        assert_eq!(
            encode_preserving_line_endings(previous, "local a = 10\nlocal b = 2\nlocal c = 3\nreturn a + b\n", crlf),
            "local a = 10\r\nlocal b = 2\nlocal c = 3\r\nreturn a + b\r\n"
        );
        assert_eq!(encode_preserving_line_endings("\u{feff}x\n", "y\nz", lf), "\u{feff}y\nz");
        assert_eq!(encode_preserving_line_endings("", "a\nb\n", crlf), "a\r\nb\r\n");
    }

    #[test]
    fn bootstrap_survives_a_corrupt_base_tree_and_a_non_utf8_script() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join(".yeet")).expect("mkdir .yeet");
        std::fs::write(root.join("src/Good.luau"), "return 1\n").expect("write good");
        std::fs::write(root.join("src/Latin1.luau"), b"-- caf\xe9\n").expect("write latin1");
        std::fs::write(root.join(".yeet/base-tree.msgpack"), b"\x00garbage").expect("write base");

        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");

        assert!(root.join(".yeet/base-tree.msgpack.corrupt").exists());
        assert!(state.tree_base.contains_key("src/Good.luau"));
        assert!(!state.tree_fs.contains_key("src/Latin1.luau"));
        assert!(state.unreadable_files.contains_key("src/Latin1.luau"));
    }

    /// On Windows / macOS the on-disk mount directory may be spelled `Src/`
    /// while `default.project.json` declares `"src"` — a rename in Explorer or a
    /// branch checkout is enough. The boot scan walks `root.join("src")`, so its
    /// keys carry the *project's* casing; every watcher event arrives with the
    /// *disk's*. Without canonicalization the same physical file gets two
    /// different keys, and the lookups that must find an existing entry —
    /// notably the `FileEvent::Removed` handler's `tree_fs.get(&rel)` — miss:
    /// the delete is dropped as "removal of untracked path", never reaches
    /// Studio, and never leaves `sourcemap.json`.
    #[test]
    fn relative_canonicalizes_mount_casing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src/shared"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("Src/shared")).expect("mkdir Src/shared");
        std::fs::write(root.join("Src/shared/Config.luau"), "return {}\n").expect("write");

        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");

        assert_eq!(
            state.relative(&root.join("Src/shared/Config.luau")).as_deref(),
            Some("src/shared/Config.luau"),
            "a disk-cased path must key by the project's declared mount casing"
        );
        assert_eq!(
            state.relative(&root.join("src/shared/Config.luau")).as_deref(),
            Some("src/shared/Config.luau"),
            "the project-cased path must be unchanged"
        );
        assert!(
            state.tree_fs.contains_key("src/shared/Config.luau"),
            "the scanned tree must use the same canonical key the watcher will produce"
        );
        assert_eq!(
            state.tree_fs.len(),
            1,
            "one physical file must never occupy two keys"
        );
    }

    /// Canonicalization must not rewrite a path that merely shares a prefix with
    /// a mount, and must leave everything below the mount byte-for-byte alone —
    /// `filePaths` and disk writes depend on the real casing of those segments.
    #[test]
    fn relative_preserves_casing_below_and_outside_mounts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"ReplicatedStorage":{"$path":"src"}}}"#,
        )
        .expect("write project");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");

        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");

        assert_eq!(
            state.relative(&root.join("SRC/Deep/MixedCase.luau")).as_deref(),
            Some("src/Deep/MixedCase.luau"),
            "only the mount prefix is canonicalized; deeper segments keep disk casing"
        );
        assert_eq!(
            state.relative(&root.join("srcextra/Foo.luau")).as_deref(),
            Some("srcextra/Foo.luau"),
            "a sibling sharing the mount's prefix must not be rewritten"
        );
    }

    // ─── A10 (wally-1): honor nested `default.project.json` ───────────────────

    /// A Wally package ships a `default.project.json` inside its folder
    /// (`{name, tree:{$path:"src"}}`) so Rojo mounts `<pkg>/src` AS the package
    /// ModuleScript. Before A10 the daemon walked the directory blindly, so
    /// `.../foo/src/init.lua` made `src` the module and `foo` a bare Folder —
    /// the Wally shim's `require(...["foo"])` then hit a Folder at runtime. The
    /// scan must collapse the `$path` segment: `.../foo/src/init.lua` becomes
    /// the module keyed at `.../foo/init.lua` (so the plugin's init-promotion
    /// makes `foo` the ModuleScript) and `.../foo/src/Helper.lua` becomes its
    /// child `.../foo/Helper.lua`.
    #[test]
    fn nested_wally_package_collapses_src_onto_package_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join("default.project.json"),
            r#"{"name":"T","tree":{"Packages":{"$path":"Packages"}}}"#,
        )
        .expect("write root project");
        let pkg = root.join("Packages/_Index/foo@1.0.0/foo");
        std::fs::create_dir_all(pkg.join("src")).expect("mkdir pkg/src");
        std::fs::write(
            pkg.join("default.project.json"),
            r#"{"name":"foo","tree":{"$path":"src"}}"#,
        )
        .expect("write nested project");
        std::fs::write(pkg.join("src/init.lua"), "return {}\n").expect("write init");
        std::fs::write(pkg.join("src/Helper.lua"), "return 1\n").expect("write helper");

        let project = Project::load(&root.join("default.project.json")).expect("load project");
        let state = ProjectState::bootstrap(root, project, false, false).expect("bootstrap");

        let module = "Packages/_Index/foo@1.0.0/foo/init.lua";
        let child = "Packages/_Index/foo@1.0.0/foo/Helper.lua";
        assert_eq!(
            state.tree_fs.get(module).map(|e| e.content.as_str()),
            Some("return {}\n"),
            "package module must key at <pkg>/init.lua (foo is the ModuleScript)"
        );
        assert_eq!(
            state.tree_fs.get(child).map(|e| e.content.as_str()),
            Some("return 1\n"),
            "sibling under src becomes a child of the package module"
        );
        assert!(
            !state
                .tree_fs
                .contains_key("Packages/_Index/foo@1.0.0/foo/src/init.lua"),
            "the `src` segment must be elided (foo must NOT stay a Folder with a child `src`)"
        );
        assert!(
            !state
                .tree_fs
                .contains_key("Packages/_Index/foo@1.0.0/foo/src/Helper.lua"),
            "no source file may keep the `src` segment once the package is honored"
        );
        // The collapse must be reversible so the daemon still writes to the real
        // on-disk file (`.../foo/src/init.lua`) if it ever pushes to this path.
        assert_eq!(
            state.fs_rel_for(module),
            "Packages/_Index/foo@1.0.0/foo/src/init.lua"
        );
        assert_eq!(
            state.fs_rel_for(child),
            "Packages/_Index/foo@1.0.0/foo/src/Helper.lua"
        );
        // A non-package path must pass through `fs_rel_for` unchanged.
        assert_eq!(state.fs_rel_for("src/Main.luau"), "src/Main.luau");
    }

    #[test]
    fn roundtrip_lf_no_bom() {
        let raw = "local x = 1\nlocal y = 2\n";
        let (content, meta) = normalize_from_disk(raw);
        assert_eq!(content, raw);
        assert_eq!(meta.line_ending, LineEnding::Lf);
        assert!(!meta.has_bom);
        assert_eq!(encode_for_disk(&content, meta), raw);
    }

    #[test]
    fn roundtrip_crlf_with_bom() {
        let raw = "\u{feff}local x = 1\r\nlocal y = 2\r\n";
        let (content, meta) = normalize_from_disk(raw);
        assert_eq!(content, "local x = 1\nlocal y = 2\n");
        assert_eq!(meta.line_ending, LineEnding::Crlf);
        assert!(meta.has_bom);
        assert_eq!(encode_for_disk(&content, meta), raw);
    }

    #[test]
    fn roundtrip_crlf_no_bom() {
        let raw = "a\r\nb";
        let (content, meta) = normalize_from_disk(raw);
        assert_eq!(content, "a\nb");
        assert_eq!(meta.line_ending, LineEnding::Crlf);
        assert!(!meta.has_bom);
        assert_eq!(encode_for_disk(&content, meta), raw);
    }

    #[test]
    fn is_meta_file_matches_suffix() {
        assert!(is_meta_file(Path::new("src/Foo.meta.json")));
        assert!(is_meta_file(Path::new("init.meta.json")));
        assert!(!is_meta_file(Path::new("Foo.luau")));
        assert!(!is_meta_file(Path::new("notes.json")));
    }

    #[test]
    fn parse_meta_attributes_picks_only_attributes_block() {
        let body = r#"{
            "className": "ModuleScript",
            "properties": { "Name": { "type": "string", "value": "Hi" } },
            "attributes": {
                "MyTag": { "type": "string", "value": "hello" },
                "Count": { "type": "number", "value": 42 }
            }
        }"#;
        let attrs = parse_meta_attributes(body).expect("parse");
        assert_eq!(attrs.len(), 2);
        match attrs.get("MyTag").expect("tag present") {
            SerializedProperty::String(s) => assert_eq!(s, "hello"),
            other => panic!("expected string, got {other:?}"),
        }
    }

    #[test]
    fn parse_meta_attributes_handles_missing_block() {
        let body = r#"{"className":"Folder"}"#;
        let attrs = parse_meta_attributes(body).expect("parse");
        assert!(attrs.is_empty());
    }

    // ─── resolve_inside: path traversal & sandbox guard ───────────────────

    fn make_sandbox() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn resolve_inside_accepts_simple_relative() {
        let sandbox = make_sandbox();
        let resolved = resolve_inside(sandbox.path(), "src/Foo.luau").expect("ok");
        assert!(resolved.starts_with(sandbox.path()));
        assert!(resolved.ends_with("src/Foo.luau") || resolved.ends_with("src\\Foo.luau"));
    }

    #[test]
    fn resolve_inside_accepts_curdir() {
        let sandbox = make_sandbox();
        let resolved = resolve_inside(sandbox.path(), "./a/b").expect("ok");
        assert!(resolved.starts_with(sandbox.path()));
    }

    #[test]
    fn resolve_inside_rejects_parent_traversal_simple() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "../etc/passwd").is_err());
    }

    #[test]
    fn resolve_inside_rejects_parent_traversal_nested() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "a/../../b").is_err());
    }

    #[test]
    fn resolve_inside_rejects_parent_only() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "..").is_err());
    }

    #[test]
    fn resolve_inside_rejects_nul_byte() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "a\0b").is_err());
    }

    #[test]
    fn resolve_inside_rejects_empty() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_absolute_unix() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "/etc/passwd").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn resolve_inside_rejects_absolute_windows_drive() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "C:\\Windows\\System32").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn resolve_inside_rejects_absolute_windows_unc() {
        let sandbox = make_sandbox();
        assert!(resolve_inside(sandbox.path(), "\\\\server\\share\\foo").is_err());
    }

    // Symlink-based escape: create a symlink inside the sandbox that
    // points to /tmp; ensure the canonicalized-ancestor check inside
    // `resolve_inside` rejects requests that traverse through it.
    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let sandbox = make_sandbox();
        let link = sandbox.path().join("escape");
        symlink("/tmp", &link).expect("create symlink");
        // The link itself canonicalizes to /tmp which is outside root.
        assert!(resolve_inside(sandbox.path(), "escape").is_err());
    }
}
