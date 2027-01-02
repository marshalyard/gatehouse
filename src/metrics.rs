//! What is counted for each route, which is also what its tenant used.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use telegraph::guard::Guard;
use telegraph::metrics::Text;

const SECONDS: [f64; 9] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 1.0, 5.0, 30.0];
const CLASSES: [&str; 4] = ["2xx", "3xx", "4xx", "5xx"];

#[derive(Default)]
struct Route {
    status: [u64; 4],
    buckets: [u64; SECONDS.len()],
    seconds: f64,
    count: u64,
    running: u64,
    busy: u64,
    limited: u64,
    cut_off: u64,
    asked: u64,
    cached: u64,
    passed: u64,
    bytes_in: u64,
    bytes_out: u64,
}

/// What came of a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reload {
    Whole,
    /// Without the routes and APIs that are wrong.
    Partly,
    Refused,
}

const RELOADS: [(Reload, &str); 3] = [
    (Reload::Whole, "whole"),
    (Reload::Partly, "partly"),
    (Reload::Refused, "refused"),
];

#[derive(Default)]
struct All {
    reloads: [u64; RELOADS.len()],
    routes: BTreeMap<String, Route>,
    /// Requests that no route took, by status alone: anyone can make up hosts and paths.
    unrouted: BTreeMap<u16, u64>,
}

#[derive(Default)]
pub struct Metrics(Mutex<All>);

impl Metrics {
    fn all(&self) -> MutexGuard<'_, All> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn reloaded(&self, how: Reload) {
        let mut all = self.all();
        for (count, (one, _)) in all.reloads.iter_mut().zip(RELOADS) {
            *count += u64::from(one == how);
        }
    }

    pub fn unrouted(&self, status: u16) {
        *self.all().unrouted.entry(status).or_default() += 1;
    }

    pub fn started(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().running += 1;
    }

    pub fn busy(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().busy += 1;
    }

    pub fn limited(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().limited += 1;
    }

    pub fn cut_off(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().cut_off += 1;
    }

    pub fn asked(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().asked += 1;
    }

    pub fn cached(&self, route: &str) {
        self.all().routes.entry(route.into()).or_default().cached += 1;
    }

    pub fn passed(&self, route: &str, listeners: u64) {
        self.all().routes.entry(route.into()).or_default().passed += listeners;
    }

    /// `status` is `None` when the client left before there was one.
    pub fn ended(
        &self,
        route: &str,
        status: Option<u16>,
        took: Duration,
        bytes_in: u64,
        bytes_out: u64,
    ) {
        let mut all = self.all();
        let route = all.routes.entry(route.into()).or_default();
        route.running = route.running.saturating_sub(1);
        if let Some(status) = status {
            let class = usize::from(status / 100).clamp(2, 5) - 2;
            route.status[class] += 1;
        }
        let seconds = took.as_secs_f64();
        for (bucket, most) in route.buckets.iter_mut().zip(SECONDS) {
            *bucket += u64::from(seconds <= most);
        }
        route.seconds += seconds;
        route.count += 1;
        route.bytes_in += bytes_in;
        route.bytes_out += bytes_out;
    }

    pub fn render(&self, guard: Option<&Guard>, cache: usize) -> String {
        let all = self.all();
        let mut text = Text::default();
        let label = |route: &str| format!("route=\"{route}\"");
        text.head(
            "gatehouse_requests_total",
            "counter",
            "Requests that were answered.",
        );
        for (name, route) in &all.routes {
            for (class, count) in CLASSES.iter().zip(route.status) {
                if count > 0 {
                    let labels = format!("{},status=\"{class}\"", label(name));
                    text.sample("gatehouse_requests_total", &labels, count);
                }
            }
        }
        text.head(
            "gatehouse_request_duration_seconds",
            "histogram",
            "From the request to the end of its answer.",
        );
        for (name, route) in &all.routes {
            let bucket = "gatehouse_request_duration_seconds_bucket";
            for (count, most) in route.buckets.iter().zip(SECONDS) {
                text.sample(bucket, &format!("{},le=\"{most}\"", label(name)), count);
            }
            text.sample(bucket, &format!("{},le=\"+Inf\"", label(name)), route.count);
            let sum = "gatehouse_request_duration_seconds_sum";
            text.sample(sum, &label(name), route.seconds);
            let count = "gatehouse_request_duration_seconds_count";
            text.sample(count, &label(name), route.count);
        }
        type Of = fn(&Route) -> u64;
        let simple: [(&str, &str, &str, Of); 7] = [
            (
                "gatehouse_requests_running",
                "gauge",
                "Requests in progress.",
                |r| r.running,
            ),
            (
                "gatehouse_limited_total",
                "counter",
                "Refused as they came too fast.",
                |r| r.limited,
            ),
            (
                "gatehouse_busy_total",
                "counter",
                "Refused as too many ran.",
                |r| r.busy,
            ),
            (
                "gatehouse_cut_off_total",
                "counter",
                "Answers that broke off, or were too large or slow.",
                |r| r.cut_off,
            ),
            (
                "gatehouse_authorizer_calls_total",
                "counter",
                "Times that an authorizer was asked.",
                |r| r.asked,
            ),
            (
                "gatehouse_cached_total",
                "counter",
                "Answers that were given again, without the function.",
                |r| r.cached,
            ),
            (
                "gatehouse_events_passed_total",
                "counter",
                "Events that were sent to someone who listens, for each of those.",
                |r| r.passed,
            ),
        ];
        for (metric, kind, help, of) in simple {
            text.head(metric, kind, help);
            for (name, route) in &all.routes {
                text.sample(metric, &label(name), of(route));
            }
        }
        text.head("gatehouse_bytes_total", "counter", "Bytes of bodies.");
        for (name, route) in &all.routes {
            for (direction, bytes) in [("in", route.bytes_in), ("out", route.bytes_out)] {
                let labels = format!("{},direction=\"{direction}\"", label(name));
                text.sample("gatehouse_bytes_total", &labels, bytes);
            }
        }
        text.head(
            "gatehouse_cache_bytes",
            "gauge",
            "What the answers that are kept take.",
        );
        text.sample("gatehouse_cache_bytes", "", cache as u64);
        text.head(
            "gatehouse_unrouted_total",
            "counter",
            "Requests that no route took.",
        );
        for (status, count) in &all.unrouted {
            let labels = format!("status=\"{status}\"");
            text.sample("gatehouse_unrouted_total", &labels, count);
        }
        text.head(
            "gatehouse_reloads_total",
            "counter",
            "Times that the config was read again, by what came of it.",
        );
        for (count, (_, name)) in all.reloads.iter().zip(RELOADS) {
            let labels = format!("result=\"{name}\"");
            text.sample("gatehouse_reloads_total", &labels, *count);
        }
        if let Some(guard) = guard {
            guard.metrics("gatehouse", &mut text);
        }
        text.finish()
    }
}
