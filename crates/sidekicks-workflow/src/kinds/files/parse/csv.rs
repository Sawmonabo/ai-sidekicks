//! A single reusable record and unique keys in original column order.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use csv::{ErrorKind, ReaderBuilder, StringRecord};
use serde_json::Value;

use super::{Rows, StepFailure, failed};

/// Reads one item per record, with every field kept as text.
pub(super) fn parse(source: impl Read, rows: &mut Rows) -> Result<(), StepFailure> {
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .delimiter(b',')
        .flexible(false)
        .from_reader(source);
    let headings = unique_headings(reader.headers().map_err(failed)?);
    let mut record = StringRecord::new();
    while reader.read_record(&mut record).map_err(|error| {
        if let ErrorKind::UnequalLengths {
            pos: Some(position),
            expected_len,
            len,
        } = error.kind()
        {
            failed(format!(
                "CSV line {} has {len} fields. The header has {expected_len}.",
                position.line()
            ))
        } else {
            failed(error)
        }
    })? {
        let fields = headings
            .iter()
            .cloned()
            .zip(record.iter().map(|text| Value::String(text.to_owned())));
        rows.push(Value::Object(fields.collect())).map_err(failed)?;
    }
    Ok(())
}

fn unique_headings(record: &StringRecord) -> Vec<String> {
    let mut next = HashMap::<&str, usize>::new();
    let reserved: HashSet<&str> = record.iter().collect();
    record
        .iter()
        .map(|heading| {
            let suffix = next.entry(heading).or_insert(1);
            if *suffix == 1 {
                *suffix += 1;
                return heading.to_owned();
            }
            loop {
                let candidate = format!("{heading}-{suffix}");
                *suffix += 1;
                if !reserved.contains(candidate.as_str()) {
                    return candidate;
                }
            }
        })
        .collect()
}
