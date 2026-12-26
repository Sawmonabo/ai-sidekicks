//! The guarded edit of one server's entry in Claude Code's own config, which adds the entry or
//! writes it in place, so no value ever sits on a command line. The person's config is edited
//! under Claude Code's lock, through any link to it, and lands only while the binding's entry is
//! still the one observed and the file is still the one read, or, where no file is there yet, only
//! while none is; a project's `.mcp.json`, which Claude Code writes with no lock, is read, compared
//! and written again while it keeps changing underneath. Every other member keeps its place and
//! its value.

use std::error::Error;
use std::fmt;
use std::io;
use std::time::Duration;

use serde::Deserializer;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_platforms::ConditionalWrite;
use sidekicks_provider::driver::mcp_server::write::{
    McpServerEntry, McpServerObservedEntry, McpServerWriteOutcome, McpServerWriteRefusal,
    McpWriteFailureWords,
};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::atomic_write::{AtomicWriteError, write_and_flush_while};
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio_util::sync::CancellationToken;

use super::lock::{ClaudeConfigLock, ClaudeConfigLockError, log_unremoved};
use super::observe::observed_entry;
use super::{
    ConfigFile, DISABLED_MCP_SERVERS_MEMBER, MCP_SERVERS_MEMBER, PROJECTS_MEMBER,
    read_checked_config, value_at,
};
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;

/// The mode the person's config is made with where it is not there yet, as Claude Code makes it:
/// read and written by its owner alone.
const PERSON_CONFIG_MODE: u32 = 0o600;

/// The mode a project's `.mcp.json` is made with where it is not there yet, as Claude Code makes
/// it: a file kept with the repository, which everyone may read.
const SERVERS_FILE_MODE: u32 = 0o644;

/// Limit the time from acquiring the lock through publication, well before stale takeover.
const LOCK_HOLD_MAX: Duration = Duration::from_secs(2);

/// The longest a change to an account's project settings waits for Claude Code's lock.
pub(super) const ACCOUNT_CONFIG_WAIT: Duration = Duration::from_secs(5);

/// The tries of a config edit while another writer keeps changing the file.
pub(super) const CONFIG_EDIT_TRIES: usize = 5;

/// The config file an edit goes to.
pub(super) enum ClaudeEditTarget {
    /// The person's own config, its `user` servers at `mcpServers` and a project's `local` ones
    /// under `projects.<project_key>.mcpServers`; edited under Claude Code's lock.
    PersonConfig {
        /// The config's path as Claude Code names it, before any link is followed.
        path: ConfigFile,
    },
    /// A project's `.mcp.json`, its servers at `mcpServers`; edited with no lock, as Claude Code
    /// edits it.
    ProjectServersFile {
        /// The file's path, before any link is followed.
        path: ConfigFile,
    },
}

impl ClaudeEditTarget {
    /// The same selection supplies the entry key and guards the edit.
    pub(super) fn file(&self) -> &ConfigFile {
        match self {
            Self::PersonConfig { path } | Self::ProjectServersFile { path } => path,
        }
    }
}

/// How one try of an edit ended.
enum EditTry {
    /// The edit's outcome.
    Ended(McpServerWriteOutcome),
    /// The selected file changed before publication, so nothing was written.
    FileChanged,
}

/// Writes `entry` whole as `server_name`'s entry in `target`, in place of the one there or added
/// where there is none, the file made where it is not there yet, but only while the entry there is
/// still `before`. The person's config waits for Claude Code's lock until `deadline`. Answers
/// `Applied` once written or where the entry is already held, `Unknown` where the write's end is
/// not known, and every other end as a refusal, nothing written: the lock held or the hold past
/// its bound as `ConfigFileBusy`, the entry changed as `EntryChanged`, the file changed or made by
/// another writer as `ConfigFileChanged`.
pub(super) async fn edit_claude_mcp_entry(
    target: ClaudeEditTarget,
    server_name: &McpServerName,
    entry: &McpServerEntry,
    before: &McpServerObservedEntry,
    deadline: tokio::time::Instant,
) -> McpServerWriteOutcome {
    edit_entry(target, server_name, entry, before, deadline, || ()).await
}

