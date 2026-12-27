//! Apply a live allowance decision on the same actor as turn starts and account changes.
//! A retained return destination outlives the banner and a service restart.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::session::controls::events::usage::{
    UsageModelSwitch, UsageNotice, UsagePhase, UsageRoute,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{RequestedEffort, SelectedModel};
use sidekicks_provider::port::run_host::{UsageLead, UsageReading, UsageWrite};
use tokio::time::Instant;

use super::live::LiveUsage;
use crate::DESCRIPTOR;
use crate::capabilities::{RESERVE_MODEL, read_usage_model};
use crate::config_read::OPENAI_PROVIDER_ID;
use crate::lifecycle::CodexDriverParts;
use crate::service::command::changed_command_home;
use crate::session::controls::update_codex_turn_defaults;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::compose_codex_collaboration_mode;
use crate::thread::view::request_thread_reading;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;
use crate::usage_limit_signal::banner::UsageBanner;

impl LiveUsage {
    /// An intentional move uses the visible offer's exact source and the model's current
    /// default. Retain it across a lost reply, without creating an automatic return.
    pub(super) async fn accept_offer(
        &self,
        record: &mut CodexSessionRecord,
        parts: &CodexDriverParts,
        source: UsageLead,
        deadline: Instant,
    ) -> Result<bool, CodexError> {
        let Some(state) = parts
            .engine
            .usage_notice(source.clone(), None)
            .await
            .map_err(|err| CodexError::Driver(DriverError::Internal(err)))?
        else {
            return Ok(false);
        };
        let (Some(offer), Some(occurrence)) = (&state.offer, source.offer.clone()) else {
            return Ok(false);
        };
        if state.selected.provider_name != DESCRIPTOR.provider_id()
            || state.selected.model_id.as_str() != record.thread_settings.model
            || record.needs_turn_repair()
        {
            return Ok(false);
        }
        let previous = state.notice.clone();
        let current = || self.offer_available(record, previous.as_ref());
        let Some((model, effort)) = self
            .catalog
            .read_selected(
                &record.service,
                &self.connection,
                deadline,
                async |requests| super::current_lower_credit_model(requests, &current).await,
            )
            .await
            .map_err(CodexError::Driver)?
        else {
            return Ok(false);
        };
        if model.id != offer.model_id || model.name != offer.display_name || !current() {
            return Ok(false);
        }
        let refused = UsageNotice {
            account: self.account.clone(),
            occurrence,
            card: None,
            route: None,
        };
        let mut pending = refused.clone();
        pending.route = Some(UsageRoute {
            ordinary: state.selected.clone(),
            temporary: LastLeadModel {
                provider_name: DESCRIPTOR.provider_id(),
                model_id: model.id,
                effort: Some(effort),
                larger_window: None,
            },
            display_name: model.name,
            phase: UsagePhase::Accepting,
        });
        let mut change = Decision {
            read: self,
            parts,
            record,
            source,
            state,
        };
        change.save(pending.clone(), None).await?;
        // The saved intent now owns reconciliation. A global dismissal or a quota
        // change after a successful send must not erase the confirmed result.
        change.source.offer = None;
        if !self.offer_available(change.record, previous.as_ref()) {
            change.save(refused, None).await?;
            return Ok(false);
        }
        change.send(pending, refused).await?;
        Ok(true)
    }

    fn offer_available(&self, record: &CodexSessionRecord, previous: Option<&UsageNotice>) -> bool {
        record
            .service
            .lower_credit_login(&self.account.account_id, &record.thread_settings.model)
            .is_some_and(|(_, banner)| {
                sidekicks_provider::port::run_host::allows_lower_credit(
                    previous,
                    &self.account,
                    banner.as_ref(),
                )
            })
            && self.current(&record.service, &record.thread_id).is_some()
    }

