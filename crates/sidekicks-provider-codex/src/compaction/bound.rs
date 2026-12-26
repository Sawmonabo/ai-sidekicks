//! Codex takes a token limit per conversation. With one service and a local stand-in, two
//! 100,000-token conversations logged their own limits of 50,000 and 75,000. A third carrying
//! no limit logged 90,000. The setting is a share of the whole window, before usable headroom.

use std::sync::Arc;

use serde::Deserialize;
use sidekicks_contracts::session::inspector::SessionCompactionBound;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::number::Percent;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::context_window::{BOTTOM_STOP_HEADROOM_PERCENT, share_percent};

use crate::config_read::{CodexConfigLayer, CodexConfigLayerSource};
use crate::model_windows::{CODEX_DEFAULT_USABLE_PERCENT, CodexModelWindow};
use crate::service::command::catalog::CatalogSelection;
use crate::service::supervisor::CodexService;

/// The window overrides Codex reports for the conversation's folder.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct CodexWindowConfig {
    /// Configured window when the session did not pick a larger one.
    pub(crate) model_context_window: Option<SafeInt<1>>,
    /// The point set in the provider's settings, replacing the catalog value.
    pub(crate) model_auto_compact_token_limit: Option<u64>,
    /// Wait for a native report when the request's model or window is uncertain.
    #[serde(skip)]
    pub(crate) await_usage: bool,
    /// Usage names the window but cannot reveal a project-specific compaction limit.
    #[serde(skip)]
    pub(crate) limit_unknown: bool,
}

/// A folder read cannot apply the thread's trust setting. Only Codex can resolve
/// declarations in a project layer that may become active on the request.
pub(crate) fn project_may_override(layers: Option<&[CodexConfigLayer]>, keys: &[&str]) -> bool {
    layers.is_none_or(|layers| {
        layers.iter().any(|layer| {
            layer.name.kind == CodexConfigLayerSource::PROJECT_KIND
                && layer.disabled_reason.is_some()
                && ["profile", "profiles", "model_catalog_json"]
                    .iter()
                    .chain(keys)
                    .any(|key| layer.config.get(*key).is_some())
        })
    })
}

/// What a conversation needs to map the provider's setting to its own model.
pub(crate) struct CodexCompactionRequest<'model> {
    /// The model id.
    pub(crate) model: &'model str,
    /// The chosen larger window, in tokens.
    pub(crate) larger_window: Option<u64>,
    /// The session or provider setting, absent when Codex decides.
    pub(crate) percent: Option<CompactionSetting>,
    /// The conversation's first request, in tokens, when already known.
    pub(crate) fixed_start_tokens: Option<u64>,
    /// The latest usable window Codex reported for the model.
    pub(crate) reported_window: Option<u64>,
}

/// The settings used by the conversation and its context readings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexCompactionSettings {
    /// Codex's own overrides for the folder.
    pub(crate) config: CodexWindowConfig,
    /// The session or provider setting, absent when Codex decides.
    pub(crate) percent: Option<CompactionSetting>,
    /// The conversation's first request, in tokens, when already known.
    pub(crate) fixed_start_tokens: Option<u64>,
    /// The latest usable window Codex reported for the model.
    pub(crate) reported_window: Option<u64>,
    /// The token limit sent in the conversation's config, absent when Codex decides.
    pub(crate) token_limit: Option<u64>,
}

/// The setting on this model and window, and the slider reading for that same setting.
pub(crate) struct CodexCompactionBound {
    /// Only an explicit percent writes a token limit.
    pub(crate) token_limit: Option<u64>,
    /// The bound and its stops in percent.
    pub(crate) reading: SessionCompactionBound,
}

