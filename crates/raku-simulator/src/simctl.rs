//! Everything Apple's supported command line can do. All of it blocks, so
//! call it from a background executor.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::Deserialize;

use crate::xcode::Xcode;

const SHUTDOWN_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Light,
    Dark,
}

impl Appearance {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Shutdown,
    Booting,
    Booted,
    /// On its way to [`DeviceState::Shutdown`]. It cannot boot until then.
    ShuttingDown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub udid: String,
    pub name: String,
    /// Such as "iOS 26.3".
    pub runtime: String,
    pub state: DeviceState,
}

impl Device {
    pub fn is_booted(&self) -> bool {
        self.state == DeviceState::Booted
    }
}

fn simctl(xcode: &Xcode) -> Command {
    let mut command = Command::new("/usr/bin/xcrun");
    command
        .env("DEVELOPER_DIR", &xcode.developer_dir)
        .arg("simctl")
        .stdin(Stdio::null());
    command
}

fn run(command: &mut Command) -> anyhow::Result<Vec<u8>> {
    let output = command.output().context("could not run simctl")?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        // simctl prints a general line first and the reason last.
        let reason = error
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("simctl failed");
        bail!("{reason}");
    }
    Ok(output.stdout)
}

/// Available iOS and iPadOS devices, booted ones first, then newest iOS.
pub fn list_devices(xcode: &Xcode) -> anyhow::Result<Vec<Device>> {
    parse_devices(&run(simctl(xcode).args([
        "list",
        "devices",
        "available",
        "--json",
    ]))?)
}

fn parse_devices(json: &[u8]) -> anyhow::Result<Vec<Device>> {
    #[derive(Deserialize)]
    struct Listing {
        devices: BTreeMap<String, Vec<Entry>>,
    }
    #[derive(Deserialize)]
    struct Entry {
        udid: String,
        name: String,
        state: String,
    }
    let listing: Listing =
        serde_json::from_slice(json).context("could not read the simulator list")?;
    let mut devices = Vec::new();
    for (runtime, entries) in listing.devices {
        // com.apple.CoreSimulator.SimRuntime.iOS-26-3
        let Some(version) = runtime
            .rsplit('.')
            .next()
            .and_then(|name| name.strip_prefix("iOS-"))
        else {
            continue;
        };
        let order: Vec<u32> = version
            .split('-')
            .filter_map(|part| part.parse().ok())
            .collect();
        for entry in entries {
            devices.push((
                order.clone(),
                Device {
                    udid: entry.udid,
                    name: entry.name,
                    runtime: format!("iOS {}", version.replace('-', ".")),
                    state: match entry.state.as_str() {
                        "Booted" => DeviceState::Booted,
                        "Booting" => DeviceState::Booting,
                        "Shutdown" => DeviceState::Shutdown,
                        _ => DeviceState::ShuttingDown,
                    },
                },
            ));
        }
    }
    // Stable, so devices keep simctl's order within a runtime.
    devices.sort_by(|(left_order, left), (right_order, right)| {
        right
            .is_booted()
            .cmp(&left.is_booted())
            .then_with(|| right_order.cmp(left_order))
    });
    Ok(devices.into_iter().map(|(_, device)| device).collect())
}

/// Boots the device if needed and waits until it is usable. Returns the
/// [`boot_id`] if this call started that boot.
pub fn boot(xcode: &Xcode, udid: &str) -> anyhow::Result<Option<u32>> {
    // Some versions of simctl report success for a device that was already
    // running, so its exit status cannot answer who booted it.
    wait_for_shutdown(xcode, udid)?;
    let before = boot_id(udid);
    if let Err(error) = run(simctl(xcode).args(["boot", udid])) {
        let running = list_devices(xcode)?
            .iter()
            .any(|device| device.udid == udid && device.state != DeviceState::Shutdown);
        if !running {
            return Err(error);
        }
    }
    run(simctl(xcode).args(["bootstatus", udid]))?;
    Ok(boot_id(udid).filter(|boot| Some(*boot) != before))
}

