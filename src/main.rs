//! interlace — a focused GUI wrapper around ffmpeg/ffprobe for remuxing media.
//!
//! By default this launches the egui/eframe UI (milestone 3+). The logic-core
//! CLI harness from milestones 1–2 is preserved behind flags:
//!   interlace                      launch the UI
//!   interlace <file>               launch the UI, preloaded with <file>
//!   interlace <file> --print       print the ffmpeg command and exit (no UI)
//!   interlace <file> --run [--out] run it, streaming progress, and exit (no UI)
//!   ... --run --strict-interleave  same, with ffmpeg's -max_interleave_delta 0
//!   interlace --version            print the version and exit (no UI)
//!
//! An update (`update.rs`) starts the new version with a hidden
//! `--opened <sign>` in front, and waits for it to create that file.
//!
//! A `--run` that needs it is checked afterwards (`check.rs`); a bad check
//! prints what was found and exits with code 2, the file kept.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod args;
mod check;
mod extract;
mod model;
mod mpv;
mod preview;
mod probe;
mod run;
mod subs;
mod ui;
mod update;
mod validate;

use model::Project;
use run::RunUpdate;
use std::io::Write;
use std::path::PathBuf;

fn main() -> eframe::Result {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--version") {
        println!("interlace {}", update::Version::own());
        return Ok(());
    }
    // Taken out first, or the sign would be opened as the media file.
    let opened = (argv.len() >= 2 && argv[0] == "--opened").then(|| PathBuf::from(argv.drain(..2).nth(1).unwrap()));

    // CLI escape hatch: keep the milestone 1–2 behavior for scripting/testing.
    if argv.iter().any(|a| a == "--print" || a == "--run") {
        std::process::exit(cli(&argv));
    }

    // GUI: optionally preload the first non-flag argument as a file.
    let initial = argv.iter().find(|a| !a.starts_with("--")).map(PathBuf::from);

    let installation = update::Installation::find();
    if installation.is_some() {
        update::announce_to_installer();
    }

    // The layout is designed at 1000×650 (and widens from 1400 px). Below the
    // minimum, the table's flexible column and the inspector run out of room.
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1000.0, 650.0])
        .with_min_inner_size([880.0, 600.0])
        .with_title(ui::APP_TITLE)
        // Files can be dropped onto the window to open them or embed tracks.
        .with_drag_and_drop(true);
    // Window/taskbar icon. Embedded at compile time; ignored if it won't decode.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "interlace",
        options,
        Box::new(|cc| {
            let mut app = ui::InterlaceApp::new(cc);
            if let Some(path) = initial {
                app.load_file(path);
            }
            if let Some(installation) = installation {
                app.enable_updates(&cc.egui_ctx, installation, opened.is_some());
            }
            if let Some(sign) = opened {
                std::fs::write(sign, "")?; // the window works, so the old version can go
            }
            Ok(Box::new(app))
        }),
    )
}

// --- CLI harness (milestones 1–2) --------------------------------------------

/// Returns a process exit code.
fn cli(argv: &[String]) -> i32 {
    let mut file: Option<String> = None;
    let mut out: Option<String> = None;
    let mut do_run = false;
    let mut strict = false;
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--run" => do_run = true,
            "--strict-interleave" => strict = true,
            "--print" => {} // print is implicit below
            "--out" => out = it.next().cloned(),
            _ => file = Some(arg.clone()),
        }
    }
    let Some(file) = file else {
        eprintln!("usage: interlace <media-file> [--print] [--run [--strict-interleave]] [--out <path>]");
        return 1;
    };

    let (ffprobe, ffmpeg) = ("ffprobe", "ffmpeg");
    let mut project = match Project::from_input(ffprobe, &PathBuf::from(&file)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Some(out) = out {
        project.output = PathBuf::from(out);
    }

    println!("ffmpeg {}", run::join_args(&project.to_args()));

    if do_run {
        println!("→ output: {}", project.output.display());
        return execute(ffmpeg, ffprobe, &project, strict);
    }
    0
}

/// Run the project and render progress to the terminal, then the check's
/// verdict. Returns 0 on success, 1 when ffmpeg failed, 2 when the output was
/// written but failed its interleaving check.
fn execute(ffmpeg: &str, ffprobe: &str, project: &Project, strict: bool) -> i32 {
    let names = check::plain_names(project);
    let options = run::RunOptions {
        overwrite: true,
        strict_interleave: strict,
        check: check::needed(project).then(|| check::Plan {
            ffprobe: ffprobe.into(),
            output: project.output.clone(),
            duration: project.duration_secs,
        }),
    };
    let updates = match run::run(ffmpeg, project, options) {
        Ok(handle) => handle.rx,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    for update in updates {
        match update {
            RunUpdate::Progress(p) => {
                let pct = p
                    .fraction
                    .map(|f| format!("{:5.1}%", f * 100.0))
                    .unwrap_or_else(|| "  ?  ".into());
                let speed = p.speed.map(|s| format!("{s:.2}x")).unwrap_or_else(|| "?".into());
                let size = p
                    .total_size
                    .map(|b| format!("{:.1} MiB", b as f64 / (1024.0 * 1024.0)))
                    .unwrap_or_else(|| "?".into());
                print!(
                    "\r  {pct}  t={:>7.1}s  speed={speed}  size={size}   ",
                    p.out_time_secs
                );
                let _ = std::io::stdout().flush();
            }
            RunUpdate::Checking { fraction } => {
                let pct = fraction.map(|f| format!("{:5.1}%", f * 100.0)).unwrap_or_else(|| "  ?  ".into());
                print!("\r  checking interleaving {pct}                              ");
                let _ = std::io::stdout().flush();
            }
            RunUpdate::Finished { result, check } => {
                println!();
                return match result {
                    Ok(()) => report_check(&check, &names, strict),
                    Err(f) => {
                        let code = f.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into());
                        eprintln!("ffmpeg failed (exit {code}):");
                        eprintln!("{}", f.stderr_tail);
                        1
                    }
                };
            }
        }
    }
    0
}

/// Print how the check after a run went and return the CLI's exit code for a
/// run whose ffmpeg succeeded.
fn report_check(outcome: &check::Outcome, names: &[String], strict: bool) -> i32 {
    match outcome {
        check::Outcome::Bad(bad) => {
            eprintln!("{}", check::summary(bad, names));
            for line in check::stretch_lines(bad, names) {
                eprintln!("  {line}");
            }
            eprintln!("{}", check::advice(bad));
            if !strict {
                eprintln!("To fix it, run again with --strict-interleave. {}", check::FIX);
            }
            2
        }
        check::Outcome::Skipped(why) => {
            println!("done (interleaving not checked: {why}).");
            0
        }
        check::Outcome::NotRun | check::Outcome::Clean => {
            println!("done.");
            0
        }
    }
}
