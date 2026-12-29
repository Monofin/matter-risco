//! The Linux service in discovery mode: the same supervisor, catalogue and zone
//! management as the appliance, with state in files and management on a Unix socket.
use anyhow::{Context, Result, ensure};
use hap_ip::mdns::MdnsAdvertiser;
use matter_contacts::Commissioning;
use matter_risco::{
    appliance::{
        self, CatalogueStore, Platform, Profile, Request, ResetRequest, Store, apple_endpoint,
        format_reply, parse_request,
    },
    catalogue::Catalogue,
    homekit::{HomeKit, HomeKitConfig, open_pairings, start_with_store},
    zones::Zones,
};
use std::{
    cell::RefCell,
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::{mpsc, oneshot, watch},
};

const CATALOGUE: &str = "catalogue.json";
const SOCKET: &str = "control.sock";

/// The catalogue is written to a temporary file and renamed, so a crash keeps the old one.
struct FileCatalogue(PathBuf);
impl CatalogueStore for FileCatalogue {
    fn save(&mut self, next: &Catalogue) -> Result<()> {
        let tmp = self.0.with_extension("json.tmp");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(next)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.0)?;
        Ok(())
    }
}

pub fn load_catalogue(dir: &Path, profile: &Profile) -> Result<Store> {
    let path = dir.join(CATALOGUE);
    let catalogue = if path.try_exists()? {
        crate::private(&path)?;
        serde_json::from_slice(&fs::read(&path)?).context("unreadable catalogue.json")?
    } else {
        Catalogue::seed(&profile.zones, profile.configuration_number)
    };
    Ok(Store::new(catalogue, Box::new(FileCatalogue(path))))
}

pub struct Linux<'a> {
    pub dir: &'a Path,
    pub profile: &'a Profile,
    pub advertiser: Arc<dyn MdnsAdvertiser>,
    pub matter_port: u16,
    pub matter_interface: Option<&'a str>,
}

#[async_trait::async_trait(?Send)]
impl Platform for Linux<'_> {
    async fn endpoints(&self, config: &HomeKitConfig, zones: &Zones) -> Result<Vec<HomeKit>> {
        let instance = &self.profile.instance;
        let pairing = open_pairings(self.dir, "hap-pairings.json", "homekit-code")?;
        let hap =
            start_with_store(config, zones, instance, pairing, self.advertiser.clone()).await?;
        let mut endpoints = vec![hap];
        if let Some(apple) = self.profile.apple() {
            let result: Result<HomeKit> = async {
                let native = apple_endpoint(config, apple, instance);
                let pairing = open_pairings(self.dir, "apple-pairings.json", "apple-homekit-code")?;
                start_with_store(
                    &native,
                    zones,
                    &format!("{instance}-apple"),
                    pairing,
                    self.advertiser.clone(),
                )
                .await
            }
            .await;
            match result {
                Ok(hap) => endpoints.push(hap),
                Err(err) => println!("Apple Home endpoint could not start: {err:#}"),
            }
        }
        Ok(endpoints)
    }

    async fn matter(&self, readings: watch::Receiver<matter_contacts::Readings>) -> Result<()> {
        let Some(setup) = &self.profile.matter else {
            return std::future::pending().await;
        };
        matter_contacts::serve_sensors_on(
            self.dir,
            Commissioning {
                instance: &self.profile.instance,
                passcode: setup.passcode,
                discriminator: setup.discriminator,
                port: self.matter_port,
            },
            readings,
            self.matter_interface,
        )
        .await
    }
}

/// Serve the management protocol to local clients, one connection at a time.
/// The state directory is 0700, so only the service user can reach the socket.
pub async fn control_socket(dir: &Path, requests: mpsc::Sender<Request>) -> Result<()> {
    let path = dir.join(SOCKET);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            meta.file_type().is_socket(),
            "{SOCKET} exists and is not a socket"
        );
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read.take(64 * 1024)).lines();
        // An idle or silent client must not hold management forever.
        while let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(120), lines.next_line()).await
        {
            let Some((token, op)) = parse_request(line.trim_end().as_bytes()) else {
                continue;
            };
            let (reply, done) = oneshot::channel();
            if requests.send((op, reply)).await.is_err() {
                return Ok(());
            }
            if let Ok(value) = done.await {
                let mut out = format_reply(token, &value);
                out.push('\n');
                if write.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Log out of the panel before exiting, so the next session (or the appliance) can log in.
pub async fn log_out(resets: &mpsc::Sender<ResetRequest>) {
    let (tx, rx) = oneshot::channel();
    if resets.try_send(tx).is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(25), rx).await;
    }
}

pub async fn run(
    dir: &Path,
    profile: Profile,
    base: HomeKitConfig,
    matter_port: u16,
    matter_interface: Option<&str>,
) -> Result<()> {
    let store = RefCell::new(load_catalogue(dir, &profile)?);
    let (topology, mut changed) = watch::channel(store.borrow().catalogue.number);
    let (reset_tx, mut resets) = mpsc::channel(1);
    let (request_tx, requests) = mpsc::channel(1);
    let platform = Linux {
        dir,
        profile: &profile,
        advertiser: matter_risco::homekit::advertiser(&base, &profile.instance)?,
        matter_port,
        matter_interface,
    };
    let supervisor =
        appliance::supervise(&profile, base, &store, &mut changed, &mut resets, &platform);
    let management = appliance::manage(
        &store,
        &profile,
        topology,
        reset_tx.clone(),
        requests,
        || None,
    );
    let socket = control_socket(dir, request_tx);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::pin!(supervisor);
    let stop = async {
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.map_err(anyhow::Error::from),
            _ = term.recv() => Ok(()),
            () = platform.advertiser.stopped() => {
                Err(anyhow::anyhow!("HomeKit advertising stopped"))
            }
        }
    };
    let background = async {
        tokio::join!(management, async {
            if let Err(err) = socket.await {
                println!("Zone management socket stopped: {err:#}");
            }
        });
        std::future::pending::<()>().await
    };
    tokio::select! {
        result = &mut supervisor => result,
        () = background => unreachable!(),
        signal = stop => {
            // Keep the supervisor running while it logs out.
            tokio::select! {
                result = &mut supervisor => result?,
                () = log_out(&reset_tx) => (),
            }
            let _ = fs::remove_file(dir.join(SOCKET));
            signal
        }
    }
}
