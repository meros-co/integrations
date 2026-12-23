//! Advertising a service a session offers over mDNS (DNS-SD), such as an
//! RTP-MIDI session the core hosts, so other hosts list it by name.
//!
//! The answering is mdns-sd's: it probes for the name before taking it (and
//! numbers it when another host has it), announces it, answers queries, and
//! says goodbye when it is withdrawn. One responder serves the whole core,
//! started with the first service, since two in one process share UDP 5353
//! and on Android a reply sent to that port reaches only one of them.
//! Discovery is apart from it: scans ask from their own port.
//!
//! The service is given with the address the core is bound to, or every
//! interface's but loopback's. A core bound to a loopback address advertises nothing.

use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

/// How long the goodbyes may take when the core ends.
const GOODBYE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct Advertiser {
    daemon: Mutex<Option<ServiceDaemon>>,
}

/// A service being advertised, withdrawn when this is dropped.
pub(crate) struct Advertised {
    daemon: ServiceDaemon,
    fullname: String,
}

fn info(
    bind: IpAddr,
    service: &str,
    name: &str,
    host: &str,
    port: u16,
) -> Result<ServiceInfo, String> {
    let host = format!("{host}.local.");
    let address = match bind {
        a if a.is_unspecified() => String::new(),
        a => a.to_string(),
    };
    let info = ServiceInfo::new(service, name, &host, address.as_str(), port, None)
        .map_err(|e| e.to_string())?;
    Ok(if bind.is_unspecified() {
        info.enable_addr_auto()
    } else {
        info
    })
}

impl Advertiser {
    /// Advertise `name` as a `service`; `None` for a core on loopback.
    pub(crate) fn advertise(
        &self,
        bind: IpAddr,
        service: &str,
        name: &str,
        host: &str,
        port: u16,
    ) -> Result<Option<Advertised>, String> {
        if bind.is_loopback() {
            return Ok(None);
        }
        let info = info(bind, service, name, host, port)?;
        let daemon = self.daemon(bind)?;
        let fullname = info.get_fullname().to_string();
        daemon.register(info).map_err(|e| e.to_string())?;
        Ok(Some(Advertised { daemon, fullname }))
    }

    fn daemon(&self, bind: IpAddr) -> Result<ServiceDaemon, String> {
        let mut daemon = self.daemon.lock().unwrap();
        if daemon.is_none() {
            let new = ServiceDaemon::new().map_err(|e| e.to_string())?;
            // Another program on this host hears it on the other interfaces.
            let chosen = if bind.is_unspecified() {
                new.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])
            } else {
                new.disable_interface(IfKind::All)
                    .and_then(|()| new.enable_interface(IfKind::Addr(bind)))
            };
            chosen.map_err(|e| e.to_string())?;
            *daemon = Some(new);
        }
        daemon.clone().ok_or_else(|| "no mDNS responder".into())
    }
}

impl Drop for Advertised {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        // The goodbyes go out on the responder's own thread, which a process
        // that exits right after this would take down with it.
        let daemon = self.daemon.get_mut().ok().and_then(Option::take);
        if let Some(done) = daemon.and_then(|d| d.shutdown().ok()) {
            let _ = done.recv_timeout(GOODBYE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE: &str = "_apple-midi._udp.local.";

    #[test]
    fn a_service_is_given_with_its_name_port_and_the_cores_address() {
        let bound = "192.0.2.7".parse().unwrap();
        let i = info(bound, SERVICE, "FOH. Desk", "rtp-midi-1", 5004).unwrap();
        assert_eq!(i.get_type(), SERVICE);
        assert!(i.get_fullname().starts_with("FOH"));
        assert_eq!(
            (i.get_port(), i.get_hostname()),
            (5004, "rtp-midi-1.local.")
        );
        assert!(i
            .get_addresses()
            .iter()
            .any(|a| a.to_string() == "192.0.2.7"));
        assert!(!i.is_addr_auto());
        let any = IpAddr::V4(std::net::Ipv4Addr::from(0));
        assert!(info(any, SERVICE, "Desk", "h", 5004)
            .unwrap()
            .is_addr_auto());
    }

    #[test]
    fn a_core_on_loopback_advertises_nothing() {
        let a = Advertiser::default();
        let loopback = "127.0.0.1".parse().unwrap();
        let service = a.advertise(loopback, SERVICE, "Desk", "h", 5004).unwrap();
        assert!(service.is_none());
        assert!(a.daemon.lock().unwrap().is_none(), "no responder started");
    }
}
