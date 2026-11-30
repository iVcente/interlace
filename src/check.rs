//! The interleaving check that runs after a mux.
//!
//! A media file stores every track in small chunks, woven together in time
//! order, and a player reads it front to back, keeping only a few seconds
//! ahead. So each audio or subtitle chunk must sit near the video it plays
//! with. When ffmpeg reads several inputs, a subtitle track waiting through a
//! long gap can make it hold back the other inputs, and their chunks get
//! written minutes away from their video: the picture freezes once a player
//! runs out of that track. `args::InputPlan` avoids the known cause by giving
//! subtitles their own read. Since that relies on ffmpeg's scheduling rather
//! than a documented guarantee, every run that could be affected is checked.
//!
//! The check is one ffprobe pass over the output's packets, in file order. The
//! last video packet seen tells where the file "is" in video time, so each
//! audio or subtitle packet's lag is that video time minus its own time.
//! Beyond `MAX_LAG` either way, the packet is stored late (players stall
//! waiting for it) or early (it sits far ahead of where it's needed).
//! Ported from `interleave_check.py`, used to diagnose the Scary Movie 2 freeze.
//!
//! The analysis (`Scan`) is separate from the ffprobe call so it can be tested
//! on made-up packets.

use crate::model::{Kind, Project};
use crate::run::no_window;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// How far, in seconds, a packet may be stored from its video before it
/// counts. Good files stay within 0.2 s; the broken Scary Movie 2 remux
/// reached 460 s.
pub const MAX_LAG: f64 = 3.0;

/// Bad stretches of one track closer together than this, in seconds, are
/// reported as one, so a lag hovering around `MAX_LAG` doesn't list dozens.
const MERGE_GAP: f64 = 30.0;

/// What a run needs to check its output afterwards.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The ffprobe program to call (a bare name resolves via PATH).
    pub ffprobe: String,
    /// The file to check: the run's output.
    pub output: PathBuf,
    /// The output's duration in seconds, if known, for the progress bar.
    pub duration: Option<f64>,
}

/// One stretch of a track stored too far from its video.
#[derive(Debug, Clone, PartialEq)]
pub struct Stretch {
    /// The output stream index (ffprobe's), which is also its output order.
    pub stream: usize,
    /// `true` when stored after its video (players stall), `false` when before.
    pub late: bool,
    /// Play time of the stretch's first bad packet, in seconds.
    pub from: f64,
    /// Play time of its last bad packet, in seconds.
    pub to: f64,
    /// The largest distance from the video within it, in seconds (positive).
    pub worst: f64,
}

/// How the check after a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The run didn't need one (see `needed`), or ffmpeg failed first.
    NotRun,
    /// Every audio and subtitle track sits within `MAX_LAG` of its video.
    Clean,
    /// Some tracks are stored too far from their video.
    Bad(Vec<Stretch>),
    /// The check itself couldn't finish (ffprobe missing, cancelled, ...).
    Skipped(String),
}

/// Whether a run of `project` should be checked: its output has video next to
/// audio or subtitles, in a real container, and it reads more than one `-i`.
/// A single input is read in file order and keeps its interleaving, and
/// outputs without video (extracts) have nothing to drift from.
pub fn needed(project: &Project) -> bool {
    let live = || project.streams.iter().filter(|s| !s.removed);
    crate::args::output_takes_stream_tags(&project.output)
        && project.read_count() > 1
        && live().any(|s| s.source.kind == Kind::Video)
        && live().any(|s| matches!(s.source.kind, Kind::Audio | Kind::Subtitle))
}

/// Plain display names for `project`'s output streams (`por · Português
/// (dublado)`), for the headless CLI, which has no table to match.
pub fn plain_names(project: &Project) -> Vec<String> {
    project
        .streams
        .iter()
        .filter(|s| !s.removed)
        .map(|s| {
            let kind = match s.source.kind {
                Kind::Video => "video",
                Kind::Audio => "audio",
                Kind::Subtitle => "subtitle",
                Kind::Attachment => "attachment",
                Kind::Data => "data",
            };
            let mut parts = vec![kind.to_string()];
            parts.extend(s.meta.language.clone());
            parts.extend(s.meta.title.clone());
            parts.join(" · ")
        })
        .collect()
}

