"""Select an already-paired HomeKit Device bridge."""

import voluptuous as vol
from homeassistant import config_entries
from homeassistant.components.homekit_controller.const import KNOWN_DEVICES
from .const import DOMAIN, fields


class Flow(config_entries.ConfigFlow, domain=DOMAIN):
    VERSION = 1

    async def async_step_user(self, user_input=None):
        devices = self.hass.data.get(KNOWN_DEVICES, {})
        choices = {
            e.entry_id: e.title
            for e in self.hass.config_entries.async_entries("homekit_controller")
            if (conn := devices.get(e.data.get("AccessoryPairingID")))
            and any(fields(conn))
        }
        if not choices:
            return self.async_abort(reason="no_bridge")
        if user_input and (source := user_input["source"]) in choices:
            await self.async_set_unique_id(source)
            self._abort_if_unique_id_configured()
            return self.async_create_entry(
                title=choices[source], data={"source": source}
            )
        return self.async_show_form(
            step_id="user",
            data_schema=vol.Schema({vol.Required("source"): vol.In(choices)}),
        )
