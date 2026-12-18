mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use common::edge::{Plugin, Workspace, diff_summary, metric};

fn module(i: usize, tag: &str) -> String {
    format!("-- {tag} {i}\nlocal M = {{}}\nfunction M.value() return {i} end\nreturn M\n")
}

fn project(n: usize) -> Result<Workspace> {
    let files: Vec<(String, String)> = (0..n).map(|i| (format!("src/Dir{:02}/Mod{i:04}.luau", i % 12), module(i, "base"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let ws = Workspace::with_text(&refs)?;
    ws.write(".gitignore", b".yeet/\nsourcemap.json\n");
    Ok(ws)
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let hooks = root.join(".git").join("no-hooks");
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "-c", "user.name=edge",
            "-c", "user.email=edge@example.invalid",
            "-c", "commit.gpgsign=false",
            "-c", "core.autocrlf=false",
            "-c", "core.safecrlf=false",
            "-c", "advice.detachedHead=false",
        ])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!("git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_ready(ws: &Workspace) -> Result<()> {
    git(ws.root(), &["init", "-q", "-b", "main"])?;
    git(ws.root(), &["add", "-A"])?;
    git(ws.root(), &["commit", "-q", "-m", "base"])?;
    Ok(())
}

async fn converged(plugin: &mut Plugin, ws: &Workspace, label: &str, budget: Duration) -> Result<Duration> {
    let (ok, took) = plugin.converge(ws.root(), Duration::from_secs(30)).await;
    metric(label, took);
    if !ok {
        bail!("{label}: plugin never matched disk after 30s: {}", diff_summary(&plugin.files, &ws.scripts()));
    }
    let conflicts = plugin.seen("conflict_detected").len();
    if conflicts > 0 {
        bail!("{label}: {conflicts} spurious conflict_detected frame(s)");
    }
    if took > budget {
        bail!("{label}: took {took:?} to converge (budget {budget:?})");
    }
    Ok(took)
}

#[tokio::test(flavor = "multi_thread")]
async fn checkout_like_storm_rewrites_250_deletes_150_adds_200_and_plugin_matches_disk() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(600)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let mut expected = ws.scripts();
    for i in 0..250 {
        let p = format!("src/Dir{:02}/Mod{i:04}.luau", i % 12);
        ws.write(&p, module(i, "branch").as_bytes());
        expected.insert(p, module(i, "branch"));
    }
    for i in 250..400 {
        let p = format!("src/Dir{:02}/Mod{i:04}.luau", i % 12);
        std::fs::remove_file(ws.abs(&p))?;
        expected.remove(&p);
    }
    for i in 0..200 {
        let p = format!("src/Feature{:02}/New{i:04}.luau", i % 5);
        ws.write(&p, module(i, "feature").as_bytes());
        expected.insert(p, module(i, "feature"));
    }
    converged(&mut plugin, &ws, "checkout_storm_600_converge", Duration::from_secs(5)).await?;
    assert_eq!(ws.scripts(), expected, "daemon changed files on disk during the storm");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn checkout_storm_of_1000_files_in_a_2200_script_project_converges_within_5s() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(2200)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let t = Instant::now();
    for i in 0..1000 {
        let p = format!("src/Dir{:02}/Mod{i:04}.luau", i % 12);
        ws.write(&p, module(i, "branch").as_bytes());
    }
    metric("checkout_storm_1000_write_time", t.elapsed());
    converged(&mut plugin, &ws, "checkout_storm_1000_of_2200_converge", Duration::from_secs(5)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "BUG: dropped ACKs plus in-flight apply race leave Studio on the old branch"]
async fn real_git_checkout_to_a_branch_and_back_keeps_plugin_equal_to_disk() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(400)?;
    git_ready(&ws)?;
    git(ws.root(), &["checkout", "-q", "-b", "feature"])?;
    for i in 0..200 {
        ws.write(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12), module(i, "feature").as_bytes());
    }
    for i in 200..300 {
        std::fs::remove_file(ws.abs(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12)))?;
    }
    for i in 0..150 {
        ws.write(&format!("src/Added/Sub{:02}/Add{i:04}.luau", i % 6), module(i, "added").as_bytes());
    }
    for i in 300..350 {
        let from = ws.abs(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12));
        let to = ws.abs(&format!("src/Moved/Mod{i:04}.luau"));
        std::fs::create_dir_all(to.parent().unwrap())?;
        std::fs::rename(from, to)?;
    }
    git(ws.root(), &["add", "-A"])?;
    git(ws.root(), &["commit", "-q", "-m", "feature"])?;
    git(ws.root(), &["checkout", "-q", "main"])?;

    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    git(ws.root(), &["checkout", "-q", "feature"])?;
    converged(&mut plugin, &ws, "git_checkout_feature_converge", Duration::from_secs(5)).await?;
    git(ws.root(), &["checkout", "-q", "main"])?;
    converged(&mut plugin, &ws, "git_checkout_main_converge", Duration::from_secs(5)).await?;
    let status = git(ws.root(), &["status", "--porcelain"])?;
    assert!(status.trim().is_empty(), "daemon left the work tree dirty after two checkouts:\n{status}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn real_git_stash_and_pop_of_studio_edits_round_trips_without_conflicts() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(120)?;
    git_ready(&ws)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..30 {
        plugin.edit(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12), &module(i, "studio")).await?;
    }
    converged(&mut plugin, &ws, "stash_studio_edits_to_disk", Duration::from_secs(3)).await?;
    git(ws.root(), &["stash", "-q"])?;
    converged(&mut plugin, &ws, "git_stash_converge", Duration::from_secs(3)).await?;
    assert_eq!(plugin.files.get("src/Dir00/Mod0000.luau").map(String::as_str), Some(module(0, "base").as_str()));
    git(ws.root(), &["stash", "pop", "-q"])?;
    converged(&mut plugin, &ws, "git_stash_pop_converge", Duration::from_secs(3)).await?;
    assert_eq!(plugin.files.get("src/Dir00/Mod0000.luau").map(String::as_str), Some(module(0, "studio").as_str()));
    let status = git(ws.root(), &["status", "--porcelain"])?;
    assert_eq!(status.lines().count(), 30, "expected exactly the 30 Studio edits as changes:\n{status}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn real_git_reset_hard_reverts_studio_edits_in_the_plugin() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(120)?;
    git_ready(&ws)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..20 {
        plugin.edit(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12), &module(i, "studio")).await?;
    }
    plugin.create("src/Scratch/Temp.luau", "return 'scratch'").await?;
    converged(&mut plugin, &ws, "reset_studio_edits_to_disk", Duration::from_secs(3)).await?;
    git(ws.root(), &["reset", "-q", "--hard"])?;
    git(ws.root(), &["clean", "-q", "-fd", "src"])?;
    converged(&mut plugin, &ws, "git_reset_hard_converge", Duration::from_secs(3)).await?;
    assert!(!plugin.files.contains_key("src/Scratch/Temp.luau"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn real_git_merge_that_rewrites_100_files_converges() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(300)?;
    git_ready(&ws)?;
    git(ws.root(), &["checkout", "-q", "-b", "teammate"])?;
    for i in 0..100 {
        ws.write(&format!("src/Dir{:02}/Mod{i:04}.luau", i % 12), module(i, "teammate").as_bytes());
    }
    git(ws.root(), &["commit", "-q", "-am", "teammate"])?;
    git(ws.root(), &["checkout", "-q", "main"])?;
    ws.write("src/Dir11/Mod0299.luau", module(299, "mine").as_bytes());
    git(ws.root(), &["commit", "-q", "-am", "mine"])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    git(ws.root(), &["merge", "-q", "--no-edit", "teammate"])?;
    converged(&mut plugin, &ws, "git_merge_100_converge", Duration::from_secs(3)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "BUG: delete+recreate inside the ACK window deletes the script in Studio"]
async fn delete_and_recreate_same_content_after_150ms_produces_no_visible_change() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(40)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.pump(Duration::from_millis(200), Duration::from_millis(400)).await;
    let before = plugin.frames.len();
    let originals = ws.scripts();
    for p in originals.keys() {
        std::fs::remove_file(ws.abs(p))?;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    for (p, c) in &originals {
        ws.write(p, c.as_bytes());
    }
    converged(&mut plugin, &ws, "delete_recreate_same_converge", Duration::from_secs(3)).await?;
    let kinds: Vec<String> = plugin.frames[before..].iter().map(|v| v["type"].as_str().unwrap_or("").to_owned()).collect();
    let deletes = kinds.iter().filter(|k| *k == "file_deleted").count();
    let self_renames = plugin.frames[before..]
        .iter()
        .filter(|v| v["type"] == "file_renamed" && v["old_path"] == v["new_path"])
        .count();
    assert_eq!(deletes, 0, "delete+recreate with identical content deleted {deletes} instance(s) in Studio");
    assert_eq!(self_renames, 0, "daemon sent file_renamed with old_path == new_path for unchanged files");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "BUG: rename halves emitted unordered, most renames become delete+create"]
async fn rename_storm_of_200_files_converges() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(200)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    for i in 0..200 {
        let d = i % 12;
        std::fs::rename(
            ws.abs(&format!("src/Dir{d:02}/Mod{i:04}.luau")),
            ws.abs(&format!("src/Dir{d:02}/Renamed{i:04}.luau")),
        )?;
    }
    converged(&mut plugin, &ws, "rename_storm_200_converge", Duration::from_secs(10)).await?;
    let renames = plugin.seen("file_renamed").len();
    println!("EDGE-INFO rename_storm_file_renamed={renames}");
    assert!(renames >= 190, "only {renames}/200 renames were sent as file_renamed (rest became delete+create, losing Studio instance identity)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiping_a_folder_and_recreating_it_with_new_content_converges() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = project(240)?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    std::fs::remove_dir_all(ws.abs("src/Dir03"))?;
    for i in 0..30 {
        ws.write(&format!("src/Dir03/Fresh{i:03}.luau"), module(i, "fresh").as_bytes());
    }
    converged(&mut plugin, &ws, "wipe_recreate_folder_converge", Duration::from_secs(3)).await?;
    Ok(())
}
