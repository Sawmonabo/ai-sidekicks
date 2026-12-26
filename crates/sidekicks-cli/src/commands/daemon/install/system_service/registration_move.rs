//! The installer and its offline move child share two private pipes. The child keeps the
//! lock and the proof of each transfer until it receives the registration decision.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context as _, ensure};
use serde::de::DeserializeOwned;
use sidekicks_contracts::daemon::mode_outcome::{
    DaemonModeOutcome, SecretsMoveRefusalDetails, SecretsMoveRollback,
};
use sidekicks_contracts::daemon::secrets_place::{
    RegistrationDecision, RegistrationStage, SECRETS_REGISTER_MODE,
};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_platforms::Spawner;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdout, Command};

use super::InstallFailure;
use crate::commands::data::offline_mode::{
    can_restore_after_move_refusal, mode_result, store_details,
};

/// The child that still owns the data folder. Dropping it cannot authorize a reversal.
pub(super) struct RegistrationMove {
    child: Child,
    answers: BufReader<ChildStdout>,
}

impl RegistrationMove {
    /// Start a move into files and wait for its verified copies. Propagate a refusal
    /// only after the child exits. No other answer permits registration.
    pub(super) async fn start(program: &Path, spawner: &Spawner) -> Result<Self, InstallFailure> {
        let mut command = Command::new(program);
        command
            .args(SECRETS_REGISTER_MODE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = spawner
            .run(move || command.spawn())
            .await
            .context("the service installation thread stopped before it answered")
            .map_err(InstallFailure::Unknown)?
            // Pipe setup can fail after the child has started. Only an
            // explicit refusal from the child confirms a clean outcome.
            .context("could not confirm the start of the background service's credential move")
            .map_err(InstallFailure::Unknown)?;
        let answers = BufReader::new(child.stdout.take().expect("the child's output is piped"));
        let mut moving = Self { child, answers };
        let answer = moving
            .answer::<RegistrationStage>()
            .await
            .map_err(InstallFailure::Unknown)?;
        if matches!(&answer, DaemonModeOutcome::Error(_)) {
            drop(moving.child.stdin.take());
            moving
                .check_exit(false)
                .await
                .map_err(InstallFailure::Unknown)?;
        }
        match mode_result(answer) {
            Ok(RegistrationStage::Ready) => Ok(moving),
            Err(error) if can_restore_after_move_refusal(&error) => {
                Err(InstallFailure::Other(error))
            }
            Err(error) => Err(InstallFailure::Unknown(error)),
        }
    }

    /// Send the decision to the same child. Rollback succeeds only on a store refusal
    /// explicitly confirming that all changes were undone.
    pub(super) async fn finish(mut self, decision: RegistrationDecision) -> anyhow::Result<()> {
        let mut input = self.child.stdin.take().expect("the child's input is piped");
        input.write_all(&serde_json::to_vec(&decision)?).await?;
        drop(input);
        let answer = self.answer::<()>().await?;
        self.check_exit(matches!(answer, DaemonModeOutcome::Result(())))
            .await?;
        let result = mode_result(answer);
        match decision {
            RegistrationDecision::Commit => result,
            RegistrationDecision::RollBack => {
                let Err(failure) = result else {
                    anyhow::bail!("the credential move did not confirm rollback");
                };
                if store_details::<SecretsMoveRefusalDetails>(&failure)
                    .is_some_and(|details| details.rollback == SecretsMoveRollback::Confirmed)
                {
                    Ok(())
                } else {
                    Err(failure)
                }
            }
        }
    }

    /// End the exchange without granting permission to commit or roll back.
    pub(super) async fn abandon(mut self) -> anyhow::Result<()> {
        drop(self.child.stdin.take());
        let answer = self.answer::<()>().await?;
        self.check_exit(false).await?;
        ensure!(
            matches!(answer, DaemonModeOutcome::Error(_)),
            "expected an interrupted move"
        );
        Ok(())
    }

    async fn answer<T: DeserializeOwned>(&mut self) -> anyhow::Result<DaemonModeOutcome<T>> {
        let mut line = Vec::new();
        let mut bounded = (&mut self.answers).take(MAX_MESSAGE_BYTES as u64);
        bounded.read_until(b'\n', &mut line).await?;
        ensure!(
            line.ends_with(b"\n"),
            "the credential move gave no complete answer"
        );
        serde_json::from_slice(&line).context("could not read the credential move's answer")
    }

    async fn check_exit(&mut self, success: bool) -> anyhow::Result<()> {
        ensure!(
            self.answers.fill_buf().await?.is_empty(),
            "the credential move gave an unexpected extra answer"
        );
        let status = self.child.wait().await?;
        ensure!(
            status.code() == Some(if success { 0 } else { 1 }),
            "the credential move ended unexpectedly ({status})"
        );
        Ok(())
    }
}
