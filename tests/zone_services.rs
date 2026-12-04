use homekit_sensors::Value;
use matter_risco::zones::{ZoneConfig, Zones};
use risco_local::observe;
use sensor_state::{ContactState, SensorKind::*};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn panel_flags_reach_the_right_service_with_the_right_hap_format() {
    for (kind, ids, active, clear) in [
        (Door, ("80", "6A"), Value::Uint8(1), Value::Uint8(0)),
        (Window, ("80", "6A"), Value::Uint8(1), Value::Uint8(0)),
        (Pir, ("85", "22"), Value::Bool(true), Value::Bool(false)),
        (Motion, ("85", "22"), Value::Bool(true), Value::Bool(false)),
        (
            Vibration,
            ("85", "22"),
            Value::Bool(true),
            Value::Bool(false),
        ),
        (Smoke, ("87", "76"), Value::Uint8(1), Value::Uint8(0)),
        (WaterLeak, ("83", "70"), Value::Uint8(1), Value::Uint8(0)),
        (
            CarbonMonoxide,
            ("7F", "69"),
            Value::Uint8(1),
            Value::Uint8(0),
        ),
    ] {
        let mut zones = Zones::new(
            BTreeSet::new(),
            BTreeMap::from([(
                9,
                ZoneConfig {
                    kind,
                    name: "Detector".into(),
                    battery_powered: true,
                },
            )]),
        )
        .unwrap();
        for (flags, expected, battery) in [
            ("Ob", Some(active), Some(1)),
            ("a", Some(clear), Some(0)),
            ("L", None, None),
            ("OC", None, None),
            ("N", None, None),
            ("O", Some(active), Some(0)),
        ] {
            zones.update(observe(9, flags).unwrap());
            let (service, sample) = zones.get(9).unwrap().homekit().unwrap();
            assert_eq!(service.types(), ids);
            assert_eq!(sample.value, expected);
            assert_eq!(sample.low_battery, battery);
        }
        zones.offline();
        assert_eq!(zones.get(9).unwrap().homekit().unwrap().1.value, None);
    }
}

#[test]
fn legacy_contact_view_excludes_heat_and_shock() {
    let mut zones = Zones::new(
        BTreeSet::from([1]),
        BTreeMap::from([
            (
                2,
                ZoneConfig {
                    kind: Heat,
                    name: "Heat relay".into(),
                    battery_powered: false,
                },
            ),
            (
                3,
                ZoneConfig {
                    kind: Vibration,
                    name: "Shock".into(),
                    battery_powered: false,
                },
            ),
        ]),
    )
    .unwrap();
    let mut contacts = zones.contacts();
    assert_eq!(contacts.len(), 1);
    for id in zones.ids() {
        zones.update(observe(id, "Oab").unwrap());
        assert_eq!(zones.update_contact(id, &mut contacts), id == 1);
    }
    assert_eq!(contacts[&1], Some(ContactState::Open));
    assert!(zones.get(2).unwrap().homekit().is_none());
    assert!(zones.get(2).unwrap().reading().unwrap().active);
    assert!(zones.get(2).unwrap().reading().unwrap().alarmed);
    assert!(
        zones
            .get(3)
            .unwrap()
            .homekit()
            .unwrap()
            .1
            .low_battery
            .is_none()
    );
    assert!(zones.update(observe(4, "O").unwrap()).is_none());
}

#[test]
fn old_and_new_configuration_cannot_disagree_about_one_input() {
    let result = Zones::new(
        BTreeSet::from([4]),
        BTreeMap::from([(
            4,
            ZoneConfig {
                kind: Smoke,
                name: "Detector".into(),
                battery_powered: false,
            },
        )]),
    );
    assert!(result.is_err());
}

