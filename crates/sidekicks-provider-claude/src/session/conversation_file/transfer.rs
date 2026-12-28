//! Claude resumes a complete JSONL chain in the destination project's directory.
//! Message and helper IDs are local to that conversation and stay stable across the move.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Value, json, value::RawValue};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::host_path;
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::import::transfer::{
    ConversationTransfer, MAX_NATIVE_BYTES, MAX_NATIVE_FILES, NativeCapture, NativeFile,
    NativeGuard, NativeHistory, NativeSource, NativeStage, NativeTarget, PreparedHistory,
    visit_records,
};
use sidekicks_provider::installation::{installation_environment, read_build};
use sidekicks_provider::spawned_version::resolve_provider_executable;
use sidekicks_provider::wsl::{CommandCheck, GuestHome, account_guest, inspect};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_workspace::wsl::distribution_place;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::chain::active_chain;
use super::find_claude_conversation_file;
use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::conversation_home::{
    claude_conversation_home_metadata, read_claude_conversation_home,
};
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
use crate::spawn::own_setup::ClaudeConfigAccount;

mod lineage;

const PRIMARY: &str = "conversation";

struct Selected {
    guest: Option<Arc<GuestHome>>,
    folder: Option<ReadFolderSelection>,
    local: PathBuf,
    host: PathBuf,
    build: SpawnedVersionBindingCarriers,
}

struct Transcript<'a> {
    root: &'a NativeStage,
    lineage: lineage::Lineage,
    source: &'a str,
    destination: &'a str,
    working: Option<&'a str>,
    results: Option<&'a str>,
    referenced: BTreeSet<String>,
}

enum Record {
    Lead,
    Helper(SubagentId),
    Metadata(SubagentId),
    Result,
}

type TranscriptFiles = Vec<(PathBuf, PathBuf, Option<SubagentId>)>;

