// Collects garbage in the Nix store with `nix-collect-garbage`, when Nix is installed.
//
// Nix deletes only store paths that no registered GC root refers to: profile generations,
// registered `result` links, nix-direnv roots and store files of running programs keep theirs.
// Old generations are not deleted (no `-d`), so rollbacks keep working. It always collects
// this machine's default store, whatever NIX_REMOTE or nix.conf say, and the whole of it: in a
// multi-user install that includes what other users built.

use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::process::geteuid;

use crate::disk_usage::DiskUsage;
use crate::progress::Progress;
use crate::report::{Item, Section, Status};
use crate::subprocess::{self, Outcome, Run, find_program, parse_size};
use crate::{interrupted, non_empty_env};

const TITLE: &str = "Nix store";
const PROGRAM: &str = "nix-collect-garbage";
// Not the store itself: only what is unreachable in it is removed.
const LABEL: &str = "unreachable paths in /nix/store";
const SIZE_UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
// These point Nix at a store, a database or a daemon other than this machine's default ones,
// and `--option store auto` doesn't override them. A store collected against another database
// would lose paths that are still in use, so such a setup is left alone.
const LAYOUT_VARS: [&str; 4] = [
    "NIX_STORE_DIR",
    "NIX_STORE",
    "NIX_STATE_DIR",
    "NIX_DAEMON_SOCKET_PATH",
];

pub fn clean(_usage: &mut DiskUsage, progress: &Progress) -> Section {
    let Some(program) = find_program(PROGRAM, &fallback_dirs()) else {
        return Section::new(TITLE);
    };
    if let Some(var) = custom_layout(|name| non_empty_env(name).is_some()) {
        let reason = format!("{var} is set: only the default Nix store is collected");
        return Section::skipped(TITLE, reason);
    }
    if interrupted() {
        return Section {
            interrupted: true,
            ..Section::new(TITLE)
        };
    }
    progress.set(TITLE, "collecting garbage");
    subprocess::run(
        command(&program),
        parse_summary_line,
        |line| progress.set(TITLE, line),
        interrupted,
    )
    .map_or_else(|reason| Section::skipped(TITLE, reason), section)
}

fn custom_layout(is_set: impl Fn(&str) -> bool) -> Option<&'static str> {
    LAYOUT_VARS.into_iter().find(|name| is_set(name))
}

// Where Nix installs its programs, for when purilo runs without the Nix profile in $PATH
// (e.g. from cron): multi-user, single-user, single-user with `use-xdg-base-directories`,
// NixOS.
fn fallback_dirs() -> Vec<PathBuf> {
    // As root (e.g. under sudo keeping the user's $HOME) a user's profile is not searched: root
    // would run whatever that user put there.
    let (home, state_home) = if geteuid().is_root() {
        (None, None)
    } else {
        (non_empty_env("HOME"), non_empty_env("XDG_STATE_HOME"))
    };
    let state_home = state_home
        .filter(|dir| dir.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".local/state")));
    let mut dirs = vec![PathBuf::from("/nix/var/nix/profiles/default/bin")];
    dirs.extend(home.map(|home| home.join(".nix-profile/bin")));
    dirs.extend(state_home.map(|state_home| state_home.join("nix/profile/bin")));
    dirs.push(PathBuf::from("/run/current-system/sw/bin"));
    dirs
}

// Collects this machine's store: `auto` overrides NIX_REMOTE and `store` in nix.conf, which
// may name another machine. Generations are never deleted (`-d`, `--delete-older-than`).
fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.args(["--option", "store", "auto"]);
    command
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    paths: u64,
    // Nix's estimate of what deleting them freed.
    freed: u64,
}

// "12 store paths deleted, 1.5 GiB freed", the summary nix-collect-garbage prints last.
fn parse_summary_line(line: &str) -> Option<Summary> {
    let rest = line.trim().strip_suffix(" freed")?;
    let (paths, size) = rest
        .split_once(" store paths deleted, ")
        .or_else(|| rest.split_once(" store path deleted, "))?;
    if paths.is_empty() || !paths.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(Summary {
        paths: paths.parse().ok()?,
        // "1.5 GiB" (current Nix), "0.25 MiB" (older Nix), "0.00MiB" (Lix) or "512 B".
        freed: parse_size(size, &SIZE_UNITS, 1024.0)?,
    })
}

