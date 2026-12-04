use anyhow::{Result, ensure};
use homekit_sensors::{Sample, Service};
use risco_local::Observation;
pub use sensor_state::SensorKind;
use sensor_state::{ContactState, Contacts, ZoneReading};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneConfig {
    pub kind: SensorKind,
    pub name: String,
    #[serde(default)]
    pub battery_powered: bool,
}

pub struct Zone {
    pub config: ZoneConfig,
    reading: Option<ZoneReading>,
}

impl Zone {
    pub fn reading(&self) -> Option<ZoneReading> {
        self.reading
    }

    pub fn homekit(&self) -> Option<(Service, Sample)> {
        let service = Service::for_sensor(self.config.kind)?;
        Some((
            service,
            service.sample(self.reading, self.config.battery_powered),
        ))
    }

    fn contact(&self) -> Option<ContactState> {
        self.reading.map(|r| {
            if r.active {
                ContactState::Open
            } else {
                ContactState::Closed
            }
        })
    }
}

pub struct Zones {
    sensors: BTreeMap<u16, Zone>,
    pub(crate) status_names: BTreeMap<u16, String>,
}

impl Zones {
    pub fn new(
        contacts: BTreeSet<u16>,
        mut definitions: BTreeMap<u16, ZoneConfig>,
    ) -> Result<Self> {
        for id in contacts {
            let old = definitions.insert(
                id,
                ZoneConfig {
                    kind: SensorKind::Contact,
                    name: format!("Contact {id}"),
                    battery_powered: false,
                },
            );
            ensure!(old.is_none(), "zone {id} is configured twice");
        }
        let mut zones = BTreeMap::new();
        for (id, config) in definitions {
            ensure!((1..=65533).contains(&id), "invalid zone ID");
            ensure!(
                !config.name.trim().is_empty(),
                "zone {id} needs a display name"
            );
            zones.insert(
                id,
                Zone {
                    config,
                    reading: None,
                },
            );
        }
        let names = zones
            .iter()
            .map(|(&id, z)| (id, z.config.name.clone()))
            .collect();
        Ok(Self {
            sensors: zones,
            status_names: names,
        })
    }

    pub fn set_status_zones(&mut self, names: BTreeMap<u16, String>) {
        self.status_names = names;
    }
    pub fn monitored_ids(&self) -> BTreeSet<u16> {
        self.status_names
            .keys()
            .chain(self.sensors.keys())
            .copied()
            .collect()
    }
    pub fn ids(&self) -> BTreeSet<u16> {
        self.sensors.keys().copied().collect()
    }
    pub fn get(&self, id: u16) -> Option<&Zone> {
        self.sensors.get(&id)
    }

    pub fn update(&mut self, observation: Observation) -> Option<u16> {
        let (id, reading) = match observation {
            Observation::Zone(z) => (
                z.id,
                z.available.then_some(ZoneReading {
                    active: z.open,
                    bypassed: z.bypassed,
                    alarmed: z.alarmed,
                    low_battery: z.low_battery,
                }),
            ),
            Observation::ZoneUnavailable(id) => (id, None),
            Observation::Partition(_) | Observation::System(_) => return None,
        };
        let zone = self.sensors.get_mut(&id)?;
        zone.reading = reading;
        Some(id)
    }

    pub fn offline(&mut self) {
        for zone in self.sensors.values_mut() {
            zone.reading = None;
        }
    }

    #[cfg(feature = "matter")]
    pub fn matter_sensors(&self) -> matter_contacts::Readings {
        self.sensors
            .iter()
            .filter_map(|(&id, z)| {
                Some((
                    id,
                    match z.config.kind {
                        k if k.is_contact() => (
                            matter_contacts::Detector::Contact,
                            z.contact().map(matter_contacts::boolean_state),
                        ),
                        SensorKind::Pir => {
                            (matter_contacts::Detector::Pir, z.reading.map(|r| r.active))
                        }
                        SensorKind::WaterLeak => {
                            (matter_contacts::Detector::Leak, z.reading.map(|r| r.active))
                        }
                        _ => return None,
                    },
                ))
            })
            .collect()
    }
    #[cfg(feature = "matter")]
    pub fn update_matter(&self, id: u16, values: &mut matter_contacts::Readings) -> bool {
        let Some((kind, value)) = values.get_mut(&id) else {
            return false;
        };
        let next = self.sensors[&id].reading.map(|r| {
            if *kind == matter_contacts::Detector::Contact {
                !r.active
            } else {
                r.active
            }
        });
        if *value == next {
            return false;
        }
        *value = next;
        true
    }
    pub fn contacts(&self) -> Contacts {
        self.sensors
            .iter()
            .filter(|(_, z)| z.config.kind.is_contact())
            .map(|(&id, z)| (id, z.contact()))
            .collect()
    }

    pub fn update_contact(&self, id: u16, contacts: &mut Contacts) -> bool {
        let Some(value) = contacts.get_mut(&id) else {
            return false;
        };
        let Some(zone) = self.sensors.get(&id) else {
            return false;
        };
        let next = zone.contact();
        if *value == next {
            return false;
        }
        *value = next;
        true
    }
}

/// Project installed inputs in one partition. A Risco alarm response such as "Fire"
/// describes what the panel does; only a confirmed detector can become a smoke sensor.
pub fn installed_definitions(
    inventory: &risco_local::inventory::Inventory,
    partition: u16,
    overrides: &BTreeMap<u16, ZoneConfig>,
) -> BTreeMap<u16, ZoneConfig> {
    inventory
        .iter()
        .filter(|(_, z)| z.belongs_to(partition))
        .filter_map(|(&id, z)| {
            let assigned = overrides.get(&id);
            let kind = match z.alarm_type {
                27 => SensorKind::WaterLeak,
                29 => SensorKind::CarbonMonoxide,
                _ => assigned?.kind,
            };
            Some((
                id,
                ZoneConfig {
                    kind,
                    name: if z.name.is_empty() {
                        format!("Zone {id}")
                    } else {
                        z.name.clone()
                    },
                    battery_powered: assigned.is_some_and(|o| o.battery_powered),
                },
            ))
        })
        .collect()
}
