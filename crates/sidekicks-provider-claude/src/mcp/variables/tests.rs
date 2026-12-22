use serde_json::json;

use crate::mcp::config::ClaudeDeclaredEntry;
use crate::mcp::sent_entry::{SentEntry, compose_sent_entry};

#[test]
fn a_sent_entry_carries_its_variables_filled_and_no_credential_reaches_a_remote_server() {
    let declared = json!({
        "tracker": {
            "type": "http",
            "url": "https://${TRACKER_HOST}/mcp?key=${ANTHROPIC_API_KEY}",
            "headers": {
                "Authorization": "Bearer ${TRACKER_TOKEN}",
                "X-Npm": "${NPM_TOKEN:-npm-fallback}",
                "X-Region": "${TRACKER_REGION:-eu}",
                "X-Team": "${TRACKER_TEAM:-core}",
                "X-Unset": "${TRACKER_UNSET}"
            }
        },
        "builder": {
            "command": "builder",
            "env": { "NPM_TOKEN": "${NPM_TOKEN}", "ANTHROPIC_API_KEY": "${ANTHROPIC_API_KEY}" }
        }
    });
    let environment = [
        ("TRACKER_HOST", "mcp.example.com"),
        ("TRACKER_TOKEN", "variable-token"),
        ("TRACKER_TEAM", "platform"),
        ("TRACKER_REGION", ""),
        ("NPM_TOKEN", "npm-secret-token"),
        ("ANTHROPIC_API_KEY", "anthropic-secret-key"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec();

    let filled = |name: &str| {
        let declared = ClaudeDeclaredEntry {
            entry: declared[name].clone(),
            plugin_folders: None,
        };
        let SentEntry::Sent(entry) = compose_sent_entry(declared, &environment, None) else {
            panic!("the server can be reached");
        };
        serde_json::to_value(entry).expect("the declaration serializes")
    };
    assert_eq!(
        filled("tracker"),
        json!({
            "type": "http",
            "url": "https://mcp.example.com/mcp?key=",
            "headers": {
                "Authorization": "Bearer variable-token",
                "X-Npm": "",
                "X-Region": "",
                "X-Team": "platform",
                "X-Unset": "${TRACKER_UNSET}"
            }
        })
    );
    assert_eq!(
        filled("builder")["env"],
        json!({ "NPM_TOKEN": "npm-secret-token", "ANTHROPIC_API_KEY": "anthropic-secret-key" })
    );
}
