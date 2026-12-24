//! Updates as the window shows them: the check at startup, the "ready" banner
//! with its Restart button, and the UPDATES section in Settings.
//!
//! The work itself is `crate::update`, run on plain threads whose results
//! `poll` picks up each frame. A new version is downloaded on its own, but only
//! installed on request: restarting drops the session's edits, which are never
//! saved, so it can't happen behind the user's back. A failed check stays in
//! Settings (being offline isn't worth interrupting for); a failed restart shows
//! as an error, since the user asked for it.

use super::settings::Settings;
use super::{InterlaceApp, drop, theme, widgets};
use crate::update::{Installation, Package, Version};
use egui::{Frame, Margin, RichText, Stroke};
use egui_phosphor::regular as icon;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// How far an update is.
#[derive(Default)]
pub(crate) enum Stage {
    /// Nothing newer is known.
    #[default]
    Latest,
    /// The latest release is being looked up and, if newer, downloaded.
    Checking(Receiver<Result<Option<Package>, String>>),
    /// A new version is downloaded and waits for Restart.
    Ready(Package),
    /// The program is being replaced and its new window opened.
    Restarting(Version, Receiver<Result<(), String>>),
    /// The new window is open, so this one closes.
    Replaced,
    /// The check or the restart failed, for this reason.
    Failed(String),
}

/// The window's side of updating.
#[derive(Default)]
pub(crate) struct Updates {
    /// `None` when this copy wasn't installed; updates are then never offered.
    installation: Option<Installation>,
    pub(crate) stage: Stage,
    /// Whether the banner was closed. The update stays available in Settings.
    dismissed: bool,
    /// Restart was pressed; `App::ui` starts it, as it can reach the storage.
    pub(crate) restart_requested: bool,
}

impl Updates {
    /// Whether the banner above the table is up.
    pub(crate) fn banner_shown(&self) -> bool {
        match self.stage {
            Stage::Ready(_) => !self.dismissed,
            Stage::Restarting(..) => true,
            _ => false,
        }
    }

    /// Whether this window is about to be replaced, so nothing new may start.
    pub(crate) fn is_restarting(&self) -> bool {
        self.restart_requested || matches!(self.stage, Stage::Restarting(..) | Stage::Replaced)
    }

    /// Look for a new version on a worker thread, unless one is already found
    /// or being looked for.
    fn check(&mut self, ctx: &egui::Context) {
        let Some(installation) = self.installation.clone() else { return };
        if !matches!(self.stage, Stage::Latest | Stage::Failed(_)) {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(installation.download(Version::own())); // fails only if the window is gone
            ctx.request_repaint();
        });
        self.stage = Stage::Checking(rx);
        self.dismissed = false;
    }
}

impl InterlaceApp {
    /// Turn updates on for an installed copy and look for one. `just_updated` skips
    /// that first look: the window that installed this version still holds
    /// the update lock until it has closed.
    pub fn enable_updates(&mut self, ctx: &egui::Context, installation: Installation, just_updated: bool) {
        self.updates.installation = Some(installation);
        if !just_updated {
            self.updates.check(ctx);
        }
    }

    /// Why Restart can't be pressed right now, or `None` when it can.
    fn restart_blocker(&self) -> Option<&'static str> {
        if self.run_state.is_running() {
            Some("Wait for the current job to finish")
        } else if self.loading.is_some() {
            Some("Wait for the file to load")
        } else if self.pending_run.is_some() {
            Some("Answer the overwrite question first")
        } else {
            None
        }
    }

    /// The open video, which the new window opens again, and whether the
    /// session has edits, which it can't bring along.
    fn reopened(&self) -> Option<(PathBuf, bool)> {
        let project = self.project.as_ref()?;
        let edited = drop::edit_count(project) > 0 || project.inputs.len() > 1 || self.command_edit.is_some();
        Some((project.inputs.first()?.path.clone(), edited))
    }

    /// Start a requested restart: save the settings, which the new window reads
    /// before this one closes, then install on a worker thread.
    pub(crate) fn start_restart(&mut self, ctx: &egui::Context, storage: Option<&mut (dyn eframe::Storage + 'static)>) {
        if !std::mem::take(&mut self.updates.restart_requested) || self.restart_blocker().is_some() {
            return;
        }
        let Some(installation) = self.updates.installation.clone() else { return };
        let package = match std::mem::take(&mut self.updates.stage) {
            Stage::Ready(package) => package,
            other => {
                self.updates.stage = other;
                return;
            }
        };
        if let Some(storage) = storage {
            Settings::of(self).store(storage);
            storage.flush();
        }
        let version = package.version;
        let file = self.reopened().map(|(path, _)| path);
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(installation.install(package, file.as_deref()));
            ctx.request_repaint();
        });
        self.updates.stage = Stage::Restarting(version, rx);
    }
}

