//! RAVENNA sessions, for the AES67 stream list.
//!
//! A RAVENNA device need not announce its streams over SAP: it advertises
//! each as a DNS-SD instance over mDNS, of `_rtsp._tcp` with the subtype
//! `_ravenna_session` (RAVENNA Operating Principles, section 3.4), and gives
//! its SDP description to an RTSP `DESCRIBE`. Both the subtype and
//! `_rtsp._tcp` itself are browsed, since some devices do not answer for the
//! subtype.
//!
//! - A browse is one query out of every interface, repeated every 45 s;
//!   announcements are heard between them. UDP 5353 is shared with the
//!   host's own responder. When it cannot be had, that is logged, it is
//!   tried again at each browse, and the SAP side is not affected.
//! - Each session's device is asked for `/by-name/<session>`, then
//!   `/<session>`, over one connection each, one at a time, each given 6 s.
//!   Its description is read again at every browse, which finds its changes.
//! - Something else on RTSP, such as a camera, is told apart by its
//!   description, which has no audio, or by having none at either path. It
//!   is asked again after 90 s, doubling to 30 minutes.
//! - A session goes when its device withdraws it (a goodbye), or when no
//!   description was had for ten browses or the timeout setting, whichever is
//!   longer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

use crate::dns_message::{parse, query, Data, Name, TYPE_A, TYPE_PTR, TYPE_SRV};
use crate::module::{Bind, Cx, Key, Level, Millis, TcpInput};

pub(crate) const MDNS: Key = "ravenna-mdns";
pub(crate) const RTSP: Key = "ravenna-rtsp";
const BROWSE: Key = "ravenna-browse";
const DESCRIBE: Key = "ravenna-describe";

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const SERVICE: &str = "_rtsp._tcp.local";
const SUBTYPE: &str = "_ravenna_session._sub._rtsp._tcp.local";

const BROWSE_EVERY: Millis = 45_000;
const DESCRIBE_TIMEOUT: Millis = 6_000;
const RETRY_MIN: Millis = 90_000;
const RETRY_MAX: Millis = 30 * 60_000;
/// Browses without a description before a session is gone.
const GONE_AFTER: Millis = 10 * BROWSE_EVERY;
const MAX_SESSIONS: usize = 1024;
/// The largest answer to a DESCRIBE.
const MAX_ANSWER: usize = 1 << 20;
const MAX_QUERY: usize = 1200;

/// What became of a session, for the stream list.
#[derive(Debug, PartialEq)]
pub(crate) enum Change {
    /// Its description, new or read again.
    Described {
        session: String,
        source: Source,
        sdp: String,
    },
    Gone {
        session: String,
        why: &'static str,
    },
}

/// Where a description came from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Source {
    /// The session's name, as advertised.
    pub name: String,
    pub address: IpAddr,
    pub url: String,
    /// The device's `Server` header: its maker's name for it.
    pub server: Option<String>,
}

struct Session {
    instance: Name,
    /// The SRV record's port and host.
    srv: Option<(u16, String)>,
    /// Where it was last heard from, for a host without an A record.
    heard: IpAddr,
    described: Option<Millis>,
    /// When it may be asked again, and the wait after the next failure.
    due: Millis,
    wait: Millis,
}

