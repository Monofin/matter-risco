"""Discovery-mode Linux service against the simulated panel; no physical alarm.

Checks that the service publishes what the panel reports, persists the catalogue,
accepts zone management on its socket, restarts HomeKit on a topology change without
a new panel login, serves a second Apple endpoint, and logs out on SIGTERM.
Pass the bridge executable as argv. Requires PyRisco's codec."""

import asyncio
import json
import os
from pathlib import Path
import signal
import sys
import tempfile

from inventory import InventoryPanel


async def request(path, token, op):
    reader, writer = await asyncio.open_unix_connection(str(path))
    writer.write(b"noise\nRZ1 " + json.dumps([token, op]).encode() + b"\n")
    await writer.drain()
    line = await asyncio.wait_for(reader.readline(), 30)
    writer.close()
    assert line.startswith(b"RZ1 "), line
    got, value = json.loads(line[4:])
    assert got == token
    return value


async def open_port(port):
    _, writer = await asyncio.open_connection("127.0.0.1", port)
    writer.close()


async def test(work):
    panel = InventoryPanel()
    server = await asyncio.start_server(panel.serve, "127.0.0.1", 0)
    hap = 41000 + os.getpid() % 1000 * 2
    config = dict(
        panel_address=f"127.0.0.1:{server.sockets[0].getsockname()[1]}",
        panel_serial="bench",
        instance_id="b" * 24,
        matter_port=hap + 500,
        passcode=20202021,
        discriminator=10,
        discover=True,
        apple_home=dict(allow_control=False),
        homekit=dict(name="Risco bench", bind=f"127.0.0.1:{hap}", partition_id=1,
                     partition_name="House", allow_partition_control=True),
    )
    (work / "bridge.json").write_text(json.dumps(config))
    (work / "panel-code").write_text(panel.code)
    (work / "homekit-code").write_text("314-15-926")
    (work / "apple-homekit-code").write_text("271-82-818")
    async with server:
        child = await asyncio.create_subprocess_exec(
            *sys.argv[1:], str(work), stdout=asyncio.subprocess.PIPE)
        ready = []

        async def until_ready(count):
            while len(ready) < count:
                line = (await asyncio.wait_for(child.stdout.readline(), 60)).decode()
                assert line, "service exited"
                print("  bridge:", line.rstrip())
                if line.startswith("Risco HomeKit ready"):
                    ready.append(line)

        # Discovery publishes the CO detector by panel type; the fire loop awaits review.
        await until_ready(2)  # seed projection, then the reconciled catalogue
        assert "zones=1 " in ready[-1], ready
        catalogue = json.loads((work / "catalogue.json").read_text())
        assert set(catalogue["published"]) == {"50"}
        assert oct((work / "catalogue.json").stat().st_mode & 0o777) == "0o600"
        await open_port(hap)
        await open_port(hap + 1)

        sock = work / "control.sock"
        page = await request(sock, 1, {"op": "list", "after": 0})
        rows = {r["id"]: r for r in page["rows"]}
        assert rows[2]["review"] and not rows[12]["included"], rows
        assert rows[50]["kind"] == "carbon_monoxide"
        status = await request(sock, 2, {"op": "profile_status"})
        assert status["apple_enabled"] and not status["apple_control"], status

        sessions = panel.sessions
        saved = await request(sock, 3, {"op": "review", "generation": page["generation"],
                                        "id": 2, "kind": "smoke"})
        assert saved == {"saved": True}, saved
        await until_ready(3)
        assert "zones=2 " in ready[-1], ready
        assert panel.sessions == sessions, "topology change must not log in again"
        assert set(json.loads((work / "catalogue.json").read_text())["published"]) == {"2", "50"}
        await open_port(hap + 1)

        logouts = panel.logouts
        child.send_signal(signal.SIGTERM)
        rest, _ = await asyncio.wait_for(child.communicate(), 40)
        print(rest.decode(), end="")
        assert child.returncode == 0, child.returncode
        assert panel.logouts == logouts + 1
        assert not (work / "control.sock").exists()
        assert not panel.operations
    print("PASS discovery, catalogue persistence, socket management, session handover, "
          "Apple endpoint, logout on SIGTERM")


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        os.chmod(tmp, 0o700)
        asyncio.run(test(Path(tmp)))