fn transform(
    root: &NativeStage,
    history: &NativeHistory,
    target: NativeTarget,
    host: &Path,
    local: &Path,
    build: SpawnedVersionBindingCarriers,
) -> io::Result<(PreparedHistory, TranscriptFiles)> {
    history.check(&DESCRIPTOR.provider_id(), &build)?;
    if history.records[0] != PRIMARY || !history.records[1..].is_sorted() {
        return Err(invalid());
    }
    let working = target.working_folder()?;
    let id = NativeTarget::identities(root, 1)?[0];
    let project = Path::new("projects").join(project_key(&working));
    let results = local
        .join(&project)
        .join(id.to_string())
        .join("tool-results");
    let results = if distribution_place(target.place.as_ref()).is_some() {
        PathRules::NATIVE.posix_form(&results)
    } else {
        results.to_string_lossy().into_owned()
    };
    let mut prepared = PreparedHistory::new(
        target,
        host,
        vec![id],
        build,
        claude_conversation_home_metadata(local),
    )?;
    let native = id.to_string();
    prepared
        .references
        .insert(history.original.to_string(), native.clone());
    let mut transcript = Transcript {
        root,
        lineage: lineage::Lineage::default(),
        source: &history.original.to_string(),
        destination: &native,
        working: Some(&working),
        results: Some(&results),
        referenced: BTreeSet::new(),
    };
    let mut files = Vec::new();
    let mut paths = HashSet::new();
    let incoming = history.files(root.path()?);
    for (index, key) in history.records.iter().enumerate() {
        if !paths.insert(key.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let kind = record(key)?;
        if matches!(kind, Record::Result) && !transcript.referenced.remove(key) {
            return Err(invalid());
        }
        let path = match &kind {
            Record::Lead => project.join(format!("{native}.jsonl")),
            Record::Helper(_) | Record::Metadata(_) | Record::Result => {
                project.join(&native).join(key)
            }
        };
        let input = NativeHistory::read_file(root, index)?;
        let output = prepared.stage(root, path, |writer| {
            transcript.copy(&input, writer, key, &kind)?;
            input.verify()
        })?;
        match kind {
            Record::Lead => files.push((incoming[index].clone(), output, None)),
            Record::Helper(agent) => files.push((incoming[index].clone(), output, Some(agent))),
            Record::Metadata(_) | Record::Result => {}
        }
    }
    if !transcript.referenced.is_empty() {
        return Err(invalid());
    }
    transcript.lineage.verify()?;
    root.path()?;
    Ok((prepared, files))
}

impl ConversationTransfer for ClaudeDriver {
    fn capture(
        &self,
        source: NativeSource,
        root: StoredTree,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(NativeHistory, NativeGuard), DriverError>> {
        Box::pin(async move {
            let root = NativeStage::new(root, cancel);
            root.check_cancel().map_err(internal)?;
            let original = Uuid::try_parse(&source.native).map_err(internal)?;
            let home = read_claude_conversation_home(&source.runtime_metadata).map_err(internal)?;
            let selected = self
                .transfer_home(&source.account, source.place.as_ref(), home)
                .await?;
            selected.require_idle(self, &source.native).await?;
            let file = find_claude_conversation_file(&selected.host, &source.native)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal(invalid()))?;
            let home = selected.host.clone();
            let native = source.native.clone();
            let build = selected.build.clone();
            let history = run_on_blocking_thread(move || {
                let sidecars = file.with_extension("");
                let mut records = inventory(&home, &sidecars, &root)?;
                let mut transcript = Transcript {
                    root: &root,
                    lineage: lineage::Lineage::default(),
                    source: &native,
                    destination: &native,
                    working: None,
                    results: None,
                    referenced: BTreeSet::new(),
                };
                let mut capture = NativeCapture::new(&home);
                let mut save = |transcript: &mut Transcript<'_>, index, key: &str| {
                    let path = if index == 0 {
                        file.clone()
                    } else {
                        sidecars.join(key)
                    };
                    let input = capture.open(&path)?;
                    NativeHistory::capture_file(&root, index, |writer| {
                        transcript.copy(&input, writer, key, &record(key)?)?;
                        input.verify()
                    })
                };
                for (index, key) in records.iter().enumerate() {
                    save(&mut transcript, index, key)?;
                }
                if inventory(&home, &sidecars, &root)? != records
                    || records.len() + transcript.referenced.len() > MAX_NATIVE_FILES
                {
                    return Err(invalid());
                }
                // Only typed tool results select an external body. Do not import
                // unrelated files a process may have left in the same directory.
                for key in std::mem::take(&mut transcript.referenced) {
                    save(&mut transcript, records.len(), &key)?;
                    records.push(key);
                }
                transcript.lineage.verify()?;
                capture.verify()?;
                root.path()?;
                NativeHistory::new(DESCRIPTOR.provider_id(), &build, original, records)
            })
            .await
            .map_err(internal)?;
            selected.require_idle(self, &source.native).await?;
            Ok((history, NativeGuard::new(selected)))
        })
    }

    fn prepare(
        &self,
        history: NativeHistory,
        target: NativeTarget,
        root: StoredTree,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<PreparedHistory, DriverError>> {
        Box::pin(async move {
            let root = NativeStage::new(root, cancel.clone());
            root.check_cancel().map_err(internal)?;
            let selected = self
                .transfer_home(&target.account, target.place.as_ref(), None)
                .await?;
            history
                .check(&DESCRIPTOR.provider_id(), &selected.build)
                .map_err(internal)?;
            let host = selected.host.clone();
            let local = selected.local.clone();
            let build = selected.build.clone();
            let (prepared, files) = run_on_blocking_thread(move || {
                transform(&root, &history, target, &host, &local, build)
            })
            .await
            .map_err(internal)?;
            for (original, file, helper) in files {
                let (before, chain) = tokio::select! {
                    () = cancel.cancelled() => {
                        return Err(internal(io::Error::from(io::ErrorKind::ConnectionAborted)));
                    }
                    result = async {
                        let before = active_chain(&original, helper.as_ref()).await?;
                        let chain = active_chain(&file, helper.as_ref()).await?;
                        Ok::<_, io::Error>((before, chain))
                    } => result.map_err(internal)?,
                };
                if chain.rows.is_empty()
                    || before.rows.len() != chain.rows.len()
                    || before
                        .rows
                        .iter()
                        .zip(&chain.rows)
                        .any(|(old, new)| old.id != new.id || old.parent != new.parent)
                {
                    return Err(internal(invalid()));
                }
            }
            selected.require_idle(self, &prepared.native).await?;
            if find_claude_conversation_file(&selected.host, &prepared.native)
                .await
                .map_err(internal)?
                .is_some()
            {
                return Err(internal(io::Error::from(io::ErrorKind::AlreadyExists)));
            }
            Ok(prepared)
        })
    }

    fn activate(
        &self,
        prepared: PreparedHistory,
        root: StoredTree,
        _payer: ProviderAccountId,
        repair: Option<NativeHistory>,
    ) -> BoxFuture<'_, Result<PlacedPath, DriverError>> {
        Box::pin(async move {
            let mut root = NativeStage::new(root, CancellationToken::new());
            let target = &prepared.target;
            let selected = self
                .transfer_home(&target.account, target.place.as_ref(), None)
                .await?;
            selected.require_idle(self, &prepared.native).await?;
            let host = selected.host.clone();
            let build = selected.build.clone();
            let native = prepared.native.clone();
            let local = selected.local.clone();
            let home = run_on_blocking_thread(move || {
                if let Some(history) = repair {
                    root.repair(&prepared);
                    if transform(
                        &root,
                        &history,
                        prepared.target.clone(),
                        &host,
                        &local,
                        build.clone(),
                    )?
                    .0 != prepared
                    {
                        return Err(invalid());
                    }
                }
                prepared.publish(&root, &host, &build)?;
                Ok(prepared.home)
            })
            .await
            .map_err(internal)?;
            let file = find_claude_conversation_file(&selected.host, &native)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal(invalid()))?;
            if active_chain(&file, None)
                .await
                .map_err(internal)?
                .rows
                .is_empty()
            {
                return Err(internal(invalid()));
            }
            selected.require_idle(self, &native).await?;
            Ok(home)
        })
    }
}