// --- analysis ----------------------------------------------------------------

/// One output stream as the check sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Track {
    /// The video stream lags are measured against.
    Video,
    /// An audio or subtitle stream, whose lag is measured.
    Measured,
    /// Anything else (attachments, data, a second video, cover art).
    Ignored,
}

/// The running analysis: fed packets in file order, it tracks the video time
/// reached so far and each measured stream's bad stretches.
pub(crate) struct Scan {
    /// What each output stream is, by stream index.
    tracks: Vec<Track>,
    /// Play time of the last video packet seen; `None` before the first.
    video_time: Option<f64>,
    /// The stretch currently open, per stream index.
    open: Vec<Option<Stretch>>,
    /// Finished stretches, in the order they closed.
    done: Vec<Stretch>,
}

impl Scan {
    /// A scan over streams of the given kinds, by stream index.
    pub(crate) fn new(tracks: Vec<Track>) -> Self {
        let open = vec![None; tracks.len()];
        Self { tracks, video_time: None, open, done: Vec::new() }
    }

    /// The video time reached so far, for progress.
    pub(crate) fn video_time(&self) -> Option<f64> {
        self.video_time
    }

    /// Take the next packet in file order: `stream` index and play `time`.
    pub(crate) fn packet(&mut self, stream: usize, time: f64) {
        match self.tracks.get(stream) {
            Some(Track::Video) => self.video_time = Some(time),
            Some(Track::Measured) => {
                // Packets ahead of the first video packet sit at the very start
                // of the file, so there's nothing to measure them against.
                let Some(video) = self.video_time else { return };
                self.measure(stream, time, video - time);
            }
            _ => {}
        }
    }

    /// Extend, close or open `stream`'s stretch for a packet at `time` with
    /// `lag` (positive = stored late).
    fn measure(&mut self, stream: usize, time: f64, lag: f64) {
        let bad = lag.abs() > MAX_LAG;
        let late = lag > 0.0;
        let slot = &mut self.open[stream];
        match slot {
            Some(s) if bad && s.late == late => {
                s.to = time;
                s.worst = s.worst.max(lag.abs());
            }
            _ => {
                if let Some(s) = slot.take() {
                    self.done.push(s);
                }
                if bad {
                    *slot = Some(Stretch { stream, late, from: time, to: time, worst: lag.abs() });
                }
            }
        }
    }

    /// Close the scan: every bad stretch, by stream then time, with stretches
    /// of the same track and direction less than `MERGE_GAP` apart joined.
    pub(crate) fn finish(mut self) -> Vec<Stretch> {
        self.done.extend(self.open.iter_mut().filter_map(Option::take));
        self.done.sort_by(|a, b| a.stream.cmp(&b.stream).then(a.from.total_cmp(&b.from)));
        let mut out: Vec<Stretch> = Vec::new();
        for s in self.done {
            match out.last_mut() {
                Some(p) if p.stream == s.stream && p.late == s.late && s.from - p.to < MERGE_GAP => {
                    p.to = p.to.max(s.to);
                    p.worst = p.worst.max(s.worst);
                }
                _ => out.push(s),
            }
        }
        out
    }
}

// --- ffprobe -----------------------------------------------------------------

/// `ffprobe -show_streams`' fields the check needs.
#[derive(Deserialize)]
struct RawStreams {
    #[serde(default)]
    streams: Vec<RawStream>,
}

/// One stream of the output, as ffprobe reports it.
#[derive(Deserialize)]
struct RawStream {
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    disposition: RawDisposition,
}

/// The one disposition flag the check reads.
#[derive(Deserialize, Default)]
struct RawDisposition {
    /// Cover art: a video stream of one picture, which isn't the film.
    #[serde(default)]
    attached_pic: u8,
}

/// Classify ffprobe's streams: the first real video (not cover art) is the
/// reference, audio and subtitles are measured, the rest ignored.
fn classify(streams: &[RawStream]) -> Vec<Track> {
    let mut seen_video = false;
    streams
        .iter()
        .map(|s| match s.codec_type.as_str() {
            "video" if !seen_video && s.disposition.attached_pic == 0 => {
                seen_video = true;
                Track::Video
            }
            "audio" | "subtitle" => Track::Measured,
            _ => Track::Ignored,
        })
        .collect()
}

