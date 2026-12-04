mod management;
mod matter;
mod platform;
mod profile;
use anyhow::Result;
use esp_idf_svc::handle::RawHandle;
use esp_idf_svc::{
    eth::{BlockingEth, EspEth, EthDriver, SpiEthChipset},
    eventloop::EspSystemEventLoop,
    hal::{
        peripherals::Peripherals,
        spi::{Dma, SpiDriver, SpiDriverConfig},
        units::Hertz,
    },
    io::vfs::MountedEventfs,
    mdns::EspMdns,
    nvs::{EspDefaultNvs, EspDefaultNvsPartition},
    sys,
};
use hap_ip::pairing::{PairingStore, SetupCode};
use matter_risco::{
    catalogue::Catalogue,
    homekit::{start_with_store, HomeKit, HomeKitConfig},
    zones::Zones,
};
use profile::Profile;
use risco_local::{Observation, Session};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::Duration,
};

fn load_catalogue(nvs: &EspDefaultNvs) -> Result<Option<Catalogue>> {
    let Some(size) = nvs.blob_len("inventory")? else {
        return Ok(None);
    };
    let mut blob = vec![0; size];
    let data = nvs
        .get_blob("inventory", &mut blob)?
        .ok_or_else(|| anyhow::anyhow!("missing inventory"))?;
    Ok(Some(serde_json::from_slice(data)?))
}

