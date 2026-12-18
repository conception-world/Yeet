use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::Ws;

pub const PROJECT_JSON: &str = r#"{
    "name": "EdgeProject",
    "tree": {
        "$className": "DataModel",
        "ServerScriptService": {
            "$className": "ServerScriptService",
            "$path": "src"
        }
    }
}"#;

pub fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn metric(name: &str, value: Duration) {
    println!("EDGE-METRIC {name} {:.1}ms", value.as_secs_f64() * 1000.0);
}

pub fn sha(content: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(content.as_bytes()))
}

pub struct Workspace {
    pub dir: tempfile::TempDir,
    pub home: tempfile::TempDir,
}

impl Workspace {
    pub fn new(files: &[(&str, &[u8])]) -> Result<Self> {
        let dir = tempfile::tempdir().context("tempdir")?;
        let home = tempfile::tempdir().context("home tempdir")?;
        std::fs::write(dir.path().join("default.project.json"), PROJECT_JSON)?;
        std::fs::create_dir_all(dir.path().join("src"))?;
        let ws = Self { dir, home };
        for (rel, bytes) in files {
            ws.write(rel, bytes);
        }
        Ok(ws)
    }

    pub fn with_text(files: &[(&str, &str)]) -> Result<Self> {
        let bytes: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (*p, c.as_bytes())).collect();
        Self::new(&bytes)
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn abs(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) {
        let abs = self.abs(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&abs, bytes).unwrap_or_else(|e| panic!("write {}: {e}", abs.display()));
    }

    pub fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.abs(rel)).ok()
    }

    pub fn scripts(&self) -> BTreeMap<String, String> {
        disk_scripts(self.root())
    }

    pub fn start(&self) -> Result<Daemon> {
        start_at(self.root(), self.home.path(), &[], Duration::from_secs(120))
    }

    pub fn start_with(&self, extra: &[&str]) -> Result<Daemon> {
        start_at(self.root(), self.home.path(), extra, Duration::from_secs(120))
    }
}

pub fn disk_scripts(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let src = root.join("src");
    for entry in walkdir::WalkDir::new(&src).into_iter().filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.ends_with(".luau") || name.ends_with(".lua")) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .expect("under root")
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/");
        let raw = std::fs::read(entry.path()).unwrap_or_default();
        let text = String::from_utf8_lossy(&raw);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).replace("\r\n", "\n");
        out.insert(rel, text);
    }
    out
}

pub struct Daemon {
    pub addr: String,
    pub root: PathBuf,
    pub startup: Duration,
    pub logs: Arc<Mutex<Vec<String>>>,
    child: Option<Child>,
}

pub fn start_at(root: &Path, home: &Path, extra: &[&str], timeout: Duration) -> Result<Daemon> {
    start_env(root, home, extra, &[], timeout)
}

pub fn start_env(root: &Path, home: &Path, extra: &[&str], env: &[(&str, &str)], timeout: Duration) -> Result<Daemon> {
    let exe = env!("CARGO_BIN_EXE_yeet-daemon");
    let mut cmd = Command::new(exe);
    cmd.arg(root.as_os_str()).arg("--bind").arg("127.0.0.1:0");
    for e in extra {
        cmd.arg(e);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.env("USERPROFILE", home)
        .env("HOME", home)
        .env("RUST_LOG", "yeet_daemon=info")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let began = Instant::now();
    let mut child = cmd.spawn().context("spawn yeet-daemon")?;
    let logs = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel::<String>();
    scrape(child.stdout.take().expect("stdout"), tx.clone(), logs.clone());
    scrape(child.stderr.take().expect("stderr"), tx, logs.clone());
    match rx.recv_timeout(timeout) {
        Ok(addr) => Ok(Daemon {
            addr,
            root: root.to_path_buf(),
            startup: began.elapsed(),
            logs,
            child: Some(child),
        }),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let tail: Vec<String> = logs.lock().expect("logs").iter().rev().take(8).cloned().collect();
            Err(anyhow!("daemon never listened (exited or timed out); last log lines: {tail:?}"))
        }
    }
}

fn scrape<R: std::io::Read + Send + 'static>(
    reader: R,
    tx: mpsc::Sender<String>,
    logs: Arc<Mutex<Vec<String>>>,
) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if line.contains("yeet-daemon listening") {
                if let Some(i) = line.find("addr=") {
                    let addr: String = line[i + 5..]
                        .chars()
                        .skip_while(|c| *c == '"')
                        .take_while(|c| !c.is_whitespace() && *c != '"')
                        .collect();
                    let _ = tx.send(addr);
                }
            }
            if std::env::var_os("EDGE_DAEMON_LOGS").is_some() {
                eprintln!("[daemon] {line}");
            }
            logs.lock().expect("logs").push(line);
        }
    });
}

