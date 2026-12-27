//! The same typed read and cursors cross the tool boundary and the machine channel.
use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::session::search::SESSION_SEARCH_QUERY_MAX_LEN;
use crate::wire::integer::SafeInt;
use crate::wire::text::{FreeFormText, TextError};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The longest page cursor a tool takes back, in code points.
pub const PAGE_CURSOR_MAX_LEN: usize = 512;

/// The longest id of one item inside a session that a tool takes back (a search hit, a tool
/// output), in code points.
pub const SESSION_ITEM_ID_MAX_LEN: usize = 256;

/// The words a field's description ends with for free-form text of at most `max` code points,
/// `usize::MAX` meaning no bound, since a provider may show the model no lengths or patterns.
pub fn text_limits(max: usize) -> String {
    if max == usize::MAX {
        return "At least one character that is not whitespace, with no NUL character.".to_owned();
    }
    format!("1 to {max} characters, not only whitespace, with no NUL character.")
}

/// A field's description: the tool's own words for it, then its limits as free-form text of at
/// most `max` code points.
pub fn text_field(words: &str, max: usize) -> String {
    format!("{words} {}", text_limits(max))
}

/// Declares a newtype over [`FreeFormText`] of at most `MAX` code points whose schema is inline, so
/// a field's own description replaces the type's.
macro_rules! free_form_newtype {
    ($(#[doc = $doc:literal])+ pub struct $name:ident($max:expr), $words:literal;) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(FreeFormText<{ $max }>);

        impl $name {
            /// Checks `text`; refuses it with the first rule it breaks.
            pub fn new(text: String) -> Result<Self, TextError> {
                FreeFormText::new(text).map(Self)
            }

            /// The checked text.
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }

        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(generator: &mut SchemaGenerator) -> Schema {
                let mut schema = FreeFormText::<{ $max }>::json_schema(generator);
                schema.insert("description".into(), text_field($words, $max).into());
                schema
            }
        }
    };
}

free_form_newtype! {
    /// A session as a model names it: its name or its id, never an address. `"this"` is a plain
    /// value here; the tools that take it as the calling session read it so.
    pub struct SessionReference(SESSION_NAME_MAX_LEN), "A session name or id from session_list.";
}

free_form_newtype! {
    /// The opaque `next_cursor` of a previous page, handed back to read the next one.
    pub struct PageCursor(PAGE_CURSOR_MAX_LEN), "The next_cursor from the previous page.";
}

/// `session_read`'s arguments. `lines` and `search` read one output, so they come only with
/// `output`; `turns` and `around` each pick the turns, so they never come together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.combines_its_fields()))]
#[schemars(extend(
    "dependentRequired" = { "lines": ["output"], "search": ["output"] },
    "not" = { "required": ["turns", "around"] },
))]
pub struct SessionReadArguments {
    /// The session to read.
    #[schemars(description = text_field("A session name or id.", SESSION_NAME_MAX_LEN))]
    pub session: SessionReference,
    /// How many of the latest turns to read.
    #[schemars(
        description = "How many of the latest turns. Omit for the last answer only. Not with \
                       around. A whole number of at least 1."
    )]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub turns: Option<SafeInt<1>>,
    /// The search hit whose turns to read.
    #[schemars(description = text_field(
        "A hit id from session_search; returns the turns around it. Not with turns.",
        SESSION_ITEM_ID_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_ITEM_ID_MAX_LEN>")]
    pub around: Option<FreeFormText<SESSION_ITEM_ID_MAX_LEN>>,
    /// What to read beside the messages.
    #[schemars(
        description = "Any of \"tools\", \"outputs\", \"changes\". Omit for messages only."
    )]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<Include>")]
    pub include: Option<Vec<Include>>,
    /// The one tool output or message to read alone.
    #[schemars(description = text_field(
        "One tool output's or message's id, from an earlier read or a cut row's last line, to \
         read it alone by its lines.",
        SESSION_ITEM_ID_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_ITEM_ID_MAX_LEN>")]
    pub output: Option<FreeFormText<SESSION_ITEM_ID_MAX_LEN>>,
    /// The output's lines to read.
    #[schemars(description = LINE_RANGE_WORDS)]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "LineRange")]
    pub lines: Option<LineRange>,
    /// The text whose matching lines of the output to read.
    #[schemars(description = text_field(
        "With output: return only the lines that match this text, with their line numbers.",
        SESSION_SEARCH_QUERY_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_SEARCH_QUERY_MAX_LEN>")]
    pub search: Option<FreeFormText<SESSION_SEARCH_QUERY_MAX_LEN>>,
    /// The next page of the same read.
    #[schemars(description = text_field(
        "The next_cursor from the previous page.",
        PAGE_CURSOR_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PageCursor")]
    pub cursor: Option<PageCursor>,
}

/// What a read takes beside the messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Include {
    /// The tool calls.
    Tools,
    /// The tool calls' outputs.
    Outputs,
    /// The file changes.
    Changes,
}

/// The words a model reads about a line range.
const LINE_RANGE_WORDS: &str = "With output: a range such as \"1-200\" or \"-50\" (the last 50). \
                                Lines count from 1, and a range's first line is at most its \
                                last.";

/// A line range's two written forms: whole numbers from 1 with no leading zero.
const LINE_RANGE_PATTERN: &str = "^(?:[1-9][0-9]*-[1-9][0-9]*|-[1-9][0-9]*)$";

/// Which lines of one output to read, written `1-200` or `-50` on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineRange {
    /// From the first line to the last, both counted from 1 and taken.
    Span {
        /// The first line.
        first: NonZeroU64,
        /// The last line, at or after the first.
        last: NonZeroU64,
    },
    /// The output's last lines.
    Last(NonZeroU64),
}

/// Why a text is not a line range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "a line range is FIRST-LAST, counted from 1 with FIRST at most LAST, or -COUNT for the last \
     COUNT lines"
)]
pub struct LineRangeError;

impl SessionReadArguments {
    /// Refuses `lines` or `search` without `output`, and `turns` beside `around`.
    fn combines_its_fields(&self) -> garde::Result {
        if self.output.is_none() && (self.lines.is_some() || self.search.is_some()) {
            return Err(garde::Error::new(
                "lines and search read an output, so they need output",
            ));
        }
        if self.turns.is_some() && self.around.is_some() {
            return Err(garde::Error::new(
                "turns and around each pick the turns; name one",
            ));
        }
        Ok(())
    }
}

impl FromStr for LineRange {
    type Err = LineRangeError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(count) = text.strip_prefix('-') {
            return read_line_number(count).map(Self::Last);
        }
        let (first, last) = text.split_once('-').ok_or(LineRangeError)?;
        let first = read_line_number(first)?;
        let last = read_line_number(last)?;
        if first > last {
            return Err(LineRangeError);
        }
        Ok(Self::Span { first, last })
    }
}

impl fmt::Display for LineRange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Span { first, last } => write!(formatter, "{first}-{last}"),
            Self::Last(count) => write!(formatter, "-{count}"),
        }
    }
}

impl Serialize for LineRange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

impl JsonSchema for LineRange {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "LineRange".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": LINE_RANGE_WORDS,
            "type": "string",
            "pattern": LINE_RANGE_PATTERN,
        })
    }
}

/// A line number or count as written: digits from 1 with no leading zero.
fn read_line_number(text: &str) -> Result<NonZeroU64, LineRangeError> {
    let is_written = text.bytes().all(|byte| byte.is_ascii_digit()) && !text.starts_with('0');
    if !is_written || text.is_empty() {
        return Err(LineRangeError);
    }
    text.parse().map_err(|_overflow| LineRangeError)
}
