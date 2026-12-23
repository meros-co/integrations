//! The blocking API from a plain thread, as a host without an async runtime
//! uses it: every call here is made outside any runtime, against vMix
//! simulated on real TCP.

#![cfg(feature = "vmix")]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use meros_integrations::{json, value::Value};
use meros_integrations::{
    CommandError, Connection, Core, DeviceId, Event, OpenRequest, Outcome, SettingsError,
};

const XML: &str = "<vmix><version>27.0.0.49</version><edition>4K</edition><inputs>\
    <input key=\"a\" number=\"1\" type=\"Colour\" title=\"One\">One</input>\
    <input key=\"b\" number=\"2\" type=\"Colour\" title=\"Two\">Two</input></inputs>\
    <overlays/><preview>2</preview><active>1</active></vmix>";

/// Returns the port and the number of connections accepted so far.
fn simulated_vmix() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        while let Ok((mut tcp, _)) = listener.accept() {
            count.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let lines = BufReader::new(tcp.try_clone().unwrap()).lines();
                let _ = tcp.write_all(b"VERSION OK 27.0.0.49\r\n");
                for line in lines.map_while(Result::ok) {
                    let reply = if let Some(what) = line.strip_prefix("SUBSCRIBE ") {
                        format!("SUBSCRIBE OK {what}\r\n")
                    } else if line == "XML" {
                        format!("XML {}\r\n{XML}\r\n", XML.len() + 2)
                    } else if line == "FUNCTION Cut" {
                        "FUNCTION OK Completed\r\n".to_string()
                    } else if line.starts_with("FUNCTION ") {
                        "FUNCTION ER Unknown function\r\n".to_string()
                    } else {
                        continue;
                    };
                    if tcp.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, connections)
}

fn params(v: Value) -> meros_integrations::Params {
    v.as_object().unwrap().clone()
}

fn open(core: &Core, port: u16) -> DeviceId {
    core.open(OpenRequest {
        device: "vmix".into(),
        model: "vmix".into(),
        host: "127.0.0.1".into(),
        port: Some(port),
        settings: params(json!({"state_poll_ms": 60000})),
        monitor: true,
    })
    .unwrap()
}

/// Polls events until the `n`th connection is up.
fn until_connected(core: &Core, id: DeviceId, connections: &AtomicUsize, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut up = false;
    while !up || connections.load(Ordering::SeqCst) < n {
        assert!(Instant::now() < deadline, "connection {n}");
        for e in core.poll_events(256) {
            if let Event::Connection { device, connection } = e {
                if device == id {
                    up = connection == Connection::Connected;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_host_without_a_runtime_drives_a_device() {
    assert!(tokio::runtime::Handle::try_current().is_err());
    let (port, connections) = simulated_vmix();
    let core = common::core().unwrap();
    let id = open(&core, port);
    until_connected(&core, id, &connections, 1);

    assert_eq!(
        core.execute_blocking(id, "cut", params(json!({}))),
        Ok(Outcome::Ack)
    );
    assert!(matches!(
        core.execute_blocking(id, "fade_to_black", params(json!({}))),
        Err(CommandError::DeviceError { .. })
    ));

    // New settings restart a native device under the same id; a setting the
    // spec does not declare changes nothing.
    assert!(core
        .update_settings_blocking(id, params(json!({"nonsense": 1})))
        .is_err());
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    core.update_settings_blocking(id, params(json!({"state_poll_ms": 30000})))
        .unwrap();
    until_connected(&core, id, &connections, 2);
    assert_eq!(
        core.execute_blocking(id, "cut", params(json!({}))),
        Ok(Outcome::Ack)
    );

    assert!(core.block_on(core.reconnect(id)));
    until_connected(&core, id, &connections, 3);

    // Closing one device leaves the others; closing all ends every one.
    let other = open(&core, port);
    until_connected(&core, other, &connections, 4);
    core.block_on(core.close(id));
    assert!(core.snapshot(id).is_none());
    assert!(matches!(
        core.execute_blocking(id, "cut", params(json!({}))),
        Err(CommandError::Closed)
    ));
    assert!(matches!(
        core.update_settings_blocking(id, params(json!({}))),
        Err(SettingsError::Closed)
    ));
    assert_eq!(
        core.execute_blocking(other, "cut", params(json!({}))),
        Ok(Outcome::Ack)
    );
    core.close_all_blocking(Duration::from_millis(500));
    assert!(core.snapshot(other).is_none());
    assert!(matches!(
        core.execute_blocking(other, "cut", params(json!({}))),
        Err(CommandError::Closed)
    ));
}
