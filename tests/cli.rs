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
        "public  * shop.example/orders/* -> shop/orders-api\n"
    );
    let bad = check("roundhouse: { url: 'nowhere' }\n");
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("roundhouse.url"));
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn a_new_config_is_taken_whole_or_not_at_all() {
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

    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(folder).unwrap();
}
