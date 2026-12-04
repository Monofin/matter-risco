"""Exercise the Ethernet appliance against a simulated panel and an independent HAP client."""

import asyncio
import json
import logging
import os
import sys
from pathlib import Path

from aiohomekit.characteristic_cache import CharacteristicCacheMemory
from aiohomekit.controller.ip.controller import IpController
from aiohomekit.controller.ip.discovery import IpDiscovery
from aiohomekit.zeroconf import HomeKitService
from zeroconf import IPVersion, ServiceStateChange
from zeroconf.asyncio import AsyncServiceBrowser, AsyncServiceInfo, AsyncZeroconf

from homekit import Panel


async def exercise(work, host):
    panel = Panel()
    server = await asyncio.start_server(panel.serve, host, 0)
    profile = {
        "panel": {
            "host": host,
            "port": server.sockets[0].getsockname()[1],
            "serial": "bench",
            "pin": panel.code,
        },
        "zones": {
            "1": {"kind": "door", "name": "Bench door"},
            "2": {"kind": "smoke", "name": "Bench smoke"},
        },
    }
    tmp = work / "profile.tmp"
    tmp.write_text(json.dumps(profile))
    tmp.rename(work / "profile")
    async with server:
        await panel.ready.wait()
        print("Simulated panel authenticated and initial zones read", flush=True)
        zeroconf = AsyncZeroconf(ip_version=IPVersion.V4Only)
        found = asyncio.Queue()

        def service(zeroconf, service_type, name, state_change):
            if name.startswith("Risco ") and state_change != ServiceStateChange.Removed:
                found.put_nowait((service_type, name))

        browser = AsyncServiceBrowser(
            zeroconf.zeroconf, "_hap._tcp.local.", handlers=[service]
        )
        try:
            while True:
                kind, name = await found.get()
                info = AsyncServiceInfo(kind, name)
                if await info.async_request(zeroconf.zeroconf, 4000):
                    desc = HomeKitService.from_service_info(info)
                    if desc.name == (work / "bench-code").read_text().splitlines()[0]:
                        break
            print("HomeKit service resolved on Ethernet", flush=True)
            ctl = IpController(CharacteristicCacheMemory(), None)
            finish = await IpDiscovery(ctl, desc).async_start_pairing("appliance")
            pairing = await finish((work / "bench-code").read_text().splitlines()[1])
            try:
                acc = await pairing.list_accessories_and_characteristics()
                assert {a["aid"] for a in acc} == {1, 2, 3, 4}
                current, door, smoke = (2, 10), (3, 10), (4, 10)
                values = await pairing.get_characteristics([current, door, smoke])
                assert [values[key]["value"] for key in (current, door, smoke)] == [
                    3,
                    0,
                    0,
                ]
                await panel.push("ZSTT2=O")
                assert (await pairing.get_characteristics([smoke]))[smoke]["value"] == 1
                assert await pairing.put_characteristics([(2, 11, 1)])
                assert not panel.operations
                print(
                    "PASS hardware HAP pairing, encrypted alarm and sensor reads, smoke event, disabled controls",
                    flush=True,
                )
            finally:
                await pairing.close()
        finally:
            await browser.async_cancel()
            await zeroconf.async_close()


if __name__ == "__main__":
    os.umask(0o077)
    logging.disable(logging.CRITICAL)
    asyncio.run(asyncio.wait_for(exercise(Path(sys.argv[1]), sys.argv[2]), 300))