struct Asking {
    session: String,
    at: SocketAddr,
    /// 0 for `/by-name/<session>`, 1 for `/<session>`.
    path: usize,
    received: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Ravenna {
    sessions: HashMap<String, Session>,
    /// IPv4 addresses by host name.
    hosts: HashMap<String, Ipv4Addr>,
    queue: VecDeque<String>,
    asking: Option<Asking>,
    gone_after: Millis,
    /// The mDNS socket is open, or its opening not refused yet.
    listening: bool,
    refused_logged: bool,
}

/// A path segment as Go's `url.PathEscape`, what devices were tried with.
fn escape(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~$&+=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// An RTSP answer.
#[derive(Debug, PartialEq)]
enum Answer {
    Incomplete,
    /// Not a description.
    Refused(String),
    Sdp {
        server: Option<String>,
        body: String,
    },
}

fn answer(data: &[u8]) -> Answer {
    let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Answer::Incomplete;
    };
    let head = String::from_utf8_lossy(&data[..end]);
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    let mut words = status.splitn(3, ' ');
    let rtsp = words.next().is_some_and(|w| w.starts_with("RTSP/"));
    if !rtsp || words.next() != Some("200") {
        return Answer::Refused(format!("answered '{status}'"));
    }
    let header = |name: &str| {
        let mut all = head.split("\r\n").filter_map(|l| l.split_once(':'));
        all.find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
    };
    let length = header("Content-Length").and_then(|l| l.parse::<usize>().ok());
    let Some(length) = length.filter(|l| (1..=MAX_ANSWER).contains(l)) else {
        return Answer::Refused("gave no usable Content-Length".into());
    };
    match data.get(end + 4..end + 4 + length) {
        None => Answer::Incomplete,
        Some(body) => Answer::Sdp {
            server: header("Server").filter(|s| !s.is_empty()),
            body: String::from_utf8_lossy(body).into_owned(),
        },
    }
}

impl Ravenna {
    /// `timeout` is the stream list's: a session is kept at least as long.
    pub(crate) fn new(timeout: Millis) -> Ravenna {
        Ravenna {
            gone_after: timeout.max(GONE_AFTER),
            ..Ravenna::default()
        }
    }

    pub(crate) fn owns(key: Key) -> bool {
        [MDNS, RTSP, BROWSE, DESCRIBE].contains(&key)
    }

    pub(crate) fn start(&mut self, cx: &mut Cx) {
        self.open(cx);
        cx.set_timer(BROWSE, BROWSE_EVERY);
    }

    fn open(&mut self, cx: &mut Cx) {
        self.listening = true;
        cx.udp_open(
            MDNS,
            Bind::Network {
                address: None,
                port: PORT,
            },
        );
        cx.udp_join(MDNS, GROUP);
        self.browse(cx);
    }

    fn ask(cx: &mut Cx, questions: &[(Name, u16)]) {
        let (data, held) = query(questions, MAX_QUERY);
        if held > 0 {
            let to = SocketAddrV4::new(GROUP, PORT);
            cx.push(crate::module::Action::UdpMulticast {
                socket: MDNS,
                to,
                data,
            });
        }
    }

    /// The services, and what is still missing of the sessions heard.
    fn browse(&self, cx: &mut Cx) {
        let mut questions = vec![
            (Name::dotted(SUBTYPE), TYPE_PTR),
            (Name::dotted(SERVICE), TYPE_PTR),
        ];
        questions.extend(self.missing(self.sessions.keys()));
        Ravenna::ask(cx, &questions);
    }

    fn missing<'a>(&self, keys: impl Iterator<Item = &'a String>) -> Vec<(Name, u16)> {
        keys.filter_map(|k| self.sessions.get(k))
            .filter(|s| s.srv.is_none())
            .map(|s| (s.instance.clone(), TYPE_SRV))
            .collect()
    }

    fn address(&self, session: &Session) -> Option<SocketAddr> {
        let (port, host) = session.srv.as_ref()?;
        let known = self.hosts.get(host).map(|a| IpAddr::V4(*a));
        Some(SocketAddr::new(known.unwrap_or(session.heard), *port))
    }

