//! A source-independent Matter contact bridge for the bench, presented through
//! the shared matter-bridge crate. The caller owns the state directory
//! exclusively for the entire session.
#![recursion_limit = "256"]
use anyhow::{Result, ensure};
use matter_bridge::{
    AttributePath, EndpointFeatures, Instance, Kind, Platform, Sample, Samples, Technology,
};
use rs_matter::{
    basic_info::BasicInfoConfig, dm::devices::test::TEST_DEV_DET, persist::KvBlobStore,
    stack::eth::EthernetDriver,
};
use sensor_state::ContactState;
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::watch;
#[cfg(not(target_os = "espidf"))]
use {sensor_state::Contacts, std::path::Path};

pub fn boolean_state(state: ContactState) -> bool {
    state == ContactState::Closed
}

// Endpoint 0 is the node and endpoint 1 is the aggregator. The input ID range
// is validated once in serve(), and previously paired endpoint IDs stay stable.
fn endpoint(source_id: u16) -> u16 {
    source_id + 1
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detector {
    Contact,
    Leak,
    Pir,
}
pub type Readings = BTreeMap<u16, (Detector, Option<bool>)>;

impl Detector {
    fn kind(self) -> Kind {
        match self {
            Detector::Contact => Kind::Contact,
            Detector::Leak => Kind::WaterLeak,
            Detector::Pir => Kind::Occupancy(Technology::Pir),
        }
    }
    /// The one attribute that carries this detector's reading.
    fn path(self, ep: u16) -> AttributePath {
        match self {
            // Occupancy
            Detector::Pir => (ep, 0x0406, 0x0000),
            // BooleanState StateValue
            Detector::Contact | Detector::Leak => (ep, 0x0045, 0x0000),
        }
    }
}

/// Liveness follows the panel, not a timeout; this only bounds internal arithmetic.
const FRESHNESS: Duration = Duration::from_secs(3600);

/// Projects zone readings onto the shared bridge's samples. The zone set and
/// each zone's detector are fixed by the first readings, as paired endpoint
/// IDs must stay stable; later zones are ignored until the next serve.
struct Projection {
    zones: BTreeMap<u16, (Detector, Option<bool>)>,
}
impl Projection {
    #[inline(never)]
    fn new(initial: &Readings) -> (Self, Samples) {
        let mut samples = Samples::new();
        for &id in initial.keys() {
            samples.set_source_driven(endpoint(id));
        }
        let mut projection = Self {
            zones: initial
                .iter()
                .map(|(&id, &(kind, _))| (id, (kind, None)))
                .collect(),
        };
        projection.update(initial, &mut samples);
        (projection, samples)
    }
    /// Apply new readings; true when anything a controller sees changed. A zone
    /// that becomes unknown is unreachable and keeps its last reading; one never
    /// known reads false (open, no leak, unoccupied).
    fn update(&mut self, latest: &Readings, samples: &mut Samples) -> bool {
        let mut changed = false;
        for (&id, (kind, old)) in &mut self.zones {
            let next = latest.get(&id).and_then(|e| e.1);
            if next == *old {
                continue;
            }
            *old = next;
            changed = true;
            let ep = endpoint(id);
            match next {
                Some(value) => {
                    samples.insert(
                        kind.path(ep),
                        Sample {
                            value: Some(i64::from(value)),
                            received: std::time::Instant::now(),
                        },
                    );
                }
                None => samples.mark_unknown(ep),
            }
        }
        changed
    }
}

pub struct Commissioning<'a> {
    pub instance: &'a str,
    pub passcode: u32,
    pub discriminator: u16,
    pub port: u16,
}
/// Serve the initial endpoint set, keeping endpoint IDs stable on every fabric.
#[cfg(not(target_os = "espidf"))]
pub async fn serve(
    dir: &Path,
    c: Commissioning<'_>,
    mut input: watch::Receiver<Contacts>,
) -> Result<()> {
    fn convert(c: &Contacts) -> Readings {
        c.iter()
            .map(|(&id, v)| (id, (Detector::Contact, v.map(boolean_state))))
            .collect()
    }
    let (tx, rx) = watch::channel(convert(&input.borrow_and_update()));
    let forward = async {
        loop {
            input.changed().await?;
            tx.send_replace(convert(&input.borrow_and_update()));
        }
    };
    tokio::select! {r=forward=>r,r=serve_sensors(dir,c,rx)=>r}
}
#[cfg(not(target_os = "espidf"))]
pub async fn serve_sensors(
    dir: &Path,
    c: Commissioning<'_>,
    input: watch::Receiver<Readings>,
) -> Result<()> {
    serve_sensors_on(dir, c, input, None).await
}

