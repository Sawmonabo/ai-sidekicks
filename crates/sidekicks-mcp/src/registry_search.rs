//! The search of the public MCP Registry behind `Browse servers`: one GET per search the person
//! types, read within a time and size bound, and kept no longer than the page it answers.
//!
//! The registry is untrusted data anyone can publish to. A result keeps what fills the add form
//! and nothing else. A value is split into fixed text and the variables the person fills, a
//! placeholder that names no declared variable staying in the fixed text as the registry reads it.
//! An environment variable's or a header's value is kept only as a template that names a declared
//! variable and no undeclared one, a secret one's too, since the secret is the variable the person
//! types. An address is kept as a web address, or as a template whose every placeholder is
//! declared. An argument that is not secret keeps its value as written; a secret one keeps it only
//! while it names a declared variable. Never copied: any default, a variable's own value, and an
//! environment variable's or a header's value with no placeholder. Each input, variable and
//! argument carries the choices the registry names, unless the list is longer than
//! [`MCP_REGISTRY_CHOICES_MAX_COUNT`] or a choice is not text of at most
//! [`MCP_REQUEST_TEXT_MAX_LEN`](sidekicks_contracts::mcp::server::config::MCP_REQUEST_TEXT_MAX_LEN)
//! code points: then it carries none and is asked as a typed value, so the form never offers
//! fewer choices than the server names. A member of a list that does not read leaves only itself
//! out, and a member that only shapes how a value is asked reads as absent when it does not read.

use std::error::Error;
use std::io;
use std::iter;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Map, Value};
use serde_with::{DefaultOnError, serde_as};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::config::McpRequestValue;
use sidekicks_contracts::mcp::server::registry::{
    MCP_REGISTRY_MIN_QUERY_LENGTH, McpRegistryArgument, McpRegistryInput, McpRegistryPackage,
    McpRegistryRemote, McpRegistrySearchRequest, McpRegistrySearchResponse, McpRegistryServer,
    McpRegistryTemplate, McpRegistryTemplatePart, McpRegistryVariable,
};
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::wire::text::{NonEmptyText, is_ecmascript_whitespace, is_within_length};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{has_network_route, is_no_route};
use sidekicks_std::outbound_http::{CappedBodyError, KeptOutboundClient, read_capped_body};

/// The public MCP Registry the daemon searches.
pub const MCP_REGISTRY_ADDRESS: &str = "https://registry.modelcontextprotocol.io";

/// How long one search waits for the registry's whole reply, its body included.
pub const MCP_REGISTRY_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The most bytes of a reply a search reads, in bytes.
pub const MCP_REGISTRY_REPLY_MAX_BYTES: usize = 256 * 1024;

/// The servers one search asks the registry for.
pub const MCP_REGISTRY_PAGE_SIZE: usize = 30;

/// The most choices one input, variable or argument carries; a longer list carries none.
pub const MCP_REGISTRY_CHOICES_MAX_COUNT: usize = 256;

/// The registry's list of servers, under its address.
const SERVERS_PATH: &str = "/v0.1/servers";

/// The idle connections the kept client holds to the registry.
const IDLE_CONNECTIONS_PER_HOST: usize = 1;

/// How long the route check waits for the registry's name to resolve again before it asks about
/// any internet address instead.
const ROUTE_CHECK_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Addresses on the internet that no network serves, one per family, from the ranges set aside for
/// documentation (RFC 5737, RFC 3849): only a default route reaches them, so a machine with a
/// route to neither has no route to the internet. Asking about them sends no packet.
const INTERNET_ROUTE_PROBES: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 443),
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
        443,
    ),
];