impl ClaudeDriver {
    async fn transfer_home(
        &self,
        account: &ProviderAccountId,
        place: Option<&Place>,
        original: Option<PathBuf>,
    ) -> Result<Selected, DriverError> {
        let sources = &self.sources;
        let search = &sources.command_search;
        let mut guest = match distribution_place(place) {
            Some(place) => Some(
                account_guest(
                    &sources.spawner,
                    search,
                    &DESCRIPTOR,
                    place,
                    Some((account, &sources.ports.provider_account_registry)),
                )
                .await?,
            ),
            None => None,
        };
        let local = match &original {
            Some(home) => home.clone(),
            None => sources.bound_home(account, guest.as_deref())?,
        };
        let owner = sources
            .check_conversation_home(&local, guest.as_deref())
            .await?;
        if original.is_none()
            && (owner.id() != account || !matches!(owner, ClaudeConfigAccount::Registered(_)))
        {
            return Err(internal(invalid()));
        }
        let folder = owner.retain(&sources.data_folder, guest.as_mut()).await?;
        let host = host_path(distribution_place(place), &local);
        let checked = if let Some(guest) = &guest {
            inspect(
                &sources.spawner,
                &guest.place,
                &DESCRIPTOR,
                guest.command.as_deref(),
                CommandCheck::Requested,
                None,
            )
            .await
            .map_err(internal)?
            .into_build()
            .map_err(internal)?
            .ok_or_else(|| internal(io::Error::from(io::ErrorKind::NotFound)))?
        } else {
            let environment = installation_environment(
                &sources.base_environment.snapshot(),
                &DESCRIPTOR,
                &sources.data_folder,
            )
            .await
            .map_err(internal)?;
            let command = search.native_command(&DESCRIPTOR).await?;
            let executable = resolve_provider_executable(
                search,
                &DESCRIPTOR,
                command,
                environment,
                &sources.home_folder,
            )
            .await?;
            read_build(
                &sources.spawner,
                executable,
                &DESCRIPTOR,
                &sources.home_folder,
                &sources.data_folder,
                None,
            )
            .await
            .map_err(internal)?
        };
        let build = SpawnedVersionBindingCarriers {
            cli_version: checked.version_report(&DESCRIPTOR),
            resolved_executable_path: checked.target.resolved_path,
        };
        Ok(Selected {
            guest,
            folder,
            local,
            host,
            build,
        })
    }
}

