//! Discovery-driven supervision shared by the ESP32 appliance and the Linux service.
//!
//! The panel's own inventory decides which zones exist. Installer edits and the
//! published projection live in a [`Catalogue`] that each platform persists in its own
//! way (NVS on the appliance, a private file on Linux). A topology change restarts the
//! HomeKit endpoints with the new accessory database; the panel session is handed over
//! across the restart so the panel never sees a reconnect for a presentation change.
use crate::{
    catalogue::Catalogue,
    homekit::{HomeKit, HomeKitConfig, PartialSet},
    relay::CloudRelay,
    zones::{SensorKind, ZoneConfig, Zones},
};
use anyhow::Result;
use risco_local::{Observation, ReconnectDelay, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, ToSocketAddrs},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Deserialize)]
pub struct Panel {
    pub host: String,
    pub port: u16,
    pub pin: String,
    pub serial: String,
}
#[derive(Clone, Deserialize)]
pub struct MatterSetup {
    pub passcode: u32,
    pub discriminator: u16,
}
#[derive(Clone, Deserialize)]
pub struct AppleHome {
    pub enabled: bool,
    #[serde(default)]
    pub setup_code: String,
    pub allow_control: bool,
}
/// A second Ethernet port wired straight to the panel's IP module, so the panel needs no
/// place on the home LAN. The bridge never routes between the ports: it talks to the
/// panel itself and, if asked, carries the panel's Risco Cloud connection with a relay.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PanelPort {
    pub enabled: bool,
    /// The bridge's own address on the panel link. The panel's address is `panel.host`.
    pub address: Ipv4Addr,
    pub prefix: u8,
    #[serde(default)]
    pub cloud_relay: bool,
    #[serde(default = "risco_cloud_host")]
    pub cloud_host: String,
    #[serde(default = "risco_cloud_port")]
    pub cloud_port: u16,
}
fn risco_cloud_host() -> String {
    "riscocloud.com".into()
}
fn risco_cloud_port() -> u16 {
    33000
}
impl PanelPort {
    /// Check the panel sits on the link, then describe the cloud relay if one is wanted.
    pub fn relay(&self, panel: &Panel) -> Result<Option<CloudRelay>> {
        anyhow::ensure!(
            (8..=30).contains(&self.prefix),
            "panel port prefix must be 8 to 30"
        );
        let peer: Ipv4Addr = panel.host.parse().map_err(|_| {
            anyhow::anyhow!("with a panel port, the panel host must be an IPv4 address")
        })?;
        let mask = u32::MAX << (32 - self.prefix);
        let (ours, theirs) = (u32::from(self.address), u32::from(peer));
        let host = |a: u32| a & !mask != 0 && a & !mask != !mask;
        anyhow::ensure!(
            ours & mask == theirs & mask && ours != theirs && host(ours) && host(theirs),
            "the panel and the bridge need different host addresses on the panel link"
        );
        Ok(self.cloud_relay.then(|| CloudRelay {
            upstream_host: self.cloud_host.clone(),
            upstream_port: self.cloud_port,
            ..CloudRelay::risco_cloud(peer.into())
        }))
    }
}

/// One bridge instance. The appliance reads it from its USB-provisioned partition.
#[derive(Clone, Deserialize)]
pub struct Profile {
    #[serde(skip)]
    pub generation: u32,
    pub apple_home: Option<AppleHome>,
    pub matter: Option<MatterSetup>,
    pub panel: Panel,
    /// Installer assignments for zones the panel type cannot classify by itself.
    pub zones: BTreeMap<u16, ZoneConfig>,
    pub partition: u16,
    pub active: bool,
    pub allow_control: bool,
    pub instance: String,
    #[serde(default)]
    pub homekit_code: String,
    pub configuration_number: u16,
    #[serde(default)]
    pub panel_port: Option<PanelPort>,
}
impl Profile {
    pub fn apple(&self) -> Option<&AppleHome> {
        self.apple_home.as_ref().filter(|a| a.enabled)
    }
    pub fn panel_port(&self) -> Option<&PanelPort> {
        self.panel_port.as_ref().filter(|p| p.enabled)
    }
}

