//! The interactive command and its pipes. A distribution owns its own stop and kill deadlines.

use std::future::ready;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use process_wrap::tokio::ChildWrapper;
use sidekicks_platforms::wsl::CALL_DEADLINE;
use sidekicks_platforms::{
    ChildEnd, ChildExit, NO_BROWSER_OPENER, is_native_spawn_refusal, wrap_child_command,
};
use sidekicks_provider::child_ending::{ChildEnding, ChildEnds};
use sidekicks_provider::driver::HelperModeServices;
use sidekicks_provider::driver::contract::account::ProviderSignInStart;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{self, GuestCommand};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::task::AbortOnDropHandle;

use crate::account::sign_in::STOP_GRACE;
use crate::account::{ClaudeAccountCommand, ClaudeProbeFolders};
use crate::spawn::command::compose_claude_command;

/// The variable naming the program Claude Code opens its sign-in page with.
const BROWSER_VARIABLE: &str = "BROWSER";

/// A pipe whose owner may be a local process or the distribution server.
pub(super) type Output = Box<dyn AsyncRead + Send + Unpin>;

/// The command's standard input for private sign-in controls.
pub(super) type Input = Box<dyn AsyncWrite + Send + Unpin>;

/// A child held until its exit, including when its address is refused.
pub(super) enum SignInChild {
    /// The daemon owns the child and escalates a failed stop.
    Native(Box<dyn ChildWrapper>),
    /// The server owns the child tree for the lifetime of this stream.
    Guest {
        ends: Arc<ChildEnds>,
        exit: AbortOnDropHandle<io::Result<ChildExit>>,
    },
}

/// The streams of a started sign-in.
pub(super) struct SignInProcess {
    pub(super) child: SignInChild,
    pub(super) input: Input,
    pub(super) output: Output,
    pub(super) errors: Output,
}

impl SignInProcess {
    /// Only the initiating client opens the verification address. Keep its browser environment
    /// out of this private control process, including when the provider runs in a distribution.
    pub(super) async fn start(
        sources: &HelperModeServices,
        executable: &ResolvedProviderExecutable,
        arguments: Vec<String>,
        working_folder: &Path,
        selection: ClaudeProbeFolders,
        start: &mut ProviderSignInStart,
    ) -> io::Result<Self> {
        if let Some(guest) = &executable.guest {
            let mut environment = executable.environment.clone();
            environment.retain(|(key, _)| key != BROWSER_VARIABLE);
            environment.push((BROWSER_VARIABLE.to_owned(), guest.no_browser_opener.clone()));
            let command = GuestCommand::provider(
                &executable.start,
                arguments,
                environment,
                working_folder.to_owned(),
                Vec::new(),
            );
            let cancellation = start.cancellation.clone();
            let mut progress = |step| start.guest_dispatch(step);
            let mut check = selection.guest_check();
            check.progress = Some(&mut progress);
            let child = wsl::launch_checked(
                &sources.spawner,
                guest,
                command,
                wsl::GuestLaunchInput::NoSecret,
                check,
                ready(Ok(())),
                cancellation.cancelled(),
            )
            .await?;
            return Ok(Self {
                child: SignInChild::Guest {
                    ends: child.ends,
                    exit: child.exit,
                },
                input: Box::new(child.input),
                output: Box::new(child.output),
                errors: Box::new(child.error),
            });
        }
        let mut command = compose_claude_command(
            &executable.start,
            &arguments,
            &executable.environment,
            working_folder,
        );
        command
            .env(BROWSER_VARIABLE, NO_BROWSER_OPENER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let daemon_pid = std::process::id();
        let (_guard, check) = selection.native_check(start.cancellation.child_token());
        let (receipt, dispatch) = start.native_dispatch();
        let result = sources
            .spawner
            .run(move || {
                let mut refused = false;
                let child = wrap_child_command(command, daemon_pid).spawn_with(|native| {
                    check()?;
                    dispatch.send(()).map_err(|()| io::ErrorKind::Interrupted)?;
                    // A wrapper can fail after the program started. Only classify the
                    // native spawn itself, before the wrapper handles the child.
                    native.spawn().inspect_err(|error| {
                        refused = is_native_spawn_refusal(error);
                    })
                });
                (child, refused)
            })
            .await;
        // Check the handoff even when the spawner's own reply was lost.
        drop(receipt);
        let (child, refused) = result?;
        if refused {
            start.native_spawn_refused();
        }
        let mut child = child?;
        Ok(Self {
            input: Box::new(child.stdin().take().expect("the sign-in's input is piped")),
            output: Box::new(
                child
                    .stdout()
                    .take()
                    .expect("the sign-in's output is piped"),
            ),
            errors: Box::new(
                child
                    .stderr()
                    .take()
                    .expect("the sign-in's errors are piped"),
            ),
            child: SignInChild::Native(child),
        })
    }
}

/// A lost launch or exit reply leaves only the original folder stream to
/// confirm that no queued launch or live child can still write credentials.
/// A busy registration can be checked again. Never reconnect by path.
pub(super) async fn settle_login(command: ClaudeAccountCommand) -> io::Result<()> {
    let folder = command.temporary.ok_or(io::ErrorKind::InvalidInput)?;
    if command.executable.guest.is_none() {
        folder.leave_unremoved();
        return Err(io::ErrorKind::NotConnected.into());
    }
    let selected = folder.selection();
    tokio::time::timeout(CALL_DEADLINE, async {
        loop {
            match selected.close_launch_admission().await {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                result => return result,
            }
        }
    })
    .await??;
    folder.remove().await;
    Ok(())
}

impl SignInChild {
    /// Wait for the writer to exit. The control reply alone names the login outcome.
    pub(super) async fn wait(&mut self) -> io::Result<()> {
        match self {
            Self::Native(child) => child.wait().await.map(drop),
            Self::Guest { exit, .. } => exit.await.map_err(io::Error::other)?.map(drop),
        }
    }

    /// A completed control stream normally exits on EOF. A cancellation requests stop
    /// immediately. Even a failed stop arms escalation until the writer has actually exited.
    pub(super) async fn stop(&mut self, completed: bool) -> io::Result<()> {
        if completed && let Ok(status) = tokio::time::timeout(STOP_GRACE, self.wait()).await {
            return status;
        }
        let mut ending = ChildEnding::new(STOP_GRACE);
        if let Err(error) = self.ask(&mut ending, ChildEnd::Stop) {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "Claude Code's sign-in could not be asked to stop"
            );
        }
        tokio::select! {
            status = self.wait() => status,
            () = ending.kill_due() => {
                self.ask(&mut ending, ChildEnd::Kill)?;
                tokio::time::timeout(STOP_GRACE, self.wait()).await?
            }
        }
    }

    /// Requests the end once. The owner of the process handles escalation.
    fn ask(&mut self, ending: &mut ChildEnding, end: ChildEnd) -> io::Result<()> {
        match self {
            Self::Native(child) => ending.ask(&mut **child, end),
            Self::Guest { ends, .. } => {
                ends.ask(end);
                Ok(())
            }
        }
    }
}
