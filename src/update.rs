//! Finds, checks and installs new versions of an installed interlace.
//!
//! Releases live on GitHub and consist of one file, the installer built by
//! `scripts/package.ps1`. An update downloads that installer, compares it with
//! the checksum GitHub publishes, has it hand out its `interlace.exe` without
//! installing anything (`/UNPACK=`), and swaps the program itself. Swapping it
//! here rather than running the installer is what allows going back: the old
//! program stays in `previous` until the new window has proved that it opens.
//!
//! Only the copy the installer put in `%LOCALAPPDATA%\interlace\app` is ever
//! replaced (`Installation::find`), so `cargo run` and a loose `.exe` never
//! update themselves or touch the network.
//!
//! Several interlace windows can be open at once, so a lock file lets only one
//! of them download or install at a time. Downloading is left to the `curl` that
//! ships with Windows. Everything here blocks; `ui/update.rs` calls it on threads.

use crate::run::no_window;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

/// The installed program's file name.
const PROGRAM: &str = "interlace.exe";
/// Where GitHub describes the latest release.
const LATEST: &str = "https://api.github.com/repos/iVcente/interlace/releases/latest";
/// What the address of every release file starts with.
const DOWNLOADS: &str = "https://github.com/iVcente/interlace/releases/download/";
/// Where Windows lists the installed app. The ID is the one in `scripts/installer.iss`.
const APPS_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{B4B0D0C6-52D3-4E5B-9A7E-6F1C2D83A915}_is1";
/// How long a new window may take to open before the old version comes back.
const PATIENCE: Duration = Duration::from_secs(30);

/// A version such as 2.5.0. Releases use nothing else, so anything else is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    /// This program's own version.
    pub fn own() -> Self {
        env!("CARGO_PKG_VERSION").parse().expect("Cargo.toml has a plain version")
    }
}

impl FromStr for Version {
    type Err = String;

    /// See [`FromStr::from_str`].
    fn from_str(text: &str) -> Result<Self, String> {
        let parts: Result<Vec<u32>, _> = text.split('.').map(str::parse).collect();
        match parts.as_deref() {
            Ok([major, minor, patch]) => Ok(Self(*major, *minor, *patch)),
            _ => Err(format!("the release's version `{text}` isn't one interlace knows")),
        }
    }
}

impl fmt::Display for Version {
    /// See [`fmt::Display::fmt`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// GitHub's description of a release, reduced to what's used.
#[derive(Debug, Deserialize)]
struct Release {
    /// The tag: the version after a `v`.
    tag_name: String,
    assets: Vec<Asset>,
}

/// One file of a [`Release`].
#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// `sha256:` and hexadecimal digits, computed by GitHub on upload.
    digest: Option<String>,
}

/// The installer worth downloading, as [`choose`] picked it.
#[derive(Debug, PartialEq)]
struct Download {
    version: Version,
    url: String,
    /// The expected SHA-256, in hexadecimal.
    sha256: String,
}

/// The release's installer if it is newer than `current`, `None` if it isn't.
/// Fails on a newer release without a trustworthy installer.
fn choose(release: &Release, current: Version) -> Result<Option<Download>, String> {
    let version: Version = release.tag_name.trim_start_matches('v').parse()?;
    if version <= current {
        return Ok(None);
    }
    let name = format!("interlace-{version}-setup.exe");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("release {version} has no {name}"))?;
    if !asset.browser_download_url.starts_with(DOWNLOADS) {
        return Err(format!("{name} would come from an unexpected address"));
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| format!("{name} has no checksum"))?;
    Ok(Some(Download { version, url: asset.browser_download_url.clone(), sha256: sha256.into() }))
}

/// A new version, downloaded and checked but not installed.
#[derive(Debug)]
pub struct Package {
    pub version: Version,
    /// The new program, still in the download folder.
    program: PathBuf,
    /// Keeps other windows from emptying the download folder.
    _lock: File,
}

#[cfg(test)]
impl Package {
    /// A ready package for UI tests, which only look at its version.
    pub fn fake(version: &str) -> Self {
        let lock = File::open(std::env::current_exe().unwrap()).unwrap();
        Self { version: version.parse().unwrap(), program: PathBuf::new(), _lock: lock }
    }
}

