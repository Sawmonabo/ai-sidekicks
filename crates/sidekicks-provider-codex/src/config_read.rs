//! Codex's settings as the daemon reads them. A reader with a service running on the Codex home it
//! reads asks Codex itself through `config/read`: the effective config Codex merged from its layers
//! for a folder or for none, the layer that set each key, and on request each layer as it stands.
//! The shared settings input before a managed start reads the person's
//! `config.toml` itself through [`read_codex_config_file`]. The service's processing region is read
//! here too, from the host of the base URL its model provider sends requests to.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::Value;
use sidekicks_platforms::{HeldFolder, PathRules, real_path, wsl};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use url::Url;

use crate::app_server_protocol::{
    CONFIG_BATCH_WRITE_METHOD, CONFIG_READ_METHOD, CONFIG_REQUIREMENTS_READ_METHOD,
    ConfigBatchWriteParams, ConfigEdit, ConfigReadParams, EXPERIMENTAL_FEATURE_LIST_METHOD,
    ExperimentalFeatureListParams, MergeStrategy,
};
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError};
use crate::thread::settings::memories::{
    CODEX_LEGACY_MEMORIES_FEATURE, CODEX_LEGACY_MEMORIES_FEATURE_KEY, CODEX_MEMORIES_FEATURE,
    CODEX_MEMORIES_FEATURE_KEY,
};
use crate::transport::connection::{
    CodexAppServerConnection, CodexPageCursors, CodexRequests, read_codex_object,
    unreadable_json_reply, unreadable_reply,
};

pub(crate) mod permission_profiles;
pub(crate) mod roles;

/// The file each of Codex's config layers keeps its settings in, in the layer's folder.
pub(crate) const CODEX_CONFIG_FILE_NAME: &str = "config.toml";

/// The member of a refused config write's `data` that names why Codex refused it.
const CONFIG_WRITE_ERROR_CODE_MEMBER: &str = "config_write_error_code";

/// An internal error can follow a write that already landed.
pub(crate) const CODEX_INTERNAL_ERROR_CODE: i64 = -32603;

/// Codex's reason for refusing a config write, absent on transport and internal failures.
pub(crate) fn config_write_error_code(error: &CodexError) -> Option<&str> {
    let CodexError::ProviderRequest {
        code: CODEX_INVALID_REQUEST_CODE,
        data,
        ..
    } = error
    else {
        return None;
    };
    data.as_deref()?
        .get(CONFIG_WRITE_ERROR_CODE_MEMBER)?
        .as_str()
}

/// Codex's code for a config write after which the config no longer validates.
pub(crate) const CONFIG_VALIDATION_ERROR_CODE: &str = "configValidationError";

/// The API's own host, which processes requests with no regional processing.
const OPENAI_API_HOST: &str = "api.openai.com";

/// The API's data-residency domain prefixes, each labeling a host `<prefix>.api.openai.com`.
pub(crate) const OPENAI_REGION_PREFIXES: [&str; 10] =
    ["us", "eu", "ae", "au", "ca", "jp", "in", "sg", "kr", "gb"];

/// Codex's built-in model provider, whose base URL is `openai_base_url`.
pub(crate) const OPENAI_PROVIDER_ID: &str = "openai";

/// Why a Codex `config.toml` could not be read. No variant quotes the file's text, which can hold
/// an MCP server's token: a parse failure keeps the line and a fixed diagnosis.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexConfigFileError {
    /// The file could not be read.
    #[error("reading Codex's configuration {} failed", path.display())]
    Read {
        /// The config file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The file is not TOML.
    #[error(
        "Codex's configuration {} does not parse{}: {message}",
        path.display(),
        line.map_or_else(String::new, |line| format!(" at line {line}"))
    )]
    Unparsable {
        /// The config file.
        path: PathBuf,
        /// The line the failure is on, counted from 1, where the reader names a place.
        line: Option<usize>,
        /// A diagnosis independent of the file's text.
        message: String,
    },
    /// A key holds a value of another type than Codex reads there.
    #[error("Codex's configuration {} sets `{key}` to a value of the wrong type", path.display())]
    Mistyped {
        /// The config file.
        path: PathBuf,
        /// The dotted key whose value has the wrong type.
        key: String,
    },
}

/// A `config/read` reply: the effective config as `Config` reads it, the layer that set each key,
/// and each layer where the read asked for them.
#[derive(Deserialize)]
pub(crate) struct CodexConfigRead<Config> {
    /// The effective config, its TOML keys at the top.
    pub(crate) config: Config,
    /// The layer that set each dotted key, by key.
    pub(crate) origins: HashMap<String, CodexConfigOrigin>,
    /// Each layer, the highest precedence first, Codex's packaged defaults left out; absent where
    /// the read did not ask for them.
    #[serde(default)]
    pub(crate) layers: Option<Vec<CodexConfigLayer>>,
}

