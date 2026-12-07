//! The USB console carries the shared zone-management protocol.
use anyhow::Result;
use esp_idf_svc::nvs::EspDefaultNvs;
use matter_risco::{
    appliance::{
        format_reply, manage, parse_request, CatalogueStore, Profile, Request, ResetRequest, Store,
    },
    catalogue::Catalogue,
};
use std::{
    cell::RefCell,
    io::{self, Read},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

pub struct NvsCatalogue(pub EspDefaultNvs);
impl CatalogueStore for NvsCatalogue {
    fn save(&mut self, next: &Catalogue) -> Result<()> {
        self.0.set_blob("inventory", &serde_json::to_vec(next)?)?;
        Ok(())
    }
}

fn console(tx: mpsc::Sender<Request>) -> io::Result<()> {
    // The ROM-style polled console cannot reliably receive successive USB packets.
    // Use IDF's interrupt-driven queues for both the console and our serial reader.
    use esp_idf_svc::sys;
    extern "C" {
        fn usb_serial_jtag_vfs_use_driver();
    }
    let mut config = sys::usb_serial_jtag_driver_config_t {
        tx_buffer_size: 4096,
        rx_buffer_size: 1024,
    };
    unsafe {
        sys::esp!(sys::usb_serial_jtag_driver_install(&mut config)).map_err(io::Error::other)?;
        usb_serial_jtag_vfs_use_driver();
    }
    let mut input = io::stdin().lock();
    let mut buf = [0u8; 64];
    let mut line = Vec::with_capacity(256);
    let mut discard = false;
    loop {
        match input.read(&mut buf) {
            Ok(0) => std::thread::sleep(Duration::from_millis(25)),
            Ok(n) => {
                for &b in &buf[..n] {
                    match b {
                        b'\n' => {
                            if !discard {
                                // Correlate replies independently of boot messages and late responses.
                                if let Some((token, op)) = parse_request(&line) {
                                    let (reply, rx) = oneshot::channel();
                                    if tx.blocking_send((op, reply)).is_err() {
                                        return Ok(());
                                    }
                                    if let Ok(value) = rx.blocking_recv() {
                                        println!("{}", format_reply(token, &value));
                                    }
                                }
                            }
                            line.clear();
                            discard = false;
                        }
                        b'\r' => (),
                        _ if line.len() < 512 => line.push(b),
                        _ => discard = true,
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub async fn serve(
    store: &RefCell<Store>,
    profile: &Profile,
    topology: watch::Sender<u16>,
    resets: mpsc::Sender<ResetRequest>,
) -> Result<()> {
    let (tx, rx) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("zones-usb".into())
        .stack_size(16 * 1024)
        .spawn(move || console(tx))?;
    #[cfg(feature = "panel-trace")]
    let transport = || Some(crate::transport_trace::counters());
    #[cfg(not(feature = "panel-trace"))]
    let transport = || None;
    manage(store, profile, topology, resets, rx, transport).await;
    Ok(())
}