    /// Hold the exact payer and listener through admission, provider delivery and settlement.
    /// A superseded reading or an unbound thread cannot move the session.
    pub(crate) async fn apply(
        &self,
        record: &mut CodexSessionRecord,
        parts: &CodexDriverParts,
    ) -> Result<(), CodexError> {
        let Some(binding_id) = &record.binding_id else {
            return Ok(());
        };
        if parts.independent_agent.is_some()
            || record.thread_settings.agent.is_some()
            || record.is_turn_in_flight(None)
            || record.needs_turn_repair()
            || record.provider_account_id != self.account.account_id
            || !record
                .service
                .registered_on(&record.inbound, &record.thread_id)
        {
            return Ok(());
        }
        let Some(reading) = self.current(&record.service, &record.thread_id) else {
            return Ok(());
        };
        let source = UsageLead {
            session_id: record.session_id,
            binding_id: binding_id.clone(),
            account: self.account.clone(),
            offer: None,
        };
        let _payer = record
            .service
            .hold_payer(&record.provider_account_id, &self.connection)?;
        let Some(state) = parts
            .engine
            .usage_notice(source.clone(), None)
            .await
            .map_err(|err| CodexError::Driver(DriverError::Internal(err)))?
        else {
            return Ok(());
        };
        if state.selected.provider_name != DESCRIPTOR.provider_id() {
            return Ok(());
        }
        let mut change = Decision {
            read: self,
            parts,
            record,
            source,
            state,
        };
        if let Some(previous) = change.state.notice.clone()
            && previous.account == self.account
            && let Some(route) = &previous.route
            && route.phase != UsagePhase::Temporary
        {
            return change.reconcile(previous).await;
        }
        if change.state.selected.model_id.as_str() != change.record.thread_settings.model {
            return Ok(());
        }
        if reading.recovered() {
            change.restore().await
        } else if let Some(banner) = reading.notice() {
            change.present(banner).await
        } else {
            Ok(())
        }
    }
}

struct Decision<'a> {
    read: &'a LiveUsage,
    parts: &'a CodexDriverParts,
    record: &'a mut CodexSessionRecord,
    source: UsageLead,
    state: UsageReading,
}

