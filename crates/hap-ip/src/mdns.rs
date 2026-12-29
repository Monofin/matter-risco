//! HAP `_hap._tcp` advertisement.

use async_trait::async_trait;

use crate::error::HapError;

/// HAP service record advertised over mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HapServiceRecord {
    /// Service instance shown in discovery UI.
    pub instance_name: String,
    /// Bound HAP TCP port.
    pub port: u16,
    /// Stable colon-separated accessory device identifier.
    pub device_id: String,
    /// Accessory model (`md` TXT key).
    pub model: String,
    /// Configuration number (`c#`), incremented when accessory layout changes.
    pub configuration_number: u32,
    /// Current state number (`s#`).
    pub state_number: u32,
    /// HAP accessory category identifier. Bridges use `2`.
    pub category: u16,
    /// Whether a controller pairing already exists.
    pub paired: bool,
}

impl HapServiceRecord {
    pub fn bridge(
        instance_name: impl Into<String>,
        port: u16,
        device_id: impl Into<String>,
    ) -> Self {
        Self {
            instance_name: instance_name.into(),
            port,
            device_id: device_id.into(),
            model: "HOMECORE Bridge".into(),
            configuration_number: 1,
            state_number: 1,
            category: 2,
            paired: false,
        }
    }

    fn validate(&self) -> Result<(), HapError> {
        if self.instance_name.is_empty() || self.instance_name.len() > 63 {
            return Err(HapError::MdnsError(
                "instance_name must contain 1..=63 bytes".into(),
            ));
        }
        if self.port == 0 {
            return Err(HapError::MdnsError("advertised port cannot be zero".into()));
        }
        let parts: Vec<&str> = self.device_id.split(':').collect();
        if parts.len() != 6
            || parts
                .iter()
                .any(|part| part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(HapError::MdnsError(
                "device_id must be six colon-separated hexadecimal octets".into(),
            ));
        }
        if self.model.is_empty() || self.model.len() > 64 {
            return Err(HapError::MdnsError(
                "model must contain 1..=64 bytes".into(),
            ));
        }
        if self.configuration_number == 0 || self.state_number == 0 {
            return Err(HapError::MdnsError(
                "configuration and state numbers must be non-zero".into(),
            ));
        }
        Ok(())
    }

    /// Standard HAP Bonjour TXT keys. Setup codes and controller data are
    /// intentionally never included because TXT records are plaintext.
    pub fn txt_records(&self) -> Vec<(String, String)> {
        vec![
            ("c#".into(), self.configuration_number.to_string()),
            ("ci".into(), self.category.to_string()),
            ("ff".into(), "0".into()),
            ("id".into(), self.device_id.to_ascii_uppercase()),
            ("md".into(), self.model.clone()),
            ("pv".into(), "1.1".into()),
            ("s#".into(), self.state_number.to_string()),
            ("sf".into(), if self.paired { "0" } else { "1" }.into()),
        ]
    }
}

/// Advertise and retract a HAP service.
#[async_trait]
pub trait MdnsAdvertiser: Send + Sync {
    async fn advertise(&self, record: &HapServiceRecord) -> Result<(), HapError>;
    async fn retract(&self, instance_name: &str) -> Result<(), HapError>;

    /// Resolve once this advertiser can no longer announce anything, e.g. because its
    /// background thread died. The HAP server keeps serving connected controllers, but
    /// none can find it again, so a host should exit and let its supervisor restart it.
    /// Advertisers that cannot stop on their own stay pending.
    async fn stopped(&self) {
        std::future::pending().await
    }
}

/// Deterministic no-network advertiser for tests and disabled deployments.
#[derive(Debug, Default, Clone)]
pub struct NullAdvertiser;

#[async_trait]
impl MdnsAdvertiser for NullAdvertiser {
    async fn advertise(&self, record: &HapServiceRecord) -> Result<(), HapError> {
        record.validate()?;
        tracing::debug!(
            instance = %record.instance_name,
            port = record.port,
            "HAP mDNS advertisement disabled"
        );
        Ok(())
    }

    async fn retract(&self, instance_name: &str) -> Result<(), HapError> {
        tracing::debug!(instance = %instance_name, "HAP mDNS retraction disabled");
        Ok(())
    }
}

