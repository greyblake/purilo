// Removes the local cache of kache (https://github.com/kunobi-ninja/kache).
// kache recreates it on the next build.

use std::path::PathBuf;

use crate::cache_dir;
use crate::disk_usage::{self, DiskUsage};
use crate::non_empty_env;
use crate::progress::Progress;
use crate::report::Section;

const TITLE: &str = "kache cache";

pub fn clean(usage: &mut DiskUsage, progress: &Progress) -> Section {
    let Some(kache_dir) = kache_dir() else {
        return Section::new(TITLE);
    };
    cache_dir::clean(
        TITLE,
        &kache_dir,
        usage,
        progress,
        disk_usage::remove_dir_all,
    )
}

// Resolves the cache directory the same way kache does:
// $KACHE_CACHE_DIR, then $XDG_CACHE_HOME/kache, then ~/.cache/kache.
fn kache_dir() -> Option<PathBuf> {
    if let Some(dir) = non_empty_env("KACHE_CACHE_DIR") {
        return Some(dir);
    }
    let cache_dir = non_empty_env("XDG_CACHE_HOME")
        .or_else(|| non_empty_env("HOME").map(|home| home.join(".cache")))?;
    Some(cache_dir.join("kache"))
}
