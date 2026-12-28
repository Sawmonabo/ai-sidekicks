//! Reserve the JSON and expanded item storage on the original Code ticket.
//! Quick and Full, including guest replies, reach the same decoder. Each
//! per-item call still holds its predecessors when it starts decoding.

use std::fmt;
use std::io::{BufReader, Seek as _, Write as _};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use garde::Validate as _;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::step::record::WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::failed;
use crate::engine::ports::StepAdmissionTicket;
use crate::kinds::rows::EXPANDED_BYTES;
use crate::kinds::step_context::StepContext;
use crate::kinds::{StepFailure, coded_step_error};
use crate::secrets::redaction::RunRedaction;

/// Reserve a passed-on error on the same ticket as the successful calls.
/// Its input item was already reserved. Fail if the message cannot fit.
pub(crate) fn retain_error(
    context: &StepContext,
    bytes: usize,
    next: u64,
) -> Result<(), StepFailure> {
    let total = context
        .code_output_bytes
        .load(Ordering::Relaxed)
        .saturating_add(bytes as u64);
    reserve(
        context.admission.as_deref(),
        total,
        next_call(context, next),
    )?;
    context.code_output_bytes.store(total, Ordering::Relaxed);
    Ok(())
}

fn next_call(context: &StepContext, budget: u64) -> u64 {
    if context.has_next_item.load(Ordering::Relaxed) {
        budget
    } else {
        0
    }
}

fn reserve(
    ticket: Option<&dyn StepAdmissionTicket>,
    total: u64,
    extra: u64,
) -> Result<(), StepFailure> {
    if total > EXPANDED_BYTES as u64 {
        return Err(over_budget());
    }
    if let Some(ticket) = ticket {
        ticket
            .reserve_code_output(total.saturating_add(extra))
            .map_err(failed)?;
    }
    Ok(())
}

/// Check the output before allocating either decoded tree. Fail on malformed
/// items, cancellation, insufficient room or a private spill failure.
pub(super) async fn decode(
    context: &StepContext,
    bytes: Vec<u8>,
    quick_budget: Option<u64>,
) -> Result<Vec<WorkflowItem>, StepFailure> {
    let ticket = context.admission.clone();
    let retained = context.code_output_bytes.load(Ordering::Relaxed);
    let cancel = context.cancel.clone();
    let next = next_call(context, quick_budget.unwrap_or_default());
    let spill = quick_budget.is_some() && bytes.len() > WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
    let redaction = spill.then(|| Arc::clone(&context.redaction));
    let (items, total) = tokio::task::spawn_blocking(move || {
        // Escaped strings can need a scratch buffer even on the measuring pass.
        let text = bytes.len() as u64;
        let ticket = ticket.as_deref();
        reserve(ticket, retained.saturating_add(text), text)?;
        let mut measure = Measure {
            bytes: retained,
            outer: true,
            cancel: &cancel,
        };
        let mut reader = serde_json::Deserializer::from_slice(&bytes);
        if let Err(error) = reader
            .deserialize_seq(&mut measure)
            .and_then(|()| reader.end())
        {
            if measure.bytes > EXPANDED_BYTES as u64 {
                return Err(over_budget());
            }
            return Err(invalid_items(&error));
        }
        drop(reader);
        // Reserve both the decoded items and the text needed for payload storage.
        // During a Quick spill the original JSON is released before the file read.
        let mut total = measure.bytes.saturating_add(text);
        reserve(ticket, total, next.max(text))?;
        if cancel.is_cancelled() {
            return Err(failed("The step was canceled."));
        }
        let items: Vec<WorkflowItem> = if let Some(redaction) = redaction {
            let mut file = spill_output(&bytes, &redaction)?;
            drop(bytes);
            if cancel.is_cancelled() {
                return Err(failed("The step was canceled."));
            }
            // Masking can lengthen names and convert numbers to strings.
            // Include the extra storage and payload bytes before decoding.
            let written = file.stream_position().map_err(failed)?;
            if written > text {
                total = total.saturating_add((written - text).saturating_mul(2));
                reserve(ticket, total, next.max(written))?;
            }
            file.rewind().map_err(failed)?;
            let result = serde_json::from_reader(BufReader::new(file.as_file_mut()));
            file.close().map_err(failed)?;
            result.map_err(|error| invalid_items(&error))?
        } else {
            serde_json::from_slice(&bytes).map_err(|error| invalid_items(&error))?
        };
        items.validate().map_err(failed)?;
        let total = if items.is_empty() { retained } else { total };
        Ok::<_, StepFailure>((items, total))
    })
    .await
    .map_err(failed)??;
    context.code_output_bytes.store(total, Ordering::Relaxed);
    Ok(items)
}

fn spill_output(bytes: &[u8], redaction: &RunRedaction) -> Result<NamedTempFile, StepFailure> {
    let mut file = NamedTempFile::new().map_err(failed)?;
    if redaction.has_match(bytes) {
        // A needle can be a number. Scrub as JSON to keep the file readable.
        let mut value = serde_json::from_slice(bytes).map_err(|error| invalid_items(&error))?;
        redaction.scrub_json(&mut value);
        serde_json::to_writer(&mut file, &value).map_err(failed)?;
    } else {
        file.write_all(bytes).map_err(failed)?;
    }
    Ok(file)
}

fn invalid_items(error: &serde_json::Error) -> StepFailure {
    failed(format!("Expected a JSON array of items. {error}"))
}

// Walk with serde_json itself so escapes, numbers and nesting limits agree
// with the real decoder. The only retained state is the running charge.
struct Measure<'a> {
    bytes: u64,
    outer: bool,
    cancel: &'a CancellationToken,
}

impl Measure<'_> {
    fn add<E: serde::de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        self.bytes = self.bytes.saturating_add(bytes as u64);
        if self.bytes > EXPANDED_BYTES as u64 {
            return Err(E::custom("The output exceeds the memory allowance."));
        }
        if self.cancel.is_cancelled() {
            return Err(E::custom("The step was canceled."));
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for &mut Measure<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Measure<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let slot = if std::mem::take(&mut self.outer) {
            size_of::<WorkflowItem>()
        } else {
            size_of::<Value>()
        };
        // Vec grows in powers of two, starting with space for four values.
        let mut count = 0;
        while seq.next_element_seed(&mut *self)?.is_some() {
            count += 1;
            self.add(match count {
                1 => 4 * slot,
                2 => 0,
                _ => 2 * slot,
            })?;
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        // Include room for the ordered map's hash table and spare entries.
        let field = size_of::<String>() + size_of::<Value>() + 2 * size_of::<usize>();
        let mut first = true;
        while map.next_key_seed(&mut *self)?.is_some() {
            self.add(if first { 4 * field } else { 2 * field })?;
            first = false;
            map.next_value_seed(&mut *self)?;
        }
        Ok(())
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.add(value.len())
    }

    // Scalar values fit in the slot charged by the containing array or map.
    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
}

/// The Code step exceeded its memory allowance.
pub(super) fn over_budget() -> StepFailure {
    StepFailure::Failed(Box::new(coded_step_error(
        RefusalCode::WorkflowCodeOverBudget,
        "The code used more memory than its budget allows.".to_owned(),
        json!({}),
        None,
    )))
}
