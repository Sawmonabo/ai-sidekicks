//! A stored path carried from a folder that moved into the folder's new place.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::Row;
use serde_json::{Map, Value};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;

use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, LAST_ERROR_METADATA_PATH,
};
use crate::trust_envelope::{is_contained_within, linux_suffix, same_location};

/// `path` in `new_root` where it sits in `old_root`, compared by components as the trust envelope
/// compares them, its components below the root kept as they are; `None` when it sits outside.
pub(crate) fn rebased_path(
    place: Option<&Place>,
    path: &Path,
    old_root: &Path,
    new_root: &Path,
) -> Option<String> {
    if let Some(Place::Wsl(_)) = place {
        let suffix = linux_suffix(path.to_str()?, old_root.to_str()?)?;
        let new_path = new_root.to_str()?;
        return Some(if suffix.is_empty() {
            new_path.to_owned()
        } else {
            format!("{}{}", new_path.trim_end_matches('/'), suffix)
        });
    }
    if !is_contained_within(path, old_root) {
        return None;
    }
    let mut rebased = new_root.to_path_buf();
    rebased.extend(path.components().skip(old_root.components().count()));
    Some(rebased.to_string_lossy().into_owned())
}

/// The columns read by both a mount move and a single linked checkout's move.
pub(crate) static WORKSPACE_PATH_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "id, repo_mount_id, fs_root, json_extract(metadata, '{BOUND_ROOT_METADATA_PATH}'),
         json_extract(metadata, '{CHECKOUT_ROOT_METADATA_PATH}')"
    )
});

/// One workspace's paths before any change to its mount or checkout.
pub(crate) struct WorkspacePaths {
    id: WorkspaceId,
    mount: RepoMountId,
    root: Option<String>,
    bound: Option<String>,
    checkout: Option<String>,
}

/// A workspace considered for a move. Keep its mode
/// and each path's own suffix, including a bound root below a checkout.
pub(crate) struct RebasedWorkspace {
    before: WorkspacePaths,
    root: Option<String>,
    patch: String,
}

impl WorkspacePaths {
    /// Decode [`WORKSPACE_PATH_COLUMNS`], failing on a malformed row.
    pub(crate) fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
            mount: text_column(row, 1, |text| RepoMountId::new(&text))?,
            root: row.get(2)?,
            bound: row.get(3)?,
            checkout: row.get(4)?,
        })
    }

    /// A single checkout move must leave a different nested checkout to
    /// follow its own registration, even when that checkout sits below it.
    pub(crate) fn has_checkout(&self, place: Option<&Place>, old: &Path) -> bool {
        self.checkout
            .as_deref()
            .is_some_and(|path| same_location(place, Path::new(path), old))
    }

    /// Carry the stored paths inside `old` to `new`. Other paths stay put.
    pub(crate) fn rebase(self, place: Option<&Place>, old: &Path, new: &Path) -> RebasedWorkspace {
        let rebase = |path: Option<&str>| {
            path.and_then(|path| rebased_path(place, Path::new(path), old, new))
        };
        let root = rebase(self.root.as_deref());
        let mut patch = Map::new();
        for (key, path) in [
            (BOUND_ROOT_METADATA_PATH, self.bound.as_deref()),
            (CHECKOUT_ROOT_METADATA_PATH, self.checkout.as_deref()),
        ] {
            if let Some(next) = rebase(path) {
                patch.insert(key.split_at(2).1.to_owned(), Value::String(next));
            }
        }
        RebasedWorkspace {
            before: self,
            root,
            patch: Value::Object(patch).to_string(),
        }
    }
}

static REBASE_WORKSPACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
            SET fs_root = coalesce(@next, fs_root),
                state = CASE WHEN @prepare THEN '{preparing}' ELSE state END,
                metadata = CASE WHEN @prepare
                    THEN json_remove(json_patch(metadata, @patch), '{LAST_ERROR_METADATA_PATH}')
                    ELSE json_patch(metadata, @patch) END,
                updated_at = @now
          WHERE id = @workspace_id AND repo_mount_id = @mount AND state <> '{archived}'
            AND fs_root IS @root
            AND json_extract(metadata, '{BOUND_ROOT_METADATA_PATH}') IS @bound
            AND json_extract(metadata, '{CHECKOUT_ROOT_METADATA_PATH}') IS @checkout",
        preparing = <&'static str>::from(WorkspaceState::Preparing),
        archived = <&'static str>::from(WorkspaceState::Archived),
    )
});

impl RebasedWorkspace {
    /// The workspace whose preparation hold protects this move.
    pub(crate) fn id(&self) -> WorkspaceId {
        self.before.id
    }

    /// A mount transfer already set the preparation state. A checkout move
    /// on the same mount parks the changed root for admission in this write,
    /// so interrupted moves resume through the normal setup gate.
    pub(crate) fn statement(
        &self,
        transfer: Option<RepoMountId>,
        now: &WireInstant,
    ) -> WriteStatement {
        let previous = &self.before;
        let mount = transfer.unwrap_or(previous.mount);
        let prepare = transfer.is_none() && self.root.is_some();
        WriteStatement {
            sql: Cow::Borrowed(REBASE_WORKSPACE_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@workspace_id", previous.id.text().as_str()),
                text_binding("@mount", mount.text().as_str()),
                nullable_text_binding("@root", previous.root.as_deref()),
                nullable_text_binding("@bound", previous.bound.as_deref()),
                nullable_text_binding("@checkout", previous.checkout.as_deref()),
                nullable_text_binding("@next", self.root.as_deref()),
                text_binding("@patch", &self.patch),
                (Cow::Borrowed("@prepare"), i64::from(prepare).into()),
                text_binding("@now", now.as_str()),
            ]),
            // An intervening move invalidates the whole transfer.
            expected_row_count: Some(1),
        }
    }
}
