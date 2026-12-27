//! The boundary, effort and context window of a binding switch. The provider decides an explicit
//! effort. On a model-only move its catalog guides whether a previous level carries over.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{
    AUTO_EFFORT, AgentProviderBinding, ProviderToken,
};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingSwitchBoundary, AgentBindingSwitchTarget, EffortToggleSelection,
};
use sidekicks_contracts::provider::declaration::{ProviderOptionSetting, ProviderOptionSettings};
use sidekicks_contracts::provider::driver::capabilities::find_provider_model_row;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::driver::capabilities::DriverCapabilityFlag;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::{LeadBindingCheckParams, ListModelsParams};
use crate::driver::error_causes::ProviderAxisInvalid;
use crate::driver::registry::ProviderRegistry;
use crate::driver::session_control::check_effort_toggle;

/// The target facts resolved together from a switch and its provider's catalog.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckedBindingSwitch {
    /// The earliest boundary where every requested change can be made.
    pub applies_at: AgentBindingSwitchBoundary,
    /// The effort the switch commits, including the choice carried on a model move.
    pub effort: Option<ProviderToken>,
    /// The target model's window in tokens when the catalog reports it.
    pub context_window: Option<SafeInt<1>>,
    /// The warning to publish if the model's default actually enables automatic review.
    pub review_on_selection: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// Checks the target provider, options, speed and window before a switch is accepted or applied.
/// A move to another provider keeping the current model requires that provider to list it.
pub async fn check_binding_switch(
    providers: &ProviderRegistry,
    agent_id: AgentId,
    catalog: ListModelsParams,
    current: &AgentProviderBinding,
    target: &AgentBindingSwitchTarget,
    toggle: Option<&EffortToggleSelection>,
) -> Result<CheckedBindingSwitch, DriverError> {
    let provider = target
        .provider_name
        .as_ref()
        .unwrap_or(&current.provider_name);
    let is_provider_moved = target
        .provider_name
        .as_ref()
        .is_some_and(|named| *named != current.provider_name);
    // The registry's one refusal is a provider no driver answers.
    let Ok(driver) = providers.lookup(provider) else {
        return Err(ProviderAxisInvalid::provider_not_registered(agent_id, provider).into());
    };
    let descriptor = providers.descriptor(provider)?;
    if target.output_speed.is_some() {
        providers.check_capability(provider, DriverCapabilityFlag::OutputSpeed)?;
    }
    let model_id = target.model_id.as_ref().unwrap_or(&current.model_id);
    // The options checked are the ones the switch lands: the target's over the agent's own.
    if let Some(target_options) = &target.options {
        driver.check_lead_binding(LeadBindingCheckParams {
            agent_id,
            options: moved_options(
                if is_provider_moved {
                    None
                } else {
                    current.options.as_ref()
                },
                target_options,
            ),
        })?;
    }
    let mut effort = target.effort.clone().or_else(|| current.effort.clone());
    let mut context_window = None;
    let mut review_on_selection = None;
    let names_catalog_axis = toggle.is_some()
        || target.model_id.is_some()
        || target
            .output_speed
            .as_ref()
            .is_some_and(|speed| speed.as_str() != descriptor.standard_output_speed)
        || target.larger_window.is_some();
    // A provider move that names no model keeps the current one, so the target must list it.
    let keeps_model_across_move = is_provider_moved && target.model_id.is_none();
    if names_catalog_axis || keeps_model_across_move {
        let rows = driver.list_models(catalog).await?;
        // A model the request names can still run unlisted. A new speed needs its own evidence.
        let larger = find_provider_model_row(&rows, model_id.as_str(), true);
        let standard = find_provider_model_row(&rows, model_id.as_str(), false);
        let is_model_listed = standard.is_some() || larger.is_some();
        if keeps_model_across_move {
            ProviderAxisInvalid::check_model_listed(agent_id, model_id.as_str(), is_model_listed)?;
        }
        if let Some(Some(window)) = target.larger_window
            && is_model_listed
        {
            ProviderAxisInvalid::check_larger_window(agent_id, window, larger.is_some())?;
        }
        let is_larger_window = match target.larger_window {
            Some(window) => window.is_some(),
            None => !is_provider_moved && current.larger_window.is_some(),
        };
        if let Some(selection) = toggle {
            check_effort_toggle(
                agent_id,
                selection,
                &rows,
                model_id,
                is_larger_window,
                target.effort.as_ref(),
            )?;
        }
        if let Some(row) = if is_larger_window { larger } else { standard } {
            context_window = row.context_window;
            // A hand-over starts a conversation. Effort commands may name a model
            // and a different picker row can still address the same native model.
            if !is_provider_moved && toggle.is_none() && target.model_id.is_some() {
                let previous = find_provider_model_row(
                    &rows,
                    current.model_id.as_str(),
                    current.larger_window.is_some(),
                );
                if previous.map_or(&current.model_id, |model| model.native_id()) != row.native_id()
                {
                    review_on_selection = row.review_on_selection.clone();
                }
            }
            if target.effort.is_none()
                && !row.effort_levels_incomplete
                && (model_id != &current.model_id || is_provider_moved)
                && let Some(previous) = &current.effort
            {
                effort = match row.effort_levels.as_deref() {
                    None | Some([]) => None,
                    Some(levels) if levels.contains(previous) => effort,
                    Some(_) => Some(ProviderToken::new(AUTO_EFFORT.to_owned()).expect("auto fits")),
                };
            }
        }
        if let Some(speed) = &target.output_speed {
            ProviderAxisInvalid::check_output_speed(
                agent_id,
                speed.as_str(),
                &rows,
                model_id.as_str(),
                is_larger_window,
                descriptor.standard_output_speed,
            )?;
        }
    }
    let boundaries = &descriptor.switch_boundaries;
    let named_boundaries = [
        (target.model_id.is_some(), boundaries.model_id),
        (target.effort.is_some(), boundaries.effort),
        (target.output_speed.is_some(), boundaries.output_speed),
        (target.options.is_some(), boundaries.options),
        (target.larger_window.is_some(), boundaries.larger_window),
    ];
    let is_run_boundary = is_provider_moved
        || named_boundaries.iter().any(|&(is_named, boundary)| {
            is_named && boundary == AgentBindingSwitchBoundary::RunBoundary
        });
    let applies_at = if is_run_boundary {
        AgentBindingSwitchBoundary::RunBoundary
    } else {
        AgentBindingSwitchBoundary::TurnBoundary
    };
    Ok(CheckedBindingSwitch {
        applies_at,
        effort,
        context_window,
        review_on_selection,
    })
}

