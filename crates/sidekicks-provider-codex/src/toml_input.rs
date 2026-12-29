//! JSON settings written to Codex's TOML files and command line.

use serde::ser::Error as _;
use serde::{Serialize, Serializer};
use serde_json::Value;

/// Emit numbers as TOML scalars even when `serde_json`'s arbitrary precision
/// representation would serialize them as a private map. An out-of-range
/// integer must fail instead of losing precision in a float.
pub(crate) struct TomlInput<'a>(pub(crate) &'a Value);

impl Serialize for TomlInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Number(number) => {
                if let Some(integer) = number.as_i64() {
                    serializer.serialize_i64(integer)
                } else if number.is_f64()
                    && let Some(float) = number.as_f64()
                {
                    serializer.serialize_f64(float)
                } else {
                    Err(S::Error::custom("number outside the TOML range"))
                }
            }
            Value::Array(items) => serializer.collect_seq(items.iter().map(TomlInput)),
            Value::Object(fields) => {
                serializer.collect_map(fields.iter().map(|(name, value)| (name, TomlInput(value))))
            }
            Value::Null | Value::Bool(_) | Value::String(_) => self.0.serialize(serializer),
        }
    }
}
