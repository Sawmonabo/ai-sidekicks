//! The hooks a Claude Code process lists, read from its `get_hooks_listing` reply into the
//! inspector's listing by event: each hook in Claude Code's own words with the settings file it
//! came from, the settings files it skipped, and what managed settings do to the hooks. A user hook
//! and a skipped file of the person's name the person's own file, never the account folder's copy
//! the process read. The reply is untrusted, so each member is read leniently and a row naming no
//! hook is skipped.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    ProviderHookPolicy, ProviderHookSettingsError, SessionHookListResponse,
    SessionProviderEventHook,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::number::PositiveNumber;
use sidekicks_contracts::wire::text::{ComposedText, NulFreeText};
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use crate::DESCRIPTOR;
use crate::session::person_files::ClaudePersonFiles;
use crate::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, list_claude_local_settings_files, settings_path,
};
use crate::session::settings_file::{
    ClaudeSettingsFiles, ClaudeSettingsReadError, ClaudeSettingsSources, find_claude_setting,
    read_claude_managed_settings, read_claude_settings_files,
};
use crate::session::transport::control::{
    ClaudeSettingsErrorRow, LOCAL_SETTINGS_SOURCE, POLICY_SETTINGS_SOURCE, PROJECT_SETTINGS_SOURCE,
    USER_SETTINGS_SOURCE,
};

// The members of a stored hook that hold what it runs: a command's, a prompt's or an agent's, and
// an HTTP hook's address.
const HOOK_COMMAND_MEMBERS: [&str; 3] = ["command", "prompt", "url"];
// The member of an HTTP hook holding its headers, whose values a listing blanks.
const HOOK_HEADERS_MEMBER: &str = "headers";

/// The hooks a process listed, and every settings file the daemon could not read while naming the
/// file each hook came from; a hook from such a tier names no file.
#[derive(Debug)]
pub(crate) struct ClaudeHookListing {
    /// The listing by event.
    pub(crate) response: SessionHookListResponse,
    /// What could not be read.
    pub(crate) unread: Vec<ClaudeSettingsReadError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookListingReply {
    #[serde(default, deserialize_with = "read_lenient")]
    hooks: Option<LenientList<HookRow>>,
    #[serde(default, deserialize_with = "read_lenient")]
    errors: Option<LenientList<ClaudeSettingsErrorRow>>,
    #[serde(default, deserialize_with = "read_lenient")]
    policy: Option<PolicyRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookRow {
    #[serde(default, deserialize_with = "read_lenient")]
    event: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    matcher: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    source: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    plugin_name: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    hook_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    command_text: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    timeout: Option<f64>,
    #[serde(default, deserialize_with = "read_lenient")]
    status_message: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    disabled: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    editable: Option<EditableRow>,
}

// The entry as its settings file stores it: its raw matcher and the hook object itself, whose
// header values Claude Code blanks where it says so.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditableRow {
    #[serde(default, deserialize_with = "read_lenient")]
    matcher: Option<String>,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default, deserialize_with = "read_lenient")]
    headers_redacted: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyRow {
    #[serde(default, deserialize_with = "read_lenient")]
    disabled_by_policy: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    managed_only: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    plugin_only: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    all_disabled: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    policy_hook_count: Option<u64>,
    #[serde(default, deserialize_with = "read_lenient")]
    policy_unreadable: Option<bool>,
}

lenient_object!(HookListingReply, HookRow, EditableRow, PolicyRow);

// One listed hook as the contract carries it, with its stored entry kept for naming its file.
struct ListedHook {
    hook: SessionProviderEventHook,
    editable: Option<EditableRow>,
}

