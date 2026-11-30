//! Run progress on the window's taskbar button, the green fill Windows draws
//! behind an app's icon (as explorer does while copying).
//!
//! Only real runs show there. A preview takes seconds and opens a player the
//! moment it's done, so a bar would only flicker. A run that fails, or whose
//! check finds tracks stored far from their video, leaves the button red or
//! yellow until the window is next focused: a long remux is usually left
//! running in the background, and the taskbar is where that result gets
//! noticed. A focused window shows the run card, which says it better.
//!
//! The decision (`bar_for`) is plain data so tests can cover it; `Taskbar`
//! sends a state only when it changes, since each one is a call into the
//! shell. The shell side is `ITaskbarList3`, reached through COM and only on
//! Windows; elsewhere `Taskbar` decides and sends nothing.

use super::{Outcome, RunState};

/// What the taskbar button shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Bar {
    /// No bar: the plain icon.
    Off,
    /// A moving bar for a run whose length isn't known yet.
    Busy,
    /// A green fill, in thousandths, so small changes don't each reach the shell.
    Progress(u16),
    /// A full red fill: the run failed.
    Error,
    /// A full yellow fill: the run wrote its output, but the check warned.
    Warning,
}

/// The bar for `run_state` before any alert is considered: a fill while a real
/// run (or the check after it) goes, nothing otherwise. A run that hasn't
/// reported progress yet, or never will (an edited command whose duration
/// isn't known), shows as busy rather than an empty bar.
pub(crate) fn bar_for(run_state: &RunState) -> Bar {
    match run_state {
        RunState::Running { job, fraction, .. } if !job.is_preview() => {
            if *fraction > 0.0 {
                Bar::Progress((fraction.clamp(0.0, 1.0) * 1000.0).round() as u16)
            } else {
                Bar::Busy
            }
        }
        _ => Bar::Off,
    }
}

/// The alert a finished real run leaves behind, if its result needs noticing.
fn alert_for(run_state: &RunState) -> Option<Bar> {
    match run_state {
        RunState::Done { job, outcome } if !job.is_preview() => match outcome {
            Outcome::Failed { .. } => Some(Bar::Error),
            Outcome::Misinterleaved { .. } => Some(Bar::Warning),
            _ => None,
        },
        _ => None,
    }
}

/// The taskbar button's state for this window, kept in step with the run.
#[derive(Default)]
pub(crate) struct Taskbar {
    /// What the button shows now, as last sent successfully; `None` before the
    /// first send, when the button is known to be plain.
    shown: Option<Bar>,
    /// A failed or warned run's color, held until the window is focused.
    alert: Option<Bar>,
    /// Whether a real run was going last frame, to catch the frame it ends.
    was_running: bool,
    /// The shell connection, made on first use. Stays `None` off Windows, and
    /// when the shell refused it, which `failed` records so it isn't retried
    /// every frame.
    #[cfg(windows)]
    native: Option<native::Native>,
    /// Whether connecting to the shell failed; the bar is then given up on.
    #[cfg(windows)]
    failed: bool,
}

impl Taskbar {
    /// The state the button should show this frame, updating the held alert.
    /// A real run that just ended with a failure or a warning raises its alert;
    /// focusing the window or starting another run clears it.
    pub(crate) fn want(&mut self, run_state: &RunState, focused: bool) -> Bar {
        let running = run_state.is_main_running();
        if self.was_running && !running {
            self.alert = alert_for(run_state);
        }
        self.was_running = running;
        if focused || running {
            self.alert = None;
        }
        match bar_for(run_state) {
            Bar::Off => self.alert.unwrap_or(Bar::Off),
            bar => bar,
        }
    }

    /// Bring the button in line with `run_state`. `frame` gives the window's
    /// handle, which the shell call needs; nothing is sent when nothing changed.
    pub(crate) fn update(&mut self, frame: &eframe::Frame, run_state: &RunState, focused: bool) {
        let bar = self.want(run_state, focused);
        if self.shown.unwrap_or(Bar::Off) == bar {
            return;
        }
        #[cfg(windows)]
        {
            if self.native.is_none() && !self.failed {
                self.native = native::Native::new(frame);
                self.failed = self.native.is_none();
            }
            // A refused send is retried next frame: the button may not exist yet.
            if let Some(native) = &self.native
                && native.show(bar)
            {
                self.shown = Some(bar);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = frame;
            self.shown = Some(bar);
        }
    }
}

/// The Windows shell side: `ITaskbarList3` on this window's button.
#[cfg(windows)]
mod native {
    use super::Bar;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    use windows::Win32::UI::Shell::{
        ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
    };

