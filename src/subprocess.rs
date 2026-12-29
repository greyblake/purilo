// Runs the programs that do the cleaning, and reads what they print.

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
use rustix::process::{Pid, Signal, kill_process};

use crate::interrupted;
use crate::keep::INTERRUPTED;
use crate::report::display_path;

// Longer lines of output are cut, so an endless line can't exhaust memory.
const MAX_LINE: usize = 4096;
// How often a running program is checked on.
const POLL: Duration = Duration::from_millis(100);

// The first program called `name` this user can run, in the absolute directories of $PATH,
// then in `fallback_dirs`. A relative directory (".", or an empty entry) is skipped, so one in
// the current directory is never run.
pub fn find_program(name: &str, fallback_dirs: &[PathBuf]) -> Option<PathBuf> {
    find_program_in(name, env::var_os("PATH").as_deref(), fallback_dirs)
}

fn find_program_in(
    name: &str,
    path_var: Option<&OsStr>,
    fallback_dirs: &[PathBuf],
) -> Option<PathBuf> {
    path_var
        .into_iter()
        .flat_map(env::split_paths)
        .chain(fallback_dirs.iter().cloned())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

// Follows symlinks: programs in Nix profiles are symlinks into the store.
fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && access(path, Access::EXEC_OK).is_ok()
}

// Runs a quick `command` to its end and returns what it printed to stdout. The error says why
// it failed; `failure_reason` picks that from stderr.
pub fn output(
    mut command: Command,
    failure_reason: impl FnOnce(&str) -> String,
) -> Result<String, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|err| cannot_run(&command, &err))?;
    match output.status.signal() {
        _ if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        // A Ctrl-C in the terminal reaches the program too.
        _ if interrupted() => Err(INTERRUPTED.to_string()),
        Some(signal) => Err(killed_by(&command, signal)),
        None => Err(failure_reason(&String::from_utf8_lossy(&output.stderr))),
    }
}

fn cannot_run(command: &Command, err: &io::Error) -> String {
    let program = display_path(Path::new(command.get_program()));
    format!("cannot run {program}: {err}")
}

fn killed_by(command: &Command, signal: i32) -> String {
    format!("{} was killed by signal {signal}", name(command))
}

fn name(command: &Command) -> String {
    let program = Path::new(command.get_program());
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    Interrupted,
    Failed(String),
}

// `S` is what the program's summary line says.
#[derive(Debug)]
pub struct Run<S> {
    pub outcome: Outcome,
    // The last summary line on either stream. Nix prints one even when it fails, so it is
    // only to be trusted when the outcome is Done.
    pub summary: Option<S>,
    pub first_warning: Option<String>,
    pub warnings: usize,
}

// What is kept from the output of one stream.
struct Output<S> {
    summary: Option<S>,
    // Without the "error: " prefix.
    first_error: Option<String>,
    last_line: String,
    first_warning: Option<String>,
    warnings: usize,
}

// Not derived: that would need `S: Default`.
impl<S> Default for Output<S> {
    fn default() -> Self {
        Self {
            summary: None,
            first_error: None,
            last_line: String::new(),
            first_warning: None,
            warnings: 0,
        }
    }
}

impl<S> Output<S> {
    // Nothing when the stream isn't captured.
    fn read(
        stream: Option<impl Read>,
        parse_summary: &impl Fn(&str) -> Option<S>,
        on_line: &impl Fn(&str),
    ) -> Self {
        let mut output = Self::default();
        let Some(stream) = stream else {
            return output;
        };
        for_each_line(stream, |line| {
            on_line(line);
            if let Some(summary) = parse_summary(line) {
                output.summary = Some(summary);
            }
            if output.first_error.is_none() {
                output.first_error = strip_level(line, "error: ").map(str::to_string);
            }
            if strip_level(line, "warning: ").is_some() {
                output.warnings += 1;
                output.first_warning.get_or_insert_with(|| line.to_string());
            }
            output.last_line.clear();
            output.last_line.push_str(line);
        });
        output
    }
}

// `line` without `level` ("error: ") in front of it: Nix writes it in lower case, Docker in
// upper case.
fn strip_level<'a>(line: &'a str, level: &str) -> Option<&'a str> {
    let (start, rest) = line.split_at_checked(level.len())?;
    start.eq_ignore_ascii_case(level).then_some(rest)
}

