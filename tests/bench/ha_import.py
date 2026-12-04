"""Import an ephemeral Rust bridge into a real, isolated HA Core instance."""

import asyncio
import json
import logging
import os
from pathlib import Path
import sys
import shutil
import tempfile
from types import MappingProxyType

from homeassistant import bootstrap, runner
from homeassistant.components.homekit_controller.const import KNOWN_DEVICES
from homeassistant.config_entries import ConfigEntry, ConfigEntryState
from homeassistant.helpers import entity_registry as er


async def reexport(hass, entity_ids, smoke_entity, signal_fd):
    from aiohomekit.characteristic_cache import CharacteristicCacheMemory
    from aiohomekit.controller.ip.controller import IpController
    from aiohomekit.controller.ip.discovery import IpDiscovery
    from aiohomekit.zeroconf import (
        HomeKitService,
        FeatureFlags,
        StatusFlags,
        Categories,
    )

    entry = ConfigEntry(
        domain="homekit",
        title="Bench export",
        source="user",
        version=1,
        minor_version=1,
        unique_id=None,
        data={
            "name": "Bench export",
            "port": 21064,
            "ip_address": "127.0.0.1",
            "advertise_ip": ["127.0.0.1"],
        },
        options={"filter": {"include_entities": entity_ids}},
        discovery_keys=MappingProxyType({}),
        subentries_data=[],
    )
    await hass.config_entries.async_add(entry)
    assert entry.state is ConfigEntryState.LOADED
    bridge = entry.runtime_data.homekit
    async with asyncio.timeout(15):
        while not bridge.driver or not bridge.driver.http_server.server:
            await asyncio.sleep(0.05)
    state = bridge.driver.state
    service = HomeKitService(
        "Bench export",
        state.mac,
        "HA",
        FeatureFlags(0),
        StatusFlags(1),
        1,
        1,
        Categories(2),
        "1.1",
        "_hap._tcp.local.",
        "127.0.0.1",
        ["127.0.0.1"],
        21064,
    )
    ctl = IpController(CharacteristicCacheMemory(), None)
    finish = await IpDiscovery(ctl, service).async_start_pairing("export-test")
    pairing = await finish(state.pincode.decode())
    try:
        accessories = await pairing.list_accessories_and_characteristics()
        found = {}
        for a in accessories:
            for srv in a["services"]:
                ty = srv["type"].upper().split("-")[0].lstrip("0")
                for char in srv["characteristics"]:
                    cid = char["type"].upper().split("-")[0].lstrip("0")
                    found[ty, cid] = a["aid"], char["iid"]
        assert ("87", "76") in found and ("49", "25") in found
        smoke = found["87", "76"]
        for value in (1, 0):
            os.write(signal_fd, str(value).encode("ascii"))
            async with asyncio.timeout(15):
                while (
                    not hass.states.is_state(smoke_entity, "on" if value else "off")
                    or (await pairing.get_characteristics([smoke]))[smoke].get("value")
                    != value
                ):
                    await asyncio.sleep(0.1)
        current, target = found["7E", "66"], found["7E", "67"]
        for value in [2, 3]:
            assert not await pairing.put_characteristics([(*target, value)])
            async with asyncio.timeout(15):
                while (await pairing.get_characteristics([current]))[current].get(
                    "value"
                ) != value:
                    await asyncio.sleep(0.1)
        print(
            "PASS second paired HAP client saw re-exported alarm, smoke and bypass switch; Night and Disarm round-tripped",
            flush=True,
        )
    finally:
        await pairing.close()


