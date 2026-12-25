//! glidedesk client core, shared by the Android app, Termux and desktop tools.

pub use glidedesk_proto::clip::Content;

pub mod gfx;
pub mod known;
pub mod native;
pub mod session;
pub mod trust;