/// Read one `stream_index,pts_time` line of ffprobe's packet listing. Packets
/// without a time (`N/A`) are skipped.
fn parse_packet(line: &str) -> Option<(usize, f64)> {
    let (stream, time) = line.trim().split_once(',')?;
    let time = time.split(',').next()?;
    Some((stream.parse().ok()?, time.parse().ok()?))
}

/// Check `plan.output`. `slot` holds the job's current process: the ffprobe
/// calls are swapped into it, so the job's Cancel kills them as it did ffmpeg.
/// `cancelled` is checked before each spawn, so none starts after a Cancel.
/// `progress` gets the fraction checked so far, when the duration is known.
pub(crate) fn run(
    plan: &Plan,
    slot: &Arc<Mutex<Child>>,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(Option<f64>),
) -> Outcome {
    let streams = match ffprobe(plan, slot, cancelled, &["-show_entries", "stream=codec_type:stream_disposition=attached_pic", "-of", "json"]) {
        Ok(text) => text,
        Err(e) => return Outcome::Skipped(e),
    };
    let tracks = match serde_json::from_str::<RawStreams>(&streams) {
        Ok(raw) => classify(&raw.streams),
        Err(e) => return Outcome::Skipped(format!("could not read ffprobe's stream list: {e}")),
    };
    if !tracks.contains(&Track::Video) {
        return Outcome::NotRun;
    }

    let mut scan = Scan::new(tracks);
    let mut last_report = 0.0;
    let result = ffprobe_lines(
        plan,
        slot,
        cancelled,
        &["-show_entries", "packet=stream_index,pts_time", "-of", "csv=p=0"],
        |line| {
            if let Some((stream, time)) = parse_packet(line) {
                scan.packet(stream, time);
            }
            if let (Some(d), Some(t)) = (plan.duration.filter(|d| *d > 0.0), scan.video_time())
                && t - last_report >= d / 200.0
            {
                last_report = t;
                progress(Some((t / d).clamp(0.0, 1.0)));
            }
        },
    );
    match result {
        Ok(()) => match scan.finish() {
            bad if bad.is_empty() => Outcome::Clean,
            bad => Outcome::Bad(bad),
        },
        Err(e) => Outcome::Skipped(e),
    }
}

/// Run ffprobe on the plan's output with `args` and return its stdout.
fn ffprobe(plan: &Plan, slot: &Arc<Mutex<Child>>, cancelled: &AtomicBool, args: &[&str]) -> Result<String, String> {
    let mut text = String::new();
    ffprobe_lines(plan, slot, cancelled, args, |line| {
        text.push_str(line);
        text.push('\n');
    })?;
    Ok(text)
}

/// Run ffprobe on the plan's output with `args`, handing each stdout line to
/// `each` as it arrives.
fn ffprobe_lines(
    plan: &Plan,
    slot: &Arc<Mutex<Child>>,
    cancelled: &AtomicBool,
    args: &[&str],
    mut each: impl FnMut(&str),
) -> Result<(), String> {
    let mut cmd = Command::new(&plan.ffprobe);
    no_window(&mut cmd);
    cmd.args(["-v", "error"])
        .args(args)
        .arg(&plan.output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Spawn under the slot's lock, so a Cancel either comes first (and the flag
    // stops us) or finds this process in the slot to kill.
    let (stdout, stderr) = {
        let mut current = slot.lock().unwrap_or_else(|e| e.into_inner());
        if cancelled.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not launch ffprobe (`{}`): {e}", plan.ffprobe))?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        *current = child;
        (stdout, stderr)
    };
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        each(&line);
    }
    let status = slot.lock().unwrap_or_else(|e| e.into_inner()).wait();
    let stderr = stderr.join().unwrap_or_default();
    if cancelled.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(format!("ffprobe failed: {}", stderr.trim())),
        Err(e) => Err(format!("could not wait on ffprobe: {e}")),
    }
}

// --- messages ----------------------------------------------------------------

/// A play time as `1:07:03` or `7:03`.
pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// A distance in time as `45 s` or `2 min 02 s`.
pub fn span(secs: f64) -> String {
    let s = secs.round() as u64;
    if s < 60 { format!("{s} s") } else { format!("{} min {:02} s", s / 60, s % 60) }
}

