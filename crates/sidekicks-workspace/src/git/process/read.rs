//! Local Git calls with bounded output. A call using a private folder keeps
//! ownership of it until the whole tree has stopped, even if the reader leaves.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use sidekicks_platforms::{ChildTreeOutput, ChildTreeOutputError};
use sidekicks_std::child_run::{
    ChildCheck, ChildCommand, ChildRunError, run_child_to_end, run_child_to_reap,
};

use super::{
    GitCall, GitError, GitLaunch, GitOutput, GitRead, GitRunner, PreparedCall, exited_failure,
};

impl PreparedCall {
    fn command(self, executable: &GitLaunch) -> ChildCommand {
        let command = GitRunner::git_command(
            &executable.path,
            &executable.login,
            self.arguments,
            self.environment,
            self.input.is_some(),
            Stdio::piped(),
        );
        ChildCommand {
            command,
            input: self.input,
        }
    }
}

impl GitRunner {
    /// Return a failed call at once and track its tree's end separately, so an
    /// unresponsive mount cannot hold the reader beyond its deadline.
    pub(super) async fn run_git(
        &self,
        executable: &GitLaunch,
        call: PreparedCall,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        let ChildCommand { command, input } = call.command(executable);
        let output = run_child_to_end(
            &self.spawner,
            move || Ok(command),
            input,
            timeout,
            self.limits.output_bytes,
            Some(&self.tree_ends),
        )
        .await
        .map_err(|error| match error {
            ChildRunError::Start(error) => GitError::Start(error),
            ChildRunError::Output(error) => error.into(),
            ChildRunError::TimedOut => GitError::TimedOut { timeout },
        })?;
        answer(output)
    }

    /// Read on this disk, checking a private resource after queueing and retaining
    /// it through teardown. An unconfirmed start or exit requires leaving it intact.
    /// Fails as a Git read, including an expired deadline or a failed ownership check.
    pub(crate) async fn run_checked_read<R: Send + 'static, T: Send + 'static>(
        &self,
        call: GitCall,
        resource: R,
        check: impl Future<Output = io::Result<()>> + Send + 'static,
        unconfirmed: impl FnOnce(R) + Send + 'static,
        state: T,
        read: GitRead<T>,
    ) -> Result<(GitOutput, T), GitError> {
        let timeout = call
            .timeout
            .unwrap_or(self.limits.timeout)
            .min(self.limits.timeout);
        let executable = self.local_executable().await?;
        let command = self.prepare(&executable, call).await?.command(&executable);
        // A timeout or a dropped reader can leave the owner finishing the tree.
        // Keep shutdown waiting on that owner through the last reap.
        let (output, (_, state)) = run_child_to_reap(
            &self.spawner,
            command,
            ChildCheck::AfterQueue(Box::pin(check)),
            timeout,
            read.output(self.limits.output_bytes),
            ((resource, self.tree_ends.token()), state),
            |((resource, _tree), _)| unconfirmed(resource),
        )
        .await
        .map_err(|error| match error.downcast::<ChildTreeOutputError>() {
            Ok(output) => GitError::from(output),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => GitError::TimedOut { timeout },
            Err(error) => GitError::Start(error),
        })?;
        Ok((answer(output)?, state))
    }
}

fn answer(output: ChildTreeOutput) -> Result<GitOutput, GitError> {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.success() {
        return Ok(GitOutput {
            stdout: output.stdout,
            stderr,
        });
    }
    Err(exited_failure(output.status, output.stdout, stderr))
}