/// Like [`serve_sensors`], restricted to one named interface on a multi-homed host.
/// Without it rs-matter advertises on whichever interface ranks best, which can be
/// the private panel link.
#[cfg(not(target_os = "espidf"))]
pub async fn serve_sensors_on(
    dir: &Path,
    c: Commissioning<'_>,
    input: watch::Receiver<Readings>,
    interface: Option<&str>,
) -> Result<()> {
    validate(&c, &input.borrow())?;
    let storage = dir.join("fabrics");
    std::fs::create_dir_all(&storage)?;
    serve_on(
        c,
        input,
        rs_matter::persist::DirKvBlobStore::new(storage),
        matter_bridge_host::std_network(interface),
    )
    .await
}

#[inline(never)]
fn validate(c: &Commissioning<'_>, initial: &Readings) -> Result<()> {
    ensure!(
        c.instance.len() == 24 && c.instance.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 24 hex digits for instance identity"
    );
    ensure!(
        c.port > 0
            && c.discriminator < 4096
            && (1..=99999998).contains(&c.passcode)
            && c.passcode % 11111111 != 0
            && !matches!(c.passcode, 12345678 | 87654321),
        "invalid Matter setup parameters"
    );
    ensure!(
        !initial.is_empty() && initial.keys().all(|ep| (1..=0xfffd).contains(ep)),
        "invalid contact IDs"
    );
    Ok(())
}

/// How every zone endpoint is presented: the identity and clusters this bridge
/// has always had, kept so paired controllers see no change.
#[inline(never)]
fn features(instance: &str, initial: &Readings) -> EndpointFeatures {
    let endpoints: Vec<u16> = initial.keys().copied().map(endpoint).collect();
    EndpointFeatures {
        unique_ids: endpoints
            .iter()
            .map(|&ep| (ep, format!("{instance}-{ep:04x}")))
            .collect(),
        minimal_basic: endpoints.iter().copied().collect(),
        local_identify: endpoints.iter().copied().collect(),
        false_when_unknown: endpoints.iter().copied().collect(),
        ..Default::default()
    }
}

/// Run the same sensor endpoints on a platform-supplied network and fabric store.
pub async fn serve_on(
    c: Commissioning<'_>,
    input: watch::Receiver<Readings>,
    kv: impl KvBlobStore,
    network: impl EthernetDriver,
) -> Result<()> {
    // A trait object keeps this bridge's poll frames out of the caller's: the
    // appliance runs everything on one task with a 32 KB stack.
    boxed(move || serve_zones(c, input, kv, network)).await
}

/// Builds the future in this short-lived frame and moves it to the heap, so
/// no long-lived poll frame reserves space for it.
#[inline(never)]
fn boxed<'a, F: Future + 'a>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn Future<Output = F::Output> + 'a>> {
    Box::pin(make())
}

