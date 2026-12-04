"""Read-only characteristics from the Risco bridge's manufacturer service."""

from homeassistant.components.binary_sensor import BinarySensorDeviceClass as Class

DOMAIN = "risco_bridge_status"
SUFFIX = "-9921-4C72-BD75-74A5ED4F5EB3"
SERVICE = "8ED30000" + SUFFIX
FIELDS = {
    "8ED30001": ("Zone armed", None),
    "8ED30002": ("Zone alarmed", None),
    "8ED30010": ("Low battery trouble", Class.BATTERY),
    "8ED30011": ("AC trouble", Class.PROBLEM),
    "8ED30012": ("Monitoring station 1 trouble", Class.PROBLEM),
    "8ED30013": ("Monitoring station 2 trouble", Class.PROBLEM),
    "8ED30014": ("Monitoring station 3 trouble", Class.PROBLEM),
    "8ED30015": ("Phone line trouble", Class.PROBLEM),
    "8ED30016": ("Clock trouble", Class.PROBLEM),
    "8ED30017": ("Box tamper", Class.TAMPER),
}


def fields(conn):
    for accessory in conn.entity_map.accessories:
        for service in accessory.services:
            if service.type.upper() != SERVICE:
                continue
            for char in service.characteristics:
                label, sep, suffix = char.type.upper().partition("-")
                if sep + suffix == SUFFIX and label in FIELDS:
                    yield (accessory.aid, char.iid), (accessory, label)