/// Pick up a finished check or restart. Once the new window is open, this one
/// closes.
pub(super) fn poll(ctx: &egui::Context, app: &mut InterlaceApp) {
    let gone = || "the update ended unexpectedly".to_string();
    match &app.updates.stage {
        Stage::Checking(rx) => {
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(gone()),
                Ok(result) => result,
            };
            app.updates.stage = match result {
                Ok(Some(package)) => Stage::Ready(package),
                Ok(None) => Stage::Latest,
                Err(why) => Stage::Failed(why),
            };
        }
        Stage::Restarting(_, rx) => {
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(gone()),
                Ok(result) => result,
            };
            app.updates.stage = match result {
                Ok(()) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    Stage::Replaced
                }
                Err(why) => {
                    app.error = Some(format!("The update failed: {why}"));
                    Stage::Failed(why)
                }
            };
        }
        _ => {}
    }
}

/// The banner's card: the new version, what a restart does to the open file,
/// and Restart. Shown while [`Updates::banner_shown`].
pub(super) fn banner(ui: &mut egui::Ui, app: &mut InterlaceApp) {
    let (text, ready) = match &app.updates.stage {
        Stage::Ready(package) => {
            let mut text = format!("interlace {} is ready.", package.version);
            if let Some((path, true)) = app.reopened() {
                let name = super::file_name_lossy(&path).unwrap_or_default();
                text += &format!(" Restarting reopens {name} without your edits.");
            }
            (text, true)
        }
        Stage::Restarting(version, _) => (format!("Restarting into interlace {version}…"), false),
        _ => return,
    };
    let mut dismiss = false;
    Frame::NONE
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BUTTON_STROKE))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ready {
                        dismiss = widgets::close_x(ui, 18.0, "Later (also in Settings)");
                        restart_button(ui, app);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        widgets::status_line(ui, icon::ARROW_CIRCLE_UP, &text, theme::TEXT);
                    });
                });
            });
        });
    app.updates.dismissed |= dismiss;
}

/// The Restart button, shared by the banner and Settings.
fn restart_button(ui: &mut egui::Ui, app: &mut InterlaceApp) {
    let blocker = app.restart_blocker();
    let button = ui.add_enabled(blocker.is_none(), widgets::button("Restart to update"));
    if button.on_disabled_hover_text(blocker.unwrap_or_default()).clicked() {
        app.updates.restart_requested = true;
        ui.ctx().request_repaint();
    }
}