fn section(run: Run<Summary>) -> Section {
    let mut section = Section::new(TITLE);
    let item = |status, freed| Item {
        label: LABEL.to_string(),
        status,
        size: freed,
        freed,
    };
    match run.outcome {
        Outcome::Done => match run.summary {
            // With warnings, "nothing to clean" would hide that something wasn't deleted.
            Some(Summary { paths: 0, freed: 0 }) if run.warnings == 0 => {}
            Some(Summary { paths, freed }) => {
                section.items.push(item(Status::Cleaned, freed));
                let noun = if paths == 1 { "path" } else { "paths" };
                section.notes.push(format!(
                    "{paths} store {noun} deleted · size as reported by Nix"
                ));
            }
            None => {
                section.items.push(item(Status::Cleaned, 0));
                section
                    .notes
                    .push("Nix did not report how much it freed".to_string());
            }
        },
        // Nix stopped part way; what it printed can't be trusted.
        Outcome::Interrupted => section.interrupted = true,
        Outcome::Failed(reason) => section.items.push(item(Status::Failed(reason), 0)),
    }
    if let Some(warning) = run.first_warning {
        section.notes.push(match run.warnings.saturating_sub(1) {
            0 => warning,
            more => format!("{warning} (+{more} more)"),
        });
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Width, render_section};
    use console::strip_ansi_codes;

    const GIB: u64 = 1 << 30;

    #[test]
    fn parses_summaries_of_nix_variants() {
        let summary = |paths, freed| Some(Summary { paths, freed });
        assert_eq!(
            parse_summary_line("12 store paths deleted, 1.5 GiB freed"),
            summary(12, GIB + GIB / 2)
        );
        assert_eq!(
            parse_summary_line("3 store paths deleted, 0.25 MiB freed"),
            summary(3, 256 * 1024)
        );
        assert_eq!(
            parse_summary_line("0 store paths deleted, 0.00MiB freed"),
            summary(0, 0)
        );
        assert_eq!(
            parse_summary_line("1 store path deleted, 1.0 KiB freed"),
            summary(1, 1024)
        );
        for invalid in [
            "53 store paths would be deleted",
            "note: 12 store paths deleted, 1.5 GiB freed",
            "12 store paths deleted, 1.5 GiB freed so far",
            "-1 store paths deleted, 1.5 GiB freed",
            " store paths deleted, 1.5 GiB freed",
            "garbage",
        ] {
            assert_eq!(parse_summary_line(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn leaves_a_custom_store_layout_alone() {
        assert_eq!(custom_layout(|_| false), None);
        assert_eq!(
            custom_layout(|name| name == "NIX_STATE_DIR"),
            Some("NIX_STATE_DIR")
        );
    }

    #[test]
    fn never_deletes_generations() {
        let command = command(Path::new("/bin/nix-collect-garbage"));
        assert_eq!(
            command.get_program().to_str(),
            Some("/bin/nix-collect-garbage")
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(args, ["--option", "store", "auto"]);
    }

    fn done(summary: Option<Summary>) -> Run<Summary> {
        Run {
            outcome: Outcome::Done,
            summary,
            first_warning: None,
            warnings: 0,
        }
    }

    #[test]
    fn reports_what_nix_freed() {
        let cleaned = section(done(Some(Summary {
            paths: 12,
            freed: GIB,
        })));
        assert_eq!(cleaned.items.len(), 1);
        assert_eq!(cleaned.items[0].label, LABEL);
        assert!(matches!(cleaned.items[0].status, Status::Cleaned));
        assert_eq!(cleaned.items[0].freed, GIB);
        assert_eq!(
            cleaned.notes,
            ["12 store paths deleted · size as reported by Nix"]
        );

        let one = section(done(Some(Summary { paths: 1, freed: 0 })));
        assert_eq!(
            one.notes,
            ["1 store path deleted · size as reported by Nix"]
        );

        let nothing = section(done(Some(Summary { paths: 0, freed: 0 })));
        assert!(nothing.items.is_empty() && nothing.notes.is_empty());

        let unknown = section(done(None));
        assert!(matches!(unknown.items[0].status, Status::Cleaned));
        assert_eq!(unknown.items[0].freed, 0);
        assert_eq!(unknown.notes, ["Nix did not report how much it freed"]);
    }

    #[test]
    fn reports_failures_interruptions_and_warnings() {
        let summary = Some(Summary {
            paths: 5,
            freed: GIB,
        });
        let failed = section(Run {
            outcome: Outcome::Failed("cannot connect".to_string()),
            ..done(summary)
        });
        assert!(
            matches!(&failed.items[0].status, Status::Failed(reason) if reason == "cannot connect")
        );
        assert_eq!(failed.items[0].freed, 0);
        assert!(!failed.interrupted);

        let interrupted = section(Run {
            outcome: Outcome::Interrupted,
            ..done(summary)
        });
        assert!(interrupted.interrupted && interrupted.items.is_empty());

        let warned = section(Run {
            first_warning: Some("warning: cannot delete a".to_string()),
            warnings: 3,
            ..done(Some(Summary { paths: 0, freed: 0 }))
        });
        assert_eq!(
            warned.notes,
            [
                "0 store paths deleted · size as reported by Nix",
                "warning: cannot delete a (+2 more)"
            ]
        );
        let rendered = render_section(&warned, Width::Piped);
        let header = strip_ansi_codes(rendered.lines().next().unwrap()).into_owned();
        assert!(header.ends_with("1 cleaned · 0 B"), "{header}");
    }
}