impl Selected {
    async fn require_idle(&self, driver: &ClaudeDriver, native: &str) -> Result<(), DriverError> {
        driver
            .sources
            .require_unused(&self.local, native, self.guest.clone())
            .await?;
        if let Some(folder) = &self.folder {
            folder.verify().await.map_err(internal)?;
        }
        Ok(())
    }
}

// Project key algorithm from claude-agent-sdk-rust 3.0.0, see the crate's MIT notice.
fn project_key(directory: &str) -> String {
    let mut slug = String::new();
    let mut hash = 0i32;
    for unit in directory.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(i32::from(unit));
        let ascii = u8::try_from(unit).ok().filter(u8::is_ascii_alphanumeric);
        slug.push(ascii.map_or('-', char::from));
    }
    if slug.len() > 200 {
        slug.truncate(200);
        slug.push('-');
        let mut number = hash.unsigned_abs();
        let mut digits = Vec::new();
        loop {
            digits.push(char::from_digit(number % 36, 36).expect("the remainder is below 36"));
            number /= 36;
            if number == 0 {
                break;
            }
        }
        slug.extend(digits.into_iter().rev());
    }
    slug
}

fn inventory(home: &Path, sidecars: &Path, stage: &NativeStage) -> io::Result<Vec<String>> {
    let mut keys = vec![PRIMARY.to_owned()];
    let root = CopyRoot::open(home)?;
    let mut pending = vec!["subagents".to_owned()];
    while let Some(key) = pending.pop() {
        stage.check_cancel()?;
        let Some(folder) = root.folder_if_present(&sidecars.join(&key))? else {
            continue;
        };
        for name in folder.entry_names()? {
            stage.check_cancel()?;
            let name = name?;
            let name = name.to_str().ok_or_else(invalid)?;
            let key = format!("{key}/{name}");
            if key.len() > 512 || keys.len() + pending.len() >= MAX_NATIVE_FILES {
                return Err(invalid());
            }
            if sidekicks_platforms::entry_identity(&sidecars.join(&key))?.is_folder {
                pending.push(key);
            } else {
                record(&key)?;
                keys.push(key);
            }
        }
    }
    keys[1..].sort();
    Ok(keys)
}