/// The listing a `get_hooks_listing` `reply` carries for `session_id`, each hook naming the file
/// among `sources` it came from where exactly one can hold it. `None` when no listing can be read:
/// no reply, one that is not an object, hooks that are not a list, or no complete policy.
pub(crate) async fn read_claude_hook_listing(
    session_id: SessionId,
    reply: Option<&RawValue>,
    sources: &ClaudeSettingsSources<'_>,
) -> Option<ClaudeHookListing> {
    let reply = HookListingReply::read(&mut serde_json::Deserializer::from_str(reply?.get()))
        .ok()
        .flatten()?;
    let policy = read_policy(reply.policy.as_ref()?)?;
    let mut listed: Vec<ListedHook> = reply.hooks?.0.into_iter().filter_map(read_hook).collect();
    let errors = reply
        .errors
        .map_or_default(|errors| errors.0)
        .into_iter()
        .filter_map(|row| read_settings_error(row, sources.person_files()))
        .collect();

    let mut unread = Vec::new();
    let lists_tier = |listed: &[ListedHook], source: &str| {
        listed
            .iter()
            .any(|listed| listed.hook.source.as_str() == source)
    };
    // A tier with a file that could not be read names no file, since that one may hold the hook.
    let mut take_whole_tier = |read: ClaudeSettingsFiles| {
        if read.failures.is_empty() {
            Some(read.files)
        } else {
            unread.extend(read.failures);
            None
        }
    };
    let local_files = if lists_tier(&listed, LOCAL_SETTINGS_SOURCE) {
        let files = list_claude_local_settings_files(
            &sources.project_folder,
            sources.home_folder,
            sources.path_rules,
        );
        take_whole_tier(read_claude_settings_files(files).await)
    } else {
        None
    };
    let managed_files = match sources.managed_settings_folder {
        Some(folder) if lists_tier(&listed, POLICY_SETTINGS_SOURCE) => {
            take_whole_tier(read_claude_managed_settings(folder).await)
        }
        Some(_) | None => None,
    };
    let shared_settings_file = settings_path(
        sources.project_folder.working_folder,
        CLAUDE_SHARED_SETTINGS_FILE,
    );
    for listed in &mut listed {
        let file = match listed.hook.source.as_str() {
            USER_SETTINGS_SOURCE => Some(sources.person_settings_file),
            PROJECT_SETTINGS_SOURCE => Some(shared_settings_file.as_path()),
            // The local pair is every file Claude Code reads for its tier, so the only one present
            // holds the hook. The policy tier also takes managed sources the daemon never reads,
            // which can leave a lone managed file's hooks unloaded, so it names only a holder.
            LOCAL_SETTINGS_SOURCE => local_files.as_deref().and_then(|files| {
                pick_source_file(files, true, |settings| holds_listed_hook(settings, listed))
            }),
            POLICY_SETTINGS_SOURCE => managed_files.as_deref().and_then(|files| {
                pick_source_file(files, false, |settings| holds_listed_hook(settings, listed))
            }),
            // A plugin's or a session's hook, or another tier, has no file to name.
            _ => None,
        };
        listed.hook.source_path = file.and_then(|file| {
            FilesystemPath::new(
                crate::session::person_files::provider_path(file)
                    .to_string_lossy()
                    .into_owned(),
            )
            .ok()
        });
    }

    Some(ClaudeHookListing {
        response: SessionHookListResponse::ByEvent {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            folders: None,
            hooks: listed.into_iter().map(|listed| listed.hook).collect(),
            errors,
            policy,
        },
        unread,
    })
}

fn read_hook(row: HookRow) -> Option<ListedHook> {
    let text = |member: Option<String>| member.and_then(ComposedText::new);
    let hook = SessionProviderEventHook {
        event: text(row.event)?,
        matcher: NulFreeText::new(row.matcher.unwrap_or_default()).ok()?,
        source: text(row.source)?,
        plugin_name: text(row.plugin_name),
        hook_type: text(row.hook_type)?,
        command_text: text(row.command_text)?,
        status_message: text(row.status_message),
        timeout_seconds: row.timeout.and_then(PositiveNumber::new),
        disabled: row.disabled == Some(true),
        source_path: None,
    };
    Some(ListedHook {
        hook,
        editable: row.editable,
    })
}

