//! Finding Shure wireless receivers.
//!
//! Shure's networked receivers announce themselves over SLP to the multicast
//! group 239.255.254.253 on UDP 8427, which Shure's list of IP ports names
//! "Shure SLP (discovery) (multicast)". An announcement gives a device class
//! id (`cd:`) that only a proprietary file maps to a model, so it is taken
//! for an address to ask, not for a device: the core asks it on TCP 2202, the
//! command strings port, what it is.
//!
//! Rules, in the spirit of the other discovery protocols:
//!
//! - Discovery listens on UDP 8427, bound so Shure's own programs on the host
//!   can listen there too, and joins the group on every usable IPv4
//!   interface. A core bound to a loopback address listens there alone.
//! - Nothing is sent to the group: a scan is listening. A payload of at most
//!   4096 bytes that has `cd:` or names Shure counts as an announcement.
//! - An announcing address is asked once, over one connection of at most
//!   2.5 s: `GET MODEL`, `GET DEVICE_ID`, `GET FW_VER` and `GET n CHAN_NAME`
//!   for channels 1 to 4. One that gives no answer is asked again after 30 s,
//!   doubling to 30 minutes ([`crate::probe_gate`]).
//! - A device is reported only when it answers with a `REP`. Its models are
//!   the catalog's for its MODEL; one that has none is a ULX-D or QLX-D of as
//!   many channels as answered. A MODEL the catalog does not have is not
//!   reported as another: a `Discovery` message names it.
//! - Each device is reported once, until discovery stops.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::json;
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, UdpSocket};
use tokio::task::{JoinHandle, JoinSet};

use crate::events::Event;
use crate::probe_gate::ProbeGate;
use crate::session::Services;

pub(crate) const PROTOCOL: &str = "shure-slp";
const PORT: u16 = 8427;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 254, 253);
const SPEC: &str = "shure-wireless";
const CONTROL_PORT: u16 = 2202;
const MAX_ANNOUNCEMENT: usize = 4096;
/// The whole of a question and its answers.
const PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
/// After the last answer, how long to wait for another.
const QUIET: Duration = Duration::from_millis(350);
/// Answers kept from one device; it is asked for seven.
const MAX_ANSWER: usize = 16 * 1024;
const QUESTIONS: &[u8] = b"< GET MODEL >< GET DEVICE_ID >< GET FW_VER >\
    < GET 1 CHAN_NAME >< GET 2 CHAN_NAME >< GET 3 CHAN_NAME >< GET 4 CHAN_NAME >";

fn is_announcement(data: &[u8]) -> bool {
    let has = |needle: &[u8]| {
        data.windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    };
    data.len() <= MAX_ANNOUNCEMENT && (has(b"cd:") || has(b"shure"))
}

/// What a device said it is.
#[derive(Debug, Default, PartialEq)]
struct Identity {
    model: Option<String>,
    device_id: Option<String>,
    firmware: Option<String>,
    /// The highest channel that answered; 0 for none.
    channels: u8,
}

/// The device's `< REP ... >` answers; `None` without one.
fn identity(answers: &str) -> Option<Identity> {
    let mut found = None;
    for message in answers.split_inclusive('>') {
        let Some(body) = message.strip_suffix('>') else {
            continue;
        };
        let Some(start) = body.rfind('<') else {
            continue;
        };
        let Some(rest) = body[start + 1..].trim().strip_prefix("REP ") else {
            continue;
        };
        let id: &mut Identity = found.get_or_insert_with(Identity::default);
        let (word, value) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let value = value.trim().trim_matches(['{', '}']).trim();
        let given = (!value.is_empty()).then(|| value.to_string());
        match word {
            "MODEL" => id.model = given,
            "DEVICE_ID" => id.device_id = given,
            "FW_VER" => id.firmware = given,
            _ => {
                if let (Ok(channel), true) = (word.parse(), value.starts_with("CHAN_NAME")) {
                    id.channels = id.channels.max(channel);
                }
            }
        }
    }
    found
}

