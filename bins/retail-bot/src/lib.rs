// SPDX-License-Identifier: AGPL-3.0-or-later
//! The retail bot (Way A): it plays recorded retail client messages to the server as they were
//! sent, changing only the listed fields ([`nw_rep_client::rewrite`]), and judges the server's
//! answers against the retail server's ([`judge`]). It uses no server code: no sim, no server
//! rule, no correction limit (`tests/no_server_code.rs` checks the dependencies). The login,
//! the connection, the send, the own-state read and the field rewrite are the client core's
//! ([`nw_rep_client`]).
//!
//! The ledgers hold other players' data. The census prints counts and the names of identity
//! values, never the values; the judge prints the own player's wire values.

pub mod census;
pub mod judge;
pub mod report;
pub mod run;
pub mod send;
pub mod setup;
pub mod tree;
pub mod window;
