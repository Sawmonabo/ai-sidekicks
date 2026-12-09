//! Reading a stored column, or a value of a row a write's `RETURNING` answered, into a typed value:
//! TEXT through a parse or as a JSON object, a place as its stored JSON, a rowid as unsigned, an
//! integer as a safe one, a REAL through its type's check, the failure kept as the read's cause,
//! and a JSON one kept without the stored value; a value of a type its column never holds fails as
//! a conversion.

use std::error::Error;

use rusqlite::Row;
use rusqlite::types::{FromSqlError, Type, Value as SqliteValue};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::integer::SafeInt;

/// Where and how a stored JSON value failed to read, without the parser's message, which can
/// quote the stored value.
#[derive(Debug, thiserror::Error)]
#[error("{kind:?} fault at line {line}, column {column}")]
pub struct StoredJsonFault {
    /// Whether the text, its syntax or its data failed.
    kind: serde_json::error::Category,
    /// The line, from 1; 0 for a fault in data already parsed.
    line: usize,
    /// The column, from 1; 0 for a fault in data already parsed.
    column: usize,
}

/// A stored integer below the least its column allows or past 2^53 − 1, which JavaScript's
/// numbers cannot hold exactly.
#[derive(Debug, thiserror::Error)]
#[error("the stored integer {value} is outside {min}..=2^53 - 1")]
struct IntegerOutsideSafeRangeError {
    value: i64,
    min: u64,
}

/// A stored REAL its type refuses, such as a share past 100 per cent, with what it holds.
#[derive(Debug, thiserror::Error)]
#[error("the stored {what}, {value}, is outside its type")]
struct RealOutsideItsTypeError {
    what: &'static str,
    value: f64,
}

/// The TEXT column at `index` read through `parse`; fails with
/// `rusqlite::Error::FromSqlConversionFailure` keeping `parse`'s failure.
pub fn text_column<Parsed, Failure>(
    row: &Row<'_>,
    index: usize,
    parse: impl FnOnce(String) -> Result<Parsed, Failure>,
) -> rusqlite::Result<Parsed>
where
    Failure: Error + Send + Sync + 'static,
{
    parse(row.get(index)?).map_err(|failure| conversion_failure(index, failure))
}

/// The nullable TEXT column at `index` read through `parse`, `None` for `NULL`; fails as
/// [`text_column`] does.
pub fn optional_text_column<Parsed, Failure>(
    row: &Row<'_>,
    index: usize,
    parse: impl FnOnce(String) -> Result<Parsed, Failure>,
) -> rusqlite::Result<Option<Parsed>>
where
    Failure: Error + Send + Sync + 'static,
{
    let text: Option<String> = row.get(index)?;
    text.map(parse)
        .transpose()
        .map_err(|failure| conversion_failure(index, failure))
}

/// The nullable TEXT column at `index` read as the place `place_value` stores, `None` for `NULL`;
/// fails as [`text_column`] does, keeping a [`StoredJsonFault`].
pub fn place_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Place>> {
    optional_text_column(row, index, |text| {
        serde_json::from_str::<Place>(&text).map_err(StoredJsonFault::from)
    })
}

/// The TEXT column at `index` read as a JSON object, as every stored payload is; fails as
/// [`text_column`] does, keeping a [`StoredJsonFault`].
pub fn json_object_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Map<String, Value>> {
    text_column(row, index, |text| parse_stored_json_object(&text))
}

/// Stored `text` read as a JSON object; fails with where and how it does not read.
pub fn parse_stored_json_object(text: &str) -> Result<Map<String, Value>, StoredJsonFault> {
    serde_json::from_str(text).map_err(StoredJsonFault::from)
}

/// A word of a closed set, read by its serde spelling; fails for text that names no member.
pub fn closed_word<Word: DeserializeOwned>(text: String) -> Result<Word, serde_json::Error> {
    serde_json::from_value(Value::String(text))
}

/// A value of a type no writer stores in the column at `index`, such as a payload member's, as
/// rusqlite's conversion error on that column.
pub fn wrong_type_failure(index: usize, value: &SqliteValue) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        value.data_type(),
        Box::new(FromSqlError::InvalidType),
    )
}

