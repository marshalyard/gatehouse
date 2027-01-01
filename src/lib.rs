//! gatehouse: the API gateway. It gives functions public addresses.
//!
//! Its design is at <https://marshalyard.github.io/docs/design/gatehouse.html>.

pub mod config;
mod forward;
mod metrics;
mod route;
pub mod server;
