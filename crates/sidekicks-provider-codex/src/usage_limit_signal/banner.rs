//! Decode the provider's bounded account notice once for both model suggestions and delivery.
//! The wire format inside rateLimitUpsell is the backend's own snake-case payload.

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::account::methods::ProviderWorkspaceEmailKind;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::controls::events::usage::{
    UsageLimitAction, UsageLimitCard, UsageLimitTarget,
};
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{FreeFormText, NulFreeText};
use url::Url;

use crate::capabilities::RESERVE_MODEL;

#[derive(Deserialize)]
struct Payload {
    banner_type: String,
    title: String,
    description: String,
    ctas: Vec<Action>,
    reset_at: Option<i64>,
    model_slug: Option<String>,
    blocked_model_slug: Option<String>,
    #[serde(default)]
    fallback_model_slugs: Vec<String>,
    #[serde(default)]
    presentation: Presentation,
    request_url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presentation {
    #[default]
    Inline,
    Dismissible,
}

#[derive(Deserialize)]
struct Action {
    label: String,
    action: String,
}

/// A withdrawal must survive a later push omitting the reached type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CodexBanner {
    /// A hard stop or change in cause superseded the last full reading.
    Withdrawn,
    /// The checked contents of a full read.
    Presented(std::sync::Arc<UsageBanner>),
}

/// A provider occurrence is identified by its instructions, even when its wording updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsageBanner {
    /// Account-scoped identity without retaining the backend's raw account id.
    pub(crate) occurrence: Sha256Hex,
    /// A reserve notice can authorize its hidden model only through the model catalog.
    pub(crate) reserve: bool,
    /// A fallback applies only to this exact current model.
    pub(crate) blocked: Option<String>,
    /// Provider priority order, before intersecting with the catalog.
    pub(crate) replacements: Vec<String>,
    model: Option<ProviderToken>,
    card: UsageLimitCard,
}

impl CodexBanner {
    pub(super) fn read(reply: &Value) -> Option<Self> {
        let payload = Payload::deserialize(reply.get("rateLimitUpsell")?).ok()?;
        let valid_slug = |slug: &str| {
            !slug.trim().is_empty() && slug.len() <= 256 && !slug.chars().any(char::is_control)
        };
        if payload.title.len() > 1024
            || payload.title.trim().is_empty()
            || payload.title.lines().count() > 3
            || payload.description.len() > 4096
            || payload.description.lines().count() > 12
            || payload.ctas.len() > 8
            || payload.fallback_model_slugs.len() > 16
            || payload
                .blocked_model_slug
                .as_deref()
                .is_some_and(|slug| !valid_slug(slug))
            || !payload
                .fallback_model_slugs
                .iter()
                .all(|slug| valid_slug(slug))
        {
            return None;
        }
        let account = reply
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())?;
        let plan = reply
            .pointer("/rateLimits/planType")
            .and_then(Value::as_str);
        let dismiss_on_turn = matches!(payload.presentation, Presentation::Dismissible);
        let occurrence = digest_canonical_json(&json!([
            account,
            payload.banner_type,
            payload.reset_at,
            dismiss_on_turn,
            payload
                .blocked_model_slug
                .as_ref()
                .or(payload.model_slug.as_ref()),
            payload.fallback_model_slugs
        ]))
        .ok()?;
        let reserve = payload.banner_type == "luna_reserve";
        let model = if reserve
            || (payload.blocked_model_slug.is_some() && !payload.fallback_model_slugs.is_empty())
        {
            None
        } else {
            payload
                .model_slug
                .map(ProviderToken::new)
                .transpose()
                .ok()?
        };
        let actions = payload
            .ctas
            .into_iter()
            .filter_map(|cta| {
                if cta.label.len() > 256 || cta.label.chars().any(char::is_control) {
                    return None;
                }
                Some(UsageLimitAction {
                    label: FreeFormText::new(cta.label).ok()?,
                    target: action(&cta.action, plan, account, payload.request_url.as_deref())?,
                })
            })
            .collect();
        let copy = |text: String| {
            text.chars()
                .filter(|ch| !ch.is_control() || *ch == '\n')
                .collect::<String>()
        };
        let card = UsageLimitCard {
            title: FreeFormText::new(copy(payload.title)).ok()?,
            description: NulFreeText::new(copy(payload.description)).ok()?,
            resets_at: payload
                .reset_at
                .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                .and_then(WireInstant::from_timestamp),
            actions: BoundedVec::new(actions)?,
            dismiss_on_turn,
            can_continue: false,
        };
        Some(Self::Presented(std::sync::Arc::new(UsageBanner {
            occurrence,
            reserve,
            blocked: payload.blocked_model_slug,
            replacements: payload.fallback_model_slugs,
            model,
            card,
        })))
    }

    pub(super) fn suppresses_offer(&self, selected: &str) -> bool {
        matches!(self, Self::Presented(banner) if banner.applies_to(selected)
            || banner.blocked.as_deref() == Some(selected))
    }
}

