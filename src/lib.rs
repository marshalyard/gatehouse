//! gatehouse: the API gateway. It gives functions public addresses.
//!
//! Its design is at <https://marshalyard.github.io/docs/design/gatehouse.html>.

mod authorizer;
mod browser;
pub mod config;
mod forward;
mod kept;
mod metrics;
mod rate;
mod route;
pub mod server;