/// Returns at once unless the device is in the middle of shutting down.
fn wait_for_shutdown(xcode: &Xcode, udid: &str) -> anyhow::Result<()> {
    let deadline = Instant::now() + SHUTDOWN_LIMIT;
    while list_devices(xcode)?
        .iter()
        .any(|device| device.udid == udid && device.state == DeviceState::ShuttingDown)
    {
        if Instant::now() >= deadline {
            bail!("the simulator is taking too long to shut down");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

/// Changes every time the device boots. `None` while it is shut down.
pub fn boot_id(udid: &str) -> Option<u32> {
    // Each boot runs its own launchd, started from the device's data folder.
    let processes = run(Command::new("/bin/ps").args(["-axo", "pid=,command="])).ok()?;
    find_boot_id(&String::from_utf8_lossy(&processes), udid)
}

fn find_boot_id(processes: &str, udid: &str) -> Option<u32> {
    processes.lines().find_map(|line| {
        let (pid, command) = line.trim_start().split_once(' ')?;
        (command.trim_start().starts_with("launchd_sim ") && command.contains(udid))
            .then(|| pid.parse().ok())
            .flatten()
    })
}

pub fn shutdown(xcode: &Xcode, udid: &str) -> anyhow::Result<()> {
    run(simctl(xcode).args(["shutdown", udid])).map(drop)
}

/// Installs an app bundle and returns its bundle identifier.
pub fn install(xcode: &Xcode, udid: &str, app: &Path) -> anyhow::Result<String> {
    let identifier = bundle_identifier(app)?;
    run(simctl(xcode).args(["install", udid]).arg(app))?;
    Ok(identifier)
}

fn bundle_identifier(app: &Path) -> anyhow::Result<String> {
    let output = run(Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(app.join("Info.plist")))
    .context("not an app bundle")?;
    let identifier = String::from_utf8_lossy(&output).trim().to_owned();
    if identifier.is_empty() {
        bail!("the app has no bundle identifier");
    }
    Ok(identifier)
}

pub fn launch(xcode: &Xcode, udid: &str, bundle_id: &str) -> anyhow::Result<()> {
    run(simctl(xcode).args(["launch", udid, bundle_id])).map(drop)
}

pub fn open_url(xcode: &Xcode, udid: &str, url: &str) -> anyhow::Result<()> {
    run(simctl(xcode).args(["openurl", udid, url])).map(drop)
}

pub fn set_clipboard(xcode: &Xcode, udid: &str, text: &str) -> anyhow::Result<()> {
    let mut child = simctl(xcode)
        .args(["pbcopy", udid])
        // pbcopy reads its input in the current locale.
        .env("LANG", "en_US.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run simctl")?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(text.as_bytes())?;
    }
    if !child.wait()?.success() {
        bail!("could not copy text to the simulator");
    }
    Ok(())
}

pub fn get_clipboard(xcode: &Xcode, udid: &str) -> anyhow::Result<String> {
    let output = run(simctl(xcode)
        .env("LANG", "en_US.UTF-8")
        .args(["pbpaste", udid]))?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}

pub fn get_appearance(xcode: &Xcode, udid: &str) -> anyhow::Result<Appearance> {
    let output = run(simctl(xcode).args(["ui", udid, "appearance"]))?;
    let value = String::from_utf8_lossy(&output).trim().to_ascii_lowercase();
    match value.as_str() {
        "dark" => Ok(Appearance::Dark),
        _ => Ok(Appearance::Light),
    }
}

pub fn set_appearance(xcode: &Xcode, udid: &str, appearance: Appearance) -> anyhow::Result<()> {
    run(simctl(xcode).args(["ui", udid, "appearance", appearance.as_arg()])).map(drop)
}

pub fn set_location(xcode: &Xcode, udid: &str, lat: f64, lon: f64) -> anyhow::Result<()> {
    let coords = format!("{lat:.6},{lon:.6}");
    run(simctl(xcode).args(["location", udid, "set", &coords])).map(drop)
}

pub fn clear_location(xcode: &Xcode, udid: &str) -> anyhow::Result<()> {
    run(simctl(xcode).args(["location", udid, "clear"])).map(drop)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddedSummary {
    pub apps_installed: usize,
    pub media_added: usize,
    pub files_copied: usize,
}

/// Installs `.app` bundles, adds photos/videos to the Photos library, and
/// copies other files into the simulator's Files app storage.
pub fn add_items(xcode: &Xcode, udid: &str, paths: &[PathBuf]) -> anyhow::Result<AddedSummary> {
    let mut summary = AddedSummary::default();
    let mut media = Vec::new();
    let mut files = Vec::new();
    for path in paths {
        if is_app_bundle(path) {
            let bundle_id = install(xcode, udid, path)?;
            let _ = launch(xcode, udid, &bundle_id);
            summary.apps_installed += 1;
        } else if is_media_file(path) {
            media.push(path);
        } else if path.is_file() {
            files.push(path);
        }
    }
    if !media.is_empty() {
        let mut command = simctl(xcode);
        command.args(["addmedia", udid]);
        for path in &media {
            command.arg(path);
        }
        run(&mut command)?;
        summary.media_added = media.len();
    }
    if !files.is_empty() {
        let target_dir = simulator_files_dir(udid)?;
        std::fs::create_dir_all(&target_dir)
            .with_context(|| format!("could not access {}", target_dir.display()))?;
        for path in &files {
            let Some(name) = path.file_name() else {
                continue;
            };
            let destination = unique_destination(&target_dir, name);
            std::fs::copy(path, &destination)
                .with_context(|| format!("could not copy {}", path.display()))?;
            summary.files_copied += 1;
        }
    }
    Ok(summary)
}

fn is_app_bundle(path: &Path) -> bool {
    path.is_dir()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn is_media_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "heic"
            | "heif"
            | "gif"
            | "webp"
            | "tif"
            | "tiff"
            | "bmp"
            | "mov"
            | "mp4"
            | "m4v"
    )
}

fn simulator_files_dir(udid: &str) -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().context("could not locate home directory")?;
    let data = home
        .join("Library/Developer/CoreSimulator/Devices")
        .join(udid)
        .join("data");
    let app_groups = data.join("Containers/Shared/AppGroup");
    if let Ok(entries) = std::fs::read_dir(&app_groups) {
        for entry in entries.flatten() {
            let storage = entry.path().join("File Provider Storage");
            if storage.is_dir() {
                return Ok(storage);
            }
        }
    }
    Ok(data.join("Documents"))
}

fn unique_destination(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for index in 2..10_000 {
        let next = match ext {
            Some(ext) => dir.join(format!("{stem} {index}.{ext}")),
            None => dir.join(format!("{stem} {index}")),
        };
        if !next.exists() {
            return next;
        }
    }
    candidate
}

/// Active screen recording backed by `simctl io <udid> recordVideo`.
pub struct Recording {
    child: Child,
    path: PathBuf,
    stopped: bool,
}

impl Recording {
    pub fn start(xcode: &Xcode, udid: &str, path: PathBuf) -> anyhow::Result<Self> {
        let child = simctl(xcode)
            .args(["io", udid, "recordVideo", "--codec=h264", "--force"])
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start simulator screen recording")?;
        Ok(Self {
            child,
            path,
            stopped: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sends SIGINT so `simctl` flushes and finalizes the MP4 container.
    pub fn stop(mut self) -> anyhow::Result<PathBuf> {
        self.stopped = true;
        let pid = self.child.id() as libc::pid_t;
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait()? {
                Some(_) => break,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        if !self.path.exists() {
            bail!("recording stopped before any video was written");
        }
        Ok(self.path.clone())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        let _ = self.child.try_wait();
    }
}

/// A PNG the right way up for the frontmost app.
pub fn screenshot(xcode: &Xcode, udid: &str) -> anyhow::Result<Vec<u8>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // simctl writes nothing when asked for standard output.
    let path = std::env::temp_dir().join(format!(
        "raku-simulator-{}-{}.png",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = run(simctl(xcode)
        .args(["io", udid, "screenshot", "--type=png"])
        .arg(&path))
    .and_then(|_| std::fs::read(&path).context("could not read the screenshot"));
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_id_is_the_device_launchd() {
        let processes = "  501 /bin/zsh -c launchd_sim /Devices/AAAA/data\n\
            39716 launchd_sim /Devices/AAAA/data/var/run/launchd_bootstrap.plist\n\
            38537 launchd_sim /Devices/BBBB/data/var/run/launchd_bootstrap.plist\n";
        assert_eq!(find_boot_id(processes, "AAAA"), Some(39716));
        assert_eq!(find_boot_id(processes, "BBBB"), Some(38537));
        assert_eq!(find_boot_id(processes, "CCCC"), None);
    }

    #[test]
    fn devices_list_booted_first_then_newest_ios() {
        let json = br#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-18-5":[
                {"udid":"A","name":"iPhone 16","state":"Booted"}],
            "com.apple.CoreSimulator.SimRuntime.iOS-9-3":[
                {"udid":"B","name":"iPhone 6s","state":"Shutdown"}],
            "com.apple.CoreSimulator.SimRuntime.iOS-26-3":[
                {"udid":"C","name":"iPhone 17","state":"Shutdown"},
                {"udid":"D","name":"iPhone Air","state":"Booting"}],
            "com.apple.CoreSimulator.SimRuntime.watchOS-26-0":[
                {"udid":"E","name":"Watch","state":"Booted"}]}}"#;
        let devices = parse_devices(json).unwrap();
        let ids: Vec<_> = devices.iter().map(|device| device.udid.as_str()).collect();
        assert_eq!(ids, ["A", "C", "D", "B"]);
        assert_eq!(devices[0].runtime, "iOS 18.5");
        assert_eq!(devices[2].state, DeviceState::Booting);
        assert!(parse_devices(b"nope").is_err());
    }
}
