use anyhow::{ensure, Context, Result};
use esp_idf_svc::partition::EspPartition;
use matter_risco::zones::ZoneConfig;
use serde::Deserialize;
use std::collections::BTreeMap;
use zeroize::Zeroizing;

#[derive(Deserialize)]
pub struct Panel {
    pub host: String,
    pub port: u16,
    pub pin: String,
    pub serial: String,
}
#[derive(Deserialize)]
pub struct MatterSetup {
    pub passcode: u32,
    pub discriminator: u16,
}
#[derive(Deserialize)]
pub struct AppleHome {
    pub enabled: bool,
    pub setup_code: String,
    pub allow_control: bool,
}
#[derive(Deserialize)]
pub struct Profile {
    #[serde(skip)]
    pub generation: u32,
    pub apple_home: Option<AppleHome>,
    pub matter: Option<MatterSetup>,
    pub panel: Panel,
    pub zones: BTreeMap<u16, ZoneConfig>,
    pub partition: u16,
    pub active: bool,
    pub allow_control: bool,
    pub instance: String,
    pub homekit_code: String,
    pub configuration_number: u16,
}
const BANK: usize = 8192;
fn decode(bank: &[u8]) -> Option<(u32, Profile)> {
    if bank.get(..8)? != b"RISCOP01" {
        return None;
    }
    let word = |i| u32::from_le_bytes(bank[i..i + 4].try_into().unwrap());
    let generation = word(8);
    if generation == 0 {
        return None;
    }
    let data = bank.get(20..20usize.checked_add(word(12) as usize)?)?;
    let mut crc = crc32fast::Hasher::new();
    crc.update(&bank[8..16]);
    crc.update(data);
    if crc.finalize() != word(16) {
        return None;
    }
    Some((generation, serde_json::from_slice(data).ok()?))
}
pub fn load() -> Result<Profile> {
    // This is the sole read handle. USB provisioning runs only with firmware stopped.
    let mut part =
        unsafe { EspPartition::new("risco_profile")? }.context("USB profile partition missing")?;
    ensure!(part.size() == 2 * BANK, "invalid profile partition");
    let mut buf = Zeroizing::new(vec![0; BANK]);
    let mut latest = None;
    for offset in [0, BANK] {
        part.read(offset, &mut buf)?;
        if let Some(next) = decode(&buf) {
            if latest.as_ref().is_none_or(|(n, _)| next.0 > *n) {
                latest = Some(next)
            }
        }
    }
    let (generation, mut profile) = latest.context("waiting for a USB configuration")?;
    ensure!(
        profile.instance.len() == 24
            && profile.instance.bytes().all(|b| b.is_ascii_hexdigit())
            && profile.partition > 0,
        "invalid USB profile"
    );
    profile.generation = generation;
    Ok(profile)
}
