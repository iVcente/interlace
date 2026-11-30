//! Live offset tuning in mpv: play the film with one audio or subtitle track
//! selected, and keep that track's delay in mpv and its `offset_secs` here the
//! same while either side changes it.
//!
//! mpv is started with `--input-ipc-server` (a named pipe on Windows, a Unix
//! socket elsewhere) and driven over two connections to it:
//!
//! - The *reader* connection sets things up with JSON commands (find the track in
//!   `track-list`, select it, unpause) and then only reads: it observes the
//!   track's delay property and turns each change into an `Event::Delay`.
//! - The *writer* connection only writes, as input.conf-style lines (`set
//!   sub-delay 1.250`). mpv sends no reply to those, so nothing piles up unread on it.
//!
//! Two connections, because a synchronous Windows pipe handle serializes its I/O:
//! a write on a handle whose reader thread is blocked in a read would wait for
//! that read to finish, which is whenever mpv next says something.
//!
//! Facts checked against mpv 0.42 (Windows): a positive `audio-delay`/`sub-delay`
//! plays the track later, the same sign as `offset_secs`, so values cross over
//! unchanged. A track is matched by `ff-index` (ffprobe's stream index), plus
//! `external-filename` for a file added with `--audio-files-append`/
//! `--sub-files-append`, so there are no mpv track numbers to work out. mpv coalesces
//! property changes, so it may skip values sent in quick succession; the
//! caller deals with that (see `ui/tune.rs`).
//!
//! Plain threads and an `mpsc` channel, as in `run.rs`.

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to keep trying to reach mpv's IPC server after starting it. mpv
/// opens it early during startup, but a cold start of a big file can be slow.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Which delay a session tunes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
}

impl TrackKind {
    /// The mpv property holding this kind's delay.
    fn delay_property(self) -> &'static str {
        match self {
            TrackKind::Audio => "audio-delay",
            TrackKind::Subtitle => "sub-delay",
        }
    }

    /// The mpv property selecting this kind's track.
    fn select_property(self) -> &'static str {
        match self {
            TrackKind::Audio => "aid",
            TrackKind::Subtitle => "sid",
        }
    }

    /// The `type` mpv's `track-list` gives this kind.
    fn track_type(self) -> &'static str {
        match self {
            TrackKind::Audio => "audio",
            TrackKind::Subtitle => "sub",
        }
    }
}

/// What to play and which track to tune.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// The file mpv plays: the project's main input, which holds the video.
    pub film: PathBuf,
    /// The file the track comes from when it isn't `film` (an added track).
    pub external: Option<PathBuf>,
    pub kind: TrackKind,
    /// The track's stream index in its own file, as ffprobe (and mpv's
    /// `ff-index`) count it.
    pub ff_index: usize,
    /// Where playback starts, in film time.
    pub start_secs: f64,
    /// The track's delay to start with: its current `offset_secs`.
    pub delay_secs: f64,
}

/// Something the session reports.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// mpv's delay for the tuned track is now this many seconds. Sent once
    /// when mpv starts, then on every change, including echoes of `set_delay`.
    Delay(f64),
    /// The session couldn't start; the message says why, in a line for the UI.
    Failed(String),
    /// mpv was closed.
    Closed,
}

/// A running mpv tuning one track. Dropping it closes mpv.
pub struct Session {
    child: Child,
    /// The write-only connection, once the setup thread has opened it.
    writer: Arc<Mutex<Option<Pipe>>>,
    pub rx: Receiver<Event>,
    kind: TrackKind,
}

impl Session {
    /// Set the tuned track's delay in mpv. Before mpv is reachable this does
    /// nothing; the caller sends it again after the next `Event::Delay`.
    pub fn set_delay(&self, secs: f64) {
        self.send(&format!("set {} {secs:.3}", self.kind.delay_property()));
    }

