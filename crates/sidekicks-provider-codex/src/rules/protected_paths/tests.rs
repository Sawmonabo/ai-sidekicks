use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sidekicks_contracts::provider::settings::rules::ProviderProtectedPath;
use sidekicks_platforms::PathRules;

use super::read_codex_protected_paths;
use crate::rules::RULE_EVALUATION_TIME_LIMIT;
use crate::rules::listing::test_machine::{TRUSTED_MOUNT, file_path, mount, pattern};
use crate::rules::listing::{CodexRuleListingSources, CodexRuleProject};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::test_service::start_scripted_terminal_service;

const USER_FILE: &str = "/home/person/.codex/config.toml";
const PROJECT_FOLDER: &str = "/work/app";
const PROJECT_DOT_CODEX: &str = "/work/app/.codex";

// The person's folder selects `team`, which extends `base`, which extends Codex's own
// `:workspace`: the list holds `base`'s scoped deny under `team`'s own scoped table and `team`'s
// `~/.ssh`, each named by the user file, no `~/.aws`, which `team` reads again, and the project
// layer's deny under the project, named by its own file. Killed by a built-in parent refused, by a
// child not laid over its parent, and by a row named by another layer than its origin.
#[tokio::test(flavor = "multi_thread")]
async fn lists_the_selected_profiles_denies_over_its_parents_each_named_by_its_layer() {
    let mut scripted = start_scripted_terminal_service();
    let registry = CodexServiceRegistry::holding(&scripted);
    let projects = [CodexRuleProject {
        repo_mount_id: mount(TRUSTED_MOUNT),
        project_folder: PathBuf::from(PROJECT_FOLDER),
        is_trusted: true,
    }];
    let sources = CodexRuleListingSources {
        system_folder: Path::new("/etc/codex"),
        account_homes: &[],
        projects: &projects,
        place: None,
        path_rules: PathRules::Posix,
        evaluation_time_limit: RULE_EVALUATION_TIME_LIMIT,
    };
    let home_reply = home_reply();
    let project_reply = project_reply(&home_reply);

    let (rows, ()) = tokio::join!(read_codex_protected_paths(&registry, &sources), async {
        let home_read = scripted.script.next_sent().await;
        assert_eq!(home_read["method"], "config/read", "{home_read}");
        assert!(home_read["params"]["cwd"].is_null(), "{home_read}");
        scripted.script.answer(&home_read, &home_reply);
        let project_read = scripted.script.next_sent().await;
        assert_eq!(
            project_read["params"]["cwd"], PROJECT_FOLDER,
            "{project_read}"
        );
        scripted.script.answer(&project_read, &project_reply);
    });
    let rows = rows.expect("the protected paths read");

    let global = |text: &str| ProviderProtectedPath::Global {
        pattern: pattern(text),
        place: None,
        source_path: file_path(Path::new(USER_FILE)),
    };
    let expected = [
        global(":workspace_roots/secrets/**"),
        global("~/.ssh"),
        ProviderProtectedPath::Project {
            pattern: pattern("/srv/app-secrets"),
            source_path: file_path(Path::new(&format!("{PROJECT_DOT_CODEX}/config.toml"))),
            repo_mount_id: mount(TRUSTED_MOUNT),
        },
    ];
    assert_eq!(rows.len(), expected.len(), "{rows:?}");
    for row in &expected {
        assert!(rows.contains(row), "{row:?} is listed in {rows:?}");
    }
}

// The reply for no folder: the user layer selects `team` and defines both profiles, each member
// Codex does not set `null`, and every leaf named by the user layer.
fn home_reply() -> Value {
    let user = json!({"type": "user", "file": USER_FILE, "profile": null});
    let origins: serde_json::Map<String, Value> = [
        "default_permissions",
        "permissions.base.extends",
        "permissions.base.filesystem.glob_scan_max_depth",
        "permissions.base.filesystem.:workspace_roots.secrets/**",
        "permissions.base.filesystem.~/.aws",
        "permissions.team.extends",
        "permissions.team.filesystem.:workspace_roots..",
        "permissions.team.filesystem.~/.aws",
        "permissions.team.filesystem.~/.ssh",
    ]
    .into_iter()
    .map(|key| {
        (
            key.to_owned(),
            json!({"name": user, "version": "sha256:user"}),
        )
    })
    .collect();
    json!({
        "config": {
            "default_permissions": "team",
            "permissions": {
                "base": profile(":workspace", &json!({
                    "glob_scan_max_depth": 4,
                    ":workspace_roots": {"secrets/**": "deny"},
                    "~/.aws": "deny",
                })),
                "team": profile("base", &json!({
                    "glob_scan_max_depth": null,
                    ":workspace_roots": {".": "write"},
                    "~/.aws": "read",
                    "~/.ssh": "deny",
                })),
            },
        },
        "origins": origins,
        "layers": [
            {"name": user, "version": "sha256:user", "config": {
                "default_permissions": "team",
                "permissions": {
                    "base": {"extends": ":workspace", "filesystem": {
                        "glob_scan_max_depth": 4,
                        ":workspace_roots": {"secrets/**": "deny"},
                        "~/.aws": "deny",
                    }},
                    "team": {"extends": "base", "filesystem": {
                        ":workspace_roots": {".": "write"},
                        "~/.aws": "read",
                        "~/.ssh": "deny",
                    }},
                },
            }},
            {"name": {"type": "system", "file": "/etc/codex/config.toml"},
             "version": "sha256:system", "config": {}},
        ],
    })
}

// The project's reply: the home's, with the project layer above it adding a deny to `team`.
fn project_reply(home_reply: &Value) -> Value {
    let mut reply = home_reply.clone();
    let project = json!({"type": "project", "dotCodexFolder": PROJECT_DOT_CODEX});
    reply["config"]["permissions"]["team"]["filesystem"]["/srv/app-secrets"] = json!("deny");
    reply["origins"]["permissions.team.filesystem./srv/app-secrets"] =
        json!({"name": project, "version": "sha256:project"});
    let project_layer = json!({"name": project, "version": "sha256:project", "config": {
        "permissions": {"team": {"filesystem": {"/srv/app-secrets": "deny"}}},
    }});
    reply["layers"]
        .as_array_mut()
        .expect("the reply lists its layers")
        .insert(0, project_layer);
    reply
}

// A profile as Codex serializes it, with `extends` and `filesystem` set.
fn profile(extends: &str, filesystem: &Value) -> Value {
    json!({
        "description": null,
        "extends": extends,
        "workspace_roots": null,
        "filesystem": filesystem,
        "network": null,
        "credentials": null,
    })
}
