//! A switch rechecks its target under the agent's lock. An in-place change commits immediately.
//! A move with history waits for its first turn to carry the hand-over brief.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentBindingSwitchAccountState,
    AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason, AgentBindingSwitchTarget,
    AgentProviderBindingChangeFailedPayload, AgentProviderBindingChangedPayload, InPlaceContinuity,
    SwitchId,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_provider::driver::binding_switch::{check_binding_switch, moved_options};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::ProviderAxis;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::runtime_binding::store::write_output_speed;
use sidekicks_queue::agent_switch::RunTarget;
use sidekicks_session::agents::projection::{AgentRow, StoredPendingSwitch, clear_pending_switch};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::carry::PendingHandOver;
use super::{ProviderSwitchError, ProviderSwitches};
use crate::orchestration::binding_switch::account_state_of;

// Where the compare-and-set on the switch id sits in a settlement's write.
const SWITCH_STANDS_INDEX: usize = 0;

/// What settling a pending switch came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SwitchSettlement {
    /// The switch left the agent's row before it settled, replaced or canceled; nothing was
    /// written and no terminal event records it.
    Abandoned,
    /// A move awaits its brief's first delivery on the target conversation.
    Brief(Box<PendingHandOver>),
    /// A terminal event with the exact account accepted by a successful move.
    Settled {
        /// What the caller sees.
        disposition: Box<AgentBindingSwitchDisposition>,
        /// The destination for a run that still needs to open.
        target: Option<Box<RunTarget>>,
    },
}

