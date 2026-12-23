//! Shared application identity used by the daemon and desktop client.

use std::path::{Path, PathBuf};

#[cfg(debug_assertions)]
pub const APP_NAME: &str = "Raku Debug";
#[cfg(not(debug_assertions))]
pub const APP_NAME: &str = "Raku";

#[cfg(debug_assertions)]
pub const APP_ID: &str = "sh.raku.dev";
#[cfg(not(debug_assertions))]
pub const APP_ID: &str = "sh.raku";

#[cfg(debug_assertions)]
pub const URL_SCHEME: &str = "raku-debug";
#[cfg(not(debug_assertions))]
pub const URL_SCHEME: &str = "raku";

#[cfg(debug_assertions)]
pub const DATA_DIRECTORY_NAME: &str = "Raku Debug";
#[cfg(not(debug_assertions))]
pub const DATA_DIRECTORY_NAME: &str = "Raku";

/// The directory holding the task database and everything stored beside it.
///
/// Debug builds use the checkout's gitignored `temp/`, so development never
/// touches the installed app's data and a bad state is thrown away by deleting
/// one directory. Release builds use the per-user application support
/// directory.
pub fn data_directory() -> PathBuf {
    if cfg!(debug_assertions) {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest
            .parent()
            .and_then(Path::parent)
            .unwrap_or(manifest)
            .join("temp")
    } else {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(DATA_DIRECTORY_NAME)
    }
}