/// One of Codex's config layers as it stands: where it comes from, its own TOML as JSON, and why
/// Codex leaves it out of the effective config, where it does.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexConfigLayer {
    /// Where the layer comes from.
    pub(crate) name: CodexConfigLayerSource,
    /// The layer's own config, before any merge.
    pub(crate) config: Value,
    /// The layer's version, which a write to it expects.
    pub(crate) version: String,
    /// Why Codex ignores the layer when it merges; `None` for a layer it merges.
    #[serde(default)]
    pub(crate) disabled_reason: Option<String>,
}

/// Where one key's effective value came from.
#[derive(Deserialize)]
pub(crate) struct CodexConfigOrigin {
    /// The layer that set it.
    pub(crate) name: CodexConfigLayerSource,
}

/// Where one of Codex's config layers comes from: its kind (`user`, `project`, `system`, `mdm`)
/// and the file or folder that kind names. A member the kind does not carry is `None`, and a kind
/// this reader does not know reads with its kind alone.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexConfigLayerSource {
    /// The layer's kind.
    #[serde(rename = "type")]
    pub(crate) kind: String,
    /// The layer's file: the user's, the system's or the legacy managed file's.
    #[serde(default)]
    pub(crate) file: Option<String>,
    /// A project layer's `.codex` folder.
    #[serde(default)]
    pub(crate) dot_codex_folder: Option<String>,
}

/// Where a Codex service's model requests are processed, by the host of its model provider's base
/// URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexProcessingRegion {
    /// The API's own host, `api.openai.com`, set or by default: no regional processing.
    NoRegion,
    /// A data-residency host of the API, by its domain prefix (`eu` for `eu.api.openai.com`).
    Region(String),
    /// Any other host, or a base URL that does not parse, whose region is unknown.
    UnknownHost,
}

/// The effective model provider and the base URLs where model requests go.
#[derive(Deserialize)]
pub(crate) struct CodexEndpointConfig {
    #[serde(default)]
    model_provider: Option<String>,
    #[serde(default)]
    openai_base_url: Option<String>,
    #[serde(default)]
    model_providers: HashMap<String, CodexModelProviderEndpoint>,
    features: Option<CodexEndpointFeatures>,
}

impl CodexEndpointConfig {
    /// Codex defaults a successfully read configuration to its built-in provider.
    pub(crate) fn provider_id(&self) -> &str {
        self.model_provider.as_deref().unwrap_or(OPENAI_PROVIDER_ID)
    }

    /// A custom endpoint must explicitly use the managed login and forward programs.
    /// A provider's own bearer credentials take precedence over the account.
    /// The built-in `OpenAI` provider allows only catalog URL overrides.
    pub(crate) fn supports_cyber_access_programs(&self, provider: &str) -> bool {
        provider == OPENAI_PROVIDER_ID
            || self.model_providers.get(provider).is_some_and(|entry| {
                entry.requires_openai_auth == Some(true)
                    && entry.env_key.is_none()
                    && entry.experimental_bearer_token.is_none()
                    && entry.capabilities.as_ref().is_some_and(|capabilities| {
                        capabilities.cyber_access_programs == Some(true)
                    })
            })
    }

    /// Whether this configuration explicitly enables programs for API keys.
    pub(crate) fn key_programs_enabled(&self) -> bool {
        self.features
            .as_ref()
            .is_some_and(|features| features.api_key_cyber_access_programs == Some(true))
    }
}

#[derive(Deserialize)]
struct CodexEndpointFeatures {
    api_key_cyber_access_programs: Option<bool>,
}

#[derive(Deserialize)]
struct CodexModelProviderEndpoint {
    #[serde(default)]
    base_url: Option<String>,
    capabilities: Option<CodexEndpointCapabilities>,
    requires_openai_auth: Option<bool>,
    env_key: Option<IgnoredAny>,
    experimental_bearer_token: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct CodexEndpointCapabilities {
    cyber_access_programs: Option<bool>,
}

/// Codex's settings for `cwd` as `connection`'s service resolves them, each layer listed in the
/// reply when `include_layers` asks; with no `cwd`, the config Codex loads for no folder, which no
/// project layer joins. Fails as the request fails, and with `CodexError::Transport` for a reply
/// `Config` cannot read.
pub(crate) async fn read_codex_config<'a, Config: DeserializeOwned>(
    connection: impl Into<CodexRequests<'a>>,
    cwd: Option<&Path>,
    include_layers: bool,
) -> Result<CodexConfigRead<Config>, CodexError> {
    let reply = connection
        .into()
        .request(
            CONFIG_READ_METHOD,
            &ConfigReadParams {
                cwd: cwd.map(|cwd| cwd.to_string_lossy().into_owned()),
                exclude_origins: None,
                include_layers: Some(include_layers),
            },
        )
        .await?;
    read_codex_object(reply.get()).ok_or_else(unreadable_config_reply)
}