/// A session mirrors a complete list in its account home. A project switch changes just
/// the requested name in the person's config when a managed file forbids a stand-in process.
pub(crate) enum ClaudeSwitchChange<'a> {
    /// All switches to carry into an isolated account home.
    Mirror(&'a [String]),
    /// An explicit change to this project's own switch.
    Set {
        /// The name Claude Code uses for this binding.
        server_name: &'a str,
        /// Whether the project permits this server.
        enabled: bool,
    },
}

/// Changes the project's switches under Claude Code's config lock. Retries a concurrent
/// edit against the new project entry so unrelated switches and other settings survive.
pub(crate) async fn edit_claude_project_switch_offs(
    path: &ConfigFile,
    change: ClaudeSwitchChange<'_>,
) -> McpServerWriteOutcome {
    let Some(project_key) = path.project_key() else {
        return McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged);
    };
    let deadline = tokio::time::Instant::now() + ACCOUNT_CONFIG_WAIT;
    let keys = [PROJECTS_MEMBER.to_owned(), project_key.to_owned()];
    for _try in 0..CONFIG_EDIT_TRIES {
        let config = match read_checked_config(path).await {
            Ok(config) => config,
            Err(failure) => {
                return refused_by_daemon("Claude Code's config could not be read", &failure);
            }
        };
        let held = config.as_ref().and_then(|config| value_at(config, &keys));
        let mut project = match held {
            None => Map::new(),
            Some(Value::Object(project)) => project.clone(),
            Some(_) => {
                return refused_by_daemon(
                    "Claude Code's project settings could not be read",
                    &io::Error::other("invalid project entry"),
                );
            }
        };
        let current = match super::session_tool_servers::read_names(
            config.as_ref(),
            project_key,
            DISABLED_MCP_SERVERS_MEMBER,
        ) {
            Ok(names) => names,
            Err(failure) => {
                return refused_by_daemon("Claude Code's switches could not be read", &failure);
            }
        };
        let edited = match change {
            ClaudeSwitchChange::Mirror(names) => names.to_vec(),
            ClaudeSwitchChange::Set {
                server_name,
                enabled,
            } => {
                let mut names = current.clone();
                if enabled {
                    names.retain(|name| name != server_name);
                } else if !names.iter().any(|name| name == server_name) {
                    names.push(server_name.to_owned());
                }
                names
            }
        };
        if current == edited {
            return McpServerWriteOutcome::Applied {
                reload_failure: None,
            };
        }
        project.insert(DISABLED_MCP_SERVERS_MEMBER.to_owned(), Value::from(edited));
        let before = observed_entry(held);
        let edited = Value::Object(project);
        let outcome = edit_locked(path, &keys, edited, Some(&before), deadline, || ()).await;
        if !matches!(
            outcome,
            McpServerWriteOutcome::Refused(
                McpServerWriteRefusal::ConfigFileChanged | McpServerWriteRefusal::EntryChanged
            )
        ) {
            return outcome;
        }
    }
    McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged)
}

// The edit of one server's entry, with `on_rename_due` called on each try just before its
// unchanged check.
async fn edit_entry<RenameDue>(
    target: ClaudeEditTarget,
    server_name: &McpServerName,
    entry: &McpServerEntry,
    before: &McpServerObservedEntry,
    deadline: tokio::time::Instant,
    on_rename_due: RenameDue,
) -> McpServerWriteOutcome
where
    RenameDue: FnOnce() + Clone + Send + 'static,
{
    let project_key = target.file().project_key();
    let mut keys: Vec<String> = project_key
        .map_or_default(|project_key| vec![PROJECTS_MEMBER.to_owned(), project_key.to_owned()]);
    keys.extend([
        MCP_SERVERS_MEMBER.to_owned(),
        server_name.as_str().to_owned(),
    ]);
    let edited = Value::Object(entry.members().clone());
    edit_at(target, &keys, edited, Some(before), deadline, on_rename_due).await
}

