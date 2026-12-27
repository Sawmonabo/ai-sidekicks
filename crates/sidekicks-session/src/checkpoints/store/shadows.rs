//! The shadow rows of files over 10 MiB, which are never hashed: each shadow's clone or why none
//! was kept with the facts a later capture compares, the shadows an open window's before-capture
//! stood on, the retired shadows nothing uses any more, the session's own folders on other volumes,
//! and removals a purge or unpublished fork still owes. Each write is a statement for the
//! caller's own write; the clones' bytes sit on disk, never in a row.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use rusqlite::types::{Type, Value as SqlValue};
use rusqlite::{Connection, OptionalExtension as _, Row, Transaction, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::{IdError, UuidText, UuidTextForm, mint_uuid_v7};
use sidekicks_platforms::{EntryIdentity, FileFacts, PathRules, VolumeId};
use sidekicks_store::database::damage::read_local_removals;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column, unsigned_integer_column,
};

use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::store::CommandWindowId;

// The path's earlier current shadow, if any, is retired in the same write first.
const INSERT_CURRENT_SHADOW_SQL: &str = "INSERT INTO checkpoint_shadows
  (shadow_id, session_id, path, clone_path, volume_id, not_kept_reason, identity, size,
   link_count, modified, changed, taken_at, time_precision, is_current)
  VALUES (@shadowId, @sessionId, @path, @clonePath, @volumeId, @notKeptReason, @identity, @size,
          @linkCount, @modified, @changed, @takenAt, @timePrecision, 1)";

const RETIRE_CURRENT_SHADOW_SQL: &str = "UPDATE checkpoint_shadows SET is_current = 0
  WHERE session_id = @sessionId AND path = @path AND is_current = 1";

const RETIRE_WINDOW_SHADOWS_SQL: &str = "UPDATE checkpoint_shadows SET is_current = 0
  WHERE session_id = @sessionId AND is_current = 1
    AND shadow_id IN (SELECT shadow_id FROM checkpoint_window_shadows WHERE window_id = @windowId)";

/// The condition a shadow row, named `shadows`, meets while it is retired, linked to no window and
/// named by no version.
macro_rules! unused_shadow {
    () => {
        "shadows.is_current = 0
   AND NOT EXISTS (SELECT 1 FROM checkpoint_window_shadows AS links
                    WHERE links.shadow_id = shadows.shadow_id)
   AND NOT EXISTS (SELECT 1 FROM checkpoint_versions AS versions
                    WHERE versions.shadow_id = shadows.shadow_id)
   AND NOT EXISTS (SELECT 1 FROM session_restores AS pending,
                           json_each(pending.files_plan, '$.plan.shadows') AS held
                    WHERE pending.session_id = shadows.session_id AND pending.files_plan IS NOT NULL
                      AND held.key = shadows.shadow_id)"
    };
}

// The guard sits in the statement itself, so a shadow that became used is refused, never deleted.
const DELETE_UNUSED_SHADOW_SQL: &str = concat!(
    "DELETE FROM checkpoint_shadows AS shadows WHERE shadows.shadow_id = @shadowId AND ",
    unused_shadow!()
);

const LINK_WINDOW_SHADOW_SQL: &str =
    "INSERT INTO checkpoint_window_shadows (window_id, shadow_id) VALUES (@windowId, @shadowId)";

const UNLINK_WINDOW_SHADOWS_SQL: &str =
    "DELETE FROM checkpoint_window_shadows WHERE window_id = @windowId";

// A retry keeps the first registration's id. A different disk at the same
// path must not inherit the old disk's registration or displace it.
const INSERT_VOLUME_FOLDER_SQL: &str =
    "INSERT INTO checkpoint_volume_folders (session_id, folder_id, folder, volume_id)
  VALUES (@sessionId, @folderId, @folder, @volumeId)
  ON CONFLICT (session_id, folder) DO UPDATE SET volume_id = excluded.volume_id
    WHERE checkpoint_volume_folders.volume_id = excluded.volume_id";

const INSERT_OWED_FOLDER_SQL: &str =
    "INSERT INTO checkpoint_owed_folders (folder, volume_id, place, session_id, folder_id)
     VALUES (@folder, @volumeId, @place, @sessionId, @folderId)";

