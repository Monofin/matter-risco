"""Attach diagnostics to HA's existing, encrypted HomeKit Device session."""

import logging
from datetime import timedelta
from itertools import batched
from homeassistant.components.homekit_controller.const import KNOWN_DEVICES
from homeassistant.config_entries import ConfigEntryState
from homeassistant.core import callback
from homeassistant.exceptions import ConfigEntryNotReady
from homeassistant.helpers.update_coordinator import DataUpdateCoordinator, UpdateFailed
from aiohomekit.exceptions import HomeKitException
from .const import DOMAIN, fields


class Status(DataUpdateCoordinator):
    def __init__(self, hass, entry, conn):
        super().__init__(
            hass,
            logging.getLogger(__name__),
            name=DOMAIN,
            config_entry=entry,
            update_interval=timedelta(minutes=1),
        )
        self.conn = conn
        self.fields = dict(fields(conn))
        self.values = dict.fromkeys(self.fields)
        self.versions = dict.fromkeys(self.fields, 0)

    @staticmethod
    def value(row):
        value = row.get("value")
        if row.get("status", 0) == 0 and type(value) in (int, bool) and value in (0, 1):
            return bool(value)
        return None

    @callback
    def event(self, rows):
        changed = False
        for key in self.fields.keys() & rows.keys():
            value = self.value(rows[key])
            self.versions[key] += 1
            changed |= self.values[key] != value
            self.values[key] = value
        if changed:
            self.async_update_listeners()

    async def _async_update_data(self):
        try:
            for batch in batched(self.fields, 40):
                before = {k: self.versions[k] for k in batch}
                rows = await self.conn.pairing.get_characteristics(batch)
                for k in batch:
                    if before[k] == self.versions[k]:
                        self.values[k] = self.value(rows.get(k, {}))
        except (HomeKitException, OSError, TimeoutError) as e:
            raise UpdateFailed("Could not read Risco diagnostics") from e
        return self.values


async def async_setup_entry(hass, entry):
    source = hass.config_entries.async_get_entry(entry.data["source"])
    if not source or source.state is not ConfigEntryState.LOADED:
        raise ConfigEntryNotReady("Waiting for the paired HomeKit Device bridge")
    conn = hass.data.get(KNOWN_DEVICES, {}).get(source.data["AccessoryPairingID"])
    if not conn:
        raise ConfigEntryNotReady("HomeKit session is unavailable")
    status = Status(hass, entry, conn)
    if not status.fields:
        raise ConfigEntryNotReady(
            "Bridge diagnostics missing from accessory description"
        )
    keys = set(status.fields)
    stop = conn.pairing.dispatcher_connect(status.event)
    try:
        # Register for changes before taking the initial snapshot.
        failures = await conn.pairing.subscribe(keys)
        if failures is None or any(r.get("status") for r in failures.values()):
            raise ConfigEntryNotReady("Bridge refused diagnostic subscriptions")
        await status.async_config_entry_first_refresh()
        entry.runtime_data = status
        await hass.config_entries.async_forward_entry_setups(entry, ["binary_sensor"])
    except BaseException:
        stop()
        try:
            await conn.pairing.unsubscribe(keys)
        except (HomeKitException, OSError, TimeoutError):
            pass
        raise
    entry.async_on_unload(stop)

    @callback
    def reload():
        if not hass.is_stopping:
            hass.config_entries.async_schedule_reload(entry.entry_id)

    @callback
    def availability():
        # Invalidate old observations across a disconnected interval.
        if not conn.available:
            status.event(dict.fromkeys(keys, {}))
        else:
            entry.async_create_task(
                hass, status.async_request_refresh(), "Refresh Risco status"
            )

    entry.async_on_unload(conn.async_subscribe_availability(availability))
    entry.async_on_unload(conn.async_subscribe_config_changed(reload))
    entry.async_on_unload(source.async_on_state_change(reload))
    return True


async def async_unload_entry(hass, entry):
    if not await hass.config_entries.async_unload_platforms(entry, ["binary_sensor"]):
        return False
    status = entry.runtime_data
    try:
        await status.conn.pairing.unsubscribe(set(status.fields))
    except (HomeKitException, OSError, TimeoutError):
        pass
    return True