fn record(key: &str) -> io::Result<Record> {
    if key == PRIMARY {
        return Ok(Record::Lead);
    }
    if key
        .split('/')
        .any(|part| PathRules::Windows.safe_file_name(part) != part)
    {
        return Err(invalid());
    }
    let mut parts = key.split('/');
    let directory = parts.next().ok_or_else(invalid)?;
    let name = parts.next_back().ok_or_else(invalid)?;
    let safe = |name: &str| {
        !name.is_empty()
            && name.len() <= 255
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if !parts.all(safe) {
        return Err(invalid());
    }
    match directory {
        "subagents" => {
            let agent = name.strip_prefix("agent-").ok_or_else(invalid)?;
            let transcript = agent.strip_suffix(".jsonl");
            let id = transcript
                .or_else(|| agent.strip_suffix(".meta.json"))
                .filter(|id| safe(id) && id.len() <= 128 && !id.eq_ignore_ascii_case("model-calls"))
                .ok_or_else(invalid)?;
            let id = SubagentId::new(id.to_owned()).map_err(io::Error::other)?;
            return Ok(if transcript.is_some() {
                Record::Helper(id)
            } else {
                Record::Metadata(id)
            });
        }
        "tool-results"
            if name.rsplit_once('.').is_some_and(|(id, extension)| {
                safe(id) && matches!(extension, "txt" | "json" | "jsonl")
            }) =>
        {
            return Ok(Record::Result);
        }
        _ => {}
    }
    Err(invalid())
}

impl Transcript<'_> {
    fn copy(
        &mut self,
        file: &NativeFile,
        writer: &mut dyn Write,
        key: &str,
        kind: &Record,
    ) -> io::Result<()> {
        match kind {
            Record::Result => {
                let mut input = file.reader().take(MAX_NATIVE_BYTES + 1);
                if io::copy(&mut input, writer)? > MAX_NATIVE_BYTES {
                    return Err(invalid());
                }
                return Ok(());
            }
            Record::Metadata(agent) => {
                let mut bytes = Vec::new();
                file.reader()
                    .take(1024 * 1024 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > 1024 * 1024 {
                    return Err(invalid());
                }
                let mut meta: Value = serde_json::from_slice(&bytes)?;
                self.lineage
                    .metadata(key, agent.as_str(), self.source, &meta)?;
                let meta = meta.as_object_mut().ok_or_else(invalid)?;
                meta.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "agentId"
                            | "parentAgentId"
                            | "agentType"
                            | "toolUseId"
                            | "description"
                            | "name"
                    )
                });
                serde_json::to_writer(writer, meta)?;
                return Ok(());
            }
            Record::Helper(agent) => self.lineage.transcript(key, agent.as_str())?,
            Record::Lead => {}
        }
        visit_records(file.reader(), CLAUDE_OUTPUT_LINE_MAX_BYTES, |bytes, _| {
            self.root.check_cancel()?;
            let mut row: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(bytes)?;
            let text = |key: &str| -> io::Result<Option<String>> {
                row.get(key)
                    .map(|value| serde_json::from_str(value.get()))
                    .transpose()
                    .map_err(io::Error::other)
            };
            let row_type = text("type")?.ok_or_else(invalid)?;
            let native = text("sessionId")?;
            if native.as_deref().is_some_and(|id| id != self.source) {
                return Err(invalid());
            }
            if let Record::Helper(agent) = kind
                && text("agentId")?
                    .as_deref()
                    .is_some_and(|id| id != agent.as_str())
            {
                return Err(invalid());
            }
            if row
                .get("parentUuid")
                .is_some_and(|value| value.get() != "null")
                && text("parentUuid")?.as_deref().is_none_or(str::is_empty)
            {
                return Err(invalid());
            }
            if row_type == "system" && text("subtype")?.as_deref() == Some("compact_boundary") {
                self.lineage.boundary(kind);
                if let Some(metadata) = row.get("compactMetadata").filter(|v| v.get() != "null") {
                    check_boundary(metadata)?;
                }
            }
            match row_type.as_str() {
                "session-owner"
                    if row
                        .get("restricted")
                        .is_some_and(|value| !matches!(value.get(), "null" | "[]")) =>
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                "user" | "assistant" => {
                    if native.is_none() || text("uuid")?.as_deref().is_none_or(str::is_empty) {
                        return Err(invalid());
                    }
                    self.lineage.message(kind, &row_type, &row)?;
                }
                "attachment"
                | "system"
                | "progress"
                | "summary"
                | "last-prompt"
                | "custom-title"
                | "ai-title"
                | "content-replacement"
                | "tools-used"
                | "history-suppression"
                | "derived-from"
                | "ended-by-model"
                | "tag"
                | "goal"
                | "pr-link"
                | "data-flow-records"
                | "data-flow-incomplete"
                | "isolation-latch"
                | "atis-latch" => {}
                _ if row.contains_key("message") || row.contains_key("compactMetadata") => {
                    return Err(invalid());
                }
                _ => return Ok(true),
            }
            for key in [
                "permissionMode",
                "permissionContext",
                "permissions",
                "allowedTools",
                "sessionEnvironment",
                "hooks",
                "settings",
                "accountUuid",
                "organizationUuid",
                "worktreeSession",
                "cwd",
                "relocatedCwd",
                "apiKey",
                "accessToken",
                "credential",
                "credentials",
                "oauthToken",
                "refreshToken",
                "auth",
                "authorization",
                "env",
                "environment",
                "mcpServers",
                "permissionUpdates",
                "permissionRules",
                "sessionKind",
                "entrypointInherited",
                "nestedSession",
                "slug",
            ] {
                row.remove(key);
            }
            row.insert(
                "sessionId".into(),
                serde_json::value::to_raw_value(self.destination)?,
            );
            if let Some(working) = self.working {
                row.insert("cwd".into(), serde_json::value::to_raw_value(working)?);
            }
            rebase_results(&mut row, self.results, &mut self.referenced)?;
            let line = serde_json::to_vec(&row)?;
            if line.len() > CLAUDE_OUTPUT_LINE_MAX_BYTES {
                return Err(invalid());
            }
            writer.write_all(&line)?;
            writer.write_all(b"\n")?;
            Ok(true)
        })?;
        if matches!(kind, Record::Lead)
            && let Some(working) = self.working
        {
            let mark = json!({
                "type":"relocated", "sessionId": self.destination, "relocatedCwd": working,
            });
            writeln!(writer, "{mark}")?;
        }
        Ok(())
    }
}

