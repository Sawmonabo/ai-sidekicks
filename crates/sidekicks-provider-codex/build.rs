//! Generates Codex's app-server protocol types this driver sends, a constant for each method and
//! thread item type the protocol names, and the lists of its notification and server request
//! methods, from the schema bundle of one Codex release, vendored byte for byte and checked by its
//! hash.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

use serde_json::Value;
use sha3::{Digest, Sha3_256};
use typify::{TypeSpace, TypeSpaceSettings};

/// Codex's precomputed schemas, including experimental declarations. The connection negotiates
/// capabilities independently of the definitions used to build the driver.
const CODEX_PROTOCOL_BUNDLE: &str =
    "vendor/codex-app-server-protocol/app-server-exports-experimental.json.zst";

/// The SHA3-256 of [`CODEX_PROTOCOL_BUNDLE`] as the release ships it.
const CODEX_PROTOCOL_BUNDLE_SHA3_256: &str =
    "d6fb440a20127fb26abce905bd6d6cbc880a2c23d8c7b1b581dabd5544074fec";

/// The Codex release tag [`CODEX_PROTOCOL_BUNDLE`] comes from, named in a hash mismatch. The
/// bundle names no version of its own, so its hash is the build's one check of the release; a
/// newer release moves the file and its hash whole.
const CODEX_PROTOCOL_RELEASE: &str = "rust-v0.180.0";

/// The protocol types this driver sends, generated with every type they reach.
const CODEX_SENT_TYPES: &[&str] = &[
    "ThreadStartParams",
    "ThreadMetadataUpdateParams",
    "ThreadRealtimeStartParams",
    "ThreadRealtimeListParams",
    "ThreadTimelineListParams",
    "ThreadRealtimeStopParams",
    "AccountVoiceSettingsReadParams",
    "ThreadRealtimeAppendSpeechParams",
    "ThreadResumeParams",
    "ThreadForkParams",
    "TurnStartParams",
    "TurnSteerParams",
    "TurnInterruptParams",
    "ReviewStartParams",
    "ThreadGoalSetParams",
    "ThreadGoalGetParams",
    "ThreadGoalClearParams",
    "FsCreateUniqueDirectoryParams",
    "FsWriteFileParams",
    "FsRemoveParams",
    "FsGetMetadataParams",
    "ThreadApproveGuardianDeniedActionParams",
    "ModelListParams",
    "ThreadSettingsUpdateParams",
    "ThreadBackgroundTerminalsListParams",
    "ThreadBackgroundTerminalsTerminateParams",
    "ThreadBackgroundTerminalsCleanParams",
    "ThreadUnsubscribeParams",
    "SkillsListParams",
    "ThreadTurnsListParams",
    "ThreadItemsListParams",
    "ThreadLoadedListParams",
    "HooksListParams",
    "GetAccountParams",
    "GetAccountTokenUsageParams",
    "ThreadDeleteParams",
    "ThreadCompactStartParams",
    "ConfigValueWriteParams",
    "ConfigReadParams",
    "PermissionProfileListParams",
    "ConfigBatchWriteParams",
    "ThreadRevertParams",
    "GetAccountRateLimitsParams",
    "ConsumeAccountRateLimitResetCreditParams",
    "SendAddCreditsNudgeEmailParams",
    "ThreadSetNameParams",
    "ThreadReadParams",
    "EnvironmentAddParams",
    "ListMcpServerStatusParams",
    "McpResourceReadParams",
    "LoginAccountParams",
    "CancelLoginAccountParams",
    "McpServerOauthLoginParams",
    "ThreadListParams",
    "ThreadMemoryModeSetParams",
    "ExperimentalFeatureListParams",
];

/// The sent types generated code cannot carry, each written by hand where its path names: those
/// whose members carry absent, `null` and a value as three meanings, which it would fold into two,
/// and the login's, whose credentials it would hold as plain strings.
const CODEX_HAND_WRITTEN_TYPES: [(&str, &str); 4] = [
    ("ThreadGoalSetParams", "crate::goals::ThreadGoalSetParams"),
    (
        "TurnStartParams",
        "crate::thread::settings::CodexTurnStartParams",
    ),
    (
        "ThreadSettingsUpdateParams",
        "crate::thread::settings::CodexThreadSettingsUpdateParams",
    ),
    (
        "LoginAccountParams",
        "crate::account::login::CodexLoginAccountParams",
    ),
];

/// The item-history cursor, a string or an item anchor, which generated code reads as two
/// flattened members and cannot write, and the hand-written type that sends the string the
/// previous page named.
const CODEX_ITEMS_CURSOR: (&str, &str) = (
    "ThreadItemsListCursor",
    "crate::session::history::CodexItemsCursor",
);

/// The member of the generated thread params that carries absent, `null` and a value as three
/// meanings, the definition it is pointed at, and the hand-written type that keeps all three.
const CODEX_SERVICE_TIER_CHANGE: (&str, &str, &str) = (
    "serviceTier",
    "ServiceTierChange",
    "crate::thread::settings::CodexServiceTierChange",
);

