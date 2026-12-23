//! The folder each provider keeps its homes' scratch folders in, one per daemon: in the session's
//! runtime folder where the system keeps one, short so that a socket a provider binds below it
//! fits, else in the daemon's data folder.

use std::path::{Path, PathBuf};

use sidekicks_platforms::session_runtime_folder;

use crate::service_log::provider_home_key;

// The leading hex digits of a key a scratch folder is named by, few since a provider binds sockets
// below these folders and a socket's path is bounded.
const SCRATCH_FOLDER_KEY_HEX_DIGITS: usize = 6;

// The start of the name of a daemon's folder in the session's runtime folder.
const RUNTIME_SCRATCH_FOLDER_PREFIX: &str = "sk";

/// The folder in the data folder that holds the scratch folders where no runtime folder is kept.
pub const DATA_SCRATCH_FOLDER_NAME: &str = "provider-scratch";

/// The folder the providers of the daemon whose data folder is `data_folder` keep their homes'
/// scratch folders in: in the session's runtime folder where the system keeps one, `sk` and the
/// data folder's [`scratch_folder_key`], so two daemons of one person never share it and an erase
/// removes its own; else `provider-scratch` in `data_folder`. Reads the environment, makes nothing.
pub fn provider_scratch_folder(data_folder: &Path) -> PathBuf {
    match session_runtime_folder() {
        Some(runtime_folder) => runtime_folder.join(format!(
            "{RUNTIME_SCRATCH_FOLDER_PREFIX}{}",
            scratch_folder_key(data_folder)
        )),
        None => data_folder.join(DATA_SCRATCH_FOLDER_NAME),
    }
}

/// The name a scratch folder of the folder `owner` takes: the leading digits of its
/// [`provider_home_key`], so the name stays short.
pub fn scratch_folder_key(owner: &Path) -> String {
    provider_home_key(owner)[..SCRATCH_FOLDER_KEY_HEX_DIGITS].to_owned()
}
