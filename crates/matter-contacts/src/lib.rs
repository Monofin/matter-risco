//! A source-independent Matter contact bridge for the bench.
//! The caller owns the state directory exclusively for the entire session.
#![recursion_limit = "256"]
mod stable_waker;
use anyhow::{Result, ensure};

use basic::ClusterHandler as _;
use contact::ClusterHandler as _;
use identify::ClusterHandler as _;
use occupancy::ClusterHandler as _;
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_DET};
use rs_matter::dm::{
    WriteContext,
    clusters::{
        decl::occupancy_sensing as occupancy,
        identify::{self, IdentifyHandler},
    },
};
use rs_matter::{
    BasicCommData, DevCommData, clusters,
    crypto::{Crypto, default_crypto},
    devices,
    dm::{
        Async, Cluster, Dataver, EmptyHandler, Endpoint, HandlerContext, InvokeContext, Node,
        ReadContext,
        clusters::{
            decl::{boolean_state as contact, bridged_device_basic_information as basic},
            desc::{self, ClusterHandler as _},
        },
        devices::{
            DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_CONTACT_SENSOR,
            DEV_TYPE_OCCUPANCY_SENSOR, DEV_TYPE_WATER_LEAK_DETECTOR,
        },
        networks::eth::EthNetwork,
    },
    error::{Error, ErrorCode},
    pairing::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef},
    persist::KvBlobStore,
    stack::{MatterStack, eth::EthernetDriver},
    tlv::{TLVBuilderParent, Utf8StrBuilder},
    utils::init::InitMaybeUninit,
    with,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use tokio::sync::watch;
type Stack<'a> = MatterStack<'a, { 512 * 1024 }, EthNetwork<'static>>;
use sensor_state::ContactState;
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
struct View {
    values: RefCell<Readings>,
    // Mandatory attributes stay readable while Reachable is false.
    last_known: RefCell<BTreeMap<u16, bool>>,
    identity: BTreeMap<u16, String>,
    basic_version: Dataver,
    contact_version: Dataver,
}
impl View {
    fn value(&self, endpoint: u16) -> Option<bool> {
        self.values
            .borrow()
            .get(&endpoint.checked_sub(1)?)
            .and_then(|entry| entry.1)
    }
    fn last_known(&self, endpoint: u16) -> bool {
        let Some(id) = endpoint.checked_sub(1) else {
            return false;
        };
        self.value(endpoint)
            .or_else(|| self.last_known.borrow().get(&id).copied())
            .unwrap_or(false)
    }
}
struct Basic(Rc<View>);
impl basic::ClusterHandler for Basic {
    const CLUSTER: Cluster<'static> = basic::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required;basic::AttributeId::UniqueID|basic::AttributeId::Reachable))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.0.basic_version.get()
    }
    fn dataver_changed(&self) {
        self.0.basic_version.changed();
    }
    fn reachable(&self, c: impl ReadContext) -> Result<bool, Error> {
        Ok(self.0.value(c.attr().endpoint_id).is_some())
    }
    fn unique_id<P: TLVBuilderParent>(
        &self,
        c: impl ReadContext,
        b: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        let value = self
            .0
            .identity
            .get(&c.attr().endpoint_id)
            .ok_or(ErrorCode::InvalidState)?;
        Ok(b.set(value)?)
    }
    fn handle_keep_active(
        &self,
        _: impl InvokeContext,
        _: basic::KeepActiveRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}