/// A successful user-layer edit does not imply that the effective value changed.
#[derive(Deserialize)]
pub(crate) enum ConfigWriteStatus {
    /// Codex accepted the edit.
    #[serde(rename = "ok")]
    Applied,
    /// A higher layer took precedence.
    #[serde(rename = "okOverridden")]
    Overridden,
}

#[derive(Deserialize)]
struct BatchWriteReply {
    status: ConfigWriteStatus,
}

/// Replace or remove just the selected paths in one versioned user-layer edit.
/// None means the service replied but did not confirm the write.
pub(crate) async fn replace_user_settings(
    connection: CodexRequests<'_>,
    edits: impl IntoIterator<Item = (String, Value)>,
    expected_version: Option<String>,
    reload_user_config: Option<bool>,
) -> Result<Option<ConfigWriteStatus>, CodexError> {
    let params = ConfigBatchWriteParams {
        edits: edits
            .into_iter()
            .map(|(key_path, value)| ConfigEdit {
                key_path,
                merge_strategy: MergeStrategy::Replace,
                value,
            })
            .collect(),
        expected_version,
        file_path: None,
        reload_user_config,
    };
    let reply = connection
        .request(CONFIG_BATCH_WRITE_METHOD, &params)
        .await?;
    Ok(read_codex_object::<BatchWriteReply>(reply.get()).map(|reply| reply.status))
}

// One page of `experimentalFeature/list`, as far as each feature's name and whether it is on.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexFeaturePage {
    data: Vec<CodexFeatureRow>,
    next_cursor: Option<String>,
}

// One feature as Codex lists it: its name and whether Codex has it on.
#[derive(Deserialize)]
struct CodexFeatureRow {
    name: String,
    enabled: bool,
}

/// Whether Codex reports `name` enabled on the loaded conversation, or on the service's
/// configuration without a project when no conversation is given. An absent row is
/// distinct from a supported but disabled feature. Fails as a request fails,
/// and with `CodexError::Transport` for a page it cannot read or a page naming the cursor it was
/// sent.
pub(crate) async fn read_feature_switch(
    connection: &CodexAppServerConnection,
    thread_id: Option<String>,
    name: &str,
) -> Result<Option<bool>, CodexError> {
    let [enabled] = read_feature_switches(connection.into(), thread_id, [name]).await?;
    Ok(enabled)
}

/// Reads a set of feature switches in one guarded traversal. Missing names stay unknown.
/// Fails on a request or page error.
pub(crate) async fn read_feature_switches<const N: usize>(
    connection: CodexRequests<'_>,
    thread_id: Option<String>,
    names: [&str; N],
) -> Result<[Option<bool>; N], CodexError> {
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut switches = [None; N];
    loop {
        let reply = connection
            .request(
                EXPERIMENTAL_FEATURE_LIST_METHOD,
                &ExperimentalFeatureListParams {
                    compact: None,
                    cursor,
                    limit: None,
                    names: Some(names.iter().map(|name| (*name).to_owned()).collect()),
                    thread_id: thread_id.clone(),
                },
            )
            .await?;
        let page = read_codex_object::<CodexFeaturePage>(reply.get())
            .ok_or_else(|| unreadable_reply(EXPERIMENTAL_FEATURE_LIST_METHOD))?;
        for row in page.data {
            if let Some(index) = names.iter().position(|name| *name == row.name) {
                switches[index] = Some(row.enabled);
            }
        }
        if switches.iter().all(Option::is_some) {
            return Ok(switches);
        }
        cursor = cursors.next(EXPERIMENTAL_FEATURE_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(switches);
        }
    }
}

/// Feature pins from the managed layer on the selected account.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FeatureRequirements {
    feature_requirements: Option<HashMap<String, bool>>,
}

impl FeatureRequirements {
    /// Codex matches requirement names, not dotted user configuration paths.
    pub(crate) fn pin(&self, name: &str) -> Option<bool> {
        self.feature_requirements.as_ref()?.get(name).copied()
    }

