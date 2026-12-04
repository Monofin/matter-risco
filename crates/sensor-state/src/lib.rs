//! Latest confirmed observations, keyed by the source's stable contact ID.
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactState {
    Open,
    Closed,
}

/// A missing observation denotes an unavailable contact. Each frontend decides
/// how to communicate that condition to its controller.
pub type Contacts = BTreeMap<u16, Option<ContactState>>;

/// Physical detector function, assigned from installation records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorKind {
    Contact,
    Door,
    Window,
    Motion,
    /// Installed detector is a passive infrared motion sensor.
    Pir,
    Vibration,
    Smoke,
    Heat,
    WaterLeak,
    CarbonMonoxide,
}

impl SensorKind {
    pub fn is_contact(self) -> bool {
        matches!(self, Self::Contact | Self::Door | Self::Window)
    }
}

/// The electrical input and battery flag come from the same panel observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoneReading {
    pub bypassed: bool,
    pub active: bool,
    /// The panel separately reports whether this zone is causing an alarm.
    pub alarmed: bool,
    pub low_battery: bool,
}