async fn serve_zones(
    c: Commissioning<'_>,
    mut input: watch::Receiver<Readings>,
    kv: impl KvBlobStore,
    network: impl EthernetDriver,
) -> Result<()> {
    let initial = input.borrow_and_update().clone();
    validate(&c, &initial)?;
    let kinds = initial
        .iter()
        .map(|(&id, &(kind, _))| (endpoint(id), kind.kind()))
        .collect();
    let features = features(c.instance, &initial);
    let (mut projection, samples) = Projection::new(&initial);
    let (samples_tx, samples_rx) = watch::channel(samples);
    // Zones have no switches and accept no device commands.
    let (_gestures, gestures) = tokio::sync::mpsc::channel(1);
    let (requests, _unused) = tokio::sync::mpsc::channel(1);
    let info = BasicInfoConfig {
        product_name: "Local Contact Bridge",
        device_name: "Local Contact Bridge",
        serial_no: c.instance,
        ..TEST_DEV_DET
    };
    let settings = Instance {
        instance_id: c.instance,
        passcode: c.passcode,
        discriminator: c.discriminator,
        matter_port: c.port,
        freshness: FRESHNESS,
        bridge_name: "Local Contact Bridge",
    };
    let platform = Platform {
        store: kv,
        storage_failed: None,
        network,
        basic_info: Some(&info),
        // This bridge has never bumped ConfigurationVersion; adopting the
        // composition record is a separate, qualified change.
        composition: None,
        // Zones are fixed by the panel's configuration.
        updates: None,
    };
    let forward = async {
        loop {
            input.changed().await?;
            let latest = input.borrow_and_update();
            samples_tx.send_if_modified(|samples| projection.update(&latest, samples));
        }
    };
    tokio::select! {
        r = forward => r,
        r = matter_bridge::serve_on(
            settings, platform, &kinds, &features, samples_rx, gestures, requests,
        ) => r,
    }
}

#[cfg(test)]
mod tests {
    //! Behaviour the shared Matter crate must keep for this bridge. These pin
    //! today's semantics before the Matter layer moves; changing one is a
    //! deliberate, reviewed decision, not a side effect of the move.
    use super::*;
    use std::time::Instant;

    fn reading(samples: &Samples, path: AttributePath) -> Option<i64> {
        samples.get(&path).and_then(|s| s.value)
    }

    #[test]
    fn zone_ids_map_to_endpoints_after_the_aggregator() {
        assert_eq!(endpoint(1), 2);
        assert_eq!(endpoint(5), 6);
        assert_eq!(endpoint(0xfffd), 0xfffe);
    }

    #[test]
    fn contact_closed_is_boolean_state_true() {
        assert!(boolean_state(ContactState::Closed));
        assert!(!boolean_state(ContactState::Open));
    }

    #[test]
    fn unknown_zone_reads_last_value_then_false() {
        // Zone 1 never reported: no reading at all, which the bridge presents
        // as false (open / no leak / unoccupied) and unreachable.
        // Zone 5 reported true and is now unknown: keeps true, unreachable.
        let now = Instant::now();
        let (mut p, mut s) = Projection::new(&Readings::from([
            (1, (Detector::Contact, None)),
            (5, (Detector::Leak, Some(true))),
        ]));
        assert_eq!(reading(&s, (2, 0x45, 0)), None);
        assert!(!s.reachable(2, now, FRESHNESS));
        assert!(s.reachable(6, now, FRESHNESS));
        assert!(p.update(
            &Readings::from([(1, (Detector::Contact, None)), (5, (Detector::Leak, None))]),
            &mut s
        ));
        assert_eq!(reading(&s, (6, 0x45, 0)), Some(1));
        assert!(!s.reachable(6, now, FRESHNESS));
        // Endpoints outside the zone range are not bridged.
        assert!(!s.reachable(0, now, FRESHNESS) && !s.reachable(1, now, FRESHNESS));
        let features = features(
            "0123456789abcdef01234567",
            &Readings::from([(1, (Detector::Contact, None))]),
        );
        assert!(features.false_when_unknown.contains(&2));
    }

    #[test]
    fn current_reading_wins_over_last_known() {
        let (mut p, mut s) = Projection::new(&Readings::from([(3, (Detector::Pir, Some(true)))]));
        assert!(p.update(&Readings::from([(3, (Detector::Pir, None))]), &mut s));
        assert!(p.update(&Readings::from([(3, (Detector::Pir, Some(false)))]), &mut s));
        assert_eq!(reading(&s, (4, 0x406, 0)), Some(0));
        assert!(s.reachable(4, Instant::now(), FRESHNESS));
        assert!(
            !p.update(&Readings::from([(3, (Detector::Pir, Some(false)))]), &mut s),
            "no change, no report"
        );
    }

