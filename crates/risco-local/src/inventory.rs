//! Read-only configuration discovery after panel authentication.
use super::{Observation, Session, invalid, observe};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledZone {
    pub name: String,
    pub alarm_type: u16,
    pub link: Option<String>,
    pub partitions: String,
}

pub type Inventory = BTreeMap<u16, InstalledZone>;

impl InstalledZone {
    pub fn belongs_to(&self, partition: u16) -> bool {
        let Some(bit) = partition.checked_sub(1) else {
            return false;
        };
        self.partitions
            .as_bytes()
            .get(usize::from(bit / 4))
            .and_then(|&b| char::from(b).to_digit(16))
            .is_some_and(|n| n & (1 << (bit % 4)) != 0)
    }
}

fn capacity(model: &str, firmware: &str) -> io::Result<u16> {
    Ok(match model {
        "RW032" => 32,
        "RW132" | "RW232" | "RW332" => 36,
        "RW432MPV" => 128,
        "RP432MP" => 512,
        "RP432" | "RP512" => {
            let mut v = firmware
                .split_whitespace()
                .next()
                .ok_or_else(invalid)?
                .split('.');
            let major = v
                .next()
                .ok_or_else(invalid)?
                .parse::<u16>()
                .map_err(|_| invalid())?;
            if model == "RP432" {
                if major >= 3 { 50 } else { 32 }
            } else {
                let mut version = [major, 0, 0, 0];
                for (i, word) in v.take(3).enumerate() {
                    version[i + 1] = word.parse().map_err(|_| invalid())?
                }
                if version >= [1, 2, 0, 7] { 128 } else { 64 }
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unknown Risco panel capacity",
            ));
        }
    })
}
impl Session {
    /// Only a complete inventory is returned. A failed read cannot be interpreted as a removal.
    pub async fn discover(
        &mut self,
        selected: &BTreeSet<u16>,
        mut emit: impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<Inventory> {
        if self
            .query("SSTT?", selected, &mut emit)
            .await?
            .contains('I')
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "panel programming in progress",
            ));
        }
        let raw = self.query("PNLCNF", selected, &mut emit).await?;
        let model = raw.split(':').next().unwrap_or("").trim();
        let has_link = model.starts_with("RP");
        let fw = if matches!(model, "RP432" | "RP512") {
            self.query("FSVER?", selected, &mut emit).await?
        } else {
            String::new()
        };
        let mut result = Inventory::new();
        for id in 1..=capacity(model, &fw)? {
            let ty = self
                .query(&format!("ZTYPE*{id}?"), selected, &mut emit)
                .await?;
            let alarm_type = ty.trim().parse::<u16>().map_err(|_| invalid())?;
            if alarm_type == 0 {
                continue;
            }
            let link = if has_link {
                let l = self
                    .query(&format!("ZLNKTYP{id}?"), selected, &mut emit)
                    .await?;
                if l.trim() == "N" {
                    continue;
                }
                Some(l.trim().to_owned())
            } else {
                None
            };
            let flags = self
                .query(&format!("ZSTT*{id}?"), selected, &mut emit)
                .await?;
            observe(id, &flags)?; // Validate the reply. A lost sensor is still installed.
            if flags.ends_with('N') {
                continue;
            }
            let name = self
                .query(&format!("ZLBL*{id}?"), selected, &mut emit)
                .await?;
            let partitions = self
                .query(&format!("ZPART&*{id}?"), selected, &mut emit)
                .await?;
            let partitions = partitions.trim();
            if partitions.is_empty() || !partitions.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            result.insert(
                id,
                InstalledZone {
                    name: name.trim().to_owned(),
                    alarm_type,
                    link,
                    partitions: partitions.to_owned(),
                },
            );
        }
        if self.programming || self.rescan {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "configuration changed during discovery",
            ));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_and_firmware_set_the_last_slot() {
        assert_eq!(capacity("RP512", "1.2.0.6").unwrap(), 64);
        assert_eq!(capacity("RP512", "1.2.0.7").unwrap(), 128);
        assert_eq!(capacity("RP432MP", "").unwrap(), 512);
        assert!(capacity("RP432", "").is_err());
        assert!(capacity("unknown", "").is_err());
    }
    #[test]
    fn partition_one_is_in_the_first_nibble() {
        let z = InstalledZone {
            name: String::new(),
            alarm_type: 5,
            link: None,
            partitions: "18".into(),
        };
        assert!(z.belongs_to(1) && z.belongs_to(8));
        assert!(!z.belongs_to(5) && !z.belongs_to(0));
    }
}
