// The shared Matter data model is a deep handler type.
#![recursion_limit = "256"]
mod discover;

use anyhow::{Context, Result, ensure};
use matter_contacts::Commissioning;
use matter_risco::appliance::{AppleHome, MatterSetup, Panel, Profile};
use matter_risco::zones::{ZoneConfig, Zones};
use risco_local::Settings;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tokio::sync::watch;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    homekit: Option<matter_risco::homekit::HomeKitConfig>,
    panel_address: SocketAddr,
    panel_serial: String,
    #[serde(default)]
    contact_zones: BTreeSet<u16>,
    #[serde(default)]
    sensor_zones: BTreeMap<u16, ZoneConfig>,
    instance_id: String,
    matter_port: u16,
    discriminator: u16,
    passcode: u32,
    /// Matter advertises and listens only on this interface, e.g. the LAN port of a
    /// host whose second port reaches the panel. Unset selects rs-matter's best guess.
    #[serde(default)]
    matter_interface: Option<String>,
    /// Publish the zones the panel reports, as the appliance does, instead of only the
    /// configured lists. The configured zones become installer assignments.
    #[serde(default)]
    discover: bool,
    /// A second HomeKit endpoint for direct Apple Home pairing (discovery mode only).
    #[serde(default)]
    apple_home: Option<AppleEndpoint>,
    /// Carry the panel's Risco Cloud connection on a two-port host, instead of NAT.
    #[serde(default)]
    cloud_relay: Option<CloudRelayConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudRelayConfig {
    /// This host's address on the panel link, and the port the panel's cloud setting uses.
    listen: SocketAddr,
    #[serde(default = "risco_cloud_host")]
    upstream_host: String,
    #[serde(default = "risco_cloud_port")]
    upstream_port: u16,
}
fn risco_cloud_host() -> String {
    "riscocloud.com".into()
}
fn risco_cloud_port() -> u16 {
    33000
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppleEndpoint {
    #[serde(default)]
    allow_control: bool,
}

pub(crate) fn private(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        !metadata.is_symlink() && metadata.permissions().mode() & 0o077 == 0,
        "expected private state files"
    );
    Ok(())
}