/// The name of output stream `stream`, or a fallback when `names` is short.
fn name(names: &[String], stream: usize) -> String {
    names.get(stream).cloned().unwrap_or_else(|| format!("stream {stream}"))
}

/// The one-line summary for the run card: which track may freeze, and where.
pub fn summary(bad: &[Stretch], names: &[String]) -> String {
    let first = bad.iter().map(|s| s.from).fold(f64::INFINITY, f64::min);
    let mut streams: Vec<usize> = bad.iter().map(|s| s.stream).collect();
    streams.dedup();
    match streams.as_slice() {
        [one] => format!("Saved, but {} may freeze playback from {}", name(names, *one), clock(first)),
        many => format!("Saved, but {} tracks may freeze playback, first at {}", many.len(), clock(first)),
    }
}

/// One line per bad stretch, for the details window and the CLI.
pub fn stretch_lines(bad: &[Stretch], names: &[String]) -> Vec<String> {
    bad.iter()
        .map(|s| {
            let range = if s.to - s.from < 1.0 {
                format!("At {}", clock(s.from))
            } else {
                format!("From {} to {}", clock(s.from), clock(s.to))
            };
            let side = if s.late { "after" } else { "before" };
            format!("{}: {range}, stored up to {} {side} the video it plays with.", name(names, s.stream), span(s.worst))
        })
        .collect()
}

/// What the finding means for playback and what to try, after the stretches.
pub fn advice(bad: &[Stretch]) -> String {
    let first = bad.iter().map(|s| s.from).fold(f64::INFINITY, f64::min);
    format!(
        "Players read only a few seconds ahead, so the picture can freeze in these stretches when that \
         track is selected. The file was kept: play it at {} with that track selected to see whether \
         it's affected.",
        clock(first)
    )
}

/// Why this happens, in plain words, for the details window.
pub const WHY: &str = "A video file stores all its tracks in small chunks, woven together in time order, and a \
player reads it front to back. When ffmpeg builds a file from several inputs, it writes whatever is due next. \
A subtitle track with a long silent gap can make it wait on one input and fall behind on the others, so \
their chunks end up stored far from the video they play with. interlace already reads subtitles separately to \
avoid this, so this file hit a case that isn't covered yet.";

