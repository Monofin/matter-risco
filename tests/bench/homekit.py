"""Isolated end-to-end trial. Requires aiohomekit and PyRisco; pass the bridge executable as argv."""
import asyncio
import contextlib
import json
import logging
import os
import secrets
import socket
import sys
import tempfile
from pathlib import Path

from aiohomekit.characteristic_cache import CharacteristicCacheMemory
from aiohomekit.controller.ip.controller import IpController
from aiohomekit.controller.ip.discovery import IpDiscovery
from aiohomekit.controller.ip.pairing import IpPairing
from aiohomekit.zeroconf import HomeKitService, FeatureFlags, StatusFlags, Categories
from pyrisco.local.risco_crypt import RiscoCrypt

HOST = "127.0.0.1"


class Panel:
    def __init__(self):
        self.code = str(100000 + secrets.randbelow(900000))
        self.writer = None
        self.mode = "ER"
        self.operations = []
        self.bypass_ops = []
        self.sessions = 0
        self.ready = asyncio.Event()
        self.decline = False
        self.defer = False
        self.zone_flags = "-"
        self.system_flags = "-"
        self.ack = asyncio.Event()

    def fixture_response(self, cmd):
        return None

    async def serve(self, r, w):
        c = RiscoCrypt()
        c.set_panel_id(0x1234)
        self.sessions += 1
        try:
            while True:
                frame = bytearray(await r.readexactly(1))
                escaped = False
                while True:
                    b = (await r.readexactly(1))[0]
                    frame.append(b)
                    if b == 3 and not escaped:
                        break
                    escaped = b == 16 and not escaped
                n, cmd, valid = c.decode(frame)
                assert valid
                response = self.fixture_response(cmd)
                if response is not None:
                    pass
                elif cmd == "RID":
                    response = "RID=1234"
                elif cmd in ("LCL", "RMT=" + self.code):
                    response = "ACK"
                elif cmd == "PNLSERD":
                    response = "PNLSERD=bench"
                elif cmd == "SSTT?":
                    response = "SSTT=" + self.system_flags
                elif cmd == "PSTT1?":
                    response = "PSTT1=" + self.mode
                elif cmd == "ZBYPAS=1":
                    self.bypass_ops.append(cmd)
                    response = "NAK" if self.decline else "ACK"
                    if not self.decline and not self.defer:
                        self.zone_flags = self.zone_flags.replace("Y","") if "Y" in self.zone_flags else self.zone_flags+"Y"
                elif cmd.startswith("ZSTT*"):
                    response = cmd[:-1].replace("*", "") + "=" + self.zone_flags
                    self.writer, self.codec = w, c
                    self.ready.set()
                elif cmd in ("ARM=1", "STAY=1", "DISARM=1"):
                    self.operations.append(cmd)
                    response = "NAK" if self.decline else "ACK"
                    if not self.decline and not self.defer:
                        self.mode = {"ARM=1":"EA", "STAY=1":"EH", "DISARM=1":"ER"}[cmd]
                elif cmd == "CLOCK":
                    response = "CLOCK=12:00"
                elif cmd == "ACK":
                    self.ack.set()
                    continue
                else:
                    raise AssertionError("unexpected panel command")
                w.write(c.encode(n, response, force_crypt=cmd != "RID"))
                await w.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            w.close()

    async def push(self, cmd):
        self.ack.clear()
        self.writer.write(self.codec.encode(60, cmd))
        await self.writer.drain()
        await asyncio.wait_for(self.ack.wait(), 5)


async def until(predicate):
    async with asyncio.timeout(10):
        while not predicate():
            await asyncio.sleep(.03)


