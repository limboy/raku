//! Locating packaged resources next to the running Raku executable.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};

pub(crate) fn resources_directory(executable: &Path) -> anyhow::Result<PathBuf> {
    let directory = executable
        .parent()
        .ok_or_else(|| anyhow!("Raku executable has no parent"))?;
    Ok(directory
        .parent()
        .ok_or_else(|| anyhow!("Raku app bundle is malformed"))?
        .join("Resources"))
}

pub(crate) fn packaged_file(path: &Path, name: &str) -> anyhow::Result<PathBuf> {
    if !path.is_file() {
        bail!("{name} is missing from this Raku build: {}", path.display());
    }
    Ok(path.to_path_buf())
}

pub(crate) fn host_executable_path() -> anyhow::Result<PathBuf> {
    std::env::var_os(crate::APP_EXECUTABLE_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| std::env::current_exe().context("Raku executable path is unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_resources_live_in_the_app_bundle() {
        let executable = Path::new("/Applications/Raku.app/Contents/MacOS/Raku");
        assert_eq!(
            resources_directory(executable).unwrap(),
            Path::new("/Applications/Raku.app/Contents/Resources")
        );
    }
}
