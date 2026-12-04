#![no_std]
#![no_main]

use core::net::{Ipv4Addr, Ipv6Addr};
use edge_mdns::{
    HostAnswersMdnsHandler, MdnsHandler, MdnsRequest, MdnsResponse,
    host::{Host, Service, ServiceAnswers},
};
use embassy_futures::join::join4;
use embassy_net::{
    Config, Ipv6Cidr, Stack, StackResources, StaticConfigV6,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_net_wiznet::{State, chip::W5500};
use embassy_time::{Delay, Timer};
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_hal::{
    gpio::{Input, InputConfig, Level, Output, OutputConfig},
    psram::{Psram, PsramConfig, PsramMode},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
    timer::timg::TimerGroup,
};
use esp_println::println;
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

const PORT: u16 = 42326;
const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const NAME: &str = "waveshare-s3-bench";

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("BENCH PANIC {info}");
    loop {
        core::hint::spin_loop();
    }
}

// Keep every word live until the read phase, so mirrored address ranges cannot pass.
fn exercise(ram: &mut Psram) -> usize {
    let (start, bytes) = ram.raw_parts();
    assert_eq!(bytes, 8 * 1024 * 1024);
    assert!(!start.is_null() && start.cast::<u32>().is_aligned());
    // The exclusive peripheral remains here. No allocator or DMA uses this mapping.
    let words = start.cast::<u32>();
    for mask in [0, u32::MAX] {
        for i in 0..bytes / 4 {
            let expected = (i as u32).wrapping_mul(0x9e37_79b1) ^ mask;
            unsafe { words.add(i).write_volatile(expected) };
        }
        for i in (0..bytes / 4).rev() {
            let expected = (i as u32).wrapping_mul(0x9e37_79b1) ^ mask;
            let actual = unsafe { words.add(i).read_volatile() };
            assert_eq!(actual, expected, "PSRAM byte offset {}", 4 * i);
        }
    }
    bytes
}

async fn echo(stack: Stack<'_>, bytes: usize) {
    let (mut rxm, mut txm) = ([PacketMetadata::EMPTY; 2], [PacketMetadata::EMPTY; 2]);
    let (mut rx, mut tx) = ([0; 512], [0; 512]);
    let mut socket = UdpSocket::new(stack, &mut rxm, &mut rx, &mut txm, &mut tx);
    socket.bind(PORT).unwrap();
    let mut packet = [0; 160];
    // A reply attests that this boot completed the full RAM exercise.
    const PREFIX: &[u8] = b"PSRAM-PASS:8388608:2:";
    assert_eq!(bytes, 8388608);
    packet[..PREFIX.len()].copy_from_slice(PREFIX);
    loop {
        if let Ok((n, peer)) = socket.recv_from(&mut packet[PREFIX.len()..]).await {
            let _ = socket
                .send_to(&packet[..PREFIX.len() + n], peer.endpoint)
                .await;
        }
    }
}

async fn discovery(stack: Stack<'_>, ip: Ipv6Addr) {
    stack.wait_link_up().await;
    stack.join_multicast_group(GROUP).unwrap();
    let (mut rxm, mut txm) = ([PacketMetadata::EMPTY; 3], [PacketMetadata::EMPTY; 2]);
    let (mut rx, mut tx) = ([0; 2048], [0; 1536]);
    let mut socket = UdpSocket::new(stack, &mut rxm, &mut rx, &mut txm, &mut tx);
    socket.bind(5353).unwrap();
    socket.set_hop_limit(Some(255));
    let host = Host {
        hostname: NAME,
        ipv4: Ipv4Addr::UNSPECIFIED,
        ipv6: ip,
        ttl: edge_mdns::domain::base::Ttl::from_secs(120),
    };
    let service = Service {
        name: NAME,
        priority: 0,
        weight: 0,
        service: "_s3bench",
        protocol: "_udp",
        port: PORT,
        service_subtypes: &[],
        txt_kvs: &[("ram", "pass")],
    };
    let mut handler = HostAnswersMdnsHandler::new(ServiceAnswers::new(&host, &service));
    let (mut query, mut answer) = ([0; 1452], [0; 1452]);
    println!("BENCH link up; mDNS ready {ip}");
    loop {
        let Ok((n, peer)) = socket.recv_from(&mut query).await else {
            continue;
        };
        let legacy = peer.endpoint.port != 5353;
        let multicast = peer.local_address == Some(GROUP.into());
        let request = MdnsRequest::Request {
            legacy,
            multicast,
            data: &query[..n],
        };
        if let Ok(MdnsResponse::Reply { data, delay }) = handler.handle(request, &mut answer) {
            if delay {
                Timer::after_millis(40).await;
            }
            let dest = if legacy || !multicast {
                peer.endpoint
            } else {
                (GROUP, 5353).into()
            };
            let _ = socket.send_to(data, dest).await;
        }
    }
}

#[esp_rtos::main]
async fn main(_spawner: embassy_executor::Spawner) {
    let p = esp_hal::init(esp_hal::Config::default());
    let mut ram = Psram::new(
        p.PSRAM,
        PsramConfig {
            mode: PsramMode::OctalSpi,
            ..Default::default()
        },
    );
    let bytes = exercise(&mut ram);
    println!("BENCH PSRAM PASS bytes={bytes} patterns=2");
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0, p.FROM_CPU_INTR0);
    let spi = Spi::new(
        p.SPI2,
        SpiConfig::default().with_frequency(Rate::from_mhz(10)),
    )
    .unwrap()
    .with_sck(p.GPIO13)
    .with_mosi(p.GPIO11)
    .with_miso(p.GPIO12)
    .into_async();
    let cs = Output::new(p.GPIO14, Level::High, OutputConfig::default());
    let reset = Output::new(p.GPIO9, Level::High, OutputConfig::default());
    let irq = Input::new(p.GPIO10, InputConfig::default());
    let spi = ExclusiveDevice::new(spi, cs, Delay).unwrap();
    let mac: [u8; 6] = esp_hal::efuse::base_mac_address()
        .as_bytes()
        .try_into()
        .unwrap();
    let [a, b, c, d, e, f] = mac;
    let ip = Ipv6Addr::from([
        0xfe,
        0x80,
        0,
        0,
        0,
        0,
        0,
        0,
        a ^ 2,
        b,
        c,
        0xff,
        0xfe,
        d,
        e,
        f,
    ]);
    static STATE: StaticCell<State<3, 3>> = StaticCell::new();
    let (dev, eth) = embassy_net_wiznet::new::<3, 3, W5500, _, _, _>(
        mac,
        STATE.init_with(State::new),
        spi,
        irq,
        reset,
    )
    .await
    .expect("W5500 initialization");
    let config = Config::ipv6_static(StaticConfigV6 {
        address: Ipv6Cidr::new(ip, 64),
        gateway: None,
        dns_servers: Default::default(),
    });
    static RES: StaticCell<StackResources<4>> = StaticCell::new();
    let (stack, mut net) = embassy_net::new(
        dev,
        config,
        RES.init_with(StackResources::new),
        u64::from_be_bytes([0, 0, a, b, c, d, e, f]),
    );
    join4(
        eth.run(),
        net.run(),
        discovery(stack, ip),
        echo(stack, bytes),
    )
    .await;
}