/// What Remux again does, for its button and the details window.
pub const FIX: &str = "Remux again writes the file once more with ffmpeg's -max_interleave_delta 0, which makes \
it keep every track next to its video however long it has to wait. It can use several hundred MB of memory \
while it runs (about 750 MB on a Blu-ray film), and the file is checked again afterwards.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `packets` (stream, time) in file order to a scan of video stream 0,
    /// measured streams 1 and 2.
    fn scan(packets: &[(usize, f64)]) -> Vec<Stretch> {
        let mut s = Scan::new(vec![Track::Video, Track::Measured, Track::Measured]);
        for &(stream, time) in packets {
            s.packet(stream, time);
        }
        s.finish()
    }

    /// A file where every packet sits beside its video, one second at a time.
    fn interleaved(secs: u32) -> Vec<(usize, f64)> {
        (0..secs).flat_map(|t| [(0, t as f64), (1, t as f64), (2, t as f64)]).collect()
    }

    #[test]
    fn well_interleaved_file_is_clean() {
        assert!(scan(&interleaved(600)).is_empty());
    }

    /// Stream 2 written 120 s behind its video from 100 s on: one late stretch.
    #[test]
    fn audio_stored_late_is_one_stretch() {
        let mut p = Vec::new();
        for t in 0..400 {
            p.push((0, t as f64));
            p.push((1, t as f64));
            if t < 100 {
                p.push((2, t as f64));
            } else if t >= 220 {
                p.push((2, (t - 120) as f64));
            }
        }
        let bad = scan(&p);
        assert_eq!(bad.len(), 1, "{bad:?}");
        let s = &bad[0];
        assert_eq!((s.stream, s.late), (2, true));
        assert_eq!((s.from, s.to), (100.0, 279.0));
        assert_eq!(s.worst, 120.0);
    }

    /// Stream 1 written 137 s ahead of its video: an early stretch.
    #[test]
    fn audio_stored_early_is_flagged_too() {
        let mut p = Vec::new();
        for t in 0..200 {
            p.push((0, t as f64));
            p.push((2, t as f64));
            if t + 137 < 200 {
                p.push((1, (t + 137) as f64));
            }
        }
        // Stream 1's first 137 s sit ahead of everything else, at the start.
        let mut head: Vec<(usize, f64)> = (0..137).map(|t| (1, t as f64)).collect();
        head.insert(0, (0, 0.0));
        head.extend(p);
        let bad = scan(&head);
        assert!(bad.iter().all(|s| s.stream == 1 && !s.late), "{bad:?}");
        assert_eq!(bad.iter().map(|s| s.worst).fold(0.0, f64::max), 137.0);
    }

    /// Lags within `MAX_LAG` either way don't count.
    #[test]
    fn small_lags_are_fine() {
        let p: Vec<(usize, f64)> =
            (0..100).flat_map(|t| [(0, t as f64), (1, t as f64 - 2.9), (2, t as f64 + 2.9)]).collect();
        assert!(scan(&p).is_empty());
    }

    /// Packets before the first video packet have nothing to measure against.
    #[test]
    fn packets_before_any_video_are_skipped() {
        let mut p = vec![(1, 50.0), (2, 50.0)];
        p.extend(interleaved(10));
        assert!(scan(&p).is_empty());
    }

    /// Two late stretches of a track a few seconds apart read as one.
    #[test]
    fn nearby_stretches_merge() {
        let mut s = Scan::new(vec![Track::Video, Track::Measured]);
        s.packet(0, 100.0);
        s.packet(1, 90.0); // late 10 s
        s.packet(1, 99.0); // fine: closes the stretch
        s.packet(0, 120.0);
        s.packet(1, 105.0); // late 15 s, 15 s after the first ended
        let bad = s.finish();
        assert_eq!(bad, [Stretch { stream: 1, late: true, from: 90.0, to: 105.0, worst: 15.0 }]);
    }

    /// Cover art isn't the reference video; the film's video is.
    #[test]
    fn cover_art_is_not_the_reference() {
        let raw: RawStreams = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video","disposition":{"attached_pic":1}},
                           {"codec_type":"video","disposition":{"attached_pic":0}},
                           {"codec_type":"audio"},{"codec_type":"attachment"}]}"#,
        )
        .unwrap();
        assert_eq!(classify(&raw.streams), [Track::Ignored, Track::Video, Track::Measured, Track::Ignored]);
    }

    #[test]
    fn packet_lines_parse_and_skip_missing_times() {
        assert_eq!(parse_packet("2,4023.125000"), Some((2, 4023.125)));
        assert_eq!(parse_packet("2,4023.125000,"), Some((2, 4023.125)));
        assert_eq!(parse_packet("1,N/A"), None);
        assert_eq!(parse_packet(""), None);
    }

    /// The Scary Movie 2 finding, as the run card and details window word it.
    #[test]
    fn messages_name_the_track_and_the_times() {
        let names = vec!["v:0".into(), "a:0 · eng".into(), "a:1 · por · Português (dublado)".into()];
        let bad = vec![Stretch { stream: 2, late: true, from: 4023.0, to: 4477.0, worst: 122.0 }];
        assert_eq!(summary(&bad, &names), "Saved, but a:1 · por · Português (dublado) may freeze playback from 1:07:03");
        assert_eq!(
            stretch_lines(&bad, &names),
            ["a:1 · por · Português (dublado): From 1:07:03 to 1:14:37, stored up to 2 min 02 s after the video it plays with."]
        );
        assert!(advice(&bad).contains("play it at 1:07:03"));

        let two = vec![bad[0].clone(), Stretch { stream: 1, late: false, from: 30.0, to: 30.0, worst: 4.0 }];
        assert_eq!(summary(&two, &names), "Saved, but 2 tracks may freeze playback, first at 0:30");
        assert_eq!(stretch_lines(&two[1..], &names)[0], "a:0 · eng: At 0:30, stored up to 4 s before the video it plays with.");
    }

    #[test]
    fn clock_and_span_read_naturally() {
        assert_eq!(clock(423.4), "7:03");
        assert_eq!(clock(4023.0), "1:07:03");
        assert_eq!(span(45.0), "45 s");
        assert_eq!(span(122.0), "2 min 02 s");
    }
}