// Writes `edited` at `keys` in `target`, only while the value there is still observed as
// `before` where one is given, with `on_rename_due` called on each try just before its unchanged
// check.
async fn edit_at<RenameDue>(
    target: ClaudeEditTarget,
    keys: &[String],
    edited: Value,
    before: Option<&McpServerObservedEntry>,
    deadline: tokio::time::Instant,
    on_rename_due: RenameDue,
) -> McpServerWriteOutcome
where
    RenameDue: FnOnce() + Clone + Send + 'static,
{
    match target {
        ClaudeEditTarget::PersonConfig { path } => {
            edit_locked(&path, keys, edited, before, deadline, on_rename_due).await
        }
        ClaudeEditTarget::ProjectServersFile { path } => {
            for _try in 0..CONFIG_EDIT_TRIES {
                if let EditTry::Ended(outcome) = edit_once(
                    &path,
                    keys,
                    edited.clone(),
                    before,
                    deadline,
                    None,
                    on_rename_due.clone(),
                )
                .await
                {
                    return outcome;
                }
            }
            McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged)
        }
    }
}

/// Edit the selected `file` under Claude Code's lock, comparing the object at
/// `keys` with `before` where given. Answers as [`edit_claude_mcp_entry`] does.
pub(super) async fn edit_locked(
    file: &ConfigFile,
    keys: &[String],
    edited: Value,
    before: Option<&McpServerObservedEntry>,
    deadline: tokio::time::Instant,
    on_rename_due: impl FnOnce() + Send + 'static,
) -> McpServerWriteOutcome {
    if tokio::time::Instant::now() >= deadline {
        return McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileBusy);
    }
    let lock = match ClaudeConfigLock::take(file, deadline).await {
        Ok(lock) => lock,
        Err(ClaudeConfigLockError::Held) => {
            return McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileBusy);
        }
        Err(failure @ ClaudeConfigLockError::Folder(_)) => {
            return refused_by_daemon("Claude Code's config could not be locked", &failure);
        }
    };
    match edit_once(
        file,
        keys,
        edited,
        before,
        deadline,
        Some(lock),
        on_rename_due,
    )
    .await
    {
        EditTry::Ended(outcome) => outcome,
        EditTry::FileChanged => {
            McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged)
        }
    }
}

// Dropping the caller withdraws an unissued edit. The blocking thread keeps the file
// selection and lock through publication even if its caller has already gone.
async fn edit_once<RenameDue>(
    file: &ConfigFile,
    keys: &[String],
    edited: Value,
    before: Option<&McpServerObservedEntry>,
    deadline: tokio::time::Instant,
    lock: Option<ClaudeConfigLock>,
    on_rename_due: RenameDue,
) -> EditTry
where
    RenameDue: FnOnce() + Send + 'static,
{
    let (file, keys, before) = (file.clone(), keys.to_vec(), before.cloned());
    let cancelled = CancellationToken::new();
    let _withdraw = cancelled.clone().drop_guard();
    match tokio::task::spawn_blocking(move || {
        let tried = edit_file(
            &file,
            &keys,
            edited,
            before.as_ref(),
            || tokio::time::Instant::now() < deadline && !cancelled.is_cancelled(),
            lock.as_ref(),
            on_rename_due,
        );
        // The write stands whether or not the lock's folder goes.
        if let Some(lock) = lock {
            log_unremoved(lock.release());
        }
        tried
    })
    .await
    {
        Ok(tried) => tried,
        Err(failure) => {
            // The task may have ended after the rename.
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                "the edit of Claude Code's config ended before it finished"
            );
            EditTry::Ended(McpServerWriteOutcome::Unknown {
                reload_failure: None,
            })
        }
    }
}