/// The bundle's message schema files, in the order their methods' constants are written, each with
/// the doc and name of the list of its methods the generated file also carries, if any.
const CODEX_MESSAGE_FILES: [(&str, Option<(&str, &str)>); 4] = [
    ("ClientRequest.json", None),
    ("ClientNotification.json", None),
    (
        "ServerNotification.json",
        Some((
            "Every notification method the protocol names, in its schema's order.",
            "SERVER_NOTIFICATION_METHODS",
        )),
    ),
    (
        "ServerRequest.json",
        Some((
            "Every request method the service may send, in its schema's order.",
            "SERVER_REQUEST_METHODS",
        )),
    ),
];

/// The generated file, in the build's output folder.
const CODEX_PROTOCOL_OUTPUT: &str = "codex_app_server_protocol.rs";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={CODEX_PROTOCOL_BUNDLE}");
    write_codex_protocol(&PathBuf::from(env::var("OUT_DIR")?).join(CODEX_PROTOCOL_OUTPUT))
}

/// Writes to `output` the protocol types this driver sends, a constant for each method and
/// thread item type the protocol names, and the lists of its notification and server request
/// methods, once the bundle's hash is the release's.
fn write_codex_protocol(output: &Path) -> Result<(), Box<dyn Error>> {
    let compressed = fs::read(CODEX_PROTOCOL_BUNDLE)?;
    let bundle_hash = base16ct::lower::encode_string(&Sha3_256::digest(&compressed));
    if bundle_hash != CODEX_PROTOCOL_BUNDLE_SHA3_256 {
        return Err(format!(
            "{CODEX_PROTOCOL_BUNDLE} hashes to {bundle_hash}, not the {CODEX_PROTOCOL_RELEASE} \
             release's {CODEX_PROTOCOL_BUNDLE_SHA3_256}"
        )
        .into());
    }
    let bundle: Value = serde_json::from_slice(&zstd::decode_all(compressed.as_slice())?)?;
    let schemas = &bundle["json_schema"];

    let mut definitions = read_schema_file(schemas, "codex_app_server_protocol.v2.schemas.json")?
        .get_mut("definitions")
        .map(Value::take)
        .ok_or("the v2 schema file holds no definitions")?;
    let definitions = definitions
        .as_object_mut()
        .ok_or("the v2 schema file's definitions are not an object")?;
    // Read before the sent types' definitions are taken out of the map.
    let item_types = read_item_types(definitions)?;
    point_service_tier_at_its_change(definitions)?;
    let mut settings = TypeSpaceSettings::default();
    let (_, change_name, change_type) = CODEX_SERVICE_TIER_CHANGE;
    for (type_name, replacement) in CODEX_HAND_WRITTEN_TYPES
        .into_iter()
        .chain([(change_name, change_type), CODEX_ITEMS_CURSOR])
    {
        settings.with_replacement(type_name, replacement, std::iter::empty());
    }
    let mut type_space = TypeSpace::new(&settings);
    let mut sent_types = Vec::new();
    for type_name in reached_types(definitions)? {
        let schema = definitions
            .get_mut(&type_name)
            .map(Value::take)
            .ok_or_else(|| format!("the v2 schema file names no {type_name}"))?;
        sent_types.push((type_name, serde_json::from_value(schema)?));
    }
    type_space.add_ref_types(sent_types)?;

    let generated = format!(
        "{}\n{}",
        type_space.to_stream(),
        write_protocol_names(schemas, &item_types)?,
    );
    fs::write(output, generated)?;
    Ok(())
}

/// The constant of each method of the message schema files and of each thread item type, then
/// the lists of the service's notification and request methods, which name those constants. Fails
/// when a method sits in two of the files or two texts give one constant name.
fn write_protocol_names(schemas: &Value, item_types: &[String]) -> Result<String, Box<dyn Error>> {
    let mut constants = String::new();
    let mut lists = String::new();
    let mut name_texts = BTreeMap::new();
    let mut method_files = BTreeMap::new();
    for (file, list) in CODEX_MESSAGE_FILES {
        let mut names = Vec::new();
        for method in read_methods(schemas, file)? {
            if let Some(other_file) = method_files.insert(method.clone(), file) {
                return Err(
                    format!("the method `{method}` sits in both {other_file} and {file}").into(),
                );
            }
            let doc = format!("The `{method}` method.");
            let name = write_constant(&mut constants, &mut name_texts, &method, "_METHOD", &doc)?;
            names.push(name);
        }
        if let Some((doc, list_name)) = list {
            writeln!(
                lists,
                "/// {doc}\npub(crate) const {list_name}: &[&str] = &[{}];",
                names.join(", "),
            )?;
        }
    }
    for item_type in item_types {
        let doc = format!("The `{item_type}` thread item's type.");
        write_constant(
            &mut constants,
            &mut name_texts,
            item_type,
            "_ITEM_TYPE",
            &doc,
        )?;
    }
    Ok(constants + &lists)
}

