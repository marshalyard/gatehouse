//! Answers that reach the client as the function writes them.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Instant};

/// With `close`, so that each call is a connection of its own.
const HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\
                    transfer-encoding: chunked\r\n\r\n";
const SOON: Duration = Duration::from_secs(5);

fn routes(more: &str) -> String {
    format!(
        "
hosts:
  shop.example: {{ tenant: shop }}
  bank.example: {{ tenant: bank }}
tenants:
  shop:
    routes:
      live: {{ host: shop.example, path: /live, to: live, access: public, stream: true{more} }}
      also: {{ host: shop.example, path: /also, to: live, access: public, stream: true{more} }}
      whole: {{ host: shop.example, path: /whole, to: live, access: public }}
      short: {{ host: shop.example, path: /short, to: live, access: public, timeout: 500ms }}
  bank:
    routes:
      live: {{ host: bank.example, path: /live, to: live, access: public, stream: true }}
"
    )
}

/// A roundhouse whose every byte the test writes.
struct Hand(TcpListener);

impl Hand {
    async fn start(more: &str) -> (Self, Gate) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let gate = run(config(&url, "", &routes(more)), Calls::default()).await;
        (Self(listener), gate)
    }

    /// The next call, and the head of its request.
    async fn call(&self) -> (TcpStream, String) {
        let accepted = timeout(SOON, self.0.accept()).await;
        let (mut stream, _) = accepted.expect("nobody called").unwrap();
        let head = until(&mut stream, "\r\n\r\n").await;
        (stream, head.to_ascii_lowercase())
    }
}

/// Reads up to and with `end`.
async fn until(stream: &mut TcpStream, end: &str) -> String {
    let mut all = Vec::new();
    while !all.ends_with(end.as_bytes()) {
        let byte = timeout(SOON, stream.read_u8()).await;
        let byte = byte.unwrap_or_else(|_| panic!("only {}", String::from_utf8_lossy(&all)));
        all.push(byte.unwrap());
    }
    String::from_utf8(all).unwrap()
}

/// All until the connection ends, and whether that was soon.
async fn rest(stream: &mut TcpStream) -> String {
    let mut all = Vec::new();
    let read = timeout(SOON, stream.read_to_end(&mut all)).await;
    let _ = read.expect("the connection stays open");
    String::from_utf8_lossy(&all).into_owned()
}

async fn ask(gate: &Gate, host: &str, path: &str, headers: &str) -> TcpStream {
    let mut stream = TcpStream::connect(&gate.address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

async fn piece(call: &mut TcpStream, text: &str) {
    let piece = format!("{:x}\r\n{text}\r\n", text.len());
    call.write_all(piece.as_bytes()).await.unwrap();
}

async fn cut_off(gate: &Gate, route: &str) -> String {
    let got = send(&gate.manage, "GET", "/metrics", "x", "", "").await;
    let name = format!("gatehouse_cut_off_total{{route=\"{route}\"}} ");
    let line = got.body.lines().find_map(|line| line.strip_prefix(&name));
    line.unwrap_or_default().to_string()
}

#[tokio::test]
async fn a_piece_is_there_before_the_next_is_written() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, request) = hand.call().await;
    assert!(
        request.contains("roundhouse-answer: stream\r\n"),
        "{request}"
    );
    call.write_all(HEAD.as_bytes()).await.unwrap();
    let head = until(&mut client, "\r\n\r\n").await.to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("text/event-stream"), "{head}");
    for text in ["data: one\n\n", "data: two\n\n"] {
        piece(&mut call, text).await;
        assert!(until(&mut client, "\n\n\r\n").await.contains(text));
    }
    call.write_all(b"0\r\n\r\n").await.unwrap();
    assert_eq!(until(&mut client, "0\r\n\r\n").await, "0\r\n\r\n");
    assert_eq!(cut_off(&gate, "shop/live").await, "0");
}

#[tokio::test]
async fn a_client_cannot_ask_for_it() {
    let (hand, gate) = Hand::start("").await;
    for name in ["roundhouse-answer", "Roundhouse_Answer"] {
        let asks = format!("{name}: stream\r\n");
        let _client = ask(&gate, "shop.example", "/whole", &asks).await;
        let (_, request) = hand.call().await;
        assert!(!request.contains("answer"), "{request}");
    }
    // Nor change what the route asks for.
    let asks = "roundhouse-answer: whole\r\n";
    let _client = ask(&gate, "shop.example", "/live", asks).await;
    let (_, request) = hand.call().await;
    assert_eq!(request.matches("roundhouse-answer").count(), 1, "{request}");
    assert!(request.contains("roundhouse-answer: stream"), "{request}");
}

#[tokio::test]
async fn the_timeout_is_for_the_start_of_a_stream() {
    let (hand, gate) = Hand::start(", timeout: 300ms").await;
    let mut client = ask(&gate, "shop.example", "/live", "connection: close\r\n").await;
    let _call = hand.call().await;
    let got = rest(&mut client).await;
    assert!(got.starts_with("HTTP/1.1 504"), "{got}");

    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    piece(&mut call, "later").await;
    assert!(until(&mut client, "later\r\n").await.contains("later"));
}

