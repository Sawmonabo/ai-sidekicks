//! The web address: one signed `POST` of each moment's message to the address the person saved.
//! The address is a secret, since chat services put their token in it, so it is kept in the
//! keychain beside its signing secret and shown back only as its scheme and host.

use reqwest::Url;
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::wire::text::NonEmptyText;

mod message;
mod post;
pub(crate) mod queue;
pub mod sender;
pub(crate) mod signature;

/// The delivery secrets' keychain account holding the saved address.
pub(crate) const WEB_ADDRESS_ACCOUNT: &str = "web-address";

/// The delivery secrets' keychain account holding the address's signing secret.
pub(crate) const SIGNING_SECRET_ACCOUNT: &str = "web-address-signing-secret";

/// The part of `address` that may be shown back: its scheme and host, `https://ntfy.sh`, with no
/// port, path, query or user info; an IPv6 host keeps its brackets and an international one reads
/// in its ASCII form.
pub(crate) fn shown_host(address: &WebAddress) -> NonEmptyText {
    let parsed = Url::parse(address.as_str()).expect("a web address parses");
    let host = parsed
        .host_str()
        .expect("an http or https address has a host");
    NonEmptyText::new(format!("{}://{host}", parsed.scheme()))
        .expect("a scheme and host are not empty")
}

#[cfg(test)]
mod receiver_double;