    /// A connection to the shell's taskbar list for one window.
    pub(super) struct Native {
        /// The shell's taskbar object.
        list: ITaskbarList3,
        /// The window whose button it draws on.
        hwnd: HWND,
    }

    impl Native {
        /// Connect to the shell for `frame`'s window, or `None` when the window
        /// has no Win32 handle or the shell refused.
        pub(super) fn new(frame: &eframe::Frame) -> Option<Self> {
            let RawWindowHandle::Win32(handle) = frame.window_handle().ok()?.as_raw() else {
                return None;
            };
            let hwnd = HWND(handle.hwnd.get() as *mut _);
            // winit has usually set up COM on this thread already (for drag and
            // drop); a repeat call is harmless, and a different-mode one only
            // reports that COM is already up, so the result doesn't matter.
            // SAFETY: plain COM calls on the UI thread, with a live window handle.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
                list.HrInit().ok()?;
                Some(Self { list, hwnd })
            }
        }

        /// Draw `bar` on the button. Returns whether the shell took it.
        pub(super) fn show(&self, bar: Bar) -> bool {
            // SAFETY: `hwnd` is this app's window, alive while the app runs.
            unsafe {
                let result = match bar {
                    Bar::Off => self.list.SetProgressState(self.hwnd, TBPF_NOPROGRESS),
                    Bar::Busy => self.list.SetProgressState(self.hwnd, TBPF_INDETERMINATE),
                    Bar::Progress(done) => self
                        .list
                        .SetProgressState(self.hwnd, TBPF_NORMAL)
                        .and_then(|()| self.list.SetProgressValue(self.hwnd, done as u64, 1000)),
                    // Red and yellow show over the current fill, so fill it.
                    Bar::Error | Bar::Warning => {
                        let state = if bar == Bar::Error { TBPF_ERROR } else { TBPF_PAUSED };
                        self.list
                            .SetProgressValue(self.hwnd, 1, 1)
                            .and_then(|()| self.list.SetProgressState(self.hwnd, state))
                    }
                };
                result.is_ok()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::RunHandle;
    use crate::ui::{Job, JobKind};
    use std::path::PathBuf;

    fn run_job() -> Job {
        Job::new(JobKind::Run { output: None })
    }

    fn running(job: Job, fraction: f32) -> RunState {
        let (_tx, rx) = std::sync::mpsc::channel();
        RunState::Running { handle: RunHandle::detached(rx), job, fraction, speed: None, checking: false }
    }

    fn failed() -> RunState {
        RunState::Done { job: run_job(), outcome: Outcome::Failed { message: String::new(), log: String::new() } }
    }

    /// A real run fills the bar, busy until it reports progress; previews and
    /// an idle app show nothing.
    #[test]
    fn real_runs_fill_the_bar() {
        assert_eq!(bar_for(&running(run_job(), 0.0)), Bar::Busy);
        assert_eq!(bar_for(&running(run_job(), 0.4567)), Bar::Progress(457));
        let preview = Job::new(JobKind::Preview { clip: PathBuf::from("clip.mkv"), len: 30.0 });
        assert_eq!(bar_for(&running(preview, 0.5)), Bar::Off);
        assert_eq!(bar_for(&RunState::Idle), Bar::Off);
    }

    /// A failure seen in the background stays red until the window is focused.
    #[test]
    fn a_background_failure_waits_for_focus() {
        let mut taskbar = Taskbar::default();
        assert_eq!(taskbar.want(&running(run_job(), 0.5), false), Bar::Progress(500));
        assert_eq!(taskbar.want(&failed(), false), Bar::Error);
        assert_eq!(taskbar.want(&failed(), false), Bar::Error, "held while unfocused");
        assert_eq!(taskbar.want(&failed(), true), Bar::Off, "focus clears it");
        assert_eq!(taskbar.want(&failed(), false), Bar::Off, "and it stays cleared");
    }

    /// A clean finish leaves no color, and a failure while the user watches
    /// clears at once: the run card already says it.
    #[test]
    fn success_and_watched_failures_leave_no_alert() {
        let mut taskbar = Taskbar::default();
        taskbar.want(&running(run_job(), 0.9), false);
        let wrote = RunState::Done { job: run_job(), outcome: Outcome::Wrote { bytes: None, secs: 1.0, unchecked: None } };
        assert_eq!(taskbar.want(&wrote, false), Bar::Off);

        taskbar.want(&running(run_job(), 0.9), true);
        assert_eq!(taskbar.want(&failed(), true), Bar::Off);
    }
}
