//! TSL UMD in both directions on real UDP, through the public API: one core
//! sends V5.0 to a port on which another core listens, as a switcher would.

#![cfg(all(feature = "tsl-umd-display", feature = "tsl-umd-listener"))]

mod common;

use std::time::Duration;

use meros_integrations::{json, value::Value};
use meros_integrations::{Event, OpenRequest, Outcome};

fn params(v: Value) -> meros_integrations::Params {
    v.as_object().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn tsl_sent_by_one_core_is_received_by_another() {
    // A free port for the listener.
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let receiver = common::core().unwrap();
    let listener = receiver
        .open(OpenRequest {
            device: "tsl-umd-listener".into(),
            model: "tsl-umd".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .unwrap();

    let sender = common::core().unwrap();
    let display = sender
        .open(OpenRequest {
            device: "tsl-umd-display".into(),
            model: "tsl-5-0-udp".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .unwrap();

    let got = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            // UDP: resend until the listener has bound and heard it.
            let outcome = sender
                .execute(
                    display,
                    "set_display",
                    params(json!({"index": 2, "text": "CAM 3", "lh": "red", "rh": "green"})),
                )
                .await;
            assert_eq!(outcome, Ok(Outcome::Unverified));
            for e in receiver.poll_events(64) {
                if let Event::State { device, patch } = e {
                    if device == listener {
                        return patch;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the listener receives the display update");
    assert_eq!(got["protocol"], "5.0");
    let d = &got["screens"]["0"]["displays"]["2"];
    assert_eq!(d["text"], "CAM 3");
    assert_eq!(
        d["tally"],
        json!({"lh": "red", "text": "off", "rh": "green"})
    );

    // Without a port there is nothing to listen on.
    assert!(receiver
        .open(OpenRequest {
            device: "tsl-umd-listener".into(),
            model: "tsl-umd".into(),
            host: "127.0.0.1".into(),
            port: None,
            settings: Default::default(),
            monitor: true,
        })
        .is_err());

    // Nor without the switcher's address: each switcher is its own device.
    assert!(receiver
        .open(OpenRequest {
            device: "tsl-umd-listener".into(),
            model: "tsl-umd".into(),
            host: String::new(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn tsl_over_tcp_the_switcher_connects_to_the_listener() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let receiver = common::core().unwrap();
    let listener = receiver
        .open(OpenRequest {
            device: "tsl-umd-listener".into(),
            model: "tsl-umd-5-tcp".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .unwrap();

    let sender = common::core().unwrap();
    let display = sender
        .open(OpenRequest {
            device: "tsl-umd-display".into(),
            model: "tsl-5-0-tcp".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .unwrap();

    let got = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            // NotConnected until the sender's reconnect reaches the listener.
            let _ = sender
                .execute(
                    display,
                    "set_display",
                    // Index 254 is 0xFE: DLE inside the packet, stuffed on the wire.
                    params(json!({"index": 254, "text": "PGM", "text_tally": "red"})),
                )
                .await;
            for e in receiver.poll_events(64) {
                if let Event::State { device, patch } = e {
                    if device == listener {
                        return patch;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the listener receives the display update over TCP");
    let d = &got["screens"]["0"]["displays"]["254"];
    assert_eq!(d["text"], "PGM");
    assert_eq!(d["tally"]["text"], "red");
    assert_eq!(
        receiver.snapshot(listener).unwrap().connection,
        meros_integrations::Connection::Connected
    );
}

/// Closing a tally hub frees its TSL port: a hub opened at once on the same
/// port, as after the user edits a source, hears the switcher too.
#[cfg(feature = "tally")]
#[tokio::test(flavor = "multi_thread")]
async fn a_tally_hub_reopens_on_the_same_tsl_port() {
    use std::time::Instant;

    use meros_integrations::tally::{Light, TallyHub, TallySource};
    use meros_integrations::CoreOptions;

    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let sender = common::core().unwrap();
    let display = sender
        .open(OpenRequest {
            device: "tsl-umd-display".into(),
            model: "tsl-5-0-udp".into(),
            host: "127.0.0.1".into(),
            port: Some(port),
            settings: Default::default(),
            monitor: true,
        })
        .unwrap();
    for (index, lh, light) in [
        (1, "red", Light::Program),
        (2, "green", Light::Preview),
        (1, "red", Light::Program),
    ] {
        let source: TallySource = meros_integrations::value::from_value(
            json!({"kind": "tsl", "host": "127.0.0.1", "port": port, "index": index}),
        )
        .unwrap();
        let hub = TallyHub::with_options(
            vec![("camera".into(), source)],
            common::loopback(CoreOptions::new()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        assert_eq!(hub.light("camera"), Light::Off, "a new hub starts dark");
        while hub.light("camera") != light {
            assert!(Instant::now() < deadline, "{:?}", hub.status());
            // The port was free at once: no bind failed.
            assert_ne!(hub.status()[0].connection, "disconnected");
            let outcome = sender
                .execute(
                    display,
                    "set_display",
                    params(json!({"index": index, "text": "CAM", "lh": lh, "rh": "off"})),
                )
                .await;
            assert_eq!(outcome, Ok(Outcome::Unverified));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        hub.close();
    }
}
