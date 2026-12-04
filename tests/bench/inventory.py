"""Read-only discovery against an independent PyRisco wire codec; no physical alarm."""

import asyncio
import json
import os
from pathlib import Path
import sys
import tempfile

from homekit import Panel


class InventoryPanel(Panel):
    def __init__(self):
        super().__init__()
        self.fail = False

    def fixture_response(self, cmd):
        if cmd == "SSTT?":
            return "SSTT=-"
        if cmd == "PNLCNF":
            return "PNLCNF=RP432:fixture"
        if cmd == "FSVER?":
            return "FSVER=3.1"
        if cmd.startswith("ZTYPE*"):
            zone = int(cmd[6:-1])
            if self.fail and zone == 37:
                return "NAK"
            return f"ZTYPE{zone}={ {2: 14, 9: 5, 12: 27, 50: 29}.get(zone, 0)}"
        if cmd.startswith("ZLNKTYP"):
            return cmd[:-1] + ("=N" if cmd == "ZLNKTYP9?" else "=E")
        if cmd == "ZSTT*50?":
            return "ZSTT50=L"  # still installed while unreachable
        if cmd.startswith("ZLBL*"):
            return cmd[:-1] + ("= Fire loop " if cmd == "ZLBL*2?" else "=Input")
        if cmd.startswith("ZPART&*"):
            return cmd[:-1] + ("=2" if cmd == "ZPART&*12?" else "=1")
        return None


async def test(work):
    panel = InventoryPanel()
    server = await asyncio.start_server(panel.serve, "127.0.0.1", 0)
    config = dict(
        panel_address=f"127.0.0.1:{server.sockets[0].getsockname()[1]}",
        panel_serial="bench",
        instance_id="a" * 24,
        matter_port=5540,
        passcode=12345,
        discriminator=10,
    )
    (work / "bridge.json").write_text(json.dumps(config))
    (work / "panel-code").write_text(panel.code)
    async with server:
        for fail in [False, True]:
            panel.fail = fail
            child = await asyncio.create_subprocess_exec(
                *sys.argv[1:], str(work), "--inventory", stdout=asyncio.subprocess.PIPE
            )
            data, _ = await asyncio.wait_for(child.communicate(), 30)
            if fail:
                assert child.returncode and not data
            else:
                assert child.returncode == 0
                zones = json.loads(data)
                assert set(zones) == {"2", "12", "50"}
                assert (
                    zones["2"]["name"] == "Fire loop"
                    and zones["12"]["partitions"] == "2"
                )
                assert zones["50"]["alarm_type"] == 29
        assert not panel.operations
    print(
        "PASS sparse configuration, link filtering, last slot, labels, partition masks, failed scan atomicity"
    )


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(test(Path(tmp)))
