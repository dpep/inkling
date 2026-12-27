//! The core. Pure functions over data — no I/O, and no knowledge of Slack,
//! GitHub, or Claude. Nothing in here may import from `adapters`.

pub mod detect;
pub mod model;
pub mod said;
pub mod slack;
pub mod texts;
pub mod wait;
pub mod watch;