/// Why a search got no page from the registry.
#[derive(Debug, thiserror::Error)]
pub enum McpRegistrySearchError {
    /// The registry did not answer within [`MCP_REGISTRY_SEARCH_TIMEOUT`].
    #[error("the MCP Registry did not answer in time")]
    TimedOut(#[source] reqwest::Error),
    /// The search could not leave this machine: the registry's name did not resolve, or a connect
    /// found no route, and this machine has a route to none of the registry's addresses or, where
    /// they cannot be looked up, to no internet address.
    #[error("this machine has no network to reach the MCP Registry")]
    NoNetwork(#[source] reqwest::Error),
    /// The registry could not be reached for any other cause (a refused connection among them),
    /// redirected, answered with a failure, or answered with a page past the size bound or one
    /// that does not read.
    #[error("the MCP Registry could not be reached")]
    Unavailable(#[source] Box<dyn Error + Send + Sync>),
}

/// The registry's answer with a status other than success, a redirect among them.
#[derive(Debug, thiserror::Error)]
#[error("the registry answered with status {0}")]
struct UnexpectedStatus(StatusCode);

/// The client that searches the registry at one address, keeping one HTTP client built on its
/// first search, which follows no redirect.
pub struct McpRegistryClient {
    /// The registry's address, with no path.
    address: String,
    /// The HTTP client, built on first use.
    client: KeptOutboundClient,
}

/// One page as the registry writes it; unknown members are ignored and absent lists read empty.
#[derive(Deserialize)]
struct RegistryPage {
    /// Each listed server, read one by one so one that does not read leaves only itself out.
    #[serde(default)]
    servers: Vec<Value>,
    /// Where the next page starts.
    #[serde(default)]
    metadata: RegistryPageMetadata,
}

/// The page's own facts.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryPageMetadata {
    /// The cursor of the page after this one.
    next_cursor: Option<String>,
}

/// One listed server with the registry's own metadata beside it, which is not read.
#[derive(Deserialize)]
struct RegistryEntry {
    /// The server's record.
    server: ServerRecord,
}

/// A server's record. Its name, description and version read strictly, since the server is
/// nothing without them; any other member that does not read is absent, and each list is read
/// member by member, so a member that does not read leaves only itself out.
#[serde_as]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerRecord {
    /// Its registry name.
    name: Option<String>,
    /// The name a person reads.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    title: Option<String>,
    /// What it does.
    description: Option<String>,
    /// Its version.
    version: Option<String>,
    /// The packages it runs as, each a [`PackageRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    packages: Vec<Value>,
    /// The addresses it is reached at, each a [`RemoteRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    remotes: Vec<Value>,
}

/// A package's record, left out when its registry or name does not read.
#[serde_as]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageRecord {
    /// The package registry.
    registry_type: Option<String>,
    /// The package's name there.
    identifier: Option<String>,
    /// The package's version.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    version: Option<String>,
    /// The runtime that runs it.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    runtime_hint: Option<String>,
    /// The runtime's arguments, each an [`InputRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    runtime_arguments: Vec<Value>,
    /// The package's own arguments, each an [`InputRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    package_arguments: Vec<Value>,
    /// The environment variables it reads, each an [`InputRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    environment_variables: Vec<Value>,
}

/// A remote's record, left out when its transport or address does not read.
#[serde_as]
#[derive(Deserialize)]
struct RemoteRecord {
    /// How it is reached.
    #[serde(rename = "type")]
    transport: Option<String>,
    /// Its address or address template.
    url: Option<String>,
    /// The variables its address template names, by name, in the registry's order.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    variables: Map<String, Value>,
    /// The headers its requests carry, each an [`InputRecord`].
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    headers: Vec<Value>,
}

/// An input's record (an environment variable, a header, a template's variable or an argument)
/// with only what the form asks by: its `default` is never read, and its `value` is kept only as
/// a template or an argument's fixed text. A member that only shapes how it is asked reads as
/// absent when it does not read; one whose `isSecret` is not a boolean does not read, so a secret
/// is never read as not secret.
#[serde_as]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InputRecord {
    /// An argument's kind, `positional` or `named`.
    #[serde(rename = "type")]
    kind: Option<String>,
    /// Its name, or a named argument's flag; a template's variable is named by its key instead.
    name: Option<String>,
    /// What it is for.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    description: Option<String>,
    /// Whether the server needs it.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    is_required: bool,
    /// Whether it is a secret.
    #[serde(default)]
    is_secret: bool,
    /// The values the person picks from, read by hand so a list that does not read leaves the
    /// rest of the record standing.
    choices: Option<Value>,
    /// Its value as the registry writes it.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    value: Option<String>,
    /// The variables its value names, by name, in the registry's order.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    variables: Map<String, Value>,
    /// A positional argument's label.
    #[serde_as(deserialize_as = "DefaultOnError")]
    #[serde(default)]
    value_hint: Option<String>,
}

