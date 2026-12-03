// Collects garbage in the Nix store with `nix-collect-garbage`, when Nix is installed.
//
// Nix deletes only store paths that no registered GC root refers to: profile generations,
// registered `result` links, nix-direnv roots and store files of running programs keep theirs.
// Old generations are not deleted (no `-d`), so rollbacks keep working. It always collects
// this machine's default store, whatever NIX_REMOTE or nix.conf say, and the whole of it: in a
// multi-user install that includes what other users built.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use console::strip_ansi_codes;
use rustix::fs::{Access, access};
use rustix::process::{Pid, Signal, geteuid, kill_process};

use crate::disk_usage::DiskUsage;
use crate::progress::Progress;
use crate::report::{Item, Section, Status, display_path};
use crate::{interrupted, non_empty_env};

const TITLE: &str = "Nix store";
const PROGRAM: &str = "nix-collect-garbage";
// Not the store itself: only what is unreachable in it is removed.
const LABEL: &str = "unreachable paths in /nix/store";
// Longer lines of output are cut, so an endless line can't exhaust memory.
const MAX_LINE: usize = 4096;
// How often the running collector is checked on.
const POLL: Duration = Duration::from_millis(100);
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
    let Some(program) = find_program(env::var_os("PATH").as_deref(), &fallback_dirs()) else {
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
    match collect_garbage(
        command(&program),
        |line| progress.set(TITLE, line),
        interrupted,
    ) {
        Ok(run) => section(run),
        Err(err) => {
            let reason = format!("cannot run {}: {err}", display_path(&program));
            Section::skipped(TITLE, reason)
        }
    }
}

// The first `nix-collect-garbage` this user can run, in the absolute directories of
// `path_var` ($PATH), then in `fallback_dirs`. A relative directory (".", or an empty entry)
// is skipped, so one in the current directory is never run.
fn find_program(path_var: Option<&OsStr>, fallback_dirs: &[PathBuf]) -> Option<PathBuf> {
    path_var
        .into_iter()
        .flat_map(env::split_paths)
        .chain(fallback_dirs.iter().cloned())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(PROGRAM))
        .find(|candidate| is_executable(candidate))
}

fn custom_layout(is_set: impl Fn(&str) -> bool) -> Option<&'static str> {
    LAYOUT_VARS.into_iter().find(|name| is_set(name))
}

// Follows symlinks: programs in Nix profiles are symlinks into the store.
fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && access(path, Access::EXEC_OK).is_ok()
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

#[derive(Debug, PartialEq)]
enum Outcome {
    Done,
    Interrupted,
    Failed(String),
}

#[derive(Debug)]
struct Run {
    outcome: Outcome,
    // The last summary line on either stream. Nix prints one even when it fails, so it is
    // only to be trusted when the outcome is Done.
    summary: Option<Summary>,
    first_warning: Option<String>,
    warnings: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    paths: u64,
    // Nix's estimate of what deleting them freed.
    freed: u64,
}

// What is kept from the output of one stream.
#[derive(Default)]
struct Output {
    summary: Option<Summary>,
    // Without the "error: " prefix.
    first_error: Option<String>,
    last_line: String,
    first_warning: Option<String>,
    warnings: usize,
}

impl Output {
    // Nothing when the stream isn't captured.
    fn read(stream: Option<impl Read>, on_line: &impl Fn(&str)) -> Self {
        let mut output = Self::default();
        let Some(stream) = stream else {
            return output;
        };
        for_each_line(stream, |line| {
            on_line(line);
            if let Some(summary) = parse_summary_line(line) {
                output.summary = Some(summary);
            }
            if output.first_error.is_none() {
                output.first_error = line.strip_prefix("error: ").map(str::to_string);
            }
            if line.starts_with("warning: ") {
                output.warnings += 1;
                output.first_warning.get_or_insert_with(|| line.to_string());
            }
            output.last_line.clear();
            output.last_line.push_str(line);
        });
        output
    }
}

