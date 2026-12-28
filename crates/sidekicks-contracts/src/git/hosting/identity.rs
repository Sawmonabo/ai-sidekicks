//! A link survives a branch switch. Normalize pasted links and historical opening events alike.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use super::{GitHostKind, GitReviewSubmitRequest};
use crate::git::shared::{ChangeRequestNumber, HostingAddress};
use crate::web_address::WebAddress;

/// A single request on a specific host and repository, independent of its current head.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChangeRequestIdentity {
    /// The service that owns the request.
    pub host_kind: GitHostKind,
    /// The canonical request page, including host and repository.
    pub url: HostingAddress,
    /// The number in this repository.
    pub number: ChangeRequestNumber,
}

impl GitReviewSubmitRequest {
    /// Compares the selected request with a host response or a saved review destination.
    pub fn targets(&self, url: &HostingAddress) -> bool {
        ChangeRequestIdentity::from_url(&self.request_url).is_some_and(|selected| {
            selected.number == self.change_request_number
                && ChangeRequestIdentity::from_url(url) == Some(selected)
        })
    }
}

impl ChangeRequestIdentity {
    /// Reads a request URL, dropping any query, fragment or trailing slash. The workspace
    /// separately checks the registered service and the host's response before acting.
    pub fn from_url(address: &HostingAddress) -> Option<Self> {
        let raw = address.0.as_str();
        let page = Url::parse(raw).ok()?;
        if !page.username().is_empty() || page.password().is_some() || page.port().is_some() {
            return None;
        }
        let host = page.domain()?.trim_end_matches('.');
        let path = raw
            .split(['?', '#'])
            .next()?
            .split_once("://")?
            .1
            .split_once('/')?
            .1;
        if path.contains('\\') || path != page.path().strip_prefix('/')? {
            return None;
        }
        let (prefix, digits) = path.trim_end_matches('/').rsplit_once('/')?;
        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let number = serde_json::from_str::<ChangeRequestNumber>(digits).ok()?;
        let (host_kind, repository) = if let Some(path) = prefix.strip_suffix("/pull") {
            (GitHostKind::Github, path)
        } else {
            (
                GitHostKind::Gitlab,
                prefix.strip_suffix("/-/merge_requests")?,
            )
        };
        Self::in_repository(host_kind, &format!("{host}/{repository}"), number)
    }

    /// Resolves a number against a selected host and repository. Invalid paths cannot become
    /// CLI arguments or API endpoints.
    pub fn in_repository(
        host_kind: GitHostKind,
        repository: &str,
        number: ChangeRequestNumber,
    ) -> Option<Self> {
        let repository = Self::canonical_repository(host_kind, repository)?;
        let route = match host_kind {
            GitHostKind::Github => "pull",
            GitHostKind::Gitlab => "-/merge_requests",
        };
        let url = WebAddress::new(&format!("https://{repository}/{route}/{}", number.get()))?;
        Some(Self {
            host_kind,
            url: HostingAddress(url),
            number,
        })
    }

    /// One case-insensitive repository key for request targets and source forks.
    pub fn canonical_repository(host_kind: GitHostKind, repository: &str) -> Option<String> {
        let (host, project) = repository.split_once('/')?;
        let parts = project.split('/').count();
        if host.is_empty()
            || parts < 2
            || (host_kind == GitHostKind::Github && parts != 2)
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            || project.split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._+".contains(&b))
            })
        {
            return None;
        }
        Some(repository.to_ascii_lowercase())
    }

    /// Returns the host and project path only when every field names the same canonical page.
    pub fn repository(&self) -> Option<&str> {
        if Self::from_url(&self.url).as_ref() != Some(self) {
            return None;
        }
        let url = self.url.0.as_str().strip_prefix("https://")?;
        let route = match self.host_kind {
            GitHostKind::Github => "/pull/",
            GitHostKind::Gitlab => "/-/merge_requests/",
        };
        Some(url.rsplit_once(route)?.0)
    }
}
