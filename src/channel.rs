//! Events that reach a browser: what pointsman delivers to a route with `channel` goes to all who listen there.
//!
//! Nothing is stored. Who is not connected misses an event, so a page reads its state when it connects.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::HeaderMap;
use hyper::body::Frame;
use serde_json::Value;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{sleep, Instant, Sleep};

use crate::config::{Channel, Config, Route};

/// The most that an event's data may have.
pub const LARGEST: usize = 64 << 10;
/// What may wait to be sent to one listener, so that a slow one holds up nobody and fills no memory.
const WAITING: usize = 128 << 10;
/// After this it connects again, and is asked again who it is.
const WHOLE: Duration = Duration::from_secs(15 * 60);
/// How often something is sent, so that whatever is in between sees that the connection is in use.
const BEAT: Duration = Duration::from_secs(20);
/// What a browser gets first: how many milliseconds it waits before it connects again.
const BEGIN: &str = "retry: 2000\n\n";

/// What pointsman delivers, as far as it matters here.
#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    subject: Option<String>,
    text: Bytes,
}

impl Event {
    /// Reads it in either way that CloudEvents has for HTTP, or says why it cannot be sent to a browser.
    pub fn read(headers: &HeaderMap, body: &[u8]) -> Result<Self, String> {
        let kind = headers
            .get(CONTENT_TYPE)
            .map(|kind| kind.as_bytes().to_ascii_lowercase());
        let whole = kind.is_some_and(|kind| kind.starts_with(b"application/cloudevents"));
        let (id, kind, subject, data) = match whole {
            true => written(body)?,
            false => {
                let named = |name: &str| {
                    let value = headers.get(name);
                    value.map(|value| decoded(value.as_bytes())).transpose()
                };
                let data = std::str::from_utf8(body).map_err(|_| "its data is not text")?;
                let (id, kind) = (named("ce-id")?, named("ce-type")?);
                (id, kind, named("ce-subject")?, data.to_string())
            }
        };
        let text = told(&id.unwrap_or_default(), &kind.unwrap_or_default(), &data)?;
        // Or nobody could ever get it.
        if text.len() > WAITING {
            return Err("it is too large for a browser".into());
        }
        Ok(Self {
            subject,
            text: text.into(),
        })
    }

    pub fn has_subject(&self) -> bool {
        self.subject.is_some()
    }
}

type Parts = (Option<String>, Option<String>, Option<String>, String);

/// An event that is JSON as a whole.
fn written(body: &[u8]) -> Result<Parts, String> {
    let mut event: Value = serde_json::from_slice(body).map_err(|problem| problem.to_string())?;
    let text = |name: &str| event[name].as_str().map(String::from);
    let (id, kind, subject) = (text("id"), text("type"), text("subject"));
    if event.get("data_base64").is_some() {
        return Err("its data is not text".into());
    }
    let is_json = text("datacontenttype").is_none_or(|kind| kind.contains("json"));
    let data = match event["data"].take() {
        Value::String(text) if !is_json => text,
        Value::Null => String::new(),
        data => data.to_string(),
    };
    Ok((id, kind, subject, data))
}

/// An attribute as pointsman writes it into a header, where `%` and two digits stand for a byte.
fn decoded(value: &[u8]) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((first, after)) = rest.split_first() {
        let code = after.get(..2).filter(|_| *first == b'%');
        let code = code.and_then(|code| std::str::from_utf8(code).ok());
        let byte = code.and_then(|code| u8::from_str_radix(code, 16).ok());
        bytes.push(byte.unwrap_or(*first));
        rest = &after[if byte.is_some() { 2 } else { 0 }..];
    }
    String::from_utf8(bytes).map_err(|_| "an attribute is not text".into())
}

/// The event as a browser reads it.
fn told(id: &str, kind: &str, data: &str) -> Result<String, String> {
    // A line of its own would be another event, which whoever wrote this one could make up.
    if id.chars().chain(kind.chars()).any(char::is_control) {
        return Err("its ID or type has a control character".into());
    }
    let mut text = String::with_capacity(data.len() + id.len() + kind.len() + 32);
    for (name, value) in [("id", id), ("event", kind)] {
        if !value.is_empty() {
            text.extend([name, ": ", value, "\n"]);
        }
    }
    // All three end a line for a browser.
    for line in data.replace("\r\n", "\n").split(['\n', '\r']) {
        text.extend(["data: ", line, "\n"]);
    }
    text.push('\n');
    Ok(text)
}

/// Who listens where.
#[derive(Clone, Default)]
pub struct Channels(Arc<Mutex<All>>);

