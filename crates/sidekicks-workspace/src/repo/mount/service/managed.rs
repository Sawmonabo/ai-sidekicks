//! A new chat holds its folder immediately. A transfer reserves a separate
//! mount until the workspace and history transaction activates its hold.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::{OptionalExtension, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, place_value, text_binding,
};

use super::{RepoMountService, RepoMountServiceError, new_repo_mount_id, stored_path};
use crate::repo::errors::RepoRefusal;
use crate::schema::MountOrigin;

// A chat's managed mount; the daemon chose its folder, so it carries no identity anchor.
static INSERT_MANAGED_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO repo_mounts (
    id, machine_id, local_path, canonical_root, place, vcs_type, origin, managed_session_id,
    lineage_id, state, attached_at, updated_at
  ) VALUES (
    @id, @machine_id, @canonical_root, @canonical_root, @place, '{}', '{}', @managed_session_id,
    @id, '{}', @now, @now
  )",
        <&'static str>::from(VcsType::Git),
        <&'static str>::from(MountOrigin::Managed),
        <&'static str>::from(RepoMountState::Attached),
    )
});

// The founding chat's hold on its managed mount, written in the mount's own insert.
const INSERT_FOUNDING_HOLD_SQL: &str =
    "INSERT INTO managed_folder_holds (repo_mount_id, session_id, state)
    VALUES (@id, @session_id, @state)";

impl RepoMountService {
    /// Registers a chat's workspace folder `canonical_root` in `place` as its managed mount, with
    /// the chat's hold in the same write before creation. A transfer supplies
    /// its reserved mount id. A second registration of either root fails.
    pub(crate) async fn attach_managed(
        &self,
        session_id: SessionId,
        canonical_root: &Path,
        place: Option<&Place>,
        reservation: Option<RepoMountId>,
    ) -> Result<RepoMountId, RepoMountServiceError> {
        let repo_mount_id = reservation.unwrap_or_else(new_repo_mount_id);
        let folder = reservation.map_or_else(|| session_id.to_string(), |id| id.to_string());
        let mount = WriteStatement {
            sql: Cow::Borrowed(INSERT_MANAGED_MOUNT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", repo_mount_id.text().as_str()),
                text_binding("@machine_id", self.machine_id.as_str()),
                text_binding("@canonical_root", &stored_path(canonical_root)),
                (Cow::Borrowed("@place"), place_value(place)),
                text_binding("@managed_session_id", &folder),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: None,
        };
        let founding_hold = WriteStatement {
            sql: Cow::Borrowed(INSERT_FOUNDING_HOLD_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", repo_mount_id.text().as_str()),
                text_binding("@session_id", session_id.text().as_str()),
                text_binding(
                    "@state",
                    if reservation.is_some() {
                        "reserved"
                    } else {
                        "current"
                    },
                ),
            ]),
            expected_row_count: Some(1),
        };
        if let Err(error) = self.writer.write(vec![mount, founding_hold]).await {
            return Err(self
                .refusal_of_insert(error, canonical_root, None, place, 0)
                .await);
        }
        Ok(repo_mount_id)
    }

    /// Distinguish an interruption before registration from a changed or activated mount.
    pub(crate) async fn reserved_chat(
        &self,
        session: SessionId,
        mount: RepoMountId,
        root: &Path,
        place: Option<&Place>,
    ) -> Result<bool, RepoMountServiceError> {
        let place = place_value(place);
        let root = stored_path(root);
        let machine = self.machine_id.as_str().to_owned();
        self.reads
            .read(ReadLength::Short, move |db| {
                let registered = db.query_row(
                "SELECT machine_id = @machine AND canonical_root = @root AND local_path = @root
                  AND place IS @place AND managed_session_id = id AND state = @attached
                  AND EXISTS (SELECT 1 FROM managed_folder_holds WHERE repo_mount_id = @mount
                              AND session_id = @session AND state = 'reserved')
                   FROM repo_mounts WHERE id = @mount",
                named_params! {
                    "@mount": mount.text().as_str(), "@machine": machine, "@root": root,
                    "@session": session.text().as_str(), "@place": place,
                    "@attached": <&'static str>::from(RepoMountState::Attached),
                }, |row| row.get::<_, bool>(0),
            ).optional()?;
                match registered {
                    Some(false) => Err(RepoRefusal::MountManaged {
                        repo_mount_id: mount,
                    }
                    .into()),
                    _ => Ok(registered.is_some()),
                }
            })
            .await
    }

    /// Release only an unpublished reservation after verified file rollback.
    pub(crate) async fn release_reserved_chat(
        &self,
        session: SessionId,
        mount: RepoMountId,
    ) -> Result<(), RepoMountServiceError> {
        self.writer
            .write(vec![
                WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM managed_folder_holds WHERE repo_mount_id = @mount
                                    AND session_id = @session AND state = 'reserved'",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@session", session.text().as_str()),
                        text_binding("@mount", mount.text().as_str()),
                    ]),
                    expected_row_count: Some(1),
                },
                WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM repo_mounts WHERE id = @mount AND managed_session_id = id",
                    ),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@mount",
                        mount.text().as_str(),
                    )]),
                    expected_row_count: Some(1),
                },
            ])
            .await?;
        Ok(())
    }
}
