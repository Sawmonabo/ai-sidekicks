//! Keep explicit model and effort picks after settlement. A command scoped to this session
//! never changes a saved choice, nor does the effort carried across a model-only move.

use std::error::Error;

use sidekicks_contracts::agent::provider_binding::AgentProviderBindingChangedPayload;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_session::agents::projection::StoredPendingSwitch;
use sidekicks_session::run::agent::{LeadModelOrigin, lead_model_origin};
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};

use super::ProviderSwitches;
use crate::daemon::machine_settings::file::MachineSettingsFileError;

// Why a lead's move could not be kept as the last pick.
#[derive(Debug, thiserror::Error)]
enum LastLeadPickError {
    #[error("no connection could read the session's lead")]
    Read(#[from] DatabaseReadError),
    #[error("the session's lead could not be read")]
    Lead(#[from] rusqlite::Error),
    #[error(transparent)]
    Write(#[from] MachineSettingsFileError),
}

impl ProviderSwitches {
    /// Keeps the binding `event` moved the session's lead to as the machine's last-used pick,
    /// where `event` is a committed `agent.providerBinding.changed` that moved the lead's
    /// provider, model, window or effort. The pick is a remembered preference and the switch has
    /// already settled, so a pick that cannot be kept is logged and the settlement stands.
    pub(super) async fn keep_lead_move_as_last_pick(
        &self,
        event: &SessionEvent,
        selected_model: bool,
        pending: &StoredPendingSwitch,
    ) {
        let SessionEvent::AgentProviderBindingChanged(changed) = event else {
            return;
        };
        if let Err(error) = self
            .write_last_lead_pick(changed, selected_model, pending)
            .await
        {
            tracing::warn!(
                session_id = %changed.session_id,
                error = &error as &(dyn Error + 'static),
                "the lead model a switch moved to could not be kept as the last pick"
            );
        }
    }

    async fn write_last_lead_pick(
        &self,
        changed: &AgentProviderBindingChangedPayload,
        selected_model: bool,
        pending: &StoredPendingSwitch,
    ) -> Result<(), LastLeadPickError> {
        let to = &changed.to;
        if !selected_model && changed.from.effort == to.effort {
            return Ok(());
        }
        let (session_id, agent_id) = (changed.session_id, changed.agent_id);
        let origin = self
            .pool
            .read(ReadLength::Short, move |reader| {
                lead_model_origin(reader, &session_id, &agent_id).map_err(LastLeadPickError::from)
            })
            .await?;
        let Some(origin) = origin else {
            return Ok(());
        };
        let session_only = pending.effort_toggle.is_some();
        let mut pick = LastLeadModel::from(to);
        // For a session-only change, cancel just this draft's unfinished preview.
        // Its first provider answer cannot then save a temporary effort as a preference.
        pick.effort = if session_only {
            None
        } else {
            pending.switch.pending_axes.effort.clone()
        };
        self.settings_file
            .keep_lead_pick(
                session_id,
                pick,
                session_only || origin == LeadModelOrigin::Preview,
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt as _;
    use rstest::rstest;
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sidekicks_contracts::agent::provider_binding::mint_switch_id;
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::machine::settings::LastLeadModel;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_provider::driver::capabilities::{
        DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
    };
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::registry::test_token;
    use sidekicks_provider::driver::test_registry::first_provider;
    use sidekicks_session::agents::projection::test_fixture::{run_statements, write_log_row};
    use sidekicks_session::agents::projection::write_pending_switch;

    use crate::orchestration::provider_switch::apply::SwitchSettlement;
    use crate::orchestration::provider_switch::tests::{Fixture, newer_switch, pending_ids};

    // A settled switch of the lead's model and effort keeps the target's provider, model and
    // effort as the last pick; a speed move alone, a helper's model move and a switch replaced
    // while its re-check reads the catalog keep nothing. Killed by the pick written for a helper,
    // written before the commit, or written for a move of neither model nor effort.
    #[rstest]
    #[case::lead_model_and_effort(
        json!({ "modelId": "model-b", "largerWindow": 870_000, "effort": "high" }),
        true,
        false,
        Some(LastLeadModel {
            provider_name: first_provider(),
            model_id: test_token("model-b"),
            effort: Some(test_token("high")),
            larger_window: Some(SafeInt::new(870_000).expect("the window fits")),
        })
    )]
    #[case::speed_alone(json!({ "outputSpeed": "standard" }), true, false, None)]
    #[case::helper_model(json!({ "modelId": "model-b", "largerWindow": null }), false, false, None)]
    #[case::abandoned(json!({ "modelId": "model-b", "largerWindow": null }), true, true, None)]
    #[tokio::test]
    async fn a_settled_lead_move_keeps_its_pick_and_nothing_else_does(
        #[case] members: Value,
        #[case] is_lead: bool,
        #[case] is_replaced: bool,
        #[case] kept: Option<LastLeadModel>,
    ) {
        let reads = Arc::new(AtomicUsize::new(0));
        let fixture = Fixture::with_driver(|seeded| {
            let reads = Arc::clone(&reads);
            let mut driver = MockProviderDriver::new();
            driver.expect_list_models().returning(move |_| {
                // Another device's switch replaces this one while its re-check reads the catalog.
                if reads.fetch_add(1, Ordering::SeqCst) == 1 && is_replaced {
                    run_statements(
                        &Connection::open(&seeded.path).expect("the test opens the database"),
                        &[write_pending_switch(
                            &seeded.agent_id,
                            &newer_switch(&mint_switch_id()),
                        )],
                    );
                }
                async { Ok(Vec::new()) }.boxed()
            });
            driver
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
        // The log names the lead: the fixture's agent, or another one it serves as a helper of.
        let lead = if is_lead {
            json!(fixture.agent_id)
        } else {
            json!(mint_uuid_v7().to_string())
        };
        write_log_row(
            &fixture.database.reader(),
            fixture.session_id,
            1,
            (
                SessionEventType::SessionCreated,
                &json!({ "mainAgent": { "agentId": lead } }),
            ),
            None,
            "2026-10-28T09:00:00.000Z",
        );
        let (switch_id, _) = pending_ids(
            fixture
                .accept(members)
                .await
                .expect("the switch is accepted"),
        );

        let settled = fixture
            .switches
            .settle(fixture.agent_id, switch_id, None)
            .await
            .expect("the settlement answers");

        assert_eq!(settled == SwitchSettlement::Abandoned, is_replaced);
        let reading = fixture
            .switches
            .settings_file
            .read()
            .await
            .expect("the settings file reads");
        assert_eq!(reading.settings.last_lead_model, kept);
    }
}