    /// One mDNS message; the sessions it withdrew.
    pub(crate) fn datagram(&mut self, cx: &mut Cx, from: SocketAddr, data: &[u8]) -> Vec<Change> {
        let mut changes = Vec::new();
        let Some(message) = parse(data).filter(|m| m.response) else {
            return changes;
        };
        let service = Name::dotted(SERVICE).key();
        let subtype = Name::dotted(SUBTYPE).key();
        let mut touched = Vec::new();
        for r in &message.records {
            let owner = r.name.key();
            let instance = match &r.data {
                Data::Ptr(target) if owner == service || owner == subtype => target,
                Data::Srv { .. } => &r.name,
                _ => continue,
            };
            if instance.parent().key() != service {
                continue;
            }
            let key = instance.key();
            if r.ttl == 0 {
                if self.sessions.remove(&key).is_some() {
                    changes.push(Change::Gone {
                        session: key,
                        why: "withdrawn by its device",
                    });
                }
                continue;
            }
            if !self.sessions.contains_key(&key) && self.sessions.len() >= MAX_SESSIONS {
                continue;
            }
            let session = self.sessions.entry(key.clone()).or_insert_with(|| Session {
                instance: instance.clone(),
                srv: None,
                heard: from.ip(),
                described: None,
                due: 0,
                wait: RETRY_MIN,
            });
            session.heard = from.ip();
            if let Data::Srv { port, target } = &r.data {
                let srv = Some((*port, target.key()));
                if session.srv != srv {
                    // New, or moved: ask at once.
                    session.srv = srv;
                    session.due = 0;
                }
            }
            touched.push(key);
        }
        // The addresses of the hosts sessions are on, and of no other.
        let wanted: HashSet<&String> = self
            .sessions
            .values()
            .filter_map(|s| s.srv.as_ref().map(|(_, host)| host))
            .collect();
        for r in &message.records {
            if let (Data::A(a), true) = (&r.data, r.ttl > 0 && wanted.contains(&r.name.key())) {
                self.hosts.insert(r.name.key(), *a);
            }
        }
        touched.sort();
        touched.dedup();
        let mut missing = self.missing(touched.iter());
        for s in touched.iter().filter_map(|k| self.sessions.get(k)) {
            if let Some((_, host)) = &s.srv {
                if !self.hosts.contains_key(host) && s.described.is_none() {
                    missing.push((Name::dotted(host), TYPE_A));
                }
            }
        }
        Ravenna::ask(cx, &missing);
        for key in touched {
            self.enqueue(cx.now(), key);
        }
        self.next(cx);
        changes
    }

    /// Ask for the session's description when it is due.
    fn enqueue(&mut self, now: Millis, key: String) {
        let busy = self.asking.as_ref().is_some_and(|a| a.session == key);
        let due = self
            .sessions
            .get(&key)
            .is_some_and(|s| s.srv.is_some() && s.due <= now);
        if due && !busy && !self.queue.contains(&key) {
            self.queue.push_back(key);
        }
    }

    /// Begin the next description, when none is being asked for.
    fn next(&mut self, cx: &mut Cx) {
        while self.asking.is_none() {
            let Some(key) = self.queue.pop_front() else {
                return;
            };
            let at = self.sessions.get(&key).and_then(|s| self.address(s));
            if let Some(at) = at {
                self.describe(cx, key, at, 0);
            }
        }
    }

    fn describe(&mut self, cx: &mut Cx, session: String, at: SocketAddr, path: usize) {
        self.asking = Some(Asking {
            session,
            at,
            path,
            received: Vec::new(),
        });
        cx.tcp_open(RTSP, at);
        cx.set_timer(DESCRIBE, DESCRIBE_TIMEOUT);
    }

    fn url(&self, asking: &Asking) -> String {
        let session = self.sessions.get(&asking.session);
        let name = session.map(|s| s.instance.first()).unwrap_or_default();
        let folder = if asking.path == 0 { "by-name/" } else { "" };
        format!("rtsp://{}/{folder}{}", asking.at, escape(&name))
    }