impl UsageBanner {
    /// A fallback card describes the accepted replacement. Reserve also offers recovery
    /// when the switch could not land.
    pub(crate) fn applies_to(&self, selected: &str) -> bool {
        if self.reserve {
            return true;
        }
        if let Some(blocked) = &self.blocked
            && !self.replacements.is_empty()
        {
            return blocked != selected && self.replacements.iter().any(|model| model == selected);
        }
        self.model
            .as_ref()
            .is_none_or(|model| model.as_str() == selected)
    }

    /// Present a model-specific promise only after the native settings update succeeded.
    pub(crate) fn card(&self, selected: &str, refused: bool) -> UsageLimitCard {
        let mut card = self.card.clone();
        if refused || (self.reserve && selected != RESERVE_MODEL) {
            card.title = FreeFormText::new("Usage limit reached".to_owned())
                .expect("the provider title fits");
            card.description = NulFreeText::new(
                "Your included usage is exhausted. Choose an option below to continue.".to_owned(),
            )
            .expect("the provider description fits");
        } else {
            card.can_continue = self.reserve;
        }
        card
    }
}

// Resolve only actions supported by the provider's client. A malformed explicit
// destination never falls back to sending an email.
fn action(
    name: &str,
    plan: Option<&str>,
    account: &str,
    requested: Option<&str>,
) -> Option<UsageLimitTarget> {
    let destination = match name {
        "notify_owner" | "contact_owner" => {
            return Some(UsageLimitTarget::Notify {
                kind: ProviderWorkspaceEmailKind::NotifyOwner,
            });
        }
        "request_increase" => {
            let Some(url) = requested else {
                return Some(UsageLimitTarget::Notify {
                    kind: ProviderWorkspaceEmailKind::RequestIncrease,
                });
            };
            let url = Url::parse(url).ok()?;
            if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
                return None;
            }
            return Some(UsageLimitTarget::Open {
                address: WebAddress::new(url.as_str())?,
            });
        }
        "reset_usage" => return Some(UsageLimitTarget::Reset {}),
        "add_credits" | "buy_credits" if plan.is_some_and(workspace_plan) => {
            "https://chatgpt.com/admin/billing?codex_credit_action=add_credits"
        }
        "add_credits" | "buy_credits" => "https://chatgpt.com/settings/usage?credits_modal=true",
        "buy_reset" => "https://chatgpt.com/codex/purchase/reset",
        "view_usage" | "request_increase_usage_settings" => "https://chatgpt.com/settings/usage",
        "view_workspace_usage" | "increase_spend_cap" => {
            "https://chatgpt.com/admin/usage-limits/workspace"
        }
        "open_plus_pricing_web" => "https://chatgpt.com/explore/plus",
        "open_pro_pricing_web" => "https://chatgpt.com/explore/pro",
        "open_pricing_dialog" => "https://chatgpt.com/",
        _ => return None,
    };
    let mut url = Url::parse(destination).ok()?;
    if name == "open_pricing_dialog" {
        let target = if matches!(plan, Some("plus" | "prolite")) {
            "pro"
        } else {
            "plus"
        };
        url.query_pairs_mut()
            .append_pair("cta_tab", "personal")
            .append_pair("highlight_plan", target);
        if plan == Some("prolite") {
            url.query_pairs_mut().append_pair("pro_variant", "2x");
        }
        url.set_fragment(Some("pricing"));
    }
    if url.path().starts_with("/admin/") {
        url.query_pairs_mut().append_pair("account_id", account);
    }
    Some(UsageLimitTarget::Open {
        address: WebAddress::new(url.as_str())?,
    })
}

fn workspace_plan(plan: &str) -> bool {
    matches!(
        plan,
        "team"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based"
            | "business"
            | "ent26"
            | "hc_consumption"
            | "law"
            | "finserv"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based"
            | "edu"
            | "edu_plus"
            | "edu_pro"
            | "enterprise"
            | "sci"
            | "sci_plus"
    )
}
