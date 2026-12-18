use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn stamp_at(since_epoch: Duration) -> String {
    crate::audit::rfc3339_at(since_epoch).replace(':', "-")
}

fn is_stamp(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 24 && b[4] == b'-' && b[10] == b'T' && b[23] == b'Z' && b[..4].iter().all(u8::is_ascii_digit)
}

pub fn save(root: &Path, fs_rel: &str, bytes: &[u8]) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let rel = format!(".yeet/backup/{}/{fs_rel}", stamp_at(now));
    let dest = root.join(&rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(&dest, bytes).with_context(|| format!("write {}", dest.display()))?;
    Ok(rel)
}

pub fn prune(root: &Path, max_age: Duration) -> usize {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let cutoff = stamp_at(now.saturating_sub(max_age));
    let Ok(entries) = std::fs::read_dir(root.join(".yeet").join("backup")) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_stamp(name) || name >= cutoff.as_str() || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => tracing::warn!(dir = %entry.path().display(), error = %e, "could not prune old backup"),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_sort_by_time_and_are_valid_file_names() {
        let a = stamp_at(Duration::from_secs(1_777_303_934));
        let b = stamp_at(Duration::from_secs(1_777_303_935));
        assert_eq!(a, "2026-04-27T15-32-14.000Z");
        assert!(is_stamp(&a));
        assert!(a < b);
        assert!(!is_stamp("src"));
    }

    #[test]
    fn save_copies_bytes_under_a_stamped_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rel = save(dir.path(), "src/Deep/A.luau", b"old\r\n").expect("save");
        assert!(rel.starts_with(".yeet/backup/") && rel.ends_with("/src/Deep/A.luau"));
        assert_eq!(std::fs::read(dir.path().join(&rel)).expect("read"), b"old\r\n");
    }
}