impl Daemon {
    pub fn url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    pub fn token(&self) -> String {
        std::fs::read_to_string(self.root.join(".yeet").join("auth-token"))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn exited(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
            None => true,
        }
    }

    pub fn all_logs(&self) -> Vec<String> {
        self.logs.lock().expect("logs").clone()
    }

    pub fn log_lines(&self, needle: &str) -> Vec<String> {
        self.logs
            .lock()
            .expect("logs")
            .iter()
            .filter(|l| l.contains(needle))
            .cloned()
            .collect()
    }

    pub async fn extension(&self) -> Result<(Ws, Value)> {
        let (mut ws, _) = connect_async(self.url()).await.context("ws connect")?;
        let hello = json!({"type": "hello", "version": "0.6.2", "role": "extension", "studio_snapshot": [], "auth_token": self.token()});
        ws.send(Message::Text(hello.to_string())).await.context("send hello")?;
        let first = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .ok()
            .flatten()
            .and_then(Result::ok)
            .and_then(|m| m.into_text().ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        Ok((ws, first))
    }

    pub async fn shutdown(&self) -> Result<Ws> {
        let (mut ws, _) = self.extension().await?;
        ws.send(Message::Text(json!({"type": "shutdown"}).to_string())).await.context("send shutdown")?;
        Ok(ws)
    }

    pub async fn plugin(&self) -> Result<Plugin> {
        let mut p = Plugin::connect(&self.url(), &self.token(), None).await?;
        p.wait_type("project_opened", Duration::from_secs(60)).await?;
        Ok(p)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
    }
}

pub struct Plugin {
    ws: Ws,
    pub session: String,
    pub files: BTreeMap<String, String>,
    pub frames: Vec<Value>,
    pub ack: bool,
}

impl Plugin {
    pub async fn connect(url: &str, token: &str, session: Option<&str>) -> Result<Self> {
        Self::connect_with(url, token, session, Vec::new()).await
    }

    pub async fn connect_with(
        url: &str,
        token: &str,
        session: Option<&str>,
        snapshot: Vec<Value>,
    ) -> Result<Self> {
        let (mut ws, _) = connect_async(url).await.context("ws connect")?;
        let mut hello = json!({
            "type": "hello",
            "version": "0.3.0",
            "role": "plugin",
            "studio_snapshot": snapshot,
            "request_bootstrap_preview": true,
            "auth_token": token,
        });
        if let Some(s) = session {
            hello["session_id"] = json!(s);
        }
        ws.send(Message::Text(hello.to_string())).await.context("send hello")?;
        Ok(Self {
            ws,
            session: String::new(),
            files: BTreeMap::new(),
            frames: Vec::new(),
            ack: true,
        })
    }

    pub async fn send(&mut self, v: Value) -> Result<()> {
        self.ws.send(Message::Text(v.to_string())).await.context("ws send")
    }

    pub async fn edit(&mut self, path: &str, content: &str) -> Result<()> {
        self.files.insert(path.to_owned(), content.to_owned());
        self.send(json!({"type": "file_changed", "path": path, "content": content, "sha256": sha(content)}))
            .await
    }

    pub async fn create(&mut self, path: &str, content: &str) -> Result<()> {
        self.files.insert(path.to_owned(), content.to_owned());
        self.send(json!({"type": "file_created", "path": path, "kind": "module_script", "content": content, "sha256": sha(content)}))
            .await
    }

    pub async fn delete(&mut self, path: &str) -> Result<()> {
        self.files.remove(path);
        self.send(json!({"type": "file_deleted", "path": path})).await
    }

    pub async fn rename(&mut self, old: &str, new: &str, content: &str) -> Result<()> {
        self.files.remove(old);
        self.files.insert(new.to_owned(), content.to_owned());
        self.send(json!({"type": "file_renamed", "old_path": old, "new_path": new, "kind": "module_script", "content": content, "sha256": sha(content)}))
            .await
    }

    pub fn snapshot(&self) -> Vec<Value> {
        self.files
            .iter()
            .map(|(p, c)| json!({"path": p, "kind": "module_script", "content": c, "sha256": sha(c)}))
            .collect()
    }

    pub async fn report_snapshot(&mut self) -> Result<Value> {
        let snapshot = self.snapshot();
        self.send(json!({"type": "studio_snapshot_report", "snapshot": snapshot})).await?;
        self.wait_type("bulk_sync_preview", Duration::from_secs(60)).await
    }