impl ProviderSwitches {
    /// Checks the pending switch, returning a brief only when the destination needs history.
    /// Storage failures leave the pending record intact.
    pub(crate) async fn settle(
        &self,
        agent_id: AgentId,
        switch_id: SwitchId,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let _hold = self.locks.acquire(agent_id).await;
        let row = self.read_row(agent_id).await?;
        let Some(pending) = row
            .pending_switch
            .clone()
            .filter(|pending| pending.switch.switch_id == switch_id)
        else {
            return Ok(SwitchSettlement::Abandoned);
        };
        let target = &pending.switch.pending_axes;
        let checked = match check_binding_switch(
            &self.providers,
            agent_id,
            row.session_id,
            &row.binding,
            target,
        )
        .await
        {
            Ok(checked) => checked,
            Err(error) => {
                let Some((reason, account_state)) = failure_of(&error, target) else {
                    return Err(error.into());
                };
                return self
                    .settle_failed(&row, &pending, reason, account_state)
                    .await;
            }
        };
        let to = target_binding(&row.binding, target, checked.effort);
        let (leg, landed_provider_account_id) = match self.landing(&row, &to).await {
            Ok(landing) => landing,
            Err(ProviderSwitchError::Driver(error)) => {
                return self
                    .settle_failed(
                        &row,
                        &pending,
                        AgentBindingSwitchFailureReason::AccountUnavailable,
                        Some(account_state_of(&error)),
                    )
                    .await;
            }
            Err(error) => return Err(error),
        };
        let changes_provider = row.binding.provider_name != to.provider_name;
        if changes_provider
            && let Some(previous) = read_agent_leg(
                &self.pool,
                &*self.read_damaged_from_sequence,
                row.session_id,
                agent_id,
                row.binding.provider_name.clone(),
            )
            .await?
        {
            let window = to
                .larger_window
                .or(checked.context_window)
                .map_or(0, SafeInt::get);
            let target = RunTarget {
                is_fresh: false,
                lead: SessionLead {
                    agent_id,
                    binding: to,
                },
                account: landed_provider_account_id,
            };
            return self
                .prepare_hand_over(row, pending, previous, target, window)
                .await;
        }
        let speed_patch = target
            .output_speed
            .as_ref()
            .zip(leg.as_ref().filter(|_| !changes_provider))
            .map(|(output_speed, leg)| write_output_speed(&leg.id, output_speed));
        let changed =
            SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
                switch_id: switch_id.clone(),
                source: AgentBindingChangeSource::Selection,
                declared_losses: Vec::new(),
                continuity: AgentBindingContinuity::InPlace,
                session_id: row.session_id,
                agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                to: to.clone(),
                landed_provider_account_id: landed_provider_account_id.clone(),
                previous_landed_provider_account_id: None,
                hand_over_brief_bytes: None,
            });
        if !self
            .commit_settlement(row.session_id, agent_id, &switch_id, &changed, speed_patch)
            .await?
        {
            return Ok(SwitchSettlement::Abandoned);
        }
        Ok(SwitchSettlement::Settled {
            target: Some(Box::new(RunTarget {
                is_fresh: false,
                lead: SessionLead {
                    agent_id,
                    binding: to,
                },
                account: landed_provider_account_id,
            })),
            disposition: Box::new(AgentBindingSwitchDisposition::Applied {
                switch_id,
                continuity: InPlaceContinuity::Value,
                declared_losses: BoundedVec::new(Vec::new()).expect("no loss is an empty list"),
            }),
        })
    }

    /// Chooses the destination's own leg before its pin or current account. Only a missing
    /// current account is a driver refusal here.
    pub(super) async fn landing(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
    ) -> Result<(Option<RuntimeBinding>, ProviderAccountId), ProviderSwitchError> {
        let leg = read_agent_leg(
            &self.pool,
            &*self.read_damaged_from_sequence,
            row.session_id,
            row.agent_id,
            to.provider_name.clone(),
        )
        .await?;
        let account = match (&leg, &to.provider_account_id) {
            (Some(leg), _) => leg.spawn_config.provider_account_id.clone(),
            (None, Some(pinned)) => pinned.clone(),
            (None, None) => self
                .account_reader
                .current_account(to.provider_name.clone())
                .await
                .map_err(ProviderSwitchError::AccountRead)?
                .into_required()?,
        };
        Ok((leg, account))
    }

    /// Fails `pending`, the switch `row`'s agent has pending, for `reason`, with `account_state`
    /// exactly on `accountUnavailable`: `agent.providerBinding.changeFailed` keeps the binding and
    /// clears the switch; `Abandoned`, with nothing written, once the switch has left the row. It
    /// takes no lock of its own, since the compare-and-set is what keeps a newer switch.
    pub(crate) async fn settle_failed(
        &self,
        row: &AgentRow,
        pending: &StoredPendingSwitch,
        reason: AgentBindingSwitchFailureReason,
        account_state: Option<AgentBindingSwitchAccountState>,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let switch_id = pending.switch.switch_id.clone();
        let failed = SessionEvent::AgentProviderBindingChangeFailed(
            AgentProviderBindingChangeFailedPayload {
                switch_id: switch_id.clone(),
                reason,
                account_state,
                session_id: row.session_id,
                agent_id: row.agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                attempted: pending.switch.pending_axes.clone(),
            },
        );
        if !self
            .commit_settlement(row.session_id, row.agent_id, &switch_id, &failed, None)
            .await?
        {
            return Ok(SwitchSettlement::Abandoned);
        }
        Ok(SwitchSettlement::Settled {
            target: None,
            disposition: Box::new(AgentBindingSwitchDisposition::Failed {
                switch_id,
                reason,
                account_state,
            }),
        })
    }

    // Appends `event` with, in its write, the compare-and-set that clears `switch_id` from
    // `agent_id`'s row, then `patch`, and keeps a committed move of the lead as the last pick;
    // answers false, with nothing written, when the switch has left the row.
    pub(super) async fn commit_settlement(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        switch_id: &SwitchId,
        event: &SessionEvent,
        patch: impl IntoIterator<Item = WriteStatement>,
    ) -> Result<bool, ProviderSwitchError> {
        let mut transactional_prelude = vec![clear_pending_switch(&agent_id, switch_id)];
        transactional_prelude.extend(patch);
        let appended = self
            .appender
            .append(
                SessionEventDraft::of_session(session_id, event)?,
                SessionEventLinkage {
                    transactional_prelude,
                    ..SessionEventLinkage::default()
                },
            )
            .await;
        match appended {
            Ok(_receipt) => {
                self.keep_lead_move_as_last_pick(event).await;
                Ok(true)
            }
            Err(error) if error.refused_statement_index() == Some(SWITCH_STANDS_INDEX) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

// A pin and provider-specific settings belong only to the driver that declared them.
fn target_binding(
    binding: &AgentProviderBinding,
    target: &AgentBindingSwitchTarget,
    effort: Option<ProviderToken>,
) -> AgentProviderBinding {
    let provider_name = target
        .provider_name
        .as_ref()
        .unwrap_or(&binding.provider_name);
    let retained = (*provider_name == binding.provider_name).then_some(binding);
    let options = retained.and_then(|current| current.options.as_ref());
    AgentProviderBinding {
        provider_name: provider_name.clone(),
        model_id: target
            .model_id
            .clone()
            .unwrap_or_else(|| binding.model_id.clone()),
        provider_account_id: target
            .provider_account_id
            .clone()
            .or_else(|| retained.and_then(|current| current.provider_account_id.clone())),
        effort,
        output_speed: target
            .output_speed
            .clone()
            .or_else(|| retained.and_then(|current| current.output_speed.clone())),
        options: match &target.options {
            Some(moved) => moved_options(options, moved),
            None => options.cloned(),
        },
        larger_window: target
            .larger_window
            .unwrap_or_else(|| retained.and_then(|current| current.larger_window)),
    }
}

// Why a re-check's refusal of `target` fails the switch, with the account's state exactly on an
// account failure; `None` for a driver error that refuses nothing of the target, which surfaces.
fn failure_of(
    error: &DriverError,
    target: &AgentBindingSwitchTarget,
) -> Option<(
    AgentBindingSwitchFailureReason,
    Option<AgentBindingSwitchAccountState>,
)> {
    match error {
        DriverError::ProviderAxisInvalid(invalid) => {
            let reason = match invalid.axis {
                ProviderAxis::ProviderName => AgentBindingSwitchFailureReason::ProviderUnavailable,
                ProviderAxis::ModelId | ProviderAxis::LargerWindow => {
                    AgentBindingSwitchFailureReason::ModelUnavailable
                }
                ProviderAxis::OutputSpeed => {
                    AgentBindingSwitchFailureReason::OutputSpeedUnavailable
                }
                ProviderAxis::Options => AgentBindingSwitchFailureReason::TargetUnstartable,
            };
            Some((reason, None))
        }
        // The check's one capability refusal is the speed's, asked only for a target naming one.
        DriverError::Refused(refusal)
            if refusal.code == RefusalCode::ProviderCapabilityUnsupported
                && target.output_speed.is_some() =>
        {
            Some((
                AgentBindingSwitchFailureReason::OutputSpeedUnavailable,
                None,
            ))
        }
        DriverError::Refused(refusal) if refusal.code.as_str().starts_with("provider.account.") => {
            Some((
                AgentBindingSwitchFailureReason::AccountUnavailable,
                Some(account_state_of(error)),
            ))
        }
        DriverError::Refused(_)
        | DriverError::Unanswered(_)
        | DriverError::SteerTurnEnded(_)
        | DriverError::RunRefused(_)
        | DriverError::CapabilityProbe(_)
        | DriverError::ExecutableUnresolvable(_)
        | DriverError::ModelCatalogUnreadable(_)
        | DriverError::RuleNotKept(_)
        | DriverError::SkillNotListed(_)
        | DriverError::NoPersonServerEntry(_)
        | DriverError::SignInFailed(_)
        | DriverError::SessionTurnInFlight { .. }
        | DriverError::Internal(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::hand_over::brief::tests::store_repository;
    use futures::FutureExt as _;
    use rstest::rstest;
    use rusqlite::Connection;
    use serde_json::json;
    use sidekicks_contracts::agent::provider_binding::{
        AgentBindingSwitchAccountState, AgentBindingSwitchDisposition,
        AgentBindingSwitchFailureReason, AgentBindingSwitchTarget, mint_switch_id,
    };
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::transcript::content::TranscriptBodyReadResponse;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_ipc::domain_error::DomainError;
    use sidekicks_provider::driver::capabilities::{
        DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
    };
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::registry::test_token;
    use sidekicks_provider::driver::session_control::{
        DriverHandoverBriefResult, HandoverSummaryKind,
    };
    use sidekicks_provider::driver::test_registry::{
        first_provider, new_run_id, registry_of_first_providers, second_provider,
    };
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
    use sidekicks_queue::agent_switch::{AgentSwitchBoundary as _, RunTarget};
    use sidekicks_session::agents::projection::test_fixture::run_statements;
    use sidekicks_session::agents::projection::write_pending_switch;
    use sidekicks_session::run::agent::SessionLead;
    use sidekicks_session::service::SessionService;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_workspace::git::process::test_repository::make_test_repository;

    use super::{SwitchSettlement, failure_of};
    use crate::orchestration::provider_switch::tests::{Fixture, MODEL, newer_switch, pending_ids};

    // The agent's model, listing only the `low` effort.
    fn low_effort_catalog() -> Vec<ProviderModel> {
        vec![ProviderModel {
            id: test_token(MODEL),
            name: test_token(MODEL),
            capabilities: Vec::new(),
            effort_levels_incomplete: false,
            effort_levels: Some(vec![test_token("low")]),
            output_speed_levels: None,
            fast: false,
            larger_window: false,
            is_default: false,
            context_window: None,
        }]
    }

    // The types of the events `session_id`'s log holds, in order.
    fn logged_types(connection: &Connection, session_id: SessionId) -> Vec<String> {
        connection
            .prepare("SELECT type FROM session_events WHERE session_id = ?1 ORDER BY sequence")
            .expect("the test's read prepares")
            .query_map([session_id.text().as_str()], |row| row.get(0))
            .expect("the log reads")
            .collect::<Result<_, _>>()
            .expect("each type reads")
    }

    // What a settlement in the case table comes to.
    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Applied,
        Failed,
        Abandoned,
    }

    // A provider's effort list cannot block a switch, but a missing larger window can.
    #[rstest]
    #[case::applies(false, low_effort_catalog(), Outcome::Applied, &["agent.providerBinding.changed"])]
    #[case::replaced_before_the_call(true, Vec::new(), Outcome::Abandoned, &[])]
    #[case::refused_by_the_re_check(
        false,
        low_effort_catalog(),
        Outcome::Failed,
        &["agent.providerBinding.changeFailed"]
    )]
    #[tokio::test]
    async fn a_pending_switch_settles_once_as_its_re_check_and_its_row_allow(
        #[case] is_replaced: bool,
        #[case] re_check_catalog: Vec<ProviderModel>,
        #[case] outcome: Outcome,
        #[case] logged: &[&str],
    ) {
        let reads = Arc::new(AtomicUsize::new(0));
        let fixture = Fixture::with_driver(|_| {
            let reads = Arc::clone(&reads);
            let mut driver = MockProviderDriver::new();
            driver.expect_list_models().returning(move |_| {
                // The model is unlisted at acceptance. The recheck may list just its base row.
                let rows = if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    Vec::new()
                } else {
                    re_check_catalog.clone()
                };
                async move { Ok(rows) }.boxed()
            });
            driver
        })
        .await;
        let (switch_id, _) = pending_ids(
            fixture
                .accept(json!({
                    "modelId": MODEL,
                    "largerWindow": matches!(outcome, Outcome::Failed).then_some(1_000_000),
                    "effort": "high"
                }))
                .await
                .expect("the switch is accepted"),
        );
        let newer = mint_switch_id();
        if is_replaced {
            run_statements(
                &fixture.database.reader(),
                &[write_pending_switch(
                    &fixture.agent_id,
                    &newer_switch(&newer),
                )],
            );
        }

        let settled = fixture
            .switches
            .settle(fixture.agent_id, switch_id.clone())
            .await
            .expect("the settlement answers");

        assert_eq!(
            logged_types(&fixture.database.reader(), fixture.session_id),
            logged
                .iter()
                .map(|logged| (*logged).to_owned())
                .collect::<Vec<_>>()
        );
        let row = fixture.row();
        let (expected, effort) = match outcome {
            Outcome::Applied => (
                AgentBindingSwitchDisposition::Applied {
                    switch_id,
                    continuity: super::InPlaceContinuity::Value,
                    declared_losses: super::BoundedVec::new(Vec::new()).expect("an empty list"),
                },
                Some(test_token("high")),
            ),
            Outcome::Failed => (
                AgentBindingSwitchDisposition::Failed {
                    switch_id,
                    reason: AgentBindingSwitchFailureReason::ModelUnavailable,
                    account_state: None,
                },
                None,
            ),
            Outcome::Abandoned => {
                assert_eq!(settled, SwitchSettlement::Abandoned);
                assert_eq!(fixture.pending_id(), Some(newer));
                return;
            }
        };
        let SwitchSettlement::Settled { disposition, .. } = settled else {
            panic!("the switch must settle");
        };
        assert_eq!(*disposition, expected);
        assert_eq!(row.binding.effort, effort);
        assert_eq!(row.pending_switch, None);
    }

    // A switch replaced after the settlement read the row, while its re-check reads the catalog,
    // is abandoned by the compare-and-set in the terminal event's own write: nothing is appended
    // and the newer switch stands. Killed by the id compared only before the append.
    #[tokio::test]
    async fn a_switch_replaced_during_its_re_check_appends_nothing() {
        let reads = Arc::new(AtomicUsize::new(0));
        let newer = mint_switch_id();
        let fixture = Fixture::with_driver(|seeded| {
            let reads = Arc::clone(&reads);
            let newer = newer.clone();
            let mut driver = MockProviderDriver::new();
            driver.expect_list_models().returning(move |_| {
                if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                    run_statements(
                        &Connection::open(&seeded.path).expect("the test opens the database"),
                        &[write_pending_switch(
                            &seeded.agent_id,
                            &newer_switch(&newer),
                        )],
                    );
                }
                async { Ok(Vec::new()) }.boxed()
            });
            driver
        })
        .await;
        let (switch_id, _) = pending_ids(
            fixture
                .accept(json!({ "modelId": "model-b", "largerWindow": null, "effort": "high" }))
                .await
                .expect("the switch is accepted"),
        );

        let settled = fixture
            .switches
            .settle(fixture.agent_id, switch_id)
            .await
            .expect("the settlement answers");

        assert_eq!(settled, SwitchSettlement::Abandoned);
        assert_eq!(fixture.pending_id(), Some(newer));
        assert_eq!(fixture.row().binding.effort, None);
        assert_eq!(
            logged_types(&fixture.database.reader(), fixture.session_id),
            Vec::<String>::new()
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Move {
        Speed,
        FirstOpening,
        ExportFailed,
        SendFailed,
        Delivered,
    }

    // A speed changes the existing leg. A hand-over changes the binding only on delivery,
    // leaving the old conversation available for a switch back.
    #[rstest]
    #[case::speed(Move::Speed)]
    #[case::first_opening(Move::FirstOpening)]
    #[case::export_failed(Move::ExportFailed)]
    #[case::send_failed(Move::SendFailed)]
    #[case::delivered(Move::Delivered)]
    #[tokio::test]
    async fn a_switch_applies_on_its_own_leg_or_after_the_first_delivery(#[case] action: Move) {
        let fixture = Fixture::with_providers(|_| {
            let mut driver = MockProviderDriver::new();
            driver
                .expect_list_models()
                .returning(|_| async { Ok(Vec::new()) }.boxed());
            driver
                .expect_export_handover_brief()
                .times(match action {
                    Move::Speed | Move::FirstOpening => 0_usize,
                    Move::ExportFailed => 2,
                    Move::SendFailed | Move::Delivered => 1,
                })
                .returning(move |params| {
                    assert_eq!(params.resume.model.as_str(), MODEL);
                    assert_eq!(params.resume.provider_account_id.as_str(), "account-2");
                    async move {
                        if action == Move::ExportFailed {
                            return Err(DriverError::Internal("summary unavailable".into()));
                        }
                        Ok(DriverHandoverBriefResult::summarized(
                            "Preserve the changes.".to_owned(),
                            HandoverSummaryKind::Template,
                        ))
                    }
                    .boxed()
                });
            let mut other = MockProviderDriver::new();
            other
                .expect_list_models()
                .returning(|_| async { Ok(Vec::new()) }.boxed());
            registry_of_first_providers(vec![Arc::new(driver), Arc::new(other)])
        })
        .await;
        fixture
            .switches
            .providers
            .record_capabilities(
                &first_provider(),
                DriverCapabilities {
                    flags: DriverCapabilityFlags::from_fn(|flag| {
                        flag == DriverCapabilityFlag::OutputSpeed
                    }),
                    contract_version: FreeFormText::new("1".to_owned()).expect("a version"),
                },
            )
            .expect("the first provider is registered");
        let folder = tempfile::tempdir().expect("a scratch folder");
        let reader = fixture.database.reader();
        if matches!(action, Move::Delivered | Move::SendFailed) {
            let repository =
                make_test_repository(&fixture.switches.git, folder.path(), "app").await;
            insert_session_row(&reader, fixture.session_id.text().as_str(), None, None);
            store_repository(&reader, fixture.session_id, &repository);
        }
        let run_id = new_run_id();
        let leg_id = if action == Move::FirstOpening {
            None
        } else {
            let id = fixture.bind_run(run_id);
            reader
                .execute(
                    "UPDATE runtime_bindings SET resume_handle = 'conversation-1',
                   spawn_config = json_set(spawn_config, '$.providerAccountId', 'account-2')
                   WHERE id = ?1",
                    [id.as_str()],
                )
                .expect("the old leg has its own account");
            Some(id)
        };
        let choice = if action == Move::Speed {
            json!({ "outputSpeed": "fast" })
        } else {
            json!({ "providerName":second_provider(), "modelId":"model-b", "largerWindow":null })
        };
        let (switch_id, _) = pending_ids(
            fixture
                .accept(choice.clone())
                .await
                .expect("the switch is accepted"),
        );
        let switch = || fixture.switches.settle(fixture.agent_id, switch_id.clone());
        let settled = switch().await.expect("the settlement answers");
        let settled = if matches!(action, Move::Delivered | Move::SendFailed) {
            let SwitchSettlement::Brief(hand_over) = settled else {
                panic!("the move must await its first delivery: {settled:?}");
            };
            assert_eq!(fixture.row().binding.provider_name, first_provider());
            assert_eq!(fixture.pending_id(), Some(switch_id.clone()));
            assert_eq!(hand_over.target.account.as_str(), "account-1");
            assert!(hand_over.brief.text.contains("Preserve the changes."));
            assert_eq!(
                logged_types(&reader, fixture.session_id),
                ["agent.run.queued"]
            );
            let settled = fixture
                .switches
                .finish_hand_over(&hand_over, action == Move::Delivered)
                .await
                .expect("the delivery settles the switch");
            let (id, payload, inline, stored): (String, String, bool, bool) = reader
                .query_row(
                    "SELECT id, payload, content_payload IS NOT NULL,
                            EXISTS (SELECT 1 FROM agent_hand_over_briefs WHERE session_id = ?1)
                       FROM session_events WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
                    [fixture.session_id.text().as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("the switch has a terminal event");
            assert!(!inline && !payload.contains("Preserve the changes."));
            assert_eq!(stored, action == Move::Delivered);
            let sessions = SessionService::new(
                Arc::clone(&fixture.switches.pool),
                Arc::clone(&fixture.switches.read_damaged_from_sequence),
            );
            let body = sessions
                .read_row_body(fixture.session_id, id, 0)
                .await
                .expect("the transcript reads")
                .expect("the switch has a row");
            if action == Move::Delivered {
                let TranscriptBodyReadResponse::Available {
                    body,
                    content_length,
                    next_offset,
                    ..
                } = body
                else {
                    panic!("the delivered brief must open");
                };
                assert_eq!(body.as_str(), hand_over.brief.text);
                assert_eq!(
                    content_length,
                    Some(SafeInt::from_usize(body.as_str().len()))
                );
                assert_eq!(next_offset, None);
            } else {
                assert!(matches!(
                    body,
                    TranscriptBodyReadResponse::Unavailable { .. }
                ));
            }
            settled
        } else {
            settled
        };
        let SwitchSettlement::Settled {
            disposition,
            target,
        } = settled
        else {
            panic!("the move must have settled: {settled:?}");
        };
        if action == Move::FirstOpening {
            let target = target.expect("a first opening has its chosen account");
            assert_eq!(target.account.as_str(), "account-1");
            assert_eq!(target.lead.binding.provider_name, second_provider());
        }
        match action {
            Move::Speed | Move::FirstOpening => {
                assert!(matches!(
                    *disposition,
                    AgentBindingSwitchDisposition::Applied { .. }
                ));
            }
            Move::Delivered => assert!(matches!(
                *disposition, AgentBindingSwitchDisposition::Degraded { ref declared_losses, .. }
                    if declared_losses.len() >= 2
            )),
            Move::SendFailed | Move::ExportFailed => assert!(matches!(
                *disposition,
                AgentBindingSwitchDisposition::Failed {
                    reason: AgentBindingSwitchFailureReason::TargetUnstartable,
                    ..
                }
            )),
        }
        let provider = if matches!(action, Move::Delivered | Move::FirstOpening) {
            second_provider()
        } else {
            first_provider()
        };
        assert_eq!(fixture.row().binding.provider_name, provider);
        assert_eq!(fixture.pending_id(), None);
        assert_eq!(
            switch().await.expect("the switch is gone"),
            SwitchSettlement::Abandoned
        );
        let events = logged_types(&reader, fixture.session_id);
        assert_eq!(events.len(), 1 + usize::from(leg_id.is_some()));
        let Some(leg_id) = leg_id else {
            return;
        };
        let speed: Option<String> = fixture
            .database
            .reader()
            .query_row(
                "SELECT json_extract(spawn_config, '$.outputSpeed') FROM runtime_bindings
                  WHERE id = ?1",
                [leg_id.as_str()],
                |row| row.get(0),
            )
            .expect("the leg reads");
        assert_eq!(speed.as_deref(), (action == Move::Speed).then_some("fast"));
        if action == Move::ExportFailed {
            // A deferred attempt must tell the queue to keep the opening for the person.
            let (retry, _) = pending_ids(fixture.accept(choice).await.expect("a second request"));
            let admitted = RunTarget {
                is_fresh: false,
                lead: SessionLead {
                    agent_id: fixture.agent_id,
                    binding: fixture.row().binding,
                },
                account: test_provider_account_id(),
            };
            let switches = Arc::new(fixture.switches);
            // The queue sees the same refusal whether it settles the move or reads a
            // switch id that already failed while it waited for the interrupt.
            for request in [retry.clone(), retry] {
                let result = Arc::clone(&switches)
                    .settle_before_run(fixture.agent_id, request, admitted.clone())
                    .await;
                assert!(result.is_err(), "a failed switch must keep the opening");
            }
            let canceled = switches
                .settle_before_run(fixture.agent_id, mint_switch_id(), admitted.clone())
                .await
                .expect("a cancellation uses the current binding despite an earlier failure");
            assert_eq!(canceled.target, admitted);
            assert!(canceled.hand_over.is_none());
            assert_eq!(
                logged_types(&reader, fixture.session_id),
                [
                    "agent.run.queued",
                    "agent.providerBinding.changeFailed",
                    "agent.providerBinding.changeFailed",
                ]
            );
        }
    }

    // A re-check refused for no account registered, or for the account named not found, fails the
    // switch with `notRegistered`. Killed by either code read as undecided.
    #[rstest]
    #[case::no_account_registered(RefusalCode::ProviderAccountNotRegistered)]
    #[case::account_not_found(RefusalCode::ProviderAccountNotFound)]
    fn an_account_refusal_fails_the_switch_as_not_registered(#[case] code: RefusalCode) {
        let refusal = DriverError::from(DomainError::new("the account refused", code));
        let no_move = AgentBindingSwitchTarget {
            provider_name: None,
            model_id: None,
            provider_account_id: None,
            effort: None,
            output_speed: None,
            options: None,
            larger_window: None,
        };

        assert_eq!(
            failure_of(&refusal, &no_move),
            Some((
                AgentBindingSwitchFailureReason::AccountUnavailable,
                Some(AgentBindingSwitchAccountState::NotRegistered)
            ))
        );
    }
}