/// A value read as a template, and whether it holds a placeholder no variable declares.
struct TemplateReading {
    /// The value's parts, an undeclared placeholder kept in its fixed text.
    template: McpRegistryTemplate,
    /// Whether a placeholder names a variable no key declares, or one whose record does not read.
    names_undeclared: bool,
}

impl McpRegistryClient {
    /// A client of the registry at `address` (such as [`MCP_REGISTRY_ADDRESS`]); nothing is built
    /// or sent until the first search.
    pub fn new(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            client: KeptOutboundClient::new(IDLE_CONNECTIONS_PER_HOST),
        }
    }

    /// One page of the registry's servers whose names hold `request`'s query, trimmed of the
    /// whitespace JavaScript's `trim()` takes. A query under [`MCP_REGISTRY_MIN_QUERY_LENGTH`] code
    /// points answers no servers and sends nothing.
    /// Fails [`McpRegistrySearchError::TimedOut`] with no whole reply in time,
    /// [`McpRegistrySearchError::NoNetwork`] when the registry's name did not resolve, or a connect
    /// found no route, and this machine has a route to none of the registry's addresses or, where
    /// they cannot be looked up, to no internet address, and
    /// [`McpRegistrySearchError::Unavailable`] on any other failure, a doubt among them.
    pub async fn search(
        &self,
        request: &McpRegistrySearchRequest,
    ) -> Result<McpRegistrySearchResponse, McpRegistrySearchError> {
        let query = request
            .query
            .as_str()
            .trim_matches(is_ecmascript_whitespace);
        if !is_within_length(query, MCP_REGISTRY_MIN_QUERY_LENGTH, usize::MAX) {
            return Ok(McpRegistrySearchResponse {
                servers: Vec::new(),
                next_cursor: None,
            });
        }
        let mut target = Url::parse(&format!("{}{SERVERS_PATH}", self.address))
            .map_err(|error| McpRegistrySearchError::Unavailable(Box::new(error)))?;
        {
            let mut pairs = target.query_pairs_mut();
            pairs
                .append_pair("search", query)
                .append_pair("version", "latest")
                .append_pair("limit", &MCP_REGISTRY_PAGE_SIZE.to_string());
            if let Some(cursor) = &request.cursor {
                pairs.append_pair("cursor", cursor.as_str());
            }
        }
        let sent = self
            .client
            .client()
            .map_err(|error| McpRegistrySearchError::Unavailable(Box::new(error)))?
            .get(target.clone())
            .timeout(MCP_REGISTRY_SEARCH_TIMEOUT)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(error) => return Err(request_failure(error, &target).await),
        };
        let status = response.status();
        if !status.is_success() {
            return Err(McpRegistrySearchError::Unavailable(Box::new(
                UnexpectedStatus(status),
            )));
        }
        let body = match read_capped_body(response, MCP_REGISTRY_REPLY_MAX_BYTES).await {
            Ok(body) => body,
            Err(CappedBodyError::Read(error)) => return Err(request_failure(error, &target).await),
            Err(too_large @ CappedBodyError::TooLarge { .. }) => {
                return Err(McpRegistrySearchError::Unavailable(Box::new(too_large)));
            }
        };
        let page: RegistryPage = serde_json::from_slice(&body)
            .map_err(|error| McpRegistrySearchError::Unavailable(Box::new(error)))?;
        Ok(McpRegistrySearchResponse {
            servers: page
                .servers
                .into_iter()
                .filter_map(registry_server)
                .collect(),
            next_cursor: page.metadata.next_cursor.and_then(NonEmptyText::new),
        })
    }
}

impl From<McpRegistrySearchError> for DomainError {
    /// A timeout answers `provider.timeout`, no network `mcp.registry.noNetwork` and every other
    /// failure `provider.unavailable`, each in plain words naming no address, the failure
    /// underneath kept as the source.
    fn from(error: McpRegistrySearchError) -> Self {
        match error {
            McpRegistrySearchError::TimedOut(source) => DomainError::new(
                "The MCP Registry didn't answer in time.",
                RefusalCode::ProviderTimeout,
            )
            .with_source(source),
            McpRegistrySearchError::NoNetwork(source) => DomainError::new(
                "This machine has no network to reach the MCP Registry.",
                RefusalCode::McpRegistryNoNetwork,
            )
            .with_source(source),
            McpRegistrySearchError::Unavailable(source) => DomainError::new(
                "The MCP Registry couldn't be reached.",
                RefusalCode::ProviderUnavailable,
            )
            .with_source(source),
        }
    }
}

