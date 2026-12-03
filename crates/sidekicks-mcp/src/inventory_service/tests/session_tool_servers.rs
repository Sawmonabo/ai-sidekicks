use futures::FutureExt as _;
use futures::future::ready;
use rusqlite::params;
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_workspace::project::records::AttachedProjectRoot;
use std::sync::Arc;

use super::{open_inventory, reading_of};
use crate::binding::resolver::attached_root_path;
use crate::binding::session_tool_servers::McpSessionToolServers;

/// After a fill, with no list asked, a server only account B's config file switches off at a root
/// stays out of every session there, one on account A among them: the fill names each stored
/// account for its config file and asks none for its servers. Killed by a fill that names no
/// account (the server joins the session) and by one that asks the accounts' servers.
#[tokio::test]
async fn after_a_fill_a_server_only_one_accounts_file_switches_off_stays_out_of_the_session() {
    let root = AttachedProjectRoot {
        project_id: ProjectId::new(&mint_uuid_v7().to_string()).expect("a project id"),
        repo_mount_id: RepoMountId::new(&mint_uuid_v7().to_string()).expect("a mount id"),
        canonical_root: "/projects/app".into(),
        place: None,
    };
    let switched_off_in = McpOverrideOrigin::Placed(attached_root_path(&root).expect("a path"));
    let inventory = open_inventory(Box::new(move |provider, request| {
        assert!(
            request.provider_account_ids.is_empty(),
            "a fill asks no servers"
        );
        let mut reading = reading_of(&provider, &request);
        let account_ids = &request.config_file_account_ids;
        if account_ids
            .iter()
            .any(|account| account.as_str() == "account-b")
        {
            reading.declarations[0].disabled_in = vec![switched_off_in.clone()];
        }
        ready(Ok(reading)).boxed()
    }))
    .await;
    inventory
        .database
        .reader()
        .execute(
            "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
               billing_mode, created_at, updated_at)
             VALUES ('account-a', ?1, '/accounts/a', 'unknown', '2026-10-01T00:00:00Z',
               '2026-10-01T00:00:00Z'), ('account-b', ?1, '/accounts/b', 'unknown',
               '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z')",
            params![inventory.provider.as_str()],
        )
        .expect("the accounts are stored");

    inventory.service.fill_attribution().await;
    let composer = McpSessionToolServers::new(
        Arc::clone(&inventory.attribution),
        inventory.service.sources.store.clone(),
    );
    let composed = composer.compose(&inventory.provider, Some(&root)).await;

    assert_eq!(composed.expect("the session's set composes"), Vec::new());
}
