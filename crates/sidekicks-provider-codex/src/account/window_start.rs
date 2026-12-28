//! Codex's smallest turn on an account, with a single ephemeral conversation in its own home on
//! the small model at low effort when offered, in an empty folder, every feature, tool and MCP
//! server off, as the title pass runs its throwaway conversation. It starts the account's closed
//! usage windows; its spend is each request its export to the daemon stated, at that request's
//! own model and tier, or, where it exported none, its printed token count.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::Value;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::command::preferred_guest;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderWindowTurnLegs, WindowScope, WindowTurnAnswer, WindowTurnReceipt, WindowTurnSpend,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::usage_sink::ProviderQuotaWindow;
use sidekicks_provider::usage_delta_accountant::compose_window_turn_spend;

use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::app_server_protocol::ReasoningEffort;
use crate::capabilities::{LOWER_CREDIT_MODEL, RESERVE_MODEL};
use crate::config_read::OPENAI_PROVIDER_ID;
use crate::exec_turn::ExecTurnEnd;
use crate::lifecycle::naming::lockdown::{compose_lockdown_overrides, write_exec_overrides};
use crate::lifecycle::naming::{
    CODEX_SERVER_LIST_DEADLINE, CODEX_SMALL_MODEL, MODEL_KEY, REASONING_EFFORT_KEY,
    list_mcp_server_names,
};
use crate::model_windows::read_catalog_models;
use crate::service::command::child::ScratchFolder;
use crate::service::command::{
    CommandHome, CommandOutput, read_home_model_catalog, run_codex_window_command,
};
use crate::service::home::CodexHomeKind;
use crate::service::supervisor::CodexServiceDependencies;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::session::errors::CodexError;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exec_export::{CodexExecExport, compose_exec_telemetry};
use crate::usage_limit_signal::CODEX_DEFAULT_LIMIT_ID;

mod in_memory;

/// The one line the turn sends.
const CODEX_WINDOW_TURN_LINE: &str = "ok";

/// The `exec` arguments after the config overrides: nothing kept, no repository needed, read-only,
/// the events written as lines, and the one line.
pub(super) const CODEX_WINDOW_TURN_ARGUMENTS: [&str; 7] = [
    "exec",
    "--ephemeral",
    "--skip-git-repo-check",
    "--sandbox",
    "read-only",
    "--json",
    CODEX_WINDOW_TURN_LINE,
];

// The observer drops its read before sampling the receipt, even on a settlement
// timeout. Take one final export snapshot then, or once the child has stopped.
struct WindowUsage<'a> {
    receipt: &'a WindowTurnReceipt,
    export: Option<CodexExecExport>,
    model: &'a str,
    output: CommandOutput,
}

impl Drop for WindowUsage<'_> {
    fn drop(&mut self) {
        let exported = self.export.as_ref().map_or_default(CodexExecExport::take);
        if !exported.is_empty() {
            self.receipt.confirm(WindowTurnAnswer::Spent(
                exported.iter().map(exported_spend).collect(),
            ));
        } else if let Some(end) = self.output.turn() {
            self.receipt.confirm(printed_spend(&end, self.model));
        }
    }
}