/// Writes `text`'s constant, named by `name_constant` with `suffix` and documented by `doc`, and
/// returns its name; fails when another text in `name_texts` already gave that name.
fn write_constant(
    constants: &mut String,
    name_texts: &mut BTreeMap<String, String>,
    text: &str,
    suffix: &str,
    doc: &str,
) -> Result<String, Box<dyn Error>> {
    let name = name_constant(text, suffix);
    if let Some(other_text) = name_texts.insert(name.clone(), text.to_owned()) {
        return Err(
            format!("`{other_text}` and `{text}` both give the constant name {name}").into(),
        );
    }
    writeln!(
        constants,
        "/// {doc}\npub(crate) const {name}: &str = {text:?};"
    )?;
    Ok(name)
}

/// The constant name of `text`: split at `/` and at each lowercase-to-uppercase change, in upper
/// snake case, then `suffix`. An underscore in `text` stays.
fn name_constant(text: &str, suffix: &str) -> String {
    let mut name = String::new();
    let mut is_after_lowercase = false;
    for character in text.chars() {
        if character == '/' {
            name.push('_');
        } else {
            if is_after_lowercase && character.is_ascii_uppercase() {
                name.push('_');
            }
            name.push(character.to_ascii_uppercase());
        }
        is_after_lowercase = character.is_ascii_lowercase();
    }
    name + suffix
}

/// The methods the arms of the bundle's message schema file `name` name, in order.
fn read_methods(schemas: &Value, name: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let messages = read_schema_file(schemas, name)?;
    let mut methods = Vec::new();
    for arm in messages["oneOf"]
        .as_array()
        .ok_or_else(|| format!("{name} has no oneOf list"))?
    {
        let method = arm["properties"]["method"]["enum"][0]
            .as_str()
            .ok_or_else(|| format!("a {name} arm names no method"))?;
        methods.push(method.to_owned());
    }
    Ok(methods)
}

/// The type each arm of the v2 schema file's thread item names, in order.
fn read_item_types(
    definitions: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut item_types = Vec::new();
    for arm in definitions
        .get("ThreadItem")
        .and_then(|thread_item| thread_item["oneOf"].as_array())
        .ok_or("the v2 schema file's ThreadItem has no oneOf list")?
    {
        let item_type = arm["properties"]["type"]["enum"][0]
            .as_str()
            .ok_or("a ThreadItem arm names no type")?;
        item_types.push(item_type.to_owned());
    }
    Ok(item_types)
}

/// Points each generated sent type's service tier member at one definition that the hand-written
/// change type replaces, since generated code would read its `null` as absent and never send it.
fn point_service_tier_at_its_change(
    definitions: &mut serde_json::Map<String, Value>,
) -> Result<(), Box<dyn Error>> {
    let (member, change_name, _) = CODEX_SERVICE_TIER_CHANGE;
    let generated_types = CODEX_SENT_TYPES.iter().copied().filter(|type_name| {
        !CODEX_HAND_WRITTEN_TYPES
            .iter()
            .any(|(hand_written, _)| hand_written == type_name)
    });
    for type_name in generated_types {
        // A request with an empty params object has no properties or tier to rewrite.
        if let Some(schema) = definitions
            .get_mut(type_name)
            .and_then(|schema| schema.get_mut("properties"))
            .and_then(|properties| properties.get_mut(member))
        {
            if *schema != serde_json::json!({ "type": ["string", "null"] }) {
                return Err(
                    format!("{type_name}'s {member} is no longer a nullable string").into(),
                );
            }
            *schema = serde_json::json!({ "$ref": format!("#/definitions/{change_name}") });
        }
    }
    definitions.insert(
        change_name.to_owned(),
        serde_json::json!({ "type": ["string", "null"] }),
    );
    Ok(())
}

/// The bundle's schema file `name`, which the bundle holds as JSON text.
fn read_schema_file(schemas: &Value, name: &str) -> Result<Value, Box<dyn Error>> {
    let text = schemas[name]
        .as_str()
        .ok_or_else(|| format!("the bundle holds no {name}"))?;
    Ok(serde_json::from_str(text)?)
}

/// The names of the sent types and every definition they reach through a `$ref`.
fn reached_types(
    definitions: &serde_json::Map<String, Value>,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut reached = BTreeSet::new();
    let mut waiting: Vec<String> = CODEX_SENT_TYPES
        .iter()
        .copied()
        .map(str::to_owned)
        .collect();
    while let Some(type_name) = waiting.pop() {
        if !reached.insert(type_name.clone()) {
            continue;
        }
        let schema = definitions
            .get(&type_name)
            .ok_or_else(|| format!("the v2 schema file names no {type_name}"))?;
        let mut references = BTreeSet::new();
        collect_references(schema, &mut references);
        waiting.extend(references);
    }
    Ok(reached)
}

/// Adds to `references` the definition named by each `$ref` under `schema`.
fn collect_references(schema: &Value, references: &mut BTreeSet<String>) {
    match schema {
        Value::Object(members) => {
            for (key, member) in members {
                match (key.as_str(), member) {
                    ("$ref", Value::String(target)) => {
                        if let Some(name) = target.strip_prefix("#/definitions/") {
                            references.insert(name.to_owned());
                        }
                    }
                    _ => collect_references(member, references),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_references(item, references);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}
