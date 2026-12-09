//! The public MCP Registry's search: its request, its page, and what each result carries.
//!
//! A result is untrusted data from a public registry anyone can publish to: it fills the add form
//! and nothing else. A value the registry writes as a template, a secret header's or environment
//! variable's included, travels split into its parts with the variables they name: the template
//! is the publisher's text, and a secret is the variable the person types. Nothing else the
//! registry holds as a value is copied: no default, no variable's own value or default, and no
//! header's or environment variable's value with no placeholder. A placeholder that names no
//! declared variable stays in the value's fixed text, as the registry reads it: a header or
//! environment variable whose value holds one keeps no template, and an argument keeps it as
//! written.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::mcp::server::config::{McpRequestText, McpRequestValue};
use crate::wire::Never;
use crate::wire::text::NonEmptyText;

/// The fewest code points, once the whitespace JavaScript's `trim()` takes is trimmed from both
/// ends, a search query holds for the daemon to send it to the registry, which refuses a shorter
/// one; a shorter query answers no servers.
pub const MCP_REGISTRY_MIN_QUERY_LENGTH: usize = 3;

/// Searches the public MCP Registry for servers to add. The daemon makes the call, only when the
/// person types, and keeps nothing past the page it answers; a query under
/// [`MCP_REGISTRY_MIN_QUERY_LENGTH`] code points, trimmed, answers no servers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpRegistrySearchRequest {
    /// What the person typed.
    pub query: McpRequestText,
    /// The page to read on from.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpRequestText")]
    pub cursor: Option<McpRequestText>,
}

/// One part of a template, in the order the registry writes it, tagged on `kind`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum McpRegistryTemplatePart {
    /// Fixed text, sent as written.
    Text {
        /// The text.
        text: NonEmptyText,
        /// Never present: fixed text names no variable.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        name: Option<Never>,
    },
    /// A variable the person fills.
    Variable {
        /// Its name, as its template's `variables` names it.
        name: NonEmptyText,
        /// Never present: the person fills a variable.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        text: Option<Never>,
    },
}

/// A value as the registry writes it, split into its parts in order, so no client reads the
/// registry's `{name}` placeholders itself. A placeholder that names no declared variable stays in
/// the fixed text as written, a value with no variables is fixed text, and an empty value has no
/// parts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryTemplate {
    /// The parts, in order.
    pub parts: Vec<McpRegistryTemplatePart>,
    /// Each declared variable the parts name, once, in the registry's order; empty when they name
    /// none.
    pub variables: Vec<McpRegistryVariable>,
}

/// A variable a template names, which the person fills: how to ask for it, never its own value or
/// default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryVariable {
    /// The variable's name.
    pub name: NonEmptyText,
    /// What it is for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub description: Option<String>,
    /// Whether the server needs it.
    pub is_required: bool,
    /// Whether it is a secret, which the form masks.
    pub is_secret: bool,
    /// The values the server names to pick from, in the registry's order; absent where it names
    /// none, more than the search keeps, or one the search cannot keep, which is longer than a
    /// request value holds or not text, so the person types it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRequestValue>")]
    pub choices: Option<Vec<McpRequestValue>>,
}

/// What a registry server asks the person to fill, an environment variable or a header: its name,
/// how to ask, and its value's template where the registry writes one whose every placeholder
/// names a declared variable. Never a default, a variable's own value or default, or a value with
/// no placeholder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryInput {
    /// The input's name.
    pub name: NonEmptyText,
    /// What it is for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub description: Option<String>,
    /// Whether the server needs it.
    pub is_required: bool,
    /// Whether it is a secret, which the form masks.
    pub is_secret: bool,
    /// The values the server names to pick from, in the registry's order; absent where it names
    /// none, more than the search keeps, or one the search cannot keep, which is longer than a
    /// request value holds or not text, so the person types it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRequestValue>")]
    pub choices: Option<Vec<McpRequestValue>>,
    /// The value as a template of fixed text and the variables the person fills, a secret's
    /// included; absent where the registry writes no placeholder or one naming no declared
    /// variable, so the person types the whole value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpRegistryTemplate")]
    pub template: Option<McpRegistryTemplate>,
}

