//! The USB console accepts bridge presentation settings.
use crate::profile::Profile;
use anyhow::Result;
use esp_idf_svc::nvs::EspDefaultNvs;
use matter_risco::{catalogue::Catalogue, homekit::PartialSet};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    io::{self, Read},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

pub struct Store {
    pub catalogue: Catalogue,
    pub nvs: EspDefaultNvs,
}
impl Store {
    pub fn commit(&mut self, next: Catalogue) -> Result<()> {
        self.nvs
            .set_blob("inventory", &serde_json::to_vec(&next)?)?;
        self.catalogue = next;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Partition,
    PrepareReset,
    ProfileStatus,
    #[cfg(feature = "panel-trace")]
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
        kind: Option<matter_risco::zones::SensorKind>,
    },
}
type Request = (Operation, oneshot::Sender<Value>);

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
                                if let Some(data) = line.strip_prefix(b"RZ1 ") {
                                    // Correlate replies independently of boot messages and late responses.
                                    if let Ok((token, op)) =
                                        serde_json::from_slice::<(u32, Operation)>(data)
                                    {
                                        let (reply, rx) = oneshot::channel();
                                        if tx.blocking_send((op, reply)).is_err() {
                                            return Ok(());
                                        }
                                        if let Ok(value) = rx.blocking_recv() {
                                            println!("RZ1 {}", json!([token, value]));
                                        }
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
    resets: mpsc::Sender<crate::ResetRequest>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("zones-usb".into())
        .stack_size(16 * 1024)
        .spawn(move || console(tx))?;
    while let Some((op, reply)) = rx.recv().await {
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
                Some(crate::ResetStatus::LoggedOut | crate::ResetStatus::NoSession)
            );
            let _ = reply.send(json!({"ready":ready,"panel_session":status}));
            continue;
        }
        let mut store = store.borrow_mut();
        let edit = match op {
            #[cfg(feature = "panel-trace")]
            Operation::PanelTransport => {
                let _ = reply.send(crate::transport_trace::counters());
                continue;
            }
            Operation::ProfileStatus => {
                let apple = profile.apple_home.as_ref().filter(|a| a.enabled);
                let _ = reply.send(json!({"generation":profile.generation,"zones":profile.zones.len(),
                    "active":profile.active,"control":profile.allow_control,"matter":profile.matter.is_some(),
                    "apple_enabled":apple.is_some(),"apple_control":apple.is_some_and(|a| a.allow_control)}));
                continue;
            }
            Operation::PrepareReset => unreachable!(),
            Operation::Partition => {
                let _=reply.send(json!({"prepare_reset":true,"partition":profile.partition,"partial_set":store.catalogue.partial_set(profile.partition)}));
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
    Ok(())
}
