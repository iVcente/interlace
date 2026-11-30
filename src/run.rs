//! Running ffmpeg and streaming progress back to the caller.
//!
//! We spawn ffmpeg as a child process with `-progress pipe:1`, which makes it
//! emit machine-readable `key=value` progress blocks on stdout — far easier to
//! parse than the human-readable stats it writes to stderr. A background thread
//! reads those blocks and forwards `Progress` values over an `mpsc` channel; a
//! second thread drains stderr so we can surface *why* a run failed. The caller
//! (a CLI today, the egui UI later) just consumes `RunUpdate`s from the channel.
//!
//! No async runtime: plain threads + a channel keep the dependency surface small.
//!
//! A model-driven run that could misinterleave (`check::needed`) carries a
//! `check::Plan`: once ffmpeg succeeds, the same job goes on to check the output
//! (`RunUpdate::Checking`), so Cancel and the progress bar cover both steps.

use crate::check;
use crate::model::Project;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;

/// A single progress sample, one per ffmpeg progress block.
#[derive(Debug, Clone)]
pub struct Progress {
    /// Position in the output measured in seconds.
    pub out_time_secs: f64,
    /// Bytes written so far, if ffmpeg reported it.
    pub total_size: Option<u64>,
    /// Encoding speed as a multiple of realtime (e.g. `1.5` for `1.5x`).
    pub speed: Option<f64>,
    /// Completion in `0.0..=1.0`, if the input duration was known up front.
    pub fraction: Option<f64>,
}

/// Details of a failed run, assembled for a legible error message.
#[derive(Debug, Clone)]
pub struct RunFailure {
    pub code: Option<i32>,
    /// The tail of ffmpeg's stderr — where the actual error almost always is.
    pub stderr_tail: String,
}

/// What the run thread reports over the channel.
#[derive(Debug, Clone)]
pub enum RunUpdate {
    Progress(Progress),
    /// ffmpeg is done and the output is being checked; the fraction checked so
    /// far, when the duration is known.
    Checking { fraction: Option<f64> },
    /// The job is over. `check` says how the check after it went: `NotRun`
    /// when ffmpeg failed or the run didn't need one.
    Finished { result: Result<(), RunFailure>, check: check::Outcome },
}

/// How a model-driven run is launched.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// The user confirmed replacing an existing output (`-y`).
    pub overwrite: bool,
    /// Add `-max_interleave_delta 0`, which makes ffmpeg keep every track next
    /// to its video however long it waits, at the cost of memory. Only the
    /// Remux again of a run that failed its check sets it.
    pub strict_interleave: bool,
    /// Check the output once ffmpeg succeeds, if set.
    pub check: Option<check::Plan>,
}

/// A launched ffmpeg job: its update channel, plus a way to stop it early.
pub struct RunHandle {
    /// Progress samples, then exactly one `Finished`.
    pub rx: Receiver<RunUpdate>,
    /// The child process, shared with the thread that waits on it. `None` only
    /// for the test-built handles that have no process behind them.
    /// The check's ffprobe takes ffmpeg's place in it once ffmpeg is done.
    child: Option<Arc<Mutex<Child>>>,
    /// Set by `cancel`, so the check doesn't start a process after it.
    cancelled: Arc<AtomicBool>,
}

impl RunHandle {
    /// Kill the running process (ffmpeg, or the check's ffprobe). The run thread
    /// still reports `Finished`, so callers keep draining `rx` as usual.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = &self.child
            && let Ok(mut child) = child.lock()
        {
            let _ = child.kill();
        }
    }

    /// A handle with no process behind it, fed by the caller's sender.
    #[cfg(test)]
    pub fn detached(rx: Receiver<RunUpdate>) -> Self {
        Self { rx, child: None, cancelled: Arc::default() }
    }
}

/// Spawn ffmpeg to render `project` and return a channel of updates.
///
/// `ffmpeg` is the program to invoke (a bare `"ffmpeg"` resolves via PATH).
/// `overwrite` reflects the user's confirmed decision: with it `false`, an
/// existing output is an error caught *here* rather than a hang inside ffmpeg's
/// interactive prompt. Either way we pass `-nostdin` so ffmpeg can never block
/// waiting on input.
pub fn run(ffmpeg: &str, project: &Project, options: RunOptions) -> Result<RunHandle, String> {
    // Pre-check existence ourselves (the UI will confirm before calling us).
    if !options.overwrite && project.output.exists() {
        return Err(format!(
            "output already exists: {}",
            project.output.display()
        ));
    }

    let args = run_args(project, &options);
    spawn(ffmpeg, args, project.duration_secs, options.check)
}

