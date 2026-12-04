//! Installer data is accepted as a complete snapshot; connection health is kept separately.
use crate::homekit::PartialSet;
use crate::zones::{ZoneConfig, installed_definitions};
use risco_local::inventory::Inventory;
use sensor_state::SensorKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize, Deserialize)]
pub struct Catalogue {
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    partial_sets: BTreeMap<u16, PartialSet>,
    #[serde(default)]
    edits: BTreeMap<u16, Option<SensorKind>>,
    #[serde(default)]
    bypass_switches: BTreeSet<u16>,
    pub inventory: Inventory,
    pub published: BTreeMap<u16, ZoneConfig>,
    pub number: u16,
    reviewed_revision: u16,
    suspended: BTreeSet<u16>,
}

impl Catalogue {
    pub fn partial_set(&self, id: u16) -> PartialSet {
        self.partial_sets.get(&id).copied().unwrap_or_default()
    }

    pub fn set_partial(
        &self,
        id: u16,
        expected: PartialSet,
        value: PartialSet,
    ) -> Result<Option<Self>, &'static str> {
        if self.partial_set(id) != expected {
            return Err("Mapping changed; refresh before saving");
        }
        if value == expected {
            return Ok(None);
        }
        let mut next = self.clone();
        next.partial_sets.insert(id, value);
        next.number = next.number.checked_add(1).unwrap_or(1);
        Ok(Some(next))
    }

    pub fn seed(assignments: &BTreeMap<u16, ZoneConfig>, revision: u16) -> Self {
        Self {
            generation: 0,
            partial_sets: BTreeMap::new(),
            edits: BTreeMap::new(),
            bypass_switches: BTreeSet::new(),
            inventory: Inventory::new(),
            published: assignments.clone(),
            number: revision,
            reviewed_revision: revision,
            suspended: BTreeSet::new(),
        }
    }

    pub fn reconcile(
        &self,
        inventory: Inventory,
        partition: u16,
        assignments: &BTreeMap<u16, ZoneConfig>,
        revision: u16,
    ) -> Option<Self> {
        let mut suspended = self.suspended.clone();
        if self.reviewed_revision != revision {
            suspended.retain(|id| self.edits.contains_key(id));
        }
        for (&id, old) in &self.inventory {
            if ((self.reviewed_revision == revision && assignments.contains_key(&id))
                || self.edits.contains_key(&id))
                && inventory
                    .get(&id)
                    .is_none_or(|new| new.alarm_type != old.alarm_type || new.link != old.link)
            {
                suspended.insert(id);
            }
        }
        let published = self.project(&inventory, partition, assignments, &suspended);
        let mut bypass_switches = self.bypass_switches.clone();
        bypass_switches.retain(|id| {
            published.contains_key(id)
                && self
                    .inventory
                    .get(id)
                    .zip(inventory.get(id))
                    .is_some_and(|(old, new)| {
                        old.link == new.link
                            && old.alarm_type == new.alarm_type
                            && old.partitions == new.partitions
                    })
        });
        let changed = published != self.published || bypass_switches != self.bypass_switches;
        if !changed
            && self.generation != 0
            && inventory == self.inventory
            && revision == self.reviewed_revision
            && suspended == self.suspended
        {
            return None;
        }
        let mut next = Self {
            bypass_switches,
            edits: self.edits.clone(),
            partial_sets: self.partial_sets.clone(),
            generation: self.generation + 1,
            inventory,
            published,
            suspended,
            reviewed_revision: revision,
            number: if changed {
                self.number.checked_add(1).unwrap_or(1)
            } else {
                self.number
            },
        };
        if !changed && next.status_zones(partition) != self.status_zones(partition) {
            next.number = self.number.checked_add(1).unwrap_or(1);
        }
        Some(next)
    }
}

impl Catalogue {
    fn project(
        &self,
        inventory: &Inventory,
        partition: u16,
        assignments: &BTreeMap<u16, ZoneConfig>,
        suspended: &BTreeSet<u16>,
    ) -> BTreeMap<u16, ZoneConfig> {
        let mut eligible = assignments.clone();
        for (&id, choice) in &self.edits {
            if let Some(kind) = choice {
                eligible
                    .entry(id)
                    .and_modify(|v| v.kind = *kind)
                    .or_insert(ZoneConfig {
                        kind: *kind,
                        name: String::new(),
                        battery_powered: false,
                    });
            }
        }
        eligible.retain(|id, _| !suspended.contains(id));
        let mut result = installed_definitions(inventory, partition, &eligible);
        result.retain(|id, _| !matches!(self.edits.get(id), Some(None)) || suspended.contains(id));
        result
    }