// The file and the lock must still be the same when this thread runs and before publication.
fn edit_file(
    target: &ConfigFile,
    keys: &[String],
    edited: Value,
    before: Option<&McpServerObservedEntry>,
    is_active: impl Fn() -> bool,
    lock: Option<&ClaudeConfigLock>,
    on_rename_due: impl FnOnce(),
) -> EditTry {
    let file = &target.file;
    let still_held = || lock.is_none_or(|lock| lock.held_within(LOCK_HOLD_MAX)) && is_active();
    let busy = || {
        EditTry::Ended(McpServerWriteOutcome::Refused(
            McpServerWriteRefusal::ConfigFileBusy,
        ))
    };
    if !still_held() {
        return busy();
    }
    let read = target.verify_now().and_then(|()| {
        FileSnapshot::read_isolated(&target.parent, file, CLAUDE_OUTPUT_LINE_MAX_BYTES)
    });
    let original = match read {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return EditTry::FileChanged,
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            return config_file_invalid("Claude Code's config exceeds its supported size");
        }
        Err(failure) => {
            return EditTry::Ended(refused_by_daemon(
                "Claude Code's config could not be read",
                &failure,
            ));
        }
    };
    let bytes = original
        .as_ref()
        .map_or(b"{}".as_slice(), |held| held.bytes.as_slice());
    let Ok(text) = std::str::from_utf8(bytes) else {
        return config_file_invalid("Claude Code's config is not UTF-8");
    };
    let json = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(config @ Value::Object(_)) = serde_json::from_str::<Value>(json) else {
        return config_file_invalid("Claude Code's config is not a valid JSON object");
    };
    let held = value_at(&config, keys);
    if held.is_some_and(|entry| !entry.is_object()) {
        return config_file_invalid("Claude Code's config entry is not an object");
    }
    if before.is_some_and(|before| observed_entry(held) != *before) {
        return EditTry::Ended(McpServerWriteOutcome::Refused(
            McpServerWriteRefusal::EntryChanged,
        ));
    }
    let is_current = || -> io::Result<bool> {
        if let Some(held) = &original
            && !held.matches_isolated(&target.parent, file)?
        {
            return Ok(false);
        }
        target.verify_now()?;
        Ok(true)
    };
    if held == Some(&edited) {
        return match is_current() {
            Ok(true) if still_held() => EditTry::Ended(McpServerWriteOutcome::Applied {
                reload_failure: None,
            }),
            Ok(true) => busy(),
            Ok(false) => EditTry::FileChanged,
            Err(error) if error.kind() == io::ErrorKind::NotFound => EditTry::FileChanged,
            Err(error) => EditTry::Ended(refused_by_daemon("Claude Code's config changed", &error)),
        };
    }
    let Some(rendered) = render_edit(text, json, &config, keys, edited) else {
        return config_file_invalid("Claude Code's config contains an invalid object");
    };
    if rendered.len() > CLAUDE_OUTPUT_LINE_MAX_BYTES {
        return config_file_invalid("Claude Code's config would exceed its supported size");
    }
    let publication = match &original {
        Some(held) => ConditionalWrite::Replace(held.file()),
        None if lock.is_some() => ConditionalWrite::Create(PERSON_CONFIG_MODE),
        None => ConditionalWrite::Create(SERVERS_FILE_MODE),
    };
    let mut is_past_bound = false;
    let written = write_and_flush_while(
        file,
        rendered.as_bytes(),
        &target.parent,
        publication,
        || {
            on_rename_due();
            is_current()
        },
        || {
            is_past_bound = !still_held();
            !is_past_bound
        },
    );
    EditTry::Ended(match written {
        Ok(Some(_)) if target.verify_project_now().is_err() => McpServerWriteOutcome::Unknown {
            reload_failure: None,
        },
        Ok(Some(_)) => McpServerWriteOutcome::Applied {
            reload_failure: None,
        },
        Ok(None) if is_past_bound => return busy(),
        Ok(None) => return EditTry::FileChanged,
        Err(AtomicWriteError::FlushFolder { .. } | AtomicWriteError::Interrupted { .. }) => {
            McpServerWriteOutcome::Unknown {
                reload_failure: None,
            }
        }
        Err(AtomicWriteError::Write { failure, .. })
            if failure.original().kind() == io::ErrorKind::NotFound
                && failure.cleanup_failures().is_empty() =>
        {
            return EditTry::FileChanged;
        }
        Err(failure @ AtomicWriteError::Write { .. }) => {
            refused_by_daemon("Claude Code's config could not be written", &failure)
        }
    })
}