// Runs `command`, passing every line it prints to `on_progress`. When `cancelled` turns true
// while it runs, it gets a SIGTERM, so a signal sent to purilo alone (not to its process
// group) still stops a collector that waits for the GC lock. Nix handles SIGTERM like SIGINT,
// stopping cleanly; unlike SIGINT, it is not ignored in a program started with `&` from a
// script. An error only when it can't be started.
fn collect_garbage(
    mut command: Command,
    on_progress: impl Fn(&str) + Sync,
    cancelled: impl Fn() -> bool,
) -> io::Result<Run> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let on_progress = &on_progress;

    // Both streams are read as they are written, so neither can fill up and block the child.
    // A stream whose reader can't be started is closed instead: writing to it then fails.
    let (status, stdout, stderr) = thread::scope(|scope| {
        let stdout = thread::Builder::new()
            .spawn_scoped(scope, move || Output::read(stdout, on_progress))
            .ok();
        let stderr = thread::Builder::new()
            .spawn_scoped(scope, move || Output::read(stderr, on_progress))
            .ok();
        let status = wait(&mut child, &cancelled);
        let joined = |reader: Option<thread::ScopedJoinHandle<Output>>| {
            reader
                .and_then(|reader| reader.join().ok())
                .unwrap_or_default()
        };
        (status, joined(stdout), joined(stderr))
    });

    let outcome = match status {
        Err(err) => Outcome::Failed(format!("cannot wait for {PROGRAM}: {err}")),
        Ok(status) if status.success() => Outcome::Done,
        // A Ctrl-C in the terminal reaches nix too.
        Ok(_) if cancelled() => Outcome::Interrupted,
        Ok(status) => Outcome::Failed(match status.signal() {
            Some(signal) => format!("{PROGRAM} was killed by signal {signal}"),
            None => failure_reason(&stderr, status),
        }),
    };
    Ok(Run {
        outcome,
        summary: stdout.summary.or(stderr.summary),
        first_warning: stderr.first_warning,
        warnings: stderr.warnings,
    })
}

// Waits for the child to exit, sending it SIGTERM once when `cancelled` turns true. After an
// error (ECHILD: SIGCHLD is ignored, so the child was reaped as it exited) it isn't signalled,
// since its PID may name another process by then.
fn wait(child: &mut Child, cancelled: &impl Fn() -> bool) -> io::Result<ExitStatus> {
    let mut signalled = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if !signalled && cancelled() {
            // Still running a moment ago and not reaped, so the PID is still the child's.
            let _ = kill_process(Pid::from_child(child), Signal::TERM);
            signalled = true;
        }
        thread::sleep(POLL);
    }
}

// The first `error: ` line; the lines after it can be traces or notes.
fn failure_reason(stderr: &Output, status: ExitStatus) -> String {
    if let Some(error) = &stderr.first_error {
        return error.clone();
    }
    if !stderr.last_line.is_empty() {
        return stderr.last_line.clone();
    }
    format!("{PROGRAM} failed with {status}")
}

// Calls `on_line` with every non-empty line of `reader`, trimmed and without ANSI codes. A line
// is cut to MAX_LINE bytes. Stops at the end, or on a read error: dropping the pipe then makes
// the writer fail instead of block.
fn for_each_line(reader: impl Read, mut on_line: impl FnMut(&str)) {
    let mut emit = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes);
        let text = strip_ansi_codes(&text);
        let line = text.trim();
        if !line.is_empty() {
            on_line(line);
        }
    };

    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        let buffer = match reader.fill_buf() {
            Ok([]) => break,
            Ok(buffer) => buffer,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let (end, newline) = match buffer.iter().position(|&byte| byte == b'\n') {
            Some(end) => (end, true),
            None => (buffer.len(), false),
        };
        let room = MAX_LINE.saturating_sub(line.len());
        line.extend_from_slice(&buffer[..end.min(room)]);
        reader.consume(end + usize::from(newline));
        if newline {
            emit(&line);
            line.clear();
        }
    }
    emit(&line);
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
        freed: parse_size(size)?,
    })
}

// "1.5 GiB" (current Nix), "0.25 MiB" (older Nix), "0.00MiB" (Lix) or "512 B", in bytes.
// None for anything else, including a size that doesn't fit in u64.
fn parse_size(text: &str) -> Option<u64> {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let number_end = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(number_end);
    let power = UNITS.iter().position(|known| *known == unit.trim_start())?;
    let value: f64 = number.parse().ok()?;
    let bytes = (value * 1024_f64.powi(i32::try_from(power).ok()?)).round();
    // u64::MAX as f64 is 2^64, the first value that doesn't fit.
    (bytes < u64::MAX as f64).then_some(bytes as u64)
}