const DELETE_OWED_FOLDER_SQL: &str = "DELETE FROM checkpoint_owed_folders
      WHERE folder = @folder AND place IS @place
        AND session_id = @sessionId AND volume_id = @volumeId AND folder_id = @folderId";

/// A select of the shadow columns [`shadow_of`] reads, in its order, with `$tail` joined on.
macro_rules! select_shadows {
    ($($tail:tt)+) => {
        concat!(
            "SELECT shadows.shadow_id, shadows.session_id, shadows.path, shadows.clone_path,
       shadows.volume_id, shadows.not_kept_reason, shadows.identity, shadows.size,
       shadows.link_count, shadows.modified, shadows.changed, shadows.taken_at,
       shadows.time_precision
  FROM checkpoint_shadows AS shadows ",
            $($tail)+
        )
    };
}

const CURRENT_SHADOWS_SQL: &str = select_shadows!(
    "WHERE shadows.session_id = @sessionId AND shadows.is_current = 1 ORDER BY shadows.path"
);

const WINDOW_SHADOWS_SQL: &str = select_shadows!(
    "JOIN checkpoint_window_shadows AS links ON links.shadow_id = shadows.shadow_id
 WHERE links.window_id = @windowId
 ORDER BY shadows.path"
);

const UNUSED_SHADOWS_SQL: &str = select_shadows!(
    "WHERE shadows.session_id = @sessionId AND ",
    unused_shadow!(),
    " ORDER BY shadows.path"
);

// A session marked for its purge is left to the purge, which removes its clones' folder whole.
static SESSIONS_WITH_UNUSED_SHADOWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT shadows.session_id FROM checkpoint_shadows AS shadows
 WHERE {}
   AND NOT EXISTS (SELECT 1 FROM sessions
                    WHERE sessions.id = shadows.session_id AND sessions.state = '{}')
 ORDER BY shadows.session_id",
        unused_shadow!(),
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

const CLONED_SHADOW_IDS_SQL: &str = "SELECT shadow_id FROM checkpoint_shadows
  WHERE session_id = @sessionId AND clone_path IS NOT NULL";

const VOLUME_FOLDERS_SQL: &str =
    "SELECT volumes.folder, volumes.volume_id, sessions.place, volumes.session_id, volumes.folder_id
  FROM checkpoint_volume_folders AS volumes LEFT JOIN sessions ON sessions.id = volumes.session_id
  WHERE volumes.session_id = @sessionId ORDER BY volumes.folder";

const EVERY_VOLUME_FOLDER_SQL: &str =
    "SELECT volumes.folder, volumes.volume_id, sessions.place, volumes.session_id, volumes.folder_id
  FROM checkpoint_volume_folders AS volumes LEFT JOIN sessions ON sessions.id = volumes.session_id
  ORDER BY volumes.session_id, volumes.folder";

const OWED_FOLDERS_SQL: &str = "SELECT folder, volume_id, place, session_id, folder_id
       FROM checkpoint_owed_folders WHERE capture_identity IS NULL ORDER BY folder";

/// An owed folder can outlive a purge or precede a fork. Live ownership
/// always wins, including when an older backup brings a session back.
pub(in crate::checkpoints) const UNOWNED: &str =
    "NOT EXISTS (SELECT 1 FROM sessions WHERE id = owed.session_id)
 AND NOT EXISTS (SELECT 1 FROM checkpoint_volume_folders WHERE session_id = owed.session_id)
 AND NOT EXISTS (SELECT 1 FROM session_checkpoints WHERE session_id = owed.session_id)";

/// The daemon-minted id of one shadow, which its row, the versions and windows naming it, and its
/// clone's file name carry.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShadowId(UuidTextForm);

impl ShadowId {
    /// A fresh shadow id.
    pub fn mint() -> Self {
        Self(UuidTextForm::from(mint_uuid_v7()))
    }

    /// Its lowercase UUID text, as the rows keep it and its clone is named.
    pub fn text(&self) -> UuidText {
        self.0.text()
    }

    /// Reads a stored shadow id back; refuses anything but the UUID text form.
    pub(super) fn parse(text: &str) -> Result<Self, IdError> {
        UuidTextForm::new(text).map(Self)
    }
}

