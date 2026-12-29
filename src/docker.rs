// Empties the build cache of this machine's Docker with `docker builder prune -a -f`, when
// Docker is installed.
//
// Docker keeps the cache that a running build uses. Images, containers and volumes are not
// touched. Docker works on the daemon of its current context, which may be on another machine:
// such a cache takes no space here and may serve others, so it is left alone.

use std::path::Path;
use std::process::Command;

use crate::disk_usage::DiskUsage;
use crate::interrupted;
use crate::progress::Progress;
use crate::report::{Item, Section, Status};
use crate::subprocess::{self, Outcome, Run, find_program, parse_size};

const TITLE: &str = "Docker";
const LABEL: &str = "build cache";
const SIZE_UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];

pub fn clean(_usage: &mut DiskUsage, progress: &Progress) -> Section {
    let Some(program) = find_program("docker", &[]) else {
        return Section::new(TITLE);
    };
    progress.set(TITLE, "pruning the build cache");
    let context = subprocess::output(context_command(&program), last_line)
        .map_err(|reason| format!("cannot tell which Docker daemon is in use: {reason}"))
        .and_then(|stdout| local_context(&stdout));
    // A Ctrl-C in the terminal reaches docker too.
    if interrupted() {
        return Section {
            interrupted: true,
            ..Section::new(TITLE)
        };
    }
    context
        .and_then(|context| {
            // Not the lines it prints: they are a table of cache records.
            subprocess::run(
                prune_command(&program, &context),
                parse_total_line,
                |_| {},
                interrupted,
            )
        })
        .map_or_else(|reason| Section::skipped(TITLE, reason), section)
}

// Prints the name of the current context and the address of its daemon, taking DOCKER_HOST and
// DOCKER_CONTEXT into account. It doesn't connect to the daemon.
fn context_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    let format = "{{.Name}} {{.Endpoints.docker.Host}}";
    command.args(["context", "inspect", "--format", format]);
    command
}

// The name of the context printed by `context_command`, when its daemon is on this machine.
fn local_context(stdout: &str) -> Result<String, String> {
    match stdout.trim().split_once(' ') {
        Some((name, host)) if host.starts_with("unix://") => Ok(name.to_string()),
        Some((_, host)) => Err(format!(
            "Docker uses {host}: only a daemon on a local socket is cleaned"
        )),
        None => Err("cannot tell which Docker daemon is in use".to_string()),
    }
}

// The builder named after a context is the one inside its daemon. Without naming it, the
// command could go to another builder, chosen with BUILDX_BUILDER or `docker buildx use`, that
// may be on another machine.
fn prune_command(program: &Path, context: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["builder", "prune", "-a", "-f"])
        .env("BUILDX_BUILDER", context);
    command
}

fn last_line(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("docker failed")
        .to_string()
}

// The size in "Total:  6.025MB", which buildx prints last, or in "Total reclaimed space: 0B",
// from Docker without buildx.
fn parse_total_line(line: &str) -> Option<u64> {
    let size = line
        .strip_prefix("Total:")
        .or_else(|| line.strip_prefix("Total reclaimed space:"))?;
    parse_size(size.trim(), &SIZE_UNITS, 1000.0)
}

fn section(run: Run<u64>) -> Section {
    let mut section = Section::new(TITLE);
    let item = |status, freed| Item {
        label: LABEL.to_string(),
        status,
        size: freed,
        freed,
    };
    match run.outcome {
        Outcome::Done => match run.summary {
            Some(0) => {}
            Some(freed) => {
                section.items.push(item(Status::Cleaned, freed));
                section.notes.push("size as reported by Docker".to_string());
            }
            None => {
                section.items.push(item(Status::Cleaned, 0));
                section
                    .notes
                    .push("Docker did not report how much it freed".to_string());
            }
        },
        Outcome::Interrupted => section.interrupted = true,
        Outcome::Failed(reason) => section.items.push(item(Status::Failed(reason), 0)),
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_only_a_local_daemon() {
        assert_eq!(
            local_context("default unix:///var/run/docker.sock\n"),
            Ok("default".to_string())
        );
        for remote in ["ssh://me@server", "tcp://10.0.0.1:2375"] {
            assert_eq!(
                local_context(&format!("prod {remote}\n")),
                Err(format!(
                    "Docker uses {remote}: only a daemon on a local socket is cleaned"
                ))
            );
        }
        assert!(local_context("").is_err());
    }

    #[test]
    fn prunes_the_builder_of_the_context() {
        let command = prune_command(Path::new("/bin/docker"), "rootless");
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["builder", "prune", "-a", "-f"]);
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(
            envs,
            [("BUILDX_BUILDER".as_ref(), Some("rootless".as_ref()))]
        );
    }

    #[test]
    fn parses_the_total_of_buildx_and_of_the_legacy_builder() {
        assert_eq!(parse_total_line("Total:\t6.025MB"), Some(6_025_000));
        assert_eq!(parse_total_line("Total:\t0B"), Some(0));
        assert_eq!(
            parse_total_line("Total reclaimed space: 1.5GB"),
            Some(1_500_000_000)
        );
        for other in [
            "ID\t\tRECLAIMABLE\tSIZE\t\tLAST ACCESSED",
            "qw37lxchfwgqig0dvr3tzhtdk*\ttrue \t\t8.192kB   \t1 second ago",
            "Total:",
        ] {
            assert_eq!(parse_total_line(other), None, "{other:?}");
        }
    }

    fn done(summary: Option<u64>) -> Run<u64> {
        Run {
            outcome: Outcome::Done,
            summary,
            first_warning: None,
            warnings: 0,
        }
    }

    #[test]
    fn reports_what_docker_freed() {
        let cleaned = section(done(Some(5)));
        assert!(matches!(cleaned.items[0].status, Status::Cleaned));
        assert_eq!(cleaned.items[0].freed, 5);
        assert_eq!(cleaned.notes, ["size as reported by Docker"]);

        let nothing = section(done(Some(0)));
        assert!(nothing.items.is_empty() && nothing.notes.is_empty());

        let unknown = section(done(None));
        assert!(matches!(unknown.items[0].status, Status::Cleaned));
        assert_eq!(unknown.notes, ["Docker did not report how much it freed"]);
    }

    #[test]
    fn reports_failures_and_interruptions() {
        let failed = section(Run {
            outcome: Outcome::Failed("cannot connect".to_string()),
            ..done(Some(5))
        });
        assert!(
            matches!(&failed.items[0].status, Status::Failed(reason) if reason == "cannot connect")
        );
        assert_eq!(failed.items[0].freed, 0);

        let interrupted = section(Run {
            outcome: Outcome::Interrupted,
            ..done(None)
        });
        assert!(interrupted.interrupted && interrupted.items.is_empty());
    }
}