    #[test]
    fn zones_keep_their_identity_and_presentation() {
        let initial = Readings::from([
            (1, (Detector::Contact, None)),
            (0x10, (Detector::Pir, None)),
        ]);
        let f = features("0123456789abcdef01234567", &initial);
        assert_eq!(f.unique_ids[&2], "0123456789abcdef01234567-0002");
        assert_eq!(f.unique_ids[&0x11], "0123456789abcdef01234567-0011");
        for set in [&f.minimal_basic, &f.local_identify, &f.false_when_unknown] {
            assert_eq!(set.iter().copied().collect::<Vec<_>>(), [2, 0x11]);
        }
        assert_eq!(Detector::Leak.kind(), Kind::WaterLeak);
        assert_eq!(Detector::Pir.kind(), Kind::Occupancy(Technology::Pir));
        // Zones added after serving starts wait for the next serve.
        let (mut p, mut s) = Projection::new(&initial);
        assert!(!p.update(
            &Readings::from([(2, (Detector::Contact, Some(true)))]),
            &mut s
        ));
    }

    #[cfg(not(target_os = "espidf"))]
    fn rejected(c: Commissioning<'_>, readings: Readings) -> String {
        let dir = std::env::temp_dir().join(format!(
            "matter-contacts-reject-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let (_tx, rx) = watch::channel(readings);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(serve_sensors(&dir, c, rx))
            .expect_err("invalid setup must be rejected before serving");
        let _ = std::fs::remove_dir_all(&dir);
        error.to_string()
    }

    #[cfg(not(target_os = "espidf"))]
    #[test]
    fn invalid_setup_is_rejected_before_serving() {
        let one = || Readings::from([(1, (Detector::Contact, Some(true)))]);
        let good = "0123456789abcdef01234567";
        let c = |instance, passcode, discriminator, port| Commissioning {
            instance,
            passcode,
            discriminator,
            port,
        };
        // Instance identity is exactly 24 hex digits.
        for instance in [
            "0123456789abcdef0123456",
            "0123456789abcdef012345678",
            "0123456789abcdef0123456g",
        ] {
            assert!(rejected(c(instance, 20202021, 1, 5540), one()).contains("24 hex digits"));
        }
        // Setup codes: range, repeated digits and the two sequences.
        for passcode in [
            0, 99999999, 100000000, 11111111, 33333333, 12345678, 87654321,
        ] {
            assert!(rejected(c(good, passcode, 1, 5540), one()).contains("setup parameters"));
        }
        assert!(rejected(c(good, 20202021, 4096, 5540), one()).contains("setup parameters"));
        assert!(rejected(c(good, 20202021, 1, 0), one()).contains("setup parameters"));
        // Zones: at least one, IDs 1..=0xfffd.
        assert!(rejected(c(good, 20202021, 1, 5540), Readings::new()).contains("contact IDs"));
        for id in [0, 0xfffe] {
            let zones = Readings::from([(id, (Detector::Contact, None))]);
            assert!(rejected(c(good, 20202021, 1, 5540), zones).contains("contact IDs"));
        }
    }

    #[cfg(not(target_os = "espidf"))]
    #[test]
    fn interface_pinning_hides_other_interfaces() {
        use rs_matter::dm::clusters::gen_diag::{InterfaceTypeEnum, NetifDiag, NetifInfo};
        use rs_matter::error::Error;
        struct Two;
        impl NetifDiag for Two {
            fn netifs(
                &self,
                f: &mut dyn FnMut(&NetifInfo) -> Result<(), Error>,
            ) -> Result<(), Error> {
                for name in ["lan", "panel"] {
                    f(&NetifInfo {
                        name,
                        operational: true,
                        offprem_svc_reachable_ipv4: None,
                        offprem_svc_reachable_ipv6: None,
                        hw_addr: &[0; 8],
                        ipv4_addrs: &[],
                        ipv6_addrs: &[],
                        netif_type: InterfaceTypeEnum::Ethernet,
                        netif_index: 0,
                    })?;
                }
                Ok(())
            }
        }
        let seen = |name: Option<&str>| {
            let mut names = Vec::new();
            matter_bridge_host::OnlyNetif::new(Two, name)
                .netifs(&mut |n| {
                    names.push(n.name.to_owned());
                    Ok(())
                })
                .unwrap();
            names
        };
        assert_eq!(seen(None), ["lan", "panel"]);
        assert_eq!(seen(Some("lan")), ["lan"]);
        assert!(seen(Some("absent")).is_empty());
    }
}
