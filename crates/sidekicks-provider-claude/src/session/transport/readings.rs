//! What a short control-only Claude Code process reports: the model catalog and context window a
//! catalog read takes, and the command replies, reply-reserve reads and context reads a session's
//! creation-time read takes. Each reply is relayed as Claude Code sent it, and the module that
//! derives a figure from it reads only the members it needs.

use std::path::PathBuf;

use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;

use super::control::ClaudeSettingsReply;

/// Which facts one control-only process needs beside its startup declaration.
pub(crate) enum ClaudeCatalogRead {
    /// Startup permissions or model aliases only.
    Initialize,
    /// The model picker's full catalog and the default model's window.
    Models,
    /// A single generation model's window.
    Window(ProviderToken),
    /// The model, effort and window a draft would use on its first message.
    Draft {
        /// The project root, absent for a chat.
        folder: Option<PathBuf>,
        /// A picked model, absent for Claude Code's own choice.
        model: Option<ProviderToken>,
    },
}

/// Where a control-only process reading a session's figures starts: the session's own folder,
/// environment and model, so the project's and the person's own styles are among those it lists
/// and its context reads describe that model, at the session's endpoint.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeSessionFolderReadRequest {
    /// The distribution where this process and its files live.
    pub(crate) guest: Option<std::sync::Arc<sidekicks_provider::wsl::GuestHome>>,
    /// The process's whole environment.
    pub(crate) spawn_environment: Vec<(String, String)>,
    /// The session's working folder, absolute.
    pub(crate) working_directory: PathBuf,
    /// The model the figures are read for, passed as `--model`.
    pub(crate) model: String,
    /// The account the process runs under, so a token account's process is handed its token.
    pub(crate) provider_account_id: ProviderAccountId,
}

/// The startup declaration and the replies requested by this read.
pub(crate) struct ClaudeModelCatalogReading {
    /// Claude Code's own reason from the process's scrubbed error output.
    pub(crate) sandbox_unavailable_reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// The `initialize` reply.
    pub(crate) initialize: Option<Box<RawValue>>,
    /// The account's complete `list_models` reply when listing models.
    pub(crate) models: Option<Box<RawValue>>,
    /// The `get_context_usage` reply.
    pub(crate) context_usage: Option<Box<RawValue>>,
    /// What took effect in the draft's folder. The settings can hold secrets and stay private.
    pub(crate) settings: Option<ClaudeSettingsReply>,
}

/// One `get_context_usage` reply a control-only process gave with no window key set; `usage` is
/// `None` where Claude Code refused the move to the model or the read.
#[derive(Debug)]
pub(crate) struct ClaudeModelContextRead {
    /// The model the process was started on or moved to; `None` for the account's default.
    pub(crate) requested_model: Option<String>,
    /// The reply.
    pub(crate) usage: Option<Box<RawValue>>,
}

/// What one command typed with no argument printed in a control-only process.
#[derive(Debug)]
pub(crate) struct ClaudeLocalCommandReply {
    /// Whether that process's `initialize` reply lists the command.
    pub(crate) is_listed: bool,
    /// The text of the command's `result`, where it carried one.
    pub(crate) text: Option<String>,
    /// The outcome Claude Code stamped on its reply (`unavailable_headless`, `unknown`, …), as
    /// sent, where it stamped one.
    pub(crate) outcome: Option<String>,
}

/// The two `get_context_usage` replies a reply reserve is derived from, as Claude Code sent them:
/// the first with only the window key set, the second with the maximum-output key added; or the
/// request Claude Code refused on the way, with its words.
#[derive(Debug)]
pub(crate) enum ClaudeReplyReserveReads {
    /// Both reads were answered.
    Read {
        /// The reply with only the window key set.
        window_only: Option<Box<RawValue>>,
        /// The reply with the maximum-output key added.
        with_maximum_output: Option<Box<RawValue>>,
    },
    /// Claude Code refused a request on the way.
    Refused {
        /// Its words.
        detail: String,
    },
}

/// What the control-only process reported about the two local commands Settings offers.
#[derive(Debug)]
pub(crate) struct ClaudeCommandChoicesReading {
    /// Claude Code's merged output style, where configured.
    pub(crate) effective_output_style: Option<String>,
    /// Claude Code's merged advisor, where configured.
    pub(crate) effective_advisor_model: Option<String>,
    /// The build the reading process ran, as its `get_binary_version` reply reports it.
    pub(crate) build_version: DriverCliVersionReport,
    /// The style names the `initialize` reply gave.
    pub(crate) output_style_names: Vec<String>,
    /// What `/output-style` printed.
    pub(crate) output_style: ClaudeLocalCommandReply,
    /// What `/advisor` printed.
    pub(crate) advisor: ClaudeLocalCommandReply,
}

/// Local command replies and the context reads a session takes at creation.
#[derive(Debug)]
pub(crate) struct ClaudeCreationFiguresReading {
    /// What the local commands printed.
    pub(crate) commands: ClaudeCommandChoicesReading,
    /// The reply reserve's two reads.
    pub(crate) reply_reserve_reads: ClaudeReplyReserveReads,
    /// The context reads.
    pub(crate) context_reads: Vec<ClaudeModelContextRead>,
}
