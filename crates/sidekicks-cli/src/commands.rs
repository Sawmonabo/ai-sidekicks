//! The commands that call the daemon, one module each.

use std::io::Write;
use std::path::{self, Path};

use anyhow::Context as _;
use futures::StreamExt as _;
use serde::Serialize;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::method::{Method, SubscriptionMethod};
use sidekicks_contracts::wire::attachment;
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_std::terminal_text::strip_terminal_controls;
use tokio_util::sync::CancellationToken;

pub(crate) mod account;
pub(crate) mod agent;
pub(crate) mod crash;
pub(crate) mod daemon;
pub(crate) mod data;
pub(crate) mod device;
mod input;
pub(crate) mod mcp;
pub(crate) mod open;
pub(crate) mod provider_account;
pub(crate) mod relay;
pub(crate) mod session;
pub(crate) mod workflow;

/// An explicit on or off argument.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

/// The spelling used by the terminal and the Windows CLI.
pub(crate) const fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

/// One connected command with cancellation, terminal-safe refusals and a choice of output.
struct CommandClient<'a> {
    guest: Option<GuestCli>,
    client: &'a JsonRpcClient,
    cancel: &'a CancellationToken,
    json: bool,
}

impl CommandClient<'_> {
    // call_until registers immediately. A Ctrl-C during the preceding read
    // must not start another page or a mutation when that read answers.
    async fn call<M: Method + 'static>(&self, params: &M::Params) -> anyhow::Result<M::Result> {
        if self.cancel.is_cancelled() {
            return Err(ClientError::Canceled.into());
        }
        Self::received(self.client.call_until::<M>(params, self.cancel).await)
    }

    async fn subscribe<M: SubscriptionMethod + 'static>(
        &self,
        params: &M::Params,
    ) -> anyhow::Result<(M::Result, Subscription<M::Emission>)> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(ClientError::Canceled.into()),
            opened = async { self.client.subscribe::<M>(params).await } => Self::received(opened),
        }
    }

    async fn next<T>(&self, feed: &mut Subscription<T>) -> anyhow::Result<Option<T>> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(ClientError::Canceled.into()),
            update = feed.next() => update.map(Self::received).transpose(),
        }
    }

    // Opening a subscription and making a call share the same refusal display.
    fn received<T>(reply: Result<T, ClientError>) -> anyhow::Result<T> {
        match reply {
            Ok(response) => Ok(response),
            Err(ClientError::Remote(mut remote)) => {
                remote.message = one_line(&remote.message);
                let code = remote.data.as_ref().map(|data| one_line(&data.refusal));
                let error = anyhow::Error::new(ClientError::Remote(remote));
                match code {
                    Some(code) => Err(error.context(code)),
                    None => Err(error),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn render<T: Serialize>(
        &self,
        result: &T,
        text: impl FnOnce(&T) -> anyhow::Result<String>,
    ) -> anyhow::Result<String> {
        if self.json {
            Ok(attachment::to_standalone_json(result)?)
        } else {
            text(result)
        }
    }
}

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
        if let Some(guest) = guest {
            guest.service_path(path).await
        } else {
            let file = path.to_owned();
            tokio::task::spawn_blocking(move || path::absolute(file)).await?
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

fn write_line(output: &mut impl Write, result: &str) -> anyhow::Result<()> {
    writeln!(output, "{result}")?;
    output.flush()?;
    Ok(())
}
