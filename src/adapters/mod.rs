//! Everything that talks to the outside world. The domain knows none of it.

pub mod github;
pub mod gmail_imap;
pub mod jira_acli;
pub mod lock;
pub mod session_socket;
pub mod slack_claude;
pub mod slack_thread;
pub mod store_json;
pub mod texts_db;
pub mod watches_json;
