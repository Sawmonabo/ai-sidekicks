//! A deferred choice still belongs to the queue. Immediate choices must settle even if no
//! further run arrives.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::SwitchId;
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_session::agents::projection::read_pending_switches;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{ProviderSwitchError, ProviderSwitches};

impl ProviderSwitches {
    async fn pending_interrupts(&self) -> Result<Vec<(AgentId, SwitchId)>, ProviderSwitchError> {
        self.pool
            .read(ReadLength::Short, |connection| {
                Ok(read_pending_switches(connection)?
                    .into_iter()
                    .filter_map(|row| {
                        let pending = row.pending_switch?;
                        pending
                            .switch
                            .interrupt_requested
                            .then_some((row.agent_id, pending.switch.switch_id))
                    })
                    .collect())
            })
            .await
    }

    /// Finishes immediate switches before queued runs return. A failed read or settlement is
    /// reported without keeping other agents from starting.
    pub(crate) async fn rearm(
        &self,
        interventions: &InterventionService,
        queue: &Arc<QueueAdmission>,
    ) {
        let Ok(pending) = self.pending_interrupts().await.inspect_err(|error| {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "pending switches could not be read at startup"
            );
        }) else {
            return;
        };
        for (agent_id, switch_id) in pending {
            let _hold = self.interrupts.acquire(agent_id).await;
            let result = match self.switch_now(agent_id, &switch_id, interventions).await {
                Ok(result) => self.deliver_now(result, queue).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(
                    agent_id = agent_id.text().as_str(),
                    error = &error as &(dyn Error + 'static),
                    "the pending switch could not be settled at startup"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::orchestration::provider_switch::apply::SwitchSettlement;
    use crate::orchestration::provider_switch::tests::{Fixture, MODEL, pending_ids};
    use futures::FutureExt as _;
    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::agent::provider_binding::{
        AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason,
    };
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::error_causes::unanswered;
    use sidekicks_provider::driver::run_control::{
        ApplyInterventionResponse, InterventionResultStatus,
    };
    use sidekicks_provider::driver::test_registry::new_run_id;
    use sidekicks_session::agents::projection::{InterruptDispatch, write_pending_switch};
    use sidekicks_session::run::engine::test_fixture::insert_run;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Stop {
        Deferred,
        NoTurn,
        Requested,
        AlreadyInterrupted,
        StillRunning,
        Unanswered,
        Refused,
    }

    #[rstest]
    #[case::deferred(Stop::Deferred)]
    #[case::no_turn(Stop::NoTurn)]
    #[case::requested(Stop::Requested)]
    #[case::already_interrupted(Stop::AlreadyInterrupted)]
    #[case::still_running(Stop::StillRunning)]
    #[case::unanswered(Stop::Unanswered)]
    #[case::refused(Stop::Refused)]
    #[tokio::test]
    async fn a_restart_finishes_only_immediate_switches_without_repeating_an_interrupt(
        #[case] stop: Stop,
    ) {
        let fixture = Fixture::with_driver(move |_| {
            let mut driver = MockProviderDriver::new();
            driver
                .expect_list_models()
                .returning(|_| async { Ok(Vec::new()) }.boxed());
            driver
                .expect_apply_intervention()
                .times(usize::from(matches!(
                    stop,
                    Stop::Requested | Stop::Unanswered | Stop::Refused
                )))
                .returning(move |_| {
                    async move {
                        match stop {
                            Stop::Unanswered => Err(unanswered()),
                            Stop::Refused => Err(DriverError::Internal("interrupt refused".into())),
                            Stop::Deferred
                            | Stop::NoTurn
                            | Stop::Requested
                            | Stop::AlreadyInterrupted
                            | Stop::StillRunning => Ok(ApplyInterventionResponse {
                                status: InterventionResultStatus::Applied,
                                fallback_action: None,
                                canceled: Vec::new(),
                            }),
                        }
                    }
                    .boxed()
                });
            driver
        })
        .await;
        let switches = &fixture.switches;
        let reader = fixture.database.reader();
        let (earlier, _) = pending_ids(
            fixture
                .accept(json!({
                    "modelId":"model-c", "largerWindow":null
                }))
                .await
                .expect("a first pick"),
        );
        let (switch_id, replaced) = pending_ids(
            fixture
                .accept(json!({
                    "modelId":"model-b", "largerWindow": null,
                    "interruptAndSwitch": stop != Stop::Deferred
                }))
                .await
                .expect("a new pick"),
        );
        assert_eq!(replaced, Some(earlier));
        if stop != Stop::NoTurn {
            let run_id = new_run_id();
            let state = if stop == Stop::AlreadyInterrupted {
                "interrupted"
            } else {
                "running"
            };
            insert_run(&fixture.database, fixture.session_id, run_id, state);
            fixture.bind_run(run_id);
        }
        if matches!(stop, Stop::AlreadyInterrupted | Stop::StillRunning) {
            let mut pending = fixture.row().pending_switch.expect("the stored request");
            pending.interrupt_dispatch = Some(InterruptDispatch::Dispatched);
            switches
                .writer
                .write(vec![write_pending_switch(&fixture.agent_id, &pending)])
                .await
                .expect("the daemon stopped after dispatch");
        }
        let pending = switches.pending_interrupts().await.expect("startup scan");
        if stop == Stop::Deferred {
            assert_eq!(pending, []);
            assert_eq!(fixture.pending_id(), Some(switch_id));
            assert_eq!(
                reader
                    .query_row("SELECT COUNT(*) FROM session_events", [], |row| row
                        .get::<_, i64>(0))
                    .expect("event count"),
                1
            );
            return;
        }
        assert_eq!(pending, [(fixture.agent_id, switch_id.clone())]);

        // Observe the durable dispatch even though settlement clears the pending record.
        reader
            .execute_batch(
                "
            CREATE TABLE dispatches (switch_id TEXT);
            CREATE TRIGGER record_dispatch AFTER UPDATE OF pending_switch ON agents
            WHEN json_extract(NEW.pending_switch, '$.interruptDispatch') = 'dispatched'
            BEGIN
              INSERT INTO dispatches VALUES (json_extract(NEW.pending_switch, '$.switchId'));
            END;
        ",
            )
            .expect("record each durable dispatch");
        let interventions = fixture.interventions();
        let settled = switches
            .switch_now(fixture.agent_id, &switch_id, &interventions)
            .await
            .expect("the switch settles");
        let SwitchSettlement::Settled { disposition, .. } = settled else {
            panic!("an immediate pick cannot keep waiting");
        };
        let dispatched: i64 = reader
            .query_row(
                "SELECT COUNT(*) FROM dispatches WHERE switch_id = ?1",
                [switch_id.as_str()],
                |row| row.get(0),
            )
            .expect("the dispatch count");
        assert_eq!(
            dispatched,
            i64::from(matches!(stop, Stop::Requested | Stop::Unanswered))
        );
        let events: Vec<String> = reader
            .prepare(
                "SELECT payload FROM session_events WHERE type IN
             ('agent.providerBinding.changed', 'agent.providerBinding.changeFailed')",
            )
            .expect("the terminal events")
            .query_map([], |row| row.get(0))
            .expect("the log reads")
            .collect::<Result<_, _>>()
            .expect("event payloads");
        assert_eq!(events.len(), 1);
        let payload: Value = serde_json::from_str(&events[0]).expect("a terminal payload");
        assert_eq!(payload["actor"], "device-1");
        assert_eq!(payload["switchId"], json!(switch_id));
        assert_eq!(switches.pending_interrupts().await.expect("next start"), []);
        let row = fixture.row();
        assert_eq!(row.pending_switch, None);
        match stop {
            Stop::StillRunning | Stop::Refused | Stop::Unanswered => {
                assert_eq!(row.binding.model_id.as_str(), MODEL);
                assert_eq!(payload["reason"], "interruptRefused");
                assert!(matches!(
                    *disposition,
                    AgentBindingSwitchDisposition::Failed {
                        reason: AgentBindingSwitchFailureReason::InterruptRefused,
                        ..
                    }
                ));
            }
            Stop::Requested | Stop::AlreadyInterrupted | Stop::NoTurn => {
                assert_eq!(row.binding.model_id.as_str(), "model-b");
                assert_eq!(payload["to"]["modelId"], "model-b");
                assert!(matches!(
                    *disposition,
                    AgentBindingSwitchDisposition::Applied { .. }
                ));
            }
            Stop::Deferred => unreachable!("deferred picks wait for the run"),
        }
    }
}
