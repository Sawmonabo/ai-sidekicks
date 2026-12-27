//! An icon is an optional attachment. A missing image must never cost the tab its history.

use std::time::Duration;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::framing::{MAX_ATTACHMENT_BYTES, MAX_ONE_ATTACHMENT_BYTES};
use sidekicks_contracts::preview::page::{PreviewFavicon, PreviewPage, PreviewPageListFrame};
use sidekicks_contracts::wire::attachment::{self, Bytes};

use crate::cdp::{Page, Result};
use crate::tools::events::{Document, TEXT_LIMIT};

const LENGTH_BYTES: usize = MAX_ATTACHMENT_BYTES - MAX_ONE_ATTACHMENT_BYTES;
const MAX_ENCODED: usize = MAX_ONE_ATTACHMENT_BYTES.div_ceil(3) * 4;

/// Keep the wire frame's pages at the root for the directory's page-id lookup.
/// Only SQLite needs text for the attachments. Count their framing on every save.
pub(super) fn store(frame: &mut PreviewPageListFrame) -> Result<String> {
    let mut remaining = MAX_ATTACHMENT_BYTES;
    for page in &mut frame.pages {
        if let Some(icon) = &page.favicon {
            if let Some(left) = remaining.checked_sub(icon.data.as_bytes().len() + LENGTH_BYTES) {
                remaining = left;
            } else {
                page.favicon = None;
            }
        }
    }
    let (raw, icons) = attachment::write(frame)?;
    if icons.is_empty() {
        return Ok(String::from_utf8(raw)?);
    }
    let mut stored: Value = serde_json::from_slice(&raw)?;
    stored["icons"] = Value::Array(
        icons
            .into_iter()
            .map(|bytes| Value::String(BASE64_STANDARD.encode(bytes)))
            .collect(),
    );
    Ok(serde_json::to_string(&stored)?)
}

/// Restore the same frame, falling back to the tab metadata if an icon is damaged.
pub(super) fn read(raw: &str) -> Result<PreviewPageListFrame> {
    let mut stored: Value = serde_json::from_str(raw)?;
    let icons = stored
        .as_object_mut()
        .and_then(|object| object.remove("icons"));
    if let Some(Value::Array(icons)) = icons {
        let mut remaining = MAX_ATTACHMENT_BYTES;
        let buffers = icons
            .into_iter()
            .map(|text| {
                let text = text.as_str()?;
                if text.len() > remaining.div_ceil(3) * 4 {
                    return None;
                }
                let decoded = BASE64_STANDARD.decode(text).ok()?;
                remaining = remaining.checked_sub(decoded.len() + LENGTH_BYTES)?;
                Some(decoded.into())
            })
            .collect::<Option<Vec<_>>>();
        if let Some(buffers) = buffers
            && let Ok(frame) = attachment::parse(&serde_json::to_vec(&stored)?, buffers)
        {
            return Ok(frame);
        }
    }
    if let Some(pages) = stored.get_mut("pages").and_then(Value::as_array_mut) {
        for page in pages.iter_mut().filter_map(Value::as_object_mut) {
            page.insert("favicon".into(), Value::Null);
        }
    }
    Ok(serde_json::from_value(stored)?)
}

const ICON_SOURCE: &str = r#"function({limit, urlLimit}) {
    const links = document.head?.querySelectorAll('link[rel~="icon" i][href]');
    const urls = [];
    let room = urlLimit;
    if (links?.length) {
        // Sites often offer several sizes. Only Chromium knows which it loaded.
        for (const link of links) {
            const href = link.href;
            if (href.length > limit || (link.media && !matchMedia(link.media).matches)) continue;
            if (href.startsWith('data:image/')) {
                const split = href.indexOf(',');
                if (split < 0) continue;
                const [media, ...options] = href.slice(5,split).toLowerCase().split(';');
                return {media, body:decodeURIComponent(href.slice(split+1)), base64Encoded:options.includes('base64')};
            }
            if (!href || href.length > room) continue;
            const url = URL.parse(href);
            if (!url || (url.protocol !== 'http:' && url.protocol !== 'https:')) continue;
            url.hash = '';
            urls.push(url.href);
            room -= href.length;
        }
    } else {
        urls.push(new URL('/favicon.ico', location.href).href);
    }
    return {urls};
}"#;

impl Page {
    /// Read only the top document's own declaration or its completed browser request.
    pub(crate) async fn refresh_icon(&self, tab: &mut PreviewPage) {
        if let Ok(Some(icon)) =
            tokio::time::timeout(Duration::from_millis(500), self.favicon(tab)).await
        {
            tab.favicon = Some(icon);
        }
    }

    async fn favicon(&self, tab: &PreviewPage) -> Option<PreviewFavicon> {
        let document = self.events().document();
        if !Document::ready(tab, Some(&document)) {
            return None;
        }
        let source = self
            .evaluate(
                ICON_SOURCE,
                json!({"limit":MAX_ENCODED,"urlLimit":TEXT_LIMIT}),
            )
            .await
            .ok()?;
        let (media_type, response) = if let Some(urls) = source["urls"].as_array() {
            if !document.current() {
                return None;
            }
            let (id, media_type) = self.events().icon_response(urls)?;
            let response = self
                .send("Network.getResponseBody", json!({"requestId": id}))
                .await
                .ok()?;
            (media_type, response)
        } else {
            (
                serde_json::from_value(source["media"].clone()).ok()?,
                source,
            )
        };
        let body = response["body"].as_str()?;
        if !document.current() || body.len() > MAX_ENCODED {
            return None;
        }
        let bytes = if response["base64Encoded"].as_bool()? {
            BASE64_STANDARD.decode(body).ok()?
        } else {
            body.as_bytes().to_vec()
        };
        Some(PreviewFavicon {
            media_type,
            data: Bytes::new(bytes.into())?,
        })
    }
}