/// The catalog models a device can be; none for a MODEL it does not have.
fn models(id: &Identity) -> &'static [&'static str] {
    let Some(model) = &id.model else {
        return match id.channels {
            1 => &["ulxd4", "qlxd4"],
            2 => &["ulxd4d"],
            3 | 4 => &["ulxd4q"],
            _ => &["ulxd4", "ulxd4d", "ulxd4q", "qlxd4"],
        };
    };
    let model: String = model
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    // The longer names first: SLXD4D is not an SLXD4.
    let known: [(&str, &[&str]); 14] = [
        ("AD4Q", &["ad4q"]),
        ("AD4D", &["ad4d"]),
        ("ULXD4Q", &["ulxd4q"]),
        ("ULXD4D", &["ulxd4d"]),
        ("ULXD4", &["ulxd4"]),
        ("QLXD4", &["qlxd4"]),
        ("SLXD4Q+", &["slxd4q-plus"]),
        ("SLXD4D+", &["slxd4d-plus"]),
        ("SLXD4+", &["slxd4-plus"]),
        ("SLXD4D", &["slxd4d"]),
        ("SLXD4", &["slxd4"]),
        ("P10T", &["p10t"]),
        ("PSM1000", &["p10t"]),
        ("PSM1KTX", &["p10t"]),
    ];
    known
        .iter()
        .find(|(name, _)| model.contains(name))
        .map_or(&[], |(_, ids)| ids)
}

