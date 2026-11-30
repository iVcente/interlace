//! The settings interlace remembers between sessions.
//!
//! They ride on eframe's `persistence` feature: eframe hands `InterlaceApp::new`
//! the storage it loaded at startup and calls `App::save` on exit and every 30 s,
//! writing one RON file in the platform's data folder (`%APPDATA%\interlace\data\app.ron`
//! on Windows). That file also keeps egui's memory, so the window's size and
//! position and the dragged panel sizes come back too, at no cost here.
//!
//! Only choices the user made on purpose are saved: the binary paths (ffmpeg,
//! ffprobe, mpv) and the preview length. Session state (the project, selection, cue views) is not.
//! Everything is one `Settings` value under one key, with `#[serde(default)]`,
//! so a file written by an older or newer version still loads: missing fields
//! take their defaults and unknown ones are ignored.

use super::InterlaceApp;
use serde::{Deserialize, Serialize};

/// The storage key the settings are saved under.
const KEY: &str = "settings";

/// What is saved, as plain data apart from the app so it can be (de)serialized.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    /// The ffmpeg binary: a bare name resolved via PATH, or a full path.
    pub(crate) ffmpeg: String,
    /// The ffprobe binary, as `ffmpeg`.
    pub(crate) ffprobe: String,
    /// The mpv binary, as `ffmpeg`. Detection may replace a bare `mpv` with the
    /// full path it found, which is then what's saved.
    pub(crate) mpv: String,
    /// The preview clip's length in seconds, one of `preview::LENGTHS`.
    pub(crate) preview_len: f64,
}

impl Default for Settings {
    /// What a first start uses: every binary from PATH, 30 s previews.
    fn default() -> Self {
        Self { ffmpeg: "ffmpeg".into(), ffprobe: "ffprobe".into(), mpv: "mpv".into(), preview_len: 30.0 }
    }
}

impl Settings {
    /// The app's current settings, as `save` writes them.
    pub(crate) fn of(app: &InterlaceApp) -> Self {
        Self {
            ffmpeg: app.ffmpeg.clone(),
            ffprobe: app.ffprobe.clone(),
            mpv: app.mpv.clone(),
            preview_len: app.preview_len,
        }
    }

    /// Put these settings into `app`. A value the UI can't show or use falls back
    /// to its default, because a hand-edited or older file shouldn't leave the
    /// app in a state no control can fix: an empty binary path becomes the bare
    /// name again, and a length the switch doesn't offer becomes 30 s.
    pub(crate) fn apply(self, app: &mut InterlaceApp) {
        let default = Settings::default();
        let or_default = |value: String, fallback: String| if value.trim().is_empty() { fallback } else { value };
        app.ffmpeg = or_default(self.ffmpeg, default.ffmpeg);
        app.ffprobe = or_default(self.ffprobe, default.ffprobe);
        app.mpv = or_default(self.mpv, default.mpv);
        app.preview_len =
            if crate::preview::LENGTHS.contains(&self.preview_len) { self.preview_len } else { default.preview_len };
    }

    /// The settings saved in `storage`, if any were (none on a first start, or
    /// when the file is unreadable).
    pub(crate) fn load(storage: &dyn eframe::Storage) -> Option<Self> {
        eframe::get_value(storage, KEY)
    }

    /// Write these settings into `storage`; eframe flushes it to disk.
    pub(crate) fn store(&self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, KEY, self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::Storage as _;
    use std::collections::HashMap;

    /// An in-memory `eframe::Storage`, standing in for eframe's file storage.
    #[derive(Default)]
    struct MemStorage(HashMap<String, String>);

    impl eframe::Storage for MemStorage {
        /// @see more info in eframe's `Storage::get_string`.
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }

        /// @see more info in eframe's `Storage::set_string`.
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.into(), value);
        }

        /// @see more info in eframe's `Storage::remove_string`.
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }

        /// @see more info in eframe's `Storage::flush`.
        fn flush(&mut self) {}
    }

    #[test]
    fn settings_round_trip_through_storage() {
        let mut app = InterlaceApp::empty();
        app.ffmpeg = r"C:\tools\ffmpeg\bin\ffmpeg.exe".into();
        app.ffprobe = r"C:\tools\ffmpeg\bin\ffprobe.exe".into();
        app.mpv = r"C:\Program Files\MPV Player\mpv.exe".into();
        app.preview_len = 60.0;

        let mut storage = MemStorage::default();
        Settings::of(&app).store(&mut storage);

        let mut restored = InterlaceApp::empty();
        Settings::load(&storage).expect("saved").apply(&mut restored);
        assert_eq!(restored.ffmpeg, app.ffmpeg);
        assert_eq!(restored.ffprobe, app.ffprobe);
        assert_eq!(restored.mpv, app.mpv);
        assert_eq!(restored.preview_len, 60.0);
    }

    #[test]
    fn nothing_saved_loads_nothing() {
        assert_eq!(Settings::load(&MemStorage::default()), None);
    }

    #[test]
    fn missing_fields_take_defaults() {
        // As a file from a version that saved only the ffmpeg path would hold.
        let mut storage = MemStorage::default();
        storage.set_string(KEY, r#"(ffmpeg: "D:\\ff\\ffmpeg.exe")"#.into());
        let loaded = Settings::load(&storage).expect("partial settings load");
        assert_eq!(loaded.ffmpeg, r"D:\ff\ffmpeg.exe");
        assert_eq!(loaded.ffprobe, "ffprobe");
        assert_eq!(loaded.mpv, "mpv");
        assert_eq!(loaded.preview_len, 30.0);
    }

    #[test]
    fn unusable_values_fall_back_to_defaults() {
        let mut app = InterlaceApp::empty();
        Settings { ffmpeg: "  ".into(), ffprobe: String::new(), mpv: String::new(), preview_len: 45.0 }.apply(&mut app);
        assert_eq!(app.ffmpeg, "ffmpeg");
        assert_eq!(app.ffprobe, "ffprobe");
        assert_eq!(app.mpv, "mpv");
        assert_eq!(app.preview_len, 30.0);
    }
}