/// Declares the argument union: each arm adds its own members, then repeats the members every
/// argument carries.
macro_rules! registry_argument {
    (
        $(#[doc = $doc:literal])+
        pub enum $name:ident {
            $($(#[doc = $arm_doc:literal])+ $arm:ident { $($own:tt)* },)+
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(
            tag = "type",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        pub enum $name {$(
            $(#[doc = $arm_doc])+
            $arm {
                $($own)*
                /// The value as a template, or as fixed text (text parts and no variables);
                /// absent where the value is the person's to give, and on a secret argument whose
                /// value names no declared variable; a placeholder naming no declared variable
                /// stays in the fixed text.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "McpRegistryTemplate")]
                value: Option<McpRegistryTemplate>,
                /// What it is for.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "String")]
                description: Option<String>,
                /// Whether the server needs it.
                is_required: bool,
                /// Whether it is a secret, which the form masks.
                is_secret: bool,
                /// The values the server names to pick from, in the registry's order; absent
                /// where it names none, more than the search keeps, or one the search cannot keep,
                /// which is longer than a request value holds or not text, so the person types it.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Vec<McpRequestValue>")]
                choices: Option<Vec<McpRequestValue>>,
            },
        )+}
    };
}

registry_argument! {
    /// One command-line argument of a registry package, tagged on `type` as the registry tags it:
    /// a positional argument is its value alone, a named one its flag with its value.
    pub enum McpRegistryArgument {
        /// A value put into the command line as it stands; one with neither a value nor a label is
        /// left out.
        Positional {
            /// The registry's label for a value the person gives.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "String")]
            value_hint: Option<String>,
            /// Never present: a positional argument has no flag.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "Never")]
            name: Option<Never>,
        },
        /// A flag with its value.
        Named {
            /// The flag, its leading dashes included.
            name: NonEmptyText,
            /// Never present: the flag labels the value.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "Never")]
            value_hint: Option<Never>,
        },
    }
}

/// A registry server that runs as a package the person's machine installs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryPackage {
    /// The package registry, such as `npm`.
    pub registry_type: String,
    /// The package's name there.
    pub identifier: NonEmptyText,
    /// The package's version, where the registry names one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub version: Option<String>,
    /// The runtime that runs it, such as `npx`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub runtime_hint: Option<String>,
    /// The runtime's arguments, in the registry's order.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRegistryArgument>")]
    pub runtime_arguments: Option<Vec<McpRegistryArgument>>,
    /// The package's own arguments, in the registry's order.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRegistryArgument>")]
    pub package_arguments: Option<Vec<McpRegistryArgument>>,
}

/// A registry server reached at an address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryRemote {
    /// How it is reached, as the registry names it.
    #[serde(rename = "type")]
    pub transport: String,
    /// The address as the registry writes it, as a template: a plain address is one text part,
    /// and an address with parts to fill names its variables. The form fills each variable, and
    /// the upsert reads the filled address as a server address.
    pub url: McpRegistryTemplate,
    /// The headers its requests carry, which the person fills.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRegistryInput>")]
    pub headers: Option<Vec<McpRegistryInput>>,
}

/// One registry search result. Untrusted data from a public registry anyone can publish to: it
/// fills the add form and nothing else. A value written as a template keeps its parts and
/// variables, a secret's included; no default, no variable's own value or default, and no
/// header's or environment variable's value with no placeholder is copied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRegistryServer {
    /// The server's registry name.
    pub name: NonEmptyText,
    /// The name a person reads.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub title: Option<String>,
    /// What it does.
    pub description: String,
    /// Its version.
    pub version: String,
    /// The packages it runs as, where it runs as one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRegistryPackage>")]
    pub packages: Option<Vec<McpRegistryPackage>>,
    /// The addresses it is reached at, where it is reached at one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpRegistryRemote>")]
    pub remotes: Option<Vec<McpRegistryRemote>>,
    /// The environment variables it reads.
    pub environment_variables: Vec<McpRegistryInput>,
}

/// One page of registry search results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpRegistrySearchResponse {
    /// The results.
    pub servers: Vec<McpRegistryServer>,
    /// The page after this one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub next_cursor: Option<NonEmptyText>,
}