    pub fn review(
        &self,
        generation: u64,
        id: u16,
        kind: Option<SensorKind>,
        partition: u16,
        assignments: &BTreeMap<u16, ZoneConfig>,
    ) -> Result<Option<Self>, &'static str> {
        if generation != self.generation {
            return Err("Inventory changed; refresh before saving");
        }
        let zone = self
            .inventory
            .get(&id)
            .ok_or("Awaiting confirmed panel slot")?;
        if !zone.belongs_to(partition) {
            return Err("Outside the selected partition");
        }
        let automatic = match zone.alarm_type {
            27 => Some(SensorKind::WaterLeak),
            29 => Some(SensorKind::CarbonMonoxide),
            _ => None,
        };
        if automatic.is_some() && kind.is_some() && kind != automatic {
            return Err("Function conflicts with the panel type");
        }
        if self.edits.get(&id) == Some(&kind) && !self.suspended.contains(&id) {
            return Ok(None);
        }
        let mut next = self.clone();
        next.edits.insert(id, kind);
        next.suspended.remove(&id);
        next.published = next.project(&next.inventory, partition, assignments, &next.suspended);
        if next.published.get(&id).map(|z| z.kind) != self.published.get(&id).map(|z| z.kind) {
            next.bypass_switches.remove(&id);
        }
        if next.published != self.published
            || next.status_zones(partition) != self.status_zones(partition)
        {
            next.number = next.number.checked_add(1).unwrap_or(1);
        }
        next.generation += 1;
        Ok(Some(next))
    }

    pub fn status_zones(&self, partition: u16) -> BTreeMap<u16, String> {
        if self.generation == 0 && self.inventory.is_empty() {
            return self
                .published
                .iter()
                .map(|(&id, z)| (id, z.name.clone()))
                .collect();
        }
        self.inventory
            .iter()
            .filter(|(id, z)| z.belongs_to(partition) && self.edits.get(id) != Some(&None))
            .map(|(&id, z)| {
                (
                    id,
                    if z.name.is_empty() {
                        format!("Zone {id}")
                    } else {
                        z.name.clone()
                    },
                )
            })
            .collect()
    }
    pub fn bypass_switches(&self) -> &BTreeSet<u16> {
        &self.bypass_switches
    }

    pub fn expose_bypass(
        &self,
        generation: u64,
        partition: u16,
        id: u16,
        enabled: bool,
    ) -> Result<Option<Self>, &'static str> {
        if generation != self.generation {
            return Err("Inventory changed; refresh before saving");
        }
        if !self
            .inventory
            .get(&id)
            .is_some_and(|z| z.belongs_to(partition))
            || !self.published.contains_key(&id)
        {
            return Err("Select a published detector in this partition");
        }
        if self.bypass_switches.contains(&id) == enabled {
            return Ok(None);
        }
        let mut next = self.clone();
        if enabled {
            next.bypass_switches.insert(id);
        } else {
            next.bypass_switches.remove(&id);
        }
        next.generation += 1;
        next.number = next.number.checked_add(1).unwrap_or(1);
        Ok(Some(next))
    }

    pub fn page(&self, after: u16, partition: u16) -> serde_json::Value {
        use serde_json::json;
        use std::ops::Bound::{Excluded, Unbounded};
        let mut slots = self.inventory.range((Excluded(after), Unbounded));
        let rows: Vec<_> = slots
            .by_ref()
            .take(12)
            .map(|(&id, z)| {
                let kind = self.published.get(&id).map(|v| v.kind);
                let included = z.belongs_to(partition);
                let hidden = self.edits.get(&id) == Some(&None) && !self.suspended.contains(&id);
                json!({"id":id,"name":z.name,"alarm_type":z.alarm_type,"link":z.link,
                "partitions":z.partitions,"included":included,"kind":kind,"hidden":hidden,
                "bypass_switch":self.bypass_switches.contains(&id),"review":included && kind.is_none() && !hidden})
            })
            .collect();
        let next = slots
            .next()
            .and_then(|_| rows.last())
            .map(|row| row["id"].clone());
        json!({"generation":self.generation,"rows":rows,"next":next})
    }
}
