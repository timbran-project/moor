// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

//! RPC server module for client and host connections
//!
//! Despite the name "RPC", this module actually handles:
//! - Client connections and session management
//! - Host connections and listener registration  
//! - Narrative event publishing (pub/sub)
//! - Task completion delivery
//! - System messages and input requests

mod api_codec;
mod client_event_buffer;
mod daemon_api_impl;
mod deferred_calls;
#[cfg(test)]
pub mod hosts;
#[cfg(not(test))]
mod hosts;
#[cfg(test)]
pub mod message_handler;
#[cfg(not(test))]
mod message_handler;
mod message_handler_auth;
mod message_handler_tasks;
mod output_capture_session;
mod server;
mod session;
mod session_event_buffer;
pub mod transport;

pub use deferred_calls::DeferredCalls;
pub(crate) use deferred_calls::visit_call_pool_metrics;
pub use message_handler::MessageHandler;
pub use server::RpcServer;
#[cfg(test)]
pub(crate) use session::SessionActions;
pub use transport::Transport;