/// Local bench observer. Every sample uses the service and value the HAP frontend will read.
fn write_sample(zones: &Zones, id: u16, output: &mut impl Write) -> io::Result<()> {
    let zone = zones.get(id).expect("configured zone");
    if let Some((service, sample)) = zone.homekit() {
        let (service, characteristic) = service.types();
        let entry = serde_json::json!({
            "zone": id, "name": zone.config.name, "service": service,
            "characteristic": characteristic, "sample": sample,
        });
        serde_json::to_writer(&mut *output, &entry)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let dir = PathBuf::from(args.next().context("expected state directory")?);
    let mode = match args.next() {
        None => "serve",
        Some(flag) if flag == "--observe-homekit" => "observe",
        Some(flag) if flag == "--inventory" => "inventory",
        _ => anyhow::bail!("expected STATE_DIR [--observe-homekit|--inventory]"),
    };
    let inspect = mode == "observe";
    ensure!(args.next().is_none(), "unexpected argument");
    private(&dir)?;
    let lock = File::open(&dir)?;
    lock.try_lock().context("instance already in use")?;
    let path = dir.join("bridge.json");
    private(&path)?;
    let cfg: Config = serde_json::from_reader(File::open(path)?)?;
    ensure!(
        cfg.instance_id.len() == 24 && cfg.instance_id.bytes().all(|b| b.is_ascii_hexdigit()),
        "instance_id must contain 24 hex digits"
    );
    let mut zones = Zones::new(cfg.contact_zones.clone(), cfg.sensor_zones.clone())?;
    let path = dir.join("panel-code");
    private(&path)?;
    let code = fs::read_to_string(path)?;
    if mode == "inventory" {
        let mut panel =
            risco_local::Session::connect(cfg.panel_address, &cfg.panel_serial, code.trim())
                .await?;
        let inventory = panel.discover(&Default::default(), |_| Ok(())).await?;
        panel.disconnect().await?;
        serde_json::to_writer_pretty(io::stdout().lock(), &inventory)?;
        println!();
        return Ok(());
    }
    if let Some(relay) = &cfg.cloud_relay {
        // Only the configured panel is served; the relay runs for the life of the service.
        let at = relay.listen;
        let relay = matter_risco::relay::CloudRelay {
            upstream_host: relay.upstream_host.clone(),
            upstream_port: relay.upstream_port,
            ..matter_risco::relay::CloudRelay::risco_cloud(cfg.panel_address.ip())
        };
        tokio::spawn(async move { relay.run(at).await });
    }
    if cfg.discover && mode == "serve" {
        let hk = cfg
            .homekit
            .context("discovery mode needs a homekit section")?;
        let mut assignments = cfg.sensor_zones;
        for id in cfg.contact_zones {
            ensure!(
                assignments
                    .insert(
                        id,
                        matter_risco::zones::ZoneConfig {
                            kind: matter_risco::zones::SensorKind::Contact,
                            name: format!("Contact {id}"),
                            battery_powered: false,
                        }
                    )
                    .is_none(),
                "zone {id} is configured twice"
            );
        }
        let profile = Profile {
            generation: 0,
            apple_home: cfg.apple_home.map(|a| AppleHome {
                enabled: true,
                setup_code: String::new(),
                allow_control: a.allow_control,
            }),
            matter: Some(MatterSetup {
                passcode: cfg.passcode,
                discriminator: cfg.discriminator,
            }),
            panel: Panel {
                host: cfg.panel_address.ip().to_string(),
                port: cfg.panel_address.port(),
                pin: code.trim().to_owned(),
                serial: cfg.panel_serial,
            },
            zones: assignments,
            partition: hk.partition_id,
            active: true,
            allow_control: hk.allow_partition_control,
            instance: cfg.instance_id,
            homekit_code: String::new(),
            configuration_number: hk.configuration_number,
            panel_port: None,
        };
        return discover::run(
            &dir,
            profile,
            hk,
            cfg.matter_port,
            cfg.matter_interface.as_deref(),
        )
        .await;
    }
    let settings = Settings {
        address: cfg.panel_address,
        expected_serial: cfg.panel_serial,
        zones: zones.ids(),
    };
    let contacts = zones.matter_sensors();
    let serve_matter = !inspect && !contacts.is_empty();
    ensure!(
        inspect || serve_matter || cfg.homekit.is_some(),
        "enable HomeKit or configure a Matter-compatible sensor"
    );
    let (tx, rx) = watch::channel(contacts);
    let hk = match cfg.homekit.as_ref() {
        Some(h) if !inspect => {
            Some(matter_risco::homekit::start(&dir, h, &zones, &cfg.instance_id).await?)
        }
        _ => None,
    };
    let partition = hk
        .as_ref()
        .and_then(|_| cfg.homekit.as_ref().map(|h| h.partition_id));
    let (stop, mut stopping) = watch::channel(false);
    let radio = async {
        let mut retry = risco_local::ReconnectDelay::default();
        if inspect {
            for &id in &settings.zones {
                write_sample(&zones, id, &mut io::stdout())?;
            }
        }
        loop {
            let (commands, mut requests) = tokio::sync::mpsc::channel(1);
            if *stopping.borrow() {
                return Ok(());
            }
            let result: io::Result<()> = async {
                let mut session = risco_local::Session::connect(
                    settings.address,
                    &settings.expected_serial,
                    code.trim(),
                )
                .await?;
                let stopped = session
                    .monitor_until(
                        &settings.zones,
                        partition,
                        &mut requests,
                        false,
                        async {
                            let _ = stopping.wait_for(|requested| *requested).await;
                        },
                        |obs| {
                            if let Some(h) = &hk {
                                h.diagnostic_observation(obs);
                            }
                            if let (Some(h), risco_local::Observation::Partition(state)) =
                                (&hk, obs)
                            {
                                h.partition(Some(state), Some(&commands));
                            }
                            if let Some(id) = zones.update(obs) {
                                if let Some(h) = &hk {
                                    h.zone(id, &zones);
                                }
                                tx.send_if_modified(|contacts| zones.update_matter(id, contacts));
                                if inspect {
                                    write_sample(&zones, id, &mut io::stdout())?;
                                }
                            }
                            Ok(())
                        },
                    )
                    .await;
                if session.snapshot_complete() {
                    retry.connected();
                }
                if stopped? {
                    session.disconnect().await?;
                }
                Ok(())
            }
            .await;
            zones.offline();
            drop(requests);
            if let Some(h) = &hk {
                h.partition(None, None);
                h.diagnostics_offline(&zones);
                for &id in &settings.zones {
                    h.zone(id, &zones);
                }
            }
            tx.send_modify(|v| v.values_mut().for_each(|s| s.1 = None));
            if inspect {
                for &id in &settings.zones {
                    write_sample(&zones, id, &mut io::stdout())?;
                }
            }
            if *stopping.borrow() {
                return result.map_err(Into::into);
            }
            if let Err(err) = result {
                eprintln!("local panel session ended: {:?}", err.kind());
                if matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
                ) {
                    return Err(err.into());
                }
            }
            tokio::select! {
                _ = stopping.changed() => return Ok(()),
                _ = tokio::time::sleep(retry.next_delay()) => (),
            }
        }
    };
    let serve = async {
        if !serve_matter {
            return std::future::pending::<Result<()>>().await;
        }
        matter_contacts::serve_sensors_on(
            &dir,
            Commissioning {
                instance: &cfg.instance_id,
                passcode: cfg.passcode,
                discriminator: cfg.discriminator,
                port: cfg.matter_port,
            },
            rx,
            cfg.matter_interface.as_deref(),
        )
        .await
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let undiscoverable = async {
        match &hk {
            Some(h) => h.server.advertiser_stopped().await,
            None => std::future::pending().await,
        }
    };
    let result = {
        tokio::pin!(radio);
        let finishing = tokio::select! {
            r = &mut radio => Ok(Some(r)),
            r = serve => r.map(|_| None),
            r = tokio::signal::ctrl_c() => r.map(|_| None).map_err(Into::into),
            _ = term.recv() => Ok(None),
            () = undiscoverable => Err(anyhow::anyhow!("HomeKit advertising stopped")),
        };
        match finishing {
            Ok(Some(result)) => result,
            reason => {
                stop.send_replace(true);
                let cleanup = radio.await;
                reason.and(cleanup)
            }
        }
    };
    if let Some(h) = hk {
        let closed = h.server.shutdown().await;
        // The reason for stopping matters more than a failure to retract.
        result?;
        closed?;
        return Ok(());
    }
    result
}
