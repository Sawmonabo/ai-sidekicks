//! A project's own Codex config, `<root>/.codex/config.toml`, edited one server's table at a time
//! in place. Preserve comments and line endings outside the edit. Check the project,
//! the config folder and the exact contents again just before publication.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_platforms::{
    ConditionalWrite, DirectoryIdentity, HeldFolder, check_no_nested_mounts, contains_location,
    file_facts_of, real_path,
};
use sidekicks_provider::driver::mcp_server::write::McpConfigSelection;
use sidekicks_std::file::atomic_write::{AtomicWriteError, write_and_flush_while};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::file::real_location::real_location;
use tokio_util::sync::CancellationToken;
use toml_edit::ser::ValueSerializer;
use toml_edit::{Document, Item, Table};

use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::rules::CODEX_PROJECT_SETTINGS_FOLDER;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::toml_input::TomlInput;
use crate::transport::socket::CODEX_MAX_RECEIVED_MESSAGE_BYTES;

/// The mode a project config the daemon makes is created with, less the umask: the person's to
/// edit, the repository's to read, as a file a person makes would be.
const PROJECT_CONFIG_FILE_MODE: u32 = 0o644;

/// One project's Codex config as one read found it, the base an edit is written over. It has no
/// `Debug`, since the config's bytes can hold a server's environment values or token.
pub(super) struct CodexProjectFile {
    /// Keep the project's chosen spelling as well as the directory it actually named.
    project: PathBuf,
    personal: PathBuf,
    root: PathBuf,
    held_root: HeldFolder,
    /// The project's own `.codex` directory if it already exists.
    folder: Option<HeldFolder>,
    /// The file's bytes and identity; `None` where no file stood.
    read: Option<FileSnapshot>,
}

/// One edit to one server's table.
#[derive(Serialize, Deserialize)]
pub(super) enum CodexProjectServerEdit {
    /// Writes each named member with its value, or removes it where the value is `None`; members
    /// not named stay as they are. The table is made where the file has none.
    Set(Vec<(String, Option<Value>)>),
    /// Takes the server's table out.
    Remove,
}

/// What an edit did to the file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CodexProjectFileEdit {
    /// The edited file took the old one's place.
    Written(String),
    /// The edit changes nothing, so nothing was written.
    Unchanged,
    /// The file changed since the read, so nothing was written and it stays as the other writer
    /// left it.
    FileChanged,
}

