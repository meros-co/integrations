//! Shure discovery through the public API: a simulated receiver at 127.0.0.3
//! announces itself to the core's UDP 8427 as Shure's do over SLP, and is
//! asked what it is on its TCP 2202. Sent to the core's address rather than
//! the multicast group, which a core bound to loopback does not join.

#![cfg(feature = "shure-wireless")]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use meros_integrations::{CoreOptions, DiscoverAction, DiscoverRequest, Event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

const RECEIVER: &str = "127.0.0.3";

#[tokio::test(flavor = "multi_thread")]
async fn a_receiver_that_announces_itself_is_asked_once_and_reported() {
    let control = TcpListener::bind((RECEIVER, 2202)).await.unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = control.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"< GET MODEL >"));
            stream
                .write_all(b"< REP MODEL {SLXD4D  } >< REP DEVICE_ID {Rack 1 } >")
                .await
                .unwrap();
            // Until the core has heard enough and closes.
            while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        }
    });

    let core = common::core_with(CoreOptions::new()).unwrap();
    let request = |action| DiscoverRequest {
        action,
        protocols: vec!["shure-slp".into()],
        hints: vec![],
        dns_servers: vec![],
        dns_domains: vec![],
    };
    core.discover(request(DiscoverAction::Listen)).unwrap();

    let slp = UdpSocket::bind((RECEIVER, 0)).await.unwrap();
    let mut found = Vec::new();
    let until = tokio::time::Instant::now() + Duration::from_secs(4);
    // Announced again and again, as receivers do.
    while tokio::time::Instant::now() < until {
        slp.send_to(b"\x02\x07(cd:4F3A1B),(id:1)", ("127.0.0.1", 8427))
            .await
            .unwrap();
        let wait = Duration::from_millis(200);
        for e in tokio::time::timeout(wait, core.next_events(64))
            .await
            .unwrap_or_default()
        {
            if let Event::Discovered {
                address,
                port,
                device,
                models,
                name,
                ..
            } = e
            {
                found.push((address, port, device, models, name));
            }
        }
    }
    let one = (
        RECEIVER.to_string(),
        2202,
        "shure-wireless".to_string(),
        vec!["slxd4d".to_string()],
        Some("Rack 1".to_string()),
    );
    assert_eq!(found, [one]);
    assert_eq!(asked.load(Ordering::SeqCst), 1, "asked once");
    core.discover(request(DiscoverAction::Stop)).unwrap();
}