    pub(crate) fn tcp(&mut self, cx: &mut Cx, input: TcpInput) -> Vec<Change> {
        let Some(asking) = &mut self.asking else {
            return Vec::new();
        };
        match input {
            TcpInput::Connected => {
                let url = self.asking.as_ref().map(|a| self.url(a));
                let url = url.unwrap_or_default();
                cx.tcp_send(
                    RTSP,
                    format!(
                        "DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n"
                    ),
                );
                Vec::new()
            }
            TcpInput::Data(data) => {
                asking.received.extend_from_slice(&data);
                match answer(&asking.received) {
                    Answer::Incomplete if asking.received.len() <= MAX_ANSWER + 16_384 => {
                        Vec::new()
                    }
                    Answer::Incomplete => self.failed(cx, "answered without end"),
                    Answer::Refused(why) => self.failed(cx, &why),
                    Answer::Sdp { body, .. } if !body.lines().any(|l| l.starts_with("m=audio")) => {
                        self.failed(cx, "described no audio")
                    }
                    Answer::Sdp { server, body } => self.described(cx, server, body),
                }
            }
            TcpInput::Closed { reason } => self.failed(cx, &reason),
        }
    }

    fn finish(&mut self, cx: &mut Cx) -> Option<Asking> {
        cx.cancel_timer(DESCRIBE);
        cx.tcp_close(RTSP);
        self.asking.take()
    }

    fn described(&mut self, cx: &mut Cx, server: Option<String>, sdp: String) -> Vec<Change> {
        let Some(asking) = self.finish(cx) else {
            return Vec::new();
        };
        let url = self.url(&asking);
        let now = cx.now();
        let mut changes = Vec::new();
        // Withdrawn while it was being asked: nothing to report.
        if let Some(s) = self.sessions.get_mut(&asking.session) {
            s.described = Some(now);
            // Read again at the next browse.
            s.due = now + BROWSE_EVERY / 2;
            s.wait = RETRY_MIN;
            changes.push(Change::Described {
                session: asking.session,
                source: Source {
                    name: s.instance.first(),
                    address: asking.at.ip(),
                    url,
                    server,
                },
                sdp,
            });
        }
        self.next(cx);
        changes
    }

    fn failed(&mut self, cx: &mut Cx, why: &str) -> Vec<Change> {
        let Some(asking) = self.finish(cx) else {
            return Vec::new();
        };
        if self.sessions.contains_key(&asking.session) {
            cx.log(Level::Debug, format!("{}: {why}", self.url(&asking)));
            if asking.path == 0 {
                self.describe(cx, asking.session, asking.at, 1);
                return Vec::new();
            }
        }
        if let Some(s) = self.sessions.get_mut(&asking.session) {
            s.due = cx.now() + s.wait;
            s.wait = (s.wait * 2).min(RETRY_MAX);
        }
        self.next(cx);
        Vec::new()
    }

    /// One of this helper's timers.
    pub(crate) fn timer(&mut self, cx: &mut Cx, key: Key) -> Vec<Change> {
        match key {
            DESCRIBE => return self.failed(cx, "no answer in time"),
            BROWSE => {}
            _ => return Vec::new(),
        }
        let now = cx.now();
        let mut gone: Vec<String> = Vec::new();
        for (key, s) in &self.sessions {
            if s.described
                .is_some_and(|at| now.saturating_sub(at) > self.gone_after)
            {
                gone.push(key.clone());
            }
        }
        for key in &gone {
            self.sessions.remove(key);
        }
        let sessions = &self.sessions;
        self.hosts.retain(|host, _| {
            let on = |s: &Session| s.srv.as_ref().is_some_and(|(_, h)| h == host);
            sessions.values().any(on)
        });
        if self.listening {
            self.browse(cx);
        } else {
            self.open(cx);
        }
        let mut keys: Vec<String> = self.sessions.keys().cloned().collect();
        keys.sort();
        for key in keys {
            self.enqueue(now, key);
        }
        self.next(cx);
        cx.set_timer(BROWSE, BROWSE_EVERY);
        gone.into_iter()
            .map(|session| Change::Gone {
                session,
                why: "its device no longer describes it",
            })
            .collect()
    }

