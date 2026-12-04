use sensor_state::{ContactState, Contacts};
use tokio::sync::watch;

#[test]
fn independent_consumers_translate_the_same_physical_contact() {
    let (tx, homekit) = watch::channel(Contacts::from([(7, None)]));
    let matter = tx.subscribe();
    for (source, apple, ha) in [
        (Some(ContactState::Closed), Some(0), Some(true)),
        (Some(ContactState::Open), Some(1), Some(false)),
        (None, None, None),
    ] {
        tx.send_modify(|contacts| { contacts.insert(7, source); });
        assert_eq!(homekit.borrow()[&7].map(homekit_sensors::contact_sensor_state), apple);
        assert_eq!(matter.borrow()[&7].map(matter_contacts::boolean_state), ha);
    }
    drop(matter);
    tx.send_modify(|contacts| { contacts.insert(7, Some(ContactState::Closed)); });
    assert_eq!(homekit.borrow()[&7].map(homekit_sensors::contact_sensor_state), Some(0));
}