// Runs the turn in `folders`' Codex home and no other, and records its spend, or the refusal of a
// turn Codex reported failed. Any response its export to the daemon stated is its spend whatever
// its exit; with none stated, its printed end decides, since a clean exit flushed every record
// that reached the daemon and nothing it prints is counted twice. Fails as the program cannot be
// resolved, the servers cannot be listed, the folder cannot be made, the token cannot be minted,
// the command fails having exported nothing, or it reports no turn's end.
async fn start_codex_window(
    legs: &CodexAccountLegs,
    provider_account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
    auth_mode: Option<ProviderAuthMode>,
    receipt: WindowTurnReceipt,
) -> Result<(), DriverError> {
    if !matches!(
        auth_mode,
        Some(ProviderAuthMode::OauthSubscription | ProviderAuthMode::ApiKey)
    ) {
        return Err(DriverError::Internal(
            "Codex could not verify the window's payer.".into(),
        ));
    }
    let dependencies = &legs.dependencies;
    let admission = dependencies.admit_command(&provider_account_id)?;
    let guest = preferred_guest(
        &dependencies.spawner,
        &dependencies.pool,
        &dependencies.command_search,
        &DESCRIPTOR,
        Some((&provider_account_id, &dependencies.account_registry)),
    )
    .await?;
    if guest.is_some() || auth_mode == Some(ProviderAuthMode::ApiKey) {
        return in_memory::start(
            legs,
            provider_account_id,
            folders,
            guest,
            admission,
            receipt,
        )
        .await;
    }
    let folder = ReadFolder::create(
        &dependencies.data_folder,
        None,
        &[DESCRIPTOR.id, "window-start"],
    )
    .await?;
    let mut home = CommandHome::selected(
        folders,
        CodexHomeKind::Account(provider_account_id.clone()),
        admission,
    );
    home.use_folder(&folder)?;
    let executable = home
        .executable(dependencies, dependencies.guest.as_ref())
        .await?;
    let server_names = list_mcp_server_names(
        dependencies,
        &executable,
        &home,
        receipt
            .deadline()
            .min(tokio::time::Instant::now() + CODEX_SERVER_LIST_DEADLINE),
        None,
    )
    .await?;
    let mut overrides = compose_lockdown_overrides(&server_names);
    // Only the built-in provider uses this account's verified ChatGPT login.
    let dump = read_home_model_catalog(
        dependencies,
        &executable,
        &home,
        None,
        Some(OPENAI_PROVIDER_ID),
    )
    .await?;
    let candidates = read_catalog_models(&dump)?
        .into_iter()
        .filter(|model| model["visibility"] == "list")
        .filter_map(|model| {
            let id = model["slug"].as_str()?;
            let efforts = model["supported_reasoning_levels"].as_array()?;
            let effort = match efforts.first() {
                Some(row) => Some(row["effort"].as_str()?),
                None => None,
            };
            WindowModel::new(id, effort)
        })
        .collect();
    let selected = select_model(dependencies, candidates).await?;
    overrides.extend([
        ("model_provider".to_owned(), Value::from(OPENAI_PROVIDER_ID)),
        (MODEL_KEY.to_owned(), Value::from(selected.id.as_str())),
    ]);
    if let Some(effort) = selected.effort {
        overrides.push((REASONING_EFFORT_KEY.to_owned(), Value::String(effort)));
    }
    let telemetry = compose_exec_telemetry(
        &dependencies.exports,
        &home.target.kind,
        dependencies.telemetry_target.port().map(Arc::as_ref),
        &provider_account_id,
    )
    .map_err(|error| CodexError::Transport {
        detail: "The telemetry token of Codex's window-start turn could not be minted.".to_owned(),
        cause: Some(Box::new(error)),
    })?;
    let mut arguments = telemetry.exec_switches(&home.target.kind);
    arguments.extend(write_exec_overrides(overrides));
    arguments.extend(CODEX_WINDOW_TURN_ARGUMENTS.map(str::to_owned));
    let mut launch = compose_codex_native_launch(&dependencies.data_folder, &executable, arguments)
        .await?
        .launch;
    launch.check = home.check;
    launch.working_folder = folder.path().to_owned();
    let export = telemetry.launched(&mut launch.environment);
    let mut scratch = ScratchFolder::new(folder);
    let mut usage = WindowUsage {
        receipt: &receipt,
        export,
        model: &selected.id,
        output: CommandOutput::default(),
    };
    let ran = run_codex_window_command(
        &dependencies.spawner,
        launch,
        &receipt,
        &mut scratch,
        &mut usage.output,
    )
    .await;
    drop(usage);
    if let Some(folder) = scratch.take_if_vacant() {
        folder.remove().await;
    }
    if let Err(error) = ran {
        if !matches!(receipt.answer(), Some(WindowTurnAnswer::Spent(_))) {
            return Err(CodexError::Transport {
                detail: "Codex's window-start turn did not run.".to_owned(),
                cause: Some(Box::new(error)),
            }
            .into());
        }
        tracing::warn!("the window-start command failed after reporting usage");
    }
    if receipt.answer().is_none() {
        return Err(CodexError::Transport {
            detail: "Codex's window-start turn reported no end.".to_owned(),
            cause: None,
        }
        .into());
    }
    Ok(())
}