/// Where a platform keeps the catalogue between restarts.
pub trait CatalogueStore {
    fn save(&mut self, next: &Catalogue) -> Result<()>;
}
pub struct Store {
    pub catalogue: Catalogue,
    backend: Box<dyn CatalogueStore>,
}
impl Store {
    pub fn new(catalogue: Catalogue, backend: Box<dyn CatalogueStore>) -> Self {
        Self { catalogue, backend }
    }
    pub fn commit(&mut self, next: Catalogue) -> Result<()> {
        self.backend.save(&next)?;
        self.catalogue = next;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetStatus {
    NoSession,
    LoggedOut,
    Failed,
}
/// Ask the supervisor to log out of the panel, e.g. before a firmware flash or shutdown.
pub type ResetRequest = oneshot::Sender<ResetStatus>;

async fn allow_reset(reply: ResetRequest, status: ResetStatus) {
    // The requester restarts or stops us after this reply. Resume service if it does not.
    if reply.send(status).is_ok() && status != ResetStatus::Failed {
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// The settings of a second endpoint for direct pairing with Apple Home.
pub fn apple_endpoint(primary: &HomeKitConfig, apple: &AppleHome, instance: &str) -> HomeKitConfig {
    let mut native = primary.clone();
    native.name = format!("Risco Apple {}", &instance[..6]);
    native.bind.set_port(primary.bind.port().wrapping_add(1));
    native.allow_partition_control = apple.allow_control;
    native
}

/// What differs between the appliance and the Linux service.
#[async_trait::async_trait(?Send)]
pub trait Platform {
    /// Start every HomeKit endpoint for this projection. Errors on the primary are fatal.
    async fn endpoints(&self, config: &HomeKitConfig, zones: &Zones) -> Result<Vec<HomeKit>>;
    /// Serve Matter until it fails. The supervisor restarts it after 30 s.
    async fn matter(&self, readings: watch::Receiver<matter_contacts::Readings>) -> Result<()>;
}

#[allow(clippy::too_many_arguments)]
async fn run_panel(
    endpoints: &[HomeKit],
    profile: &Profile,
    zones: &mut Zones,
    readings: &watch::Sender<matter_contacts::Readings>,
    store: &RefCell<Store>,
    topology: &mut watch::Receiver<u16>,
    resets: &mut mpsc::Receiver<ResetRequest>,
    mut connected: Option<Session>,
) -> Result<Option<Session>> {
    if !profile.active {
        tokio::select! {
            change = topology.changed() => change?,
            Some(reply) = resets.recv() => allow_reset(reply, ResetStatus::NoSession).await,
        }
        return Ok(None);
    }
    let mut retry = ReconnectDelay::default();
    loop {
        let mut reset = None;
        let result: Result<Option<Session>, io::Error> = async {
            let mut session = if let Some(session) = connected.take() {
                session
            } else {
                let addr = (profile.panel.host.as_str(), profile.panel.port)
                    .to_socket_addrs()?
                    .next()
                    .ok_or(io::ErrorKind::AddrNotAvailable)?;
                let mut session =
                    Session::connect(addr, &profile.panel.serial, &profile.panel.pin).await?;
                let inventory = session.discover(&Default::default(), |_| Ok(())).await?;
                let mut state = store.borrow_mut();
                if let Some(next) = state.catalogue.reconcile(
                    inventory,
                    profile.partition,
                    &profile.zones,
                    profile.configuration_number,
                ) {
                    let changed = next.number != state.catalogue.number;
                    state.commit(next).map_err(io::Error::other)?;
                    if changed {
                        return Ok(Some(session));
                    }
                }
                session
            };
            let (tx, mut rx) = mpsc::channel(1);
            let handoff = session
                .monitor_until(
                    &zones.monitored_ids(),
                    Some(profile.partition),
                    &mut rx,
                    true,
                    async {
                        tokio::select! {
                            _ = topology.changed() => (),
                            Some(reply) = resets.recv() => reset = Some(reply),
                        }
                    },
                    |obs| {
                        for hap in endpoints {
                            hap.diagnostic_observation(obs);
                            if let Observation::Partition(status) = obs {
                                hap.partition(Some(status), Some(&tx));
                            }
                        }
                        if let Some(id) = zones.update(obs) {
                            for hap in endpoints {
                                hap.zone(id, zones);
                            }
                            readings.send_if_modified(|v| zones.update_matter(id, v));
                        }
                        Ok(())
                    },
                )
                .await;
            if session.snapshot_complete() {
                retry.connected();
            }
            if handoff? && reset.is_none() {
                return Ok(Some(session));
            }
            session.disconnect().await?;
            Ok(None)
        }
        .await;
        if let Ok(Some(session)) = result {
            return Ok(Some(session));
        }
        for hap in endpoints {
            hap.partition(None, None);
            hap.diagnostics_offline(zones);
        }
        zones.offline();
        for id in zones.ids() {
            for hap in endpoints {
                hap.zone(id, zones);
            }
            readings.send_if_modified(|v| zones.update_matter(id, v));
        }
        if let Some(reply) = reset {
            let status = if result.is_ok() {
                ResetStatus::LoggedOut
            } else {
                ResetStatus::Failed
            };
            allow_reset(reply, status).await;
        }
        if let Err(err) = result {
            println!("Panel session ended: {:?}", err.kind());
            // A refused code or unsupported panel needs an installer, not a retry storm.
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ) {
                loop {
                    tokio::select! {
                        change = topology.changed() => { change?; return Ok(None); }
                        Some(reply) = resets.recv() => allow_reset(reply, ResetStatus::NoSession).await,
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(retry.next_delay()) => (),
            change = topology.changed() => { change?; return Ok(None); }
            Some(reply) = resets.recv() => allow_reset(reply, ResetStatus::NoSession).await,
        }
    }
}

/// Run the bridge until a fatal error. `base` carries the platform's names and bind address.
pub async fn supervise(
    profile: &Profile,
    mut base: HomeKitConfig,
    store: &RefCell<Store>,
    changed: &mut watch::Receiver<u16>,
    resets: &mut mpsc::Receiver<ResetRequest>,
    platform: &impl Platform,
) -> Result<()> {
    base.partition_id = profile.partition;
    base.allow_partition_control = profile.allow_control;
    let mut connected = None;
    loop {
        changed.borrow_and_update();
        let mut zones = {
            let state = store.borrow();
            let mut zones = Zones::new(Default::default(), state.catalogue.published.clone())?;
            zones.set_status_zones(state.catalogue.status_zones(profile.partition));
            base.bypass_switches = state.catalogue.bypass_switches().clone();
            base.configuration_number = state.catalogue.number;
            base.partial_set = state.catalogue.partial_set(profile.partition);
            zones
        };
        let endpoints = platform.endpoints(&base, &zones).await?;
        println!(
            "Risco HomeKit ready; zones={} panel_active={}",
            zones.ids().len(),
            profile.active
        );
        let (tx, rx) = watch::channel(zones.matter_sensors());
        connected = {
            let panel = run_panel(
                &endpoints,
                profile,
                &mut zones,
                &tx,
                store,
                changed,
                resets,
                connected.take(),
            );
            let matter = async {
                if profile.matter.is_none() || rx.borrow().is_empty() {
                    return std::future::pending().await;
                }
                // Panel service continues meanwhile; restart Matter after any failure.
                loop {
                    let result = platform.matter(rx.clone()).await;
                    println!(
                        "Matter sensor service stopped: {:?}; restarting in 30 s",
                        result.err()
                    );
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            };
            tokio::pin!(panel);
            let matter = Box::pin(matter);
            tokio::select! {
                result = &mut panel => result?,
                _ = matter => unreachable!("the Matter service restarts itself"),
            }
        };
        for hap in endpoints {
            // A slow drain or mDNS retraction must not stop the bridge.
            if let Err(err) = hap.server.shutdown().await {
                println!("HomeKit endpoint shutdown: {err}");
            }
        }
    }
}

/// Zone management requests, shared by the appliance's USB console and the Linux socket.
/// Each arrives as one line `RZ1 [token, {"op": ...}]` and is answered as `RZ1 [token, reply]`.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Partition,
    PrepareReset,
    ProfileStatus,
    PanelTransport,
    ExposeBypass {
        generation: u64,
        id: u16,
        enabled: bool,
    },
    SetPartial {
        partition: u16,
        expected: PartialSet,
        value: PartialSet,
    },
    List {
        after: u16,
    },
    Review {
        generation: u64,
        id: u16,
        #[serde(deserialize_with = "Option::deserialize")]
        kind: Option<SensorKind>,
    },
}
pub type Request = (Operation, oneshot::Sender<Value>);

/// Parse one management line. Anything else on the channel (boot logs, echoes) is ignored.
pub fn parse_request(line: &[u8]) -> Option<(u32, Operation)> {
    serde_json::from_slice(line.strip_prefix(b"RZ1 ")?).ok()
}
pub fn format_reply(token: u32, value: &Value) -> String {
    format!("RZ1 {}", json!([token, value]))
}

pub async fn manage(
    store: &RefCell<Store>,
    profile: &Profile,
    topology: watch::Sender<u16>,
    resets: mpsc::Sender<ResetRequest>,
    mut requests: mpsc::Receiver<Request>,
    transport: impl Fn() -> Option<Value>,
) {
    while let Some((op, reply)) = requests.recv().await {
        if matches!(op, Operation::PrepareReset) {
            let (tx, rx) = oneshot::channel();
            let status = if resets.try_send(tx).is_ok() {
                tokio::time::timeout(Duration::from_secs(25), rx)
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            let ready = matches!(
                status,
                Some(ResetStatus::LoggedOut | ResetStatus::NoSession)
            );
            let _ = reply.send(json!({"ready":ready,"panel_session":status}));
            continue;
        }
        let mut store = store.borrow_mut();
        let edit = match op {
            Operation::PanelTransport => {
                let _ = reply.send(transport().unwrap_or_else(|| json!({"error":"Not traced"})));
                continue;
            }
            Operation::ProfileStatus => {
                let apple = profile.apple();
                let _ = reply.send(json!({"generation":profile.generation,"zones":profile.zones.len(),
                    "active":profile.active,"control":profile.allow_control,"matter":profile.matter.is_some(),
                    "apple_enabled":apple.is_some(),"apple_control":apple.is_some_and(|a| a.allow_control),
                    "panel_port":profile.panel_port().is_some(),
                    "cloud_relay":profile.panel_port().is_some_and(|p| p.cloud_relay)}));
                continue;
            }
            Operation::PrepareReset => unreachable!(),
            Operation::Partition => {
                let _ = reply.send(json!({"prepare_reset":true,"partition":profile.partition,
                    "partial_set":store.catalogue.partial_set(profile.partition)}));
                continue;
            }
            Operation::List { after } => {
                let _ = reply.send(store.catalogue.page(after, profile.partition));
                continue;
            }
            Operation::SetPartial {
                partition,
                expected,
                value,
            } if partition == profile.partition => {
                store.catalogue.set_partial(partition, expected, value)
            }
            Operation::SetPartial { .. } => Err("Outside the selected partition"),
            Operation::ExposeBypass {
                generation,
                id,
                enabled,
            } => store
                .catalogue
                .expose_bypass(generation, profile.partition, id, enabled),
            Operation::Review {
                generation,
                id,
                kind,
            } => store
                .catalogue
                .review(generation, id, kind, profile.partition, &profile.zones),
        };
        let value = match edit {
            Ok(Some(next)) => {
                let changed = next.number != store.catalogue.number;
                if store.commit(next).is_err() {
                    json!({"error":"Could not persist setting"})
                } else {
                    if changed {
                        topology.send_replace(store.catalogue.number);
                    }
                    json!({"saved":true})
                }
            }
            Ok(None) => json!({"saved":true}),
            Err(e) => json!({"error":e}),
        };
        let _ = reply.send(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_replies_round_trip() {
        let (token, op) = parse_request(br#"RZ1 [7,{"op":"list","after":0}]"#).unwrap();
        assert_eq!(token, 7);
        assert!(matches!(op, Operation::List { after: 0 }));
        assert!(parse_request(b"I (104) boot: noise").is_none());
        assert!(parse_request(br#"RZ1 [7,{"op":"list","after":0,"x":1}]"#).is_none());
        assert_eq!(
            format_reply(7, &json!({"saved":true})),
            r#"RZ1 [7,{"saved":true}]"#
        );
    }

    #[test]
    fn apple_endpoint_uses_next_port_and_own_control() {
        let primary: HomeKitConfig = serde_json::from_value(json!({
            "name":"Risco","bind":"[::]:51826","partition_id":1,"partition_name":"House",
            "allow_partition_control":true
        }))
        .unwrap();
        let apple = AppleHome {
            enabled: true,
            setup_code: String::new(),
            allow_control: false,
        };
        let native = apple_endpoint(&primary, &apple, "0123456789abcdef01234567");
        assert_eq!(native.bind.port(), 51827);
        assert_eq!(native.name, "Risco Apple 012345");
        assert!(!native.allow_partition_control);
    }

    #[test]
    fn panel_port_checks_the_link_and_defaults_to_risco_cloud() {
        let panel = |host: &str| Panel {
            host: host.into(),
            port: 1000,
            pin: String::new(),
            serial: String::new(),
        };
        let port: PanelPort = serde_json::from_value(json!({
            "enabled":true,"address":"192.168.250.1","prefix":30,"cloud_relay":true
        }))
        .unwrap();
        let relay = port.relay(&panel("192.168.250.2")).unwrap().unwrap();
        assert_eq!(
            relay.panel,
            "192.168.250.2".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            (relay.upstream_host.as_str(), relay.upstream_port),
            ("riscocloud.com", 33000)
        );
        for wrong in [
            "192.168.250.1",
            "192.168.250.3",
            "192.168.1.20",
            "panel.local",
        ] {
            assert!(
                port.relay(&panel(wrong)).is_err(),
                "{wrong} must be refused"
            );
        }
        let quiet = PanelPort {
            cloud_relay: false,
            ..port
        };
        assert!(quiet.relay(&panel("192.168.250.2")).unwrap().is_none());
    }

    struct Memory(std::rc::Rc<RefCell<Vec<u16>>>);
    impl CatalogueStore for Memory {
        fn save(&mut self, next: &Catalogue) -> Result<()> {
            self.0.borrow_mut().push(next.number);
            Ok(())
        }
    }

    #[tokio::test]
    async fn partial_set_edit_persists_and_bumps_topology() {
        let saved = std::rc::Rc::new(RefCell::new(vec![]));
        let store = RefCell::new(Store::new(
            Catalogue::seed(&BTreeMap::new(), 3),
            Box::new(Memory(saved.clone())),
        ));
        let profile: Profile = serde_json::from_value(json!({
            "apple_home":null,"matter":null,
            "panel":{"host":"127.0.0.1","port":1000,"pin":"5678","serial":"x"},
            "zones":{},"partition":1,"active":false,"allow_control":false,
            "instance":"0123456789abcdef01234567","configuration_number":3
        }))
        .unwrap();
        let (topology, mut changed) = watch::channel(3);
        let (resets, _keep) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(1);
        let manager = manage(&store, &profile, topology, resets, rx, || None);
        let client = async {
            let (reply, done) = oneshot::channel();
            tx.send((
                Operation::SetPartial {
                    partition: 1,
                    expected: PartialSet::Stay,
                    value: PartialSet::Night,
                },
                reply,
            ))
            .await
            .unwrap();
            let value = done.await.unwrap();
            drop(tx);
            value
        };
        let ((), value) = tokio::join!(manager, client);
        assert_eq!(value, json!({"saved":true}));
        assert_eq!(*saved.borrow(), vec![4]);
        // The manager has finished and dropped its sender; the last value remains.
        assert_eq!(*changed.borrow_and_update(), 4);
        assert_eq!(store.borrow().catalogue.partial_set(1), PartialSet::Night);
    }
}
