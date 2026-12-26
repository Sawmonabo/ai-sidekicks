//! Reconnect to the running service and report each attempt under its own ticket.

use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use sidekicks_std::retry::jitter::draw_jitter_sample;

use super::{Parked, RunnerInput, ServiceRunner};
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::socket_link::is_listening;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::reconnect::reconnect_wait;
use crate::service::supervisor::start::lasting_launch::connect;
use crate::service::supervisor::start::{CodexServiceProcess, read_service_version};
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::trust::{TerminalVerification, verify_retained_terminal};
use crate::transport::socket::CodexDial;

impl ServiceRunner {
    /// Retries once after backoff, reporting the attempt under its own ticket.
    pub(super) fn dial(&mut self, service: &Arc<CodexService>, dial: u64, attempt: u32) {
        self.track(dial);
        service.routed_dial.store(dial, Ordering::Release);
        let listener = self.process.as_ref().map(CodexServiceProcess::listener);
        let dialing = Arc::clone(service);
        let cancel = self.pending.child_token();
        tokio::spawn(async move {
            let reconnect = async {
                tokio::time::sleep(reconnect_wait(attempt, draw_jitter_sample())).await;
                let target = match listener {
                    Some(Some(listener)) => CodexDial::Rejoin(listener),
                    None if dialing.kind() == CodexServiceKind::Joined
                        && matches!(dialing.home().kind, CodexHomeKind::PersonalFolder) =>
                    {
                        CodexDial::Personal
                    }
                    Some(None) | None => return failed_dial(dial, true),
                };
                // The home's link may no longer name the running process's socket.
                let socket = dialing
                    .physical_socket()
                    .unwrap_or_else(|| dialing.socket_path().to_owned());
                let connected = async {
                    let (connection, reply) =
                        connect(&dialing, &socket, dial, target, None, &cancel).await?;
                    let terminal = if dialing.kind() == CodexServiceKind::Terminal {
                        // A responsive process can refuse the hook read. It is not silent.
                        dialing.send(SupervisorEvent::Answered { dial });
                        if dialing.is_retiring_terminal() {
                            TerminalVerification::default()
                        } else {
                            verify_retained_terminal(&dialing, &connection).await?
                        }
                    } else {
                        TerminalVerification::default()
                    };
                    Ok::<_, crate::session::errors::CodexError>((connection, reply, terminal))
                };
                let timeout = dialing.dependencies.startup_timeout;
                match tokio::time::timeout(timeout, connected).await {
                    Err(error) => {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a Codex service did not finish reconnecting in time"
                        );
                        failed_dial(dial, true)
                    }
                    Ok(Ok((connection, reply, terminal))) => {
                        let version = dialing.version_reading().and_then(|original| {
                            read_service_version(&reply, &original.resolved_executable_path)
                                .inspect_err(|error| report_version_unread(error))
                                .ok()
                        });
                        RunnerInput {
                            event: SupervisorEvent::Reconnected {
                                dial,
                                at: Instant::now(),
                            },
                            parked: Some((
                                dial,
                                Parked::Dialed {
                                    connection,
                                    version,
                                    terminal,
                                },
                            )),
                            exit: None,
                            vacancy: None,
                            deadline: None,
                            expected_launch: None,
                            stop_receipt: None,
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            attempt,
                            "a Codex service redial failed"
                        );
                        // A socket whose state cannot be read is redialed, never started over.
                        let inspect = async {
                            if let Some(guest) = &dialing.dependencies.guest {
                                sidekicks_provider::wsl::inspect_socket(
                                    &dialing.dependencies.spawner,
                                    guest,
                                    &socket,
                                    None,
                                )
                                .await
                                .map(|(listening, _)| listening)
                            } else {
                                is_listening(&socket).await
                            }
                        };
                        let listening = tokio::time::timeout(timeout, inspect)
                            .await
                            .map_err(io::Error::from)
                            .and_then(|result| result);
                        let is_listening = listening.unwrap_or_else(|error| {
                            tracing::warn!(
                                error = &error as &(dyn std::error::Error + 'static),
                                "whether the Codex service's socket listens could not be read"
                            );
                            true
                        });
                        failed_dial(dial, is_listening)
                    }
                }
            };
            // Dropping the attempt releases an unadopted connection before settling
            // its ticket. Even a canceled attempt must report back to a waiting stop.
            let input = tokio::select! {
                biased;
                () = cancel.cancelled() => failed_dial(dial, true),
                input = reconnect => input,
            };
            dialing.send_input(input);
        });
    }
}

fn failed_dial(dial: u64, is_listening: bool) -> RunnerInput {
    RunnerInput::event(SupervisorEvent::ReconnectFailed {
        dial,
        is_listening,
        is_unwaited_process_gone: false,
    })
}

fn report_version_unread(error: &(dyn std::error::Error + 'static)) {
    tracing::warn!(
        error,
        "the version of a redialed Codex service could not be read"
    );
}
