//! The program: checking a config, and reading it again while it runs.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;

const PROGRAM: &str = env!("CARGO_BIN_EXE_gatehouse");

#[test]
fn check_shows_what_is_open_to_whom() {
    let folder = std::env::temp_dir().join(format!("gatehouse-check-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("config.yaml");
    let check = |text: &str| {
        std::fs::write(&file, text).unwrap();
        Command::new(PROGRAM)
            .arg("check")
            .arg(&file)
            .output()
            .unwrap()
    };
    let good = check(&format!("roundhouse: {{ url: 'http://r:1' }}{ROUTES}"));
    assert!(good.status.success());
    assert_eq!(
        String::from_utf8_lossy(&good.stdout),
        "public         * shop.example/orders/* -> shop/orders-api\n"
    );
    let later = ROUTES.replace("to: orders-api", "event: { type: order.received }");
    let later = check(&format!(
        "roundhouse: {{ url: 'http://r:1' }}\npointsman: {{ url: 'http://p:1' }}{later}"
    ));
    assert_eq!(
        String::from_utf8_lossy(&later.stdout),
        "public         POST shop.example/orders/* -> event order.received\n"
    );
    let bad = check("roundhouse: { url: 'nowhere' }\n");
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("roundhouse.url"));
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn a_new_config_is_taken_while_it_runs() {
    let (url, calls) = start_roundhouse().await;
    let folder = std::env::temp_dir().join(format!("gatehouse-reload-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("config.yaml");
    let write = |routes: &str| {
        let text = format!(
            "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0' }}\n\
             roundhouse: {{ url: '{url}' }}{routes}"
        );
        std::fs::write(&file, text).unwrap();
    };
    write(ROUTES);
    let mut child = Command::new(PROGRAM)
        .arg("run")
        .arg(&file)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let address = first
        .strip_prefix("listening on ")
        .and_then(|rest| rest.split(';').next())
        .unwrap_or_else(|| panic!("{first}"))
        .to_string();
    let manage = first.rsplit(' ').next().unwrap().to_string();
    // Read, so that the program never waits to write.
    std::thread::spawn(move || lines.for_each(drop));
    let hang_up = || {
        let pid = child.id().to_string();
        assert!(Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .unwrap()
            .success());
    };
    let status = |path: &'static str| {
        let address = address.clone();
        async move {
            send(&address, "GET", path, "shop.example", "", "")
                .await
                .status
        }
    };

    assert_eq!(status("/orders").await, 200);
    write(&ROUTES.replace("/orders/*", "/carts/*"));
    hang_up();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        (status("/carts").await, status("/orders").await),
        (200, 404)
    );

    write(&ROUTES.replace("access: public", "access: everyone"));
    hang_up();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(status("/carts").await, 200);
    assert_eq!(calls.all().len(), 3);

    // It was started without stationmaster, so a route for accounts must stay shut, not open.
    let key = "0".repeat(64);
    write(&format!(
        "\nstationmaster: {{ url: 'http://127.0.0.1:1', public_key: '{key}' }}{}",
        ROUTES.replace("access: public", "access: stationmaster")
    ));
    hang_up();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(status("/orders").await, 503);
    assert_eq!(calls.all().len(), 3);

    // What trainset waits for, as a signal has no answer.
    let metrics = send(&manage, "GET", "/metrics", "x", "", "").await.body;
    for line in [
        "gatehouse_reloads_total{result=\"whole\"} 2",
        "gatehouse_reloads_total{result=\"partly\"} 1",
        "gatehouse_reloads_total{result=\"refused\"} 0",
    ] {
        assert!(metrics.contains(line), "{line}: {metrics}");
    }

    // A file says nothing of new code of a function, so a reload forgets what was kept of its answers.
    write(&ROUTES.replace("access: public", "access: public, cache: { max: 1h }"));
    for _ in 0..2 {
        hang_up();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let before = calls.all().len();
        for _ in 0..2 {
            assert_eq!(status("/orders/kept").await, 200);
        }
        assert_eq!(calls.all().len(), before + 1);
    }

    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(folder).unwrap();
}

/// Each refusal is a line about its route, with the trace that the answer names; and a stranger
/// cannot fill the log with them.
#[tokio::test]
async fn a_refusal_is_a_line_about_its_route() {
    let folder = std::env::temp_dir().join(format!("gatehouse-lines-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("config.yaml");
    let text = format!(
        "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0' }}\n\
         roundhouse: {{ url: 'http://127.0.0.1:1' }}\n{}",
        ROUTES.replace("access: public", "access: public, timeout: 100ms")
    );
    std::fs::write(&file, text).unwrap();
    let mut child = Command::new(PROGRAM)
        .arg("run")
        .arg(&file)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let address = first
        .split("listening on ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .unwrap_or_else(|| panic!("{first}"))
        .to_string();
    let reader = std::thread::spawn(move || lines.map(Result::unwrap).collect::<Vec<_>>());
    let got = send(&address, "GET", "/orders", "shop.example", "", "").await;
    let trace = got.header("gatehouse-trace").unwrap().to_string();
    for _ in 0..80 {
        send(&address, "GET", "/orders", "shop.example", "", "").await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let lines = reader.join().unwrap();
    let about: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains(" gatehouse:shop:route/all "))
        .collect();
    assert!(about[0].contains(&format!("trace={trace}")), "{}", about[0]);
    assert!(about[0].contains("504"), "{}", about[0]);
    assert_eq!(about.len(), 60, "{}", about.len());
    std::fs::remove_dir_all(folder).unwrap();
}