async def prove_triggers(hass, directory, registry, sensors, signal_fd):
    from homeassistant.core import callback

    (door,) = [
        s for s in sensors if s and s.attributes.get("device_class") == "opening"
    ]
    (pir,) = [
        s
        for s in sensors
        if s and s.attributes.get("device_class") == "motion" and "pir" in s.entity_id
    ]
    row = registry.async_get(door.entity_id)
    triggers = (
        {
            "trigger": "device",
            "domain": "binary_sensor",
            "type": "opened",
            "device_id": row.device_id,
            "entity_id": row.id,
        },
        {"trigger": "state", "entity_id": pir.entity_id, "to": "on"},
    )
    defs = [
        {
            "id": f"bench_{i}",
            "alias": f"Bench trigger {i}",
            "triggers": [t],
            "actions": [{"event": "risco_fixture_action", "event_data": {"index": i}}],
        }
        for i, t in enumerate(triggers)
    ]
    (directory / "automations.yaml").write_text(json.dumps(defs))
    await hass.services.async_call("automation", "reload", {}, blocking=True)
    seen = asyncio.Queue()

    @callback
    def fired(event):
        seen.put_nowait(event.data["index"])

    stop = hass.bus.async_listen("risco_fixture_action", fired)
    try:
        for i, b in enumerate((b"D", b"M")):
            os.write(signal_fd, b)
            assert await asyncio.wait_for(seen.get(), 10) == i
    finally:
        stop()
    print(
        "PASS HA opened device trigger and PIR on-state trigger fired independent actions",
        flush=True,
    )


async def prove_status(hass, source, signal_fd, wait_state):
    # Use the same config flow a user opens after pairing the standard HAP bridge.
    result = await hass.config_entries.flow.async_init(
        "risco_bridge_status", context={"source": "user"}
    )
    assert result["type"] == "form", result["type"]
    result = await hass.config_entries.flow.async_configure(
        result["flow_id"], {"source": source.entry_id}
    )
    assert result["type"] == "create_entry"
    await hass.async_block_till_done()
    entry = result["result"]
    assert entry.state is ConfigEntryState.LOADED, entry.state
    registry = er.async_get(hass)

    def flag(aid, field):
        uid = f"{source.data['AccessoryPairingID']}-{aid}-8ED300{field:02X}"
        entity = registry.async_get_entity_id(
            "binary_sensor", "risco_bridge_status", uid
        )
        assert entity, uid
        return entity

    registered = er.async_entries_for_config_entry(registry, entry.entry_id)
    assert (
        len(registered) == 22
    )  # seven inputs, two independent flags each, eight system diagnostics
    system = [flag(2, i) for i in range(16, 24)]
    armed, alarmed = flag(4, 1), flag(4, 2)
    for signal, expected in [
        (b"U", ("on", "off")),
        (b"V", ("off", "on")),
        (b"W", ("on", "on")),
        (b"N", ("unavailable", "unavailable")),
        (b"0", ("off", "off")),
    ]:
        os.write(signal_fd, signal)
        await wait_state(armed, expected[0])
        await wait_state(alarmed, expected[1])
    for i, bit in enumerate(b"behipqcx"):
        os.write(signal_fd, bytes([bit]))
        for j, entity in enumerate(system):
            await wait_state(entity, "on" if j == i else "off")
    os.write(signal_fd, b"-")
    for entity in system:
        await wait_state(entity, "off")
    # Source session loss clears every indication. Reconnection supplies fresh snapshots.
    os.write(signal_fd, b"!")
    for e in registered:
        await wait_state(e.entity_id, "unavailable")
    for j, entity in enumerate(system):
        await wait_state(entity, "on" if j == 7 else "off")
    await wait_state(armed, "off")
    await wait_state(alarmed, "off")
    assert await hass.config_entries.async_reload(entry.entry_id)
    assert {e.entity_id for e in registered} == {
        e.entity_id for e in er.async_entries_for_config_entry(registry, entry.entry_id)
    }
    old_conn = entry.runtime_data.conn
    assert await hass.config_entries.async_reload(source.entry_id)
    async with asyncio.timeout(45):
        while (
            entry.state is not ConfigEntryState.LOADED
            or entry.runtime_data.conn is old_conn
        ):
            await asyncio.sleep(0.1)
    await wait_state(system[7], "on")
    os.write(signal_fd, b"-")
    await wait_state(system[7], "off")
    print(
        "PASS all 22 HA diagnostics, independent flags, lost/unused zone, panel loss, fresh snapshot and reload",
        flush=True,
    )