    pub(crate) fn socket_error(&mut self, cx: &mut Cx, message: &str) {
        self.listening = false;
        // Tried again at every browse, and said once.
        if std::mem::replace(&mut self.refused_logged, true) {
            return;
        }
        cx.log(
            Level::Warning,
            format!("RAVENNA sessions are not found over mDNS (UDP {PORT}: {message}); streams announced over SAP still are"),
        );
    }

    pub(crate) fn stop(&mut self, cx: &mut Cx) {
        cx.udp_close(MDNS);
        cx.tcp_close(RTSP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::Action;

    const SDP: &str = "v=0\r\no=- 7 1 IN IP4 10.0.0.9\r\ns=Main 1\r\nt=0 0\r\nm=audio 5004 RTP/AVP 98\r\nc=IN IP4 239.1.2.3/15\r\na=rtpmap:98 L24/48000/2\r\n";

    fn name(labels: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        Name(labels.iter().map(|l| l.as_bytes().to_vec()).collect())
            .encode(&mut out)
            .unwrap();
        out
    }

    /// The device's answer: PTR of the subtype, SRV and A.
    fn advertised(session: &str, ttl: u32) -> Vec<u8> {
        let instance = name(&[session, "_rtsp", "_tcp", "local"]);
        let host = name(&["dev-1", "local"]);
        let mut srv = vec![0, 0, 0, 0, 0x02, 0x2A];
        srv.extend_from_slice(&host);
        let mut out = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 2];
        for (owner, kind, data) in [
            (
                name(&SUBTYPE.split('.').collect::<Vec<_>>()),
                12u16,
                &instance,
            ),
            (instance.clone(), 33, &srv),
            (host.clone(), 1, &vec![10, 0, 0, 9]),
        ] {
            out.extend_from_slice(&owner);
            out.extend_from_slice(&kind.to_be_bytes());
            out.extend_from_slice(&[0, 1]);
            out.extend_from_slice(&ttl.to_be_bytes());
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn device() -> SocketAddr {
        "10.0.0.9:5353".parse().unwrap()
    }

    fn opened(a: &[Action]) -> Option<SocketAddr> {
        a.iter().find_map(|a| match a {
            Action::TcpOpen { to, .. } => Some(*to),
            _ => None,
        })
    }

    fn request(r: &mut Ravenna, now: Millis) -> String {
        let mut cx = Cx::new(now);
        r.tcp(&mut cx, TcpInput::Connected);
        cx.take()
            .into_iter()
            .find_map(|a| match a {
                Action::TcpSend { data, .. } => Some(String::from_utf8(data).unwrap()),
                _ => None,
            })
            .unwrap()
    }

    fn ok(body: &str) -> Vec<u8> {
        format!(
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nserver: Maker X1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn a_session_is_browsed_described_and_withdrawn() {
        let mut r = Ravenna::new(0);
        let mut cx = Cx::new(0);
        r.start(&mut cx);
        assert!(cx.take().iter().any(|a| matches!(
            a, Action::UdpMulticast { to, .. } if *to == SocketAddrV4::new(GROUP, 5353)
        )));
        let mut cx = Cx::new(10);
        r.datagram(&mut cx, device(), &advertised("Main 1", 120));
        assert_eq!(opened(&cx.take()), Some("10.0.0.9:554".parse().unwrap()));
        assert!(request(&mut r, 11)
            .starts_with("DESCRIBE rtsp://10.0.0.9:554/by-name/Main%201 RTSP/1.0\r\n"));
        // Not at the first path: the second is tried.
        let mut cx = Cx::new(12);
        let refused = b"RTSP/1.0 404 Not Found\r\nCSeq: 1\r\n\r\n".to_vec();
        assert!(r.tcp(&mut cx, TcpInput::Data(refused)).is_empty());
        assert!(opened(&cx.take()).is_some());
        assert!(request(&mut r, 13).starts_with("DESCRIBE rtsp://10.0.0.9:554/Main%201 "));
        // The answer in two pieces.
        let all = ok(SDP);
        let (a, b) = all.split_at(70);
        let mut cx = Cx::new(14);
        assert!(r.tcp(&mut cx, TcpInput::Data(a.to_vec())).is_empty());
        let changes = r.tcp(&mut cx, TcpInput::Data(b.to_vec()));
        let [Change::Described { source, sdp, .. }] = &changes[..] else {
            panic!("{changes:?}");
        };
        assert_eq!(sdp, SDP);
        assert_eq!(
            (source.name.as_str(), source.server.as_deref()),
            ("Main 1", Some("Maker X1"))
        );
        assert!(cx.take().contains(&Action::TcpClose { socket: RTSP }));
        // An announcement repeated does not ask again; the next browse does.
        let mut cx = Cx::new(100);
        r.datagram(&mut cx, device(), &advertised("Main 1", 120));
        assert_eq!(opened(&cx.take()), None);
        let mut cx = Cx::new(BROWSE_EVERY);
        r.timer(&mut cx, BROWSE);
        assert!(opened(&cx.take()).is_some());
        let mut cx = Cx::new(BROWSE_EVERY + 1);
        let changes = r.datagram(&mut cx, device(), &advertised("Main 1", 0));
        assert!(matches!(&changes[..], [Change::Gone { .. }]));
        // Its description still arriving is of nothing now.
        assert!(r.tcp(&mut cx, TcpInput::Data(ok(SDP))).is_empty());
    }

    #[test]
    fn a_camera_on_rtsp_is_no_stream_and_asked_less_and_less() {
        let mut r = Ravenna::new(0);
        let video = ok("v=0\r\nm=video 0 RTP/AVP 96\r\n");
        let mut now = 0;
        for wait in [90_000, 180_000, 360_000] {
            let mut cx = Cx::new(now);
            r.datagram(&mut cx, device(), &advertised("Cam", 120));
            assert!(opened(&cx.take()).is_some(), "at {now}");
            for _ in 0..2 {
                let mut cx = Cx::new(now);
                let changes = r.tcp(&mut cx, TcpInput::Data(video.clone()));
                assert!(changes.is_empty());
            }
            let mut cx = Cx::new(now + wait - 1);
            r.datagram(&mut cx, device(), &advertised("Cam", 120));
            assert_eq!(opened(&cx.take()), None, "before {wait}");
            now += wait;
        }
    }

    #[test]
    fn a_device_that_does_not_answer_gives_way_and_goes_in_time() {
        let mut r = Ravenna::new(0);
        let mut cx = Cx::new(0);
        r.datagram(&mut cx, device(), &advertised("A", 120));
        r.datagram(&mut cx, device(), &advertised("B", 120));
        r.tcp(&mut cx, TcpInput::Data(ok(SDP)));
        // B is asked next, and does not answer on either path.
        assert!(request(&mut r, 1).contains("/by-name/B "));
        for _ in 0..2 {
            r.timer(&mut Cx::new(6_000), DESCRIBE);
        }
        assert!(r.asking.is_none());
        let gone = r.timer(&mut Cx::new(GONE_AFTER + 1), BROWSE);
        assert_eq!(gone.len(), 1, "only a session that was there can go");
    }

    #[test]
    fn answers_are_read_to_their_length() {
        assert_eq!(answer(b"RTSP/1.0 200 OK\r\n"), Answer::Incomplete);
        assert!(matches!(
            answer(b"HTTP/1.1 200 OK\r\n\r\n"),
            Answer::Refused(_)
        ));
        for length in [
            "",
            "Content-Length: 0\r\n",
            "Content-Length: 99999999999999\r\n",
        ] {
            let data = format!("RTSP/1.0 200 OK\r\n{length}\r\n");
            assert!(matches!(answer(data.as_bytes()), Answer::Refused(_)));
        }
        let mut short = ok(SDP);
        short.pop();
        assert_eq!(answer(&short), Answer::Incomplete);
    }
}
