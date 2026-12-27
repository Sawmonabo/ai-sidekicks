//! Resolve an outgoing account from the directory before considering custom settings.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use sidekicks_contracts::attention::{
    AttentionDeliveryMissing, MAIL_DOMAIN_FILTER_PATTERN, MICROSOFT_MAIL_HOST_PATTERN, MailDomain,
};
use sidekicks_contracts::machine::settings::{EmailDigestSettings, MailboxChange};
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;

static SERVERS: LazyLock<BTreeMap<MailDomain, Server>> = LazyLock::new(|| {
    let directory: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(include_str!("../../../../vendor/nodemailer/services.json"))
            .expect("the checked services file holds a directory");
    let mut servers = BTreeMap::new();
    for (name, data) in directory {
        let entry: DirectoryEntry =
            serde_json::from_value(data).expect("the checked directory holds mail services");
        let Some(host) = entry.host.filter(|_| !entry.ignore_tls) else {
            continue;
        };
        let port = match entry.port {
            None => 587,
            Some(ServerPort::Number(port)) => port,
            Some(ServerPort::Text(text)) => text.parse().expect("a checked mail port is numeric"),
        };
        let server = Server {
            host,
            port,
            login_first: entry.auth_method.as_deref() == Some("LOGIN"),
        };
        for key in std::iter::once(name)
            .chain(entry.aliases)
            .chain(entry.domains)
        {
            let domain = domain_key(&key).expect("a directory key has an ASCII lookup name");
            servers.insert(domain, server.clone());
        }
    }
    servers
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectoryEntry {
    host: Option<String>,
    port: Option<ServerPort>,
    auth_method: Option<String>,
    #[serde(default, rename = "ignoreTLS")]
    ignore_tls: bool,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    domains: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ServerPort {
    Number(u16),
    Text(String),
}

#[derive(Clone)]
struct Server {
    host: String,
    port: u16,
    login_first: bool,
}

/// Effective mailbox and endpoint, with the directory taking precedence.
pub(super) struct MailServer<'settings> {
    pub(super) send_to: &'settings str,
    pub(super) host: &'settings str,
    pub(super) port: u16,
    pub(super) user_name: &'settings str,
    pub(super) login_first: bool,
}

impl MailServer<'_> {
    /// Whether this endpoint requires browser sign-in and delivery through Graph.
    pub(super) fn is_microsoft(&self) -> bool {
        is_microsoft(self.host)
    }
}

/// Apply an edit to the reviewed mailbox. A destination edit stops automatic delivery and
/// clears overrides no longer used by the new transport.
pub fn apply_mailbox_change(settings: &mut EmailDigestSettings, change: MailboxChange) {
    match change {
        MailboxChange::EmailDigest { value } => {
            settings.enabled = value;
            return;
        }
        MailboxChange::SendTo { value } => settings.send_to = value,
        MailboxChange::MailServer { value } => settings.mail_server = value,
        MailboxChange::Port { value } => settings.port = value,
        MailboxChange::UserName { value } => settings.user_name = value,
    }
    settings.enabled = false;
    if settings
        .send_to
        .as_ref()
        .is_none_or(|address| directory_server(address.as_str()).is_some())
    {
        settings.mail_server = None;
        settings.port = None;
        settings.user_name = None;
    } else if custom_host(settings).is_some_and(is_microsoft) {
        settings.port = None;
        settings.user_name = None;
    }
}

fn directory_server(address: &str) -> Option<&'static Server> {
    domain_key(address).and_then(|key| SERVERS.get(&key))
}

fn custom_host(settings: &EmailDigestSettings) -> Option<&str> {
    settings
        .mail_server
        .as_ref()
        .map(|host| host.as_str().trim_matches(is_ecmascript_whitespace))
        .filter(|host| !host.is_empty())
}

/// Selects the outgoing service or names the missing field.
pub(super) fn resolve(
    settings: &EmailDigestSettings,
) -> Result<MailServer<'_>, AttentionDeliveryMissing> {
    let send_to = settings
        .send_to
        .as_ref()
        .ok_or(AttentionDeliveryMissing::Address)?
        .as_str();
    if let Some(server) = directory_server(send_to) {
        return Ok(MailServer {
            send_to,
            host: &server.host,
            port: server.port,
            user_name: send_to,
            login_first: server.login_first,
        });
    }
    let host = custom_host(settings).ok_or(AttentionDeliveryMissing::MailServer)?;
    Ok(MailServer {
        send_to,
        host,
        port: settings.port.map_or(587, Port::get),
        user_name: settings
            .user_name
            .as_ref()
            .map_or(send_to, |name| name.as_str()),
        login_first: false,
    })
}

/// The two directory views the page uses while an address is being typed.
pub(in crate::attention::delivery) fn domains() -> (Vec<MailDomain>, Vec<MailDomain>) {
    let microsoft = SERVERS
        .iter()
        .filter(|(_, server)| is_microsoft(&server.host))
        .map(|(key, _)| key.clone())
        .collect();
    (SERVERS.keys().cloned().collect(), microsoft)
}

fn domain_key(address: &str) -> Option<MailDomain> {
    static FILTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(MAIL_DOMAIN_FILTER_PATTERN).expect("the mail domain filter is valid")
    });
    MailDomain::new(FILTER.replace_all(address, "").to_ascii_lowercase())
}

fn is_microsoft(server: &str) -> bool {
    static HOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(MICROSOFT_MAIL_HOST_PATTERN).expect("the Microsoft mail host pattern is valid")
    });
    HOST.is_match(server)
}