// A request's failure, its address dropped: a timeout as such; a failed name lookup, which
// reqwest tags in the error's chain, as no network only once this machine has a route to no
// internet address; a connect that found no route as no network only once it has a route to none
// of `registry`'s addresses; anything else, a refused connection and a doubt among them, as
// unavailable.
async fn request_failure(error: reqwest::Error, registry: &Url) -> McpRegistrySearchError {
    let error = error.without_url();
    if error.is_timeout() {
        return McpRegistrySearchError::TimedOut(error);
    }
    let has_no_route = if error.is_dns() {
        has_no_internet_route()
    } else if names_no_route(&error) {
        has_no_route_to(registry).await
    } else {
        return McpRegistrySearchError::Unavailable(Box::new(error));
    };
    match has_no_route {
        Ok(true) => McpRegistrySearchError::NoNetwork(error),
        Ok(false) => McpRegistrySearchError::Unavailable(Box::new(error)),
        Err(check) => {
            tracing::warn!(
                error = &check as &(dyn Error + 'static),
                "the route check after a registry search's failed connect failed"
            );
            McpRegistrySearchError::Unavailable(Box::new(error))
        }
    }
}

// Whether `error`'s chain holds a connect the system answered with no route.
fn names_no_route(error: &(dyn Error + 'static)) -> bool {
    iter::successors(Some(error), |&error| error.source())
        .any(|error| error.downcast_ref::<io::Error>().is_some_and(is_no_route))
}

// Whether this machine has a route to none of `registry`'s addresses, its name looked up again
// within `ROUTE_CHECK_LOOKUP_TIMEOUT`; where the lookup fails, takes too long or finds none,
// whether it has a route to no internet address. Fails as a route check fails.
async fn has_no_route_to(registry: &Url) -> io::Result<bool> {
    let (Some(host), Some(port)) = (registry.host_str(), registry.port_or_known_default()) else {
        return Ok(false);
    };
    let lookup = tokio::net::lookup_host(format!("{host}:{port}"));
    let addresses: Vec<SocketAddr> =
        match tokio::time::timeout(ROUTE_CHECK_LOOKUP_TIMEOUT, lookup).await {
            Ok(Ok(addresses)) => addresses.collect(),
            Ok(Err(_)) | Err(_) => Vec::new(),
        };
    if addresses.is_empty() {
        return has_no_internet_route();
    }
    has_route_to_none(&addresses)
}

// Whether this machine has a route to no internet address. Fails as a route check fails.
fn has_no_internet_route() -> io::Result<bool> {
    has_route_to_none(&INTERNET_ROUTE_PROBES)
}

// Whether this machine has a route to none of `addresses`, each asked in turn: one with a route
// answers at once, a failed check moves on to the next, and a failed check with no route found
// fails with its error, since it leaves the answer in doubt.
fn has_route_to_none(addresses: &[SocketAddr]) -> io::Result<bool> {
    let mut failed_check = None;
    for address in addresses {
        match has_network_route(*address) {
            Ok(true) => return Ok(false),
            Ok(false) => {}
            Err(check) => {
                failed_check.get_or_insert(check);
            }
        }
    }
    failed_check.map_or(Ok(true), Err)
}

// The contract's server from one listed entry, or `None` when its name, description or version
// does not read. Environment variables are gathered across packages by name: the first one's
// description, template and choices stand, and its flags take every package's.
fn registry_server(entry: Value) -> Option<McpRegistryServer> {
    let RegistryEntry { server } = serde_json::from_value(entry).ok()?;
    let mut packages: Vec<PackageRecord> = server
        .packages
        .into_iter()
        .filter_map(|package| serde_json::from_value(package).ok())
        .collect();
    let mut environment_variables: Vec<McpRegistryInput> = Vec::new();
    let package_inputs = packages
        .iter_mut()
        .flat_map(|package| std::mem::take(&mut package.environment_variables));
    for input in package_inputs.filter_map(registry_input) {
        match environment_variables
            .iter_mut()
            .find(|gathered| gathered.name == input.name)
        {
            Some(gathered) => {
                gathered.is_required |= input.is_required;
                gathered.is_secret |= input.is_secret;
            }
            None => environment_variables.push(input),
        }
    }
    Some(McpRegistryServer {
        name: NonEmptyText::new(server.name?)?,
        title: server.title,
        description: server.description?,
        version: server.version?,
        packages: non_empty(packages.into_iter().filter_map(registry_package).collect()),
        remotes: non_empty(
            server
                .remotes
                .into_iter()
                .filter_map(registry_remote)
                .collect(),
        ),
        environment_variables,
    })
}

// The contract's package, or `None` when it names no registry or package.
fn registry_package(package: PackageRecord) -> Option<McpRegistryPackage> {
    Some(McpRegistryPackage {
        registry_type: package.registry_type?,
        identifier: NonEmptyText::new(package.identifier?)?,
        version: package.version,
        runtime_hint: package.runtime_hint,
        runtime_arguments: non_empty(
            package
                .runtime_arguments
                .into_iter()
                .filter_map(registry_argument)
                .collect(),
        ),
        package_arguments: non_empty(
            package
                .package_arguments
                .into_iter()
                .filter_map(registry_argument)
                .collect(),
        ),
    })
}

// The contract's argument, or `None` when its record does not read, its kind is neither
// `positional` nor `named`, a positional one has neither a value nor a label, or a named one has
// no flag. A value that is not secret is kept as the template reads it, an undeclared placeholder
// as fixed text; a secret one only while it names a declared variable.
fn registry_argument(argument: Value) -> Option<McpRegistryArgument> {
    let record: InputRecord = serde_json::from_value(argument).ok()?;
    let value = record.value.as_deref().and_then(|value| {
        let template = registry_template(value, &record.variables).template;
        let is_secret_text = record.is_secret && template.variables.is_empty();
        (!is_secret_text).then_some(template)
    });
    let choices = registry_choices(record.choices);
    match record.kind.as_deref()? {
        "positional" => {
            if record.value.is_none() && record.value_hint.is_none() {
                return None;
            }
            Some(McpRegistryArgument::Positional {
                value_hint: record.value_hint.filter(|_| value.is_none()),
                value,
                description: record.description,
                is_required: record.is_required,
                is_secret: record.is_secret,
                choices,
                name: None,
            })
        }
        "named" => Some(McpRegistryArgument::Named {
            name: NonEmptyText::new(record.name?)?,
            value,
            value_hint: None,
            description: record.description,
            is_required: record.is_required,
            is_secret: record.is_secret,
            choices,
        }),
        _ => None,
    }
}

// The contract's remote, or `None` when its record does not read, its address with no
// placeholder is not a web address, or its address template holds whitespace, starts with
// neither `http://`, `https://` nor a placeholder, or names a variable no key declares.
fn registry_remote(remote: Value) -> Option<McpRegistryRemote> {
    let remote: RemoteRecord = serde_json::from_value(remote).ok()?;
    let address = remote.url?;
    let TemplateReading {
        template,
        names_undeclared,
    } = registry_template(&address, &remote.variables);
    if names_undeclared {
        return None;
    }
    let url = if template.variables.is_empty() {
        let address = WebAddress::new(&address)?;
        McpRegistryTemplate {
            parts: vec![text_part(address.as_str())?],
            variables: Vec::new(),
        }
    } else {
        let starts_as_address = address.starts_with("http://")
            || address.starts_with("https://")
            || matches!(
                template.parts.first(),
                Some(McpRegistryTemplatePart::Variable { .. })
            );
        if address.chars().any(char::is_whitespace) || !starts_as_address {
            return None;
        }
        template
    };
    Some(McpRegistryRemote {
        transport: remote.transport?,
        url,
        headers: non_empty(
            remote
                .headers
                .into_iter()
                .filter_map(registry_input)
                .collect(),
        ),
    })
}

// The contract's environment variable or header, or `None` when its record does not read or it
// has no name. Its value is kept only as a template that names a declared variable and no
// undeclared one.
fn registry_input(input: Value) -> Option<McpRegistryInput> {
    let record: InputRecord = serde_json::from_value(input).ok()?;
    let template = record.value.as_deref().and_then(|value| {
        let reading = registry_template(value, &record.variables);
        let is_asked_whole = reading.names_undeclared || reading.template.variables.is_empty();
        (!is_asked_whole).then_some(reading.template)
    });
    Some(McpRegistryInput {
        name: NonEmptyText::new(record.name?)?,
        description: record.description,
        is_required: record.is_required,
        is_secret: record.is_secret,
        choices: registry_choices(record.choices),
        template,
    })
}

// `value` split into fixed text and its placeholders, each placeholder read as the registry reads
// one: `{`, one or more characters other than `}`, then `}`, left to right with no overlap; `{}`
// is text. A placeholder naming a variable no key of `variables` declares, or one whose record
// does not read, stays in the fixed text as written, and the reading says it met one. The
// template's variables are the declared ones its placeholders name, each once, in `variables`'
// order.
fn registry_template(value: &str, variables: &Map<String, Value>) -> TemplateReading {
    let declared: Vec<McpRegistryVariable> = variables
        .iter()
        .filter_map(|(name, record)| registry_variable(name, record))
        .collect();
    let mut parts = Vec::new();
    let mut named: Vec<&str> = Vec::new();
    let mut names_undeclared = false;
    let mut text_start = 0;
    let mut search_start = 0;
    while let Some(open) = value[search_start..].find('{').map(|at| search_start + at) {
        let Some(close) = value[open + 1..].find('}').map(|at| open + 1 + at) else {
            break;
        };
        if close == open + 1 {
            search_start = close;
            continue;
        }
        search_start = close + 1;
        let name = &value[open + 1..close];
        if !declared
            .iter()
            .any(|variable| variable.name.as_str() == name)
        {
            names_undeclared = true;
            continue;
        }
        parts.extend(text_part(&value[text_start..open]));
        parts.push(McpRegistryTemplatePart::Variable {
            name: NonEmptyText::new(name.to_owned())
                .expect("a placeholder names at least one character"),
            text: None,
        });
        if !named.contains(&name) {
            named.push(name);
        }
        text_start = search_start;
    }
    parts.extend(text_part(&value[text_start..]));
    let variables = declared
        .into_iter()
        .filter(|variable| named.contains(&variable.name.as_str()))
        .collect();
    TemplateReading {
        template: McpRegistryTemplate { parts, variables },
        names_undeclared,
    }
}

// `text` as a template's fixed text, or `None` when it is empty.
fn text_part(text: &str) -> Option<McpRegistryTemplatePart> {
    NonEmptyText::new(text.to_owned())
        .map(|text| McpRegistryTemplatePart::Text { text, name: None })
}

// The template variable `name` with `record`'s description, flags and choices, or `None` when
// its record does not read.
fn registry_variable(name: &str, record: &Value) -> Option<McpRegistryVariable> {
    let record = InputRecord::deserialize(record).ok()?;
    Some(McpRegistryVariable {
        name: NonEmptyText::new(name.to_owned())?,
        description: record.description,
        is_required: record.is_required,
        is_secret: record.is_secret,
        choices: registry_choices(record.choices),
    })
}

// The registry's choices in its order, or `None` when there are none, more than
// `MCP_REGISTRY_CHOICES_MAX_COUNT`, or one is not text a request value holds: a cut list would
// offer fewer choices than the server names.
fn registry_choices(choices: Option<Value>) -> Option<Vec<McpRequestValue>> {
    let Some(Value::Array(choices)) = choices else {
        return None;
    };
    if choices.len() > MCP_REGISTRY_CHOICES_MAX_COUNT {
        return None;
    }
    let choices = choices
        .into_iter()
        .map(|choice| {
            if let Value::String(choice) = choice {
                McpRequestValue::new(choice)
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    non_empty(choices)
}

// `items`, or `None` when there are none.
fn non_empty<T>(items: Vec<T>) -> Option<Vec<T>> {
    (!items.is_empty()).then_some(items)
}

#[cfg(test)]
mod tests;
