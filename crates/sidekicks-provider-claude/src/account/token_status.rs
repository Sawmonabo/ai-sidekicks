//! Claude Code's status read of a pasted token: a process that keeps nothing, run on a folder the
//! daemon makes for the read over the account's own credential store and handed the token on its
//! pipe, whose `initialize` reply names the token as its sign-in or names none.

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_provider::account::read_folder::run_in_read_folder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;

use crate::account::ClaudeAccountLegs;
use crate::spawn::launch::control_only::probe_claude_sign_in;

/// The data folder's folder of the status reads' own folders, one per read.
const CLAUDE_TOKEN_STATUS_FOLDER: [&str; 2] = ["claude", "token-status"];

/// Reads how Claude Code signs in with `token` on `provider_account_id`'s credential store, in a
/// folder made for the read and removed after it: `OauthToken` where its `initialize` reply names
/// a token source other than `none`, else `None`, whatever API key the environment holds. Fails
/// as the folder cannot be made, the build cannot be resolved, or the process cannot answer.
pub(super) async fn read_claude_token_status(
    legs: &ClaudeAccountLegs,
    provider_account_id: &ProviderAccountId,
    folders: &ProviderAccountFolders,
    token: &SecretString,
) -> Result<Option<ProviderAuthMode>, DriverError> {
    run_in_read_folder(
        &legs.sources.0.data_folder,
        &CLAUDE_TOKEN_STATUS_FOLDER,
        async |folder| {
            let executable = legs
                .sources
                .resolve_build_on_account_store(folder, folders)
                .await?;
            let sources = probe_claude_sign_in(
                &legs.launcher,
                &executable,
                Some(provider_account_id.clone()),
                Some(token.clone()),
            )
            .await?;
            Ok(sources
                .token_source()
                .is_some()
                .then_some(ProviderAuthMode::OauthToken))
        },
    )
    .await
}
