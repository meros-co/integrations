//! When an address that announced itself may be asked what it is.
//!
//! Some devices announce only that they are there (Shure over SLP, Sennheiser
//! SSC over `_ssc._udp`), so the core asks each once. Announcements repeat
//! every few seconds: without this, a device that never answers would be asked
//! again on every one, for as long as discovery runs. One that did not answer
//! may still be starting, so it is asked again, after 30 s and then twice as
//! long each time, up to 30 minutes.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use tokio::time::Instant;

const WAIT_MIN: Duration = Duration::from_secs(30);
const WAIT_MAX: Duration = Duration::from_secs(30 * 60);
/// Addresses remembered until discovery stops; further ones are not asked.
const MAX_KNOWN: usize = 256;

enum Gate {
    /// Being asked, or answered: not asked again.
    Closed,
    Waiting {
        until: Instant,
    },
}

#[derive(Default)]
pub(crate) struct ProbeGate {
    known: HashMap<IpAddr, (Gate, Duration)>,
}

impl ProbeGate {
    /// Whether to ask `address` now. If so it is taken as being asked: say
    /// `failed` when it does not answer.
    pub(crate) fn ask(&mut self, address: IpAddr) -> bool {
        let full = self.known.len() >= MAX_KNOWN;
        match self.known.get_mut(&address) {
            Some((Gate::Waiting { until }, _)) if Instant::now() < *until => false,
            Some((Gate::Closed, _)) => false,
            Some((gate, _)) => {
                *gate = Gate::Closed;
                true
            }
            None if full => false,
            None => {
                self.known.insert(address, (Gate::Closed, WAIT_MIN));
                true
            }
        }
    }

    /// It did not answer: wait, longer than the last time.
    pub(crate) fn failed(&mut self, address: IpAddr) {
        if let Some((gate, wait)) = self.known.get_mut(&address) {
            *gate = Gate::Waiting {
                until: Instant::now() + *wait,
            };
            *wait = (*wait * 2).min(WAIT_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_address_that_does_not_answer_is_asked_less_and_less() {
        let a = IpAddr::from([192, 0, 2, 1]);
        let mut gate = ProbeGate::default();
        assert!(gate.ask(a));
        assert!(!gate.ask(a), "one question at a time");
        for wait in [30, 60, 120, 240, 480, 960, 1800, 1800] {
            gate.failed(a);
            tokio::time::advance(Duration::from_secs(wait - 1)).await;
            assert!(!gate.ask(a), "before {wait} s");
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(gate.ask(a), "after {wait} s");
        }
        // It answered: not asked again.
        tokio::time::advance(WAIT_MAX * 2).await;
        assert!(!gate.ask(a));
    }

    #[test]
    fn memory_is_bounded() {
        let mut gate = ProbeGate::default();
        for n in 0..MAX_KNOWN as u32 {
            assert!(gate.ask(IpAddr::V4(n.into())));
        }
        assert!(!gate.ask(IpAddr::V4(9999.into())));
    }
}