async fn run_panel(
    hap: &HomeKit,
    profile: &Profile,
    zones: &mut Zones,
    readings: &tokio::sync::watch::Sender<matter_contacts::Readings>,
    store: &std::cell::RefCell<management::Store>,
    topology: &mut tokio::sync::watch::Receiver<u16>,
    mut connected: Option<Session>,
) -> Result<Option<Session>> {
    if !profile.active {
        topology.changed().await?;
        return Ok(None);
    }
    loop {
        let result: Result<Option<Session>, std::io::Error> = async {
            let mut session = if let Some(session) = connected.take() {
                session
            } else {
                let addr = (profile.panel.host.as_str(), profile.panel.port)
                    .to_socket_addrs()?
                    .next()
                    .ok_or(std::io::ErrorKind::AddrNotAvailable)?;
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
                    state.commit(next).map_err(std::io::Error::other)?;
                    if changed {
                        return Ok(Some(session));
                    }
                }
                session
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let handoff = session
                .monitor_until(
                    &zones.monitored_ids(),
                    Some(profile.partition),
                    &mut rx,
                    true,
                    async {
                        let _ = topology.changed().await;
                    },
                    |obs| {
                        hap.diagnostic_observation(obs);
                        if let Observation::Partition(status) = obs {
                            hap.partition(Some(status), Some(&tx));
                        }
                        if let Some(id) = zones.update(obs) {
                            hap.zone(id, zones);
                            readings.send_if_modified(|v| zones.update_matter(id, v));
                        }
                        Ok(())
                    },
                )
                .await?;
            Ok(handoff.then_some(session))
        }
        .await;
        if let Ok(Some(session)) = result {
            return Ok(Some(session));
        }
        hap.partition(None, None);
        hap.diagnostics_offline(zones);
        zones.offline();
        for id in zones.ids() {
            hap.zone(id, zones);
            readings.send_if_modified(|v| zones.update_matter(id, v));
        }
        if let Err(err) = result {
            println!("Panel session ended: {:?}", err.kind());
            if matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) {
                topology.changed().await?;
                return Ok(None);
            }
        }
        tokio::select! { _=tokio::time::sleep(Duration::from_secs(5))=>(), change=topology.changed()=>{change?;return Ok(None);} }
    }
}
fn run() -> Result<()> {
    sys::link_patches();
    let cfg = profile::load()?;
    let _eventfs = MountedEventfs::mount(5)?;
    let sysloop = EspSystemEventLoop::take()?;
    let p = Peripherals::take()?;
    let spi = SpiDriver::new(
        p.spi2,
        p.pins.gpio13,
        p.pins.gpio11,
        Some(p.pins.gpio12),
        &SpiDriverConfig::default().dma(Dma::Auto(2048)),
    )?;
    let mut mac = [0; 6];
    // Reserve the ADC entropy source while the wired appliance is running. No RF or ADC consumer is started.
    unsafe {
        extern "C" {
            fn bootloader_random_enable();
        }
        bootloader_random_enable();
        sys::esp!(sys::esp_read_mac(
            mac.as_mut_ptr(),
            sys::esp_mac_type_t_ESP_MAC_ETH
        ))?;
    }
    let eth = EthDriver::new_spi(
        spi,
        p.pins.gpio10,
        Some(p.pins.gpio14),
        Some(p.pins.gpio9),
        SpiEthChipset::W5500,
        Hertz(10_000_000),
        Some(&mac),
        Some(1),
        &Default::default(),
        sysloop.clone(),
    )?;
    let mut net = BlockingEth::wrap(EspEth::wrap(eth)?, sysloop.clone())?;
    net.start()?;
    while !net.is_up()? {
        std::thread::sleep(Duration::from_millis(250));
    }
    // IDF 5.4 enables SLAAC separately from creating the Ethernet link-local address.
    sys::esp!(unsafe { sys::esp_netif_create_ip6_linklocal(net.eth().netif().handle()) })?;
    let ip: Ipv4Addr = net.eth().netif().get_ip_info()?.ip;
    let mut dns = EspMdns::take()?;
    dns.set_hostname(format!("risco-{}", &cfg.instance[..12]))?;
    let nvs = EspDefaultNvsPartition::take_with(false)?;
    let storage = EspDefaultNvs::new(nvs.clone(), &cfg.instance[..15], true)?;
    let catalogue = load_catalogue(&storage)?
        .unwrap_or_else(|| Catalogue::seed(&cfg.zones, cfg.configuration_number));
    let (topology, mut changed) = tokio::sync::watch::channel(catalogue.number);
    let state = std::cell::RefCell::new(management::Store {
        catalogue,
        nvs: storage,
    });
    let advertiser = Arc::new(platform::Advertiser::new(dns));
    let mut hk = HomeKitConfig {
        name: format!("Risco {}", &cfg.instance[..6]),
        partition_id: cfg.partition,
        partial_set: Default::default(),
        partition_name: "Security System".into(),
        bind: SocketAddr::new(IpAddr::V4(ip), 51826),
        configuration_number: cfg.configuration_number,
        allow_partition_control: cfg.allow_control,
        bypass_switches: Default::default(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let supervisor = async {
        let mut connected = None;
        loop {
            changed.borrow_and_update();
            let mut zones = Zones::new(
                Default::default(),
                state.borrow().catalogue.published.clone(),
            )?;
            zones.set_status_zones(state.borrow().catalogue.status_zones(cfg.partition));
            let store = EspDefaultNvs::new(nvs.clone(), &cfg.instance[..15], true)?;
            let pairing = PairingStore::open_device(
                Box::new(platform::Pairings(Mutex::new(store))),
                SetupCode::parse(&cfg.homekit_code)?,
            )?;
            hk.bypass_switches = state.borrow().catalogue.bypass_switches().clone();
            hk.configuration_number = state.borrow().catalogue.number;
            hk.partial_set = state.borrow().catalogue.partial_set(cfg.partition);
            let hap =
                start_with_store(&hk, &zones, &cfg.instance, pairing, advertiser.clone()).await?;
            println!(
                "Risco HomeKit ready; zones={} panel_active={}",
                zones.ids().len(),
                cfg.active
            );
            let (tx, rx) = tokio::sync::watch::channel(zones.matter_sensors());
            connected = {
                let panel = run_panel(
                    &hap,
                    &cfg,
                    &mut zones,
                    &tx,
                    &state,
                    &mut changed,
                    connected.take(),
                );
                let matter = async {
                    let Some(setup) = &cfg.matter else {
                        return std::future::pending().await;
                    };
                    if rx.borrow().is_empty() {
                        return std::future::pending().await;
                    }
                    use rs_matter_espidf::{
                        matter::{
                            dm::clusters::gen_diag::InterfaceTypeEnum,
                            stack::eth::PreexistingEthernet,
                        },
                        netif::{EspMatterNetStack, EspMatterNetif},
                        persist::EspKvBlobStore,
                    };
                    let kv =
                        EspKvBlobStore::new(nvs.clone(), &format!("m{}", &cfg.instance[..14]))?;
                    let driver = PreexistingEthernet::new(
                        EspMatterNetStack::new(),
                        EspMatterNetif::new(
                            net.eth().netif(),
                            InterfaceTypeEnum::Ethernet,
                            sysloop.clone(),
                        ),
                        &(),
                        matter::Discovery,
                    );
                    let c = matter_contacts::Commissioning {
                        instance: &cfg.instance,
                        passcode: setup.passcode,
                        discriminator: setup.discriminator,
                        port: 5540,
                    };
                    matter_contacts::serve_on(c, rx, kv, driver).await
                };
                tokio::pin!(panel);
                let mut matter = Box::pin(matter);
                tokio::select! {
                    result=&mut panel=>result?,
                    result=&mut matter=>{if result.is_err(){println!("Matter sensor service stopped");}panel.await?}
                }
            };
            hap.server.shutdown().await?;
        }
    };
    runtime.block_on(async {
        let usb = management::serve(&state, &cfg, topology.clone());
        tokio::pin!(supervisor);
        tokio::select! {result=&mut supervisor=>result, _=usb=>{
            println!("USB zone management offline");
            supervisor.await
        }}
    })
}
fn main() {
    if let Err(err) = run() {
        println!("Risco startup stopped: {err}");
    }
    loop {
        std::thread::sleep(Duration::from_secs(30))
    }
}