/// The full argv of a model-driven run: global options first, then the
/// project's own `-i … -map … output`, with `-max_interleave_delta 0` before the
/// output path when `options` asks for it.
fn run_args(project: &Project, options: &RunOptions) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(), // drop per-frame noise, keep warnings + errors
        "-nostdin".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    if options.overwrite {
        args.push("-y".into());
    }
    let mut command = project.to_args();
    if options.strict_interleave {
        // An output option, so it goes right before the output path.
        let output = command.pop();
        command.extend(["-max_interleave_delta".into(), "0".into()]);
        command.extend(output);
    }
    args.extend(command);
    args
}

/// Run a user-edited command verbatim — the "escape hatch". `args` are the
/// tokens *after* the program name (see [`tokenize`]); the caller supplies the
/// ffmpeg binary, so the configured path still wins over whatever program name
/// the user typed. We prepend only the flags needed to drive the progress bar
/// and keep ffmpeg from blocking on input — everything else (including `-y` and
/// the output path) is left exactly as the user wrote it.
pub fn run_raw(
    ffmpeg: &str,
    user_args: Vec<String>,
    duration: Option<f64>,
) -> Result<RunHandle, String> {
    if user_args.is_empty() {
        return Err("the edited command is empty".into());
    }
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-progress".into(),
        "pipe:1".into(),
    ];
    args.extend(user_args);
    spawn(ffmpeg, args, duration, None)
}

/// Render a preview clip from `Project::preview_args`. The clip goes to a
/// throwaway temp path, so `-y` is always safe; `len` is the clip length, which
/// is what ffmpeg's `out_time` counts toward.
pub fn run_preview(ffmpeg: &str, preview_args: Vec<String>, len: f64) -> Result<RunHandle, String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-y".into(),
    ];
    args.extend(preview_args);
    spawn(ffmpeg, args, Some(len), None)
}

/// Open `path` in the user's default app for its type (the media player, for a
/// preview clip). Fire-and-forget: Explorer hands the file off and returns a
/// non-zero code even on success, so only a failure to launch is reported.
#[cfg(windows)]
pub fn open_in_default_app(path: &std::path::Path) -> Result<(), String> {
    Command::new("explorer")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open {}: {e}", path.display()))
}

/// Open Explorer on `path`'s folder with the file selected. Fire-and-forget,
/// like [`open_in_default_app`].
///
/// Explorer only selects an absolute path with backslashes; anything else (say
/// `demo/media\x.mkv`, from a file given relative on the command line) makes it
/// open the user's default folder instead, so the path is made absolute first.
#[cfg(windows)]
pub fn show_in_folder(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let path = &std::path::absolute(path).map_err(|e| format!("could not resolve {}: {e}", path.display()))?;
    // `/select,<path>` must reach Explorer as one argument, unquoted after the
    // comma; Rust's own quoting would wrap the whole thing and break it.
    Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open the folder of {}: {e}", path.display()))
}

/// Non-Windows fallback: open the containing folder without selecting.
#[cfg(not(windows))]
pub fn show_in_folder(path: &std::path::Path) -> Result<(), String> {
    open_in_default_app(path.parent().unwrap_or(path))
}

/// Non-Windows fallback, unused by the shipped build.
#[cfg(not(windows))]
pub fn open_in_default_app(path: &std::path::Path) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open {}: {e}", path.display()))
}

