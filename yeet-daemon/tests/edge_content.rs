mod common;

use std::time::{Duration, Instant};

use anyhow::Result;
use common::edge::{Plugin, Workspace, eventually, metric};

fn big_script(bytes: usize) -> String {
    let line = "local value = \"0123456789abcdefghijklmnopqrstuvwxyz\" -- filler line\n";
    let mut s = String::with_capacity(bytes + line.len());
    while s.len() < bytes {
        s.push_str(line);
    }
    s
}

fn visible_files_with(ws: &Workspace, dir: &str, content: &str) -> Vec<String> {
    std::fs::read_dir(ws.abs(dir))
        .map(|it| {
            it.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|c| c == content))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn reported(plugin: &Plugin, path: &str) -> bool {
    plugin.frames.iter().any(|v| v["type"] == "sync_error" && v["path"] == path)
}

#[tokio::test(flavor = "multi_thread")]
async fn six_megabyte_script_written_on_disk_reaches_the_plugin_within_2s() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = Workspace::with_text(&[("src/Small.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let big = big_script(6 * 1024 * 1024);
    let t = Instant::now();
    ws.write("src/Big.luau", big.as_bytes());
    plugin.wait_for(Duration::from_secs(10), |v| v["path"] == "src/Big.luau" && v["type"] == "file_created").await?;
    let took = t.elapsed();
    metric("disk_to_plugin_6mb", took);
    assert_eq!(plugin.files.get("src/Big.luau").map(String::len), Some(big.len()));
    assert!(took < Duration::from_secs(2), "6 MB script took {took:?} to reach the plugin (budget 2s)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn six_megabyte_script_from_studio_reaches_disk_within_2s() -> Result<()> {
    let _serial = common::edge::serial();
    let ws = Workspace::with_text(&[("src/Small.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let big = big_script(6 * 1024 * 1024);
    let t = Instant::now();
    plugin.create("src/Big.luau", &big).await?;
    let got = eventually(Duration::from_secs(10), || std::fs::metadata(ws.abs("src/Big.luau")).is_ok_and(|m| m.len() as usize == big.len())).await;
    metric("plugin_to_disk_6mb", t.elapsed());
    assert!(got.is_some_and(|d| d < Duration::from_secs(2)), "6 MB Studio script reached disk after {got:?} (budget 2s)");
    plugin.edit("src/Small.luau", "return 2").await?;
    let small = eventually(Duration::from_secs(3), || ws.read("src/Small.luau").as_deref() == Some("return 2")).await;
    metric("small_edit_after_6mb", small.unwrap_or_default());
    assert!(small.is_some(), "a small edit after the big write never landed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_and_rojo_data_files_in_script_free_folders_survive_start_and_connect() -> Result<()> {
    let rbxm: &[u8] = b"<roblox!\x89\xff\x0d\x0a\x1a\x0a\x00\x00binary model";
    let ws = Workspace::new(&[
        ("src/Main.server.luau", b"print('hi')"),
        ("src/Models/Car.rbxm", rbxm),
        ("src/Models/Tree.rbxmx", b"<roblox version=\"4\"></roblox>"),
        ("src/Data/Config.json", b"{\"speed\": 16}"),
        ("src/Strings/Greeting.txt", b"hello"),
        ("src/Localization/Table.csv", b"Key,en\nhi,Hello"),
    ])?;
    let daemon = ws.start()?;
    let _plugin = daemon.plugin().await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let missing: Vec<&str> = [
        "src/Models/Car.rbxm",
        "src/Models/Tree.rbxmx",
        "src/Data/Config.json",
        "src/Strings/Greeting.txt",
        "src/Localization/Table.csv",
    ]
    .into_iter()
    .filter(|p| !ws.abs(p).exists())
    .collect();
    assert!(missing.is_empty(), "daemon deleted non-script project files on start/connect: {missing:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn model_file_survives_when_studio_deletes_the_last_script_beside_it() -> Result<()> {
    let ws = Workspace::new(&[
        ("src/Keep.luau", b"return 0"),
        ("src/Vehicle/Car.rbxm", b"<roblox!\x89\xffbinary"),
        ("src/Vehicle/Drive.server.luau", b"print('drive')"),
    ])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.delete("src/Vehicle/Drive.server.luau").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _again = daemon.plugin().await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(ws.abs("src/Vehicle/Car.rbxm").exists(), "Car.rbxm was deleted after its sibling script was removed in Studio and the plugin reconnected");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn non_utf8_file_created_while_running_is_reported_and_does_not_stall_sync() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let mut daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    ws.write("src/Latin1.luau", b"-- caf\xe9\nreturn 1\n");
    plugin.pump(Duration::from_millis(500), Duration::from_secs(1)).await;
    ws.write("src/A.luau", b"return 2");
    let next = plugin.wait_path("file_changed", "src/A.luau", Duration::from_secs(3)).await;
    assert!(!daemon.exited() && next.is_ok(), "sync stalled after a non-UTF-8 file appeared");
    let surfaced = reported(&plugin, "src/Latin1.luau") || plugin.files.contains_key("src/Latin1.luau");
    assert!(surfaced, "non-UTF-8 script was silently ignored: no sync_error and no file in Studio");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn crlf_and_bom_survive_a_studio_edit() -> Result<()> {
    let ws = Workspace::new(&[("src/Win.luau", b"\xef\xbb\xbflocal a = 1\r\nreturn a\r\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    assert_eq!(plugin.files.get("src/Win.luau").map(String::as_str), Some("local a = 1\nreturn a\n"));
    plugin.edit("src/Win.luau", "local a = 2\nreturn a\n").await?;
    let ok = eventually(Duration::from_secs(3), || {
        std::fs::read(ws.abs("src/Win.luau")).is_ok_and(|b| b == b"\xef\xbb\xbflocal a = 2\r\nreturn a\r\n")
    })
    .await;
    assert!(ok.is_some(), "BOM/CRLF not preserved: {:?}", std::fs::read(ws.abs("src/Win.luau")).map(|b| String::from_utf8_lossy(&b).into_owned()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_line_endings_are_not_rewritten_on_untouched_lines() -> Result<()> {
    let ws = Workspace::new(&[("src/Mixed.luau", b"local a = 1\r\nlocal b = 2\nreturn a + b\r\n")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.edit("src/Mixed.luau", "local a = 10\nlocal b = 2\nreturn a + b\n").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    let bytes = std::fs::read(ws.abs("src/Mixed.luau"))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(text.contains("local b = 2\nreturn"), "untouched LF line was rewritten to CRLF: {text:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn long_paths_over_260_chars_sync_both_ways() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    let deep = (0..8).map(|i| format!("VeryLongFolderNameNumber{i:02}_abcdefghij")).collect::<Vec<_>>().join("/");
    let studio_path = format!("src/{deep}/FromStudio.luau");
    let disk_path = format!("src/{deep}/FromDisk.luau");
    assert!(ws.abs(&studio_path).as_os_str().len() > 300);
    plugin.create(&studio_path, "return 'studio'").await?;
    let wrote = eventually(Duration::from_secs(3), || ws.read(&studio_path).as_deref() == Some("return 'studio'")).await;
    assert!(wrote.is_some(), "long Studio path never reached disk");
    ws.write(&disk_path, b"return 'disk'");
    let got = plugin.wait_path("file_created", &disk_path, Duration::from_secs(3)).await;
    assert!(got.is_ok(), "long disk path never reached the plugin: {got:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_script_named_con_is_rejected_or_escaped_not_written_as_a_device_name() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/CON.luau", "return 'con'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    let names: Vec<String> = std::fs::read_dir(ws.abs("src"))?.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let device_file = names.iter().any(|n| n.eq_ignore_ascii_case("con.luau"));
    let escaped = visible_files_with(&ws, "src", "return 'con'").iter().any(|n| !n.eq_ignore_ascii_case("con.luau"));
    assert!(
        reported(&plugin, "src/CON.luau") || escaped,
        "Studio script 'CON' was neither rejected nor escaped; reserved device-name file on disk: {device_file}; src has {names:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_script_name_with_a_colon_does_not_vanish_into_an_ntfs_stream() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/Gun: AK47.luau", "return 'gun'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(1)).await;
    let visible = visible_files_with(&ws, "src", "return 'gun'");
    let names: Vec<String> = std::fs::read_dir(ws.abs("src"))?.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(
        reported(&plugin, "src/Gun: AK47.luau") || !visible.is_empty(),
        "script 'Gun: AK47' was written where no file shows its content (NTFS alternate data stream?); src has {names:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn studio_script_name_with_a_backslash_does_not_spawn_a_phantom_second_script() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;
    plugin.create("src/Left\\Right.luau", "return 'slash'").await?;
    plugin.pump(Duration::from_millis(500), Duration::from_secs(2)).await;
    let phantoms: Vec<String> = plugin
        .frames
        .iter()
        .filter(|v| v["type"] == "file_created")
        .map(|v| v["path"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        reported(&plugin, "src/Left\\Right.luau") || phantoms.is_empty(),
        "Studio script 'Left\\Right' came back as a different script(s) {phantoms:?}; disk: {:?}",
        ws.scripts().keys().collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn escaped_studio_names_stay_consistent_in_the_sourcemap_folders_renames_and_after_delete() -> Result<()> {
    let ws = Workspace::with_text(&[("src/A.luau", "return 1")])?;
    let daemon = ws.start()?;
    let mut plugin = daemon.plugin().await?;

    plugin.create("src/CON.luau", "return 'con'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    let sourcemap = || ws.read("sourcemap.json").unwrap_or_default();
    let escaped_in_map = eventually(Duration::from_secs(3), || sourcemap().contains("src/_CON.luau")).await;
    assert!(escaped_in_map.is_some(), "sourcemap filePaths must name the escaped file; map: {}", sourcemap());
    assert!(!sourcemap().contains("\"src/CON.luau\""), "sourcemap still names the unescaped path");

    plugin.create("src/Data/A.luau", "return 'upper'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    plugin.create("src/data/B.luau", "return 'lower'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    let dirs: Vec<String> = std::fs::read_dir(ws.abs("src"))?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let holders: Vec<&String> = dirs
        .iter()
        .filter(|d| !visible_files_with(&ws, &format!("src/{d}"), "return 'lower'").is_empty())
        .collect();
    assert!(
        holders.len() == 1 && !holders[0].eq_ignore_ascii_case("Data"),
        "folders Data and data merged into one disk dir; src dirs {dirs:?}, 'lower' lives in {holders:?}"
    );

    plugin.create("src/Kit/init.luau", "return 'kit'").await?;
    plugin.create("src/Kit/Child.luau", "return 'child'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    plugin.rename("src/Kit/init.luau", "src/AUX/init.luau", "return 'kit'").await?;
    plugin.rename("src/Kit/Child.luau", "src/AUX/Child.luau", "return 'child'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    plugin.edit("src/AUX/Child.luau", "return 'child edited'").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    let names: Vec<String> = std::fs::read_dir(ws.abs("src"))?.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(
        !names.iter().any(|n| n.eq_ignore_ascii_case("aux") || n == "Kit"),
        "a Studio folder renamed to AUX must land on an escaped disk dir; src has {names:?}"
    );
    assert_eq!(ws.read("src/_AUX/Child.luau").as_deref(), Some("return 'child edited'"), "src has {names:?}");

    plugin.delete("src/CON.luau").await?;
    plugin.pump(Duration::from_millis(300), Duration::from_secs(2)).await;
    let aliases = || ws.read(".yeet/name-aliases.json").unwrap_or_default();
    plugin.pump(Duration::from_millis(300), Duration::from_millis(800)).await;
    assert!(aliases().contains("src/CON.luau"), "alias of a deleted script must survive for when the file comes back: {}", aliases());
    let phantoms: Vec<String> = plugin
        .frames
        .iter()
        .filter(|v| matches!(v["type"].as_str(), Some("file_created" | "file_deleted" | "file_renamed")))
        .map(|v| format!("{} {}", v["type"], v["path"].as_str().or(v["new_path"].as_str()).unwrap_or_default()))
        .filter(|f| !f.starts_with("\"file_renamed\"") || ["_AUX", "_CON", "data_1"].iter().any(|n| f.contains(n)))
        .collect();
    assert!(phantoms.is_empty(), "the plugin was told about a disk-only name or a phantom change: {phantoms:?}");
    Ok(())
}
