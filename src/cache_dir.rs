// Removes a cache that is a single directory, which its owner creates again when needed.

use std::path::Path;

use crate::disk_usage::DiskUsage;
use crate::interrupted;
use crate::keep::INTERRUPTED;
use crate::progress::Progress;
use crate::report::{Item, Section, display_path};

pub fn clean(
    title: &'static str,
    dir: &Path,
    usage: &mut DiskUsage,
    progress: &Progress,
    remove: impl FnOnce(&Path) -> Result<(), String>,
) -> Section {
    let mut section = Section::new(title);
    if !dir.exists() {
        return section;
    }

    let label = display_path(dir);
    progress.set(title, &label);
    let before = usage.measure(dir);
    if interrupted() {
        section
            .items
            .push(Item::kept(label, INTERRUPTED, before.total()));
        section.interrupted = true;
        return section;
    }
    let removal = usage.remove(dir, before, remove);
    // A Ctrl-C in the terminal also stops the program that `remove` runs.
    section.interrupted = removal.error.is_some() && interrupted();
    section.items.push(Item::removed(label, removal));
    section
}
