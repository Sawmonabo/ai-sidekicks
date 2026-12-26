//! A hook POST goes to the configured address once. No redirect receives another copy
//! of the event or its headers, and failures never carry the URL.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use reqwest::Url;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;
use sidekicks_platforms::PathRules;
use sidekicks_provider::port::agent_hook::{AgentHookRequest, HookDispatch};
use sidekicks_std::outbound_http::{CappedBodyError, read_capped_body};

use super::{Failure, HookServices, OUTPUT_BYTES, read_answer};

static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([a-zA-Z_][a-zA-Z0-9_]*)\}|\$([a-zA-Z_][a-zA-Z0-9_]*)")
        .expect("a fixed variable pattern")
});

impl HookServices {
    /// Posts one event with only explicitly allowed variables expanded in headers.
    pub(super) async fn send_http(
        &self,
        request: &AgentHookRequest,
        url: String,
        headers: Option<BTreeMap<String, String>>,
        allowed: &[String],
        dispatch: HookDispatch,
    ) -> Result<Value, Failure> {
        let url = Url::parse(&url)?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("A hook needs an HTTP address without embedded credentials.".into());
        }
        let client = self.http.client()?;
        let mut post = client.post(url).json(&request.input);
        if let Some(headers) = headers {
            for (key, text) in headers {
                let name = HeaderName::from_bytes(key.as_bytes())?;
                let expanded = VARIABLE.replace_all(&text, |captures: &Captures<'_>| {
                    let variable = captures
                        .get(1)
                        .or_else(|| captures.get(2))
                        .expect("one variable")
                        .as_str();
                    if allowed.iter().any(|name| name == variable) {
                        PathRules::NATIVE
                            .environment_value(&request.command_environment, variable)
                            .unwrap_or_default()
                            .to_owned()
                    } else {
                        String::new()
                    }
                });
                let mut value = HeaderValue::from_str(&expanded)?;
                value.set_sensitive(true);
                post = post.header(name, value);
            }
        }
        let post = post.build().map_err(reqwest::Error::without_url)?;
        dispatch.verify().await?;
        let response = client
            .execute(post)
            .await
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(format!("The hook returned HTTP {}.", response.status()).into());
        }
        let bytes =
            read_capped_body(response, OUTPUT_BYTES)
                .await
                .map_err(|error| match error {
                    CappedBodyError::Read(error) => CappedBodyError::Read(error.without_url()),
                    too_large @ CappedBodyError::TooLarge { .. } => too_large,
                })?;
        read_answer(&bytes)
    }
}