/// The copy of interlace that the installer put on this computer.
#[derive(Debug, Clone)]
pub struct Installation {
    /// The folder with the program, `%LOCALAPPDATA%\interlace\app`.
    app: PathBuf,
}

impl Installation {
    /// The installation, if this process is running from it.
    pub fn find() -> Option<Self> {
        let app = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("interlace").join("app");
        let program = std::env::current_exe().ok()?;
        let full = |path: &Path| fs::canonicalize(path).ok();
        (full(program.parent()?)? == full(&app)?).then_some(Self { app })
    }

    /// Download and check the latest version, if it is newer than `current`.
    pub fn download(&self, current: Version) -> Result<Option<Package>, String> {
        let lock = self.lock()?;
        let folder = self.app.join("download");
        let io = |e: io::Error| format!("the download folder can't be used: {e}");
        remove_folder(&folder).map_err(io)?;
        fs::create_dir_all(&folder).map_err(io)?;

        let description = folder.join("latest.json");
        fetch(LATEST, &description)?;
        let release: Release = serde_json::from_slice(&fs::read(&description).map_err(io)?)
            .map_err(|e| format!("GitHub's answer can't be read: {e}"))?;
        let Some(Download { version, url, sha256 }) = choose(&release, current)? else {
            return Ok(None);
        };

        let installer = folder.join("setup.exe");
        fetch(&url, &installer)?;
        if !hex(&Sha256::digest(fs::read(&installer).map_err(io)?)).eq_ignore_ascii_case(&sha256) {
            return Err(format!("the installer of {version} doesn't match its checksum"));
        }

        let unpacked = folder.join("program");
        fs::create_dir_all(&unpacked).map_err(io)?;
        // The exit code means nothing here: handing the program out ends the
        // installer early, which it reports as a failure. The file is what counts.
        quiet(&installer)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES"])
            .arg(format!("/UNPACK={}", unpacked.display()))
            .status()
            .map_err(|e| format!("the installer of {version} doesn't run: {e}"))?;
        let program = unpacked.join(PROGRAM);
        if !program.is_file() {
            return Err(format!("the installer of {version} doesn't contain {PROGRAM}"));
        }
        let said = output(quiet(&program).arg("--version"))?;
        if said.trim() != format!("interlace {version}") {
            return Err(format!("the installer of {version} contains `{}`", said.trim()));
        }
        Ok(Some(Package { version, program, _lock: lock }))
    }

    /// Replace the program with `package`'s and open its window, with `file` in
    /// it if given. Returns once that window works, so the caller can close its
    /// own; on any failure the old program is back in place.
    pub fn install(&self, package: Package, file: Option<&Path>) -> Result<(), String> {
        self.replace(&package.program)?;
        if let Err(why) = self.open_window(file) {
            return Err(match self.restore() {
                Ok(()) => format!("version {} doesn't start, so the old one was kept: {why}", package.version),
                Err(e) => format!("version {} doesn't start ({why}), and the old one couldn't be put back: {e}", package.version),
            });
        }
        self.register(package.version);
        Ok(())
    }

