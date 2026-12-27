//! Space a saved version needs for the header fields that may grow after it becomes
//! historical, or when a webhook is used or the workflow is deleted.

use strum::VariantArray;

use super::builder::{
    WorkflowBackgroundBrowser, WorkflowWebhookFireOutcome, WorkflowWebhookLastFire,
};
use super::methods::{WorkflowDefinitionReadResponse, WorkflowDefinitionReadWithWebhookToken};
use crate::jsonrpc::byte_length::fits_response;
use crate::provider::id::{PROVIDER_ID_MAX_LEN, ProviderId};
use crate::session::controls::methods::PermissionLevel;
use crate::wire::instant::WireInstant;

impl WorkflowDefinitionReadResponse {
    /// Check the actual reply at save time, reserving only subsequent header growth.
    /// Pins, tags and live layout changes undergo the same check on each edit.
    pub fn fits_after_edits(&self) -> bool {
        let growth = match self {
            Self::WithoutWebhookToken(read) => {
                settings(
                    read.provider.as_ref(),
                    read.permission_level,
                    read.background_browser,
                ) + if read.document.trigger.kind.0.as_str() == "trigger.webhook" {
                    webhook(&read.created_at, read.webhook_last_fire.as_ref(), None)
                } else {
                    r#","deletedAt":"""#.len() + read.created_at.as_str().len()
                }
            }
            Self::WithWebhookToken(read) => {
                settings(
                    read.provider.as_ref(),
                    read.permission_level,
                    read.background_browser,
                ) + webhook(
                    &read.created_at,
                    read.webhook_last_fire.as_ref(),
                    Some(read),
                )
            }
        };
        fits_response(self, growth)
    }
}

// These closed words are ASCII, without escapes.
fn longest<T: VariantArray + Copy + Into<&'static str>>() -> usize {
    T::VARIANTS
        .iter()
        .map(|&value| {
            let word: &'static str = value.into();
            word.len()
        })
        .max()
        .expect("a stored choice has at least one variant")
}

fn settings(
    provider: Option<&ProviderId>,
    level: PermissionLevel,
    browser: WorkflowBackgroundBrowser,
) -> usize {
    let provider = provider.map_or(r#","provider":"""#.len() + PROVIDER_ID_MAX_LEN, |id| {
        PROVIDER_ID_MAX_LEN - id.as_str().len()
    });
    provider
        + (longest::<PermissionLevel>() - <&str>::from(level).len())
        + (longest::<WorkflowBackgroundBrowser>() - <&str>::from(browser).len())
}

fn webhook(
    created: &WireInstant,
    last: Option<&WorkflowWebhookLastFire>,
    token: Option<&WorkflowDefinitionReadWithWebhookToken>,
) -> usize {
    // All four stored dates use the same fixed millisecond format as creation.
    // Deletion retires the webhook, so its fields and deletedAt never coexist.
    let stamp = created.as_str().len();
    let mut growth = longest::<WorkflowWebhookFireOutcome>();
    match last {
        Some(fire) => growth -= <&str>::from(fire.outcome).len(),
        None => growth += r#","webhookLastFire":{"at":"","outcome":""}"#.len() + stamp,
    }
    if token.is_none() {
        growth += r#","webhookTokenCreatedAt":"""#.len() + stamp;
    }
    if token.is_none_or(|read| read.webhook_token_last_used_at.is_none()) {
        growth += r#","webhookTokenLastUsedAt":"""#.len() + stamp;
    }
    growth
}