/// Launch ffmpeg with the fully-assembled `args` and stream updates back, then
/// check the output with `check` if ffmpeg succeeded. Shared by [`run`]
/// (model-driven), [`run_raw`] (escape hatch) and [`run_preview`].
fn spawn(
    ffmpeg: &str,
    args: Vec<String>,
    duration: Option<f64>,
    check: Option<check::Plan>,
) -> Result<RunHandle, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(&mut cmd);

    let mut child: Child = cmd
        .spawn()
        .map_err(|e| format!("could not launch ffmpeg (`{ffmpeg}`): {e}"))?;

    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");

    // Drain stderr on its own thread so a full pipe can't deadlock the child.
    let stderr_handle = thread::spawn(move || read_to_lines(stderr));

    let child = Arc::new(Mutex::new(child));
    let waiter = Arc::clone(&child);
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancelled);
    let (tx, rx) = channel();
    thread::spawn(move || {
        // Forward every progress block as it arrives.
        drive_progress(BufReader::new(stdout), duration, |p| {
            let _ = tx.send(RunUpdate::Progress(p));
        });

        // stdout closed → the process is finishing; collect its verdict.
        // Locked only now, so `RunHandle::cancel` can kill it while it runs.
        let status = match waiter.lock() {
            Ok(mut child) => child.wait(),
            Err(_) => Err(std::io::Error::other("the run lock was poisoned")),
        };
        let stderr_lines = stderr_handle.join().unwrap_or_default();
        let result = match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(RunFailure {
                code: s.code(),
                stderr_tail: tail(&stderr_lines, 200),
            }),
            Err(e) => Err(RunFailure {
                code: None,
                stderr_tail: format!("could not wait on ffmpeg: {e}"),
            }),
        };
        let check = match (&result, check) {
            (Ok(()), Some(plan)) => {
                let _ = tx.send(RunUpdate::Checking { fraction: None });
                check::run(&plan, &waiter, &stop, |fraction| {
                    let _ = tx.send(RunUpdate::Checking { fraction });
                })
            }
            _ => check::Outcome::NotRun,
        };
        let _ = tx.send(RunUpdate::Finished { result, check });
    });

    Ok(RunHandle { rx, child: Some(child), cancelled })
}

/// Make this process's PATH what a freshly started program would get: the
/// system PATH followed by the user's, as stored in the registry, with
/// `%VARIABLES%` expanded. A program keeps the PATH it was started with, so
/// without this a binary installed while interlace is open stays invisible
/// until a restart. Folders that no longer exist are kept, as Windows keeps
/// them; lookups skip them. Leaves PATH alone if the registry can't be read.
#[cfg(windows)]
pub fn refresh_path() {
    const SYSTEM: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
    const USER: &str = r"HKCU\Environment";
    let parts: Vec<String> = [SYSTEM, USER].iter().filter_map(|key| registry_path(key)).collect();
    if parts.is_empty() {
        return;
    }
    let path = expand_env(&parts.join(";"));
    // SAFETY: on Windows, std serializes its environment access with a lock,
    // and the variable is only read by `Command` spawns; nothing here holds a
    // pointer into the environment across this call.
    unsafe { std::env::set_var("PATH", path) };
}

#[cfg(not(windows))]
pub fn refresh_path() {}

/// The `Path` value under registry key `key`, read with `reg query` (no
/// registry crate for one value), unexpanded.
#[cfg(windows)]
fn registry_path(key: &str) -> Option<String> {
    let mut cmd = Command::new("reg");
    cmd.args(["query", key, "/v", "Path"]).stdin(Stdio::null()).stderr(Stdio::null());
    no_window(&mut cmd);
    let output = cmd.output().ok().filter(|o| o.status.success())?;
    parse_reg_value(&String::from_utf8_lossy(&output.stdout))
}

/// The data of the `Path` line in `reg query` output:
/// `    Path    REG_EXPAND_SZ    C:\a;C:\b`.
fn parse_reg_value(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("Path")?.trim_start();
        let rest = rest.strip_prefix("REG_EXPAND_SZ").or_else(|| rest.strip_prefix("REG_SZ"))?;
        Some(rest.trim().to_string())
    })
}

/// Expand `%NAME%` references from this process's environment. An unknown
/// name is left as written, as Windows does.
#[cfg(any(windows, test))]
fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => out.push_str(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Where mpv's Windows installers put `mpv.exe` without adding it to PATH, for
/// a bare `mpv` that PATH doesn't find. The winget package (`shinchiro.mpv`)
/// installs to `Program Files\MPV Player`.
pub fn mpv_install_locations() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut dirs: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| std::env::var_os(v))
        .flat_map(|root| [PathBuf::from(&root).join("MPV Player"), PathBuf::from(&root).join("mpv")])
        .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Programs").join("mpv"));
    }
    dirs.into_iter().map(|d| d.join("mpv.exe")).collect()
}

