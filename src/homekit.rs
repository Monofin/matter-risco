//! Native HAP transport for the existing sensor projections and one Risco partition.
use crate::{diagnostics, zones::Zones};
use anyhow::{Result, ensure};
use hap_ip::{
    bridge::{Control, HapBridge, Key},
    mdns::{HapServiceRecord, MdnsAdvertiser},
    pairing::PairingStore,
    server::{HapServerConfig, HapServerHandle, start_server},
};
use risco_local::Observation;
use risco_local::{Mode, Partition, Target, TargetRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

/// How the installation presents an ordinary Risco partial set.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialSet {
    #[default]
    Stay,
    Night,
}
impl PartialSet {
    fn hap_value(self) -> u8 {
        match self {
            Self::Stay => 0,
            Self::Night => 2,
        }
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeKitConfig {
    pub name: String,
    pub bind: SocketAddr,
    pub partition_id: u16,
    pub partition_name: String,
    #[serde(default)]
    pub partial_set: PartialSet,
    #[serde(default)]
    pub allow_partition_control: bool,
    #[serde(default)]
    pub bypass_switches: BTreeSet<u16>,
    #[serde(default = "one")]
    pub configuration_number: u16,
    /// Concurrent TCP connections, including unauthenticated ones. Size it below the
    /// platform socket limit so LAN clients cannot starve the panel or Matter sockets.
    #[serde(default = "default_connections")]
    pub max_connections: usize,
    /// Local addresses HomeKit must not answer on, such as the bridge's panel-side port.
    #[serde(default)]
    pub refuse_local: Vec<std::net::IpAddr>,
}
fn one() -> u16 {
    1
}
fn default_connections() -> usize {
    16
}
const BYPASS_ON: u64 = 21;
const CURRENT: Key = (2, 10);
const TARGET: Key = (2, 11);

#[derive(Default)]
struct CommandGate {
    control: bool,
    partial_set: PartialSet,
    bypass_switches: BTreeSet<u16>,
    sender: Mutex<Option<mpsc::Sender<TargetRequest>>>,
}

#[async_trait::async_trait]
impl Control for CommandGate {
    async fn write(&self, key: Key, value: &Value) -> Result<(), i32> {
        // Identify requests have no physical actuator on a software bridge.
        if key.1 == 7 && value == &Value::Bool(true) {
            return Ok(());
        }
        if !self.control {
            return Err(-70401); // Insufficient privileges on this endpoint.
        }
        let target = if key == TARGET {
            Target::Partition(match value.as_u64() {
                Some(n) if n == u64::from(self.partial_set.hap_value()) => Mode::Stay,
                Some(1) => Mode::Away,
                Some(3) => Mode::Disarmed,
                _ => return Err(-70410),
            })
        } else if key.1 == BYPASS_ON {
            let id = key
                .0
                .checked_sub(2)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or(-70404)?;
            if !self.bypass_switches.contains(&id) {
                return Err(-70404);
            }
            let enabled = match (value.as_bool(), value.as_u64()) {
                (Some(v), _) => v,
                (_, Some(0)) => false,
                (_, Some(1)) => true,
                _ => return Err(-70410),
            };
            Target::Bypass { zone: id, enabled }
        } else {
            return Err(-70404);
        };
        let tx = self
            .sender
            .lock()
            .expect("command gate")
            .clone()
            .ok_or(-70402)?;
        // A bypass write can use three ten-second panel transactions.
        let timeout = if matches!(target, Target::Bypass { .. }) {
            32
        } else {
            22
        };
        let (reply, done) = oneshot::channel();
        tx.try_send(TargetRequest { target, reply })
            .map_err(|_| -70403)?;
        match tokio::time::timeout(Duration::from_secs(timeout), done).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(-70402),
            _ => Err(-70408),
        }
    }
}
pub struct HomeKit {
    db: HapBridge,
    gate: Arc<CommandGate>,
    pub server: HapServerHandle,
}
impl HomeKit {
    pub fn diagnostic_observation(&self, obs: Observation) {
        match obs {
            Observation::Zone(z) => self.zone_flags(z.id, Some((z.armed, z.alarmed))),
            Observation::ZoneUnavailable(id) => self.zone_flags(id, None),
            Observation::System(s) => self.system_flags(Some(s)),
            Observation::Partition(_) => (),
        }
    }
    fn zone_flags(&self, id: u16, values: Option<(bool, bool)>) {
        let aid = u64::from(id) + 2;
        self.db.update((aid, 31), json!(values.map(|v| v.0)));
        self.db.update((aid, 32), json!(values.map(|v| v.1)));
    }
    fn system_flags(&self, s: Option<risco_local::SystemStatus>) {
        for (iid, value) in diagnostics::panel_values(s) {
            self.db.update((2, iid), json!(value));
        }
    }
    pub fn diagnostics_offline(&self, zones: &Zones) {
        self.system_flags(None);
        for &id in zones.status_names.keys() {
            self.zone_flags(id, None);
        }
    }
    pub fn zone(&self, id: u16, zones: &Zones) {
        let Some(zone) = zones.get(id) else { return };
        if self.gate.bypass_switches.contains(&id) {
            self.db.update(
                (u64::from(id) + 2, BYPASS_ON),
                json!(zone.reading().map(|r| r.bypassed)),
            );
        }
        if let Some((_, sample)) = zone.homekit() {
            self.db.update((u64::from(id) + 2, 10), json!(sample.value));
            if zone.config.battery_powered {
                self.db
                    .update((u64::from(id) + 2, 11), json!(sample.low_battery));
            }
        }
    }
    pub fn partition(
        &self,
        state: Option<Partition>,
        sender: Option<&mpsc::Sender<TargetRequest>>,
    ) {
        let mode = state.and_then(|s| s.mode).map(|m| match m {
            Mode::Stay => self.gate.partial_set.hap_value(),
            Mode::Away => 1,
            Mode::Disarmed => 3,
        });
        *self.gate.sender.lock().expect("command gate") = if self.gate.control && mode.is_some() {
            sender.cloned()
        } else {
            None
        };
        let current = if state.is_some_and(|s| s.triggered) {
            Some(4)
        } else {
            mode
        };
        self.db.update(CURRENT, json!(current));
        self.db.update(TARGET, json!(mode));
    }
}

fn characteristic(iid: u64, ty: &str, format: &str, perms: &[&str], value: Value) -> Value {
    json!({"iid":iid,"type":ty,"format":format,"perms":perms,"value":value})
}
fn info(name: &str, serial: &str) -> Value {
    let mut cs = vec![];
    for (iid, ty, text) in [
        (2, "23", name),
        (3, "20", "Local Bridge"),
        (4, "21", "Risco Bridge"),
        (5, "30", serial),
        (6, "52", env!("CARGO_PKG_VERSION")),
    ] {
        cs.push(characteristic(iid, ty, "string", &["pr"], json!(text)));
    }
    cs.push(json!({"iid":7,"type":"14","format":"bool","perms":["pw"]}));
    json!({"iid":1,"type":"3E","characteristics":cs})
}
fn database(config: &HomeKitConfig, zones: &Zones, instance: &str) -> Value {
    let root = json!({"aid":1,"services":[info(&config.name,instance),{"iid":9,"type":"A2","characteristics":[characteristic(10,"37","string",&["pr"],json!("1.1.0"))]}]});
    let mut current = characteristic(10, "66", "uint8", &["pr", "ev"], Value::Null);
    let partial = config.partial_set.hap_value();
    current["valid-values"] = json!([partial, 1, 3, 4]);
    let mut target = characteristic(11, "67", "uint8", &["pr", "pw", "ev"], Value::Null);
    target["valid-values"] = json!([partial, 1, 3]);
    let mut partition = json!({"aid":2,"services":[info(&config.partition_name,&format!("{instance}-p{}",config.partition_id)),{"iid":9,"type":"7E","primary":true,"characteristics":[current,target]}]});
    partition["services"]
        .as_array_mut()
        .unwrap()
        .push(diagnostics::service(true));
    let mut devices = vec![root, partition];
    for id in zones.monitored_ids() {
        let Some(zone) = zones.get(id) else {
            devices.push(json!({"aid":u64::from(id)+2,"services":[info(&zones.status_names[&id],&format!("{instance}-z{id}")),diagnostics::service(false)]}));
            continue;
        };
        let mut services = vec![info(&zone.config.name, &format!("{instance}-z{id}"))];
        if let Some((service, _)) = zone.homekit() {
            let (ty, primary) = service.types();
            let mut cs = vec![characteristic(
                10,
                primary,
                if primary == "22" { "bool" } else { "uint8" },
                &["pr", "ev"],
                Value::Null,
            )];
            if zone.config.battery_powered {
                cs.push(characteristic(
                    11,
                    "79",
                    "uint8",
                    &["pr", "ev"],
                    Value::Null,
                ));
            }
            services.push(json!({"iid":9,"type":ty,"primary":true,"characteristics":cs}));
        }
        if config.bypass_switches.contains(&id) {
            let name = characteristic(
                22,
                "23",
                "string",
                &["pr"],
                json!(format!("Bypass {}", zone.config.name)),
            );
            let on = characteristic(BYPASS_ON, "25", "bool", &["pr", "pw", "ev"], Value::Null);
            services.push(json!({"iid":20,"type":"49","primary":services.len()==1,"characteristics":[on,name]}));
        }
        if zones.status_names.contains_key(&id) {
            services.push(diagnostics::service(false));
        }
        if services.len() > 1 {
            devices.push(json!({"aid":u64::from(id)+2,"services":services}));
        }
    }
    json!({"accessories":devices})
}
/// Open a pairing store kept as `file`, creating it from the private `code_file` on first use.
#[cfg(not(target_os = "espidf"))]
pub fn open_pairings(dir: &std::path::Path, file: &str, code_file: &str) -> Result<PairingStore> {
    use anyhow::Context;
    use hap_ip::pairing::SetupCode;
    use std::{fs, os::unix::fs::PermissionsExt};
    let path = dir.join(file);
    if path.try_exists()? {
        return Ok(PairingStore::open(&path)?);
    }
    let code = dir.join(code_file);
    let meta = fs::symlink_metadata(&code)
        .with_context(|| format!("supply a private {code_file} file for initial pairing"))?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "expected private HomeKit code file"
    );
    Ok(PairingStore::create(
        &path,
        SetupCode::parse(fs::read_to_string(code)?.trim())?,
        None,
    )?)
}

