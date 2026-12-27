use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::FutureExt as _;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::json;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingSwitchAccountState, AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason,
    AgentBindingSwitchTarget, mint_switch_id,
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
use sidekicks_provider::driver::session_control::{DriverHandoverBriefResult, HandoverSummaryKind};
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
use crate::hand_over::brief::tests::store_repository;
use crate::orchestration::provider_switch::tests::{Fixture, MODEL, newer_switch, pending_ids};

// The agent's model, listing only the `low` effort.
fn low_effort_catalog() -> Vec<ProviderModel> {
    vec![ProviderModel {
        id: test_token(MODEL),
        name: test_token(MODEL),
        capabilities: Vec::new(),
        effort_levels_incomplete: false,
        effort_toggle: None,
        effort_levels: Some(vec![test_token("low")]),
        output_speed_levels: None,
        unlisted_output_speed: None,
        review_on_selection: None,
        yolo_note: None,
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
        .settle(fixture.agent_id, switch_id.clone(), None)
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
        .settle(fixture.agent_id, switch_id, None)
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
        let repository = make_test_repository(&fixture.switches.git, folder.path(), "app").await;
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
        json!({ "outputSpeed": "standard" })
    } else {
        json!({ "providerName":second_provider(), "modelId":"model-b", "largerWindow":null })
    };
    let (switch_id, _) = pending_ids(
        fixture
            .accept(choice.clone())
            .await
            .expect("the switch is accepted"),
    );
    let switch = || {
        fixture
            .switches
            .settle(fixture.agent_id, switch_id.clone(), None)
    };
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
    assert_eq!(
        speed.as_deref(),
        (action == Move::Speed).then_some("standard")
    );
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
