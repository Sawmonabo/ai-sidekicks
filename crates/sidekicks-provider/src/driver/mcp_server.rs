//! The MCP servers a provider declares and runs: the read of their declarations, the strip and
//! fold of a declared address, each session leg's status readings, the folder a sign-in through a
//! provider's own client runs in, and the write of a declaration and what the provider holds before
//! and after it; what one working server of a session offers to attach; the switch of a session's
//! own set of servers and when it reaches the provider; and the list and switch of a provider
//! whose switch is the project's.

pub mod address;
pub mod private;
pub mod project_servers;
pub mod read;
pub mod resources;
pub mod session_switch;
pub mod sign_in_folder;
pub mod status;
pub mod write;

/// A server naming a Windows installation or executable cannot start inside a distribution.
/// A bare command without a Windows extension is looked up on the Linux search path there.
pub fn names_windows_program(command: &str, arguments: &[String]) -> bool {
    fn names_program(path: &str) -> bool {
        let path = path.trim_matches(['"', '\'']);
        sidekicks_platforms::PathRules::Windows.names_complete_location(path)
            || (!path.contains("://")
                && path.rsplit_once('.').is_some_and(|(_, extension)| {
                    ["exe", "cmd", "bat"]
                        .iter()
                        .any(|suffix| suffix.eq_ignore_ascii_case(extension))
                }))
    }
    names_program(command)
        || arguments.iter().any(|argument| {
            let value = argument
                .strip_prefix('-')
                .and_then(|flag| flag.split_once('='))
                .map_or(argument.as_str(), |(_, value)| value);
            names_program(value)
        })
}
