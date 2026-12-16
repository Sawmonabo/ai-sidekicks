//! One in-flight request per step preserves item order and the engine's per-item error policy.
//! Buffered responses fit the existing inline budget. Larger bodies continue into a streamed file.

use std::io::{self, Cursor};

use crate::engine::ports::{PortError, step_http_client};
use crate::wsl::{self, Request, read_bytes};
use futures::TryStreamExt as _;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::{Method, StatusCode, Url};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use sidekicks_contracts::workflow::run::step::record::WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
use sidekicks_platforms::wsl::WslStream;
use tokio::io::AsyncWriteExt as _;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::io::StreamReader;

use super::{Items, NodeKind, Parameters, StepContext, bounded, failed};
use crate::engine::ports::artifacts::StepArtifact;
use crate::kinds::StepFailure;
use crate::kinds::items::{attach, data_item, item_kind, publish, text};

const MAX_REDIRECTS: usize = 10;
const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const BODY_METHODS: [&str; 4] = ["POST", "PUT", "PATCH", "DELETE"];

/// The Credential and the values of custom headers are the only fields that resolve secrets.
pub(super) fn kind() -> NodeKind {
    let methods = METHODS.map(|method| json!({"value":method,"label":method}));
    item_kind(
        "developer.http",
        "Send an HTTP request for each item.",
        "globe",
        json!([
            {"id":"method","label":"Method","type":"select","options":methods,"default":"GET","required":true},
            {"id":"url","label":"URL","type":"expression","required":true},
            {"id":"auth","label":"Credential","type":"secret","sensitive":true,
             "help":"Sealed in this computer’s keychain. The value never enters the document."},
            {"id":"headers","label":"Headers","type":"collection","multiple":true,"fields":[
                {"id":"name","label":"Name","type":"string","required":true},
                {"id":"value","label":"Value","type":"string","sensitive":true,"required":true}
            ]},
            {"id":"body","label":"Body","type":"json","showWhen":{"method":BODY_METHODS}},
            {"id":"split","label":"Split the array into items","type":"boolean","default":true},
            {"id":"timeoutMs","label":"Timeout (ms)","type":"number"}
        ]),
        WorkflowNodeSideEffects::External,
        |context, params, _| Box::pin(bounded(context, params, send(context, params))),
    )
}

fn secret<'a>(context: &'a StepContext, name: &str) -> Option<&'a str> {
    context
        .secrets
        .iter()
        .find(|entry| entry.parameter == name)
        .map(|entry| entry.value.expose_secret())
}

fn headers(context: &StepContext, params: &Parameters) -> Result<HeaderMap, StepFailure> {
    let mut headers = HeaderMap::new();
    let Some(entries) = params.get("headers") else {
        return Ok(headers);
    };
    for (index, entry) in entries
        .as_array()
        .ok_or_else(|| failed("Headers must be a list."))?
        .iter()
        .enumerate()
    {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| HeaderName::from_bytes(name.as_bytes()).ok())
            .ok_or_else(|| failed(format!("Header {} needs a valid name.", index + 1)))?;
        let value = secret(context, &format!("headers[{index}].value"))
            .or_else(|| {
                entry
                    .get("value")?
                    .as_str()
                    .filter(|value| !value.starts_with("secret://"))
            })
            .ok_or_else(|| failed(format!("Header {} needs a value.", index + 1)))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| failed(format!("Header {} has an invalid value.", index + 1)))?;
        value.set_sensitive(true);
        headers.try_append(name, value).map_err(failed)?;
    }
    Ok(headers)
}

async fn send(context: &StepContext, params: &Parameters) -> Items {
    let verb = text(params, "method", "GET")?;
    if !METHODS.contains(&verb) {
        return Err(failed("Choose a valid HTTP method."));
    }
    let mut method = Method::from_bytes(verb.as_bytes()).map_err(failed)?;
    let mut url = Url::parse(text(params, "url", "")?).map_err(failed)?;
    let mut auth = secret(context, "auth");
    if params.contains_key("auth") && auth.is_none() {
        return Err(failed("Choose a saved credential."));
    }
    let mut headers = headers(context, params)?;
    let mut body = params.get("body").filter(|_| BODY_METHODS.contains(&verb));
    let split = params
        .get("split")
        .map_or(Some(true), Value::as_bool)
        .ok_or_else(|| failed("Choose whether to split the array into items."))?;
    for redirect in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(failed(
                "Use an HTTP or HTTPS URL without embedded credentials.",
            ));
        }
        if redirect == 0 {
            context.write_log(&format!("{method} {url}"));
        }
        let response = send_once(context, &method, &url, &headers, auth, body)
            .await
            .map_err(failed)?;
        let status = response.status;
        if status.is_success() {
            return receive(context, response, split, method == Method::HEAD).await;
        }
        let to_get = match status {
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
            StatusCode::SEE_OTHER => method != Method::HEAD,
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => false,
            _ => return Err(failed(format!("HTTP {status}"))),
        };
        let next = response
            .location
            .as_deref()
            .and_then(|location| url.join(location).ok())
            .ok_or_else(|| failed(format!("HTTP {status} has no valid redirect location.")))?;
        if url.origin() != next.origin() {
            auth = None;
            headers.clear();
        }
        if to_get {
            body = None;
            method = Method::GET;
            headers.remove(CONTENT_TYPE);
            headers.remove(reqwest::header::CONTENT_LENGTH);
            headers.remove(reqwest::header::TRANSFER_ENCODING);
        }
        url = next;
    }
    Err(failed(format!("HTTP exceeded {MAX_REDIRECTS} redirects.")))
}