/// Probe a binary by running `<program> -version`, returning its first line
/// (e.g. `ffmpeg version 8.1 …`) on success or a legible error if it can't be
/// launched or exits non-zero. Used at startup to detect ffmpeg/ffprobe/mpv and to
/// validate a user-supplied override path (mpv takes `-version` too).
pub fn version(program: &str) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(&mut cmd);

    let output = cmd
        .output()
        .map_err(|e| format!("not found (`{program}`): {e}"))?;
    if !output.status.success() {
        return Err(format!("`{program} -version` exited with an error"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().next().unwrap_or("").trim().to_string())
}

/// Split a command line into argv tokens, honoring `'…'` and `"…"` quoting so a
/// path with spaces survives as one token. Backslashes are kept literal (Windows
/// paths are the common case), so there's no escape processing. An empty quoted
/// string `""` yields an empty token.
pub fn tokenize(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;

    for c in input.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None; // close the quote; token may continue
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    in_token = true; // even `""` is a (empty) token
                } else if c.is_whitespace() {
                    if in_token {
                        out.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                } else {
                    cur.push(c);
                    in_token = true;
                }
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

/// Render argv as one command line that [`tokenize`] splits back into exactly
/// the same tokens. The command bar shows this text and runs whatever it holds
/// once edited, so a path with spaces left unquoted would come back as several
/// arguments.
pub fn join_args(args: &[String]) -> String {
    args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ")
}

/// Quote one token for [`tokenize`]. Plain tokens stay bare, so the common case
/// still reads like a hand-typed command. Since `tokenize` has no escapes, a
/// literal `"` can't sit inside `"…"`: it goes in its own `'"'` segment instead,
/// and adjacent quoted segments join into one token.
fn quote_arg(arg: &str) -> String {
    let plain = !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'');
    if plain {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        if c == '"' {
            out.push_str("\"'\"'\""); // close "…", emit '"', reopen "…"
        } else {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// Accumulates the `key=value` lines of one progress block until its terminating
/// `progress=` line, then flushes a `Progress`.
#[derive(Default)]
struct Acc {
    out_time_us: Option<u64>,
    total_size: Option<u64>,
    speed: Option<f64>,
}

impl Acc {
    fn to_progress(&self, duration: Option<f64>) -> Progress {
        let out_time_secs = self.out_time_us.map(|us| us as f64 / 1_000_000.0).unwrap_or(0.0);
        let fraction = duration
            .filter(|d| *d > 0.0)
            .map(|d| (out_time_secs / d).clamp(0.0, 1.0));
        Progress {
            out_time_secs,
            total_size: self.total_size,
            speed: self.speed,
            fraction,
        }
    }
}

/// Parse ffmpeg's `-progress` stream, calling `emit` once per block. Kept
/// generic over the reader so it can be unit-tested against a canned stream.
fn drive_progress<R: BufRead>(reader: R, duration: Option<f64>, mut emit: impl FnMut(Progress)) {
    let mut acc = Acc::default();
    for line in reader.lines().map_while(Result::ok) {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            // Newer ffmpeg reports microseconds; "N/A" early on parses to None.
            "out_time_us" => acc.out_time_us = value.parse().ok(),
            "total_size" => acc.total_size = value.parse().ok(),
            "speed" => acc.speed = parse_speed(value),
            "progress" => {
                emit(acc.to_progress(duration));
                let ended = value == "end";
                acc = Acc::default();
                if ended {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// `"1.53x"` -> `Some(1.53)`; `"N/A"` -> `None`. Tolerates padding ffmpeg
/// sometimes adds, e.g. `" 1.5x"`.
fn parse_speed(v: &str) -> Option<f64> {
    let v = v.trim();
    v.strip_suffix('x').unwrap_or(v).trim().parse().ok()
}

fn read_to_lines(stream: impl Read) -> Vec<String> {
    BufReader::new(stream)
        .lines()
        .map_while(Result::ok)
        .collect()
}

/// The last `n` non-empty lines, joined — that's where ffmpeg's real error is.
fn tail(lines: &[String], n: usize) -> String {
    let kept: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let start = kept.len().saturating_sub(n);
    kept[start..]
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Suppress the flashing console window when ffmpeg is launched from a GUI.
#[cfg(windows)]
pub(crate) fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn no_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_path_line_of_reg_query_output() {
        let out = "\r\nHKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    %USERPROFILE%\\bin;C:\\x\r\n\r\n";
        assert_eq!(parse_reg_value(out).as_deref(), Some(r"%USERPROFILE%\bin;C:\x"));
        assert_eq!(parse_reg_value(r"    Path    REG_SZ    C:\y").as_deref(), Some(r"C:\y"));
        assert_eq!(parse_reg_value("    PathExt    REG_SZ    .COM"), None);
    }

    #[test]
    fn expands_known_variables_and_keeps_unknown_ones() {
        let path = std::env::var("PATH").unwrap();
        assert_eq!(expand_env(r"%PATH%;C:\a"), format!(r"{path};C:\a"));
        assert_eq!(expand_env(r"%NO_SUCH_VAR_INTERLACE%\bin"), r"%NO_SUCH_VAR_INTERLACE%\bin");
        assert_eq!(expand_env("50% off"), "50% off");
    }
    use std::io::Cursor;

    /// Remux again's `-max_interleave_delta 0` is an output option: it sits
    /// right before the output path, and plain runs don't carry it.
    #[test]
    fn strict_interleave_goes_before_the_output() {
        use crate::model::{Encode, Input, Kind, Meta, OutStream, Source};
        let source = Source { input: 0, index: 0, kind: Kind::Video, codec: "h264".into(), bitrate_kbps: None, audio: None };
        let project = Project {
            inputs: vec![Input::new("in.mkv".into())],
            streams: vec![OutStream::new(source, Meta::default(), Encode::Copy)],
            title: None,
            output: "out.mkv".into(),
            duration_secs: None,
        };
        let strict = RunOptions { overwrite: true, strict_interleave: true, check: None };
        let args = run_args(&project, &strict);
        assert_eq!(&args[args.len() - 3..], ["-max_interleave_delta", "0", "out.mkv"]);
        assert!(args.contains(&"-y".to_string()));
        let plain = run_args(&project, &RunOptions::default());
        assert!(!plain.contains(&"-max_interleave_delta".to_string()));
        assert_eq!(plain.last().map(String::as_str), Some("out.mkv"));
    }

    #[test]
    fn parses_speed_and_na() {
        assert_eq!(parse_speed("1.53x"), Some(1.53));
        assert_eq!(parse_speed(" 2x "), Some(2.0));
        assert_eq!(parse_speed("N/A"), None);
    }

    #[test]
    fn drives_progress_blocks_with_fraction() {
        // Two blocks: one mid-run (continue), one final (end).
        let stream = "\
frame=10\n\
out_time_us=1000000\n\
total_size=2048\n\
speed=2.0x\n\
progress=continue\n\
frame=20\n\
out_time_us=2000000\n\
total_size=4096\n\
speed=1.5x\n\
progress=end\n";

        let mut got = Vec::new();
        drive_progress(Cursor::new(stream), Some(4.0), |p| got.push(p));

        assert_eq!(got.len(), 2);
        assert_eq!(got[0].out_time_secs, 1.0);
        assert_eq!(got[0].total_size, Some(2048));
        assert_eq!(got[0].speed, Some(2.0));
        assert_eq!(got[0].fraction, Some(0.25)); // 1s of a 4s input

        assert_eq!(got[1].out_time_secs, 2.0);
        assert_eq!(got[1].fraction, Some(0.5));
    }

    #[test]
    fn fraction_is_none_without_duration() {
        let stream = "out_time_us=1000000\nprogress=end\n";
        let mut got = Vec::new();
        drive_progress(Cursor::new(stream), None, |p| got.push(p));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fraction, None);
    }

    #[test]
    fn tail_keeps_last_nonempty_lines() {
        let lines: Vec<String> = ["a", "", "b", "c", ""].iter().map(|s| s.to_string()).collect();
        assert_eq!(tail(&lines, 2), "b\nc");
    }

    #[test]
    fn tokenize_keeps_quoted_spaces_together() {
        assert_eq!(
            tokenize(r#"-i "my movie.mkv" -map 0:a:1"#),
            vec!["-i", "my movie.mkv", "-map", "0:a:1"]
        );
    }

    #[test]
    fn tokenize_treats_backslashes_as_literal() {
        // A Windows path must survive unescaped and unsplit when quoted.
        assert_eq!(
            tokenize(r#"-i "C:\Media\The Film.mkv""#),
            vec!["-i", r"C:\Media\The Film.mkv"]
        );
        // Unquoted backslash path stays intact too.
        assert_eq!(tokenize(r"-i C:\a\b.mkv"), vec!["-i", r"C:\a\b.mkv"]);
    }

    #[test]
    fn tokenize_handles_single_quotes_and_empties() {
        assert_eq!(tokenize("-metadata title='Le Film'"), vec!["-metadata", "title=Le Film"]);
        assert_eq!(tokenize(r#"-metadata title="""#), vec!["-metadata", "title="]);
        assert_eq!(tokenize("   "), Vec::<String>::new());
    }

    /// The command bar shows `join_args` and runs `tokenize` of it, so every
    /// awkward token must come back unchanged.
    #[test]
    fn join_args_round_trips_through_tokenize() {
        let args: Vec<String> = [
            "-i",
            r"C:\Users\me\Downloads\Todo Mundo em Pânico 4 (2006) @x.mp4",
            "-metadata",
            "title=Scary Movie 4 [2006]",
            "-metadata:s:a:0",
            "title=",
            "",
            r#"title=The "Cut""#,
            "title=it's",
            r#"both ' and ""#,
        ]
        .map(String::from)
        .into();
        assert_eq!(tokenize(&join_args(&args)), args);
    }

    #[test]
    fn join_args_leaves_plain_tokens_bare() {
        let args: Vec<String> = ["-map", "0:a:1", "-c:a:0", "libopus", r"C:\a\b.mkv"].map(String::from).into();
        assert_eq!(join_args(&args), r"-map 0:a:1 -c:a:0 libopus C:\a\b.mkv");
    }

    /// The handoff's regression cases against real ffmpeg/ffprobe (on PATH):
    /// a 3-minute film whose subtitles have a 147 s gap, plus a dub. The old
    /// layout (subtitles on the film's own `-i`) stores the dub late (case A),
    /// or the added audio early when the added file carries subtitles too
    /// (case C); interlace's layout (cases B and D) and Remux again's
    /// `-max_interleave_delta 0` pass. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs ffmpeg and ffprobe on PATH; takes about a minute"]
    fn interleaving_cases_against_real_ffmpeg() {
        use crate::check::{self, Outcome, Plan};
        use crate::model::{Encode, Input, Kind, Meta, OutStream, Source};
        use std::path::{Path, PathBuf};

        let dir = std::env::temp_dir().join(format!("interlace-interleave-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name);
        let path = |p: &Path| p.display().to_string();

        /// Run ffmpeg to completion with `args`, panicking with its stderr on failure.
        fn ffmpeg(args: &[String]) {
            let out = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).output().unwrap();
            assert!(out.status.success(), "ffmpeg {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let strs = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        // The inputs, as in the handoff.
        std::fs::write(
            at("subs.srt"),
            "1\n00:00:01,000 --> 00:00:03,000\nOne\n\n2\n00:02:30,000 --> 00:02:32,000\nTwo\n\n3\n00:02:55,000 --> 00:02:57,000\nThree\n",
        )
        .unwrap();
        let (film, dub, dubsubs, srt) = (at("film.mkv"), at("dub.m4a"), at("dubsubs.mkv"), at("subs.srt"));
        let mut gen_film = strs(&["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=24000/1001:duration=180", "-f", "lavfi", "-i", "sine=frequency=440:duration=180", "-i"]);
        gen_film.extend([path(&srt)]);
        gen_film.extend(strs(&["-map", "0", "-map", "1", "-map", "2", "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-c:s", "srt"]));
        gen_film.push(path(&film));
        ffmpeg(&gen_film);
        let mut gen_dub = strs(&["-f", "lavfi", "-i", "sine=frequency=660:duration=180", "-c:a", "aac"]);
        gen_dub.push(path(&dub));
        ffmpeg(&gen_dub);
        let mut gen_dubsubs = strs(&["-i"]);
        gen_dubsubs.extend([path(&dub), "-i".into(), path(&srt)]);
        gen_dubsubs.extend(strs(&["-map", "0", "-map", "1", "-c", "copy", "-c:s", "srt"]));
        gen_dubsubs.push(path(&dubsubs));
        ffmpeg(&gen_dubsubs);

        let plan = |output: &Path| Plan { ffprobe: "ffprobe".into(), output: output.to_path_buf(), duration: Some(180.0) };
        /// Drain a job and return how its check went, asserting ffmpeg succeeded.
        fn wait(handle: RunHandle) -> Outcome {
            for update in handle.rx {
                if let RunUpdate::Finished { result, check } = update {
                    assert!(result.is_ok(), "{result:?}");
                    return check;
                }
            }
            panic!("the job ended without Finished");
        }
        /// The worst lag over all bad stretches, in the given direction.
        fn worst(outcome: &Outcome, late: bool) -> f64 {
            match outcome {
                Outcome::Bad(bad) => bad.iter().filter(|s| s.late == late).map(|s| s.worst).fold(0.0, f64::max),
                other => panic!("expected bad stretches, got {other:?}"),
            }
        }
        // The old layout, run verbatim the way interlace used to build it.
        let raw = |inputs: &[&PathBuf], maps: &[&str], out: &Path, strict: bool| {
            let mut args = strs(&["-hide_banner", "-loglevel", "warning", "-nostdin", "-progress", "pipe:1", "-y"]);
            for i in inputs {
                args.extend(["-i".into(), path(i)]);
            }
            for m in maps {
                args.extend(["-map".into(), m.to_string()]);
            }
            args.extend(strs(&["-c", "copy"]));
            if strict {
                args.extend(strs(&["-max_interleave_delta", "0"]));
            }
            args.push(path(out));
            wait(spawn("ffmpeg", args, Some(180.0), Some(plan(out))).unwrap())
        };
        let src = |input, index, kind| Source { input, index, kind, codec: String::new(), bitrate_kbps: None, audio: None };
        let keep = |s| OutStream::new(s, Meta::default(), Encode::Copy);
        // A project the way interlace builds it, run through `run`.
        let built = |inputs: &[&PathBuf], streams: Vec<OutStream>, out: &Path| {
            let project = Project {
                inputs: inputs.iter().map(|p| Input::new((*p).clone())).collect(),
                streams,
                title: None,
                output: out.to_path_buf(),
                duration_secs: Some(180.0),
            };
            assert!(check::needed(&project));
            let options = RunOptions { overwrite: true, strict_interleave: false, check: Some(plan(out)) };
            (wait(run("ffmpeg", &project, options).unwrap()), project.to_args())
        };

        // A: film subtitles on the film's own `-i` → the dub is stored late.
        let a = raw(&[&film, &dub], &["0:v", "0:a", "1:a", "0:s"], &at("A.mkv"), false);
        assert!(worst(&a, true) > 100.0, "{a:?}");
        // Remux again on A: the same layout with -max_interleave_delta 0 passes.
        let a_strict = raw(&[&film, &dub], &["0:v", "0:a", "1:a", "0:s"], &at("A-strict.mkv"), true);
        assert_eq!(a_strict, Outcome::Clean);

        // B: interlace's layout for film + dub.
        let film_streams = || vec![keep(src(0, 0, Kind::Video)), keep(src(0, 1, Kind::Audio)), keep(src(1, 0, Kind::Audio)), keep(src(0, 2, Kind::Subtitle))];
        let (b, b_args) = built(&[&film, &dub], film_streams(), &at("B.mkv"));
        assert!(b_args.windows(2).any(|w| w[0] == "-map" && w[1] == "2:2"), "{b_args:?}");
        assert_eq!(b, Outcome::Clean, "{b_args:?}");

        // C: the added file carries audio and subtitles, both mapped from it →
        // the added audio is stored early.
        let c = raw(&[&film, &dubsubs], &["0:v", "0:a", "1:a", "1:s"], &at("C.mkv"), false);
        assert!(worst(&c, false) > 100.0, "{c:?}");

        // D: interlace's layout for that case.
        let streams = vec![keep(src(0, 0, Kind::Video)), keep(src(0, 1, Kind::Audio)), keep(src(1, 0, Kind::Audio)), keep(src(1, 1, Kind::Subtitle))];
        let (d, d_args) = built(&[&film, &dubsubs], streams, &at("D.mkv"));
        assert!(d_args.windows(2).any(|w| w[0] == "-map" && w[1] == "2:1"), "{d_args:?}");
        assert_eq!(d, Outcome::Clean, "{d_args:?}");

        eprintln!("A: {a:?}
C: {c:?}");
        if std::env::var_os("INTERLACE_KEEP_TEST_FILES").is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