fn read_settings_error(
    row: ClaudeSettingsErrorRow,
    person_files: ClaudePersonFiles<'_>,
) -> Option<ProviderHookSettingsError> {
    Some(ProviderHookSettingsError {
        file: row
            .file
            .and_then(|file| FilesystemPath::new(person_files.name_as_person(&file)).ok()),
        path: NulFreeText::new(row.path.unwrap_or_default()).ok()?,
        message: row.message.and_then(ComposedText::new)?,
    })
}

fn read_policy(row: &PolicyRow) -> Option<ProviderHookPolicy> {
    Some(ProviderHookPolicy {
        disabled_by_policy: row.disabled_by_policy?,
        managed_only: row.managed_only?,
        plugin_only: row.plugin_only?,
        all_disabled: row.all_disabled?,
        policy_hook_count: row.policy_hook_count.and_then(SafeInt::<0>::new)?,
        policy_unreadable: row.policy_unreadable == Some(true),
    })
}

/// Names a single file for a provider-reported entry only where its attribution is certain.
pub(super) fn pick_source_file(
    files: &[(PathBuf, Map<String, Value>)],
    is_every_candidate: bool,
    holds: impl Fn(&Map<String, Value>) -> bool,
) -> Option<&Path> {
    if is_every_candidate && let [(only, _)] = files {
        return Some(only);
    }
    let mut holding = files.iter().filter(|(_, settings)| holds(settings));
    let (file, _) = holding.next()?;
    holding.next().is_none().then_some(file.as_path())
}

// Whether `settings` holds the listed hook under `hooks.<event>`: its stored entry where the row
// carries one, else an entry with the row's matcher holding a hook that runs the row's command
// text, which never matches text whose control characters Claude Code made visible.
fn holds_listed_hook(settings: &Map<String, Value>, listed: &ListedHook) -> bool {
    let event = listed.hook.event.as_str();
    let Some(editable) = &listed.editable else {
        let command_text = listed.hook.command_text.as_str();
        return holds_hook(settings, event, listed.hook.matcher.as_str(), |hook| {
            HOOK_COMMAND_MEMBERS
                .iter()
                .any(|member| hook.get(member).and_then(Value::as_str) == Some(command_text))
        });
    };
    let (Some(matcher), Some(config)) = (editable.matcher.as_deref(), editable.config.as_ref())
    else {
        return false;
    };
    let is_headers_redacted = editable.headers_redacted == Some(true);
    holds_hook(settings, event, matcher, |hook| {
        is_stored_hook(hook, config, is_headers_redacted)
    })
}

// Whether `settings` stores, under `hooks.<event>`, an entry whose matcher (`''` where it has none)
// is `matcher` and whose hooks hold one `is_hook` takes.
fn holds_hook(
    settings: &Map<String, Value>,
    event: &str,
    matcher: &str,
    is_hook: impl Fn(&Value) -> bool,
) -> bool {
    find_claude_setting(settings, &["hooks", event])
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry.get("matcher").map_or(Some(""), Value::as_str) == Some(matcher)
                    && entry
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|hooks| hooks.iter().any(&is_hook))
            })
        })
}

// Whether `hook`, as a settings file stores it, is the listed `config`; where Claude Code blanked
// the listed header values, every member but `headers` is compared.
fn is_stored_hook(hook: &Value, config: &Value, is_headers_redacted: bool) -> bool {
    if !is_headers_redacted {
        return hook == config;
    }
    let without_headers = |hook: &Value| {
        hook.as_object().map(|members| {
            let mut members = members.clone();
            members.remove(HOOK_HEADERS_MEMBER);
            members
        })
    };
    let hook = without_headers(hook);
    hook.is_some() && hook == without_headers(config)
}