    /// Names are applied in sorted order. The memory alias sorts last.
    pub(crate) fn memory_pin(&self) -> Option<(&'static str, bool)> {
        self.pin(CODEX_LEGACY_MEMORIES_FEATURE)
            .map(|value| (CODEX_LEGACY_MEMORIES_FEATURE_KEY, value))
            .or_else(|| {
                self.pin(CODEX_MEMORIES_FEATURE)
                    .map(|value| (CODEX_MEMORIES_FEATURE_KEY, value))
            })
    }
}

/// The managed requirements Codex reports for this home, or `None` on an unrestricted home.
/// Fails as the request fails or with `CodexError::Transport` for an unreadable reply.
pub(crate) async fn read_codex_requirements<'a, Requirements: DeserializeOwned>(
    connection: impl Into<CodexRequests<'a>>,
) -> Result<Option<Requirements>, CodexError> {
    #[derive(Deserialize)]
    struct Reply<Requirements> {
        #[serde(
            deserialize_with = "Deserialize::deserialize",
            bound(deserialize = "Requirements: Deserialize<'de>")
        )]
        requirements: Option<Requirements>,
    }

    let reply = connection
        .into()
        .request(CONFIG_REQUIREMENTS_READ_METHOD, &())
        .await?;
    read_codex_object::<Reply<Requirements>>(reply.get())
        .map(|reply| reply.requirements)
        .ok_or_else(|| unreadable_reply(CONFIG_REQUIREMENTS_READ_METHOD))
}

/// The failure of a `config/read` reply the driver cannot read or that holds what Codex never
/// sends, a `CodexError::Transport`.
pub(crate) fn unreadable_config_reply() -> CodexError {
    unreadable_reply(CONFIG_READ_METHOD)
}

/// A malformed configuration reply, retaining the fault without the rejected values.
pub(crate) fn malformed_config_reply(error: serde_json::Error) -> CodexError {
    unreadable_json_reply(CONFIG_READ_METHOD, error)
}

/// A parsed Codex input. The original handle protects a conditional update of an
/// account copy and is dropped immediately for a personal read.
pub(crate) struct CodexConfigFile {
    /// The settings as read.
    pub(crate) table: toml::Table,
    /// The original file and bytes, including any comments.
    pub(crate) snapshot: FileSnapshot,
}

/// The table of the `config.toml` at `path`, `None` where there is no file. Fails with
/// [`CodexConfigFileError::Read`] where it cannot be read and
/// [`CodexConfigFileError::Unparsable`] where it is not TOML.
pub(crate) async fn read_codex_config_file(
    path: &Path,
) -> Result<Option<CodexConfigFile>, CodexConfigFileError> {
    read_within_ceiling(path, |path| Ok(read_config_on_worker(path)))
        .await
        .map_err(|failure| read_failure(path, failure))?
}

/// A managed destination must be a single file under its original account.
/// Return the hold to the caller for the same conditional replacement.
pub(crate) async fn read_account_config(
    path: &Path,
    parent: HeldFolder,
) -> Result<(HeldFolder, Option<CodexConfigFile>), CodexConfigFileError> {
    let (held, parsed) = read_within_ceiling(path, move |path| {
        let file = FileSnapshot::read_isolated(&parent, path, wsl::MAX_FRAME_BYTES)?;
        Ok((
            parent,
            file.map(|file| parse_config(path, file)).transpose(),
        ))
    })
    .await
    .map_err(|failure| read_failure(path, failure))?;
    Ok((held, parsed?))
}

fn read_failure(path: &Path, failure: io::Error) -> CodexConfigFileError {
    CodexConfigFileError::Read {
        path: path.to_owned(),
        failure,
    }
}

/// Read a personal choice or recheck it at atomic publication. A dangling
/// link or file lost after selection is unreadable, never an absent choice.
pub(crate) fn read_config_on_worker(
    path: &Path,
) -> Result<Option<CodexConfigFile>, CodexConfigFileError> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_failure(path, error)),
        Ok(_) => {}
    }
    let resolved = real_path(path).map_err(|error| read_failure(path, error))?;
    let snapshot = FileSnapshot::read(&resolved, wsl::MAX_FRAME_BYTES, |_| Ok(()))
        .map_err(|error| read_failure(path, error))?;
    parse_config(path, snapshot).map(Some)
}

