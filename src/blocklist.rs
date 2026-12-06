//! Files that took kadr down. A blocked file is left out of every folder scan.
//! A suspect (one strike, because it wasn't clear which file did it) is only
//! decoded when it's actually opened, and a second strike blocks it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
struct Flagged {
    path: PathBuf,
    // size and mtime: a file that was replaced since is a different file
    size: u64,
    modified: u64,
    blocked: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct List {
    #[serde(default)]
    files: Vec<Flagged>,
}

/// A file kadr was working on when it died.
pub struct InFlight {
    pub path: PathBuf,
    pub thread: u32,
    /// A video that was open, as opposed to a file being decoded or saved.
    pub playing: bool,
    /// Higher is newer.
    pub order: u64,
}

/// Where a crash that kadr caught happened.
#[derive(Clone, Copy)]
pub struct Site {
    pub thread: u32,
    pub main_thread: bool,
    pub in_mpv: bool,
}

static CACHE: Mutex<Option<Vec<Flagged>>> = Mutex::new(None);
static WRITE: Mutex<()> = Mutex::new(());

fn list_path() -> PathBuf {
    crate::config::state_dir().join("blocked.toml")
}

fn read() -> Vec<Flagged> {
    std::fs::read_to_string(list_path())
        .ok()
        .and_then(|text| toml::from_str::<List>(&text).ok())
        .unwrap_or_default()
        .files
}

fn write(files: Vec<Flagged>) {
    let list = List { files };
    let dir = crate::config::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(text) = toml::to_string_pretty(&list) {
        let temp = dir.join(format!("blocked-{}.tmp", std::process::id()));
        if std::fs::write(&temp, text).is_ok() {
            let _ = std::fs::rename(&temp, list_path());
        }
    }
    // try_lock: this also runs while crashing
    if let Ok(mut cache) = CACHE.try_lock() {
        *cache = Some(list.files);
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn stamp(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    (meta.len(), modified)
}

/// `Some(blocked)` if this exact file is on the list.
fn find(files: &[Flagged], path: &Path) -> Option<bool> {
    let entry = files.iter().find(|f| same_path(&f.path, path))?;
    (stamp(path) == (entry.size, entry.modified)).then_some(entry.blocked)
}

fn status(path: &Path) -> Option<bool> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    find(cache.get_or_insert_with(read), path)
}

pub fn is_blocked(path: &Path) -> bool {
    status(path) == Some(true)
}

pub fn is_suspect(path: &Path) -> bool {
    status(path) == Some(false)
}

pub fn blocked() -> Vec<PathBuf> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(read)
        .iter()
        .filter(|f| f.blocked)
        .map(|f| f.path.clone())
        .collect()
}

/// Which files a death counts against, and whether it's certain. `site` is
/// `None` when kadr died without getting to say where.
fn judge(files: &[InFlight], site: Option<Site>) -> Vec<(&Path, bool)> {
    let working: Vec<&InFlight> = files.iter().filter(|f| !f.playing).collect();
    let video = files.iter().find(|f| f.playing);

    let mut blamed: Vec<(&Path, bool)> = match site {
        Some(site) => {
            let own = working
                .iter()
                .copied()
                .filter(|f| f.thread == site.thread)
                .max_by_key(|f| f.order);
            // the crashed thread was working on a file: the newest one is it
            if let Some(file) = own {
                vec![(file.path.as_path(), true)]
            } else if let Some(video) = video
                && (!site.main_thread || site.in_mpv)
            {
                vec![(video.path.as_path(), false)]
            } else if !site.main_thread {
                // maybe a decoder's own worker thread
                working
                    .iter()
                    .copied()
                    .map(|f| (f.path.as_path(), false))
                    .collect()
            } else {
                Vec::new()
            }
        }
        None => files.iter().map(|f| (f.path.as_path(), false)).collect(),
    };
    blamed.sort_by(|a, b| a.0.cmp(b.0));
    blamed.dedup_by(|a, b| a.0 == b.0);
    // only one file in flight, and it was being worked on
    if site.is_none() && blamed.len() == 1 && !working.is_empty() {
        blamed[0].1 = true;
    }
    blamed
}

/// Flag whatever a death counts against. Returns the files kadr skips from now
/// on because of it.
pub fn blame(files: &[InFlight], site: Option<Site>) -> Vec<PathBuf> {
    judge(files, site)
        .into_iter()
        .filter(|&(path, certain)| flag(path, certain))
        .map(|(path, _)| path.to_path_buf())
        .collect()
}

/// Record that a crash involved `path`. Blocks it if that's `certain`, or if it
/// already had a strike. Returns whether it's blocked.
fn flag(path: &Path, certain: bool) -> bool {
    // toml can't store a path that isn't unicode
    if path.to_str().is_none() {
        return false;
    }
    // try_lock: the crashed thread may be the one holding it
    let _guard = WRITE.try_lock();
    let mut files = read();
    let blocked = certain || find(&files, path).is_some();
    files.retain(|f| !same_path(&f.path, path));
    let (size, modified) = stamp(path);
    files.push(Flagged {
        path: path.to_path_buf(),
        size,
        modified,
        blocked,
    });
    write(files);
    blocked
}

/// A suspect that was decoded without trouble is innocent.
pub fn clear_suspect(path: &Path) {
    if !is_suspect(path) {
        return;
    }
    remove_if(|f| !f.blocked && same_path(&f.path, path));
}

pub fn unblock(path: &Path) {
    remove_if(|f| same_path(&f.path, path));
}

pub fn unblock_all() {
    remove_if(|f| f.blocked);
}

fn remove_if(gone: impl Fn(&Flagged) -> bool) {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut files = read();
    files.retain(|f| !gone(f));
    write(files);
}
