"""Expose panel indications on the existing HomeKit Device registry devices."""

from homeassistant.components.binary_sensor import BinarySensorEntity
from homeassistant.const import EntityCategory
from homeassistant.helpers import entity_registry as er
from homeassistant.helpers.update_coordinator import CoordinatorEntity
from .const import FIELDS


async def async_setup_entry(hass, entry, async_add_entities):
    status = entry.runtime_data
    flags = [
        Flag(status, key, accessory, field)
        for key, (accessory, field) in status.fields.items()
    ]
    ids = {flag.unique_id for flag in flags}
    registry = er.async_get(hass)
    for prior in er.async_entries_for_config_entry(registry, entry.entry_id):
        if prior.unique_id not in ids:
            registry.async_remove(prior.entity_id)
    async_add_entities(flags)


class Flag(CoordinatorEntity, BinarySensorEntity):
    _attr_has_entity_name = True
    _attr_entity_category = EntityCategory.DIAGNOSTIC

    def __init__(self, status, key, accessory, field):
        super().__init__(status)
        self.key = key
        self._attr_name, self._attr_device_class = FIELDS[field]
        self._attr_unique_id = f"{status.conn.unique_id}-{accessory.aid}-{field}"
        self._attr_device_info = status.conn.device_info_for_accessory(accessory)

    @property
    def available(self):
        return (
            super().available
            and self.coordinator.conn.available
            and self.coordinator.values[self.key] is not None
        )

    @property
    def is_on(self):
        return self.coordinator.values[self.key]
