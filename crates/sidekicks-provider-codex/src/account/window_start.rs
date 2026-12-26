//! Codex's smallest turn on an account, with a single ephemeral conversation in its own home on
//! the small model at low effort when offered, in an empty folder, every feature, tool and MCP
//! server off, as the title pass runs its throwaway conversation. It starts the account's closed
//! usage windows; its spend is each request its export to the daemon stated, at that request's
//! own model and tier, or, where it exported none, its printed token count.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::Value;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::command::preferred_guest;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderWindowTurnLegs, WindowTurnAnswer, WindowTurnReceipt, WindowTurnSpend,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::usage_delta_accountant::compose_window_turn_spend;

use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::exec_turn::ExecTurnEnd;
use crate::lifecycle::naming::lockdown::{compose_lockdown_overrides, write_exec_overrides};
use crate::lifecycle::naming::{
    CODEX_SERVER_LIST_DEADLINE, CODEX_SMALL_MODEL, CODEX_SMALL_MODEL_EFFORT, MODEL_KEY,
    REASONING_EFFORT_KEY, list_mcp_server_names,
};
use crate::model_windows::read_catalog_models;
use crate::service::command::child::ScratchFolder;
use crate::service::command::{
    CommandHome, CommandOutput, read_home_model_catalog, run_codex_window_command,
};
use crate::service::home::CodexHomeKind;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::session::errors::CodexError;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exec_export::{CodexExecExport, compose_exec_telemetry};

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
    offered: bool,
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
            self.receipt.confirm(printed_spend(end, self.offered));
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
    let small_model = [
        (MODEL_KEY, CODEX_SMALL_MODEL),
        (REASONING_EFFORT_KEY, CODEX_SMALL_MODEL_EFFORT),
    ];
    let offered = match read_home_model_catalog(dependencies, &executable, &home, None).await {
        Ok(dump) => match read_catalog_models(&dump) {
            Ok(models) => models
                .iter()
                .any(|model| model["slug"] == CODEX_SMALL_MODEL),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex's catalog is unreadable, using its default for the window start"
                );
                false
            }
        },
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "Codex's catalog is unavailable, using its default for the window start"
            );
            false
        }
    };
    if offered {
        overrides.extend(
            small_model.map(|(key, value)| (key.to_owned(), Value::String(value.to_owned()))),
        );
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
    receipt.begin_turn()?;
    let mut usage = WindowUsage {
        receipt: &receipt,
        export,
        offered,
        output: CommandOutput::default(),
    };
    let ran = run_codex_window_command(
        &dependencies.spawner,
        launch,
        receipt.deadline(),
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

fn printed_spend(printed: ExecTurnEnd, offered: bool) -> WindowTurnAnswer {
    match printed {
        // No event states the tier, so the turn is at the standard one.
        ExecTurnEnd::Completed { counts, .. } => {
            let model_id = offered.then(|| {
                FreeFormText::new(CODEX_SMALL_MODEL.to_owned())
                    .expect("the small model id fits the usage row")
            });
            let spend = compose_window_turn_spend(DESCRIPTOR.provider_id(), model_id, None, counts);
            WindowTurnAnswer::Spent(vec![spend])
        }
        ExecTurnEnd::Failed => WindowTurnAnswer::Refused,
    }
}

impl ProviderWindowTurnLegs for CodexAccountLegs {
    fn start_window(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        auth_mode: Option<ProviderAuthMode>,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        start_codex_window(self, provider_account_id, folders, auth_mode, receipt).boxed()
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
