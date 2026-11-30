//! Tune in mpv: the inspector's link between one stream's SYNC OFFSET and a
//! running mpv (`crate::mpv`).
//!
//! The session names its stream like a preview pick does (`TrackPick`: input
//! path and source index), so reordering rows doesn't lose it, and it ends when
//! that stream leaves the project or is removed. One session at a time: tuning
//! another stream closes the first player.
//!
//! Syncing works by comparing each frame rather than hooking each control, so
//! the stepper, typing a value, and an undo all reach mpv the same way:
//!
//! - The stream's offset differs from the last agreed value: send it to mpv.
//! - mpv reports a delay: apply it, unless it's the echo of a value sent from
//!   here. mpv may skip values sent in quick succession and echo only the last,
//!   or echo an older one after a newer one was sent; applying such an echo
//!   would step the offset back. So sent values wait in `Sync::sent` until mpv
//!   reports them, and a report matching one of them is just an acknowledgement.
//!
//! Times are compared in whole milliseconds, the resolution the run uses.
//! When the preview START changes (typed, or by clicking a cue), mpv seeks
//! there, so the cue list can drive the player.

use super::InterlaceApp;
use crate::model::Kind;
use crate::mpv::{self, Event, Session, Target, TrackKind};
use crate::preview::{self, TrackPick};
use std::collections::VecDeque;
use std::time::Duration;

/// How often to look for changes made in mpv while nothing else repaints.
const POLL_EVERY: Duration = Duration::from_millis(100);

/// A live tuning session.
pub(crate) struct Tuning {
    session: Session,
    /// The stream being tuned.
    pub(crate) track: TrackPick,
    sync: Sync,
    /// The preview START text mpv last seeked to (or started at).
    start: String,
}

/// The two-way offset sync, apart from mpv so it can be tested on its own.
#[derive(Debug, Default)]
struct Sync {
    /// Delays sent to mpv whose echo hasn't come back yet, oldest first, in ms.
    sent: VecDeque<i64>,
    /// The offset both sides last agreed on, in ms.
    agreed: i64,
}

impl Sync {
    /// A sync starting from an offset both sides already have.
    fn new(agreed: i64) -> Self {
        Self { sent: VecDeque::new(), agreed }
    }

    /// mpv reports a delay of `ms`. Returns the offset to give the stream, when
    /// this is a change made in mpv rather than the echo of a value sent from here.
    fn from_mpv(&mut self, ms: i64) -> Option<i64> {
        if let Some(i) = self.sent.iter().position(|&s| s == ms) {
            self.sent.drain(..=i); // acknowledged, along with anything mpv skipped
            return None;
        }
        if ms == self.agreed {
            return None;
        }
        self.sent.clear();
        self.agreed = ms;
        Some(ms)
    }

    /// The stream's offset is `ms` now. Returns the delay to send to mpv, when
    /// it changed here.
    fn from_stream(&mut self, ms: i64) -> Option<i64> {
        if ms == self.agreed {
            return None;
        }
        self.agreed = ms;
        self.sent.push_back(ms);
        Some(ms)
    }
}

/// Seconds to whole milliseconds, as offsets are compared.
fn to_ms(secs: f64) -> i64 {
    (secs * 1000.0).round() as i64
}

impl InterlaceApp {
    /// The row being tuned in mpv, if any.
    pub(crate) fn tuning_row(&self) -> Option<usize> {
        let tuning = self.tuning.as_ref()?;
        tuning.track.row(self.project.as_ref()?)
    }

