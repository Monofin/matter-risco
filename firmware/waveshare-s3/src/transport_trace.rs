//! Passive counters at the Ethernet-to-lwIP boundary for the configured IPv4 panel.
use std::{
    ffi::c_void,
    net::Ipv4Addr,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

static PEER: AtomicU32 = AtomicU32::new(0);
static LOCAL: AtomicU32 = AtomicU32::new(0);
static PACKETS: AtomicU32 = AtomicU32::new(0);
static SYN: AtomicU32 = AtomicU32::new(0);
static SYN_ACK: AtomicU32 = AtomicU32::new(0);
static RST: AtomicU32 = AtomicU32::new(0);
static FIN: AtomicU32 = AtomicU32::new(0);
static CALLBACK_PORTS: AtomicU32 = AtomicU32::new(0);
static RESPONSE_PORTS: AtomicU32 = AtomicU32::new(0);

pub fn configure(peer: Ipv4Addr, local: Ipv4Addr) {
    LOCAL.store(u32::from(local), Relaxed);
    PEER.store(u32::from(peer), Relaxed);
}

fn observe(bytes: &[u8]) {
    let peer = PEER.load(Relaxed);
    if peer == 0 || bytes.len() < 14 {
        return;
    }
    let mut header = 14;
    let mut kind = &bytes[12..14];
    while kind == [0x81, 0] || kind == [0x88, 0xa8] {
        let Some(tag) = bytes.get(header..header + 4) else {
            return;
        };
        kind = &tag[2..];
        header += 4;
    }
    if kind != [8, 0] {
        return;
    }
    let ip = &bytes[header..];
    if ip.len() < 20
        || ip[0] >> 4 != 4
        || ip[9] != 6
        || ip[12..16] != peer.to_be_bytes()
        || ip[16..20] != LOCAL.load(Relaxed).to_be_bytes()
    {
        return;
    }
    let ihl = usize::from(ip[0] & 15) * 4;
    let end = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    if ihl < 20
        || end > ip.len()
        || end < ihl + 20
        || u16::from_be_bytes([ip[6], ip[7]]) & 0x1fff != 0
    {
        return;
    }
    let tcp = &ip[ihl..end];
    let thl = usize::from(tcp[12] >> 4) * 4;
    if thl < 20 || thl > tcp.len() {
        return;
    }
    PACKETS.fetch_add(1, Relaxed);
    let flags = tcp[13];
    if flags & 2 != 0 {
        let ports = u32::from_be_bytes([tcp[0], tcp[1], tcp[2], tcp[3]]);
        if flags & 16 == 0 {
            SYN.fetch_add(1, Relaxed);
            CALLBACK_PORTS.store(ports, Relaxed);
        } else {
            SYN_ACK.fetch_add(1, Relaxed);
            RESPONSE_PORTS.store(ports, Relaxed);
        }
    }
    if flags & 1 != 0 {
        FIN.fetch_add(1, Relaxed);
    }
    if flags & 4 != 0 {
        RST.fetch_add(1, Relaxed);
    }
}

pub fn counters() -> serde_json::Value {
    let ports = |counter: &AtomicU32| {
        let value = counter.load(Relaxed);
        if value == 0 {
            None
        } else {
            Some([value >> 16, value & 0xffff])
        }
    };
    serde_json::json!({"rx_tcp":PACKETS.load(Relaxed),"syn":SYN.load(Relaxed),
        "syn_ack":SYN_ACK.load(Relaxed),"rst":RST.load(Relaxed),"fin":FIN.load(Relaxed),
        "syn_ports":ports(&CALLBACK_PORTS),"syn_ack_ports":ports(&RESPONSE_PORTS)})
}

extern "C" {
    fn __real_esp_netif_receive(
        netif: *mut c_void,
        buffer: *mut c_void,
        len: usize,
        eb: *mut c_void,
    ) -> i32;
}

/// The driver owns a readable buffer of `len` bytes until the real receive call.
/// Forward the original arguments exactly once, including frames we do not count.
#[no_mangle]
unsafe extern "C" fn __wrap_esp_netif_receive(
    netif: *mut c_void,
    buffer: *mut c_void,
    len: usize,
    eb: *mut c_void,
) -> i32 {
    if !buffer.is_null() && len <= isize::MAX as usize {
        observe(unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), len) });
    }
    unsafe { __real_esp_netif_receive(netif, buffer, len, eb) }
}