/// Ask a device what it is; what it answered in time, or `None` when it
/// cannot be reached.
async fn ask(bind: IpAddr, to: SocketAddr) -> Option<String> {
    let mut answers = Vec::new();
    let exchange = async {
        let socket = TcpSocket::new_v4().ok()?;
        if !bind.is_unspecified() {
            socket.bind(SocketAddr::new(bind, 0)).ok()?;
        }
        let mut stream = socket.connect(to).await.ok()?;
        stream.write_all(QUESTIONS).await.ok()?;
        let mut buf = [0u8; 2048];
        while answers.len() < MAX_ANSWER {
            // Until the first answer only the whole time limits it.
            let wait = if answers.is_empty() {
                PROBE_TIMEOUT
            } else {
                QUIET
            };
            match tokio::time::timeout(wait, stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => answers.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        Some(())
    };
    // On running out of time, what arrived still counts.
    let ended = tokio::time::timeout(PROBE_TIMEOUT, exchange).await;
    match ended {
        Ok(None) => None,
        _ => Some(String::from_utf8_lossy(&answers).into_owned()),
    }
}

fn discovered(address: IpAddr, id: Identity, models: &[&str]) -> Event {
    Event::Discovered {
        protocol: PROTOCOL.into(),
        address: address.to_string(),
        port: CONTROL_PORT,
        device: SPEC.into(),
        models: models.iter().map(|m| m.to_string()).collect(),
        name: id.device_id.clone(),
        evidence: json!({
            "announced": "a Shure SLP announcement on UDP 8427 (multicast 239.255.254.253)",
            "protocol": "answered command strings on TCP 2202",
            "model": match &id.model {
                Some(m) => format!("MODEL '{m}'"),
                None => format!(
                    "no MODEL, which ULX-D and QLX-D may lack; the highest channel that answered is {}",
                    id.channels
                ),
            },
            "device_id": id.device_id,
            "firmware": id.firmware,
        }),
    }
}

/// Ask `address` and report what it is; false when it gave no answer.
async fn identify(services: &Services, address: IpAddr) -> bool {
    let to = SocketAddr::new(address, CONTROL_PORT);
    let answers = ask(services.bind_address, to).await;
    let Some(id) = answers.as_deref().and_then(identity) else {
        return false;
    };
    match models(&id) {
        [] => log(
            services,
            format!(
                "{address} is a Shure {}, which no integration here is for; it is not reported",
                id.model.unwrap_or_default()
            ),
        ),
        models => services.events.push(discovered(address, id, models)),
    }
    true
}

async fn listen(services: Arc<Services>, socket: Arc<UdpSocket>) {
    let mut gate = ProbeGate::default();
    let mut asking: JoinSet<(IpAddr, bool)> = JoinSet::new();
    let mut buf = vec![0u8; MAX_ANNOUNCEMENT + 1];
    loop {
        tokio::select! {
            received = socket.recv_from(&mut buf) => match received {
                Ok((n, from)) => {
                    if is_announcement(&buf[..n]) && gate.ask(from.ip()) {
                        let (services, address) = (services.clone(), from.ip());
                        asking.spawn(async move { (address, identify(&services, address).await) });
                    }
                }
                // Windows reports a datagram larger than the buffer, and an
                // ICMP port unreachable from an earlier send, as errors.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset
                    || e.raw_os_error() == Some(10040) => {}
                Err(_) => return,
            },
            Some(asked) = asking.join_next() => {
                if let Ok((address, false)) = asked {
                    gate.failed(address);
                }
            }
        }
    }
}

#[derive(Default)]
struct State {
    listener: Option<(Arc<UdpSocket>, JoinHandle<()>)>,
    joined: HashSet<Ipv4Addr>,
}

#[derive(Default)]
pub(crate) struct ShureDiscovery {
    state: Mutex<State>,
}

impl ShureDiscovery {
    /// Listen on UDP 8427 and join the group. A port that cannot be had is
    /// reported, not an error, so other protocols in the same request run.
    pub(crate) fn listen(&self, services: &Arc<Services>) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.listener.is_none() {
            let socket = match bind(services.bind_address) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    log(
                        services,
                        format!(
                            "cannot listen on UDP {PORT} ({e}); Shure receivers can still be \
                             added by address"
                        ),
                    );
                    return Ok(());
                }
            };
            let task = tokio::spawn(listen(services.clone(), socket.clone()));
            state.listener = Some((socket, task));
            state.joined.clear();
        }
        if services.bind_address.is_loopback() {
            return Ok(());
        }
        let Some(socket) = state.listener.as_ref().map(|(s, _)| s.clone()) else {
            return Ok(());
        };
        for (ip, _) in crate::discovery::interfaces(services.bind_address) {
            if state.joined.contains(&ip) {
                continue;
            }
            match SockRef::from(&*socket).join_multicast_v4(&GROUP, &ip) {
                Ok(()) => {
                    state.joined.insert(ip);
                }
                Err(e) => log(
                    services,
                    format!(
                        "cannot join {GROUP} on {ip} ({e}); Shure receivers announcing there \
                         will not be heard"
                    ),
                ),
            }
        }
        Ok(())
    }

    /// Shure's receivers are heard, not asked for: a scan listens.
    pub(crate) fn scan(&self, services: &Arc<Services>) -> Result<(), String> {
        self.listen(services)?;
        log(
            services,
            "Shure receivers announce themselves; they are reported as they are heard".into(),
        );
        Ok(())
    }

    /// Stop listening and asking, and forget every device, so the next
    /// session reports them again.
    pub(crate) fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, task)) = state.listener.take() {
            task.abort();
        }
        state.joined.clear();
    }
}

/// UDP 8427, shared with Shure's own programs on this host.
fn bind(bind: IpAddr) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "cygwin"))
    ))]
    let _ = socket.set_reuse_port(true);
    socket.set_nonblocking(true)?;
    let address = if bind.is_loopback() {
        bind
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    socket.bind(&SocketAddr::new(address, PORT).into())?;
    UdpSocket::from_std(socket.into())
}

