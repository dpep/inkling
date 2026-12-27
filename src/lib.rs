//! Inkling tells an agent when a pull request, Jira issue or Slack message it
//! cares about changes.
//!
//! This library is the `inkling` binary's internals, not a published API: it
//! carries no semver guarantee. See `docs/` for the design reasoning.

pub mod adapters;
pub mod config;
pub mod config_edit;
pub mod domain;
pub mod obs;
pub mod ports;
pub mod push;
pub mod recall;
pub mod secret;
pub mod serve;
pub mod subprocess;
#[cfg(test)]
mod testing;
pub mod wait;
pub mod watch;

/// Where inkling keeps everything it writes: `$XDG_STATE_HOME/inkling`, or
/// `~/.local/state/inkling`.
pub fn default_state_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/state"))
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("inkling")
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_state_directory_is_inklings_own() {
        assert!(super::default_state_dir().ends_with("inkling"));
    }
}
