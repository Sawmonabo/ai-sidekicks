//! Rehydrate private image slots under each physical rollout's owner before flattening.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use sidekicks_provider::driver::import::transfer::NativeStage;
use uuid::Uuid;

use super::invalid;
use crate::service::sqlite;

// Codex's on-disk "Image unavailable" placeholder marks the slots eligible for
// hydration. A pointer must never replace an existing inline image.
const UNAVAILABLE: &str = "iVBORw0KGgoAAAANSUhEUgAAAHgAAAAYAQAAAAAZ6wQlAAAAiElEQVR42r2QKw7CQBiEv/2rScDVsSeAHoEbcBdM7QbB4zYcoQ5biaxAYBqWYEjIMojyPACMmsk3YjJOfMn4d749nJrYfHL37K/3K18Ox9s0SwGD0eVYMw1RPU0wIMczXxYZHWdHJIXNlazCgD4xOrxBlw+DwmtRt+dTBZJU6iUDyN/73I//uQNz3zV8D3vRdAAAAABJRU5ErkJggg==";

#[derive(Deserialize)]
struct Image<'a> {
    pointer: &'a str,
    digest: &'a str,
    prefix: &'a str,
}

enum Encoding {
    DataUrl,
    Original,
    Base64,
}

impl Encoding {
    fn placeholder(&self, text: &str) -> bool {
        match self {
            Self::Base64 => text == UNAVAILABLE,
            Self::DataUrl | Self::Original => {
                text.strip_prefix("data:image/png;base64,") == Some(UNAVAILABLE)
            }
        }
    }

    fn accepts(&self, prefix: &str) -> bool {
        fn token(text: &str) -> bool {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
        }
        match self {
            Self::Original => prefix == "data:application/octet-stream;base64,",
            Self::Base64 => prefix.is_empty(),
            Self::DataUrl => prefix
                .strip_prefix("data:image/")
                .and_then(|value| value.strip_suffix(";base64,"))
                .is_some_and(|media| {
                    let mut parts = media.split(';');
                    parts.next().is_some_and(token)
                        && parts.all(|param| {
                            param
                                .split_once('=')
                                .is_some_and(|(key, value)| token(key) && token(value))
                        })
                }),
        }
    }
}

pub(super) fn restore(
    home: &Path,
    stage: &NativeStage,
    owner: (Uuid, Uuid),
    record: &mut Value,
    images: &RawValue,
    mut remaining: usize,
) -> io::Result<()> {
    let images = serde_json::from_str::<Vec<Image<'_>>>(images.get())?;
    let path = Path::new("rollout-images").join("images_1.sqlite");
    let mut seen = HashSet::new();
    sqlite::access(home, &path, false, |connection| {
        let mut read = connection
            .prepare(
                "SELECT CASE WHEN length(bytes) <= ? THEN bytes END
             FROM image_owners JOIN images USING (digest)
             WHERE thread_id = ? AND session_id = ? AND digest = ?",
            )
            .map_err(io::Error::other)?;
        for image in images {
            stage.check_cancel()?;
            let encoding = slot(record, image.pointer).ok_or_else(invalid)?;
            if !encoding.accepts(image.prefix)
                || !record
                    .pointer(image.pointer)
                    .and_then(Value::as_str)
                    .is_some_and(|text| encoding.placeholder(text))
                || !seen.insert(image.pointer)
                || image.digest.len() != 64
                || !image
                    .digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid());
            }
            let limit = remaining / 4 * 3;
            let bytes: Vec<u8> = read
                .query_row(
                    params![
                        limit,
                        owner.0.to_string(),
                        owner.1.to_string(),
                        image.digest
                    ],
                    |row| row.get(0),
                )
                .map_err(io::Error::other)?;
            if blake3::hash(&bytes).to_hex().as_str() != image.digest {
                return Err(invalid());
            }
            let mut value = image.prefix.to_owned();
            STANDARD.encode_string(bytes, &mut value);
            remaining = remaining.checked_sub(value.len()).ok_or_else(invalid)?;
            let field = record
                .pointer_mut(image.pointer)
                .filter(|field| field.is_string())
                .ok_or_else(invalid)?;
            *field = Value::String(value);
        }
        Ok(())
    })
}

// A stored JSON pointer is only a selector within Codex's known image fields.
// In particular, a prompt, a tool argument and an output text block are never slots.
fn slot(record: &Value, pointer: &str) -> Option<Encoding> {
    let payload = &record["payload"];
    let path: Vec<_> = pointer.strip_prefix('/')?.splitn(10, '/').collect();
    match (record["type"].as_str()?, path.as_slice()) {
        ("response_item", ["metadata", rest @ ..]) => original(rest),
        ("response_item", ["payload", rest @ ..]) => response(payload, rest),
        ("compacted", ["payload", "replacement_history_metadata", _, rest @ ..]) => original(rest),
        (
            "compacted",
            [
                "payload",
                "guardian_history",
                _,
                "guardian_metadata",
                rest @ ..,
            ],
        ) => original(rest),
        (
            "compacted",
            [
                "payload",
                group @ ("replacement_history" | "guardian_history"),
                index,
                rest @ ..,
            ],
        ) => response(
            payload.get(*group)?.get(index.parse::<usize>().ok()?)?,
            rest,
        ),
        ("event_msg", ["payload", rest @ ..]) => match (payload["type"].as_str()?, rest) {
            ("user_message", ["images", _]) if payload["images"].is_array() => {
                Some(Encoding::DataUrl)
            }
            ("image_generation_end", ["result"]) => Some(Encoding::Base64),
            ("raw_response_item", ["item", rest @ ..]) => response(&payload["item"], rest),
            ("item_started" | "item_completed", ["item", rest @ ..]) => {
                let item = &payload["item"];
                match (item["type"].as_str()?, rest) {
                    ("ImageGeneration", ["result"]) => Some(Encoding::Base64),
                    ("Extension", ["result"]) if item["kind"] == "image_gen.generation" => {
                        Some(Encoding::Base64)
                    }
                    ("UserMessage", ["content", index, "image_url"]) => {
                        part(&item["content"], index, "image")
                    }
                    ("FunctionCallOutput", ["output", index, "image_url"]) => {
                        part(&item["output"], index, "input_image")
                    }
                    ("DynamicToolCall", ["content_items", index, "imageUrl"]) => {
                        part(&item["content_items"], index, "inputImage")
                    }
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn original(path: &[&str]) -> Option<Encoding> {
    matches!(path, ["image_replay_sources", _, "original_data_url"]).then_some(Encoding::Original)
}

fn response(item: &Value, path: &[&str]) -> Option<Encoding> {
    match (item["type"].as_str()?, path) {
        ("message", ["content", index, "image_url"]) if item["role"] == "user" => {
            part(&item["content"], index, "input_image")
        }
        ("function_call_output" | "custom_tool_call_output", ["output", index, "image_url"]) => {
            part(&item["output"], index, "input_image")
        }
        ("image_generation_call", ["result"]) => Some(Encoding::Base64),
        _ => None,
    }
}

fn part(parts: &Value, index: &str, kind: &str) -> Option<Encoding> {
    let part = parts.get(index.parse::<usize>().ok()?)?;
    (part["type"] == kind).then_some(Encoding::DataUrl)
}
