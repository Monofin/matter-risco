use anyhow::{Context, Result, ensure};
use matter_contacts::Commissioning;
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
    time::Duration,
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
}

fn private(path: &Path) -> Result<()> {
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
    let mut zones = Zones::new(cfg.contact_zones, cfg.sensor_zones)?;
    let path = dir.join("panel-code");
    private(&path)?;
    let code = fs::read_to_string(path)?;
    if mode == "inventory" {
        let mut panel =
            risco_local::Session::connect(cfg.panel_address, &cfg.panel_serial, code.trim())
                .await?;
        let inventory = panel.discover(&Default::default(), |_| Ok(())).await?;
        serde_json::to_writer_pretty(io::stdout().lock(), &inventory)?;
        println!();
        return Ok(());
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
    let radio = async {
        if inspect {
            for &id in &settings.zones {
                write_sample(&zones, id, &mut io::stdout())?;
            }
        }
        loop {
            let (commands, mut requests) = tokio::sync::mpsc::channel(1);
            let result =
                risco_local::run_session(&settings, code.trim(), partition, &mut requests, |obs| {
                    if let Some(h) = &hk {
                        h.diagnostic_observation(obs);
                    }
                    if let (Some(h), risco_local::Observation::Partition(state)) = (&hk, obs) {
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
                })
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
            if let Err(err) = result {
                eprintln!("local panel session ended: {:?}", err.kind());
                if matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
                ) {
                    return Err(err.into());
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    let serve = async {
        if !serve_matter {
            return std::future::pending::<Result<()>>().await;
        }
        matter_contacts::serve_sensors(
            &dir,
            Commissioning {
                instance: &cfg.instance_id,
                passcode: cfg.passcode,
                discriminator: cfg.discriminator,
                port: cfg.matter_port,
            },
            rx,
        )
        .await
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = tokio::select! { r=radio=>r, r=serve=>r, r=tokio::signal::ctrl_c()=>Ok(r?), _=term.recv()=>Ok(()) };
    if let Some(h) = hk {
        h.server.shutdown().await?;
    }
    result
}
