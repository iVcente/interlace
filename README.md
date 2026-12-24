# interlace

A focused native desktop app for **remuxing** media -- reordering, tagging,
removing, extracting, inserting, and converting the streams inside a video file --
built as a friendly GUI over `ffmpeg`/`ffprobe`.

Five of its six operations are lossless container edits (`-c copy`): they rewrap
your streams in seconds without re-encoding. Only audio conversion re-encodes.

## What it does

- **Reorder** streams by dragging rows into the output order you want;
- **Tag** language, title, and `default`/`forced` flags per stream -- plus a
  title for the whole output file. Select several rows (Ctrl/Shift-click) to
  edit them all at once;
- **Remove** streams you don't want (and Restore them if you change your mind);
- **Extract** a single stream to its own file (`.aac`, `.srt`, …), picking the
  right container automatically;
- **Insert** an external audio or subtitle track from another file;
- **Convert** audio to AAC/AC3/Opus/FLAC/MP3 with bitrate and channel
  control, in place or as an extra stream next to the original.

### Checking sync

- **Sync offset** on any audio or subtitle track, whether it came from another
  file or lives inside the video: nudge it in 0.05 s steps until it lines up.
- **Tune in mpv**: the play button beside the offset opens the film in
  [mpv](https://mpv.io) with that track selected, starting at the preview start
  time. Changes go both ways while it's open: the stepper moves the track in
  mpv, and mpv's own keys (Ctrl + / Ctrl − for audio, z / x for subtitles) move
  the offset here. Clicking a cue jumps mpv there.
- **Subtitle cues**: list a text subtitle's lines with their times (offset
  included), filter them, and click one to jump the preview there.
- **Preview clips**: render 10, 30 or 60 seconds of the real output from any
  start time and open it in your default player. Choose the clip's audio and
  subtitle track from its dropdowns, or None to leave one out; selecting a track
  in the table sets its dropdown too. Those are the only tracks of their kinds in
  the clip, so the player can't pick another.

A stream's cue list opens from its inspector and belongs to it: it hides when you
select something else, and comes back as you left it, without reading the file
again, when you return.

Together that's one quick loop: read the lines, click one, preview, nudge the
offset, preview again.

### Drag and drop

Drop files anywhere on the window. An overlay shows exactly what will happen
before you let go: **open** a video, **replace** the current one (you're asked
first if you have edits), or **insert** audio and subtitle files as tracks.
Files it can't use are listed as skipped. Drops, and removing a source file, can
be undone from the toast that follows, or with **Ctrl+Z**.

### The command

The assembled ffmpeg command is one click away (the terminal button), and
**editable** -- tweak it and hit Run to execute your own command verbatim.
Before a run, interlace flags common container/codec mismatches (e.g. an ASS
subtitle bound for an MP4) with a suggestion. While it runs you get progress,
elapsed time and speed, and a Cancel button; if ffmpeg fails, **View log** shows
its full error output.

## Install

1. Download `interlace-<version>-setup.exe` from the
   [latest release](https://github.com/iVcente/interlace/releases/latest) and run
   it. It needs no administrator. Windows may warn about an unknown publisher,
   because the installer isn't signed.
2. Install ffmpeg if you don't have it (see [Requirements](#requirements)).

**Updates are one click.** An installed interlace looks for a new release when it
opens, or when you press **Check for updates** in Settings. It downloads the
installer, compares it with the checksum GitHub publishes, and shows a banner.
**Restart to update** swaps the program and reopens your video; edits aren't
saved, so the banner says when you'd lose some. If the new version doesn't start,
the old one is put back. A copy you built yourself never updates or looks for updates.

**Uninstalling** (from Windows' installed apps) removes the program and its
settings.

## Requirements

interlace calls `ffmpeg` and `ffprobe` -- it does **not** bundle them.

- Install a recent ffmpeg build and put `ffmpeg`/`ffprobe` on your `PATH`, or
- Open **Settings** (the gear button) and point it at your binaries directly.

[mpv](https://mpv.io) is optional: only **Tune in mpv** needs it. interlace looks
for it on `PATH` and where its Windows installer puts it.

Settings shows the detected version (or a clear error) for each. For a missing
one it offers the winget command to install it (with a Copy button) and a link
to its download page; after installing, **Re-check** finds it without a restart.
If ffmpeg can't be found, a banner says so and links straight to Settings.

interlace remembers those paths (mpv's too), the preview length, and the window's size,
position and panel sizes between sessions, in `%APPDATA%\interlace\data\app.ron`.

## Usage

1. Open interlace from the Start menu, or run `interlace.exe <file>`, and drop a
   video on the window (or use **Add file…**).
2. Insert extra tracks with **+ Audio** / **+ Subtitle**, or drop them in.
3. Edit: drag rows to reorder, click a row to edit it in the inspector on the
   right, use **Remove** / **Extract to file…** at its bottom.
4. Check a stretch of the result from the **Preview** card at the bottom if you
   like. Its start time, length and tracks only shape that temporary clip.
5. Check the output path in the **Run** card under it, then press **Run**. If the
   output exists you'll be asked before it's overwritten.

Wide windows (1400 px and up) split the table into codec, language, title and
source columns, and add a stream-details section to the inspector. The
inspector (up to half of a large window) and the command panel can both be
resized by dragging their edges.

### Command-line

The logic core is also scriptable:

```
interlace <file> --print            # print the ffmpeg command and exit
interlace <file> --run [--out P]    # run it, streaming progress, and exit
interlace --version                 # print the version and exit
```

## Building from source

Requires a recent Rust toolchain (edition 2024).

```
cargo run                    # launch the GUI
cargo test                   # run the test suite
scripts\package.ps1          # build the installer in dist\ (needs Inno Setup 6)
```

## Release

1. Raise the version in `Cargo.toml` and commit it.
2. Run `scripts\package.ps1`. It needs [Inno Setup 6](https://jrsoftware.org/isinfo.php)
   (`winget install JRSoftware.InnoSetup`) and builds
   `dist\interlace-<version>-setup.exe`.
3. Create a GitHub release with the tag `v<version>` and attach the installer
   under exactly that name. Updates use it too.

## Notes

- Releases aren't signed. The checksum shows that a download is intact, but
  whoever controls the GitHub account decides what an update contains.
- Windows-first; the code is portable but only packaged/tested on Windows so far.
- Bundled fonts: Ubuntu (Ubuntu Font Licence, see `assets/fonts/UFL.txt`) and
  Phosphor icons (MIT, via `egui-phosphor`). Subtitle text in other scripts uses
  the Windows system fonts (Segoe UI, Microsoft YaHei, Yu Gothic, Malgun Gothic,
  Leelawadee UI) when present.
