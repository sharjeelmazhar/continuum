//! Keeps `~/.cache/continuum` small. Photos, videos and files that were opened stay there so
//! opening them again is instant, up to a limit; the ones not used for longest go first.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Full-size photos, videos and files together.
const ORIGINALS_MAX: u64 = 500 << 20;
/// Gallery thumbnails.
const THUMBS_MAX: u64 = 150 << 20;
/// Something used this recently may still be open: it stays even over the limit.
const IN_USE: Duration = Duration::from_secs(10 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Downloads that stopped, kept to go on with later. They don't count as originals, or a big
/// video could never be resumed: the latest always stays, older ones up to this much in total.
const LEFTOVERS_MAX: u64 = 1 << 30;
/// And none longer than this.
const PART_MAX_AGE: Duration = Duration::from_secs(3 * 24 * 60 * 60);

struct Entry {
    path: PathBuf,
    size: u64,
    age: Duration,
}

/// Every regular file below `dir` (links are not followed).
fn files(dir: &Path, out: &mut Vec<Entry>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else {
            continue;
        };
        if meta.is_dir() {
            files(&e.path(), out);
        } else if meta.is_file() {
            out.push(Entry {
                path: e.path(),
                size: meta.len(),
                age: age(&meta),
            });
        }
    }
}

fn age(meta: &std::fs::Metadata) -> Duration {
    meta.modified()
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .unwrap_or_default()
}

/// Removes the longest unused files below `dirs` until the rest fits in `max` bytes.
fn limit(dirs: &[PathBuf], max: u64) -> u64 {
    let mut all = Vec::new();
    for d in dirs {
        files(d, &mut all);
    }
    all.sort_by_key(|e| e.age);
    let (mut kept, mut freed, mut leftovers) = (0u64, 0u64, 0u64);
    for e in all {
        let name = e.path.file_name().unwrap_or_default().to_string_lossy();
        let leftover = name.starts_with(".resume.") && name.ends_with(".part");
        let (sum, stay) = if leftover {
            let fits = leftovers == 0 || leftovers.saturating_add(e.size) <= LEFTOVERS_MAX;
            (&mut leftovers, fits && e.age < PART_MAX_AGE)
        } else {
            let fits = kept.saturating_add(e.size) <= max;
            (&mut kept, fits || e.age < IN_USE)
        };
        if stay {
            *sum += e.size;
        } else if std::fs::remove_file(&e.path).is_ok() {
            freed += e.size;
            // Opened files have a folder each; fails (rightly) while anything is left in it.
            if let Some(dir) = e.path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
    freed
}

/// Removes folders directly in `dir` older than `max`.
fn expire(dir: &Path, max: Duration) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir() && age(&m) >= max);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn trim_in(root: &Path) -> u64 {
    // Copied and dragged items are links to the originals, which only free their space once
    // these are gone too. A chat app may read a dropped file late, so they get a day.
    expire(&root.join("drag"), DAY);
    expire(&root.join("clip"), DAY);
    // Small thumbnails of versions before 0.5.1.
    let _ = std::fs::remove_dir_all(root.join("thumbs"));
    limit(&[root.join("photos"), root.join("files")], ORIGINALS_MAX)
        + limit(&[root.join("thumbs-480")], THUMBS_MAX)
}

/// Brings the cache back within its limits, in the background.
pub fn trim() {
    tokio::task::spawn_blocking(|| {
        let freed = trim_in(&crate::sysinfo::cache_dir());
        if freed > 0 {
            tracing::info!("cleared {} MB of old downloads from the cache", freed >> 20);
        }
    });
}

/// Marks a cached file as just used.
pub fn touch(path: &Path) {
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, size: usize, age: Duration) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; size]).unwrap();
        let f = std::fs::File::open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn longest_unused_files_go_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (photos, opened) = (tmp.path().join("photos"), tmp.path().join("files"));
        put(&photos.join("a/1-old.jpg"), 400, DAY * 3);
        put(&photos.join("a/2-new.jpg"), 400, DAY);
        put(&opened.join("a/key/doc.pdf"), 400, DAY * 2);
        // Used again: the oldest becomes the newest.
        touch(&photos.join("a/1-old.jpg"));
        assert_eq!(limit(&[photos.clone(), opened.clone()], 900), 400);
        assert!(photos.join("a/1-old.jpg").exists());
        assert!(photos.join("a/2-new.jpg").exists());
        assert!(!opened.join("a/key").exists());
    }

    #[test]
    fn files_in_use_and_running_downloads_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        put(&dir.join("big.mp4"), 1000, Duration::from_secs(5));
        put(&dir.join(".download-1.part"), 1000, Duration::from_secs(60));
        put(&dir.join(".resume.2-20.part"), 10, DAY * 4);
        put(&dir.join("old.jpg"), 10, DAY);
        limit(std::slice::from_ref(&dir), 100);
        assert!(dir.join("big.mp4").exists());
        assert!(dir.join(".download-1.part").exists());
        assert!(!dir.join(".resume.2-20.part").exists());
        assert!(!dir.join("old.jpg").exists());
    }

    #[test]
    fn big_leftovers_stay_but_not_all_of_them() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        let sparse = |name: &str, size: u64, age: u64| {
            put(&dir.join(name), 0, Duration::ZERO);
            let f = std::fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap();
            f.set_len(size).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        put(&dir.join("seen.jpg"), 50, DAY);
        // The latest stays even if it is huge; the others, however new, have to fit.
        sparse(".resume.1-9.part", 3 << 30, 60);
        sparse(".resume.2-9.part", 1 << 20, 120);
        limit(std::slice::from_ref(&dir), 100);
        assert!(dir.join(".resume.1-9.part").exists());
        assert!(!dir.join(".resume.2-9.part").exists());
        assert!(dir.join("seen.jpg").exists());
    }

    #[test]
    fn only_old_copies_expire() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        put(&root.join("drag/1/a.jpg"), 1, Duration::ZERO);
        put(&root.join("drag/2/b.jpg"), 1, Duration::ZERO);
        let d = std::fs::File::open(root.join("drag/2")).unwrap();
        d.set_modified(SystemTime::now() - DAY * 2).unwrap();
        put(&root.join("gallery/a/list.json"), 1, DAY * 99);
        trim_in(root);
        assert!(root.join("drag/1/a.jpg").exists());
        assert!(!root.join("drag/2").exists());
        assert!(root.join("gallery/a/list.json").exists());
    }
}