fn printed_spend(printed: &ExecTurnEnd, model: &str) -> WindowTurnAnswer {
    match printed {
        // No event states the tier, so the turn is at the standard one.
        ExecTurnEnd::Completed { counts, .. } => {
            let model_id = FreeFormText::new(model.to_owned()).ok();
            let spend =
                compose_window_turn_spend(DESCRIPTOR.provider_id(), model_id, None, *counts);
            WindowTurnAnswer::Spent(vec![spend])
        }
        ExecTurnEnd::Failed => WindowTurnAnswer::Refused,
    }
}

// Both catalog transports select from visible request models. Reserve requires
// separate eligibility and normalModelSlug describes its presentation only.
#[derive(Clone)]
struct WindowModel {
    id: String,
    effort: Option<String>,
}

impl WindowModel {
    fn new(id: &str, effort: Option<&str>) -> Option<Self> {
        if id == RESERVE_MODEL {
            return None;
        }
        let effort = match effort {
            Some(name) => {
                name.parse::<ReasoningEffort>().ok()?;
                Some(name.to_owned())
            }
            None => None,
        };
        Some(Self {
            id: ProviderToken::new(id.to_owned()).ok()?.into_string(),
            effort,
        })
    }
}

// Use comparable standard rates where available. Without a price, require
// a listed model known to be Codex's lower-credit choice or its predecessor.
async fn select_model(
    dependencies: &CodexServiceDependencies,
    candidates: Vec<WindowModel>,
) -> Result<WindowModel, DriverError> {
    let mut selected = None;
    if let Some(prices) = dependencies.price_list.port() {
        let ids: Vec<_> = candidates.iter().map(|model| model.id.as_str()).collect();
        prices.mark_in_use(&ids).await;
        selected = prices.table().lowest_price(&candidates, |model| &model.id);
    }
    selected
        .or_else(|| {
            [LOWER_CREDIT_MODEL, CODEX_SMALL_MODEL]
                .into_iter()
                .find_map(|id| candidates.iter().find(|model| model.id == id))
        })
        .cloned()
        .ok_or_else(|| {
            DriverError::Internal("Codex did not offer a low-cost model for this window.".into())
        })
}

impl ProviderWindowTurnLegs for CodexAccountLegs {
    fn window_scope(&self, auth: Option<ProviderAuthMode>, limit_id: &str) -> Option<WindowScope> {
        (auth == Some(ProviderAuthMode::OauthSubscription) && limit_id == CODEX_DEFAULT_LIMIT_ID)
            .then_some(WindowScope::Account)
    }

    fn start_window(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        auth_mode: Option<ProviderAuthMode>,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'_, Result<Vec<ProviderQuotaWindow>, DriverError>> {
        start_codex_window(self, provider_account_id, folders, auth_mode, receipt)
            .map(|result| result.map(|()| Vec::new()))
            .boxed()
    }
}

fn exported_spend(response: &CodexCompletedResponse) -> WindowTurnSpend {
    compose_window_turn_spend(
        DESCRIPTOR.provider_id(),
        Some(response.model_id.clone()),
        response.service_tier.clone(),
        response.counts,
    )
}

#[cfg(test)]
mod tests;