impl CodexCompactionRequest<'_> {
    /// Maps the setting only where one was selected. With no catalog the first usage report
    /// supplies the window.
    pub(crate) async fn resolve(
        self,
        service: &Arc<CodexService>,
        config: CodexWindowConfig,
    ) -> CodexCompactionSettings {
        let mut settings = CodexCompactionSettings {
            config,
            percent: self.percent,
            fixed_start_tokens: self.fixed_start_tokens,
            reported_window: self.reported_window,
            token_limit: None,
        };
        if self.percent.is_some() && settings.can_estimate() {
            let cache = &service.dependencies().model_windows;
            let selection = CatalogSelection::current(service);
            let windows = cache.read(service, selection.as_ref(), None).await;
            let requested = config.requested_window(self.larger_window);
            let measured = cache
                .read_measured_limit(selection.as_ref(), &windows, self.model, requested)
                .await;
            if selection
                .as_ref()
                .is_some_and(|selected| !selected.is_current(service))
            {
                return settings;
            }
            settings.token_limit = settings
                .bound(windows.get(self.model), requested, measured)
                .and_then(|bound| bound.token_limit);
        }
        settings
    }
}

impl CodexWindowConfig {
    /// Keep only overrides that the thread's project trust cannot change.
    pub(crate) fn for_thread(
        mut self,
        layers: Option<&[CodexConfigLayer]>,
        picked_window: bool,
    ) -> Self {
        if !picked_window && project_may_override(layers, &["model_context_window"]) {
            self.model_context_window = None;
            self.await_usage = true;
        }
        if project_may_override(layers, &["model_auto_compact_token_limit"]) {
            self.model_auto_compact_token_limit = None;
            self.limit_unknown = true;
        }
        self
    }

    /// A picked window overrides the provider's configured one.
    pub(crate) fn requested_window(self, larger_window: Option<u64>) -> Option<u64> {
        larger_window.or(self.model_context_window.map(SafeInt::get))
    }
}

impl CodexCompactionSettings {
    fn can_estimate(&self) -> bool {
        !self.config.limit_unknown && (!self.config.await_usage || self.reported_window.is_some())
    }

    /// Maps a setting on the whole window, using Codex's actual usable window when it has
    /// reported one. Both the window and the provider's top stop must be known.
    pub(crate) fn bound(
        &self,
        model: Option<&CodexModelWindow>,
        requested: Option<u64>,
        measured: Option<u64>,
    ) -> Option<CodexCompactionBound> {
        if !self.can_estimate() {
            return None;
        }
        let window = model.copied().unwrap_or(CodexModelWindow {
            context_window: None,
            max_context_window: None,
            auto_compact_token_limit: None,
            usable_percent: CODEX_DEFAULT_USABLE_PERCENT,
        });
        let corrected = self
            .reported_window
            .filter(|reported| window.usable_window(requested) != Some(*reported));
        let whole = match corrected {
            Some(usable) => usable
                .saturating_mul(100)
                .checked_div(window.usable_percent)?,
            None => window.whole_window(requested)?,
        };
        // A measurement belongs only to its own window. The provider's config replaces the
        // corresponding catalog value even where the default was measured.
        let configured = self.config.model_auto_compact_token_limit;
        let default_limit = window.default_compaction_limit(whole, configured);
        let top = match (measured, corrected, configured) {
            (Some(limit), None, None) => limit,
            _ => default_limit,
        };
        let top_stop_percent = Percent::new(share_percent(top, whole))?;
        let bottom_stop_percent = self.fixed_start_tokens.and_then(|tokens| {
            Percent::new(
                (share_percent(tokens, whole) + BOTTOM_STOP_HEADROOM_PERCENT)
                    .ceil()
                    .min(top_stop_percent.get()),
            )
        });
        let mut reading = SessionCompactionBound {
            model_window_tokens: SafeInt::new(whole)?,
            bound_percent: top_stop_percent,
            top_stop_percent,
            bottom_stop_percent,
            session_override: false,
        };
        CompactionSetting::apply(self.percent, &mut reading);
        let token_limit = self.percent.map(|_| {
            let clamped = reading.bound_percent.get();
            if clamped >= top_stop_percent.get() {
                return top;
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "the model window fits a safe integer and the share lies in 0..=100"
            )]
            let tokens = (whole as f64 * clamped / 100.0).round() as u64;
            tokens
        });
        Some(CodexCompactionBound {
            token_limit,
            reading,
        })
    }
}