fn parse_config(
    path: &Path,
    snapshot: FileSnapshot,
) -> Result<CodexConfigFile, CodexConfigFileError> {
    let text = std::str::from_utf8(&snapshot.bytes)
        .map_err(|error| read_failure(path, io::Error::new(io::ErrorKind::InvalidData, error)))?;
    let table = toml::from_str(text).map_err(|failure| invalid_toml(path, text, failure.span()))?;
    Ok(CodexConfigFile { table, snapshot })
}

/// Keep the location of the fault. Even a parser's summary can quote a credential.
pub(crate) fn invalid_toml(
    path: &Path,
    text: &str,
    span: Option<Range<usize>>,
) -> CodexConfigFileError {
    CodexConfigFileError::Unparsable {
        path: path.to_path_buf(),
        line: span
            .and_then(|span| text.get(..span.start))
            .map(|before| before.matches('\n').count() + 1),
        message: "invalid TOML".to_owned(),
    }
}

/// The processing region of the Codex service `connection` reaches, read from its settings for
/// `cwd`, or for no folder. Fails as [`read_codex_config`] does.
pub(crate) async fn read_codex_processing_region(
    connection: &CodexAppServerConnection,
    cwd: Option<&Path>,
) -> Result<CodexProcessingRegion, CodexError> {
    let read = read_codex_config::<CodexEndpointConfig>(connection, cwd, false).await?;
    Ok(processing_region_of(&read.config))
}

impl CodexConfigLayerSource {
    /// The kind of the layer that holds the person's own Codex config.
    pub(crate) const USER_KIND: &'static str = "user";

    /// The kind of a layer that holds a project's own Codex config.
    pub(crate) const PROJECT_KIND: &'static str = "project";

    /// The kind of the layer of the machine's system `config.toml`.
    pub(crate) const SYSTEM_KIND: &'static str = "system";

    /// The kind of the legacy managed layer an administrator writes in a file.
    pub(crate) const LEGACY_MANAGED_FILE_KIND: &'static str = "legacyManagedConfigTomlFromFile";

    /// The kind of the layer a device-management profile delivers, which sits in no file.
    pub(crate) const MDM_KIND: &'static str = "mdm";

    /// The kind of the legacy managed layer a device-management profile delivers, in no file.
    pub(crate) const LEGACY_MANAGED_MDM_KIND: &'static str = "legacyManagedConfigTomlFromMdm";

    /// The kind of the layer an organization's cloud-managed settings deliver, in no file.
    pub(crate) const ENTERPRISE_MANAGED_KIND: &'static str = "enterpriseManaged";

    /// The file this layer's settings are written in: a project layer's `config.toml` in its
    /// `.codex` folder, spelled by `path_rules`, and the `file` every other kind names; `None` for
    /// a layer written in no file.
    pub(crate) fn config_file(&self, path_rules: PathRules) -> Option<String> {
        if self.kind != Self::PROJECT_KIND {
            return self.file.clone();
        }
        let folder = self
            .dot_codex_folder
            .as_deref()?
            .trim_end_matches(|character| path_rules.is_separator(character));
        Some(format!(
            "{folder}{}{CODEX_CONFIG_FILE_NAME}",
            path_rules.separator()
        ))
    }
}

// The region of the base URL `config`'s model provider sends to: the built-in provider's own
// setting, unset or empty meaning OpenAI's host as Codex reads it, or another provider's entry,
// which has no default host.
fn processing_region_of(config: &CodexEndpointConfig) -> CodexProcessingRegion {
    let base_url = match config.provider_id() {
        OPENAI_PROVIDER_ID => {
            let Some(base_url) = config
                .openai_base_url
                .as_deref()
                .filter(|base_url| !base_url.is_empty())
            else {
                return CodexProcessingRegion::NoRegion;
            };
            base_url
        }
        provider_id => {
            let Some(base_url) = config
                .model_providers
                .get(provider_id)
                .and_then(|provider| provider.base_url.as_deref())
            else {
                return CodexProcessingRegion::UnknownHost;
            };
            base_url
        }
    };
    let Ok(url) = Url::parse(base_url) else {
        return CodexProcessingRegion::UnknownHost;
    };
    let Some(host) = url.host_str() else {
        return CodexProcessingRegion::UnknownHost;
    };
    if host == OPENAI_API_HOST {
        return CodexProcessingRegion::NoRegion;
    }
    match host
        .strip_suffix(OPENAI_API_HOST)
        .and_then(|prefix| prefix.strip_suffix('.'))
    {
        Some(prefix) if OPENAI_REGION_PREFIXES.contains(&prefix) => {
            CodexProcessingRegion::Region(prefix.to_owned())
        }
        Some(_) | None => CodexProcessingRegion::UnknownHost,
    }
}