    /// Open the installed program and wait until its window has started. The new
    /// process says so by creating the file named by `--opened`.
    fn open_window(&self, file: Option<&Path>) -> Result<(), String> {
        let sign = self.app.join("opened");
        match fs::remove_file(&sign) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        let mut window = Command::new(self.app.join(PROGRAM))
            .arg("--opened")
            .arg(&sign)
            .args(file)
            .spawn()
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        while started.elapsed() < PATIENCE {
            if sign.exists() {
                let _ = fs::remove_file(&sign);
                return Ok(());
            }
            if let Ok(Some(status)) = window.try_wait() {
                return Err(format!("it ended right away ({status})"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // It has to be gone before the old program can take its place.
        let _ = window.kill();
        let _ = window.wait();
        Err("its window didn't open".into())
    }

    /// Move the current program to `previous` and `new` into its place. Windows
    /// lets a running program be renamed, though not overwritten or deleted.
    fn replace(&self, new: &Path) -> Result<(), String> {
        let previous = self.app.join("previous");
        // Fails while a window from before the last update is still open.
        remove_folder(&previous)
            .map_err(|e| format!("the version before this one is still in use; close other interlace windows ({e})"))?;
        let failed = |e: io::Error| format!("the program can't be replaced: {e}");
        fs::create_dir_all(&previous).map_err(failed)?;
        let (current, old) = (self.app.join(PROGRAM), previous.join(PROGRAM));
        fs::rename(&current, &old).map_err(failed)?;
        fs::rename(new, &current).map_err(|e| {
            let _ = fs::rename(&old, &current);
            failed(e)
        })
    }

    /// Undo [`Self::replace`]. The refused program goes back to `download`, which
    /// the next check empties.
    fn restore(&self) -> io::Result<()> {
        let current = self.app.join(PROGRAM);
        fs::rename(&current, self.app.join("download").join(PROGRAM))?;
        fs::rename(self.app.join("previous").join(PROGRAM), current)
    }

    /// Show `version` in Windows' list of installed apps, whose entry otherwise
    /// keeps the version the installer wrote. Best-effort: it's only a label.
    fn register(&self, version: Version) {
        let version = version.to_string();
        let _ = quiet(&system("reg.exe"))
            .args(["add", APPS_KEY, "/f", "/v", "DisplayVersion", "/d", &version])
            .stdout(Stdio::null())
            .status();
    }

    /// Take the lock that one window at a time holds from checking until its
    /// update is installed. Released when the file is dropped.
    fn lock(&self) -> Result<File, String> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.app.join("update.lock"))
            .map_err(|e| format!("the program folder can't be written: {e}"))?;
        file.try_lock().map_err(|_| "another interlace window is taking care of updates".to_string())?;
        Ok(file)
    }
}

/// Create the named mutex the installer and uninstaller look for (`AppMutex`),
/// so they ask to close interlace instead of failing on a locked program. It is
/// held until the process ends, so the handle is deliberately not kept.
#[cfg(windows)]
pub fn announce_to_installer() {
    use windows::Win32::System::Threading::CreateMutexW;
    // SAFETY: the name is a static string and no security attributes are passed.
    let _ = unsafe { CreateMutexW(None, false, windows::core::w!("interlace-window")) };
}

#[cfg(not(windows))]
pub fn announce_to_installer() {}

/// Remove `folder` with everything in it, if it exists.
fn remove_folder(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The full path of a program that is part of Windows, so one of the same name
/// elsewhere on PATH is never run instead.
fn system(name: &str) -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windows).join("System32").join(name)
}

/// A command for `program` without a console window or input.
fn quiet(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    no_window(&mut cmd);
    cmd
}

/// Run `cmd` to its end and return what it printed, or what it complained about.
fn output(cmd: &mut Command) -> Result<String, String> {
    let output = cmd.output().map_err(|e| format!("{} doesn't run: {e}", cmd.get_program().display()))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let complaint = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if complaint.is_empty() { output.status.to_string() } else { complaint })
}

/// Download `url` to `target`.
fn fetch(url: &str, target: &Path) -> Result<(), String> {
    let mut curl = quiet(&system("curl.exe"));
    curl.args(["--fail", "--silent", "--show-error", "--location", "--proto-redir", "=https"])
        .args(["--connect-timeout", "15", "--max-time", "300", "--user-agent", "interlace", "--output"])
        .arg(target)
        .arg(url);
    output(&mut curl).map(drop).map_err(|e| format!("the download failed: {e}"))
}

