use std::fs;
use std::path::{Path, PathBuf};

use super::read_codex_self_update;

// The marker file's folder under a Codex home, as the installer lays it out.
fn standalone_folder(codex_home: &Path) -> PathBuf {
    codex_home.join("packages").join("standalone")
}

// Killed by reading every failure as an absent file, which would call a folder at the marker's
// path a pinned install.
#[tokio::test]
async fn an_unreadable_marker_surfaces() {
    let codex_home = tempfile::tempdir().expect("a scratch folder");
    fs::create_dir_all(standalone_folder(codex_home.path()).join("auto-update-version"))
        .expect("a folder is made at the marker's path");

    let read = read_codex_self_update(codex_home.path()).await;

    assert!(
        read.is_err(),
        "a folder at the marker's path reads {read:?}"
    );
}
