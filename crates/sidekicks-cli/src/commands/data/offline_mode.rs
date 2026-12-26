//! The run of a `data` command that acts with the background service stopped: a service that
//! answers refuses the command before it asks anything, then the person's yes, then the daemon's
//! own program run in one of its offline modes, whose one JSON answer on its standard output says
//! how the act went.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Context as _;
use serde::de::DeserializeOwned;
use sidekicks_client::daemon_connection::DaemonEndpoint;
use sidekicks_client::error::{ClientError, RemoteError};
use sidekicks_contracts::daemon::mode_outcome::{
    DaemonModeOutcome, SecretsMoveRefusalDetails, SecretsMoveRollback,
};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_platforms::{
    DaemonInstance, ISOLATED_HOME_OPTION, prepare_windowless_command, read_child_exit,
};
use tokio_util::sync::CancellationToken;

use crate::commands::daemon::start::is_daemon_answering;
use crate::connected_command::{
    daemon_endpoint, interruptible, run_listening_for_ctrl_c, with_cancellation,
};
use crate::daemon_program::daemon_program;
use crate::exit_codes::{CommandFailure, describe_child_ending};

/// Refuse a running service before preparing the command. A declined question returns none.
/// On a lost reply, read the receipt once if available. Never repeat the original command.
pub(crate) fn run_offline_command<T: DeserializeOwned>(
    instance: &DaemonInstance,
    command: &'static str,
    prepare: impl AsyncFnOnce(&Path, &CancellationToken) -> anyhow::Result<Option<Vec<OsString>>>,
    receipt: Option<Vec<OsString>>,
) -> anyhow::Result<Option<T>> {
    run_listening_for_ctrl_c(async |ctrl_c| {
        let endpoint = daemon_endpoint(instance, ctrl_c).await?;
        with_cancellation(ctrl_c, async |cancel| {
            refuse_while_running(&endpoint, command, cancel).await
        })
        .await?;
        let program = interruptible(ctrl_c, async {
            tokio::task::spawn_blocking(|| daemon_program(None)).await?
        })
        .await?;
        let Some(arguments) =
            with_cancellation(ctrl_c, async |cancel| prepare(&program, cancel).await).await?
        else {
            return Ok(None);
        };
        match run_offline_mode(instance, &program, arguments).await {
            Ok(result) => Ok(Some(result)),
            Err(error) => {
                if let Some(read) = receipt
                    && !matches!(
                        error.downcast_ref::<ClientError>(),
                        Some(ClientError::Remote(_))
                    )
                {
                    return run_offline_mode(instance, &program, read)
                        .await
                        .with_context(|| {
                            format!(
                                "Could not confirm the restore after losing its reply ({error})"
                            )
                        })
                        .map(Some);
                }
                Err(error)
            }
        }
    })
}

/// Runs the daemon's program `program` with `arguments` for `instance` on a blocking thread.
/// An isolated mode starts without a Windows console window. Fails as the start does, as a
/// `ClientError::Remote` when the mode refuses or fails, or with the process's ending if its
/// standard output does not carry an answer.
pub(crate) async fn run_offline_mode<T: DeserializeOwned>(
    instance: &DaemonInstance,
    program: &Path,
    mut arguments: Vec<OsString>,
) -> anyhow::Result<T> {
    let isolated_home = instance.isolated_home();
    if let Some(home) = isolated_home {
        drop(arguments.splice(..0, [OsString::from(ISOLATED_HOME_OPTION), home.into()]));
    }
    let is_isolated = isolated_home.is_some();
    let run_program = program.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        let mut command = Command::new(run_program);
        command
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if is_isolated {
            prepare_windowless_command(&mut command);
        }
        command.output()
    })
    .await
    .context("the background service's program stopped before it answered")?
    .with_context(|| {
        format!(
            "could not run the background service's program {}",
            program.display()
        )
    })?;
    let answer = serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "the background service's program ended {} with no answer that reads",
            describe_child_ending(&read_child_exit(&output.status, None))
        )
    })?;
    mode_result(answer)
}