// Follow the selected path in the exact file that passed the comparison. Only missing
// members are new JSON. Preserve the BOM and all text around the edited object.
fn render_edit(
    text: &str,
    json: &str,
    mut held: &Value,
    keys: &[String],
    mut edited: Value,
) -> Option<String> {
    let mut object = serde_json::from_str::<&RawValue>(json).ok()?.get();
    for (index, key) in keys.iter().enumerate() {
        let before = held.as_object()?;
        let members = raw_members(object, before)?;
        let Some((_, value)) = members.into_iter().find(|(name, _)| name == key) else {
            for child in keys[index + 1..].iter().rev() {
                edited = Value::Object(Map::from_iter([(child.clone(), edited)]));
            }
            let offset = object.as_ptr().addr() - text.as_ptr().addr() + object.len() - 1;
            let comma = if before.is_empty() { "" } else { "," };
            let key = serde_json::to_string(key).ok()?;
            let mut result = text.to_owned();
            result.insert_str(offset, &format!("{comma}{key}:{edited}"));
            return Some(result);
        };
        object = value.get();
        held = before.get(key)?;
    }
    let start = object.as_ptr().addr() - text.as_ptr().addr();
    let mut result = String::with_capacity(text.len());
    result.push_str(&text[..start]);
    render_change(&mut result, object, held, &edited)?;
    result.push_str(&text[start + object.len()..]);
    Some(result)
}

// A switch edits one list and a trust refresh may edit several projects. Copy unchanged
// values verbatim, including integers that would round on a round trip through Value.
fn render_change(result: &mut String, raw: &str, held: &Value, edited: &Value) -> Option<()> {
    if held == edited {
        result.push_str(raw);
        return Some(());
    }
    let (Some(before), Some(after)) = (held.as_object(), edited.as_object()) else {
        result.push_str(&serde_json::to_string(edited).ok()?);
        return Some(());
    };
    result.push('{');
    let mut cursor = 1;
    let mut has_member = false;
    for (name, value) in raw_members(raw, before)? {
        let value = value.get();
        let start = value.as_ptr().addr() - raw.as_ptr().addr();
        // The original separator, escaped key, colon and whitespace precede each value.
        let prefix = &raw[cursor..start];
        cursor = start + value.len();
        let Some(updated) = after.get(&name) else {
            continue;
        };
        // Removing the first members leaves a comma before the first survivor.
        if !has_member && let Some(first) = prefix.trim_start().strip_prefix(',') {
            result.push_str(first);
        } else {
            result.push_str(prefix);
        }
        render_change(result, value, before.get(&name)?, updated)?;
        has_member = true;
    }
    for (name, value) in after {
        if !before.contains_key(name) {
            if has_member {
                result.push(',');
            }
            result.push_str(&serde_json::to_string(name).ok()?);
            result.push(':');
            result.push_str(&serde_json::to_string(value).ok()?);
            has_member = true;
        }
    }
    result.push_str(&raw[cursor..]);
    Some(())
}

// Keep source order and reject ambiguous edits where a repeated key collapsed in Value.
fn raw_members<'a>(
    raw: &'a str,
    object: &Map<String, Value>,
) -> Option<Vec<(String, &'a RawValue)>> {
    struct Members;

    impl<'de> Visitor<'de> for Members {
        type Value = Vec<(String, &'de RawValue)>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut members = Vec::new();
            while let Some(entry) = map.next_entry()? {
                members.push(entry);
            }
            Ok(members)
        }
    }

    let members = serde_json::Deserializer::from_str(raw)
        .deserialize_map(Members)
        .ok()?;
    (members.len() == object.len()).then_some(members)
}