    /// Jump to `secs` in film time.
    pub fn seek(&self, secs: f64) {
        self.send(&format!("seek {secs:.3} absolute+exact"));
    }

    /// Whether the writer connection is open, so `set_delay` reaches mpv.
    pub fn connected(&self) -> bool {
        self.writer.lock().map(|w| w.is_some()).unwrap_or(false)
    }

    /// Whether the mpv process has ended, however it ended.
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Write one input.conf-style command line. A failed write means mpv went
    /// away, which `exited` and `Event::Closed` report, so it's ignored here.
    fn send(&self, line: &str) {
        if let Ok(mut slot) = self.writer.lock()
            && let Some(pipe) = slot.as_mut()
        {
            let _ = pipe.write_all(format!("{line}\n").as_bytes());
        }
    }
}

impl Drop for Session {
    /// A tuning mpv belongs to its session: closing the session (or interlace)
    /// closes the player.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start mpv on `target` and connect to it on a worker thread. Errors only when
/// mpv can't be started at all; later failures arrive as `Event::Failed`.
pub fn launch(mpv: &str, target: Target) -> Result<Session, String> {
    launch_with(mpv, target, &[])
}

/// `launch`, with `extra` options after the usual ones (tests run mpv with no
/// window or sound).
fn launch_with(mpv: &str, target: Target, extra: &[&str]) -> Result<Session, String> {
    let ipc = ipc_path();
    let mut cmd = Command::new(mpv);
    cmd.args(args(&target, &ipc)).args(extra).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    crate::run::no_window(&mut cmd);
    let child = cmd.spawn().map_err(|e| format!("Couldn't start mpv (`{mpv}`): {e}"))?;

    let (tx, rx) = mpsc::channel();
    let writer = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&writer);
    let kind = target.kind;
    std::thread::spawn(move || {
        if let Err(why) = serve(&ipc, &target, &slot, &tx) {
            let _ = tx.send(Event::Failed(why));
        }
    });
    Ok(Session { child, writer, rx, kind })
}

