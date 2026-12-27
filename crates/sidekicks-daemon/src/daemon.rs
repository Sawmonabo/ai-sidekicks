//! The daemon's own lifecycle: start and stop, the start as its own responsible process, the data
//! folder's hold, the whole schema it opens, its status and process tree, its service log and its
//! one scheduler, the machine it runs on and keeps awake, the programs it fetches for itself, and
//! the methods that report on it.

pub(crate) mod already_running_error;
pub(crate) mod app_diagnostic_methods;
pub(crate) mod artifact_methods;
pub(crate) mod backup;
pub(crate) mod banners;
pub(crate) mod bun;
pub(crate) mod config_methods;
pub(crate) mod configuration;
pub(crate) mod crash;
pub(crate) mod data_methods;
mod idle_restart;
pub(crate) mod keep_awake;
pub(crate) mod lifecycle_methods;
pub(crate) mod login_shell_environment;
pub(crate) mod machine_settings;
pub(crate) mod own_root;
pub(crate) mod panic_hook;
pub(crate) mod process;
pub(crate) mod process_tree_usage;
pub(crate) mod release_version;
pub(crate) mod repairing_socket;
pub(crate) mod retention_methods;
pub(crate) mod run_folder;
pub(crate) mod sandbox_programs;
pub mod schema;
pub(crate) mod service_log;
pub(crate) mod service_status;
pub(crate) mod start;
pub(crate) mod start_stopped_error;
pub(crate) mod status_methods;
pub(crate) mod stop_drain;
pub(crate) mod terminal_bridge;
pub(crate) mod wsl;