// A refusal of a config the edit cannot write into, in the daemon's `words`.
fn config_file_invalid(words: &str) -> EditTry {
    EditTry::Ended(McpServerWriteOutcome::Refused(
        McpServerWriteRefusal::ConfigFileInvalid {
            words: McpWriteFailureWords::service(words),
        },
    ))
}

/// A refusal in the daemon's own words: `context`, then `failure` and its causes.
pub(super) fn refused_by_daemon(
    context: &str,
    failure: &(dyn Error + 'static),
) -> McpServerWriteOutcome {
    McpServerWriteOutcome::refused_in_words(&format!("{context}: {}", describe_error(failure)))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, FileTimes};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, OnceLock};
    use std::time::{Duration, SystemTime};

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_platforms::{has_file_mode, make_file_link};
    use sidekicks_provider::driver::mcp_server::write::{
        McpServerEntry, McpServerObservedEntry, McpServerWriteOutcome, McpServerWriteRefusal,
    };
    use sidekicks_std::file::atomic_write::write_file_atomically;
    use tokio::sync::Notify;
    use tokio::time::Instant;

    use super::{ClaudeConfigLock, ClaudeEditTarget, ConfigFile, edit_entry};

    // One row of the guarded edit: how the file stands and what happens to it during the edit.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GuardRow {
        // Another writer rewrites the person's config, at its length, just before the rename.
        AnotherWriter,
        // The file's entry differs from the one observed.
        ChangedEntry,
        // The person's config is a link to the file that holds it.
        LinkedConfig,
    }

    // The file's bytes holding `entry` and one member the edit never touches, numbered `startups`.
    fn config_bytes(entry: &Value, startups: u8) -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({"numStartups": startups, "mcpServers": {"docs": entry}}))
            .unwrap()
    }

    // The edit lands only on the entry it observed and the file it read, through the link to the
    // config, under Claude Code's lock, keeping the file's mode. Killed by no unchanged check, a
    // changed file answered as busy, no entry compare, a rename over the link or a mode reset.
    #[rstest]
    #[case::another_writer_before_the_rename(
        GuardRow::AnotherWriter,
        1,
        McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged)
    )]
    #[case::an_entry_changed_since_observed(
        GuardRow::ChangedEntry,
        0,
        McpServerWriteOutcome::Refused(McpServerWriteRefusal::EntryChanged)
    )]
    #[case::a_linked_config(
        GuardRow::LinkedConfig,
        1,
        McpServerWriteOutcome::Applied { reload_failure: None }
    )]
    #[tokio::test(start_paused = true)]
    async fn the_edit_lands_only_on_the_entry_and_file_it_read(
        #[case] row: GuardRow,
        #[case] renames_due_expected: usize,
        #[case] expected: McpServerWriteOutcome,
    ) {
        let is_file_rewritten = row == GuardRow::AnotherWriter;
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude.json");
        let file = if row == GuardRow::LinkedConfig {
            let file = home.path().join("dotfiles").join("claude.json");
            fs::create_dir(home.path().join("dotfiles")).unwrap();
            make_file_link(&file, &config).unwrap();
            file
        } else {
            config.clone()
        };
        let observed = json!({"command": "npx"});
        let held = if row == GuardRow::ChangedEntry {
            json!({"command": "other"})
        } else {
            observed.clone()
        };
        let read_bytes = config_bytes(&held, 3);
        write_file_atomically(&file, read_bytes.clone(), 0o600)
            .await
            .unwrap();
        // Another writer's bytes, as long as the ones read, so only the time tells them apart.
        let other_bytes = config_bytes(&held, 4);
        let renames_due = Arc::new(AtomicUsize::new(0));
        let on_rename_due = {
            let (file, other_bytes) = (file.clone(), other_bytes.clone());
            let renames_due = Arc::clone(&renames_due);
            move || {
                let due = renames_due.fetch_add(1, Ordering::SeqCst);
                if is_file_rewritten {
                    fs::write(&file, &other_bytes).unwrap();
                    let moved = SystemTime::UNIX_EPOCH
                        + Duration::from_secs(1 + u64::try_from(due).unwrap());
                    fs::set_times(&file, FileTimes::new().set_modified(moved)).unwrap();
                }
            }
        };
        let target = ClaudeEditTarget::PersonConfig {
            path: ConfigFile::personal(&config, &home.path().join("data"), None)
                .await
                .unwrap(),
        };
        let written = json!({"command": "npx", "args": ["--verbose"]});

        let outcome = edit_entry(
            target,
            &McpServerName::new("docs".to_owned()).unwrap(),
            &McpServerEntry::from_json(written.clone()),
            &McpServerObservedEntry::Present(McpServerEntry::from_json(observed)),
            Instant::now() + Duration::from_millis(300),
            on_rename_due,
        )
        .await;

        assert_eq!(outcome, expected);
        assert_eq!(renames_due.load(Ordering::SeqCst), renames_due_expected);
        let after = fs::read(&file).unwrap();
        match expected {
            McpServerWriteOutcome::Applied { .. } => {
                let after: Value = serde_json::from_slice(&after).unwrap();
                assert_eq!(
                    after,
                    json!({"numStartups": 3, "mcpServers": {"docs": written}})
                );
                assert!(has_file_mode(&file, 0o600).unwrap());
                assert!(fs::symlink_metadata(&config).unwrap().is_symlink());
            }
            McpServerWriteOutcome::Refused(_) | McpServerWriteOutcome::Unknown { .. } => {
                let kept = if is_file_rewritten {
                    other_bytes
                } else {
                    read_bytes
                };
                assert_eq!(after, kept);
            }
        }
    }

    // Drop off the runtime while the worker pauses before the final check. The worker
    // must still own the lock when it resumes, but the cancelled edit must not land.
    #[tokio::test]
    async fn a_cancelled_edit_keeps_the_lock_until_the_worker_withdraws_it() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude.json");
        let folder = home.path().join(".claude.json.lock");
        let observed = json!({"command": "npx"});
        let original = config_bytes(&observed, 3);
        write_file_atomically(&config, original.clone(), 0o600)
            .await
            .unwrap();
        let rename_due = Arc::new(Notify::new());
        let rename_hold = Arc::new(Barrier::new(2));
        let is_locked_at_rename = Arc::new(OnceLock::new());
        let on_rename_due = {
            let (rename_due, rename_hold) = (Arc::clone(&rename_due), Arc::clone(&rename_hold));
            let is_locked_at_rename = Arc::clone(&is_locked_at_rename);
            move || {
                rename_due.notify_one();
                rename_hold.wait();
                is_locked_at_rename.set(folder.is_dir()).unwrap();
            }
        };
        let written = json!({"command": "npx", "args": ["--verbose"]});
        let target = ConfigFile::personal(&config, &home.path().join("data"), None)
            .await
            .unwrap();
        let mut edit = Box::pin({
            let config = target.clone();
            async move {
                let server_name = McpServerName::new("docs".to_owned()).unwrap();
                let entry = McpServerEntry::from_json(written);
                let before = McpServerObservedEntry::Present(McpServerEntry::from_json(observed));
                edit_entry(
                    ClaudeEditTarget::PersonConfig { path: config },
                    &server_name,
                    &entry,
                    &before,
                    Instant::now() + Duration::from_secs(5),
                    on_rename_due,
                )
                .await
            }
        });

        tokio::select! {
            outcome = &mut edit => panic!("the edit ended before its rename was due: {outcome:?}"),
            () = rename_due.notified() => {}
        }
        let dropped = std::thread::spawn(move || drop(edit)).join();
        let rename_hold = Arc::clone(&rename_hold);
        tokio::task::spawn_blocking(move || rename_hold.wait())
            .await
            .unwrap();
        dropped.unwrap();
        let lock = ClaudeConfigLock::take(&target, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();

        assert_eq!(is_locked_at_rename.get(), Some(&true));
        assert_eq!(fs::read(&config).unwrap(), original);
        lock.release().unwrap();
    }
}
