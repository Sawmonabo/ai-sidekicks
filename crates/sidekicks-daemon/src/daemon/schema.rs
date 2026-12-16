//! The daemon's whole schema: every part its one database file holds, in the order they are
//! created.

use sidekicks_store::database::schema::SchemaParts;

/// The daemon's whole schema: the approvals', the workflows', the plans', the attention, the
/// checkpoint tables, the sessions' limits, the agents' and the agent tree's lists, the sessions'
/// messaging, the saved agents, the agent verbs' handles, then the shared-ports table.
pub fn schema_parts() -> SchemaParts {
    sidekicks_approval::schema::schema_parts()
        .with_parts(sidekicks_workflow::schema::schema_parts())
        .with_parts(sidekicks_artifact::plans::schema::schema_parts())
        .with_parts(sidekicks_session::attention::schema::schema_parts())
        .with_parts(sidekicks_session::checkpoints::schema::schema_parts())
        .with_parts(sidekicks_session::budget::schema::schema_parts())
        .with_parts(sidekicks_session::tool_server_switch_offs::schema_parts())
        .with_parts(sidekicks_session::agents::schema::schema_parts())
        .with_parts(sidekicks_session::agent_tree::schema::schema_parts())
        .with_parts(sidekicks_session::messaging::schema::schema_parts())
        .with_parts(sidekicks_agent::definition::schema::schema_parts())
        .with_part(sidekicks_provider::cloud::projection::schema_part())
        .with_parts(sidekicks_agent::skill::schema::schema_parts())
        .with_part(crate::agent_tools::bridge::schema::schema_part())
        .with_part(crate::daemon::wsl::store::schema_part())
        .with_parts(sidekicks_browser::pages::schema::schema_parts())
        .with_part(crate::remote::shared_ports::schema::schema_part())
}