impl Decision<'_> {
    fn check(&self) -> Result<(), CodexError> {
        let record = &self.record;
        if self
            .read
            .current(&record.service, &record.thread_id)
            .is_none()
            || !record
                .service
                .registered_on(&record.inbound, &record.thread_id)
        {
            return Err(changed_command_home());
        }
        Ok(())
    }

    async fn save(
        &mut self,
        notice: UsageNotice,
        switched: Option<(LastLeadModel, UsageModelSwitch)>,
    ) -> Result<(), CodexError> {
        if switched.is_none() && self.state.notice.as_ref() == Some(&notice) {
            return Ok(());
        }
        self.check()?;
        let write = UsageWrite::Notice {
            notice: Box::new(notice),
            switched,
            lead_revision: self.state.lead_revision,
            notice_revision: self.state.notice_revision,
        };
        self.state = self
            .parts
            .engine
            .usage_notice(self.source.clone(), Some(write))
            .await
            .map_err(|err| CodexError::Driver(DriverError::Internal(err)))?
            .ok_or_else(changed_command_home)?;
        Ok(())
    }

    async fn destination(
        &self,
        candidates: &[&str],
        reserve: bool,
        effort: Option<&str>,
    ) -> Result<Option<(LastLeadModel, ProviderToken)>, CodexError> {
        self.check()?;
        let result = self
            .read
            .catalog
            .read_selected(
                &self.record.service,
                &self.read.connection,
                Instant::now() + CODEX_REQUEST_TIMEOUT,
                async |requests| read_usage_model(requests, candidates, reserve, effort).await,
            )
            .await
            .map_err(CodexError::Driver)?;
        let Some((row, effort)) = result else {
            return Ok(None);
        };
        let Some(toggle) = row.effort_toggle else {
            return Ok(None);
        };
        Ok(Some((
            LastLeadModel {
                provider_name: DESCRIPTOR.provider_id(),
                model_id: toggle.model,
                effort: Some(effort),
                larger_window: None,
            },
            if reserve {
                ProviderToken::new("Luna Reserve".to_owned())
                    .expect("the Reserve display name fits")
            } else {
                row.name
            },
        )))
    }

    async fn present(&mut self, banner: &Arc<UsageBanner>) -> Result<(), CodexError> {
        let current = self.state.selected.model_id.as_str();
        let previous = self
            .state
            .notice
            .as_ref()
            .filter(|previous| previous.account == self.read.account);
        let same = previous.filter(|notice| notice.occurrence == banner.occurrence);
        let route = previous
            .and_then(|notice| notice.route.clone())
            .filter(|route| route.temporary.model_id == self.state.selected.model_id);
        let mut notice = UsageNotice {
            account: self.read.account.clone(),
            occurrence: banner.occurrence.clone(),
            route,
            card: None,
        };
        if let Some(existing) = same {
            // A press or the first subsequent turn settles this occurrence, independently
            // of whether the provider still requires a temporary model.
            notice.card = existing.card.clone();
            return self.save(notice, None).await;
        }
        let candidates: Vec<_> = if banner.reserve
            && current != RESERVE_MODEL
            && banner
                .blocked
                .as_deref()
                .is_none_or(|blocked| blocked == current)
        {
            vec![RESERVE_MODEL]
        } else if !banner.reserve && banner.blocked.as_deref() == Some(current) {
            banner
                .replacements
                .iter()
                .map(String::as_str)
                .filter(|slug| *slug != current)
                .collect()
        } else {
            Vec::new()
        };
        if candidates.is_empty() {
            if banner.applies_to(current) {
                notice.card = Some(banner.card(current, false));
                self.save(notice, None).await?;
            }
            return Ok(());
        }
        notice.card = Some(banner.card(current, true));
        let effort = self.record.thread_settings.mode_effort(None);
        let selected = self.destination(&candidates, banner.reserve, effort).await;
        let Ok(Some((temporary, display_name))) = selected else {
            self.save(notice, None).await?;
            return selected.map(|_| ());
        };
        let ordinary = notice.route.as_ref().map_or_else(
            || self.state.selected.clone(),
            |route| route.ordinary.clone(),
        );
        let mut pending = notice.clone();
        pending.route = Some(UsageRoute {
            ordinary,
            temporary,
            display_name,
            phase: UsagePhase::Leaving,
        });
        if let Err(error) = self.save(pending.clone(), None).await {
            // A smaller card-only write can still succeed. Never send the model change
            // if its return target could not be retained.
            self.save(notice, None).await?;
            return Err(error);
        }
        self.send(pending, notice).await
    }

    async fn restore(&mut self) -> Result<(), CodexError> {
        let Some(mut previous) = self.state.notice.clone() else {
            return Ok(());
        };
        if previous.account != self.read.account {
            return Ok(());
        }
        previous.card = None;
        let Some(mut route) = previous
            .route
            .clone()
            .filter(|route| route.temporary.model_id == self.state.selected.model_id)
        else {
            previous.route = None;
            return self.save(previous, None).await;
        };
        let model = route.ordinary.model_id.as_str();
        let Some((selected, name)) = self
            .destination(
                &[model],
                false,
                route.ordinary.effort.as_ref().map(ProviderToken::as_str),
            )
            .await?
        else {
            return self.save(previous, None).await;
        };
        // An implicit effort and an explicit model default remain the person's choice.
        if matches!(route.ordinary.effort.as_ref().map(ProviderToken::as_str), Some(level) if level != sidekicks_contracts::agent::definition::binding::AUTO_EFFORT)
        {
            route.ordinary.effort = selected.effort;
        }
        route.phase = UsagePhase::Returning;
        route.display_name = name;
        let mut pending = previous.clone();
        pending.route = Some(route);
        self.save(pending.clone(), None).await?;
        self.send(pending, previous).await
    }

    async fn send(&mut self, pending: UsageNotice, refused: UsageNotice) -> Result<(), CodexError> {
        self.check()?;
        let route = pending
            .route
            .as_ref()
            .expect("a pending notice has a destination");
        let target = selection(destination(route));
        let mode = compose_codex_collaboration_mode(
            self.record.session_mode,
            target.model.clone(),
            self.record.thread_settings.mode_effort(Some(&target)),
        );
        // Omit the permission, service tier and profile fields. This move owns only model
        // and effort, and keeps the active collaboration mode.
        match update_codex_turn_defaults(
            &self.read.connection,
            &self.record.thread_id,
            Some(mode),
            None,
            None,
        )
        .await
        {
            Ok(()) => self.confirm(pending).await,
            Err(
                error @ (CodexError::ProviderRequest { .. } | CodexError::RequestTooLarge { .. }),
            ) => {
                self.save(refused, None).await?;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    // A lost reply or a failed append leaves the intent in the log. Only a matching native
    // reading can promote it. A manual move wins even after an account or process restart.
    async fn reconcile(&mut self, mut notice: UsageNotice) -> Result<(), CodexError> {
        let route = notice
            .route
            .as_ref()
            .expect("a pending notice has a destination");
        if self
            .state
            .notice_revision
            .is_some_and(|notice| self.state.lead_revision > notice)
        {
            notice.route = None;
            notice.card = None;
            return self.save(notice, None).await;
        }
        self.check()?;
        let Some(thread) = request_thread_reading(
            &self.read.connection,
            &self.record.thread_id,
            CODEX_REQUEST_TIMEOUT,
        )
        .await?
        .filter(|thread| {
            thread.id.as_deref() == Some(&self.record.thread_id)
                && thread.model_provider.as_deref() == Some(OPENAI_PROVIDER_ID)
        }) else {
            return Ok(());
        };
        let target = selection(destination(route));
        if thread.model.as_deref() == Some(target.model.as_str())
            && thread.reasoning_effort.as_ref().is_some_and(|actual| {
                target.effort.as_ref().is_none_or(|requested| {
                    requested == actual || requested == &RequestedEffort::ModelDefault
                })
            })
        {
            return self.confirm(notice).await;
        }
        if thread.model.as_deref() == Some(self.state.selected.model_id.as_str()) {
            if route.phase == UsagePhase::Returning {
                notice.route.as_mut().expect("a retained route").phase = UsagePhase::Temporary;
            } else {
                notice.route = None;
            }
            return self.save(notice, None).await;
        }
        Ok(())
    }

    async fn confirm(&mut self, mut notice: UsageNotice) -> Result<(), CodexError> {
        let mut route = notice
            .route
            .take()
            .expect("a pending notice has a destination");
        let target = destination(&route).clone();
        let restored = route.phase == UsagePhase::Returning;
        let receipt = UsageModelSwitch {
            display_name: route.display_name.clone(),
            restored,
        };
        if route.phase == UsagePhase::Leaving {
            route.phase = UsagePhase::Temporary;
            notice.route = Some(route);
            let reading = self
                .read
                .current(&self.record.service, &self.record.thread_id)
                .ok_or_else(changed_command_home)?;
            notice.card = notice.card.and_then(|_| {
                reading
                    .notice()
                    .filter(|banner| banner.occurrence == notice.occurrence)
                    .map(|banner| banner.card(target.model_id.as_str(), false))
            });
        }
        self.save(notice, Some((target.clone(), receipt))).await?;
        self.record.accept_selection(&selection(&target));
        Ok(())
    }
}

fn destination(route: &UsageRoute) -> &LastLeadModel {
    match route.phase {
        UsagePhase::Returning => &route.ordinary,
        UsagePhase::Accepting | UsagePhase::Leaving | UsagePhase::Temporary => &route.temporary,
    }
}

fn selection(model: &LastLeadModel) -> SelectedModel {
    SelectedModel {
        model: model.model_id.as_str().to_owned(),
        effort: model.effort.clone().map(RequestedEffort::from_token),
        larger_window: model.larger_window,
    }
}
