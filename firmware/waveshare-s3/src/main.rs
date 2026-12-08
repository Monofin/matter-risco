// The shared Matter data model is a deep handler type.
#![recursion_limit = "256"]
mod management;
mod matter;
mod panel_port;
mod platform;
#[cfg(feature = "panel-trace")]
mod transport_trace;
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
use esp_idf_svc::netif::EspNetif;
use matter_risco::{
    appliance::{apple_endpoint, supervise, Platform, Store},
    catalogue::Catalogue,
    homekit::{start_with_store, HomeKit, HomeKitConfig},
    zones::Zones,
};
use profile::Profile;
#[cfg(feature = "panel-trace")]
use std::net::ToSocketAddrs;
use std::{
    net::{Ipv6Addr, SocketAddr},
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

fn run() -> Result<()> {
    sys::link_patches();
    let cfg = profile::load()?;
    CONFIGURED.store(true, std::sync::atomic::Ordering::Relaxed);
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
    // The optional second port, wired straight to the panel. It lives as long as we do.
    let panel_link = cfg.panel_port().map(|port| -> Result<_> {
        let relay = port.relay(&cfg.panel)?;
        let eth = panel_port::start(
            port,
            p.spi3,
            p.pins.gpio40,
            p.pins.gpio41,
            p.pins.gpio42,
            p.pins.gpio39,
            p.pins.gpio38,
            p.pins.gpio21,
            mac,
            sysloop.clone(),
        )?;
        println!("Panel port started");
        Ok((eth, relay.map(|r| (r, SocketAddr::from((port.address, port.cloud_port))))))
    });
    let (_panel_eth, cloud_relay) = match panel_link {
        Some(Ok((eth, relay))) => (Some(eth), relay),
        Some(Err(err)) => {
            println!("Panel port did not start: {err:#}");
            (None, None)
        }
        None => (None, None),
    };
    #[cfg(feature = "panel-trace")]
    if let Ok(addrs) = (cfg.panel.host.as_str(), cfg.panel.port).to_socket_addrs() {
        if let Some(SocketAddr::V4(peer)) = addrs.into_iter().find(SocketAddr::is_ipv4) {
            transport_trace::configure(*peer.ip(), net.eth().netif().get_ip_info()?.ip);
        }
    }
    let mut dns = EspMdns::take()?;
    dns.set_hostname(format!("risco-{}", &cfg.instance[..12]))?;
    let nvs = EspDefaultNvsPartition::take_with(false)?;
    let storage = EspDefaultNvs::new(nvs.clone(), &cfg.instance[..15], true)?;
    let catalogue = load_catalogue(&storage)?
        .unwrap_or_else(|| Catalogue::seed(&cfg.zones, cfg.configuration_number));
    let (topology, mut changed) = tokio::sync::watch::channel(catalogue.number);
    let state = std::cell::RefCell::new(Store::new(
        catalogue,
        Box::new(management::NvsCatalogue(storage)),
    ));
    let advertiser = Arc::new(platform::Advertiser::new(dns));
    let hk = HomeKitConfig {
        name: format!("Risco {}", &cfg.instance[..6]),
        partition_id: cfg.partition,
        partial_set: Default::default(),
        partition_name: "Security System".into(),
        // mDNS publishes both families on our single Ethernet interface.
        // lwIP's IPv6 wildcard accepts IPv4-mapped connections as well.
        bind: SocketAddr::from((Ipv6Addr::UNSPECIFIED, 51826)),
        configuration_number: cfg.configuration_number,
        allow_partition_control: cfg.allow_control,
        bypass_switches: Default::default(),
        // Two endpoints, the panel, Matter and mDNS share CONFIG_LWIP_MAX_SOCKETS.
        max_connections: 8,
        // HomeKit is for the LAN only, never the panel link.
        refuse_local: cfg.panel_port().map(|port| vec![port.address.into()]).unwrap_or_default(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (reset_tx, mut resets) = tokio::sync::mpsc::channel(1);
    let platform = Appliance {
        cfg: &cfg,
        nvs: nvs.clone(),
        advertiser,
        netif: net.eth().netif(),
        sysloop: sysloop.clone(),
    };
    runtime.block_on(async {
        let supervisor = supervise(&cfg, hk, &state, &mut changed, &mut resets, &platform);
        let usb = async {
            let _ = management::serve(&state, &cfg, topology.clone(), reset_tx).await;
            println!("USB zone management offline");
        };
        let cloud = async {
            match cloud_relay {
                Some((relay, at)) => relay.run(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = supervisor => result,
            _ = async { tokio::join!(usb, cloud) } => unreachable!("the cloud branch never ends"),
            _ = stack_watermark() => unreachable!("the stack watermark log never ends"),
        }
    })
}

/// Everything async runs on the main task, so its stack bounds the whole
/// appliance. Log the high-water mark (bytes never used since boot) whenever
/// it drops, and hourly, to compare builds during a soak.
async fn stack_watermark() {
    let mut lowest = u32::MAX;
    for tick in 0u32.. {
        // SAFETY: a null handle queries the calling task: this runtime's.
        let free = unsafe { esp_idf_svc::sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) };
        if free < lowest || tick % 360 == 0 {
            lowest = lowest.min(free);
            println!(
                "Main task stack: {free} of {} bytes never used",
                esp_idf_svc::sys::CONFIG_ESP_MAIN_TASK_STACK_SIZE
            );
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// NVS pairings, the IDF mDNS responder and the W5500 netif.
struct Appliance<'a> {
    cfg: &'a Profile,
    nvs: EspDefaultNvsPartition,
    advertiser: Arc<platform::Advertiser>,
    netif: &'a EspNetif,
    sysloop: EspSystemEventLoop,
}
impl Appliance<'_> {
    fn pairings(&self, namespace: &str, code: &str) -> Result<PairingStore> {
        let store = EspDefaultNvs::new(self.nvs.clone(), namespace, true)?;
        Ok(PairingStore::open_device(
            Box::new(platform::Pairings(Mutex::new(store))),
            SetupCode::parse(code)?,
        )?)
    }
}
#[async_trait::async_trait(?Send)]
impl Platform for Appliance<'_> {
    async fn endpoints(&self, hk: &HomeKitConfig, zones: &Zones) -> Result<Vec<HomeKit>> {
        let cfg = self.cfg;
        let pairing = self.pairings(&cfg.instance[..15], &cfg.homekit_code)?;
        let hap = start_with_store(hk, zones, &cfg.instance, pairing, self.advertiser.clone()).await?;
        let mut endpoints = vec![hap];
        if let Some(apple) = cfg.apple() {
            let result: Result<HomeKit> = async {
                let native = apple_endpoint(hk, apple, &cfg.instance);
                let pairing =
                    self.pairings(&format!("a-{}", &cfg.instance[..13]), &apple.setup_code)?;
                start_with_store(
                    &native,
                    zones,
                    &format!("{}-apple", cfg.instance),
                    pairing,
                    self.advertiser.clone(),
                )
                .await
            }
            .await;
            match result {
                Ok(hap) => endpoints.push(hap),
                Err(_) => println!("Apple Home endpoint could not start"),
            }
        }
        Ok(endpoints)
    }
    async fn matter(
        &self,
        readings: tokio::sync::watch::Receiver<matter_contacts::Readings>,
    ) -> Result<()> {
        use rs_matter_espidf::{
            matter::{dm::clusters::gen_diag::InterfaceTypeEnum, stack::eth::PreexistingEthernet},
            netif::{EspMatterNetStack, EspMatterNetif},
            persist::EspKvBlobStore,
        };
        let cfg = self.cfg;
        let Some(setup) = &cfg.matter else {
            return std::future::pending().await;
        };
        let kv = EspKvBlobStore::new(self.nvs.clone(), &format!("m{}", &cfg.instance[..14]))?;
        let driver = PreexistingEthernet::new(
            EspMatterNetStack::new(),
            EspMatterNetif::new(self.netif, InterfaceTypeEnum::Ethernet, self.sysloop.clone()),
            &(),
            matter::Discovery,
        );
        let c = matter_contacts::Commissioning {
            instance: &cfg.instance,
            passcode: setup.passcode,
            discriminator: setup.discriminator,
            port: 5540,
        };
        matter_contacts::serve_on(c, readings, kv, driver).await
    }
}
static CONFIGURED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn main() {
    if let Err(err) = run() {
        println!("Risco startup stopped: {err}");
        if CONFIGURED.load(std::sync::atomic::Ordering::Relaxed) {
            // Under the desk nobody sees a hung bridge. Restart and reconnect instead.
            std::thread::sleep(Duration::from_secs(10));
            unsafe { sys::esp_restart() };
        }
    }
    // Unconfigured: stay up for USB provisioning.
    loop {
        std::thread::sleep(Duration::from_secs(30))
    }
}