#[test]
fn topology_follows_panel_and_stale_detector_assignments_require_review() {
    use matter_risco::catalogue::Catalogue;
    use risco_local::inventory::{InstalledZone, Inventory};
    fn zone(name: &str, alarm_type: u16, partitions: &str) -> InstalledZone {
        InstalledZone {
            name: name.into(),
            alarm_type,
            partitions: partitions.into(),
            link: Some("E".into()),
        }
    }
    let overrides = BTreeMap::from([(
        2,
        ZoneConfig {
            name: "Old label".into(),
            kind: Smoke,
            battery_powered: false,
        },
    )]);
    let snapshot = Inventory::from([
        (2, zone("Ceiling", 14, "1")),
        (5, zone("Fire loop", 14, "1")),
        (12, zone("Other room", 29, "2")),
        (50, zone("Water", 27, "1")),
    ]);
    let cfg = Catalogue::seed(&overrides, 1)
        .reconcile(snapshot.clone(), 1, &overrides, 1)
        .unwrap();
    assert_eq!(cfg.published.keys().copied().collect::<Vec<_>>(), [2, 50]);
    assert_eq!(cfg.published[&2].name, "Ceiling");
    assert_eq!(cfg.published[&50].kind, WaterLeak);
    assert!(cfg.reconcile(snapshot.clone(), 1, &overrides, 1).is_none());
    let mut renamed = snapshot.clone();
    renamed.get_mut(&2).unwrap().name = "New label".into();
    let cfg = cfg.reconcile(renamed, 1, &overrides, 1).unwrap();
    assert_eq!(cfg.published[&2].name, "New label");
    let mut removed = snapshot.clone();
    removed.remove(&2);
    let cfg = cfg.reconcile(removed, 1, &overrides, 1).unwrap();
    let cfg = cfg.reconcile(snapshot.clone(), 1, &overrides, 1).unwrap();
    assert!(!cfg.published.contains_key(&2));
    let cfg = cfg.reconcile(snapshot, 1, &overrides, 2).unwrap();
    assert_eq!(cfg.published[&2].kind, Smoke);
}

#[test]
fn usb_review_follows_discovery_and_survives_restart() {
    use matter_risco::catalogue::Catalogue;
    use risco_local::inventory::{InstalledZone, Inventory};
    let assignments = BTreeMap::new();
    let snapshot = Inventory::from([(
        1,
        InstalledZone {
            name: "Ceiling".into(),
            alarm_type: 14,
            link: None,
            partitions: "1".into(),
        },
    )]);
    let initial = Catalogue::seed(&assignments, 4)
        .reconcile(snapshot.clone(), 1, &assignments, 4)
        .unwrap();
    assert_eq!(initial.page(0, 1)["rows"][0]["review"], true);
    assert!(
        initial
            .review(initial.generation, 1, Some(Smoke), 2, &assignments)
            .is_err()
    );
    let next = initial
        .review(initial.generation, 1, Some(Smoke), 1, &assignments)
        .unwrap()
        .unwrap();
    assert!(
        next.review(initial.generation, 1, Some(Heat), 1, &assignments)
            .is_err()
    );
    let restored: Catalogue = serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap();
    assert_eq!(restored.published[&1].kind, Smoke);
    assert!(
        restored
            .review(next.generation, 1, Some(Smoke), 1, &assignments)
            .unwrap()
            .is_none()
    );
    let hidden = restored
        .review(next.generation, 1, None, 1, &assignments)
        .unwrap()
        .unwrap();
    assert!(hidden.published.is_empty());
    assert_eq!(hidden.page(0, 1)["rows"][0]["hidden"], true);
    let removed = hidden
        .reconcile(Inventory::new(), 1, &assignments, 4)
        .unwrap();
    let back = removed.reconcile(snapshot, 1, &assignments, 5).unwrap();
    assert_eq!(back.page(0, 1)["rows"][0]["review"], true);
}