#[tokio::test]
async fn what_breaks_off_does_not_look_whole() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    piece(&mut call, "a part").await;
    until(&mut client, "a part\r\n").await;
    drop(call);
    assert_eq!(rest(&mut client).await, "");
    assert_eq!(cut_off(&gate, "shop/live").await, "1");
}

#[tokio::test]
async fn when_the_client_leaves_so_does_the_call() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    drop(client);
    assert_eq!(rest(&mut call).await, "");
}

#[tokio::test]
async fn a_tenant_has_32_streams_at_once() {
    let (hand, gate) = Hand::start(", concurrency: 100, rate: { per_client: 1000/s }").await;
    let mut open = Vec::new();
    for number in 0..32 {
        let path = ["/live", "/also"][number % 2];
        let client = ask(&gate, "shop.example", path, "").await;
        open.push((client, hand.call().await.0));
    }
    let close = "connection: close\r\n";
    let mut client = ask(&gate, "shop.example", "/live", close).await;
    let refused = rest(&mut client).await;
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");

    // Others are not affected, nor is a route of the same tenant that answers whole.
    for (host, path) in [("bank.example", "/live"), ("shop.example", "/whole")] {
        let _client = ask(&gate, host, path, "").await;
        hand.call().await;
    }
    // One that ends makes room for the next.
    let (mut client, mut call) = open.pop().unwrap();
    call.write_all(HEAD.as_bytes()).await.unwrap();
    call.write_all(b"0\r\n\r\n").await.unwrap();
    until(&mut client, "0\r\n\r\n").await;
    let _client = ask(&gate, "shop.example", "/live", "").await;
    hand.call().await;
}

#[tokio::test]
async fn stopping_ends_what_is_open() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    gate.stop.send(()).unwrap();
    assert_eq!(rest(&mut client).await, "");
}

#[tokio::test]
async fn a_slow_client_slows_the_function_down() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    let text = "x".repeat(64 << 10);
    let mut written = 0;
    while let Ok(()) = timeout(Duration::from_secs(1), piece(&mut call, &text)).await {
        written += text.len();
        // The system holds some for each of the two connections.
        assert!(written < 16 << 20, "nothing stops the function");
    }
}

#[tokio::test]
async fn a_stream_may_be_larger_than_a_whole_answer_but_not_without_end() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/live", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    let began = Instant::now();
    tokio::spawn(async move {
        let text = "x".repeat(1 << 20);
        let text = format!("{:x}\r\n{text}\r\n", text.len());
        while call.write_all(text.as_bytes()).await.is_ok() {}
    });
    let mut got = 0;
    let mut some = vec![0; 1 << 20];
    while let Ok(length @ 1..) = client.read(&mut some).await {
        got += length;
        assert!(got < 110 << 20, "nothing ends it");
    }
    assert!(
        got > 95 << 20,
        "ended after {got} bytes, {:?}",
        began.elapsed()
    );
}

#[tokio::test]
async fn what_breaks_off_is_a_line_about_its_route() {
    let hand = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let text = format!(
        "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0' }}\n\
         roundhouse: {{ url: 'http://{}' }}\n{}",
        hand.local_addr().unwrap(),
        routes("")
    );
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("gatehouse.yaml");
    std::fs::write(&file, text).unwrap();
    let mut gatehouse = Command::new(env!("CARGO_BIN_EXE_gatehouse"))
        .arg("run")
        .arg(&file)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(gatehouse.stderr.take().unwrap()).lines();
    let first = said.next().unwrap().unwrap();
    let address = first.split("listening on ").nth(1).unwrap();
    let address = address.split(';').next().unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let request = b"GET /live HTTP/1.1\r\nhost: shop.example\r\n\r\n";
    client.write_all(request).await.unwrap();
    let hand = Hand(hand);
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    drop(call);
    rest(&mut client).await;
    gatehouse.kill().unwrap();
    gatehouse.wait().unwrap();
    let said: Vec<String> = said.map(Result::unwrap).collect();
    let line = said.iter().find(|line| line.contains("broke off"));
    let line = line.unwrap_or_else(|| panic!("no such line in {said:?}"));
    assert!(line.contains("gatehouse:shop:route/live"), "{line}");
}

/// The size is not known from the start, and the function has ended, so all of it has to be there soon.
#[tokio::test]
async fn an_answer_that_is_not_streamed_keeps_its_limits() {
    let (hand, gate) = Hand::start("").await;
    let mut client = ask(&gate, "shop.example", "/whole", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    tokio::spawn(async move {
        let text = "x".repeat(1 << 20);
        for _ in 0..12 {
            let piece = format!("{:x}\r\n{text}\r\n", text.len());
            // gatehouse leaves before the end.
            let _ = call.write_all(piece.as_bytes()).await;
        }
        std::future::pending::<()>().await;
    });
    let got = rest(&mut client).await.len();
    assert!((9 << 20..=11 << 20).contains(&got), "{got}");

    let mut client = ask(&gate, "shop.example", "/short", "").await;
    let (mut call, _) = hand.call().await;
    call.write_all(HEAD.as_bytes()).await.unwrap();
    until(&mut client, "\r\n\r\n").await;
    assert_eq!(rest(&mut client).await, "");
    assert_eq!(cut_off(&gate, "shop/short").await, "1");
}