/// Preserve the service's refusal and exit category on both offline mode transports.
pub(crate) fn mode_result<T>(answer: DaemonModeOutcome<T>) -> anyhow::Result<T> {
    match answer {
        DaemonModeOutcome::Result(value) => Ok(value),
        DaemonModeOutcome::Error(error) => {
            Err(ClientError::Remote(RemoteError::from(error)).into())
        }
    }
}

/// Read a store refusal using the fields of the mode that sent it.
pub(crate) fn store_details<T: DeserializeOwned>(failure: &anyhow::Error) -> Option<T> {
    let ClientError::Remote(remote) = failure.downcast_ref::<ClientError>()? else {
        return None;
    };
    if remote.code != i64::from(JsonRpcErrorCode::DomainRefusal.code())
        || !remote.is_refusal(RefusalCode::DaemonDataStoreUnavailable)
    {
        return None;
    }
    remote.details()
}

/// Before registration, the mode can refuse a lock or fail during setup without
/// changing anything. A store error needs explicit confirmation of rollback.
pub(crate) fn can_restore_after_move_refusal(failure: &anyhow::Error) -> bool {
    let Some(ClientError::Remote(remote)) = failure.downcast_ref::<ClientError>() else {
        return false;
    };
    (remote.data.is_none() && remote.code == i64::from(JsonRpcErrorCode::InternalError.code()))
        || (remote.code == i64::from(JsonRpcErrorCode::DomainRefusal.code())
            && remote.is_refusal(RefusalCode::DaemonDataFolderHeld))
        || store_details::<SecretsMoveRefusalDetails>(failure)
            .is_some_and(|details| details.rollback == SecretsMoveRollback::Confirmed)
}

/// Allow the offline command only for an absent listener. Any answer, including a
/// refusal or a repair notice, fails with [`CommandFailure::ServiceRunning`]. Propagate
/// cancellation and all other connection failures.
async fn refuse_while_running(
    endpoint: &DaemonEndpoint,
    command: &'static str,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    // A repairing service is running too, so its details are not shown.
    let mut on_repairing = |_| {};
    let answered = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
        answered = is_daemon_answering(endpoint, &mut on_repairing) => answered,
    };
    match answered {
        Ok(true) | Err(ClientError::Remote(_)) => {
            Err(CommandFailure::ServiceRunning { command }.into())
        }
        Ok(false) => Ok(()),
        Err(failure) => Err(failure.into()),
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_client::error::ClientError;
    use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
    use sidekicks_platforms::{
        DaemonInstance, StandInAnswer, StandInProgram, write_stand_in_program,
    };

    use super::run_offline_mode;

    // The installer can inspect a reported refusal. An exit without an answer supplies
    // no evidence that the previous state was restored.
    #[tokio::test]
    async fn only_a_reported_offline_refusal_is_the_services_answer() {
        let refusal = serde_json::to_string(&DaemonModeOutcome::<()>::failed(
            "the keychain is locked".to_owned(),
        ))
        .expect("the refusal is written as JSON");
        let folder = tempfile::tempdir().expect("a scratch folder is made");
        let program = write_stand_in_program(
            folder.path(),
            "daemon",
            &StandInProgram {
                answers_by_argument: vec![(
                    "refused".to_owned(),
                    StandInAnswer {
                        standard_output: refusal,
                        exit_code: 1,
                        ..StandInAnswer::default()
                    },
                )],
                otherwise: StandInAnswer {
                    exit_code: 3,
                    ..StandInAnswer::default()
                },
                first_call_wait: None,
            },
        )
        .expect("the stand-in is written");

        let failure =
            run_offline_mode::<()>(&DaemonInstance::Account, &program, vec!["refused".into()])
                .await
                .expect_err("the mode refused");
        assert!(
            matches!(failure.downcast_ref::<ClientError>(), Some(ClientError::Remote(remote))
                if remote.message == "the keychain is locked"),
            "{failure:?}"
        );
        let failure = run_offline_mode::<()>(&DaemonInstance::Account, &program, Vec::new())
            .await
            .expect_err("the mode exited without an answer");
        assert!(
            !failure
                .chain()
                .any(|cause| matches!(cause.downcast_ref(), Some(ClientError::Remote(_)))),
            "{failure:?}"
        );
        assert!(
            failure.to_string().contains("with exit code 3"),
            "{failure}"
        );
    }
}