    async fn apply(&mut self, v: &Value) -> Result<()> {
        let ty = v["type"].as_str().unwrap_or_default();
        let path = v["path"].as_str().unwrap_or_default().to_owned();
        match ty {
            "project_opened" => {
                self.session = v["session_id"].as_str().unwrap_or_default().to_owned();
                self.files.clear();
                for f in v["initial_files"].as_array().into_iter().flatten() {
                    self.files.insert(
                        f["path"].as_str().unwrap_or_default().to_owned(),
                        f["content"].as_str().unwrap_or_default().to_owned(),
                    );
                }
            }
            "resumed" => {
                self.session = v["session_id"].as_str().unwrap_or_default().to_owned();
            }
            "file_changed" | "file_created" => {
                let content = v["content"].as_str().unwrap_or_default().to_owned();
                self.files.insert(path.clone(), content);
                if self.ack {
                    let sha = v["sha256"].as_str().unwrap_or_default().to_owned();
                    self.send(json!({"type": "file_applied", "path": path, "sha256": sha})).await?;
                }
            }
            "file_deleted" => {
                self.files.remove(&path);
                if self.ack {
                    self.send(json!({"type": "file_applied", "path": path, "sha256": ""})).await?;
                }
            }
            "file_renamed" => {
                let old = v["old_path"].as_str().unwrap_or_default().to_owned();
                let new = v["new_path"].as_str().unwrap_or_default().to_owned();
                self.files.remove(&old);
                self.files.insert(new, v["content"].as_str().unwrap_or_default().to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn recv(&mut self, timeout: Duration) -> Option<Value> {
        loop {
            let frame = tokio::time::timeout(timeout, self.ws.next()).await.ok()??;
            match frame {
                Ok(Message::Text(t)) => {
                    let v: Value = serde_json::from_str(&t).ok()?;
                    let _ = self.apply(&v).await;
                    self.frames.push(v.clone());
                    return Some(v);
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    pub async fn wait_for(
        &mut self,
        timeout: Duration,
        pred: impl Fn(&Value) -> bool,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow!("timed out after {timeout:?} waiting for a matching frame"))?;
            match self.recv(remaining).await {
                Some(v) if pred(&v) => return Ok(v),
                Some(_) => {}
                None if Instant::now() >= deadline => {
                    return Err(anyhow!("timed out after {timeout:?} waiting for a matching frame"));
                }
                None => return Err(anyhow!("socket closed while waiting for a matching frame")),
            }
        }
    }

    pub async fn wait_type(&mut self, ty: &str, timeout: Duration) -> Result<Value> {
        self.wait_for(timeout, |v| v["type"] == ty).await
    }

    pub async fn wait_path(&mut self, ty: &str, path: &str, timeout: Duration) -> Result<Value> {
        self.wait_for(timeout, |v| v["type"] == ty && v["path"] == path).await
    }

    pub async fn pump(&mut self, idle: Duration, max: Duration) -> usize {
        let deadline = Instant::now() + max;
        let mut n = 0;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now()).min(idle);
            if self.recv(left).await.is_none() {
                break;
            }
            n += 1;
        }
        n
    }

    pub fn seen(&self, ty: &str) -> Vec<&Value> {
        self.frames.iter().filter(|v| v["type"] == ty).collect()
    }

    pub fn seen_for(&self, ty: &str, path: &str) -> usize {
        self.frames
            .iter()
            .filter(|v| v["type"] == ty && (v["path"] == path || v["new_path"] == path))
            .count()
    }

    pub async fn converge(&mut self, root: &Path, max: Duration) -> (bool, Duration) {
        let began = Instant::now();
        while began.elapsed() < max {
            self.pump(Duration::from_millis(150), Duration::from_millis(600)).await;
            if self.files == disk_scripts(root) {
                self.pump(Duration::from_millis(400), Duration::from_millis(800)).await;
                if self.files == disk_scripts(root) {
                    return (true, began.elapsed());
                }
            }
        }
        (false, began.elapsed())
    }

    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}

pub fn diff_summary(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> String {
    let only_a: Vec<&String> = a.keys().filter(|k| !b.contains_key(*k)).take(5).collect();
    let only_b: Vec<&String> = b.keys().filter(|k| !a.contains_key(*k)).take(5).collect();
    let differ: Vec<&String> = a
        .iter()
        .filter(|(k, v)| b.get(*k).is_some_and(|bv| bv != *v))
        .map(|(k, _)| k)
        .take(5)
        .collect();
    let n_a = a.keys().filter(|k| !b.contains_key(*k)).count();
    let n_b = b.keys().filter(|k| !a.contains_key(*k)).count();
    let n_d = a.iter().filter(|(k, v)| b.get(*k).is_some_and(|bv| bv != *v)).count();
    format!(
        "plugin-only={n_a} {only_a:?} disk-only={n_b} {only_b:?} content-differs={n_d} {differ:?}"
    )
}

pub async fn eventually(max: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let began = Instant::now();
    while began.elapsed() < max {
        if f() {
            return Some(began.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if f() { Some(began.elapsed()) } else { None }
}
