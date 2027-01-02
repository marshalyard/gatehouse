//! gatehouse: the API gateway. It gives functions public addresses.
//!
//! Its design is at <https://marshalyard.github.io/docs/design/gatehouse.html>.

mod authorizer;
mod browser;
mod cache;
mod channel;
mod checker;
pub mod config;
mod forward;
mod held;
mod jwt;
mod kept;
mod later;
mod metrics;
mod openapi;
mod passing;
mod pattern;
mod rate;
mod route;
mod schema;
pub mod server;
pub mod signalbox;
