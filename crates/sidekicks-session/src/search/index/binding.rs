//! A switch names only its destination, its continuity and any declared losses or refusal.
//! Resolve account labels for the current read. Briefs and model option values are never searched.

use std::fmt::Write as _;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentProviderBindingChangeFailedPayload,
    AgentProviderBindingChangedPayload,
};
use sidekicks_contracts::provider::account::label::account_label;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::transcript::search as words;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_std::number::LocalNumberFormat;

/// The transcript and account registry snapshot used for one switch's search text.
pub(super) struct SwitchText<'read> {
    /// The transcript's read transaction, including the current account registry.
    pub(super) reader: &'read Connection,
    /// The providers whose names and plan words the service offers.
    pub(super) find_descriptor: Option<&'read ProviderDescriptorLookup>,
    /// The requesting window's number format.
    pub(super) numbers: &'read LocalNumberFormat,
    /// The session's lead, when present in the readable log.
    pub(super) lead: Option<&'read str>,
}

impl SwitchText<'_> {
    /// A selected change or current-account move. A reroute has its own turn notice.
    pub(super) fn changed(
        &self,
        change: &AgentProviderBindingChangedPayload,
    ) -> rusqlite::Result<Option<String>> {
        if change.source == AgentBindingChangeSource::ModelReroute
            || self
                .lead
                .is_some_and(|lead| lead != change.agent_id.text().as_str())
        {
            return Ok(None);
        }
        let from = &change.from;
        let to = &change.to;
        let switched = words::SWITCHED_TO_LABEL;
        let text = if change.continuity == AgentBindingContinuity::Brief {
            self.continued_from_brief(change)
        } else if from.provider_name != to.provider_name {
            format!(
                "{switched} {}",
                self.provider_name(to.provider_name.as_str())
            )
        } else if change.source == AgentBindingChangeSource::CurrentAccount
            || from.provider_account_id != to.provider_account_id
        {
            self.account_change(change)?
        } else if from.model_id != to.model_id || from.larger_window != to.larger_window {
            let mut label = format!("{switched} {}", to.model_id.as_str());
            if to.larger_window.is_some() || from.larger_window != to.larger_window {
                write!(label, " · {}", self.context_window(to.larger_window))
                    .expect("a string accepts text");
            }
            label
        } else if from.effort != to.effort {
            format!(
                "{} · {}",
                words::EFFORT_CHANGED_LABEL,
                effort(to.effort.as_ref())
            )
        } else if from.output_speed != to.output_speed {
            let speed = to
                .output_speed
                .as_ref()
                .map_or("default", ProviderToken::as_str);
            format!("{} · {speed}", words::OUTPUT_SPEED_CHANGED_LABEL)
        } else if from.options != to.options {
            words::MODEL_OPTIONS_CHANGED_LABEL.to_owned()
        } else {
            return Ok(None);
        };
        Ok(Some(text))
    }

    /// A rejected change names the attempted setting and the provider's declared reason.
    pub(super) fn failed(
        &self,
        failed: &AgentProviderBindingChangeFailedPayload,
    ) -> rusqlite::Result<Option<String>> {
        if self
            .lead
            .is_some_and(|lead| lead != failed.agent_id.text().as_str())
        {
            return Ok(None);
        }
        let attempted = &failed.attempted;
        let target = if let Some(provider) = &attempted.provider_name
            && *provider != failed.from.provider_name
        {
            self.provider_name(provider.as_str()).to_owned()
        } else if let Some(model) = &attempted.model_id {
            model.as_str().to_owned()
        } else if let Some(window) = attempted.larger_window {
            self.context_window(window)
        } else if let Some(level) = &attempted.effort {
            format!("{} effort", effort(Some(level)))
        } else if let Some(speed) = &attempted.output_speed {
            format!("{} output speed", speed.as_str())
        } else if attempted.options.is_some() {
            "new model options".to_owned()
        } else if let Some(id) = &attempted.provider_account_id {
            account_target(self.account_name(id)?.as_deref())
        } else {
            self.provider_name(failed.from.provider_name.as_str())
                .to_owned()
        };
        let reason = match failed.account_state {
            Some(state) => serde_json::to_value(state),
            None => serde_json::to_value(failed.reason),
        }
        .expect("a switch failure is a wire word");
        let prefix = words::SWITCH_TO_LABEL;
        let suffix = words::SWITCH_FAILED_LABEL;
        Ok(words::SWITCH_FAILURE_WORDS
            .iter()
            .find_map(|&(key, meaning)| {
                (reason == key).then(|| format!("{prefix} {target} {suffix} · {meaning}"))
            }))
    }

    fn continued_from_brief(&self, change: &AgentProviderBindingChangedPayload) -> String {
        let provider = self.provider_name(change.to.provider_name.as_str());
        let losses = &change.declared_losses;
        let count = self.numbers.count(losses.len() as u64);
        let noun = if losses.len() == 1 {
            words::SWITCH_LOSS_LABEL
        } else {
            words::SWITCH_LOSSES_LABEL
        };
        let mut text = format!(
            "{} {provider} · {} · {count} {noun}",
            words::SWITCHED_TO_LABEL,
            words::SWITCH_BRIEF_LABEL
        );
        for loss in losses {
            if let Some((_, meaning)) = words::SWITCH_LOSS_WORDS
                .iter()
                .find(|(kind, _)| kind == loss)
            {
                write!(text, "\n• {meaning}").expect("a string accepts text");
            }
        }
        text
    }

    fn account_change(
        &self,
        change: &AgentProviderBindingChangedPayload,
    ) -> rusqlite::Result<String> {
        let name = self.account_name(&change.landed_provider_account_id)?;
        let target = name.as_deref().unwrap_or(words::SWITCH_OTHER_ACCOUNT_LABEL);
        let mut label = if change.source == AgentBindingChangeSource::CurrentAccount {
            format!("{} {target}", words::ACCOUNT_SWITCH_LABEL)
        } else {
            format!(
                "{} {}",
                words::SWITCHED_TO_LABEL,
                account_target(name.as_deref())
            )
        };
        if let Some(previous) = change
            .previous_landed_provider_account_id
            .as_ref()
            .or(change.from.provider_account_id.as_ref())
        {
            let previous = self.account_name(previous)?;
            let previous = previous
                .as_deref()
                .unwrap_or(words::SWITCH_OTHER_ACCOUNT_LABEL);
            write!(label, "\nFrom {previous}").expect("a string accepts text");
        }
        Ok(format!("{label}\nTo {target}"))
    }

    fn account_name(&self, id: &ProviderAccountId) -> rusqlite::Result<Option<String>> {
        let Some(account) = query_registered_account(self.reader, id)? else {
            return Ok(Some(words::SWITCH_REMOVED_ACCOUNT_LABEL.to_owned()));
        };
        let Some(provider) = self
            .find_descriptor
            .and_then(|find| find(account.provider.as_str()))
        else {
            return Ok(None);
        };
        Ok(account_label(
            &account.to_provider_account().label_fields(),
            provider.name,
            &provider.plan_words(),
        ))
    }

    fn provider_name<'name>(&self, id: &'name str) -> &'name str {
        self.find_descriptor
            .and_then(|find| find(id))
            .map_or(id, |provider| provider.name)
    }

    fn context_window(&self, window: Option<SafeInt<1>>) -> String {
        window.map_or_else(
            || words::DEFAULT_CONTEXT_LABEL.to_owned(),
            |count| format!("{} context", self.numbers.count(count.get())),
        )
    }
}

fn account_target(name: Option<&str>) -> String {
    name.map_or_else(
        || words::SWITCH_OTHER_ACCOUNT_LABEL.to_owned(),
        |name| format!("account {name}"),
    )
}

fn effort(level: Option<&ProviderToken>) -> &str {
    match level.map(ProviderToken::as_str) {
        Some("xhigh") => "extra high",
        Some(value) => value,
        None => "default",
    }
}
