"""Two-port isolation on the Linux service against the simulated panel and a fake cloud.

Checks that the cloud relay carries the panel's connection both ways, refuses any
other peer without dialling the cloud, and that HomeKit closes a connection arriving on
a refused local address (the appliance refuses its panel-side address this way; Linux
binds HomeKit to one LAN address anyway, and discovery.py covers the served case).
Loopback aliases stand in for the link: 127.0.0.1 is the panel and the bridge's
panel-side address, 127.0.0.3 is a stranger.
Pass the bridge executable as argv. Requires PyRisco's codec."""

import asyncio
import json
import os
from pathlib import Path
import signal
import sys
import tempfile

from inventory import InventoryPanel


async def closed_without_reply(host, port, payload, local=None):
    reader, writer = await asyncio.open_connection(
        host, port, local_addr=(local, 0) if local else None)
    try:
        writer.write(payload)
        await writer.drain()
    except ConnectionError:
        return True
    try:
        data = await asyncio.wait_for(reader.read(1), 10)
    except ConnectionError:
        data = b""
    writer.close()
    return data == b""


async def test(work):
    panel = InventoryPanel()
    server = await asyncio.start_server(panel.serve, "127.0.0.1", 0)
    cloud_sessions = []

    async def fake_cloud(reader, writer):
        cloud_sessions.append(writer.get_extra_info("peername"))
        hello = await reader.readexactly(5)
        writer.write(b"cloud:" + hello)
        await writer.drain()
        await reader.read()  # hold until the panel side closes
        writer.close()

    cloud = await asyncio.start_server(fake_cloud, "127.0.0.1", 0)
    base = 43000 + os.getpid() % 1000 * 4
    hap, relay = base, base + 2
    config = dict(
        panel_address=f"127.0.0.1:{server.sockets[0].getsockname()[1]}",
        panel_serial="bench",
        instance_id="c" * 24,
        matter_port=base + 3,
        passcode=20202021,
        discriminator=11,
        discover=True,
        homekit=dict(name="Risco bench", bind=f"127.0.0.1:{hap}", partition_id=1,
                     partition_name="House", refuse_local=["127.0.0.1"]),
        cloud_relay=dict(listen=f"127.0.0.1:{relay}", upstream_host="127.0.0.1",
                         upstream_port=cloud.sockets[0].getsockname()[1]),
    )
    (work / "bridge.json").write_text(json.dumps(config))
    (work / "panel-code").write_text(panel.code)
    (work / "homekit-code").write_text("314-15-926")
    async with server, cloud:
        child = await asyncio.create_subprocess_exec(
            *sys.argv[1:], str(work), stdout=asyncio.subprocess.PIPE)
        while True:
            line = (await asyncio.wait_for(child.stdout.readline(), 60)).decode()
            assert line, "service exited"
            print("  bridge:", line.rstrip())
            if line.startswith("Risco HomeKit ready"):
                break

        # The panel (127.0.0.1) reaches the cloud through the relay, both ways.
        reader, writer = await asyncio.open_connection("127.0.0.1", relay)
        writer.write(b"hello")
        await writer.drain()
        assert await asyncio.wait_for(reader.readexactly(11), 10) == b"cloud:hello"
        writer.close()
        assert len(cloud_sessions) == 1

        # A stranger on the link is dropped and never reaches the cloud.
        assert await closed_without_reply("127.0.0.1", relay, b"hello", local="127.0.0.3")
        await asyncio.sleep(0.5)
        assert len(cloud_sessions) == 1, cloud_sessions

        # HomeKit stays silent on a refused local address.
        request = b"GET /accessories HTTP/1.1\r\nHost: bench\r\n\r\n"
        assert await closed_without_reply("127.0.0.1", hap, request)

        child.send_signal(signal.SIGTERM)
        rest, _ = await asyncio.wait_for(child.communicate(), 40)
        print(rest.decode(), end="")
        assert child.returncode == 0, child.returncode
    print("PASS cloud relay both ways, stranger refused before dialling, "
          "HomeKit silent on a refused address")


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        os.chmod(tmp, 0o700)
        asyncio.run(test(Path(tmp)))