/// How often [`MdnsSdAdvertiser`] checks that its daemon thread is alive.
#[cfg(all(feature = "hap-server", not(target_os = "espidf")))]
const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Network-backed Bonjour advertiser.
#[cfg(all(feature = "hap-server", not(target_os = "espidf")))]
pub struct MdnsSdAdvertiser {
    daemon: mdns_sd::ServiceDaemon,
    hostname: String,
    address: String,
    registrations: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

#[cfg(all(feature = "hap-server", not(target_os = "espidf")))]
impl std::fmt::Debug for MdnsSdAdvertiser {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MdnsSdAdvertiser")
            .field("hostname", &self.hostname)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

#[cfg(all(feature = "hap-server", not(target_os = "espidf")))]
impl MdnsSdAdvertiser {
    /// Bind the mDNS daemon for a LAN-routable host/address.
    pub fn new(hostname: impl Into<String>, address: std::net::IpAddr) -> Result<Self, HapError> {
        let daemon = mdns_sd::ServiceDaemon::new()
            .map_err(|error| HapError::MdnsError(error.to_string()))?;
        Self::with_daemon(daemon, hostname.into(), address)
    }

    fn with_daemon(
        daemon: mdns_sd::ServiceDaemon,
        mut hostname: String,
        address: std::net::IpAddr,
    ) -> Result<Self, HapError> {
        if !hostname.ends_with(".local.") {
            hostname = format!("{}.local.", hostname.trim_end_matches('.'));
        }
        // On a multi-homed host, answer only on the interface that carries the bind address.
        daemon
            .disable_interface(mdns_sd::IfKind::All)
            .and_then(|()| daemon.enable_interface(mdns_sd::IfKind::Addr(address)))
            .map_err(|error| HapError::MdnsError(error.to_string()))?;
        Ok(Self {
            daemon,
            hostname,
            address: address.to_string(),
            registrations: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    fn service_info(&self, record: &HapServiceRecord) -> Result<mdns_sd::ServiceInfo, HapError> {
        record.validate()?;
        let properties: std::collections::HashMap<String, String> =
            record.txt_records().into_iter().collect();
        mdns_sd::ServiceInfo::new(
            "_hap._tcp.local.",
            &record.instance_name,
            &self.hostname,
            self.address.as_str(),
            record.port,
            Some(properties),
        )
        .map_err(|error| HapError::MdnsError(error.to_string()))
    }
}

#[cfg(all(feature = "hap-server", not(target_os = "espidf")))]
#[async_trait]
impl MdnsAdvertiser for MdnsSdAdvertiser {
    async fn advertise(&self, record: &HapServiceRecord) -> Result<(), HapError> {
        let info = self.service_info(record)?;
        let fullname = info.get_fullname().to_owned();
        self.daemon
            .register(info)
            .map_err(|error| HapError::MdnsError(error.to_string()))?;
        self.registrations
            .lock()
            .map_err(|_| HapError::MdnsError("registration lock poisoned".into()))?
            .insert(record.instance_name.clone(), fullname);
        Ok(())
    }

    async fn retract(&self, instance_name: &str) -> Result<(), HapError> {
        let fullname = self
            .registrations
            .lock()
            .map_err(|_| HapError::MdnsError("registration lock poisoned".into()))?
            .remove(instance_name);
        if let Some(fullname) = fullname {
            self.daemon
                .unregister(&fullname)
                .map_err(|error| HapError::MdnsError(error.to_string()))?;
        }
        Ok(())
    }

    async fn stopped(&self) {
        loop {
            // Ask rather than wait on a daemon channel: a request that is still queued when
            // the thread dies is never answered, nor is its reply channel closed.
            match self.daemon.status() {
                Ok(reply) => {
                    let reply = tokio::time::timeout(STATUS_INTERVAL, reply.recv_async()).await;
                    if matches!(reply, Ok(Ok(mdns_sd::DaemonStatus::Shutdown) | Err(_))) {
                        return;
                    }
                }
                // The command queue is full; the daemon may still be draining it.
                Err(mdns_sd::Error::Again) => (),
                Err(_) => return,
            }
            tokio::time::sleep(STATUS_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_record_is_hap_shaped_and_contains_no_setup_secret() {
        let record = HapServiceRecord::bridge("RuView Sense", 51826, "AA:BB:CC:DD:EE:FF");
        let txt: std::collections::HashMap<_, _> = record.txt_records().into_iter().collect();
        assert_eq!(txt.get("pv").map(String::as_str), Some("1.1"));
        assert_eq!(txt.get("sf").map(String::as_str), Some("1"));
        assert_eq!(txt.get("ci").map(String::as_str), Some("2"));
        assert!(!txt
            .keys()
            .any(|key| key.contains("pin") || key.contains("code")));
    }

    #[tokio::test]
    async fn null_advertiser_validates_without_network_io() {
        let record = HapServiceRecord::bridge("RuView Sense", 51826, "AA:BB:CC:DD:EE:FF");
        NullAdvertiser.advertise(&record).await.unwrap();
        NullAdvertiser.retract(&record.instance_name).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_record_is_rejected() {
        let record = HapServiceRecord::bridge("RuView Sense", 0, "not-an-id");
        assert!(NullAdvertiser.advertise(&record).await.is_err());
    }

    #[cfg(not(target_os = "espidf"))]
    mod network {
        use super::*;
        use std::net::{IpAddr, UdpSocket};
        use std::time::Duration;

        /// The address other hosts reach us on. Connecting a UDP socket sends nothing.
        fn lan_address() -> IpAddr {
            let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
            socket
                .connect("192.0.2.1:9")
                .expect("this test needs a network interface");
            socket.local_addr().unwrap().ip()
        }

        /// An advertiser away from port 5353, so tests neither hear nor disturb the LAN.
        fn advertiser() -> (MdnsSdAdvertiser, IpAddr, u16) {
            let address = lan_address();
            let port = UdpSocket::bind("0.0.0.0:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let daemon = mdns_sd::ServiceDaemon::new_with_port(port).unwrap();
            let advertiser =
                MdnsSdAdvertiser::with_daemon(daemon, "hap-ip-test".into(), address).unwrap();
            (advertiser, address, port)
        }

        /// A response whose only record is an NSEC that ends before its type bitmap.
        fn cut_short_nsec() -> Vec<u8> {
            let name = b"\x04HAA1\x05local\x00";
            let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
            packet.extend_from_slice(name);
            packet.extend_from_slice(&[0, 47, 0, 1, 0, 0, 0, 120]);
            packet.extend_from_slice(&(name.len() as u16).to_be_bytes());
            packet.extend_from_slice(name);
            packet
        }

        #[tokio::test]
        async fn a_cut_short_packet_does_not_stop_the_advertisement() {
            let (advertiser, address, port) = advertiser();
            let record = HapServiceRecord::bridge("Cut Short", 51826, "AA:BB:CC:DD:EE:FF");
            advertiser.advertise(&record).await.unwrap();

            // Only the advertiser's socket exists yet, so it is the one that receives this.
            let sender = UdpSocket::bind((address, 0)).unwrap();
            for _ in 0..3 {
                sender.send_to(&cut_short_nsec(), (address, port)).unwrap();
            }
            tokio::time::timeout(STATUS_INTERVAL * 3, advertiser.stopped())
                .await
                .expect_err("the packet stopped the advertiser");

            let browser = mdns_sd::ServiceDaemon::new_with_port(port).unwrap();
            let found = browser.browse("_hap._tcp.local.").unwrap();
            tokio::time::timeout(Duration::from_secs(20), async {
                while !matches!(
                    found.recv_async().await.unwrap(),
                    mdns_sd::ServiceEvent::ServiceResolved(info)
                        if info.get_fullname() == "Cut Short._hap._tcp.local."
                ) {}
            })
            .await
            .expect("the service is still announced");
        }

        #[tokio::test]
        async fn stopped_resolves_when_the_daemon_ends() {
            let (advertiser, ..) = advertiser();
            let stopped = advertiser.stopped();
            tokio::pin!(stopped);
            tokio::time::timeout(Duration::from_millis(500), &mut stopped)
                .await
                .expect_err("a running daemon has not stopped");
            advertiser.daemon.shutdown().unwrap();
            tokio::time::timeout(STATUS_INTERVAL * 3, stopped)
                .await
                .expect("the daemon ended");
            // Asking after the fact answers too.
            tokio::time::timeout(Duration::from_secs(5), advertiser.stopped())
                .await
                .expect("the daemon is still ended");
        }
    }
}
