"""Exercise the unmodified host helper across a pseudo-terminal, without a panel."""

import errno
import json
import os
from pathlib import Path
import pty
import re
import subprocess
import sys
import threading
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen


def main():
    master, slave = pty.openpty()
    tool = Path(__file__).resolve().parents[2] / "tools/risco_zones.py"
    child = subprocess.Popen(
        [sys.executable, str(tool), os.ttyname(slave), "--listen-port", "0"],
        stdout=subprocess.PIPE,
        text=True,
    )
    state = {"generation": 1, "kind": None, "partial": "stay", "bypass": False}

    def board():
        with os.fdopen(master, "r+b", buffering=0) as usb:
            while True:
                try:
                    cmd = usb.readline()
                except OSError as e:
                    if e.errno == errno.EIO:
                        return
                    raise
                if not cmd:
                    return
                token, op = json.loads(cmd[4:])
                if op["op"] == "list":
                    row = dict(
                        id=2,
                        name="<ceiling>",
                        link="E",
                        partitions="1",
                        alarm_type=14,
                        included=True,
                        hidden=False,
                        review=state["kind"] is None,
                        kind=state["kind"],
                        bypass_switch=state["bypass"],
                    )
                    result = dict(generation=state["generation"], rows=[row], next=None)
                elif op["op"] == "partition":
                    result = dict(partition=1, partial_set=state["partial"])
                elif op["op"] == "set_partial":
                    assert op["partition"] == 1
                    if op["expected"] != state["partial"]:
                        result = dict(error="Mapping changed")
                    else:
                        state["partial"] = op["value"]
                        result = dict(saved=True)
                elif op["generation"] != state["generation"]:
                    result = dict(error="Inventory changed")
                elif op["op"] == "expose_bypass":
                    state.update(
                        generation=state["generation"] + 1, bypass=op["enabled"]
                    )
                    result = dict(saved=True)
                else:
                    state.update(generation=2, kind=op["kind"])
                    result = dict(saved=True)
                usb.write(
                    b"console output\r\nRZ1 "
                    + json.dumps([token, result]).encode()
                    + b"\r\n"
                )

    worker = threading.Thread(target=board)
    try:
        address = child.stdout.readline().strip().split()[-1]
        worker.start()

        def get(path):
            with urlopen(address + path, timeout=10) as r:
                return r.read().decode()

        page = get("/")
        assert "&lt;ceiling&gt;" in page
        token = re.search('name="csrf" value="([^"]+)"', page)[1]

        def save(origin):
            req = Request(
                address + "/review",
                urlencode(dict(id=2, generation=1, kind="smoke", csrf=token)).encode(),
                headers={"Origin": origin},
            )
            try:
                with urlopen(req, timeout=10) as r:
                    return r.status
            except HTTPError as e:
                return e.code

        assert save("http://unrelated.invalid") == 403
        assert save(address) == 200
        assert "HomeKit Smoke" in get("/all")
        assert "All installed zones" in get("/")
        assert save(address) == 409
        assert "Expose bypass switch" in get("/all")
        for generation, expose, text in [
            (2, 1, "Remove bypass switch"),
            (3, 0, "Expose bypass switch"),
        ]:
            request = Request(
                address + "/bypass-switch",
                urlencode(
                    dict(csrf=token, id=2, generation=generation, expose=expose)
                ).encode(),
                headers={"Origin": address},
            )
            with urlopen(request, timeout=10) as result:
                assert text in result.read().decode()
        assert 'value="stay" selected' in get("/partition")
        req = Request(
            address + "/partition",
            urlencode(
                dict(csrf=token, partition=1, expected="stay", value="night")
            ).encode(),
            headers={"Origin": address},
        )
        with urlopen(req, timeout=10) as response:
            assert 'value="night" selected' in response.read().decode()
        try:
            urlopen(req, timeout=10)
        except HTTPError as err:
            assert err.code == 409
        else:
            raise AssertionError("stale partition edit accepted")
        print(
            "PASS USB framing, review, readback, stale write, escaping and origin check"
        )
    finally:
        child.terminate()
        child.wait()
        os.close(slave)
        if worker.ident is not None:
            worker.join(timeout=3)
            assert not worker.is_alive()


if __name__ == "__main__":
    main()
