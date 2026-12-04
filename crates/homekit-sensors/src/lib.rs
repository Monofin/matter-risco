//! Projection for the HomeKit Contact Sensor State characteristic (0x6A).
use sensor_state::ContactState;

pub fn contact_sensor_state(state: ContactState) -> u8 {
    match state {
        ContactState::Closed => 0, // Contact detected
        ContactState::Open => 1,   // Contact not detected
    }
}

use sensor_state::{SensorKind, ZoneReading};
use serde::Serialize;

/// Standard HAP short UUIDs. A service determines its mandatory characteristic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Contact,
    Motion,
    Smoke,
    Leak,
    CarbonMonoxide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Value {
    Bool(bool),
    Uint8(u8),
}

impl Service {
    pub fn for_sensor(kind: SensorKind) -> Option<Self> {
        Some(match kind {
            SensorKind::Contact | SensorKind::Door | SensorKind::Window => Self::Contact,
            SensorKind::Pir | SensorKind::Motion | SensorKind::Vibration => Self::Motion,
            SensorKind::Smoke => Self::Smoke,
            SensorKind::WaterLeak => Self::Leak,
            SensorKind::CarbonMonoxide => Self::CarbonMonoxide,
            // A threshold relay supplies neither a temperature nor smoke detection.
            SensorKind::Heat => return None,
        })
    }

    /// (Service type, primary characteristic type), in HAP short UUID notation.
    pub fn types(self) -> (&'static str, &'static str) {
        match self {
            Self::Contact => ("80", "6A"),
            Self::Motion => ("85", "22"),
            Self::Smoke => ("87", "76"),
            Self::Leak => ("83", "70"),
            Self::CarbonMonoxide => ("7F", "69"),
        }
    }

    pub fn sample(self, reading: Option<ZoneReading>, battery_powered: bool) -> Sample {
        let value = reading.map(|r| match self {
            Self::Motion => Value::Bool(r.active),
            Self::Contact => Value::Uint8(contact_sensor_state(if r.active {
                ContactState::Open
            } else {
                ContactState::Closed
            })),
            Self::Smoke | Self::Leak | Self::CarbonMonoxide => Value::Uint8(u8::from(r.active)),
        });
        Sample {
            value,
            // HAP StatusLowBattery (79), only on sensors that have a battery.
            low_battery: reading
                .filter(|_| battery_powered)
                .map(|r| u8::from(r.low_battery)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Sample {
    /// None requires a HAP communication error on read.
    pub value: Option<Value>,
    pub low_battery: Option<u8>,
}
