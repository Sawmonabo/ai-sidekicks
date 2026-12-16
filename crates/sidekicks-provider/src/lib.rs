//! Providers: the driver interface and the facts each provider declares about itself, a driver's
//! reports and requests to the run engine and the ports it reaches the daemon through, a run's
//! execution posture, background work, the record of each provider's builds, what the daemon keeps
//! per provider account, each provider's command in each place it runs, and the code every
//! provider's driver shares (a bounded run of a helper program to its end among it, and the names
//! of a repository's git folder each sandbox fences and the sweep of what it leaves). It sits over
//! std, store, ipc, workspace and policy and is taken by each provider's own driver crate, by mcp,
//! shell, session, approval, queue, artifact, recovery and the program, whose table of providers
//! joins the drivers.

pub mod account;
pub mod background_work;
pub mod bearer_token;
#[cfg(any(test, feature = "test-support"))]
pub mod bounded_poll;
pub mod bounded_queue;
pub mod build_record;
pub mod callback_tools;
pub mod capability;
#[cfg(any(test, feature = "test-support"))]
pub mod captured_logs;
pub mod child_ending;
pub mod cloud;
pub mod command;
pub mod command_search;
pub mod compaction_wait;
pub mod crash_window;
pub mod declared_output_speed;
pub mod driver;
pub mod event_disposition;
pub mod git_folder;
pub mod hand_over;
pub mod inbound_json;
pub mod installation;
pub mod left_conversations;
pub mod lenient_json;
pub mod mcp;
pub mod outbound_text;
pub mod output_validation;
pub mod port;
pub mod pricing;
pub mod process_exit;
pub mod process_identity;
pub mod process_registry;
pub mod program_run;
pub mod project_rule_folders;
pub mod record_readers;
pub mod run;
pub mod runtime_binding;
pub mod scratch_folder;
pub mod service_log;
pub mod spawn_environment;
pub mod spawned_version;
pub mod standing_rule_id;
pub mod start_lock;
pub mod switch_variable;
pub mod terminal_emission_gate;
pub mod thread_frame_router;
pub mod tool_call_action;
pub mod tool_call_arguments;
pub mod tool_server_name;
pub mod turn_evidence;
pub mod usage_delta_accountant;
pub mod voice;
pub mod wsl;
