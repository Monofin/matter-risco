//! An optional second W5500 on the header pins, wired straight to the panel's IP module.
//!
//! Header wiring (Waveshare ESP32-S3-ETH, Pico pin numbers in brackets):
//! SCLK GPIO40 (11), MOSI GPIO41 (10), MISO GPIO42 (9), CS GPIO39 (12),
//! INT GPIO38 (14), RST GPIO21 (35), 3V3 (36), GND (13). Leave the module's 5V pin open.
//!
//! The port gets a fixed address and no gateway, DNS, DHCP, IPv6 or mDNS. lwIP routes
//! only the link's own subnet out of it, and IP forwarding is off, so nothing on the
//! panel side can reach the LAN through the bridge.
use anyhow::Result;
use esp_idf_svc::{
    eth::{EspEth, EthDriver, SpiEth, SpiEthChipset},
    eventloop::EspSystemEventLoop,
    hal::{
        gpio::{InputPin, OutputPin},
        spi::{Dma, SpiAnyPins, SpiDriver, SpiDriverConfig},
        units::Hertz,
    },
    ipv4,
    netif::{EspNetif, NetifConfiguration},
    sys,
};
use matter_risco::appliance::PanelPort;

pub type PanelEth = EspEth<'static, SpiEth<SpiDriver<'static>>>;

#[allow(clippy::too_many_arguments)]
pub fn start(
    port: &PanelPort,
    spi: impl SpiAnyPins + 'static,
    sclk: impl OutputPin + 'static,
    mosi: impl OutputPin + 'static,
    miso: impl InputPin + 'static,
    cs: impl OutputPin + 'static,
    int: impl InputPin + 'static,
    rst: impl OutputPin + 'static,
    lan_mac: [u8; 6],
    sysloop: EspSystemEventLoop,
) -> Result<PanelEth> {
    let spi = SpiDriver::new(
        spi,
        sclk,
        mosi,
        Some(miso),
        &SpiDriverConfig::default().dma(Dma::Auto(2048)),
    )?;
    // A locally administered twin of the LAN address, so the two ports never collide.
    let mut mac = lan_mac;
    mac[0] |= 0x02;
    let driver = EthDriver::new_spi(
        spi,
        int,
        Some(cs),
        Some(rst),
        SpiEthChipset::W5500,
        Hertz(10_000_000),
        Some(&mac),
        Some(1),
        &Default::default(),
        sysloop,
    )?;
    let netif = EspNetif::new_with_conf(&NetifConfiguration {
        // "ETH_DEF" belongs to the LAN port: the mDNS responder and Matter follow that key.
        key: "ETH_PANEL".try_into().unwrap(),
        description: "panel".try_into().unwrap(),
        // Below the LAN port, so it is never chosen as the default interface.
        route_priority: 10,
        flags: sys::esp_netif_flags_ESP_NETIF_FLAG_GARP,
        got_ip_event_id: None,
        lost_ip_event_id: None,
        ip_configuration: Some(ipv4::Configuration::Client(
            ipv4::ClientConfiguration::Fixed(ipv4::ClientSettings {
                ip: port.address,
                subnet: ipv4::Subnet {
                    gateway: std::net::Ipv4Addr::UNSPECIFIED,
                    mask: ipv4::Mask(port.prefix),
                },
                dns: None,
                secondary_dns: None,
            }),
        )),
        ..NetifConfiguration::eth_default_client()
    })?;
    let mut eth = EspEth::wrap_all(driver, netif)?;
    eth.start()?;
    Ok(eth)
}