#[test]
fn partial_set_is_partition_scoped_and_survives_discovery_and_restart() {
    use matter_risco::{
        catalogue::Catalogue,
        homekit::PartialSet::{Night, Stay},
    };
    let assignments = BTreeMap::new();
    let before = Catalogue::seed(&assignments, 1);
    let night = before.set_partial(1, Stay, Night).unwrap().unwrap();
    assert_eq!(night.number, 2);
    assert!(night.set_partial(1, Stay, Night).is_err());
    assert!(night.set_partial(1, Night, Night).unwrap().is_none());
    let after = night
        .reconcile(Default::default(), 1, &assignments, 1)
        .unwrap();
    let restored: Catalogue = serde_json::from_slice(&serde_json::to_vec(&after).unwrap()).unwrap();
    assert_eq!(restored.partial_set(1), Night);
    assert_eq!(restored.partial_set(2), Stay);
}

#[test]
fn bypass_permission_follows_the_reviewed_detector() {
    use matter_risco::catalogue::Catalogue;
    use risco_local::inventory::{InstalledZone, Inventory};
    let assignments = BTreeMap::new();
    let inventory = Inventory::from([(
        7,
        InstalledZone {
            name: "Door".into(),
            alarm_type: 5,
            link: Some("E".into()),
            partitions: "1".into(),
        },
    )]);
    let c = Catalogue::seed(&assignments, 1)
        .reconcile(inventory.clone(), 1, &assignments, 1)
        .unwrap();
    assert!(c.expose_bypass(c.generation, 1, 7, true).is_err());
    let c = c
        .review(c.generation, 7, Some(Door), 1, &assignments)
        .unwrap()
        .unwrap();
    assert!(c.bypass_switches().is_empty());
    assert!(c.expose_bypass(c.generation, 2, 7, true).is_err());
    let allowed = c.expose_bypass(c.generation, 1, 7, true).unwrap().unwrap();
    assert_eq!(allowed.number, c.number + 1);
    let restored: Catalogue =
        serde_json::from_slice(&serde_json::to_vec(&allowed).unwrap()).unwrap();
    assert!(restored.bypass_switches().contains(&7));
    assert!(restored.expose_bypass(c.generation, 1, 7, false).is_err());
    let mut renamed = inventory.clone();
    renamed.get_mut(&7).unwrap().name = "New label".into();
    assert!(
        restored
            .reconcile(renamed, 1, &assignments, 1)
            .unwrap()
            .bypass_switches()
            .contains(&7)
    );
    let changed = restored
        .review(restored.generation, 7, Some(Pir), 1, &assignments)
        .unwrap()
        .unwrap();
    assert!(changed.bypass_switches().is_empty());
    let removed = restored
        .reconcile(Inventory::new(), 1, &assignments, 1)
        .unwrap();
    assert!(
        removed
            .reconcile(inventory, 1, &assignments, 1)
            .unwrap()
            .bypass_switches()
            .is_empty()
    );
}

#[test]
fn unclassified_slots_have_independent_diagnostics_and_follow_inventory() {
    use matter_risco::catalogue::Catalogue;
    use risco_local::inventory::{InstalledZone, Inventory};
    let base = Catalogue::seed(&BTreeMap::new(), 1);
    let slot = InstalledZone {
        name: "Unclassified".into(),
        alarm_type: 5,
        link: None,
        partitions: "1".into(),
    };
    let c = base
        .reconcile(Inventory::from([(7, slot.clone())]), 1, &BTreeMap::new(), 1)
        .unwrap();
    assert!(c.published.is_empty());
    assert_eq!(c.status_zones(1)[&7], "Unclassified");
    assert!(c.status_zones(2).is_empty());
    assert_ne!(c.number, base.number);
    let hidden = c
        .review(c.generation, 7, None, 1, &BTreeMap::new())
        .unwrap()
        .unwrap();
    assert!(hidden.status_zones(1).is_empty());
    assert_ne!(hidden.number, c.number);
    let removed = c
        .reconcile(Inventory::new(), 1, &BTreeMap::new(), 1)
        .unwrap();
    assert!(removed.status_zones(1).is_empty());
    assert_ne!(removed.number, c.number);
}