#[derive(Default)]
struct All {
    last: u64,
    /// By route, as `shop/orders`.
    listeners: HashMap<String, HashMap<u64, Listener>>,
}

struct Listener {
    /// As it was when it let this one in.
    route: Route,
    user: Option<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    send: UnboundedSender<Bytes>,
}

/// What became of an event.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Passed {
    pub listeners: u64,
    /// Those that were too slow, and have to connect again.
    pub dropped: u64,
}

impl Channels {
    fn all(&self) -> MutexGuard<'_, All> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One more who listens, until `stop` completes. `user` is who it is, if the route asks for that.
    pub fn listen(
        &self,
        route: &Route,
        user: Option<&[u8]>,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Listening {
        self.add(route, user, Box::pin(stop), (WHOLE, BEAT))
    }

    fn add(
        &self,
        route: &Route,
        user: Option<&[u8]>,
        stop: Pin<Box<dyn Future<Output = ()> + Send>>,
        (whole, beat): (Duration, Duration),
    ) -> Listening {
        let (send, events) = mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let listener = Listener {
            route: route.clone(),
            user: user.map(<[u8]>::to_vec),
            waiting: waiting.clone(),
            send,
        };
        let label = route.label();
        let mut all = self.all();
        all.last += 1;
        let number = all.last;
        let here = all.listeners.entry(label.clone()).or_default();
        here.insert(number, listener);
        Listening {
            channels: self.clone(),
            label,
            number,
            events,
            waiting,
            begun: false,
            beat: Box::pin(sleep(beat)),
            every: beat,
            whole: Box::pin(sleep(whole)),
            stop,
        }
    }

    /// Passes an event on to those at `route` whom it is for.
    pub fn send(&self, route: &Route, event: &Event) -> Passed {
        let mut passed = Passed::default();
        let for_one = route.channel() == Some(Channel::Own);
        let mut all = self.all();
        let Some(here) = all.listeners.get_mut(&route.label()) else {
            return passed;
        };
        here.retain(|_, listener| {
            let its = event.subject.as_ref().map(String::as_bytes);
            if for_one && (its.is_none() || listener.user.as_deref() != its) {
                return true;
            }
            let length = event.text.len();
            let waits = listener.waiting.fetch_add(length, Ordering::AcqRel) + length;
            let taken = waits <= WAITING && listener.send.send(event.text.clone()).is_ok();
            match taken {
                true => passed.listeners += 1,
                false => passed.dropped += 1,
            }
            taken
        });
        passed
    }

    /// Ends what the routes of `config` would not let in as it was let in.
    pub fn keep(&self, config: &Config) {
        let routes = config.routes.iter().filter(|one| one.channel().is_some());
        let routes: HashMap<String, &Route> = routes.map(|one| (one.label(), one)).collect();
        self.all().listeners.retain(|label, here| {
            let now = routes.get(label);
            here.retain(|_, listener| now.is_some_and(|now| now.lets_in_as(&listener.route)));
            !here.is_empty()
        });
    }

    pub fn forget_tenant(&self, tenant: &str) {
        let its = |label: &String| label.split('/').next() == Some(tenant);
        self.all().listeners.retain(|label, _| !its(label));
    }
}

/// What one listener gets: each event as it comes.
pub struct Listening {
    channels: Channels,
    label: String,
    number: u64,
    events: UnboundedReceiver<Bytes>,
    waiting: Arc<AtomicUsize>,
    begun: bool,
    beat: Pin<Box<Sleep>>,
    every: Duration,
    whole: Pin<Box<Sleep>>,
    stop: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Listening {
    /// It ends well, as there is no part of an event that could be taken for all.
    pub fn next(&mut self, task: &mut Context<'_>) -> Poll<Option<Frame<Bytes>>> {
        if !self.begun {
            self.begun = true;
            return Poll::Ready(Some(Frame::data(BEGIN.into())));
        }
        if self.whole.as_mut().poll(task).is_ready() || self.stop.as_mut().poll(task).is_ready() {
            return Poll::Ready(None);
        }
        let text = match self.events.poll_recv(task) {
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Ready(Some(event)) => {
                self.waiting.fetch_sub(event.len(), Ordering::AcqRel);
                event
            }
            Poll::Pending => {
                if self.beat.as_mut().poll(task).is_pending() {
                    return Poll::Pending;
                }
                // A browser skips a line that begins with a colon.
                Bytes::from_static(b":\n\n")
            }
        };
        self.beat.as_mut().reset(Instant::now() + self.every);
        Poll::Ready(Some(Frame::data(text)))
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let mut all = self.channels.all();
        if let Some(here) = all.listeners.get_mut(&self.label) {
            here.remove(&self.number);
            if here.is_empty() {
                all.listeners.remove(&self.label);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, poll_fn};

    use http::HeaderValue;
    use tokio::time::timeout;

    use super::*;
    use crate::config::load;

    const SHORT: Duration = Duration::from_millis(50);

    fn route(channel: &str) -> Route {
        let text = format!(
            "roundhouse: {{ url: 'http://r:1' }}\n\
             stationmaster: {{ url: 'http://s:1', public_key: '{}' }}\n\
             hosts: {{ shop.example: {{ tenant: shop }} }}\n\
             tenants: {{ shop: {{ routes: {{ live: {{ host: shop.example, path: /live, channel: {channel}, \
             access: {{ authorizer: {{ function: f, identity: [cookie] }} }} }} }} }} }}",
            "ab".repeat(32)
        );
        load(&text, &|_| None).unwrap().routes.remove(0)
    }

    fn event(subject: Option<&str>, data: &str) -> Event {
        Event {
            subject: subject.map(String::from),
            text: told("1", "a.b", data).unwrap().into(),
        }
    }

    async fn next(listening: &mut Listening) -> Option<String> {
        let next = poll_fn(|task| listening.next(task));
        let frame = timeout(Duration::from_secs(5), next).await.unwrap()?;
        let data = frame.into_data().ok().unwrap();
        Some(String::from_utf8(data.to_vec()).unwrap())
    }

    /// One who has had the beginning.
    async fn listen(channels: &Channels, route: &Route, user: &str) -> Listening {
        let mut listening = channels.listen(route, Some(user.as_bytes()), pending());
        assert_eq!(next(&mut listening).await.as_deref(), Some(BEGIN));
        listening
    }

    fn read(headers: &[(&'static str, &'static str)], body: &[u8]) -> Result<Event, String> {
        let mut all = HeaderMap::new();
        for (name, value) in headers {
            all.insert(*name, HeaderValue::from_static(value));
        }
        Event::read(&all, body)
    }

    #[test]
    fn an_event_reads_the_same_in_both_ways() {
        let text = "id: 7\nevent: order.shipped\ndata: {\"n\":1}\n\n";
        let wanted = Event {
            subject: Some("ann é%".into()),
            text: text.into(),
        };
        let headers = [
            ("ce-id", "7"),
            ("ce-type", "order.shipped"),
            ("ce-subject", "ann%20%C3%A9%25"),
            ("content-type", "application/json"),
        ];
        assert_eq!(read(&headers, br#"{"n":1}"#).as_ref(), Ok(&wanted));
        let whole = r#"{"specversion":"1.0","id":"7","type":"order.shipped","subject":"ann é%","data":{"n":1}}"#;
        let kind = [(
            "content-type",
            "Application/CloudEvents+json; charset=utf-8",
        )];
        assert_eq!(read(&kind, whole.as_bytes()), Ok(wanted));
    }

    #[test]
    fn text_stays_text_and_json_stays_json() {
        let kind = [("content-type", "application/cloudevents+json")];
        for (event, data) in [
            (r#"{"data":"hi","datacontenttype":"text/plain"}"#, "hi"),
            (r#"{"data":"hi"}"#, "\"hi\""),
            (r#"{}"#, ""),
        ] {
            let read = read(&kind, event.as_bytes()).unwrap();
            assert_eq!(read.text, format!("data: {data}\n\n"));
        }
    }

    /// Whoever writes an event could make up another one, or its type, if a line of it were one for the browser.
    #[test]
    fn data_cannot_become_another_event() {
        let text = told("1", "a", "x\n\nevent: b\rdata: y\r\nid: 2").unwrap();
        let lines = ["x", "", "event: b", "data: y", "id: 2"];
        let lines: String = lines.map(|line| format!("data: {line}\n")).concat();
        assert_eq!(text, format!("id: 1\nevent: a\n{lines}\n"));
        for bad in ["1%0Adata:%20x", "1%0Ddata:%20x", "1%00"] {
            let name = |name| read(&[(name, bad)], b"x").unwrap_err();
            assert!(name("ce-id").contains("control character"));
            assert!(name("ce-type").contains("control character"));
        }
    }

    #[test]
    fn what_a_browser_cannot_get_is_refused() {
        assert!(read(&[], b"\xff").unwrap_err().contains("not text"));
        assert!(read(&[("ce-subject", "%FF")], b"x").is_err());
        let kind = [("content-type", "application/cloudevents+json")];
        let coded = read(&kind, br#"{"data_base64":"AAAA"}"#);
        assert!(coded.unwrap_err().contains("not text"));
        assert!(read(&kind, b"{").is_err());
        // Each line gets longer.
        let many = "\n".repeat(LARGEST);
        let refused = read(&[], many.as_bytes()).unwrap_err();
        assert!(refused.contains("too large"));
        assert!(read(&[], &[b'x'; LARGEST]).is_ok());
    }

    #[tokio::test]
    async fn only_the_user_gets_what_is_about_them() {
        let (channels, route) = (Channels::default(), route("own"));
        let mut ann = listen(&channels, &route, "ann").await;
        let mut bob = listen(&channels, &route, "bob").await;
        let passed = |listeners| Passed {
            listeners,
            dropped: 0,
        };
        let sent = |subject, data: &str| channels.send(&route, &event(subject, data));
        assert_eq!(sent(Some("bob"), "for bob"), passed(1));
        assert_eq!(sent(Some("carl"), "for carl"), passed(0));
        // Nor does one whom nobody knows get what is about nobody.
        let _unknown = channels.listen(&route, None, pending());
        assert_eq!(sent(None, "for nobody"), passed(0));
        assert_eq!(sent(Some("ann"), "for ann"), passed(1));
        assert!(next(&mut ann).await.unwrap().contains("for ann"));
        assert!(next(&mut bob).await.unwrap().contains("for bob"));
    }

    /// Nobody is as good as somebody where all get it.
    #[tokio::test]
    async fn all_get_what_is_for_all() {
        let (channels, route) = (Channels::default(), route("all"));
        let mut ann = listen(&channels, &route, "ann").await;
        let mut bob = listen(&channels, &route, "bob").await;
        for subject in [None, Some("ann")] {
            assert_eq!(channels.send(&route, &event(subject, "x")).listeners, 2);
            assert!(next(&mut ann).await.is_some() && next(&mut bob).await.is_some());
        }
    }

    #[tokio::test]
    async fn a_slow_listener_is_let_go_and_holds_up_nobody() {
        let (channels, route) = (Channels::default(), route("all"));
        let mut slow = listen(&channels, &route, "slow").await;
        let mut quick = listen(&channels, &route, "quick").await;
        let large = event(None, &"x".repeat(LARGEST - 100));
        for dropped in [0, 0, 1, 0] {
            let passed = channels.send(&route, &large);
            assert_eq!(passed.dropped, dropped);
            assert!(next(&mut quick).await.is_some());
        }
        // It gets what it has room for, and then the end.
        assert!(next(&mut slow).await.is_some() && next(&mut slow).await.is_some());
        assert_eq!(next(&mut slow).await, None);
    }

    #[tokio::test]
    async fn who_leaves_is_forgotten() {
        let (channels, route) = (Channels::default(), route("all"));
        let (one, other) = (
            listen(&channels, &route, "a").await,
            listen(&channels, &route, "b").await,
        );
        drop(one);
        assert_eq!(channels.send(&route, &event(None, "x")).listeners, 1);
        drop(other);
        assert!(channels.all().listeners.is_empty());
    }

    #[tokio::test]
    async fn it_says_something_now_and_then_and_ends_after_a_while() {
        let (channels, route) = (Channels::default(), route("all"));
        let times = (SHORT * 4, SHORT);
        let mut listening = channels.add(&route, None, Box::pin(pending()), times);
        assert!(next(&mut listening).await.is_some());
        assert_eq!(next(&mut listening).await.as_deref(), Some(":\n\n"));
        for _ in 0..10 {
            if next(&mut listening).await.is_none() {
                return;
            }
        }
        panic!("it does not end");
    }

    #[tokio::test]
    async fn it_ends_when_gatehouse_stops() {
        let (channels, route) = (Channels::default(), route("all"));
        let mut listening = channels.listen(&route, None, sleep(SHORT));
        assert!(next(&mut listening).await.is_some());
        assert_eq!(next(&mut listening).await, None);
    }

    #[tokio::test]
    async fn a_deleted_tenant_has_no_listeners() {
        let (channels, route) = (Channels::default(), route("all"));
        let mut listening = listen(&channels, &route, "a").await;
        channels.forget_tenant("sho");
        assert_eq!(channels.send(&route, &event(None, "x")).listeners, 1);
        assert!(next(&mut listening).await.is_some());
        channels.forget_tenant("shop");
        assert_eq!(next(&mut listening).await, None);
    }
}