fn section(run: Run) -> Section {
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
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    const GIB: u64 = 1 << 30;
    const DEADLINE: Duration = Duration::from_secs(10);

    // Fails the test instead of hanging it.
    fn within<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(run());
        });
        receiver
            .recv_timeout(DEADLINE)
            .expect("did not finish in time")
    }

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn run(script: &'static str) -> Run {
        within(move || collect_garbage(sh(script), |_| {}, || false).unwrap())
    }

    fn lines_of(input: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for_each_line(input, |line| lines.push(line.to_string()));
        lines
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("0.0 KiB"), Some(0));
        assert_eq!(parse_size("512 B"), Some(512));
        assert_eq!(parse_size("1.5 GiB"), Some(GIB + GIB / 2));
        assert_eq!(parse_size("0.25 MiB"), Some(256 * 1024));
        assert_eq!(parse_size("0.00MiB"), Some(0));
        assert_eq!(
            parse_size("15.9 EiB"),
            Some((15.9 * (1u64 << 60) as f64) as u64)
        );
        for invalid in [
            "1.5 GB",
            "-1 MiB",
            "NaN MiB",
            "inf MiB",
            "1e3 MiB",
            "1.2.3 MiB",
            "16.0 EiB",
            "abc",
            "12",
            "",
            " MiB",
        ] {
            assert_eq!(parse_size(invalid), None, "{invalid:?}");
        }
    }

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
    fn reads_lines_without_colors_and_blanks() {
        let lines = lines_of(b"a\r\n\x1b[31;1merror:\x1b[0m x\n\n  \n\xffok\nlast");
        assert_eq!(lines, ["a", "error: x", "\u{fffd}ok", "last"]);
    }

    // Returns its chunks one per read, each after a read interrupted by a signal.
    struct Interrupting(Vec<&'static [u8]>, bool);

    impl Read for Interrupting {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.0.is_empty() {
                return Ok(0);
            }
            let chunk = self.0.remove(0);
            buffer[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn retries_interrupted_reads() {
        let mut lines = Vec::new();
        let reader = Interrupting(vec![b"one li", b"ne\ntwo\n"], false);
        for_each_line(reader, |line| lines.push(line.to_string()));
        assert_eq!(lines, ["one line", "two"]);
    }

    #[test]
    fn cuts_long_lines() {
        let mut input = vec![b'x'; 1 << 20];
        input.extend_from_slice(b"\nnext\n");
        let lines = lines_of(&input);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_LINE);
        assert_eq!(lines[1], "next");
    }

    // Under target/: /tmp may be mounted noexec.
    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).unwrap()
    }

    fn program_in(dir: &Path, mode: u32) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(PROGRAM);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn path_var(dirs: &[&Path]) -> std::ffi::OsString {
        env::join_paths(dirs).unwrap()
    }

    #[test]
    fn finds_the_program_in_path_first() {
        let tmp = scratch();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let in_b = program_in(&b, 0o755);
        let fallback = [b.clone()];

        assert_eq!(
            find_program(Some(&path_var(&[&a, &b])), &[]),
            Some(in_b.clone())
        );
        let in_a = program_in(&a, 0o755);
        assert_eq!(
            find_program(Some(&path_var(&[&a, &b])), &[]),
            Some(in_a.clone())
        );
        assert_eq!(find_program(Some(&path_var(&[&a])), &fallback), Some(in_a));
        assert_eq!(find_program(None, &fallback), Some(in_b));
        assert_eq!(find_program(Some(OsStr::new("")), &[]), None);
        assert_eq!(find_program(None, &[]), None);
    }

    #[test]
    fn skips_what_is_not_an_executable_file() {
        let tmp = scratch();
        let (plain, dir, link, good) = (
            tmp.path().join("plain"),
            tmp.path().join("dir"),
            tmp.path().join("link"),
            tmp.path().join("good"),
        );
        program_in(&plain, 0o644);
        fs::create_dir_all(dir.join(PROGRAM)).unwrap();
        let in_good = program_in(&good, 0o755);
        fs::create_dir_all(&link).unwrap();
        symlink(&in_good, link.join(PROGRAM)).unwrap();

        let found = find_program(Some(&path_var(&[&plain, &dir, &link, &good])), &[]);
        assert_eq!(found, Some(link.join(PROGRAM)));
        let found = find_program(Some(&path_var(&[&plain, &dir])), &[]);
        assert_eq!(found, None);
    }

    #[test]
    fn skips_relative_directories() {
        // Cargo runs tests in the package directory.
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = scratch();
        program_in(tmp.path(), 0o755);
        let relative = tmp.path().strip_prefix(manifest_dir).unwrap().to_path_buf();
        assert!(relative.join(PROGRAM).exists());

        assert_eq!(find_program(Some(relative.as_os_str()), &[]), None);
        assert_eq!(find_program(None, &[relative]), None);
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

    #[test]
    fn reads_the_summary_from_either_stream() {
        let on_stdout = run("echo 'deleting x' >&2; echo '2 store paths deleted, 1.5 GiB freed'");
        assert_eq!(on_stdout.outcome, Outcome::Done);
        assert_eq!(on_stdout.summary.map(|s| s.freed), Some(GIB + GIB / 2));

        // Determinate Nix.
        let on_stderr = run("echo '2 store paths deleted, 1.0 MiB freed' >&2");
        assert_eq!(on_stderr.summary.map(|s| s.freed), Some(1 << 20));

        let none = run("echo done");
        assert_eq!((none.outcome, none.summary), (Outcome::Done, None));
    }

    #[test]
    fn shows_progress_without_colors() {
        let lines = within(|| {
            let lines = Mutex::new(Vec::new());
            collect_garbage(
                sh("printf '\\033[1mdeleting x\\033[0m\\n' >&2; echo out"),
                |line| lines.lock().unwrap().push(line.to_string()),
                || false,
            )
            .unwrap();
            let mut lines = lines.into_inner().unwrap();
            lines.sort();
            lines
        });
        assert_eq!(lines, ["deleting x", "out"]);
    }

    #[test]
    fn tells_why_it_failed() {
        let with_error = run(
            "echo 'finding roots' >&2; echo 'error: cannot connect' >&2; \
             echo '  trace' >&2; echo '9 store paths deleted, 1.0 GiB freed'; exit 1",
        );
        assert_eq!(with_error.outcome, Outcome::Failed("cannot connect".into()));
        // Printed anyway; not to be credited.
        assert!(with_error.summary.is_some());
        assert_eq!(section(with_error).items[0].freed, 0);

        let last_line = run("echo first >&2; echo 'Killed' >&2; exit 2");
        assert_eq!(last_line.outcome, Outcome::Failed("Killed".into()));

        let silent = run("exit 3");
        assert_eq!(
            silent.outcome,
            Outcome::Failed(format!("{PROGRAM} failed with exit status: 3"))
        );

        let killed = run("kill -9 $$");
        assert_eq!(
            killed.outcome,
            Outcome::Failed(format!("{PROGRAM} was killed by signal 9"))
        );
    }

    #[test]
    fn counts_warnings() {
        let run = run("echo 'warning: cannot delete a' >&2; echo 'warning: cannot delete b' >&2");
        assert_eq!(
            run.first_warning.as_deref(),
            Some("warning: cannot delete a")
        );
        assert_eq!(run.warnings, 2);
    }

    #[test]
    fn does_not_block_on_a_lot_of_output() {
        let (run, lines, long_lines) = within(|| {
            let (lines, long_lines) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let run = collect_garbage(
                sh(
                    "seq 200000; seq 200000 >&2; head -c 2000000 /dev/zero | tr '\\0' x; \
                    head -c 2000000 /dev/zero | tr '\\0' x >&2; \
                    echo; echo '1 store path deleted, 1.0 KiB freed'",
                ),
                |line| {
                    lines.fetch_add(1, Ordering::Relaxed);
                    if line.len() == MAX_LINE {
                        long_lines.fetch_add(1, Ordering::Relaxed);
                    }
                },
                || false,
            );
            (run.unwrap(), lines.into_inner(), long_lines.into_inner())
        });
        // On each stream 200000 numbers and a cut line, far more than a pipe holds; the summary.
        assert_eq!((lines, long_lines), (400_003, 2));
        assert_eq!(run.outcome, Outcome::Done);
        assert_eq!(
            run.summary,
            Some(Summary {
                paths: 1,
                freed: 1024
            })
        );
    }

    #[test]
    fn fails_to_start_a_missing_program() {
        let missing = Command::new("/nonexistent/nix-collect-garbage");
        assert!(collect_garbage(missing, |_| {}, || false).is_err());
    }

    #[test]
    fn stops_the_collector_when_cancelled() {
        let started = Instant::now();
        let outcome = within(|| {
            let ready = AtomicBool::new(false);
            let run = collect_garbage(
                sh("echo ready >&2; exec sleep 60"),
                |line| {
                    if line == "ready" {
                        ready.store(true, Ordering::Relaxed);
                    }
                },
                || ready.load(Ordering::Relaxed),
            );
            run.unwrap().outcome
        });
        assert_eq!(outcome, Outcome::Interrupted);
        assert!(started.elapsed() < DEADLINE);
    }

    fn done(summary: Option<Summary>) -> Run {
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
