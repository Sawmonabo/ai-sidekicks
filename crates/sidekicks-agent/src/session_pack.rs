//! Shared names in the session pack. A provider's own names stay bare and each plugin gets
//! its own namespace, so an imported skill never shadows a provider's command.

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{optional_text_column, place_column};
use sidekicks_workspace::project::records::session_project_sql;
use sidekicks_workspace::wsl::distribution_place;

/// The project and distribution limiting the session's skills and helpers.
pub(crate) async fn session_scope(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<(Option<ProjectId>, Option<WslPlace>), Box<dyn std::error::Error + Send + Sync>> {
    pool.read(ReadLength::Short, move |reader| {
        let query = format!(
            "SELECT {}, s.place FROM sessions s WHERE s.id = ?1",
            session_project_sql("s.id")
        );
        Ok(reader.query_row(&query, [session_id.to_string()], |row| {
            let project = optional_text_column(row, 0, |text| ProjectId::new(&text))?;
            let place = distribution_place(place_column(row, 1)?.as_ref()).cloned();
            Ok((project, place))
        })?)
    })
    .await
}

/// The namespace shared by the app's own agents and skills.
pub const OWN_PLUGIN: &str = "sidekicks";

/// The name a provider reports after loading a plugin member.
pub fn packed_name(plugin: &str, name: &str) -> String {
    format!("{plugin}:{name}")
}