/// What a shadow kept of its file: a clone, or why none was kept.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum ShadowContent {
    /// A copy-on-write clone of the file.
    Cloned {
        /// Where the clone sits.
        clone_path: FilesystemPath,
        /// The volume holding the clone when it sits outside the capture folder, `None` inside it.
        volume_id: Option<VolumeId>,
    },
    /// No clone was kept, for `reason`.
    NotKept {
        /// Why no clone was kept.
        reason: NotKeptReason,
    },
}

/// One shadow of a file over 10 MiB, taken at a capture: what it kept and the facts a later
/// capture compares to tell whether the file changed.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Shadow {
    /// The shadow.
    pub shadow_id: ShadowId,
    /// The session whose capture took it.
    pub session_id: SessionId,
    /// The file: the checkout's real path joined with its listed path.
    pub path: FilesystemPath,
    /// Its clone, or why none was kept.
    pub content: ShadowContent,
    /// The file's facts at the capture, `None` when their read failed. Its times are stored in
    /// nanoseconds since the epoch, saturating at `i64`'s range.
    pub facts: Option<FileFacts>,
    /// The capture's clock when it was taken, stored in nanoseconds, saturating at `i64`'s range.
    pub taken_at: jiff::Timestamp,
    /// The folder's time precision, which tells a time too close to `taken_at` to trust; stored in
    /// nanoseconds, saturating at `i64::MAX`.
    pub time_precision: Duration,
}

/// The durable identity of one clone folder, independent of its current path.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VolumeFolderId(UuidTextForm);

impl VolumeFolderId {
    /// Mint an identity when proposing a new registration.
    pub fn mint() -> Self {
        Self(UuidTextForm::from(mint_uuid_v7()))
    }

    /// The canonical text used by the store and the backup mirror.
    pub fn text(self) -> UuidText {
        self.0.text()
    }
}

/// The session's own folder on a volume other than its capture folder's, which holds its clones
/// there.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VolumeFolder {
    /// The registration that owns this folder's mirror and restored copies.
    pub folder_id: VolumeFolderId,
    /// The recorded owner survives a purge even when the volume is disconnected.
    pub session_id: SessionId,
    /// The session's place, kept even after the session itself has been purged.
    pub place: Option<Place>,
    /// The volume.
    pub volume_id: VolumeId,
    /// The folder, `<user folder>/<session id>`.
    pub folder: FilesystemPath,
}

