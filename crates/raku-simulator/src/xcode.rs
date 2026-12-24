//! Finds the Xcode that both the service and `simctl` should use.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

pub const OLDEST_SUPPORTED_MAJOR: u32 = 27;
/// Newest release the private calls were checked against.
const NEWEST_TESTED: (u32, u32) = (27, 3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xcode {
    pub developer_dir: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XcodeStatus {
    Ready(Xcode),
    /// Nothing selected, or only the Command Line Tools.
    Missing,
    TooOld {
        version: String,
    },
}

impl Xcode {
    pub fn is_untested(&self) -> bool {
        parse_version(&self.version).is_some_and(|version| version > NEWEST_TESTED)
    }
}

static AVAILABLE: AtomicBool = AtomicBool::new(false);

/// What the last [`detect`] found, without blocking.
pub fn is_available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

/// Blocks on a subprocess and file reads. Call from a background executor.
pub fn detect() -> XcodeStatus {
    let status = find();
    AVAILABLE.store(matches!(status, XcodeStatus::Ready(_)), Ordering::Relaxed);
    status
}

/// Whether `app` was built from `workspace`: it sits inside it, or in the
/// folder Xcode made for a project inside it. Both paths must already be
/// resolved. Reads files, so call it from a background executor.
///
/// This catches an app picked by mistake. It is no defense against an agent
/// that forges Xcode's records or copies an app into the project.
pub fn app_belongs_to(app: &Path, workspace: &Path) -> bool {
    app.starts_with(workspace)
        || derived_data().is_some_and(|builds| built_from(app, workspace, &builds))
}

/// Xcode's default location. A custom one only costs an extra approval.
fn derived_data() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    std::fs::canonicalize(Path::new(&home).join("Library/Developer/Xcode/DerivedData")).ok()
}

fn built_from(app: &Path, workspace: &Path, derived_data: &Path) -> bool {
    app.strip_prefix(derived_data)
        .ok()
        .and_then(|inside| inside.components().next())
        .and_then(|build| std::fs::read_to_string(derived_data.join(build).join("info.plist")).ok())
        .and_then(|plist| plist_string(&plist, "WorkspacePath"))
        .and_then(|project| std::fs::canonicalize(project).ok())
        .is_some_and(|project| project.starts_with(workspace))
}

fn find() -> XcodeStatus {
    let Ok(output) = Command::new("/usr/bin/xcode-select").arg("-p").output() else {
        return XcodeStatus::Missing;
    };
    if !output.status.success() {
        return XcodeStatus::Missing;
    }
    let directory = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let Some(plist) = version_plist(&directory) else {
        return XcodeStatus::Missing;
    };
    let Some(version) = std::fs::read_to_string(plist)
        .ok()
        .and_then(|plist| plist_string(&plist, "CFBundleShortVersionString"))
    else {
        return XcodeStatus::Missing;
    };
    status_for(directory.to_string_lossy().into_owned(), version)
}

fn status_for(developer_dir: String, version: String) -> XcodeStatus {
    match parse_version(&version) {
        Some((major, _)) if major >= OLDEST_SUPPORTED_MAJOR => XcodeStatus::Ready(Xcode {
            developer_dir,
            version,
        }),
        Some(_) => XcodeStatus::TooOld { version },
        None => XcodeStatus::Missing,
    }
}

/// `Xcode.app/Contents/Developer` sits beside `version.plist`. The Command
/// Line Tools directory has no such neighbour.
fn version_plist(developer_dir: &Path) -> Option<PathBuf> {
    let contents = developer_dir.parent()?;
    let plist = contents.join("version.plist");
    (contents.ends_with("Contents") && plist.is_file()).then_some(plist)
}

/// Reads one string from the flat XML property lists Xcode writes.
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let (_, rest) = plist.split_once(&format!("<key>{key}</key>"))?;
    let (value, _) = rest
        .trim_start()
        .strip_prefix("<string>")?
        .split_once("</string>")?;
    Some(
        value
            .trim()
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn parse_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xcode_27_is_the_oldest_supported_version() {
        let status = |version: &str| status_for("/x".into(), version.into());
        assert!(matches!(status("27.0"), XcodeStatus::Ready(_)));
        assert!(matches!(status("28.1.2"), XcodeStatus::Ready(_)));
        assert_eq!(
            status("26.4"),
            XcodeStatus::TooOld {
                version: "26.4".into()
            }
        );
        assert_eq!(status("?"), XcodeStatus::Missing);
    }

    #[test]
    fn versions_newer_than_the_tested_one_are_flagged() {
        let xcode = |version: &str| Xcode {
            developer_dir: String::new(),
            version: version.into(),
        };
        assert!(!xcode("27.3").is_untested());
        assert!(!xcode("27.0").is_untested());
        assert!(xcode("27.4").is_untested());
        assert!(xcode("28").is_untested());
    }

    #[test]
    fn version_is_read_from_the_plist() {
        let plist = "<dict><key>BuildVersion</key><string>5</string>\
            <key>CFBundleShortVersionString</key>\n\t<string>27.3</string></dict>";
        let version = |plist| plist_string(plist, "CFBundleShortVersionString");
        assert_eq!(version(plist).as_deref(), Some("27.3"));
        assert_eq!(version("<dict/>"), None);
        assert_eq!(
            plist_string("<key>P</key><string>/a &amp; b</string>", "P").as_deref(),
            Some("/a & b")
        );
    }

    #[test]
    fn apps_belong_to_the_workspace_that_built_them() {
        let root = std::env::temp_dir().join(format!("raku-derived-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::canonicalize(&root).unwrap()
        };
        let workspace = root.join("work");
        std::fs::create_dir_all(workspace.join("ios/App.xcodeproj")).unwrap();
        std::fs::create_dir_all(root.join("other/App.xcodeproj")).unwrap();
        let builds = root.join("DerivedData");
        let build = |name: &str, project: &Path| {
            let folder = root.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("info.plist"),
                format!(
                    "<key>WorkspacePath</key>\n<string>{}</string>",
                    project.display()
                ),
            )
            .unwrap();
            folder.join("Build/Products/Debug-iphonesimulator/App.app")
        };
        let project = workspace.join("ios/App.xcodeproj");
        let ours = build("DerivedData/App-a", &project);
        let theirs = build("DerivedData/App-b", &root.join("other/App.xcodeproj"));
        // Only Xcode's own folder counts, not any folder with its name.
        let lookalike = build("tmp/DerivedData/App-a", &project);
        assert!(app_belongs_to(&workspace.join("build/App.app"), &workspace));
        assert!(built_from(&ours, &workspace, &builds));
        assert!(!built_from(&theirs, &workspace, &builds));
        assert!(!built_from(&lookalike, &workspace, &builds));
        assert!(!built_from(&builds, &workspace, &builds));
        assert!(!app_belongs_to(&lookalike, &workspace));
        assert!(!app_belongs_to(&root.join("work-2/App.app"), &workspace));
        assert!(!app_belongs_to(&root.join("App.app"), &workspace));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn command_line_tools_are_not_an_xcode() {
        assert_eq!(
            version_plist(Path::new("/Library/Developer/CommandLineTools")),
            None
        );
    }
}
