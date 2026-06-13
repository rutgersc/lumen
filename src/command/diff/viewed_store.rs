//! Local persistence of per-diff "viewed/seen" state for `lumen diff <ref>`.
//!
//! Stored at `<common-git-dir>/lumen/viewed.json` so it is shared across all
//! worktrees of a repo (resolved via `VcsBackend::common_dir`, which maps to
//! `git2::Repository::commondir`). Keyed by a stable `diff_key` (resolved SHA,
//! or `from..to` for ranges); working-tree diffs have no stable key and are
//! not persisted. PR mode is unaffected — it persists server-side.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::git::DiffRefs;
use crate::vcs::VcsBackend;

const STORE_VERSION: u32 = 1;

/// The folded read model for one `(repo, diffKey)`: viewed whole files plus
/// per-file viewed hunk indices.
#[derive(Default)]
pub struct ViewedEntry {
    pub files: HashSet<String>,
    pub hunks: HashMap<String, HashSet<usize>>,
}

/// Stable identity for the diff being reviewed. `None` disables persistence
/// (working-tree diffs have no fixed content to key on).
pub fn diff_key(refs: &DiffRefs, backend: &dyn VcsBackend) -> Option<String> {
    match refs {
        DiffRefs::Single(reference) => backend.resolve_ref(reference).ok(),
        DiffRefs::Range { from, to } => {
            let from = backend.resolve_ref(from).ok()?;
            let to = backend.resolve_ref(to).ok()?;
            Some(format!("{from}..{to}"))
        }
        DiffRefs::WorkingTree | DiffRefs::RangeToWorkingTree { .. } => None,
    }
}

pub fn load(common_dir: &Path, key: &str) -> ViewedEntry {
    let Some(entry) = read_store(common_dir).entries.remove(key) else {
        return ViewedEntry::default();
    };
    ViewedEntry {
        files: entry.files.into_iter().collect(),
        hunks: entry
            .hunks
            .into_iter()
            .map(|(file, hunks)| (file, hunks.into_iter().collect()))
            .collect(),
    }
}

pub fn save(common_dir: &Path, key: &str, entry: &ViewedEntry) {
    // Read-modify-write so other diffKeys' entries survive; last-write-wins for
    // this key (two worktrees toggling the same commit at once can race — fine).
    let mut store = read_store(common_dir);
    store.version = STORE_VERSION;

    let is_empty = entry.files.is_empty() && entry.hunks.values().all(HashSet::is_empty);
    if is_empty {
        store.entries.remove(key);
    } else {
        store.entries.insert(key.to_string(), DiskEntry::from(entry));
    }

    let Ok(json) = serde_json::to_string_pretty(&store) else {
        return;
    };
    let path = store_path(common_dir);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn store_path(common_dir: &Path) -> PathBuf {
    common_dir.join("lumen").join("viewed.json")
}

/// Missing / corrupt / wrong-version file → empty store (never hard-fail a diff
/// over persistence).
fn read_store(common_dir: &Path) -> Store {
    fs::read_to_string(store_path(common_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Store>(&text).ok())
        .filter(|store| store.version == STORE_VERSION)
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    version: u32,
    #[serde(default)]
    entries: HashMap<String, DiskEntry>,
}

/// On-disk shape — sorted `Vec`s for stable, diff-friendly output.
#[derive(Serialize, Deserialize, Default)]
struct DiskEntry {
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    hunks: HashMap<String, Vec<usize>>,
}

impl From<&ViewedEntry> for DiskEntry {
    fn from(entry: &ViewedEntry) -> Self {
        let mut files: Vec<String> = entry.files.iter().cloned().collect();
        files.sort();
        let hunks = entry
            .hunks
            .iter()
            .filter(|(_, hunks)| !hunks.is_empty())
            .map(|(file, hunks)| {
                let mut indices: Vec<usize> = hunks.iter().copied().collect();
                indices.sort_unstable();
                (file.clone(), indices)
            })
            .collect();
        DiskEntry { files, hunks }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(files: &[&str], hunks: &[(&str, &[usize])]) -> ViewedEntry {
        ViewedEntry {
            files: files.iter().map(|s| s.to_string()).collect(),
            hunks: hunks
                .iter()
                .map(|(f, hs)| (f.to_string(), hs.iter().copied().collect()))
                .collect(),
        }
    }

    #[test]
    fn round_trips_files_and_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let key = "abc123";
        save(dir.path(), key, &entry(&["a.rs", "b.rs"], &[("a.rs", &[0, 2])]));

        let loaded = load(dir.path(), key);
        assert_eq!(
            loaded.files,
            ["a.rs", "b.rs"].iter().map(|s| s.to_string()).collect()
        );
        assert_eq!(loaded.hunks.get("a.rs").unwrap(), &[0usize, 2].into_iter().collect());
    }

    #[test]
    fn missing_file_and_unknown_key_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path(), "nope").files.is_empty());

        save(dir.path(), "k1", &entry(&["a.rs"], &[]));
        assert!(load(dir.path(), "other").files.is_empty());
    }

    #[test]
    fn corrupt_json_is_empty_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{ not valid json").unwrap();
        assert!(load(dir.path(), "k").files.is_empty());
    }

    #[test]
    fn save_preserves_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "k1", &entry(&["a.rs"], &[]));
        save(dir.path(), "k2", &entry(&["b.rs"], &[]));
        assert_eq!(load(dir.path(), "k1").files.len(), 1);
        assert_eq!(load(dir.path(), "k2").files.len(), 1);
    }

    #[test]
    fn empty_entry_removes_key() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "k", &entry(&["a.rs"], &[("a.rs", &[1])]));
        assert!(!load(dir.path(), "k").files.is_empty());

        save(dir.path(), "k", &entry(&[], &[]));
        let loaded = load(dir.path(), "k");
        assert!(loaded.files.is_empty() && loaded.hunks.is_empty());
    }

    #[test]
    fn shared_across_worktrees() {
        use crate::vcs::{GitBackend, VcsBackend};
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let status = Command::new("git").current_dir(dir).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&main, &["init", "-q"]);
        git(&main, &["config", "user.email", "t@example.com"]);
        git(&main, &["config", "user.name", "t"]);
        std::fs::write(main.join("a.txt"), "hi\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "init"]);

        let wt = tmp.path().join("wt");
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);

        // A worktree must resolve to the canonical clone's common git-dir.
        let common_main = GitBackend::new(&main).unwrap().common_dir().unwrap();
        let common_wt = GitBackend::new(&wt).unwrap().common_dir().unwrap();
        assert_eq!(
            common_main.canonicalize().unwrap(),
            common_wt.canonicalize().unwrap(),
        );

        // Mark from the worktree, read from the main checkout → one shared store.
        save(&common_wt, "deadbeef", &entry(&["a.txt"], &[("a.txt", &[0])]));
        assert!(load(&common_main, "deadbeef").files.contains("a.txt"));
    }
}
