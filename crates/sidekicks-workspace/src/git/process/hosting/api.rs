//! Authenticated API requests through the repository's hosting CLI. Review bodies are JSON
//! on standard input so neither process arguments nor option expansion can change them.

use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sidekicks_contracts::git::hosting::GitHostKind;

use super::{GitHosting, HostingError, Output, Request};

/// Sends a GraphQL operation through this repository's signed-in CLI.
pub(super) async fn graph<T: DeserializeOwned>(
    host: &GitHosting<'_>,
    query: &str,
    variables: Value,
) -> Result<T, HostingError> {
    #[derive(Deserialize)]
    struct Response<T> {
        data: T,
    }
    let input = json!({"query":query, "variables":variables});
    let result: Response<T> = host.api("POST", "graphql", Some(&input)).await?;
    Ok(result.data)
}

struct Page {
    body: String,
    tag: Option<String>,
    has_next: bool,
}

impl GitHosting<'_> {
    /// Addresses a resource in this remote repository, including nested project paths.
    pub(super) fn project_path(&self, suffix: &str) -> String {
        let (_, project) = self.address();
        match self.kind {
            GitHostKind::Github => format!("repos/{project}/{suffix}"),
            GitHostKind::Gitlab => format!("projects/{}/{suffix}", project.replace('/', "%2F")),
        }
    }

    /// Sends a single authenticated request and decodes its JSON answer.
    pub(super) async fn api<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        input: Option<&Value>,
    ) -> Result<T, HostingError> {
        let response = self
            .request_page(method, path, input, None)
            .await?
            .ok_or(HostingError::Refused)?;
        Ok(serde_json::from_str(&response.body)?)
    }

    /// Sends a mutation whose success is conveyed by its status.
    pub(super) async fn api_empty(
        &self,
        method: &str,
        path: &str,
        input: Option<&Value>,
    ) -> Result<(), HostingError> {
        self.request_page(method, path, input, None)
            .await?
            .ok_or(HostingError::Refused)?;
        Ok(())
    }

    /// Collects every page of one list.
    pub(super) async fn api_pages<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, HostingError> {
        self.pages(path, None)
            .await?
            .map(|(rows, _)| rows)
            .ok_or(HostingError::Refused)
    }

    /// A validator covers one page. When the list spans several pages, read them all anew.
    pub(super) async fn pages<T: DeserializeOwned>(
        &self,
        path: &str,
        tag: Option<&str>,
    ) -> Result<Option<(Vec<T>, Option<String>)>, HostingError> {
        let mut items = Vec::new();
        let delimiter = if path.contains('?') { '&' } else { '?' };
        let mut page = 1_usize;
        loop {
            let endpoint = format!("{path}{delimiter}per_page=100&page={page}");
            let Some(reply) = self.request_page("GET", &endpoint, None, tag).await? else {
                return Ok(None);
            };
            items.extend(serde_json::from_str::<Vec<T>>(&reply.body)?);
            if !reply.has_next {
                return Ok(Some((items, (page == 1).then_some(reply.tag).flatten())));
            }
            page += 1;
        }
    }

    async fn request_page(
        &self,
        method: &str,
        path: &str,
        input: Option<&Value>,
        tag: Option<&str>,
    ) -> Result<Option<Page>, HostingError> {
        let (host, _) = self.address();
        let mut request = Request::new(
            self.kind,
            Some(self.root),
            &[
                "api",
                "--hostname",
                host,
                "--include",
                "--method",
                method,
                path,
            ],
        );
        if let Some(input) = input {
            request.args.extend([
                "--input".into(),
                "-".into(),
                "--header".into(),
                "Content-Type: application/json".into(),
            ]);
            request.input = Some(serde_json::to_string(input)?);
        }
        if let Some(tag) = tag {
            request
                .args
                .extend(["--header".into(), format!("If-None-Match: {tag}")]);
        }
        match request.send(self.git, self.place).await? {
            Output::Missing => Err(HostingError::NotAvailable),
            Output::Log { .. } => Err(HostingError::Refused),
            Output::Success(response) => page(&response, None),
            Output::Refused { response, detail } => page(&response, Some(detail)),
        }
    }
}

fn page(response: &str, failure: Option<String>) -> Result<Option<Page>, HostingError> {
    // The tools print a status line (including HTTP/2) followed by HTTP/1 header lines.
    let Some((status, rest)) = response
        .split_once('\n')
        .filter(|(line, _)| line.starts_with("HTTP/"))
    else {
        return Err(failure.map_or(HostingError::Refused, HostingError::Connection));
    };
    let code = status
        .split_ascii_whitespace()
        .nth(1)
        .ok_or(HostingError::Refused)?;
    // gh also exits nonzero on 304.
    if code == "304" {
        return Ok(None);
    }
    let mut fields = [httparse::EMPTY_HEADER; 128];
    let httparse::Status::Complete((offset, headers)) =
        httparse::parse_headers(rest.as_bytes(), &mut fields)?
    else {
        return Err(HostingError::Refused);
    };
    let header = |name: &str| {
        headers
            .iter()
            .find(|field| field.name.eq_ignore_ascii_case(name))
            .and_then(|field| std::str::from_utf8(field.value).ok())
            .map(str::trim)
    };
    if let Some(message) = failure {
        let empty =
            header("x-ratelimit-remaining").or_else(|| header("ratelimit-remaining")) == Some("0");
        let limited = code == "429" || empty || message.to_ascii_lowercase().contains("rate limit");
        let after = header("retry-after").and_then(retry_after);
        let reset = limited
            .then(|| header("x-ratelimit-reset").or_else(|| header("ratelimit-reset")))
            .flatten()
            .and_then(|text| text.parse::<u64>().ok())
            .and_then(|seconds| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
            .map(until);
        if let Some(wait) = after
            .max(reset)
            .or_else(|| limited.then_some(Duration::from_secs(60)))
        {
            return Err(HostingError::Limited { message, wait });
        }
        if code.starts_with('5') || code == "408" {
            return Err(HostingError::Connection(message));
        }
        return Err(HostingError::Host(message));
    }
    Ok(Some(Page {
        body: rest[offset..].to_owned(),
        tag: header("etag").map(str::to_owned),
        has_next: header("link").is_some_and(|links| links.contains("rel=\"next\""))
            || header("x-next-page").is_some_and(|next| !next.is_empty() && next != "0"),
    }))
}

fn retry_after(value: &str) -> Option<Duration> {
    value
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| httpdate::parse_http_date(value).ok().map(until))
}

fn until(at: SystemTime) -> Duration {
    at.duration_since(SystemTime::now()).unwrap_or_default()
}