/// Why a project config could not be read or edited. No variant's words carry a value or the
/// file's text.
#[derive(Debug, thiserror::Error)]
pub(super) enum CodexProjectFileError {
    /// The file stands but could not be read.
    #[error("the project's Codex config could not be read")]
    Read(#[source] io::Error),
    /// The file is not TOML Codex could read, at `line` where the parser names one.
    #[error("the project's Codex config is not valid TOML{}", line_note(*.line))]
    NotToml {
        /// The line, counted from 1, the parser stopped at.
        line: Option<usize>,
    },
    /// Refuse to redirect a project edit into a personal configuration folder.
    #[error("the project config folder is not separate from the personal config")]
    PersonalFolder,
    /// The edited document cannot be read within the provider's size bound.
    #[error("the edited project config would be too large")]
    TooLarge,
    /// `mcp_servers` is something other than a table, which an edit cannot write into without
    /// taking the person's value away.
    #[error("`mcp_servers` in the project's Codex config is not a table")]
    ServersNotATable,
    /// The server's entry is something other than a table, which an edit cannot write into
    /// without taking the person's value away.
    #[error("the server's entry in the project's Codex config is not a table")]
    ServerEntryNotATable,
    /// A member's value has no TOML form, such as a `null`.
    #[error("the value of `{member}` cannot be written as TOML")]
    UnwritableValue {
        /// The member whose value was refused.
        member: String,
        /// The serializer's refusal, which names the value's kind, never the value.
        #[source]
        failure: toml_edit::ser::Error,
    },
    /// Making the `.codex` folder failed; no file was made.
    #[error("the project's `.codex` folder could not be made")]
    Folder(#[source] io::Error),
    /// The rename landed but the new revision or its durability could not be confirmed.
    #[error("the project configuration was written but could not be confirmed")]
    Confirmation(#[source] io::Error),
    /// Staging, publishing or confirming a durable edit failed.
    #[error("the project's Codex config could not be written")]
    Write(#[source] AtomicWriteError),
}

impl CodexProjectFile {
    /// Follow links to the project itself, never to its settings folder or file.
    /// Refuse a project whose settings would edit the person's own Codex home.
    pub(super) fn read(
        project: &Path,
        selected: &Path,
        personal: &Path,
    ) -> Result<CodexProjectFile, CodexProjectFileError> {
        let root = real_path(project).map_err(CodexProjectFileError::Read)?;
        if root != selected {
            return Err(CodexProjectFileError::Read(io::ErrorKind::NotFound.into()));
        }
        let held_root = HeldFolder::open(&root).map_err(CodexProjectFileError::Read)?;
        let folder = root.join(CODEX_PROJECT_SETTINGS_FOLDER);
        let path = folder.join(CODEX_CONFIG_FILE_NAME);
        if !separate_config(personal, &folder).map_err(CodexProjectFileError::Read)? {
            return Err(CodexProjectFileError::PersonalFolder);
        }
        held_root
            .require_named_entry(&root)
            .map_err(CodexProjectFileError::Read)?;
        let mut config = CodexProjectFile {
            project: project.to_owned(),
            personal: personal.to_owned(),
            root,
            held_root,
            folder: None,
            read: None,
        };
        match fs::symlink_metadata(&folder) {
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(config),
            Err(error) => return Err(CodexProjectFileError::Read(error)),
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(CodexProjectFileError::Read(
                    io::ErrorKind::InvalidData.into(),
                ));
            }
        }
        let held = HeldFolder::open(&folder).map_err(CodexProjectFileError::Read)?;
        held.require_named_entry(&folder)
            .map_err(CodexProjectFileError::Read)?;
        check_no_nested_mounts(&folder).map_err(CodexProjectFileError::Read)?;
        config.read = FileSnapshot::read_isolated(&held, &path, CODEX_MAX_RECEIVED_MESSAGE_BYTES)
            .map_err(CodexProjectFileError::Read)?;
        config
            .held_root
            .require_named_entry(&config.root)
            .map_err(CodexProjectFileError::Read)?;
        config.folder = Some(held);
        Ok(config)
    }

    /// A present project configuration must have a matching provider layer.
    pub(super) fn has_file(&self) -> bool {
        self.read.is_some()
    }

    /// The resolved settings location used to match a provider layer through a project link.
    pub(super) fn folder(&self) -> PathBuf {
        self.root.join(CODEX_PROJECT_SETTINGS_FOLDER)
    }

    /// Bind an observation across requests to these directories and the exact bytes.
    /// Handles remain open throughout the final local comparison and publication.
    pub(super) fn version(&self) -> io::Result<(String, McpConfigSelection)> {
        if real_path(&self.project)? != self.root {
            return Err(io::ErrorKind::NotFound.into());
        }
        let root = DirectoryIdentity::read(&self.root)?;
        self.held_root.require_identity(&self.root, root)?;
        let folder = self.folder();
        if !separate_config(&self.personal, &folder)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        let directory = self
            .folder
            .as_ref()
            .map(|held| {
                let identity = DirectoryIdentity::read(&folder)?;
                held.require_identity(&folder, identity)?;
                Ok::<_, io::Error>(identity)
            })
            .transpose()?;
        if root.is_ambiguous() || directory.is_some_and(DirectoryIdentity::is_ambiguous) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let facts = self
            .read
            .as_ref()
            .map(|file| file_facts_of(file.file()))
            .transpose()?;
        let path = folder.join(CODEX_CONFIG_FILE_NAME);
        let current = match (&self.folder, &self.read) {
            (Some(parent), Some(file)) => file.matches_isolated(parent, &path)?,
            (Some(parent), None) => parent
                .open_isolated_file(&folder, Path::new(CODEX_CONFIG_FILE_NAME))?
                .is_none(),
            (None, None) => match fs::symlink_metadata(&folder) {
                Ok(_) => false,
                Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                Err(error) => return Err(error),
            },
            (None, Some(_)) => false,
        };
        if !current {
            return Err(io::ErrorKind::NotFound.into());
        }
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(&self.root, root))?;
        let selection = McpConfigSelection::Folder {
            location: *hash.finalize().as_bytes(),
            directory,
        };
        serde_json::to_writer(&mut hash, &(directory, facts))?;
        if let Some(file) = &self.read {
            hash.update(&file.bytes);
        }
        Ok((hash.finalize().to_hex().to_string(), selection))
    }

    /// Read the exact table, refusing malformed TOML or a non-table entry.
    pub(super) fn server(&self, name: &str) -> Result<Option<Value>, CodexProjectFileError> {
        let Some(file) = &self.read else {
            return Ok(None);
        };
        let text = config_text(&file.bytes)?;
        let config: Value =
            toml::from_str(text).map_err(|failure| CodexProjectFileError::NotToml {
                line: failure
                    .span()
                    .map(|span| line_at(text.as_bytes(), span.start)),
            })?;
        let Some(servers) = config.get(MCP_SERVERS_KEY) else {
            return Ok(None);
        };
        let servers = servers
            .as_object()
            .ok_or(CodexProjectFileError::ServersNotATable)?;
        match servers.get(name) {
            Some(entry) if !entry.is_object() => Err(CodexProjectFileError::ServerEntryNotATable),
            entry => Ok(entry.cloned()),
        }
    }

    /// Applies `edit` to `server_name`'s table and writes the file back only while it still
    /// matches what the read found; a file made since a read that found none counts as changed
    /// too. Fails as the parse, a value's form or the write fails.
    pub(super) fn edit_server(
        mut self,
        server_name: &McpServerName,
        edit: CodexProjectServerEdit,
        cancelled: &CancellationToken,
    ) -> Result<CodexProjectFileEdit, CodexProjectFileError> {
        let server_name = server_name.as_str();
        let bytes = self.read.as_ref().map_or(&[][..], |read| &read.bytes[..]);
        let text = config_text(bytes)?;
        let mut rendered = edit_document(text, server_name, edit)?;
        if bytes.starts_with(b"\xef\xbb\xbf") {
            rendered.insert(0, '\u{feff}');
        }
        if rendered.len() > CODEX_MAX_RECEIVED_MESSAGE_BYTES {
            return Err(CodexProjectFileError::TooLarge);
        }
        let changed = rendered.as_bytes() != bytes;
        let folder = self.root.join(CODEX_PROJECT_SETTINGS_FOLDER);
        let path = folder.join(CODEX_CONFIG_FILE_NAME);
        let mut selected = self.folder;
        let old = self.read;
        let root = &self.root;
        let check_project = || {
            if real_path(&self.project)? != *root || !separate_config(&self.personal, &folder)? {
                return Ok(false);
            }
            self.held_root.require_named_entry(root)?;
            Ok(!cancelled.is_cancelled())
        };
        if !check_project().map_err(CodexProjectFileError::Read)? {
            return Ok(CodexProjectFileEdit::FileChanged);
        }
        let create_folder = selected.is_none() && changed;
        if create_folder {
            match self
                .held_root
                .create_held_private_child(root, CODEX_PROJECT_SETTINGS_FOLDER.as_ref())
            {
                Ok(held) => selected = Some(held),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Ok(CodexProjectFileEdit::FileChanged);
                }
                Err(error) => return Err(CodexProjectFileError::Folder(error)),
            }
        }
        let Some(parent) = selected.as_ref() else {
            return match fs::symlink_metadata(&folder) {
                Ok(_) => Ok(CodexProjectFileEdit::FileChanged),
                Err(gone) if gone.kind() == io::ErrorKind::NotFound => {
                    Ok(CodexProjectFileEdit::Unchanged)
                }
                Err(error) => Err(CodexProjectFileError::Read(error)),
            };
        };
        let publication = match &old {
            Some(read) => ConditionalWrite::Replace(read.file()),
            None => ConditionalWrite::Create(PROJECT_CONFIG_FILE_MODE),
        };
        let is_current = || {
            if let Some(held) = &old {
                if !held.matches_isolated(parent, &path)? {
                    return Ok(false);
                }
            } else if parent
                .open_isolated_file(&folder, Path::new(CODEX_CONFIG_FILE_NAME))?
                .is_some()
            {
                return Ok(false);
            }
            parent.require_named_entry(&folder)?;
            check_project()
        };
        if !changed {
            return Ok(if is_current().map_err(CodexProjectFileError::Read)? {
                CodexProjectFileEdit::Unchanged
            } else {
                CodexProjectFileEdit::FileChanged
            });
        }
        let Some(written) = write_and_flush_while(
            &path,
            rendered.as_bytes(),
            parent,
            publication,
            is_current,
            || !cancelled.is_cancelled(),
        )
        .map_err(CodexProjectFileError::Write)?
        else {
            return Ok(CodexProjectFileEdit::FileChanged);
        };
        if create_folder {
            self.held_root
                .flush(root)
                .map_err(CodexProjectFileError::Confirmation)?;
        }
        self.read = Some(written);
        self.folder = selected;
        self.version()
            .map(|(version, _)| CodexProjectFileEdit::Written(version))
            .map_err(CodexProjectFileError::Confirmation)
    }
}

// Never turn a project edit into a personal edit through a dotfiles link.
// A dangling personal link is ambiguous, so do not create its potential target.
fn separate_config(personal: &Path, folder: &Path) -> io::Result<bool> {
    let home = real_location(personal)?;
    if sidekicks_platforms::distribution_of(&home).is_some() || contains_location(&home, folder)? {
        return Ok(false);
    }
    let config = home.join(CODEX_CONFIG_FILE_NAME);
    match fs::symlink_metadata(&config) {
        Ok(_) => {
            let Ok(selected) = real_path(&config) else {
                return Ok(false);
            };
            Ok(sidekicks_platforms::distribution_of(&selected).is_none()
                && !contains_location(&selected, &folder.join(CODEX_CONFIG_FILE_NAME))?)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn config_text(bytes: &[u8]) -> Result<&str, CodexProjectFileError> {
    let text = std::str::from_utf8(bytes).map_err(|failure| CodexProjectFileError::NotToml {
        line: Some(line_at(bytes, failure.valid_up_to())),
    })?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(text))
}

// `text` with `edit` applied to `server_name`'s table, every byte outside that table as it was.
fn edit_document(
    text: &str,
    server_name: &str,
    edit: CodexProjectServerEdit,
) -> Result<String, CodexProjectFileError> {
    let original = parse(text)?;
    let mut document = original.clone().into_mut();
    match edit {
        CodexProjectServerEdit::Set(members) => {
            // Implicit, so a servers' table the edit makes renders no header of its own.
            let servers = document
                .entry(MCP_SERVERS_KEY)
                .or_insert_with(|| {
                    let mut servers = Table::new();
                    servers.set_implicit(true);
                    Item::Table(servers)
                })
                .as_table_like_mut()
                .ok_or(CodexProjectFileError::ServersNotATable)?;
            if !servers.contains_key(server_name) {
                // One key, so a name holding a dot renders quoted rather than as a path.
                servers.insert(server_name, Item::Table(Table::new()));
            }
            let server = servers
                .get_mut(server_name)
                .and_then(Item::as_table_like_mut)
                .ok_or(CodexProjectFileError::ServerEntryNotATable)?;
            for (member, value) in members {
                let Some(value) = value else {
                    server.remove(&member);
                    continue;
                };
                let mut written = match TomlInput(&value).serialize(ValueSerializer::new()) {
                    Ok(written) => written,
                    Err(failure) => {
                        return Err(CodexProjectFileError::UnwritableValue { member, failure });
                    }
                };
                match server.get_mut(&member) {
                    // The member's key and the comment after its value stay as written.
                    Some(Item::Value(standing)) => {
                        *written.decor_mut() = standing.decor().clone();
                        *standing = written;
                    }
                    _ => {
                        server.insert(&member, Item::Value(written));
                    }
                }
            }
        }
        CodexProjectServerEdit::Remove => {
            let Some(servers) = document.get_mut(MCP_SERVERS_KEY) else {
                return Ok(text.to_owned());
            };
            let servers = servers
                .as_table_like_mut()
                .ok_or(CodexProjectFileError::ServersNotATable)?;
            let Some(entry) = servers.get(server_name) else {
                return Ok(text.to_owned());
            };
            if entry.as_table_like().is_none() {
                return Err(CodexProjectFileError::ServerEntryNotATable);
            }
            servers.remove(server_name);
        }
    }
    // Rendering the complete document can reorder unrelated dotted keys. Copy only
    // this declaration's statements back, leaving comments outside their spans alone.
    let written = document.to_string();
    let edited = parse(&written)?;
    let mut old = statements(&original, server_name);
    let new = statements(&edited, server_name);
    let newline = if text
        .split_once('\n')
        .is_some_and(|(line, _)| line.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    // Keep each surviving statement in its own slot. Insert new keys after
    // the preceding statement in their table, never across another header.
    let positions: BTreeMap<_, _> = old
        .iter()
        .enumerate()
        .map(|(index, statement)| (&statement.path, index))
        .collect();
    let mut replacements = vec![String::new(); old.len().max(1)];
    let mut slot = 0;
    let removing = new.is_empty();
    for statement in new {
        let value = &written[statement.range];
        if let Some(&index) = positions.get(&statement.path) {
            slot = index;
            let original = &text[old[index].range.clone()];
            if original.replace("\r\n", "\n") == value {
                replacements[slot].push_str(original);
                continue;
            }
        }
        if newline == "\r\n" {
            replacements[slot].push_str(&value.replace('\n', newline));
        } else {
            replacements[slot].push_str(value);
        }
    }
    let mut rendered = String::with_capacity(text.len());
    if let Some(first) = old.first_mut() {
        if removing && text[..first.range.start].ends_with(&newline.repeat(2)) {
            // A new table gets a separating blank line. Remove just that separator.
            first.range.start -= newline.len();
        }
        let mut end = 0;
        for (statement, replacement) in old.into_iter().zip(replacements) {
            rendered.push_str(&text[end..statement.range.start]);
            rendered.push_str(&replacement);
            end = statement.range.end;
        }
        rendered.push_str(&text[end..]);
    } else if removing {
        return Ok(text.to_owned());
    } else {
        rendered.push_str(text);
        if !text.is_empty() {
            if !text.ends_with('\n') {
                rendered.push_str(newline);
            }
            rendered.push_str(newline);
        }
        rendered.push_str(&replacements[0]);
    }
    if !text.is_empty() && !text.ends_with('\n') && rendered.ends_with(newline) {
        rendered.truncate(rendered.len() - newline.len());
    }
    // A splice must have precisely the meaning of the structured edit, even when
    // sub-tables and dotted assignments were interleaved with other declarations.
    let read = |input: &str| {
        toml::from_str::<toml::Table>(input).map_err(|failure| CodexProjectFileError::NotToml {
            line: failure
                .span()
                .map(|span| line_at(input.as_bytes(), span.start)),
        })
    };
    if read(&rendered)? != read(&written)? {
        return Err(CodexProjectFileError::NotToml { line: None });
    }
    Ok(rendered)
}

fn parse(text: &str) -> Result<Document<&str>, CodexProjectFileError> {
    Document::parse(text).map_err(|failure| CodexProjectFileError::NotToml {
        line: failure
            .span()
            .map(|span| line_at(text.as_bytes(), span.start)),
    })
}

struct Statement {
    // A path relative to the named server. Array elements use their index.
    path: Vec<String>,
    range: Range<usize>,
}

// Table spans cover the header, value spans include multiline strings and arrays.
// Expand only to the containing statement, never to a preceding comment or table.
fn statements(document: &Document<&str>, server: &str) -> Vec<Statement> {
    let mut ranges = Vec::new();
    let text = document.raw();
    let Some(servers) = document.as_table().get(MCP_SERVERS_KEY) else {
        return ranges;
    };
    if let Some(table) = servers.as_table() {
        if let Some(entry) = table.get(server) {
            entry_ranges(entry, &mut Vec::new(), &mut ranges);
        }
    } else if let Some(range) = servers.span() {
        // All servers declared in a single inline table share one assignment.
        ranges.push(Statement {
            path: Vec::new(),
            range,
        });
    }
    for Statement { range, .. } in &mut ranges {
        range.start = text[..range.start].rfind('\n').map_or(0, |index| index + 1);
        range.end = text[range.end..]
            .find('\n')
            .map_or(text.len(), |index| range.end + index + 1);
    }
    ranges.sort_unstable_by_key(|statement| statement.range.start);
    ranges
}

fn entry_ranges(item: &Item, path: &mut Vec<String>, ranges: &mut Vec<Statement>) {
    match item {
        Item::Table(table) => table_ranges(table, path, ranges),
        Item::ArrayOfTables(tables) => {
            for (index, table) in tables.iter().enumerate() {
                path.push(index.to_string());
                table_ranges(table, path, ranges);
                path.pop();
            }
        }
        Item::Value(value) => {
            if let Some(range) = value.span() {
                ranges.push(Statement {
                    path: path.clone(),
                    range,
                });
            }
        }
        Item::None => {}
    }
}

fn table_ranges(table: &Table, path: &mut Vec<String>, ranges: &mut Vec<Statement>) {
    if !table.is_implicit()
        && let Some(range) = table.span()
    {
        ranges.push(Statement {
            path: path.clone(),
            range,
        });
    }
    for (key, item) in table {
        path.push(key.to_owned());
        entry_ranges(item, path, ranges);
        path.pop();
    }
}

// The line, counted from 1, the byte at `offset` sits on.
fn line_at(bytes: &[u8], offset: usize) -> usize {
    memchr::memchr_iter(b'\n', &bytes[..offset.min(bytes.len())]).count() + 1
}

fn line_note(line: Option<usize>) -> String {
    line.map_or_else(String::new, |line| format!(" at line {line}"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_platforms::{create_new_file, has_file_mode};
    use toml_edit::DocumentMut;

    use super::{CodexProjectFile, CodexProjectFileEdit, CodexProjectServerEdit};

    // A hand-written project config: a top comment, a table before the servers, a server with
    // comments after its values, and a table after them behind its own comment.
    const COMMENTED_CONFIG: &str = r#"# The project's own Codex settings.
model = "o4"

[profiles.fast]
model = "o4-mini" # the quick one

[mcp_servers.other]
command = "other-server" # started per session
args = ["--port", "4000"]  # spaced on purpose

# What the sandbox may reach.
[sandbox_workspace_write]
network_access = false
"#;

    // An add and a remove keep every comment and byte outside the server's table, the file keeps
    // its permissions, and a name holding a dot stays one key. Killed by a whole-file rewrite
    // through a serde round trip, which drops the comments; by a write that takes a fixed mode or
    // the umask's; and by a name split at its dot.
    #[test]
    fn an_edit_changes_only_the_servers_table_and_keeps_the_files_permissions() {
        let root = tempfile::tempdir().expect("a scratch project");
        let path = config_path(root.path());
        fs::create_dir(path.parent().expect("the config's folder")).expect("the folder is made");
        create_new_file(&path, 0o640)
            .expect("the config is made")
            .write_all(COMMENTED_CONFIG.as_bytes())
            .expect("the config is written");

        let added = edit(root.path(), "github", github_members());

        assert!(matches!(added, CodexProjectFileEdit::Written(_)));
        let text = fs::read_to_string(&path).expect("the config reads back");
        assert_eq!(
            without_table(&text, "[mcp_servers.github]"),
            COMMENTED_CONFIG
        );
        let document = text.parse::<DocumentMut>().expect("the edit is TOML");
        let github = &document["mcp_servers"]["github"];
        assert_eq!(github["command"].as_str(), Some("npx"));
        assert_eq!(
            github["args"]
                .as_array()
                .expect("the arguments are an array")
                .iter()
                .map(|argument| argument.as_str())
                .collect::<Vec<_>>(),
            [Some("-y"), Some("@modelcontextprotocol/server-github")]
        );
        assert_eq!(github["env"]["LOG_LEVEL"].as_str(), Some("debug"));
        assert!(has_file_mode(&path, 0o640).expect("the config's mode reads"));

        let removed = edit(root.path(), "github", CodexProjectServerEdit::Remove);

        assert!(matches!(removed, CodexProjectFileEdit::Written(_)));
        assert_eq!(
            fs::read_to_string(&path).expect("the config reads back"),
            COMMENTED_CONFIG
        );

        let dotted = edit(
            root.path(),
            "a.b",
            CodexProjectServerEdit::Set(vec![("command".to_owned(), Some(json!("ab")))]),
        );

        assert!(matches!(dotted, CodexProjectFileEdit::Written(_)));
        let text = fs::read_to_string(&path).expect("the config reads back");
        assert!(text.contains("\n[mcp_servers.\"a.b\"]\n"), "{text}");
        let document = text.parse::<DocumentMut>().expect("the edit is TOML");
        assert_eq!(
            document["mcp_servers"]["a.b"]["command"].as_str(),
            Some("ab")
        );
    }

    // A file another writer changed between the read and the edit keeps that writer's bytes, and
    // no temporary file is left beside it. Killed by a write that skips the final check.
    #[test]
    fn a_file_changed_since_the_read_is_left_as_the_other_writer_left_it() {
        let root = tempfile::tempdir().expect("a scratch project");
        let path = config_path(root.path());
        fs::create_dir(path.parent().expect("the config's folder")).expect("the folder is made");
        fs::write(&path, COMMENTED_CONFIG).expect("the config is written");
        let read = CodexProjectFile::read(
            root.path(),
            &sidekicks_platforms::real_path(root.path()).expect("the project resolves"),
            &root.path().join("personal"),
        )
        .expect("the config reads");
        let theirs = "# Rewritten by another program.\nmodel = \"o3\"\n";
        fs::write(&path, theirs).expect("the other writer's bytes land");

        let outcome = read
            .edit_server(
                &server_name("github"),
                github_members(),
                &tokio_util::sync::CancellationToken::new(),
            )
            .expect("a changed file is no failure");

        assert_eq!(outcome, CodexProjectFileEdit::FileChanged);
        assert_eq!(
            fs::read_to_string(&path).expect("the config reads back"),
            theirs
        );
        let entries = fs::read_dir(path.parent().expect("the config's folder"))
            .expect("the folder lists")
            .map(|entry| entry.expect("an entry reads").file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, ["config.toml"]);
    }

    fn server_name(name: &str) -> McpServerName {
        McpServerName::new(name.to_owned()).expect("a server name")
    }

    fn github_members() -> CodexProjectServerEdit {
        CodexProjectServerEdit::Set(vec![
            ("command".to_owned(), Some(json!("npx"))),
            (
                "args".to_owned(),
                Some(json!(["-y", "@modelcontextprotocol/server-github"])),
            ),
            ("env".to_owned(), Some(json!({ "LOG_LEVEL": "debug" }))),
        ])
    }

    fn edit(root: &Path, name: &str, edit: CodexProjectServerEdit) -> CodexProjectFileEdit {
        CodexProjectFile::read(
            root,
            &sidekicks_platforms::real_path(root).expect("the project resolves"),
            &root.join("personal"),
        )
        .expect("the config reads")
        .edit_server(
            &server_name(name),
            edit,
            &tokio_util::sync::CancellationToken::new(),
        )
        .expect("the edit applies")
    }

    fn config_path(root: &Path) -> PathBuf {
        root.join(".codex").join("config.toml")
    }

    // `text` with the table headed `header`, its blank line before it included, cut out: the
    // table's lines run to the next blank line or the end of the file.
    fn without_table(text: &str, header: &str) -> String {
        let start = text
            .find(&format!("\n{header}\n"))
            .expect("the table is in the text");
        let end = text[start + 1..]
            .find("\n\n")
            .map_or(text.len(), |offset| start + offset + 2);
        format!("{}{}", &text[..start], &text[end..])
    }
}