/// The worker thread: connect, select the track, then relay delay changes
/// until mpv closes. Returns why it couldn't start, if it couldn't.
fn serve(ipc: &str, target: &Target, writer: &Mutex<Option<Pipe>>, tx: &Sender<Event>) -> Result<(), String> {
    let reader = connect(ipc)?;
    let fail = |e: std::io::Error| format!("Lost the connection to mpv: {e}");
    let mut out = &reader;
    let property = target.kind.delay_property();
    writeln!(out, r#"{{"command":["observe_property",1,"{property}"]}}"#).map_err(fail)?;
    writeln!(out, r#"{{"command":["get_property","track-list"],"request_id":1}}"#).map_err(fail)?;

    let mut lines = BufReader::new(&reader).lines();
    let mut selected = false;
    while let Some(line) = lines.next() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if !selected && msg["request_id"] == 1 {
            let Some(id) = find_track(&msg["data"], target) else {
                return Err("mpv doesn't list this track, so it can't be tuned there.".into());
            };
            let select = target.kind.select_property();
            writeln!(out, r#"{{"command":["set_property","{select}",{id}]}}"#).map_err(fail)?;
            writeln!(out, r#"{{"command":["set_property","pause",false]}}"#).map_err(fail)?;
            *writer.lock().map_err(|_| "interlace's mpv state is broken".to_string())? = Some(connect(ipc)?);
            selected = true;
        } else if msg["event"] == "property-change"
            && msg["name"] == property
            && let Some(secs) = msg["data"].as_f64()
        {
            let _ = tx.send(Event::Delay(secs));
        }
    }
    let _ = tx.send(Event::Closed);
    Ok(())
}

/// mpv's command line for `target`, listening on `ipc`. It starts paused, so
/// nothing plays until the track is selected over IPC; `--keep-open` keeps the
/// session alive when playback reaches the end.
pub fn args(target: &Target, ipc: &str) -> Vec<String> {
    let delay = target.kind.delay_property();
    let mut args = vec![
        target.film.display().to_string(),
        format!("--start={:.3}", target.start_secs.max(0.0)),
        format!("--{delay}={:.3}", target.delay_secs),
        "--pause".into(),
        "--keep-open=yes".into(),
        format!("--input-ipc-server={ipc}"),
    ];
    if let Some(file) = &target.external {
        let option = match target.kind {
            TrackKind::Audio => "audio-files-append",
            TrackKind::Subtitle => "sub-files-append",
        };
        args.push(format!("--{option}={}", file.display()));
    }
    args
}

/// The mpv track id of `target`'s track in mpv's `track-list`, if listed.
/// An external track is matched by its file too, since `ff-index` restarts at 0
/// in each file; an in-file one must not be external.
pub fn find_track(tracks: &Value, target: &Target) -> Option<i64> {
    let external = target.external.as_ref().map(|p| p.display().to_string());
    tracks.as_array()?.iter().find_map(|t| {
        let matches = t["type"] == target.kind.track_type()
            && t["ff-index"].as_u64() == Some(target.ff_index as u64)
            && match &external {
                Some(file) => t["external-filename"].as_str() == Some(file.as_str()),
                None => t["external"] != true,
            };
        if matches { t["id"].as_i64() } else { None }
    })
}

/// A fresh IPC endpoint name per session, so a second interlace (or an mpv
/// still closing) never collides with this one.
fn ipc_path() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!("interlace-mpv-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    if cfg!(windows) {
        format!(r"\\.\pipe\{name}")
    } else {
        std::env::temp_dir().join(format!("{name}.sock")).display().to_string()
    }
}

/// One connection to mpv's IPC server.
#[cfg(windows)]
type Pipe = std::fs::File;
#[cfg(not(windows))]
type Pipe = std::os::unix::net::UnixStream;

/// Connect to mpv's IPC server, retrying while mpv starts up. A named pipe
/// doesn't exist until mpv creates it, and is briefly busy while mpv opens the
/// next instance for another client.
fn connect(ipc: &str) -> Result<Pipe, String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        #[cfg(windows)]
        let attempt = std::fs::OpenOptions::new().read(true).write(true).open(ipc);
        #[cfg(not(windows))]
        let attempt = std::os::unix::net::UnixStream::connect(ipc);
        match attempt {
            Ok(pipe) => return Ok(pipe),
            Err(e) if Instant::now() >= deadline => return Err(format!("Couldn't reach mpv: {e}")),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A subtitle from an added file, starting a minute in with a 1.5 s delay.
    fn added_sub() -> Target {
        Target {
            film: r"C:\films\movie.mkv".into(),
            external: Some(r"C:\films\movie.pt.srt".into()),
            kind: TrackKind::Subtitle,
            ff_index: 0,
            start_secs: 60.0,
            delay_secs: 1.5,
        }
    }

    #[test]
    fn args_play_the_film_paused_with_the_added_track_and_its_delay() {
        let args = args(&added_sub(), r"\\.\pipe\x");
        assert_eq!(
            args,
            [
                r"C:\films\movie.mkv",
                "--start=60.000",
                "--sub-delay=1.500",
                "--pause",
                "--keep-open=yes",
                r"--input-ipc-server=\\.\pipe\x",
                r"--sub-files-append=C:\films\movie.pt.srt",
            ]
        );
    }

    #[test]
    fn args_for_an_in_file_audio_track_add_no_file() {
        let target = Target { external: None, kind: TrackKind::Audio, ff_index: 2, delay_secs: -0.25, ..added_sub() };
        let args = args(&target, "p");
        assert!(args.contains(&"--audio-delay=-0.250".to_string()));
        assert!(!args.iter().any(|a| a.contains("files-append")));
    }

    /// The track list mpv 0.42 gave for a film with two audio tracks, plus an
    /// added dub and subtitle (trimmed to the fields used).
    fn track_list() -> Value {
        json!([
            { "id": 1, "type": "video", "ff-index": 0, "external": false },
            { "id": 1, "type": "audio", "ff-index": 1, "external": false },
            { "id": 2, "type": "audio", "ff-index": 2, "external": false },
            { "id": 3, "type": "audio", "ff-index": 0, "external": true, "external-filename": r"C:\films\dub.m4a" },
            { "id": 1, "type": "sub", "ff-index": 0, "external": true, "external-filename": r"C:\films\movie.pt.srt" },
        ])
    }

    #[test]
    fn finds_in_file_and_external_tracks_by_index_and_file() {
        let in_file = Target { external: None, kind: TrackKind::Audio, ff_index: 2, ..added_sub() };
        assert_eq!(find_track(&track_list(), &in_file), Some(2));
        let dub = Target { external: Some(r"C:\films\dub.m4a".into()), kind: TrackKind::Audio, ff_index: 0, ..added_sub() };
        assert_eq!(find_track(&track_list(), &dub), Some(3));
        assert_eq!(find_track(&track_list(), &added_sub()), Some(1));
    }

    /// A real mpv session over a generated clip with an added subtitle: mpv is
    /// detected, reports the starting delay, echoes a delay set from here, and
    /// reports a change made on its side (over a second IPC client, standing in
    /// for the user's keys). Set `MPV` to mpv's path when it isn't on PATH.
    #[test]
    #[cfg(windows)] // the second client opens the named pipe by its Windows name
    #[ignore = "needs ffmpeg on PATH and mpv (on PATH or in MPV)"]
    fn tunes_a_subtitle_in_real_mpv() {
        use std::time::Instant;
        let mpv = std::env::var("MPV").unwrap_or_else(|_| "mpv".into());
        let version = crate::run::version(&mpv).expect("mpv -version");
        assert!(version.starts_with("mpv"), "{version}");

        let dir = std::env::temp_dir().join(format!("interlace-mpv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let film = dir.join("film.mkv");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=size=160x120:rate=25:duration=20")
            .args(["-f", "lavfi", "-i", "sine=duration=20", "-c:v", "libx264", "-c:a", "aac", "-shortest"])
            .arg(&film)
            .status()
            .unwrap();
        assert!(status.success());
        let srt = dir.join("film.pt.srt");
        std::fs::write(&srt, "1\n00:00:05,000 --> 00:00:07,000\nOlá\n").unwrap();

        let target = Target {
            film,
            external: Some(srt),
            kind: TrackKind::Subtitle,
            ff_index: 0,
            start_secs: 4.0,
            delay_secs: 0.5,
        };
        let session = launch_with(&mpv, target, &["--vo=null", "--ao=null"]).expect("mpv starts");
        let next = || session.rx.recv_timeout(Duration::from_secs(10)).expect("an event from mpv");

        assert_eq!(next(), Event::Delay(0.5), "the starting delay");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.connected() {
            assert!(Instant::now() < deadline, "writer never connected");
            std::thread::sleep(Duration::from_millis(50));
        }
        session.set_delay(-1.25);
        assert_eq!(next(), Event::Delay(-1.25), "the echo of a delay set here");

        // The user's z/x keys, as another client of the same server.
        let ipc = format!(r"\\.\pipe\interlace-mpv-{}-0", std::process::id());
        let mut other = connect(&ipc).expect("a second client");
        other.write_all(b"add sub-delay 0.1\n").unwrap();
        match next() {
            Event::Delay(secs) => assert!((secs + 1.15).abs() < 1e-6, "{secs}"),
            other => panic!("{other:?}"),
        }

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_in_file_track_never_matches_an_external_one() {
        // ff-index 0 audio exists only in the added dub, not in the film.
        let in_file = Target { external: None, kind: TrackKind::Audio, ff_index: 0, ..added_sub() };
        assert_eq!(find_track(&track_list(), &in_file), None);
    }
}