/// The UPDATES section of Settings: this version, and for an installed copy how
/// far an update is and the button that moves it on.
pub(super) fn settings_section(ui: &mut egui::Ui, app: &mut InterlaceApp) {
    widgets::section_label(ui, "UPDATES");
    let own = Version::own();
    if app.updates.installation.is_none() {
        widgets::helper(ui, format!("Version {own}. Only a copy installed with the setup program updates itself."));
        return;
    }
    let (text, color) = match &app.updates.stage {
        Stage::Latest => (format!("Version {own}."), theme::WEAK),
        Stage::Checking(_) => (format!("Version {own}. Looking for a new one…"), theme::WEAK),
        Stage::Ready(package) => (format!("Version {own}. {} is ready to install.", package.version), theme::TEXT),
        Stage::Restarting(version, _) => (format!("Restarting into {version}…"), theme::WEAK),
        Stage::Replaced => return,
        Stage::Failed(why) => (format!("Version {own}. No update: {why}"), theme::WARNING),
    };
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap());
    ui.add_space(4.0);
    if matches!(app.updates.stage, Stage::Ready(_)) {
        restart_button(ui, app);
    } else {
        let idle = matches!(app.updates.stage, Stage::Latest | Stage::Failed(_));
        let text = widgets::with_icon(icon::ARROW_CLOCKWISE, "Check for updates");
        if ui.add_enabled(idle, widgets::button(text)).clicked() {
            app.updates.check(ui.ctx());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Project;
    use crate::ui::RunState;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    type State = (InterlaceApp, bool);

    /// A rendered app whose update is at `stage`.
    fn harness(stage: Stage) -> Harness<'static, State> {
        let mut app = InterlaceApp::empty();
        app.updates.stage = stage;
        let mut harness = Harness::builder().with_size(egui::vec2(1000.0, 650.0)).with_max_steps(4).build_ui_state(
            |ui, (app, ready): &mut State| {
                if *ready {
                    app.render(ui);
                } else {
                    theme::install(ui.ctx(), false);
                    *ready = true;
                }
            },
            (app, false),
        );
        harness.step();
        harness.step();
        harness
    }

    fn shows(harness: &Harness<'static, State>, text: &str) -> bool {
        harness.query_all_by(|n| [n.value(), n.label()].iter().flatten().any(|t| t.contains(text))).next().is_some()
    }

    #[test]
    fn a_ready_version_is_offered_and_installed_only_on_request() {
        let mut harness = harness(Stage::Ready(Package::fake("9.1.0")));
        assert!(shows(&harness, "interlace 9.1.0 is ready."));
        assert!(!harness.state().0.updates.restart_requested);
        harness.get_by_label("Restart to update").click();
        harness.step();
        harness.step();
        let app = &harness.state().0;
        assert!(app.updates.restart_requested && app.run_blocker().is_some());
    }

    #[test]
    fn no_banner_without_something_ready() {
        for stage in [Stage::Latest, Stage::Checking(channel().1), Stage::Failed("offline".into())] {
            let mut updates = Updates { stage, ..Default::default() };
            assert!(!updates.banner_shown());
            updates.stage = Stage::Ready(Package::fake("9.1.0"));
            assert!(updates.banner_shown());
            updates.dismissed = true;
            assert!(!updates.banner_shown());
        }
    }

    /// Restarting would kill a run, so it waits for one.
    #[test]
    fn restart_waits_for_a_run() {
        let mut app = InterlaceApp::empty();
        assert_eq!(app.restart_blocker(), None);
        app.run_state = RunState::Running {
            handle: crate::run::RunHandle::detached(channel().1),
            job: crate::ui::Job::new(crate::ui::JobKind::Run { output: None }),
            fraction: 0.0,
            speed: None,
            checking: false,
        };
        assert!(app.restart_blocker().is_some());
        app.updates.stage = Stage::Ready(Package::fake("9.1.0"));
        app.updates.restart_requested = true;
        app.start_restart(&egui::Context::default(), None);
        assert!(matches!(app.updates.stage, Stage::Ready(_)), "the package is kept for later");
    }

    #[test]
    fn the_new_window_gets_the_open_file() {
        let mut app = InterlaceApp::empty();
        assert_eq!(app.reopened(), None);
        let mut project = Project {
            inputs: vec![crate::model::Input::new("movie.mkv".into())],
            streams: Vec::new(),
            title: None,
            output: "out.mkv".into(),
            duration_secs: None,
        };
        app.project = Some(project.clone());
        assert_eq!(app.reopened(), Some(("movie.mkv".into(), false)));
        project.inputs.push(crate::model::Input::new("subs.srt".into()));
        app.project = Some(project);
        assert_eq!(app.reopened(), Some(("movie.mkv".into(), true)), "an inserted track counts as an edit");
    }

    /// A failed restart is said out loud; a failed check only in Settings.
    #[test]
    fn only_a_failed_restart_interrupts() {
        let ctx = egui::Context::default();
        let mut app = InterlaceApp::empty();
        let (tx, rx) = channel();
        app.updates.stage = Stage::Checking(rx);
        tx.send(Err("offline".into())).unwrap();
        poll(&ctx, &mut app);
        assert!(matches!(app.updates.stage, Stage::Failed(_)) && app.error.is_none());
        let (tx, rx) = channel();
        app.updates.stage = Stage::Restarting(Version::own(), rx);
        tx.send(Err("broken".into())).unwrap();
        poll(&ctx, &mut app);
        assert!(app.error.as_deref().is_some_and(|e| e.contains("broken")));
    }

    /// The banner turns up on its own mid-session, which mustn't flash the red
    /// id-clash outlines of an unsettled layout.
    #[test]
    fn the_banner_appearing_settles_the_layout() {
        let ctx = egui::Context::default();
        theme::install(&ctx, false);
        let mut app = InterlaceApp::empty();
        let _ = ctx.run_ui(Default::default(), |ui| app.render(ui));
        app.updates.stage = Stage::Ready(Package::fake("9.1.0"));
        let mut passes = 0;
        let _ = ctx.run_ui(Default::default(), |ui| {
            passes += 1;
            app.render(ui);
        });
        assert!(passes > 1, "the unsettled pass was discarded");
    }

    #[test]
    fn settings_say_which_version_this_is() {
        let mut harness = harness(Stage::Latest);
        harness.state_mut().0.show_settings = true;
        harness.step();
        harness.step();
        assert!(shows(&harness, &format!("Version {}", Version::own())));
    }
}
