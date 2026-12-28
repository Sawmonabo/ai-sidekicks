//! Authenticated API requests through the repository's hosting CLI. Review bodies are JSON
//! on standard input so neither process arguments nor option expansion can change them.

use std::sync::atomic::{AtomicUsize, Ordering};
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

// One host is opened for one operation. Nested connections share the same time,
// response-byte and page budgets, even when several reads run concurrently.
#[derive(Default)]
pub(super) struct ReadBudget {
    started: std::sync::OnceLock<tokio::time::Instant>,
    pages: AtomicUsize,
    bytes: AtomicUsize,
}

struct Page {
    body: String,
    tag: Option<String>,
    next_number: Option<usize>,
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
            let Some(reply) = self
                .request_page("GET", &endpoint, None, if page == 1 { tag } else { None })
                .await?
            else {
                return if page == 1 && tag.is_some() {
                    Ok(None)
                } else {
                    Err(HostingError::Refused)
                };
            };
            let rows = serde_json::from_str::<Vec<T>>(&reply.body)?;
            if reply.next_number.is_some_and(|next| next != page + 1)
                || (reply.next_number.is_some() && rows.is_empty())
            {
                return Err(HostingError::Refused);
            }
            items.extend(rows);
            if reply.next_number.is_none() {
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
        let read = method == "GET"
            || (path == "graphql"
                && input
                    .and_then(|input| input.get("query")?.as_str())
                    .is_some_and(|query| query.trim_start().starts_with("query")));
        let operation = request.send(self.git, self.place);
        let output = if read {
            if self.budget.pages.fetch_add(1, Ordering::Relaxed) >= 512 {
                return Err(HostingError::Refused);
            }
            let start = self.budget.started.get_or_init(tokio::time::Instant::now);
            tokio::time::timeout_at(*start + self.git.limits.timeout, operation)
                .await
                .map_err(|_elapsed| HostingError::Connection("Request timed out".into()))??
        } else {
            // A read deadline cannot interrupt a write already sent to the host.
            operation.await?
        };
        let result = match output {
            Output::Missing => return Err(HostingError::NotAvailable),
            Output::Log { .. } => return Err(HostingError::Refused),
            Output::Success(response) => page(&response, None)?,
            Output::Refused { response, detail } => page(&response, Some(detail))?,
        };
        if read && let Some(reply) = &result {
            let bytes = reply.body.len();
            let prior = self.budget.bytes.fetch_add(bytes, Ordering::Relaxed);
            if prior.saturating_add(bytes) > self.git.limits.output_bytes {
                return Err(HostingError::Refused);
            }
        }
        Ok(result)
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
    let mut next_number = header("x-next-page")
        .filter(|value| !value.is_empty() && *value != "0")
        .map(str::parse::<usize>)
        .transpose()
        .map_err(|error| {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "invalid next page number from the hosting tool"
            );
            HostingError::Refused
        })?;
    // Both list readers use numeric pages. Validate the cursor, never follow a returned URL.
    if let Some(link) =
        header("link").and_then(|links| links.split(',').find(|link| link.contains("rel=\"next\"")))
    {
        let address = link
            .trim()
            .strip_prefix('<')
            .and_then(|value| value.split_once('>'))
            .and_then(|(url, _)| url::Url::parse(url).ok())
            .ok_or(HostingError::Refused)?;
        let page = address
            .query_pairs()
            .find(|(key, _)| key == "page")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .ok_or(HostingError::Refused)?;
        if next_number.replace(page).is_some_and(|next| next != page) {
            return Err(HostingError::Refused);
        }
    }
    Ok(Some(Page {
        next_number,
        body: rest[offset..].to_owned(),
        tag: header("etag").map(str::to_owned),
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