struct Contact {
    view: Rc<View>,
    input: watch::Receiver<Readings>,
}
impl contact::ClusterHandler for Contact {
    const CLUSTER: Cluster<'static> = contact::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.view.contact_version.get()
    }
    fn dataver_changed(&self) {
        self.view.contact_version.changed();
    }
    fn state_value(&self, c: impl ReadContext) -> Result<bool, Error> {
        Ok(self.view.last_known(c.attr().endpoint_id))
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let mut rx = self.input.clone();
        loop {
            {
                let latest = rx.borrow_and_update();
                let mut prior = self.view.values.borrow_mut();
                for (&id, old) in prior.iter_mut() {
                    let ep = endpoint(id);
                    let next = latest.get(&id).and_then(|e| e.1);
                    if next == old.1 {
                        continue;
                    }
                    if next.is_some() != old.1.is_some() {
                        self.view.basic_version.changed();
                        ctx.notify_attr_changed(
                            ep,
                            Basic::CLUSTER.id,
                            basic::AttributeId::Reachable as _,
                        );
                    }
                    old.1 = next;
                    if let Some(value) = next {
                        self.view.last_known.borrow_mut().insert(id, value);
                    } else {
                        // Reachable changed; the last reading stays as the attribute value.
                        continue;
                    }
                    self.view.contact_version.changed();
                    if old.0 == Detector::Pir {
                        ctx.notify_attr_changed(
                            ep,
                            Occupancy::CLUSTER.id,
                            occupancy::AttributeId::Occupancy as _,
                        );
                    } else {
                        ctx.notify_attr_changed(
                            ep,
                            Self::CLUSTER.id,
                            contact::AttributeId::StateValue as _,
                        );
                    }
                }
            }
            rx.changed().await.map_err(|_| ErrorCode::InvalidState)?;
        }
    }
}
struct Occupancy(Rc<View>);
impl occupancy::ClusterHandler for Occupancy {
    const CLUSTER:Cluster<'static>=occupancy::FULL_CLUSTER.with_features(occupancy::Feature::PASSIVE_INFRARED.bits()).with_attrs(with!(required;occupancy::AttributeId::OccupancySensorType|occupancy::AttributeId::OccupancySensorTypeBitmap)).with_cmds(with!());
    fn dataver(&self) -> u32 {
        self.0.contact_version.get()
    }
    fn dataver_changed(&self) {
        self.0.contact_version.changed();
    }
    fn occupancy(&self, ctx: impl ReadContext) -> Result<occupancy::OccupancyBitmap, Error> {
        Ok(
            if self.0.last_known(ctx.attr().endpoint_id) {
                occupancy::OccupancyBitmap::OCCUPIED
            } else {
                occupancy::OccupancyBitmap::empty()
            },
        )
    }
    fn occupancy_sensor_type(
        &self,
        _: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeEnum, Error> {
        Ok(occupancy::OccupancySensorTypeEnum::PIR)
    }
    fn occupancy_sensor_type_bitmap(
        &self,
        _: impl ReadContext,
    ) -> Result<occupancy::OccupancySensorTypeBitmap, Error> {
        Ok(occupancy::OccupancySensorTypeBitmap::PIR)
    }
}
struct Identification {
    handlers: BTreeMap<u16, IdentifyHandler>,
    version: Dataver,
}
impl Identification {
    fn at(&self, ep: u16) -> Result<&IdentifyHandler, Error> {
        self.handlers.get(&ep).ok_or(ErrorCode::InvalidState.into())
    }
}
impl identify::ClusterHandler for Identification {
    const CLUSTER: Cluster<'static> = IdentifyHandler::<()>::CLUSTER;
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    fn identify_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.at(ctx.attr().endpoint_id)?.identify_time(ctx)
    }
    fn identify_type(&self, ctx: impl ReadContext) -> Result<identify::IdentifyTypeEnum, Error> {
        self.at(ctx.attr().endpoint_id)?.identify_type(ctx)
    }
    fn set_identify_time(&self, ctx: impl WriteContext, v: u16) -> Result<(), Error> {
        self.at(ctx.attr().endpoint_id)?.set_identify_time(ctx, v)
    }
    fn handle_identify(
        &self,
        ctx: impl InvokeContext,
        r: identify::IdentifyRequest<'_>,
    ) -> Result<(), Error> {
        self.at(ctx.cmd().endpoint_id)?.handle_identify(ctx, r)
    }
    fn handle_trigger_effect(
        &self,
        ctx: impl InvokeContext,
        r: identify::TriggerEffectRequest<'_>,
    ) -> Result<(), Error> {
        self.at(ctx.cmd().endpoint_id)?
            .handle_trigger_effect(ctx, r)
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        futures_util::future::try_join_all(self.handlers.values().map(|h| h.run(&ctx))).await?;
        Ok(())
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
    use rs_matter::{
        dm::networks::SysNetifs,
        persist::DirKvBlobStore,
        stack::{eth::PreexistingEthernet, net::std::StdNetStack},
        transport::network::mdns::builtin::BuiltinMdns,
    };
    let storage = dir.join("fabrics");
    std::fs::create_dir_all(&storage)?;
    let netifs = OnlyNetif {
        inner: SysNetifs,
        name: interface.map(str::to_owned),
    };
    serve_on(
        c,
        input,
        DirKvBlobStore::new(storage),
        PreexistingEthernet::new(StdNetStack::new(), netifs, &(), BuiltinMdns::new()),
    )
    .await
}

#[cfg(not(target_os = "espidf"))]
struct OnlyNetif<N> {
    inner: N,
    name: Option<String>,
}
#[cfg(not(target_os = "espidf"))]
impl<N: rs_matter::dm::clusters::gen_diag::NetifDiag> rs_matter::dm::clusters::gen_diag::NetifDiag
    for OnlyNetif<N>
{
    fn netifs(
        &self,
        f: &mut dyn FnMut(&rs_matter::dm::clusters::gen_diag::NetifInfo) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.inner.netifs(&mut |netif| match &self.name {
            Some(name) if name != netif.name => Ok(()),
            _ => f(netif),
        })
    }
}
#[cfg(not(target_os = "espidf"))]
impl<N: rs_matter::dm::networks::NetChangeNotif> rs_matter::dm::networks::NetChangeNotif
    for OnlyNetif<N>
{
    fn wait_changed(&self) -> impl Future<Output = ()> + rs_matter::utils::sync::MaybeSend {
        self.inner.wait_changed()
    }
}

/// Run the same sensor endpoints on a platform-supplied network and fabric store.
pub async fn serve_on(
    c: Commissioning<'_>,
    input: watch::Receiver<Readings>,
    kv: impl KvBlobStore,
    network: impl EthernetDriver,
) -> Result<()> {
    // Without a stable waker, rs-matter's timer queue spins on Tokio's current-thread runtime.
    stable_waker::StableWaker::new(serve_matter(c, input, kv, network)).await
}

async fn serve_matter(
    c: Commissioning<'_>,
    input: watch::Receiver<Readings>,
    mut kv: impl KvBlobStore,
    network: impl EthernetDriver,
) -> Result<()> {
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
    let initial = input.borrow().clone();
    ensure!(
        !initial.is_empty() && initial.keys().all(|ep| (1..=0xfffd).contains(ep)),
        "invalid contact IDs"
    );
    let mut endpoints = vec![
        Stack::eth_root_endpoint(),
        Endpoint::new(
            1,
            devices!(DEV_TYPE_AGGREGATOR),
            clusters!(desc::DescHandler::CLUSTER),
        ),
    ];
    for (&id, (kind, _)) in &initial {
        let ep = endpoint(id);
        endpoints.push(match kind {
            Detector::Contact => Endpoint::new(
                ep,
                devices!(DEV_TYPE_CONTACT_SENSOR, DEV_TYPE_BRIDGED_NODE),
                clusters!(
                    desc::DescHandler::CLUSTER,
                    Basic::CLUSTER,
                    Identification::CLUSTER,
                    Contact::CLUSTER
                ),
            ),
            Detector::Leak => Endpoint::new(
                ep,
                devices!(DEV_TYPE_WATER_LEAK_DETECTOR, DEV_TYPE_BRIDGED_NODE),
                clusters!(
                    desc::DescHandler::CLUSTER,
                    Basic::CLUSTER,
                    Identification::CLUSTER,
                    Contact::CLUSTER
                ),
            ),
            Detector::Pir => Endpoint::new(
                ep,
                devices!(DEV_TYPE_OCCUPANCY_SENSOR, DEV_TYPE_BRIDGED_NODE),
                clusters!(
                    desc::DescHandler::CLUSTER,
                    Basic::CLUSTER,
                    Identification::CLUSTER,
                    Occupancy::CLUSTER
                ),
            ),
        });
    }
    let data = BasicCommData {
        password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
            &c.passcode.to_le_bytes(),
        )),
        discriminator: c.discriminator,
    };
    let info = rs_matter::basic_info::BasicInfoConfig {
        product_name: "Local Contact Bridge",
        device_name: "Local Contact Bridge",
        serial_no: c.instance,
        ..TEST_DEV_DET
    };
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    // MatterStack's init API supports in-place construction of the large buffers.
    let mut space = Box::<Stack>::new_uninit();
    space.init_with(Stack::init_with_port(
        &info,
        DevCommData::Passcode(data),
        &TEST_DEV_ATT,
        c.port,
    ));
    // SAFETY: init_with completed successfully and initialized the entire boxed stack.
    let stack = unsafe { space.assume_init() };
    stack.startup(&crypto, &mut kv).await?;
    let mut rng = crypto.rand()?;
    let identify = Identification {
        handlers: initial
            .keys()
            .map(|&id| {
                (
                    endpoint(id),
                    IdentifyHandler::new(Dataver::new_rand(&mut rng)),
                )
            })
            .collect(),
        version: Dataver::new_rand(&mut rng),
    };
    let view = Rc::new(View {
        identity: initial
            .keys()
            .copied()
            .map(endpoint)
            .map(|ep| (ep, format!("{}-{ep:04x}", c.instance)))
            .collect(),
        last_known: RefCell::new(
            initial
                .iter()
                .filter_map(|(&id, (_, value))| value.map(|v| (id, v)))
                .collect(),
        ),
        values: RefCell::new(initial),
        basic_version: Dataver::new_rand(&mut rng),
        contact_version: Dataver::new_rand(&mut rng),
    });
    let dm = (
        Node::new(&endpoints),
        EmptyHandler
            .chain(
                |e, _| e == 0,
                Async(Stack::root_handler(stack.matter(), &(), rng)),
            )
            .chain(
                |e, c| e == 1 && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new_aggregator(Dataver::new_rand(&mut rng)).adapt()),
            )
            .chain(
                |e, c| e >= 2 && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new(Dataver::new_rand(&mut rng)).adapt()),
            )
            .chain(
                |e, c| e >= 2 && c == Basic::CLUSTER.id,
                Async(basic::HandlerAdaptor(Basic(view.clone()))),
            )
            .chain(
                |e, c| e >= 2 && c == Identification::CLUSTER.id,
                Async(identify::HandlerAdaptor(identify)),
            )
            .chain(
                |e, c| e >= 2 && c == Occupancy::CLUSTER.id,
                Async(occupancy::HandlerAdaptor(Occupancy(view.clone()))),
            )
            .chain(
                |e, c| e >= 2 && c == Contact::CLUSTER.id,
                Async(contact::HandlerAdaptor(Contact { view, input })),
            ),
    );
    stack
        .run_eth(network, &crypto, dm, stack.kv(kv), ())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Behaviour the shared Matter crate must keep for this bridge. These pin
    //! today's semantics before the Matter layer moves; changing one is a
    //! deliberate, reviewed decision, not a side effect of the move.
    use super::*;

    fn view(values: Readings, last_known: &[(u16, bool)]) -> View {
        View {
            values: RefCell::new(values),
            last_known: RefCell::new(last_known.iter().copied().collect()),
            identity: BTreeMap::new(),
            basic_version: Dataver::new(0),
            contact_version: Dataver::new(0),
        }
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
        // Zone 1 never reported: reads false (open / no leak / unoccupied).
        // Zone 5 reported true and is now unknown: keeps true.
        let v = view(
            Readings::from([(1, (Detector::Contact, None)), (5, (Detector::Leak, None))]),
            &[(5, true)],
        );
        assert!(!v.last_known(endpoint(1)));
        assert!(v.last_known(endpoint(5)));
        assert_eq!(v.value(endpoint(5)), None);
        // Endpoints outside the zone range never panic.
        assert!(!v.last_known(0));
        assert!(!v.last_known(1));
    }

    #[test]
    fn current_reading_wins_over_last_known() {
        let v = view(
            Readings::from([(3, (Detector::Pir, Some(false)))]),
            &[(3, true)],
        );
        assert!(!v.last_known(endpoint(3)));
        assert_eq!(v.value(endpoint(3)), Some(false));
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
            OnlyNetif {
                inner: Two,
                name: name.map(str::to_owned),
            }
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