fn log(services: &Services, message: String) {
    services.events.push(Event::Discovery {
        protocol: PROTOCOL.into(),
        message,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_lists_what_this_protocol_reports() {
        assert!(crate::discovery::PROTOCOLS.contains(&(PROTOCOL, &[SPEC][..])));
    }

    #[test]
    fn an_announcement_has_a_device_class_or_names_shure() {
        assert!(is_announcement(b"(type=x),(cd:4F3A),(id=1)"));
        assert!(is_announcement(b"service:SHURE.device"));
        assert!(!is_announcement(b"M-SEARCH * HTTP/1.1"));
        assert!(!is_announcement(b""));
        let mut large = b"cd:".to_vec();
        large.resize(MAX_ANNOUNCEMENT + 1, b' ');
        assert!(!is_announcement(&large));
    }

    #[test]
    fn answers_name_the_model_and_the_channels() {
        let id = identity(
            "< REP MODEL {AD4D-A                          } >< REP DEVICE_ID {Rack 1  } >\
             < REP FW_VER {2.0.15.2* } >< REP 1 CHAN_NAME {Lead Vox } >< REP 2 CHAN_NAME {} >",
        )
        .unwrap();
        assert_eq!(id.model.as_deref(), Some("AD4D-A"));
        assert_eq!(id.device_id.as_deref(), Some("Rack 1"));
        assert_eq!(id.firmware.as_deref(), Some("2.0.15.2*"));
        assert_eq!(id.channels, 2);
        assert_eq!(models(&id), ["ad4d"]);
        // Without a REP nothing is known, whatever is on the port.
        assert_eq!(identity("HTTP/1.1 400 Bad Request <html>"), None);
        assert_eq!(identity("< REP ERR >< REP MOD"), Some(Identity::default()));
        assert_eq!(identity(""), None);
    }

    #[test]
    fn every_model_is_told_from_the_ones_its_name_contains() {
        let all = crate::catalog::Catalog::source_tree();
        let catalog: Vec<&str> = all
            .device(SPEC)
            .unwrap()
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        let of = |model: Option<&str>, channels| {
            models(&Identity {
                model: model.map(String::from),
                channels,
                ..Identity::default()
            })
        };
        let mut found = HashSet::new();
        for (model, id) in [
            ("AD4D-A", "ad4d"),
            ("AD4Q-B", "ad4q"),
            ("ULXD4", "ulxd4"),
            ("ULXD4D", "ulxd4d"),
            ("ULXD4Q", "ulxd4q"),
            ("QLXD4", "qlxd4"),
            ("SLXD4", "slxd4"),
            ("SLXD4D", "slxd4d"),
            ("SLXD4+", "slxd4-plus"),
            ("SLXD4D+", "slxd4d-plus"),
            ("SLXD4Q+", "slxd4q-plus"),
            ("PSM1KTx", "p10t"),
        ] {
            assert_eq!(of(Some(model), 1), [id], "{model}");
            found.insert(id);
        }
        assert!(catalog.iter().all(|id| found.contains(id)), "{catalog:?}");
        assert!(of(Some("UR4D"), 2).is_empty(), "not claimed as another");
        // ULX-D and QLX-D without a MODEL, by how many channels answered.
        assert_eq!(of(None, 1), ["ulxd4", "qlxd4"]);
        assert_eq!(of(None, 4), ["ulxd4q"]);
    }

    #[tokio::test]
    async fn a_device_is_asked_over_one_connection() {
        let device = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = device.local_addr().unwrap();
        let answering = tokio::spawn(async move {
            let (mut s, _) = device.accept().await.unwrap();
            let mut buf = vec![0u8; QUESTIONS.len()];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, QUESTIONS);
            // In two pieces, the second a moment later.
            s.write_all(b"< REP MODEL {SLXD4").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.write_all(b"D } >").await.unwrap();
            // Kept open: silence ends the question.
            s.read(&mut buf).await.unwrap_or(0)
        });
        let bind = "127.0.0.1".parse().unwrap();
        let answers = ask(bind, to).await.unwrap();
        assert_eq!(models(&identity(&answers).unwrap()), ["slxd4d"]);
        assert_eq!(answering.await.unwrap(), 0, "closed after the answers");
        assert_eq!(ask(bind, to).await, None, "nobody there");
    }
}
