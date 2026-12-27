//! Services by address (`https://companion.pocket/<name>/…`, §6) and resident
//! services, against the fixture service on the system Bun.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use pocket_hub_services::{HttpLease, InstallError, OpenError, ServiceState, ServiceStatus, Supervisor};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

macro_rules! bun_or_skip {
    () => {
        match system_bun() {
            Some(bun) => bun,
            None => return,
        }
    };
}

/// One `GET` on a service's socket: the body, `<pid> <path>`.
async fn get(socket: &Path, path: &str) -> String {
    let mut stream = tokio::net::UnixStream::connect(socket).await.expect("the service listens");
    stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: companion.pocket\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned()
}

/// Waits until `id` is as `wanted` says.
async fn until(supervisor: &Supervisor, id: &str, wanted: impl Fn(&ServiceStatus) -> bool) -> ServiceStatus {
    for _ in 0..500 {
        let status = supervisor.status(id).expect("installed");
        if wanted(&status) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}", supervisor.status(id));
}

fn no_service(result: Result<HttpLease, OpenError>) -> bool {
    matches!(result, Err(OpenError::NoService))
}

#[tokio::test]
async fn a_request_starts_the_service_and_keeps_it_until_it_is_answered() {
    let bun = bun_or_skip!();
    let home = temp_home();
    let supervisor = supervisor_with(home.path(), bun, &[("app.kv", json!({"manifest": {"http": "kv"}})), ("app.plain", json!({}))], |_| {}).await;
    assert!(no_service(supervisor.open_http("plain").await));
    assert!(no_service(supervisor.open_http("app.kv").await), "the address is the name, not the id");

    let lease = supervisor.open_http("kv").await.expect("the service starts");
    let status = supervisor.status("app.kv").unwrap();
    assert_eq!((status.state, status.channels), (ServiceState::Running, 0));
    assert_eq!(get(lease.socket(), "/a/b").await, format!("{} /a/b", status.pid.unwrap()));

    // Open for longer than the idle time (300 ms here): it stays.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(supervisor.status("app.kv").unwrap().pid, status.pid);
    let socket = lease.socket().to_path_buf();
    drop(lease);
    let stopped = until(&supervisor, "app.kv", |status| status.state == ServiceState::Stopped).await;
    assert_eq!(stopped.crashes, 0);
    assert!(!socket.exists(), "the socket goes with its process");

    // The next request starts another process on a socket of its own.
    let again = supervisor.open_http("kv").await.unwrap();
    assert_ne!(again.socket(), socket);
    supervisor.shutdown().await;
}

#[tokio::test]
async fn a_resident_service_runs_as_long_as_hub_does() {
    let bun = bun_or_skip!();
    let home = temp_home();
    let resident = json!({"manifest": {"http": "lib", "resident": true}});
    let supervisor = supervisor_with(home.path(), bun.clone(), &[("svc.lib", resident.clone())], |_| {}).await;

    // Installed: it starts, and its idle time never comes.
    let running = until(&supervisor, "svc.lib", |status| status.state == ServiceState::Running).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(supervisor.status("svc.lib").unwrap().pid, running.pid);

    // An upgrade runs at once, an open request or not.
    let lease = supervisor.open_http("lib").await.unwrap();
    supervisor.install(&fixture_package(home.path(), "svc.lib", "2.0.0", resident)).await.unwrap();
    let upgraded = until(&supervisor, "svc.lib", |status| status.state == ServiceState::Running && status.running_version.as_deref() == Some("2.0.0")).await;
    assert_ne!(upgraded.pid, running.pid);
    drop(lease);

    // Its owner's stop holds.
    supervisor.stop("svc.lib").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(supervisor.status("svc.lib").unwrap().state, ServiceState::Stopped);
    // An applet that asks for it starts it again, and it stays up.
    drop(supervisor.open_http("lib").await.unwrap());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(supervisor.status("svc.lib").unwrap().state, ServiceState::Running);
    supervisor.shutdown().await;

    // Hub's next start starts it, with nobody asking.
    let next = Supervisor::new(config(home.path(), bun)).await.unwrap();
    until(&next, "svc.lib", |status| status.state == ServiceState::Running).await;
    next.shutdown().await;
}

#[tokio::test]
async fn a_resident_service_that_ends_is_started_again_after_the_hold() {
    let bun = bun_or_skip!();
    let home = temp_home();
    let dying = json!({"manifest": {"resident": true}, "dieAfterReadyMs": 50});
    let supervisor = supervisor_with(home.path(), bun, &[("svc.dies", dying)], |config| {
        config.timings.failure_backoff = Duration::from_millis(300);
        config.timings.failure_backoff_max = Duration::from_millis(600);
    })
    .await;
    let failed = until(&supervisor, "svc.dies", |status| status.state == ServiceState::Failed).await;
    assert!(failed.retry_at.is_some(), "{failed:?}");
    let third = until(&supervisor, "svc.dies", |status| status.crashes >= 3).await;
    assert!(third.restarts >= 2, "{third:?}");
    // Stopped by its owner while it fails: no more starts.
    supervisor.stop("svc.dies").await;
    let crashes = supervisor.status("svc.dies").unwrap().crashes;
    tokio::time::sleep(Duration::from_millis(900)).await;
    let after = supervisor.status("svc.dies").unwrap();
    assert_eq!((after.state, after.crashes), (ServiceState::Stopped, crashes));
    supervisor.shutdown().await;
}

#[tokio::test]
async fn an_address_belongs_to_one_service() {
    let bun = bun_or_skip!();
    let home = temp_home();
    let named = json!({"manifest": {"http": "kv"}});
    let supervisor = supervisor_with(home.path(), bun, &[("app.one", named.clone())], |_| {}).await;
    let refused = supervisor.install(&fixture_package(home.path(), "app.two", "1.0.0", named.clone())).await;
    assert!(matches!(&refused, Err(InstallError::HttpNameTaken(id, name)) if id == "app.one" && name == "kv"), "{refused:?}");
    assert!(supervisor.status("app.two").is_none());
    // The service itself can be installed again, and once it is gone the name is free.
    supervisor.install(&fixture_package(home.path(), "app.one", "1.1.0", named.clone())).await.unwrap();
    supervisor.remove("app.one", false).await.unwrap();
    supervisor.install(&home.path().join("src-app.two-1.0.0")).await.unwrap();
    supervisor.shutdown().await;
}