// Runs a `command` that may take long, passing every line it prints to `on_progress` and
// keeping the last one that `parse_summary` understands. When `cancelled` turns true while it
// runs, it gets a SIGTERM, so a signal sent to purilo alone (not to its process group) still
// stops e.g. a Nix collector that waits for the GC lock. Nix and Docker handle SIGTERM like
// SIGINT, stopping cleanly; unlike SIGINT, it is not ignored in a program started with `&`
// from a script. An error only when it can't be started.
pub fn run<S: Send>(
    mut command: Command,
    parse_summary: impl Fn(&str) -> Option<S> + Sync,
    on_progress: impl Fn(&str) + Sync,
    cancelled: impl Fn() -> bool,
) -> Result<Run<S>, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| cannot_run(&command, &err))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (parse_summary, on_progress) = (&parse_summary, &on_progress);

    // Both streams are read as they are written, so neither can fill up and block the child.
    // A stream whose reader can't be started is closed instead: writing to it then fails.
    let (status, stdout, stderr) = thread::scope(|scope| {
        let stdout = thread::Builder::new()
            .spawn_scoped(scope, move || {
                Output::read(stdout, parse_summary, on_progress)
            })
            .ok();
        let stderr = thread::Builder::new()
            .spawn_scoped(scope, move || {
                Output::read(stderr, parse_summary, on_progress)
            })
            .ok();
        let status = wait(&mut child, &cancelled);
        let joined = |reader: Option<thread::ScopedJoinHandle<Output<S>>>| {
            reader
                .and_then(|reader| reader.join().ok())
                .unwrap_or_default()
        };
        (status, joined(stdout), joined(stderr))
    });

    let outcome = match status {
        Err(err) => Outcome::Failed(format!("cannot wait for {}: {err}", name(&command))),
        Ok(status) if status.success() => Outcome::Done,
        // A Ctrl-C in the terminal reaches the program too.
        Ok(_) if cancelled() => Outcome::Interrupted,
        Ok(status) => Outcome::Failed(match status.signal() {
            Some(signal) => killed_by(&command, signal),
            None => failure_reason(&stderr)
                .unwrap_or_else(|| format!("{} failed with {status}", name(&command))),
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
fn failure_reason<S>(stderr: &Output<S>) -> Option<String> {
    let last_line = Some(&stderr.last_line).filter(|line| !line.is_empty());
    stderr.first_error.as_ref().or(last_line).cloned()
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

// "1.5 GiB" or "1.5GiB" in bytes. `units` start with bytes, and each is `base` times the one
// before. None for anything else, including a size that doesn't fit in u64.
pub fn parse_size(text: &str, units: &[&str], base: f64) -> Option<u64> {
    let number_end = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(number_end);
    let power = units.iter().position(|known| *known == unit.trim_start())?;
    let value: f64 = number.parse().ok()?;
    let bytes = (value * base.powi(i32::try_from(power).ok()?)).round();
    // u64::MAX as f64 is 2^64, the first value that doesn't fit.
    (bytes < u64::MAX as f64).then_some(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    const PROGRAM: &str = "cleaner";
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

    // The summary line the scripts below print.
    fn parse_freed(line: &str) -> Option<u64> {
        line.strip_prefix("freed ")?.parse().ok()
    }

    fn run_sh(script: &'static str) -> Run<u64> {
        within(move || run(sh(script), parse_freed, |_| {}, || false).unwrap())
    }

    fn lines_of(input: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for_each_line(input, |line| lines.push(line.to_string()));
        lines
    }

    #[test]
    fn parses_sizes() {
        const BINARY: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
        let parse_size = |text| parse_size(text, &BINARY, 1024.0);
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
    fn parses_sizes_in_other_units() {
        let units = ["B", "kB", "MB"];
        assert_eq!(
            super::parse_size("6.025MB", &units, 1000.0),
            Some(6_025_000)
        );
        assert_eq!(super::parse_size("6.025MiB", &units, 1000.0), None);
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
            find_program_in(PROGRAM, Some(&path_var(&[&a, &b])), &[]),
            Some(in_b.clone())
        );
        let in_a = program_in(&a, 0o755);
        assert_eq!(
            find_program_in(PROGRAM, Some(&path_var(&[&a, &b])), &[]),
            Some(in_a.clone())
        );
        assert_eq!(
            find_program_in(PROGRAM, Some(&path_var(&[&a])), &fallback),
            Some(in_a)
        );
        assert_eq!(find_program_in(PROGRAM, None, &fallback), Some(in_b));
        assert_eq!(find_program_in(PROGRAM, Some(OsStr::new("")), &[]), None);
        assert_eq!(find_program_in(PROGRAM, None, &[]), None);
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

        let found = find_program_in(PROGRAM, Some(&path_var(&[&plain, &dir, &link, &good])), &[]);
        assert_eq!(found, Some(link.join(PROGRAM)));
        let found = find_program_in(PROGRAM, Some(&path_var(&[&plain, &dir])), &[]);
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

        assert_eq!(
            find_program_in(PROGRAM, Some(relative.as_os_str()), &[]),
            None
        );
        assert_eq!(find_program_in(PROGRAM, None, &[relative]), None);
    }

    #[test]
    fn reads_the_summary_from_either_stream() {
        let on_stdout = run_sh("echo 'deleting x' >&2; echo 'freed 3'; echo done");
        assert_eq!(on_stdout.outcome, Outcome::Done);
        assert_eq!(on_stdout.summary, Some(3));

        // Determinate Nix.
        let on_stderr = run_sh("echo 'freed 4' >&2");
        assert_eq!(on_stderr.summary, Some(4));

        let none = run_sh("echo done");
        assert_eq!((none.outcome, none.summary), (Outcome::Done, None));
    }

    #[test]
    fn shows_progress_without_colors() {
        let lines = within(|| {
            let lines = Mutex::new(Vec::new());
            run(
                sh("printf '\\033[1mdeleting x\\033[0m\\n' >&2; echo out"),
                parse_freed,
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
        let with_error = run_sh(
            "echo 'finding roots' >&2; echo 'error: cannot connect' >&2; \
             echo '  trace' >&2; echo 'freed 9'; exit 1",
        );
        assert_eq!(with_error.outcome, Outcome::Failed("cannot connect".into()));

        let upper_case = run_sh("echo 'ERROR: cannot connect' >&2; echo >&2; echo x >&2; exit 1");
        assert_eq!(upper_case.outcome, Outcome::Failed("cannot connect".into()));

        let last_line = run_sh("echo first >&2; echo 'Killed' >&2; exit 2");
        assert_eq!(last_line.outcome, Outcome::Failed("Killed".into()));

        let silent = run_sh("exit 3");
        assert_eq!(
            silent.outcome,
            Outcome::Failed("sh failed with exit status: 3".into())
        );

        let killed = run_sh("kill -9 $$");
        assert_eq!(
            killed.outcome,
            Outcome::Failed("sh was killed by signal 9".into())
        );
    }

    #[test]
    fn counts_warnings() {
        let run =
            run_sh("echo 'warning: cannot delete a' >&2; echo 'WARNING: cannot delete b' >&2");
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
            let run = run(
                sh(
                    "seq 200000; seq 200000 >&2; head -c 2000000 /dev/zero | tr '\\0' x; \
                    head -c 2000000 /dev/zero | tr '\\0' x >&2; \
                    echo; echo 'freed 1024'",
                ),
                parse_freed,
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
        assert_eq!(run.summary, Some(1024));
    }

    #[test]
    fn fails_to_start_a_missing_program() {
        let missing = || Command::new("/nonexistent/cleaner");
        let reason = "cannot run /nonexistent/cleaner: No such file or directory (os error 2)";
        assert_eq!(
            run(missing(), parse_freed, |_| {}, || false).unwrap_err(),
            reason
        );
        assert_eq!(output(missing(), str::to_string).unwrap_err(), reason);
    }

    #[test]
    fn returns_the_output_or_why_there_is_none() {
        let output = |script| output(sh(script), |stderr| format!("because {}", stderr.trim()));
        assert_eq!(output("echo noise >&2; echo out"), Ok("out\n".into()));
        assert_eq!(
            output("echo out; echo no >&2; exit 1"),
            Err("because no".into())
        );
        assert_eq!(
            output("kill -9 $$"),
            Err("sh was killed by signal 9".into())
        );
    }

    #[test]
    fn stops_the_program_when_cancelled() {
        let started = Instant::now();
        let outcome = within(|| {
            let ready = AtomicBool::new(false);
            let run = run(
                sh("echo ready >&2; exec sleep 60"),
                parse_freed,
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
}