/// A pin and provider-specific settings belong only to the driver that declared them.
pub fn target_binding(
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

/// The options a switch lands: `current` with each setting of `moved` in place of the one for its
/// option, in order, then each option of `moved` that `current` does not set; `None` when the
/// result holds no setting.
pub fn moved_options(
    current: Option<&ProviderOptionSettings>,
    moved: &ProviderOptionSettings,
) -> Option<ProviderOptionSettings> {
    let current = current.map_or(&[][..], ProviderOptionSettings::as_slice);
    let moved = moved.as_slice();
    let mut settings: Vec<ProviderOptionSetting> = current
        .iter()
        .map(|setting| {
            moved
                .iter()
                .find(|moved| moved.id == setting.id)
                .unwrap_or(setting)
                .clone()
        })
        .collect();
    settings.extend(
        moved
            .iter()
            .filter(|setting| !current.iter().any(|kept| kept.id == setting.id))
            .cloned(),
    );
    ProviderOptionSettings::new(settings)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::FutureExt;
    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
    use sidekicks_contracts::agent::provider_binding::{
        AgentBindingSwitchBoundary, AgentBindingSwitchTarget,
    };
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::provider::declaration::{
        ProviderDeclarationId, ProviderOptionSetting, ProviderOptionSettings, ProviderValue,
    };
    use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_ipc::registry::HandlerError;

    use super::check_binding_switch;
    use crate::driver::capabilities::{
        DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
    };
    use crate::driver::contract::params_and_results::{LeadBindingCheckParams, ListModelsParams};
    use crate::driver::contract::{MockProviderDriver, ProviderDriver};
    use crate::driver::registry::test_token;
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use crate::driver::test_registry::{
        first_provider, fixed_session_id, new_agent_id, registry_of_first_providers,
        second_provider,
    };

    type ExpectedRefusal = (RefusalCode, Option<(&'static str, Value)>);

    fn row(model_id: &str, effort_levels: &[&str]) -> ProviderModel {
        ProviderModel {
            id: test_token(model_id),
            name: test_token(model_id),
            capabilities: Vec::new(),
            effort_levels_incomplete: false,
            effort_toggle: None,
            effort_levels: Some(
                effort_levels
                    .iter()
                    .map(|level| test_token(level))
                    .collect(),
            ),
            output_speed_levels: None,
            unlisted_output_speed: None,
            review_on_selection: None,
            yolo_note: None,
            larger_window: false,
            is_default: false,
            context_window: None,
        }
    }

    fn no_move() -> AgentBindingSwitchTarget {
        AgentBindingSwitchTarget {
            provider_name: None,
            model_id: None,
            provider_account_id: None,
            effort: None,
            output_speed: None,
            options: None,
            larger_window: None,
        }
    }

    fn account() -> ProviderAccountId {
        ProviderAccountId::new("account-1".to_owned()).expect("an account id")
    }

    // An effort-only switch needs no catalog. A model move still checks the requested window
    // and speed, and a provider move checks a model retained across providers.
    #[rstest]
    #[case::unregistered_provider(
        AgentBindingSwitchTarget {
            provider_name: Some(second_provider()),
            effort: Some(test_token("high")),
            ..no_move()
        },
        1, false, None,
        Err((
            RefusalCode::AgentProviderAxisInvalid,
            Some(("providerName", json!(second_provider())))
        ))
    )]
    #[case::speed_without_the_flag(
        AgentBindingSwitchTarget { output_speed: Some(test_token("on")), ..no_move() },
        1, false, None,
        Err((RefusalCode::ProviderCapabilityUnsupported, None))
    )]
    #[case::effort_alone_needs_no_catalog(
        AgentBindingSwitchTarget { effort: Some(test_token("turbo")), ..no_move() },
        1, false, None,
        Ok(AgentBindingSwitchBoundary::TurnBoundary)
    )]
    #[case::effort_the_model_does_not_list(
        AgentBindingSwitchTarget {
            model_id: Some(test_token("model-b")),
            larger_window: Some(None),
            effort: Some(test_token("turbo")),
            ..no_move()
        },
        1, false, Some(vec![row("model-b", &["low", "high"])]),
        Ok(AgentBindingSwitchBoundary::TurnBoundary)
    )]
    #[case::auto_on_a_model_with_no_levels(
        AgentBindingSwitchTarget {
            model_id: Some(test_token("model-b")),
            larger_window: Some(None),
            effort: Some(test_token("auto")),
            ..no_move()
        },
        1, false, Some(vec![ProviderModel { effort_levels: None, ..row("model-b", &[]) }]),
        Ok(AgentBindingSwitchBoundary::TurnBoundary)
    )]
    #[case::speed_neither_row_nor_driver_lists(
        AgentBindingSwitchTarget { output_speed: Some(test_token("warp")), ..no_move() },
        1, true, Some(vec![row("model-a", &["high"])]),
        Err((RefusalCode::AgentProviderAxisInvalid, Some(("outputSpeed", json!("warp")))))
    )]
    #[case::larger_window_with_no_larger_row(
        AgentBindingSwitchTarget {
            larger_window: Some(Some(SafeInt::new(1_000_000).expect("a window"))),
            ..no_move()
        },
        1, false, Some(vec![row("model-a", &["high"])]),
        Err((RefusalCode::AgentProviderAxisInvalid, Some(("largerWindow", json!(1_000_000)))))
    )]
    #[case::unlisted_model_with_any_effort_and_window(
        AgentBindingSwitchTarget {
            model_id: Some(test_token("model-new")),
            larger_window: Some(Some(SafeInt::new(1_000_000).expect("a window"))),
            effort: Some(test_token("anything")),
            ..no_move()
        },
        1, false, Some(vec![row("model-a", &["high"])]),
        Ok(AgentBindingSwitchBoundary::TurnBoundary)
    )]
    #[case::provider_move_with_an_effort(
        AgentBindingSwitchTarget {
            provider_name: Some(second_provider()),
            effort: Some(test_token("high")),
            ..no_move()
        },
        2, false, Some(vec![row("model-a", &["high"])]),
        Ok(AgentBindingSwitchBoundary::RunBoundary)
    )]
    #[case::provider_move_keeping_a_listed_model(
        AgentBindingSwitchTarget { provider_name: Some(second_provider()), ..no_move() },
        2, false, Some(vec![row("model-a", &["high"])]),
        Ok(AgentBindingSwitchBoundary::RunBoundary)
    )]
    #[case::provider_move_keeping_an_unlisted_model(
        AgentBindingSwitchTarget { provider_name: Some(second_provider()), ..no_move() },
        2, false, Some(vec![row("model-b", &["high"])]),
        Err((RefusalCode::AgentProviderAxisInvalid, Some(("modelId", json!("model-a")))))
    )]
    #[tokio::test]
    async fn a_switch_is_checked_on_every_axis_it_names(
        #[case] target: AgentBindingSwitchTarget,
        #[case] registered: usize,
        #[case] has_output_speed: bool,
        #[case] catalog: Option<Vec<ProviderModel>>,
        #[case] expected: Result<AgentBindingSwitchBoundary, ExpectedRefusal>,
    ) {
        let source = ListModelsParams {
            session_id: Some(fixed_session_id()),
            independent_agent: None,
            provider_account_id: Some(account()),
        };
        let catalog_reader = STAND_IN_PROVIDERS
            .iter()
            .position(|descriptor| target.provider_name == Some(descriptor.provider_id()))
            .unwrap_or(0);
        // A driver given no catalog has no `list_models` expectation, so a read fails the test.
        let drivers = (0..registered)
            .map(|index| {
                let mut driver = MockProviderDriver::new();
                if let Some(rows) = catalog.clone().filter(|_| index == catalog_reader) {
                    let read_against = source.clone();
                    driver
                        .expect_list_models()
                        .withf(move |params| *params == read_against)
                        .times(1)
                        .returning(move |_| {
                            let rows = rows.clone();
                            async move { Ok(rows) }.boxed()
                        });
                }
                Arc::new(driver) as Arc<dyn ProviderDriver>
            })
            .collect();
        let providers = registry_of_first_providers(drivers);
        for descriptor in &STAND_IN_PROVIDERS[..registered] {
            providers
                .record_capabilities(
                    &descriptor.provider_id(),
                    DriverCapabilities {
                        flags: DriverCapabilityFlags::from_fn(|flag| {
                            flag == DriverCapabilityFlag::OutputSpeed && has_output_speed
                        }),
                        contract_version: FreeFormText::new("1".to_owned()).expect("a version"),
                    },
                )
                .expect("the provider is registered");
        }
        let current = AgentProviderBinding {
            provider_name: first_provider(),
            model_id: test_token("model-a"),
            effort: None,
            output_speed: None,
            options: None,
            larger_window: None,
            provider_account_id: Some(account()),
        };

        let agent_id = new_agent_id();
        let answered = check_binding_switch(&providers, agent_id, source, &current, &target, None)
            .await
            .map(|checked| {
                assert_eq!(checked.effort, target.effort);
                checked.applies_at
            })
            .map_err(|error| {
                let HandlerError::Refused(refusal) = HandlerError::from(error) else {
                    panic!("a switch check refuses, it never faults");
                };
                (
                    refusal.code,
                    refusal.detail.map(|detail| Value::Object(*detail)),
                )
            });

        assert_eq!(
            answered,
            expected.map_err(|(code, field)| {
                let detail = match field {
                    Some((axis, value)) => {
                        json!({"agentId": agent_id, "axis": axis, "value": value})
                    }
                    None => json!({
                        "providerId": first_provider(),
                        "flag": DriverCapabilityFlag::OutputSpeed
                    }),
                };
                (code, Some(detail))
            })
        );
    }

    fn options(settings: &[(&str, bool)]) -> Option<ProviderOptionSettings> {
        ProviderOptionSettings::new(
            settings
                .iter()
                .map(|&(id, is_on)| ProviderOptionSetting {
                    id: ProviderDeclarationId::new(id.to_owned()).expect("the id fits"),
                    value: ProviderValue::Switch(is_on),
                })
                .collect(),
        )
    }

    // The driver checks the options the switch lands, the target's over the agent's own, never
    // the target's alone. Kills: checking the target's options alone.
    #[tokio::test]
    async fn a_switch_checks_the_options_it_lands() {
        let landed = options(&[("plan", false), ("sandbox", true)]);
        let mut driver = MockProviderDriver::new();
        driver
            .expect_check_lead_binding()
            .withf(move |params: &LeadBindingCheckParams| params.options == landed)
            .times(1)
            .returning(|_| Ok(()));
        let providers = registry_of_first_providers(vec![Arc::new(driver) as _]);
        let current = AgentProviderBinding {
            provider_name: first_provider(),
            model_id: test_token("model-a"),
            effort: None,
            output_speed: None,
            options: options(&[("plan", true)]),
            larger_window: None,
            provider_account_id: Some(account()),
        };
        let target = AgentBindingSwitchTarget {
            options: options(&[("sandbox", true), ("plan", false)]),
            ..no_move()
        };

        check_binding_switch(
            &providers,
            new_agent_id(),
            ListModelsParams {
                session_id: Some(fixed_session_id()),
                independent_agent: None,
                provider_account_id: Some(account()),
            },
            &current,
            &target,
            None,
        )
        .await
        .expect("the landed options pass");
    }
}