/// One Bonjour responder for every endpoint, answering only on the bind address's interface.
#[cfg(not(target_os = "espidf"))]
pub fn advertiser(config: &HomeKitConfig, instance: &str) -> Result<Arc<dyn MdnsAdvertiser>> {
    use hap_ip::mdns::{MdnsSdAdvertiser, NullAdvertiser};
    ensure!(
        !config.bind.ip().is_unspecified(),
        "set an explicit address to advertise for HomeKit"
    );
    Ok(if config.bind.ip().is_loopback() {
        Arc::new(NullAdvertiser)
    } else {
        Arc::new(MdnsSdAdvertiser::new(
            format!("risco-{instance}"),
            config.bind.ip(),
        )?)
    })
}

#[cfg(not(target_os = "espidf"))]
pub async fn start(
    dir: &std::path::Path,
    config: &HomeKitConfig,
    zones: &Zones,
    instance: &str,
) -> Result<HomeKit> {
    let advertiser = advertiser(config, instance)?;
    let store = open_pairings(dir, "hap-pairings.json", "homekit-code")?;
    start_with_store(config, zones, instance, store, advertiser).await
}

pub async fn start_with_store(
    config: &HomeKitConfig,
    zones: &Zones,
    instance: &str,
    store: PairingStore,
    advertiser: Arc<dyn MdnsAdvertiser>,
) -> Result<HomeKit> {
    ensure!(
        config.partition_id > 0 && config.configuration_number > 0 && config.bind.port() > 0,
        "set a partition, configuration number and HomeKit listen port"
    );
    ensure!(
        !config.name.is_empty() && !config.partition_name.is_empty(),
        "HomeKit names required"
    );
    let mut record =
        HapServiceRecord::bridge(&config.name, config.bind.port(), store.accessory_id()?);
    record.model = "Risco Bridge".into();
    record.configuration_number = config
        .configuration_number
        .checked_add(1)
        .unwrap_or(1)
        .into();
    let gate = Arc::new(CommandGate {
        control: config.allow_partition_control,
        partial_set: config.partial_set,
        bypass_switches: config
            .bypass_switches
            .intersection(&zones.ids())
            .copied()
            .collect(),
        ..Default::default()
    });
    let db = HapBridge::new(record, database(config, zones, instance), gate.clone())
        .map_err(anyhow::Error::msg)?;
    let server = start_server(
        HapServerConfig {
            bind_addr: config.bind,
            max_connections: config.max_connections,
            refuse_local: config.refuse_local.clone(),
            ..Default::default()
        },
        db.clone(),
        Arc::new(store),
        advertiser,
    )
    .await?;
    Ok(HomeKit { db, gate, server })
}