/// The TEXT value at `index` of a row a write's `RETURNING` answered; fails as
/// [`wrong_type_failure`] for a value of another type, and with
/// `rusqlite::Error::InvalidColumnIndex` past the row's end.
pub fn returned_text(row: &[SqliteValue], index: usize) -> rusqlite::Result<&str> {
    match row.get(index) {
        Some(SqliteValue::Text(text)) => Ok(text),
        Some(
            other @ (SqliteValue::Null
            | SqliteValue::Integer(_)
            | SqliteValue::Real(_)
            | SqliteValue::Blob(_)),
        ) => Err(wrong_type_failure(index, other)),
        None => Err(rusqlite::Error::InvalidColumnIndex(index)),
    }
}

/// The INTEGER value at `index` of a row a write's `RETURNING` answered; fails as
/// [`returned_text`] does.
pub fn returned_integer(row: &[SqliteValue], index: usize) -> rusqlite::Result<i64> {
    match row.get(index) {
        Some(SqliteValue::Integer(integer)) => Ok(*integer),
        Some(
            other @ (SqliteValue::Null
            | SqliteValue::Text(_)
            | SqliteValue::Real(_)
            | SqliteValue::Blob(_)),
        ) => Err(wrong_type_failure(index, other)),
        None => Err(rusqlite::Error::InvalidColumnIndex(index)),
    }
}

/// The TEXT value at `index` of a returned row read through `parse`; fails as [`returned_text`]
/// does, and as [`text_column`] does keeping `parse`'s failure.
pub fn returned_parsed<Parsed, Failure>(
    row: &[SqliteValue],
    index: usize,
    parse: impl FnOnce(&str) -> Result<Parsed, Failure>,
) -> rusqlite::Result<Parsed>
where
    Failure: Error + Send + Sync + 'static,
{
    parse(returned_text(row, index)?).map_err(|failure| conversion_failure(index, failure))
}

/// An INTEGER read as unsigned, such as a rowid or a key built from one, a size or a count:
/// SQLite holds it signed, so a negative one fails the read with
/// `rusqlite::Error::FromSqlConversionFailure`, keeping why.
pub fn unsigned_integer_column(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Integer, Box::new(error))
    })
}

/// An INTEGER that holds a safe integer from `MIN` up, such as a sequence, a place or a bound;
/// fails the read with `rusqlite::Error::FromSqlConversionFailure`, naming the value, for one
/// below `MIN` or past 2^53 − 1.
pub fn safe_int_column<const MIN: u64>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<SafeInt<MIN>> {
    let value: i64 = row.get(index)?;
    u64::try_from(value)
        .ok()
        .and_then(SafeInt::new)
        .ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                Type::Integer,
                Box::new(IntegerOutsideSafeRangeError { value, min: MIN }),
            )
        })
}

/// The REAL column at `index`, holding `what`, read through `check`, which answers `None` for a
/// value its type refuses; fails the read with `rusqlite::Error::FromSqlConversionFailure`,
/// naming `what` and the value.
pub fn real_column<Checked>(
    row: &Row<'_>,
    index: usize,
    what: &'static str,
    check: impl FnOnce(f64) -> Option<Checked>,
) -> rusqlite::Result<Checked> {
    checked_real(index, what, row.get(index)?, check)
}

/// The nullable REAL column at `index`, holding `what`, read through `check`, `None` for `NULL`;
/// fails as [`real_column`] does.
pub fn optional_real_column<Checked>(
    row: &Row<'_>,
    index: usize,
    what: &'static str,
    check: impl FnOnce(f64) -> Option<Checked>,
) -> rusqlite::Result<Option<Checked>> {
    row.get::<_, Option<f64>>(index)?
        .map(|value| checked_real(index, what, value, check))
        .transpose()
}

/// The nullable INTEGER column at `index` as a safe integer from `MIN` up, `None` for `NULL`;
/// fails as [`safe_int_column`] does.
pub fn optional_safe_int_column<const MIN: u64>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<SafeInt<MIN>>> {
    row.get::<_, Option<i64>>(index)?
        .map(|_| safe_int_column(row, index))
        .transpose()
}

impl From<serde_json::Error> for StoredJsonFault {
    fn from(error: serde_json::Error) -> Self {
        Self {
            kind: error.classify(),
            line: error.line(),
            column: error.column(),
        }
    }
}

// `value`, read from the REAL column at `index` holding `what`, through `check`.
fn checked_real<Checked>(
    index: usize,
    what: &'static str,
    value: f64,
    check: impl FnOnce(f64) -> Option<Checked>,
) -> rusqlite::Result<Checked> {
    check(value).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            Type::Real,
            Box::new(RealOutsideItsTypeError { what, value }),
        )
    })
}

fn conversion_failure(
    index: usize,
    failure: impl Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(failure))
}