async def run(directory, pairing, signal_fd):
    component = Path(
        os.getenv("RISCO_HA_COMPONENT")
        or (
            Path(__file__).resolve().parents[2]
            / "ha/custom_components/risco_bridge_status"
        )
    )
    shutil.copytree(component, directory / "custom_components" / "risco_bridge_status")
    (directory / "automations.yaml").write_text("[]")
    (directory / "configuration.yaml").write_text(
        "homeassistant:\n  name: Bench\n  time_zone: UTC\nzeroconf:\nautomation: !include automations.yaml\n"
    )
    hass = await bootstrap.async_setup_hass(
        runner.RuntimeConfig(str(directory), skip_pip=True)
    )
    assert hass
    await hass.async_start()
    try:
        entry = ConfigEntry(
            domain="homekit_controller",
            title="Bench alarm",
            source="user",
            version=1,
            minor_version=1,
            unique_id=pairing["AccessoryPairingID"].upper(),
            data=pairing,
            options={},
            discovery_keys=MappingProxyType({}),
            subentries_data=[],
        )
        await hass.config_entries.async_add(entry)
        assert entry.state is ConfigEntryState.LOADED, entry.state
        registry = er.async_get(hass)
        entities = er.async_entries_for_config_entry(registry, entry.entry_id)

        def ids(domain):
            return [e.entity_id for e in entities if e.domain == domain]

        (alarm,) = ids("alarm_control_panel")
        (switch,) = ids("switch")
        sensors = [hass.states.get(i) for i in ids("binary_sensor")]
        classes = {s.attributes.get("device_class") for s in sensors if s}
        assert {"smoke", "motion", "moisture", "carbon_monoxide"} <= classes, classes

        async def wait_state(entity, value):
            async with asyncio.timeout(15):
                while not hass.states.is_state(entity, value):
                    await asyncio.sleep(0.1)

        # Entity registration precedes installation of HAP event subscriptions.
        conn = hass.data[KNOWN_DEVICES][entry.data["AccessoryPairingID"]]
        async with asyncio.timeout(15):
            while True:
                response = await conn.pairing.connection.get_json(
                    "/characteristics?id=2.10,3.21&ev=1"
                )
                if all(row.get("ev") for row in response["characteristics"]):
                    break
                await asyncio.sleep(0.05)
        for domain, service, entity, value in [
            ("switch", "turn_on", switch, "on"),
            ("switch", "turn_off", switch, "off"),
            ("alarm_control_panel", "alarm_arm_night", alarm, "armed_night"),
            ("alarm_control_panel", "alarm_disarm", alarm, "disarmed"),
        ]:
            print(
                "HA exercising",
                service,
                "initial",
                hass.states.get(entity).state,
                flush=True,
            )
            await hass.services.async_call(
                domain, service, {"entity_id": entity}, blocking=True
            )
            print(
                "HA service returned",
                service,
                hass.states.get(entity).state,
                flush=True,
            )
            await wait_state(entity, value)
        (smoke,) = [
            s.entity_id
            for s in sensors
            if s and s.attributes.get("device_class") == "smoke"
        ]
        await prove_triggers(hass, directory, registry, sensors, signal_fd)
        await prove_status(hass, entry, signal_fd, wait_state)
        await reexport(hass, [alarm, switch, *ids("binary_sensor")], smoke, signal_fd)
        print(
            f"PASS HA imported one alarm, one switch and {len(sensors)} binary sensors; native services and feedback verified",
            flush=True,
        )
    finally:
        await hass.async_stop()


if __name__ == "__main__":
    logging.disable(logging.WARNING)
    with tempfile.TemporaryDirectory() as tmp:
        try:
            asyncio.run(run(Path(tmp), json.load(sys.stdin), int(sys.argv[1])))
        except Exception:
            import traceback

            traceback.print_exc(file=sys.__stderr__)
            raise SystemExit(1)
