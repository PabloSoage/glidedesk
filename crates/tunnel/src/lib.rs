//! What a glidedesk session carries besides the desktop: ports forwarded in both directions
//! and USB devices, as streams over one connection of their own ([`mux`]), so that they
//! never queue in front of the input on the control channel.
//!
//! The connection is TLS to the server's usual port, tied to a session that has already
//! logged in by a ticket the server gave it (`glidedesk_proto::ClientMsg::Attach`).

pub mod forward;
pub mod mux;
pub mod usb;
