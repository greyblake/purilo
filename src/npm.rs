// Empties the npm cache with `npm cache clean --force`, when npm is installed.
//
// npm removes only the packages and registry responses it downloaded, <cache>/_cacache, and
// downloads them again when needed. What else is in its cache directory (packages installed by
// `npx`, logs) stays.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cache_dir;
use crate::disk_usage::DiskUsage;
use crate::progress::Progress;
use crate::report::Section;
use crate::subprocess::{self, find_program};
use crate::{interrupted, non_empty_env};

const TITLE: &str = "npm cache";

pub fn clean(usage: &mut DiskUsage, progress: &Progress) -> Section {
    let Some(program) = find_program("npm", &[]) else {
        return Section::new(TITLE);
    };
    progress.set(TITLE, "looking for it");
    let content_dir =
        match npm(&program, &["config", "get", "cache"]).and_then(|stdout| content_dir(&stdout)) {
            Ok(dir) => dir,
            Err(_) if interrupted() => {
                return Section {
                    interrupted: true,
                    ..Section::new(TITLE)
                };
            }
            Err(reason) => {
                let reason = format!("cannot tell where the npm cache is: {reason}");
                return Section::skipped(TITLE, reason);
            }
        };
    // npm doesn't tell how much it freed, so the directory is measured.
    cache_dir::clean(TITLE, &content_dir, usage, progress, |_| {
        npm(&program, &["cache", "clean", "--force"]).map(drop)
    })
}

// Runs npm in the home directory: a project's .npmrc in the current one may set another cache.
fn npm(program: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(home) = non_empty_env("HOME") {
        command.current_dir(home);
    }
    subprocess::output(command, failure_reason)
}

// What `npm cache clean` removes, from the output of `npm config get cache`.
fn content_dir(stdout: &str) -> Result<PathBuf, String> {
    let cache = Path::new(stdout.trim());
    if cache.is_absolute() {
        Ok(cache.join("_cacache"))
    } else {
        Err(format!("npm printed {:?}", stdout.trim()))
    }
}

// npm spreads an error over several lines ("npm error code EACCES", "npm error path /x"), the
// first ones telling the most. Older versions write "npm ERR!".
fn failure_reason(stderr: &str) -> String {
    const LINES: usize = 3;
    let error: Vec<_> = stderr
        .lines()
        .filter_map(|line| {
            line.strip_prefix("npm error ")
                .or_else(|| line.strip_prefix("npm ERR! "))
        })
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(LINES)
        .collect();
    if !error.is_empty() {
        return error.join(", ");
    }
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("npm failed")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_npm_removes() {
        assert_eq!(
            content_dir("/home/me/.npm\n"),
            Ok(PathBuf::from("/home/me/.npm/_cacache"))
        );
        assert_eq!(
            content_dir("undefined\n"),
            Err("npm printed \"undefined\"".to_string())
        );
        assert!(content_dir("").is_err());
    }

    #[test]
    fn takes_the_first_error_lines_as_the_failure_reason() {
        let npm_11 = "npm warn using --force Recommended protections disabled.
npm error code EACCES
npm error syscall unlink
npm error path /home/me/.npm/_cacache/x
npm error errno -13
npm error
npm error Your cache folder contains root-owned files, due to a bug in
";
        assert_eq!(
            failure_reason(npm_11),
            "code EACCES, syscall unlink, path /home/me/.npm/_cacache/x"
        );
        assert_eq!(
            failure_reason("npm ERR! code EACCES\nnpm ERR! \n"),
            "code EACCES"
        );
        assert_eq!(
            failure_reason("/usr/bin/env: 'node': No such file or directory\n\n"),
            "/usr/bin/env: 'node': No such file or directory"
        );
        assert_eq!(failure_reason(""), "npm failed");
    }
}
