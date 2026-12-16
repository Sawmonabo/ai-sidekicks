//! Data-only decoding on the blocking pool. Binary sources take precedence over JSON
//! fields and their size is read from the store before the first byte is allocated.

mod csv;
mod markdown;
mod yaml;

use std::io::{Cursor, Read};

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use tokio_util::sync::CancellationToken;

use super::{
    Items, NodeKind, Parameters, StepContext, StepFailure, data_item, failed, item_kind,
    read_source, text,
};
use crate::engine::ports::artifacts::ArtifactStream;

const SOURCE_MIB: usize = 128;
const SOURCE_BYTES: usize = SOURCE_MIB * 1024 * 1024;
// A short CSV row can repeat a huge header, as a short Markdown section can repeat front matter.
// Bound expanded data as well as the source and the overhead of keeping one item per result.
const EXPANDED_BYTES: usize = 4 * SOURCE_BYTES;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Format {
    Json,
    Csv,
    Yaml,
    Markdown,
}

/// A data parser that splits documents, records, array elements or heading sections into items.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "files.parse",
        "Parse JSON, CSV, YAML or Markdown into items.",
        "file",
        json!([
            {"id":"format","type":"select","label":"Format","required":true,"default":"json",
                "options":[
                    {"value":"json","label":"JSON"},
                    {"value":"csv","label":"CSV"},
                    {"value":"yaml","label":"YAML"},
                    {"value":"markdown","label":"Markdown"}
                ]},
            {"id":"field","type":"string","label":"Source field","default":"data",
                "help": format!("An attachment or text field up to {SOURCE_MIB} MiB.")}
        ]),
        WorkflowNodeSideEffects::None,
        |context, params, item| Box::pin(parse(context, params, item)),
    )
}

async fn parse(context: &StepContext, params: &Parameters, mut item: WorkflowItem) -> Items {
    let format = params
        .get("format")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(failed)?
        .unwrap_or(Format::Json);
    let field = text(params, "field", "data")?;
    let source = if let Some(file) = item
        .binary
        .as_ref()
        .and_then(|files| files.as_map().get(field))
    {
        context
            .payloads
            .open(context.session_id, file.artifact_id)
            .await
            .map_err(failed)?
    } else {
        let Some(Value::String(value)) = item.json.0.get_mut(field).map(Value::take) else {
            return Err(failed(format!("No attachment or text in {field}.")));
        };
        ArtifactStream {
            size: value.len() as u64,
            reader: Box::new(Cursor::new(value.into_bytes())),
        }
    };
    if source.size > SOURCE_BYTES as u64 {
        return Err(too_large(source.size));
    }
    let cancel = context.cancel.clone();
    tokio::task::spawn_blocking(move || {
        let mut rows = Rows {
            items: Vec::new(),
            cancel,
            room: EXPANDED_BYTES,
        };
        let reader = read_source(source, rows.cancel.clone());
        match format {
            Format::Csv => csv::parse(reader, &mut rows)?,
            Format::Json => parse_json(&read_text(reader)?, &mut rows)?,
            Format::Yaml => yaml::parse(&read_text(reader)?, &mut rows)?,
            Format::Markdown => markdown::parse(&read_text(reader)?, &mut rows)?,
        }
        Ok(rows.items)
    })
    .await
    .map_err(failed)?
}

fn read_text(mut reader: impl Read) -> Result<String, StepFailure> {
    let mut text = String::new();
    reader.read_to_string(&mut text).map_err(failed)?;
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(text)
}

fn too_large(size: u64) -> StepFailure {
    failed(format!(
        "The source is {size} bytes. Parse accepts up to {SOURCE_MIB} MiB."
    ))
}

struct Rows {
    items: Vec<WorkflowItem>,
    cancel: CancellationToken,
    room: usize,
}

impl Rows {
    fn push(&mut self, value: Value) -> Result<(), &'static str> {
        if self.cancel.is_cancelled() {
            return Err("Parsing was canceled.");
        }
        self.room = self
            .room
            .checked_sub(size_of::<WorkflowItem>() + value_bytes(&value))
            .ok_or("The parsed items are too large to hold together.")?;
        self.items.push(data_item(value));
        Ok(())
    }
}

fn value_bytes(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(value_bytes).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| size_of::<String>() + key.len() + value_bytes(value))
                .sum(),
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
}

fn parse_json(source: &str, rows: &mut Rows) -> Result<(), StepFailure> {
    if source.trim_ascii_start().starts_with('[') {
        use serde::Deserializer as _;
        let mut decoder = serde_json::Deserializer::from_str(source);
        decoder.deserialize_seq(ArrayItems(rows)).map_err(failed)?;
        decoder.end().map_err(failed)
    } else {
        rows.push(serde_json::from_str(source).map_err(failed)?)
            .map_err(failed)
    }
}

// Decode the outer array one value at a time so the item budget applies before a huge
// array could be allocated.
struct ArrayItems<'a>(&'a mut Rows);

impl<'de> serde::de::Visitor<'de> for ArrayItems<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON array")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut array: A) -> Result<(), A::Error> {
        while let Some(value) = array.next_element::<Value>()? {
            self.0.push(value).map_err(serde::de::Error::custom)?;
        }
        Ok(())
    }
}
