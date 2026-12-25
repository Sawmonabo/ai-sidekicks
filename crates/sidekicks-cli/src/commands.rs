//! The commands that call the daemon, one module each.

use std::path::{self, Path};

use anyhow::Context as _;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_std::terminal_text::strip_terminal_controls;

pub(crate) mod account;
pub(crate) mod crash;
pub(crate) mod daemon;
pub(crate) mod data;
pub(crate) mod open;
pub(crate) mod workflow;

/// Keep untrusted names, paths and diagnostics on a single terminal line.
pub(crate) fn one_line(text: &str) -> String {
    let text = text.replace('\r', " ");
    strip_terminal_controls(text.as_bytes()).replace(['\n', '\t'], " ")
}

/// Resolve a file or folder for the local service from the invoking terminal.
/// Fails if the path cannot be resolved or represented on the wire.
fn service_path(path: &Path) -> anyhow::Result<FilesystemPath> {
    let name = || one_line(&path.to_string_lossy());
    let absolute = path::absolute(path).with_context(|| format!("could not resolve {}", name()))?;
    let text = absolute.into_os_string().into_string().map_err(|path| {
        anyhow::anyhow!(
            "the path is not text: {}",
            one_line(&path.to_string_lossy())
        )
    })?;
    FilesystemPath::new(text).with_context(|| format!("the path cannot be sent: {}", name()))
}