/// The row of `shadow`, its path's current shadow in its session. Refused by SQLite when the
/// path already holds a current shadow there, so the write retires that one first.
pub fn insert_current_shadow_statement(shadow: &Shadow) -> WriteStatement {
    let (clone_path, volume_id, not_kept_reason) = match &shadow.content {
        ShadowContent::Cloned {
            clone_path,
            volume_id,
        } => (
            Some(clone_path.as_str()),
            volume_id.as_ref().map(ToString::to_string),
            None,
        ),
        ShadowContent::NotKept { reason } => (None, None, Some(<&'static str>::from(*reason))),
    };
    let facts = shadow.facts.as_ref();
    let identity = facts.map(|facts| facts.identity.to_string());
    WriteStatement {
        sql: Cow::Borrowed(INSERT_CURRENT_SHADOW_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@shadowId", shadow.shadow_id.text().as_str()),
            text_binding("@sessionId", shadow.session_id.text().as_str()),
            text_binding("@path", shadow.path.as_str()),
            nullable_text_binding("@clonePath", clone_path),
            nullable_text_binding("@volumeId", volume_id.as_deref()),
            nullable_text_binding("@notKeptReason", not_kept_reason),
            nullable_text_binding("@identity", identity.as_deref()),
            integer_binding("@size", facts.map(|facts| saturating(facts.size))),
            integer_binding(
                "@linkCount",
                facts.map(|facts| saturating(facts.link_count)),
            ),
            integer_binding("@modified", facts.map(|facts| saturating(facts.modified))),
            integer_binding("@changed", facts.map(|facts| saturating(facts.changed))),
            integer_binding(
                "@takenAt",
                Some(saturating(shadow.taken_at.as_nanosecond())),
            ),
            integer_binding(
                "@timePrecision",
                Some(saturating(shadow.time_precision.as_nanos())),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The retire of `session_id`'s current shadow of `path`, which stays while a window or a version
/// names it. Refused when the path holds no current shadow in that session, since its caller reads
/// the current shadows first.
pub fn retire_current_shadow_statement(
    session_id: SessionId,
    path: &FilesystemPath,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RETIRE_CURRENT_SHADOW_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@path", path.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// A failed scan or abandoned window may leave temporary closing clones. Retire only
/// the linked IDs in this session, preserving any newer shadow of the same path.
pub(in crate::checkpoints) fn retire_window_shadows_statement(
    session_id: SessionId,
    window_id: CommandWindowId,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RETIRE_WINDOW_SHADOWS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@windowId", window_id.text().as_str()),
        ]),
        expected_row_count: None,
    }
}

/// The delete of the row of `shadow_id` while it is retired, linked to no window and named by no
/// version; refused otherwise, as when the shadow became used since it was read.
pub fn delete_unused_shadow_statement(shadow_id: ShadowId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_UNUSED_SHADOW_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@shadowId",
            shadow_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// Retain an opening shadow or a verified closing clone. SQLite refuses a
/// missing window or shadow, or an existing link.
pub fn link_window_shadow_statement(
    window_id: CommandWindowId,
    shadow_id: ShadowId,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(LINK_WINDOW_SHADOW_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@windowId", window_id.text().as_str()),
            text_binding("@shadowId", shadow_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The removal of every link of `window_id` to a shadow, as the window closes; writes nothing for
/// a window that linked none.
pub fn unlink_window_shadows_statement(window_id: CommandWindowId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UNLINK_WINDOW_SHADOWS_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@windowId",
            window_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

/// Commit before using this folder. A conflicting volume refuses the write.
pub fn insert_volume_folder_statement(folder: &VolumeFolder) -> WriteStatement {
    let volume_id = folder.volume_id.to_string();
    WriteStatement {
        sql: Cow::Borrowed(INSERT_VOLUME_FOLDER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@folderId", folder.folder_id.text().as_str()),
            text_binding("@sessionId", folder.session_id.text().as_str()),
            text_binding("@folder", folder.folder.as_str()),
            text_binding("@volumeId", &volume_id),
        ]),
        expected_row_count: Some(1),
    }
}

/// Register an external volume before a fork uses it or while purging its
/// session. An existing obligation prevents another owner taking its place.
pub fn insert_owed_folder_statement(folder: &VolumeFolder) -> WriteStatement {
    let volume_id = folder.volume_id.to_string();
    WriteStatement {
        sql: Cow::Borrowed(INSERT_OWED_FOLDER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@folderId", folder.folder_id.text().as_str()),
            text_binding("@sessionId", folder.session_id.text().as_str()),
            text_binding("@folder", folder.folder.as_str()),
            text_binding("@volumeId", &volume_id),
            (Cow::Borrowed("@place"), place_value(folder.place.as_ref())),
        ]),
        expected_row_count: Some(1),
    }
}

/// The delete of the owed row of `folder`, once the folder is gone; writes nothing for a folder
/// owed by no row.
pub fn delete_owed_folder_statement(folder: &VolumeFolder) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_OWED_FOLDER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@folderId", folder.folder_id.text().as_str()),
            text_binding("@sessionId", folder.session_id.text().as_str()),
            text_binding("@volumeId", &folder.volume_id.to_string()),
            text_binding("@folder", folder.folder.as_str()),
            (Cow::Borrowed("@place"), place_value(folder.place.as_ref())),
        ]),
        expected_row_count: None,
    }
}

/// `session_id`'s current shadows, by path. Fails as SQLite does, or when a stored column does not
/// read.
pub fn current_shadows(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<Shadow>> {
    connection
        .prepare_cached(CURRENT_SHADOWS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            shadow_of,
        )?
        .collect()
}

/// The copy a version refers to, even after the next capture retired the shadow.
pub(in crate::checkpoints) fn read_shadow(
    connection: &Connection,
    session_id: SessionId,
    shadow_id: ShadowId,
) -> rusqlite::Result<Shadow> {
    connection
        .prepare_cached(select_shadows!(
            "WHERE shadows.session_id = @sessionId AND shadows.shadow_id = @shadowId"
        ))?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@shadowId": shadow_id.text().as_str(),
            },
            shadow_of,
        )
}

/// The shadows retained by `window_id`, current or retired since, by path. Fails as
/// SQLite does, or when a stored column does not read.
pub fn window_shadows(
    connection: &Connection,
    window_id: CommandWindowId,
) -> rusqlite::Result<Vec<Shadow>> {
    connection
        .prepare_cached(WINDOW_SHADOWS_SQL)?
        .query_map(
            named_params! { "@windowId": window_id.text().as_str() },
            shadow_of,
        )?
        .collect()
}

/// `session_id`'s shadows that are retired, linked to no window and named by no version, by path.
/// The caller removes each one's clone only after its delete committed, so a row never names a
/// clone that is gone. Fails as SQLite does, or when a stored column does not read.
pub fn unused_shadows(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<Shadow>> {
    connection
        .prepare_cached(UNUSED_SHADOWS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            shadow_of,
        )?
        .collect()
}

/// The sessions, none marked for its purge, holding a shadow that is retired, linked to no window
/// and named by no version, in id order. Fails as SQLite does, or when a stored id does not read.
pub fn sessions_with_unused_shadows(connection: &Connection) -> rusqlite::Result<Vec<SessionId>> {
    connection
        .prepare_cached(&SESSIONS_WITH_UNUSED_SHADOWS_SQL)?
        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
        .collect()
}

/// The id of every shadow of `session_id` that kept a clone, as each clone's file is named, in its
/// capture folder, its folder on another volume or a restore's folder. Fails as SQLite does.
pub fn cloned_shadow_ids(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<HashSet<String>> {
    connection
        .prepare_cached(CLONED_SHADOW_IDS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| row.get(0),
        )?
        .collect()
}

/// `session_id`'s own folders on other volumes, by folder. Fails as SQLite does, or when a stored
/// column does not read.
pub fn volume_folders(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<VolumeFolder>> {
    connection
        .prepare_cached(VOLUME_FOLDERS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            volume_folder_of,
        )?
        .collect()
}

/// Every session's own folders on other volumes, by session and then folder. Fails as SQLite does,
/// or when a stored column does not read.
pub fn every_volume_folder(connection: &Connection) -> rusqlite::Result<Vec<VolumeFolder>> {
    connection
        .prepare_cached(EVERY_VOLUME_FOLDER_SQL)?
        .query_map([], volume_folder_of)?
        .collect()
}

/// The immutable clone names each registration still owns in the copied database.
/// Reject unmatched paths before letting a backup prune an earlier copy.
pub fn registered_clone_names(
    connection: &Connection,
) -> rusqlite::Result<HashMap<VolumeFolderId, BTreeSet<UuidTextForm>>> {
    let mut query = connection.prepare(
        "SELECT v.folder_id, v.folder, s.shadow_id, s.clone_path, sessions.place
           FROM checkpoint_shadows s
           LEFT JOIN checkpoint_volume_folders v
             ON v.session_id = s.session_id AND v.volume_id = s.volume_id
            AND v.folder = substr(s.clone_path, 1, length(s.clone_path) - length(s.shadow_id) - 1)
           LEFT JOIN sessions ON sessions.id = s.session_id
          WHERE s.volume_id IS NOT NULL",
    )?;
    let mut names = HashMap::<VolumeFolderId, BTreeSet<UuidTextForm>>::new();
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id = text_column(row, 0, |text| UuidTextForm::new(&text).map(VolumeFolderId))?;
        let folder = row.get::<_, String>(1)?;
        let shadow = text_column(row, 2, |text| UuidTextForm::new(&text))?;
        let path = row.get::<_, String>(3)?;
        let rules = if matches!(place_column(row, 4)?, Some(Place::Wsl(_))) {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        if rules.join(&folder, shadow.text().as_str()) != path {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                3,
                Type::Text,
                "the stored clone path does not match its registration".into(),
            ));
        }
        names.entry(id).or_default().insert(shadow);
    }
    Ok(names)
}

/// External folders still owed by a purge or fork. Fails as SQLite does, or
/// when a stored column does not read.
pub fn owed_folders(connection: &Connection) -> rusqlite::Result<Vec<VolumeFolder>> {
    connection
        .prepare_cached(OWED_FOLDERS_SQL)?
        .query_map([], volume_folder_of)?
        .collect()
}

fn integer_binding(name: &'static str, value: Option<i64>) -> (Cow<'static, str>, SqlValue) {
    (Cow::Borrowed(name), SqlValue::from(value))
}

/// `value` as a stored INTEGER, held at `i64`'s bound when past it.
fn saturating<Integer>(value: Integer) -> i64
where
    Integer: TryInto<i64> + PartialOrd + Default,
{
    let is_negative = value < Integer::default();
    value
        .try_into()
        .unwrap_or(if is_negative { i64::MIN } else { i64::MAX })
}

/// Recheck the listed obligation under the copies lock. A successful fork
/// may have transferred this exact folder to its live owner since the listing.
pub(in crate::checkpoints) fn still_owed(
    reader: &Connection,
    folder: &VolumeFolder,
) -> rusqlite::Result<bool> {
    let listed = reader
        .prepare(&format!(
            "SELECT folder, volume_id, place, session_id, folder_id
            FROM checkpoint_owed_folders AS owed
            WHERE folder_id = ? AND capture_identity IS NULL AND {UNOWNED}"
        ))?
        .query_row([folder.folder_id.text().as_str()], volume_folder_of)
        .optional()?;
    Ok(listed.as_ref() == Some(folder))
}

/// A backup cannot grant removal authority. Keep only outstanding local
/// obligations for owners absent in both generations. Preserve their exact
/// paths and proof bytes, including any volumes still awaiting reconnection.
/// Fail on a staging error or an unexpected local read failure.
pub fn restore_local_folders(
    staged: &Transaction<'_>,
    local: Option<&Connection>,
) -> rusqlite::Result<()> {
    staged.execute("DELETE FROM checkpoint_owed_folders", [])?;
    let Some(local) = local else { return Ok(()) };
    let mut insert = staged.prepare(&format!(
        "INSERT INTO checkpoint_owed_folders
          (session_id, folder_id, folder, volume_id, place, capture_identity)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6 FROM (SELECT ?1 AS session_id) AS owed
         WHERE {UNOWNED}"
    ))?;
    read_local_removals(
        local,
        &format!(
            "SELECT session_id, folder_id, folder, volume_id, place, capture_identity
             FROM checkpoint_owed_folders AS owed WHERE {UNOWNED}"
        ),
        |row| {
            insert.execute((
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_str()?,
                row.get_ref(2)?.as_str_or_null()?,
                row.get_ref(3)?.as_str_or_null()?,
                row.get_ref(4)?.as_str_or_null()?,
                row.get_ref(5)?.as_str_or_null()?,
            ))?;
            Ok(())
        },
    )
}

// Read ownership from the recorded session, never from a path supplied by a volume.
fn volume_folder_of(row: &Row<'_>) -> rusqlite::Result<VolumeFolder> {
    Ok(VolumeFolder {
        folder_id: text_column(row, 4, |text| UuidTextForm::new(&text).map(VolumeFolderId))?,
        session_id: text_column(row, 3, |text| SessionId::new(&text))?,
        place: place_column(row, 2)?,
        folder: text_column(row, 0, FilesystemPath::new)?,
        volume_id: text_column(row, 1, |text| text.parse::<VolumeId>())?,
    })
}

// Reads the columns `select_shadows!` takes, in its order. A stored size, link count and time
// precision are never negative, so `unsigned_integer_column` reads each as unsigned.
fn shadow_of(row: &Row<'_>) -> rusqlite::Result<Shadow> {
    let content = match optional_text_column(row, 3, FilesystemPath::new)? {
        Some(clone_path) => ShadowContent::Cloned {
            clone_path,
            volume_id: optional_text_column(row, 4, |text| text.parse::<VolumeId>())?,
        },
        None => ShadowContent::NotKept {
            reason: text_column(row, 5, closed_word)?,
        },
    };
    let facts = match optional_text_column(row, 6, |text| text.parse::<EntryIdentity>())? {
        Some(identity) => Some(FileFacts {
            identity,
            size: unsigned_integer_column(row, 7)?,
            link_count: unsigned_integer_column(row, 8)?,
            modified: i128::from(row.get::<_, i64>(9)?),
            changed: i128::from(row.get::<_, i64>(10)?),
        }),
        None => None,
    };
    let taken_at =
        jiff::Timestamp::from_nanosecond(i128::from(row.get::<_, i64>(11)?)).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(11, Type::Integer, error.into())
        })?;
    Ok(Shadow {
        shadow_id: text_column(row, 0, |text| ShadowId::parse(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        path: text_column(row, 2, FilesystemPath::new)?,
        content,
        facts,
        taken_at,
        time_precision: Duration::from_nanos(unsigned_integer_column(row, 12)?),
    })
}
