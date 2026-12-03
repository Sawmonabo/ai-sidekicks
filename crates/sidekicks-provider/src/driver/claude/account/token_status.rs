//! Claude Code's status read of a pasted token: a process that keeps nothing, run on a folder the
//! daemon makes for the read over the account's own credential store and handed the token on its
//! pipe, whose `initialize` reply names the token as its sign-in or names none.

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};

use crate::account::read_folder::run_in_read_folder;
use crate::driver::ProviderAccountFolders;
use crate::driver::claude::account::ClaudeAccountLegs;
use crate::driver::claude::spawn::environment::{ClaudeAccountFolders, ClaudeProcessHome};
use crate::driver::claude::spawn::launch::control_only::probe_claude_sign_in;
use crate::driver::contract::error::DriverError;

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
            let folders = ClaudeAccountFolders::from(folders);
            let executable = legs
                .sources
                .resolve_build_on(
                    ClaudeProcessHome::AccountStore {
                        folder,
                        credential_store_folder: &folders.credential_store_folder,
                    },
                    &[],
                )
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