struct Response {
    status: StatusCode,
    location: Option<String>,
    media_type: String,
    stream: Box<dyn AsyncRead + Unpin + Send>,
}

async fn send_once(
    context: &StepContext,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    auth: Option<&str>,
    body: Option<&Value>,
) -> Result<Response, PortError> {
    let mut request = context
        .http
        .request(method.clone(), url.clone())
        .headers(headers.clone());
    if let Some(auth) = auth {
        request = request.bearer_auth(auth);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let Some(mut stream) = wsl::open(context, Request::Http).await? else {
        return execute(request).await;
    };
    // Redirects are decided by the daemon. Only send the headers authorized for this origin.
    let built = request.build().map_err(reqwest::Error::without_url)?;
    let headers = built
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect::<Vec<_>>();
    let bytes = built.body().and_then(reqwest::Body::as_bytes);
    stream
        .reply(&(
            method.as_str(),
            url.as_str(),
            headers,
            bytes.map(<[u8]>::len),
        ))
        .await?;
    if let Some(bytes) = bytes {
        stream.write_all(bytes).await?;
    }
    let (status, location, media_type): (u16, Option<String>, String) = stream.read_reply().await?;
    Ok(Response {
        status: StatusCode::from_u16(status)?,
        location,
        media_type,
        stream: Box::new(stream),
    })
}

async fn execute(request: reqwest::RequestBuilder) -> Result<Response, PortError> {
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let media_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map_or_else(
            || "text/plain".to_owned(),
            |value| value.trim().to_ascii_lowercase(),
        );
    let stream = StreamReader::new(Box::pin(
        response
            .bytes_stream()
            .map_err(|error| io::Error::other(error.without_url())),
    ));
    Ok(Response {
        status,
        location,
        media_type,
        stream: Box::new(stream),
    })
}

type HttpRequest = (String, String, Vec<(String, Vec<u8>)>, Option<usize>);

/// A single redirect hop in the distribution. Canceling the step closes the request stream.
pub(crate) async fn serve(mut stream: WslStream) -> io::Result<()> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let (method, url, headers, length): HttpRequest = stream.read_reply().await?;
    let client = if let Some(client) = CLIENT.get() {
        client
    } else {
        let client = step_http_client().map_err(io::Error::other)?;
        CLIENT.get_or_init(|| client)
    };
    let method = Method::from_bytes(method.as_bytes()).map_err(io::Error::other)?;
    let mut request = client.request(method, url);
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(io::Error::other)?;
        let mut value = HeaderValue::from_bytes(&value).map_err(io::Error::other)?;
        value.set_sensitive(true);
        request = request.header(name, value);
    }
    if let Some(length) = length {
        request = request.body(read_bytes(&mut stream, length).await?);
    }
    let (mut reader, mut writer) = stream.split();
    tokio::select! {
        _=reader.read_u8()=>Err(io::ErrorKind::Interrupted.into()),
        result=async{
            let mut response=execute(request).await.map_err(io::Error::other)?;
            writer.reply(&(response.status.as_u16(),response.location,response.media_type)).await?;
            if response.status.is_success(){tokio::io::copy(&mut response.stream,&mut writer).await?;}
            Ok(())
        }=>result
    }
}

async fn receive(context: &StepContext, response: Response, split: bool, head: bool) -> Items {
    let Response {
        media_type,
        mut stream,
        ..
    } = response;
    let is_json = media_type == "application/json" || media_type.ends_with("+json");
    let is_text = media_type.starts_with("text/")
        || media_type.ends_with("+xml")
        || matches!(
            media_type.as_str(),
            "application/xml" | "application/javascript" | "application/x-www-form-urlencoded"
        );
    if !head && !is_json && !is_text {
        return attachment(context, media_type, stream).await;
    }
    let mut prefix = Vec::new();
    (&mut stream)
        .take((WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP + 1) as u64)
        .read_to_end(&mut prefix)
        .await
        .map_err(failed)?;
    if prefix.len() > WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP {
        return attachment(context, media_type, Cursor::new(prefix).chain(stream)).await;
    }
    if is_json && !prefix.is_empty() {
        let value = serde_json::from_slice(&prefix).map_err(failed)?;
        if split && let Value::Array(values) = value {
            context.record_split(values.len());
            return Ok(values.into_iter().map(data_item).collect());
        }
        return Ok(vec![data_item(value)]);
    }
    Ok(vec![data_item(
        json!({"data":String::from_utf8_lossy(&prefix)}),
    )])
}

async fn attachment(
    context: &StepContext,
    media_type: String,
    reader: impl AsyncRead + Unpin + Send + 'static,
) -> Items {
    let file = publish(
        context,
        StepArtifact {
            name: "response".to_owned(),
            media_type: context.redaction.scrub(&media_type).into_owned(),
            saved: false,
            source: super::scrubbed(context, reader),
        },
    )
    .await?;
    let mut item = data_item(json!({}));
    attach(&mut item, "data".to_owned(), file);
    Ok(vec![item])
}