async def trial(directory):
    panel = Panel()
    server = await asyncio.start_server(panel.serve, HOST, 0)
    code = f"{secrets.randbelow(10**8):08d}"
    while len(set(code)) < 4 or code in ("12345678","87654321"):
        code = f"{secrets.randbelow(10**8):08d}"
    code = code[:3]+"-"+code[3:5]+"-"+code[5:]
    (directory/"homekit-code").write_text(code)
    (directory/"panel-code").write_text(panel.code)
    config = {
        "panel_address": f"{HOST}:{server.sockets[0].getsockname()[1]}",
        "panel_serial":"bench","instance_id":secrets.token_hex(12),"matter_port":5540,
        "discriminator":200,"passcode":20000000+secrets.randbelow(100000),
        "sensor_zones": {str(i):{"kind":k,"name":f"Bench {k}","battery_powered":i==2}
                         for i,k in enumerate(["door","smoke","pir","vibration","water_leak","carbon_monoxide","heat"],1)},
        "homekit":{"name":"Bench Risco","bind":f"{HOST}:51826","partition_id":1,
                   "partition_name":"Bench partition","allow_partition_control":True, "partial_set":"night", "bypass_switches":[1]}
    }
    (directory/"bridge.json").write_text(json.dumps(config))
    async def start():
        panel.ready.clear()
        proc=await asyncio.create_subprocess_exec(*sys.argv[1:],str(directory))
        try:
            await asyncio.wait_for(panel.ready.wait(),8)
        except BaseException:
            if proc.returncode is None:
                proc.terminate()
            await proc.wait()
            raise
        return proc

    proc=await start()
    try:
        store=json.loads((directory/"hap-pairings.json").read_text())
        ident=store["accessory"]["device_id"]
        description=HomeKitService("Bench Risco",ident,"Risco",FeatureFlags(0),StatusFlags(1),
                                   1,1,Categories(2),"1.1","_hap._tcp.local.",HOST,[HOST],51826)
        ctl=IpController(CharacteristicCacheMemory(),None)
        disco=IpDiscovery(ctl,description)
        finish=await disco.async_start_pairing("test")
        pairing=await finish(code)
        data=pairing.pairing_data
        accessories=await pairing.list_accessories_and_characteristics()
        assert {a["aid"] for a in accessories}==set(range(1,10))
        current,target,smoke=(2,10),(2,11),(4,10)
        async def read(key):
            return (await pairing.get_characteristics([key]))[key]
        if os.getenv("RISCO_HA_PROOF"):
            # Give HA the synthetic pairing made above and let its own integration drive the wire.
            await pairing.close()
            with contextlib.ExitStack() as stack:
                parent, child = socket.socketpair()
                stack.enter_context(parent)
                stack.enter_context(child)
                parent.setblocking(False)
                probe = await asyncio.create_subprocess_exec(sys.executable,str(Path(__file__).with_name("ha_import.py")),
                        str(child.fileno()), pass_fds=(child.fileno(),),stdin=asyncio.subprocess.PIPE)
                child.close()
                async def send_observations():
                    while indication := await asyncio.get_running_loop().sock_recv(parent,1):
                        if indication == b"!":
                            panel.system_flags="X"
                            panel.writer.close()
                        elif indication in (b"D",b"M"):
                            await panel.push("ZSTT1=O" if indication==b"D" else "ZSTT3=O")
                        elif indication in [b"1",b"0",b"U",b"V",b"W",b"N"]:
                            flags = {b"1":"O",b"0":"-",b"U":"A",b"V":"a",b"W":"AaL",b"N":"N"}[indication]
                            await panel.push("ZSTT2=" + flags)
                        else:
                            panel.system_flags=dict(zip(b"behipqcx", "BA123PCX")).get(indication[0],indication.decode())
                            await panel.push("SSTT="+panel.system_flags)
                await asyncio.gather(probe.communicate(json.dumps(data).encode()),send_observations())
            if probe.returncode: print("Bench panel operations", panel.bypass_ops,panel.operations,flush=True)
            assert probe.returncode == 0
            assert panel.bypass_ops == ["ZBYPAS=1","ZBYPAS=1"]
            assert panel.operations == ["STAY=1","DISARM=1"] * 2
            return
        bypass=(3,21)
        assert [(a["aid"],s["iid"]) for a in accessories for s in a["services"]
                if s["type"].upper().split("-")[0].lstrip("0")=="49"]==[(3,20)]
        panel.zone_flags="O"
        await panel.push("ZSTT1=O")
        for wanted,count in [(True,1),(True,1),(False,2)]:
            assert not await pairing.put_characteristics([(*bypass,wanted)])
            assert bool((await read(bypass))["value"])==wanted
            assert (await read((3,10)))["value"]==1
            assert len(panel.bypass_ops)==count
        panel.decline=True
        assert await pairing.put_characteristics([(*bypass,True)])
        panel.decline=False
        panel.defer=True
        assert await pairing.put_characteristics([(*bypass,True)])
        panel.defer=False
        assert not (await read(bypass))["value"]
        panel.zone_flags="L"
        assert await pairing.put_characteristics([(*bypass,True)])
        assert (await read(bypass)).get("status")==-70402 and len(panel.bypass_ops)==4
        panel.zone_flags="Y"
        await panel.push("ZSTT1=Y")
        assert (await read(bypass))["value"]
        panel.zone_flags="-"
        await panel.push("ZSTT1=-")
        assert (await read(current))["value"]==3
        assert (await read(smoke))["value"]==0
        events=[]
        pairing.dispatcher_connect(events.append)
        await pairing.subscribe([smoke,current])
        await panel.push("ZSTT2=Ob")
        await until(lambda:any(e.get(smoke,{}).get("value")==1 for e in events))
        await panel.push("ZSTT2=a")
        await until(lambda:any(e.get(smoke,{}).get("value")==0 for e in events))
        await panel.push("ZSTT2=L")
        assert (await read(smoke)).get("status") == -70402
        await panel.push("ZSTT2=O")
        assert (await read(smoke))["value"] == 1
        if "MATTER_PROOF_DIR" in os.environ:
            work=Path(os.environ["MATTER_PROOF_DIR"])
            (work/"ready.tmp").write_text(str(config["passcode"]))
            (work/"ready.tmp").rename(work/"ready")
            async with asyncio.timeout(90):
                while not (work/"closed").exists(): await asyncio.sleep(.05)
                await panel.push("ZSTT1=O")
                assert (await read((3,10)))["value"]==1
                await panel.push("ZSTT3=O")
                await panel.push("ZSTT5=O")
                assert (await read((5,10)))["value"] is True
                assert (await read((7,10)))["value"]==1
                (work/"opened").touch()
                while not (work/"matter-pass").exists(): await asyncio.sleep(.05)
        # An unsolicited ordinary partial set is Night even without a HomeKit write.
        await panel.push("PSTT1=EH")
        assert (await read(current))["value"] == (await read(target))["value"] == 2
        await panel.push("PSTT1=EHa")
        assert (await read(current))["value"] == 4 and (await read(target))["value"] == 2
        for flags in ("EH1", "EH2", "EH3", "EH4", "EH12"):
            await panel.push("PSTT1=" + flags)
            assert (await read(current))["status"] == (await read(target))["status"] == -70402
        await panel.push("PSTT1=ER")
        assert await pairing.put_characteristics([(*target,0)])
        assert not panel.operations
        for value in (1,2,3):
            assert not await pairing.put_characteristics([(*target,value)])
            assert (await read(current))["value"]==value
        assert panel.operations==["ARM=1","STAY=1","DISARM=1"]
        panel.decline=True
        assert await pairing.put_characteristics([(*target,1)])
        assert (await read(current))["value"]==3
        panel.decline = False
        panel.defer = True
        assert await pairing.put_characteristics([(*target,1)])
        assert (await read(current))["value"] == 3
        assert (await read(target))["value"] == 3
        assert panel.operations == ["ARM=1", "STAY=1", "DISARM=1", "ARM=1", "ARM=1"]
        panel.defer = False
        await panel.push("PSTT1=EAa")
        assert (await read(current))["value"]==4
        assert (await read(target))["value"]==1
        panel.writer.close()
        await asyncio.sleep(.18)
        assert (await read(smoke))["status"]==-70402
        count=len(panel.operations)
        assert await pairing.put_characteristics([(*target,3)])
        assert len(panel.operations)==count
        await until(lambda:panel.sessions==2)
        await until(lambda:panel.writer is not None and not panel.writer.is_closing())
        assert (await read(current))["value"]==3
        await pairing.close()
        proc.terminate()
        await proc.wait()
        # Reuse the pairing after removing permission to control this partition.
        del config["homekit"]["allow_partition_control"]
        del config["homekit"]["partial_set"]
        (directory / "bridge.json").write_text(json.dumps(config))
        proc=await start()
        pairing=IpPairing(ctl,data)
        again=await pairing.list_accessories_and_characteristics()
        assert [a["aid"] for a in again]==[a["aid"] for a in accessories]
        assert (await read(smoke))["value"]==0
        assert (await read(current))["value"]==3
        await panel.push("PSTT1=EH")
        assert (await read(current))["value"] == (await read(target))["value"] == 0
        await panel.push("PSTT1=ER")
        assert await pairing.put_characteristics([(*bypass,True)])
        assert len(panel.bypass_ops)==4
        operations_before = list(panel.operations)
        assert await pairing.put_characteristics([(*target, 1)])
        assert panel.operations == operations_before
        assert (await read(current))["value"]==3
        await pairing.close()
        print("PASS: HAP pair, verify, accessory discovery, encrypted reads, smoke events, "
              "three confirmed modes, command refusal, triggered state, source disconnect, "
              "recovery, restart with saved pairing and default read-only policy",flush=True)
    finally:
        if proc.returncode is None:
            proc.terminate()
            await proc.wait()
        server.close()
        await server.wait_closed()

if __name__=="__main__":
    os.umask(0o077)
    logging.disable(logging.CRITICAL)
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(asyncio.wait_for(trial(Path(tmp)),130))
