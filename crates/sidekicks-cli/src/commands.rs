//! The commands that call the daemon, one module each.

use std::path::{self, Path};

use anyhow::Context as _;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_std::terminal_text::strip_terminal_controls;
use tokio_util::sync::CancellationToken;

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
/// Fails on cancellation or if the path cannot be resolved or represented on the wire.
async fn service_path(
    path: &Path,
    guest: Option<GuestCli>,
    cancel: &CancellationToken,
) -> anyhow::Result<FilesystemPath> {
    let name = || one_line(&path.to_string_lossy());
    let resolve = async {
        match guest {
            Some(guest) => guest.service_path(path).await,
            None => {
                let file = path.to_owned();
                tokio::task::spawn_blocking(move || path::absolute(file)).await?
            }
        }
    };
    let absolute = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
        result = resolve => result.with_context(|| format!("could not resolve {}", name()))?,
    };
    let text = absolute.into_os_string().into_string().map_err(|path| {
        anyhow::anyhow!(
            "the path is not text: {}",
            one_line(&path.to_string_lossy())
        )
    })?;
    FilesystemPath::new(text).with_context(|| format!("the path cannot be sent: {}", name()))
}