/// `bytes` as lowercase hexadecimal digits.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An installation in a fresh temp folder, holding the program `old` and a
    /// downloaded `new`. Removed again on drop.
    struct Fixture(Installation);

    impl Fixture {
        fn new(name: &str) -> Self {
            let app = std::env::temp_dir().join(format!("interlace-update-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&app);
            fs::create_dir_all(app.join("download")).unwrap();
            fs::write(app.join(PROGRAM), "old").unwrap();
            fs::write(app.join("download").join("new"), "new").unwrap();
            Self(Installation { app })
        }

        fn new_program(&self) -> PathBuf {
            self.0.app.join("download").join("new")
        }

        fn read(&self, path: &str) -> String {
            fs::read_to_string(self.0.app.join(path)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.app);
        }
    }

    /// A release tagged `tag` with one file.
    fn release(tag: &str, name: &str, url: &str, digest: Option<&str>) -> Release {
        Release {
            tag_name: tag.into(),
            assets: vec![Asset {
                name: name.into(),
                browser_download_url: url.into(),
                digest: digest.map(Into::into),
            }],
        }
    }

    const NAME: &str = "interlace-2.10.0-setup.exe";

    fn url() -> String {
        format!("{DOWNLOADS}v2.10.0/{NAME}")
    }

    #[test]
    fn versions_compare_by_number() {
        let version = |text: &str| text.parse::<Version>();
        assert!(version("2.10.0").unwrap() > version("2.9.12").unwrap());
        assert_eq!(version("2.5.0").unwrap().to_string(), "2.5.0");
        for bad in ["", "1.2", "1.2.3.4", "1.2.3-beta", "nightly"] {
            assert!(version(bad).is_err(), "{bad}");
        }
        Version::own(); // Cargo.toml's version parses
    }

    #[test]
    fn a_newer_release_is_chosen_and_others_are_not() {
        let release = release("v2.10.0", NAME, &url(), Some("sha256:ab12"));
        let chosen = choose(&release, Version(2, 9, 0)).unwrap().expect("newer");
        assert_eq!(chosen, Download { version: Version(2, 10, 0), url: url(), sha256: "ab12".into() });
        assert_eq!(choose(&release, Version(2, 10, 0)), Ok(None));
        assert_eq!(choose(&release, Version(3, 0, 0)), Ok(None));
    }

    /// A release from before the installer (only a zip) counts as up to date for
    /// anyone on it or later, and the reply is parsed as GitHub words it.
    #[test]
    fn githubs_answer_is_read() {
        let json = r#"{"tag_name":"v2.5.0","draft":false,"assets":[{"name":"interlace-2.5.0-win-x64.zip",
            "browser_download_url":"https://github.com/x.zip","digest":null,"size":1}]}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(choose(&release, Version(2, 5, 0)), Ok(None));
        assert!(choose(&release, Version(2, 4, 0)).is_err());
    }

    #[test]
    fn doubtful_releases_are_refused() {
        let good = Some("sha256:ab12");
        for (what, release) in [
            ("other name", release("v2.10.0", "interlace-2.9.0-setup.exe", &url(), good)),
            ("other place", release("v2.10.0", NAME, "https://example.com/setup.exe", good)),
            ("no checksum", release("v2.10.0", NAME, &url(), None)),
            ("other checksum", release("v2.10.0", NAME, &url(), Some("md5:ab12"))),
            ("odd tag", release("nightly", NAME, &url(), good)),
        ] {
            assert!(choose(&release, Version(2, 9, 0)).is_err(), "{what}");
        }
    }

    #[test]
    fn replacing_keeps_the_old_program_and_restoring_brings_it_back() {
        let f = Fixture::new("replace");
        f.0.replace(&f.new_program()).unwrap();
        assert_eq!(f.read(PROGRAM), "new");
        assert_eq!(f.read("previous/interlace.exe"), "old");
        f.0.restore().unwrap();
        assert_eq!(f.read(PROGRAM), "old");
    }

    #[test]
    fn a_failed_replacement_leaves_the_old_program() {
        let f = Fixture::new("failed");
        assert!(f.0.replace(&f.0.app.join("missing")).is_err());
        assert_eq!(f.read(PROGRAM), "old");
    }

    /// Neither fake program can start, so the update has to undo itself.
    #[test]
    fn a_version_that_does_not_start_is_undone() {
        let f = Fixture::new("undone");
        let package = Package { version: Version(9, 0, 0), program: f.new_program(), _lock: f.0.lock().unwrap() };
        let error = f.0.install(package, None).unwrap_err();
        assert!(error.contains("the old one was kept"), "{error}");
        assert_eq!(f.read(PROGRAM), "old");
    }

    #[test]
    fn one_window_updates_at_a_time() {
        let f = Fixture::new("lock");
        let held = f.0.lock().unwrap();
        assert!(f.0.lock().is_err());
        drop(held);
        assert!(f.0.lock().is_ok());
    }
}