// The ordinary chain reader tolerates damaged optional fields. A transfer may
// not turn a boundary preserving messages into a plain cut by ignoring them.
fn check_boundary(raw: &RawValue) -> io::Result<()> {
    let metadata: Value = serde_json::from_str(raw.get())?;
    let object = metadata.as_object().ok_or_else(invalid)?;
    let valid = |id: &Value| id.as_str().is_some_and(|id| !id.is_empty());
    if let Some(messages) = object.get("preservedMessages").filter(|v| !v.is_null())
        && (!valid(&messages["anchorUuid"])
            || !messages["uuids"]
                .as_array()
                .is_some_and(|ids| ids.iter().all(valid)))
    {
        return Err(invalid());
    }
    if let Some(segment) = object.get("preservedSegment").filter(|v| !v.is_null())
        && !["anchorUuid", "headUuid", "tailUuid"]
            .iter()
            .all(|key| valid(&segment[*key]))
    {
        return Err(invalid());
    }
    Ok(())
}

fn rebase_results(
    row: &mut BTreeMap<String, Box<RawValue>>,
    results: Option<&str>,
    referenced: &mut BTreeSet<String>,
) -> io::Result<()> {
    let Some(body) = row
        .get_mut("message")
        .filter(|body| body.get().contains("<persisted-output>"))
    else {
        return Ok(());
    };
    let mut message: Value = serde_json::from_str(body.get())?;
    let mut changed = false;
    if let Some(blocks) = message["content"].as_array_mut() {
        for block in blocks {
            if block["type"] != "tool_result" {
                continue;
            }
            let Some(content) = block["content"].as_str() else {
                continue;
            };
            if !content.trim_start().starts_with("<persisted-output>") {
                continue;
            }
            let (prefix, suffix) = content
                .split_once("Full output saved to: ")
                .ok_or_else(invalid)?;
            let (path, rest) = suffix.split_once('\n').ok_or_else(invalid)?;
            let (_, name) = path.trim().rsplit_once(['/', '\\']).ok_or_else(invalid)?;
            let key = format!("tool-results/{name}");
            if !matches!(record(&key)?, Record::Result) || referenced.len() >= MAX_NATIVE_FILES {
                return Err(invalid());
            }
            referenced.insert(key);
            let Some(results) = results else {
                continue;
            };
            let path = if results.starts_with('/') {
                format!("{results}/{name}")
            } else {
                Path::new(results).join(name).to_string_lossy().into_owned()
            };
            block["content"] = json!(format!("{prefix}Full output saved to: {path}\n{rest}"));
            changed = true;
        }
    }
    if changed {
        *body = serde_json::value::to_raw_value(&message)?;
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