    /// Open mpv on `row`'s track, starting at the preview START with the
    /// track's current offset. Closes any earlier session first.
    pub(crate) fn start_tuning(&mut self, row: usize) {
        self.tuning = None; // closes the earlier player
        let Some(project) = &self.project else { return };
        let Some(stream) = project.streams.get(row) else { return };
        let kind = match stream.source.kind {
            Kind::Audio => TrackKind::Audio,
            Kind::Subtitle => TrackKind::Subtitle,
            _ => return,
        };
        let input = stream.source.input;
        let target = Target {
            film: project.inputs[0].path.clone(),
            external: (input != 0).then(|| project.inputs[input].path.clone()),
            kind,
            ff_index: stream.source.index,
            start_secs: preview::parse_timestamp(&self.preview_start).unwrap_or(0.0),
            delay_secs: stream.offset_secs,
        };
        let track = TrackPick::track(project, row);
        let agreed = to_ms(stream.offset_secs);
        match mpv::launch(&self.mpv, target) {
            Ok(session) => {
                self.tuning =
                    Some(Tuning { session, track, sync: Sync::new(agreed), start: self.preview_start.clone() })
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Close mpv and end the session.
    pub(crate) fn stop_tuning(&mut self) {
        self.tuning = None;
    }
}

/// Run once per frame: relay changes both ways, follow START, and end the
/// session once mpv is gone or its stream is.
pub(super) fn poll(ctx: &egui::Context, app: &mut InterlaceApp) {
    let Some(tuning) = &mut app.tuning else { return };
    let row = app.project.as_ref().and_then(|p| tuning.track.row(p));
    let mut ended = row.is_none() || tuning.session.exited();

    while let Ok(event) = tuning.session.rx.try_recv() {
        match event {
            Event::Delay(secs) => {
                if let (Some(ms), Some(row), Some(project)) = (tuning.sync.from_mpv(to_ms(secs)), row, &mut app.project) {
                    project.streams[row].offset_secs = ms as f64 / 1000.0;
                }
            }
            Event::Failed(why) => {
                app.error = Some(why);
                ended = true;
            }
            Event::Closed => ended = true,
        }
    }
    if ended {
        app.tuning = None;
        return;
    }

    if tuning.session.connected() {
        if let (Some(row), Some(project)) = (row, &app.project)
            && let Some(ms) = tuning.sync.from_stream(to_ms(project.streams[row].offset_secs))
        {
            tuning.session.set_delay(ms as f64 / 1000.0);
        }
        if tuning.start != app.preview_start {
            tuning.start = app.preview_start.clone();
            if let Some(secs) = preview::parse_timestamp(&tuning.start) {
                tuning.session.seek(secs);
            }
        }
    }
    ctx.request_repaint_after(POLL_EVERY);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_in_mpv_is_applied_once() {
        let mut sync = Sync::new(0);
        assert_eq!(sync.from_mpv(0), None, "the initial report matches");
        assert_eq!(sync.from_mpv(100), Some(100));
        assert_eq!(sync.from_mpv(100), None);
        assert_eq!(sync.from_stream(100), None, "nothing to send back");
    }

    #[test]
    fn a_change_here_is_sent_and_its_echo_ignored() {
        let mut sync = Sync::new(0);
        assert_eq!(sync.from_stream(50), Some(50));
        assert_eq!(sync.from_stream(50), None);
        assert_eq!(sync.from_mpv(50), None);
        assert!(sync.sent.is_empty());
    }

    /// Clicking + three times quickly: mpv echoes the first, skips the second,
    /// and echoes the third. The late echo of 50 must not step the offset back.
    #[test]
    fn late_and_skipped_echoes_never_step_back() {
        let mut sync = Sync::new(0);
        for ms in [50, 100, 150] {
            assert_eq!(sync.from_stream(ms), Some(ms));
        }
        assert_eq!(sync.from_mpv(50), None);
        assert_eq!(sync.from_mpv(150), None);
        assert!(sync.sent.is_empty());
        assert_eq!(sync.from_stream(150), None);
    }

    /// A change in mpv while sends are in flight wins, and drops them.
    #[test]
    fn a_change_in_mpv_overrides_sends_in_flight() {
        let mut sync = Sync::new(0);
        sync.from_stream(50);
        assert_eq!(sync.from_mpv(-100), Some(-100));
        assert!(sync.sent.is_empty());
        assert_eq!(sync.from_mpv(50), Some(50), "no longer an echo once dropped");
    }
}
