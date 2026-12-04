"""Qualify a standby appliance on a temporary controller fabric. Keep the working directory private."""

import asyncio
import json
import sys
from pathlib import Path

import chip.native
from chip.ChipStack import ChipStack
from chip.CertificateAuthority import CertificateAuthorityManager
from chip.clusters import Objects as C

work = Path(sys.argv[1])
setup = json.loads((work / "setup").read_text())
chip.native.Init(999)
stack = ChipStack(persistentStoragePath=str(work / "controller.json"))
manager = CertificateAuthorityManager(stack)
authority = manager.NewCertificateAuthority()
admin = authority.NewFabricAdmin(vendorId=0xFFF1, fabricId=1)
ctrl = admin.NewController(nodeId=112233, paaTrustStorePath=sys.argv[2])


async def trial():
    node = 77
    await ctrl.CommissionIP(
        (work / "address").read_text().strip(), setup["passcode"], node
    )
    try:
        parts = C.Descriptor.Attributes.PartsList
        a = await ctrl.ReadAttribute(node, [(1, parts)])
        eps = a[1][C.Descriptor][parts]
        assert eps, "No bridged sensor endpoints"
        reachable = C.BridgedDeviceBasicInformation.Attributes.Reachable
        a = await ctrl.ReadAttribute(node, [(ep, reachable) for ep in eps])
        assert all(
            a[ep][C.BridgedDeviceBasicInformation][reachable] is False for ep in eps
        )
        print(
            f"PASS encrypted Matter inventory and standby reachability on {len(eps)} endpoints",
            flush=True,
        )
    finally:
        fabric = C.OperationalCredentials.Attributes.CurrentFabricIndex
        r = await ctrl.ReadAttribute(node, [(0, fabric)])
        index = r[0][C.OperationalCredentials][fabric]
        reply = await ctrl.SendCommand(
            node, 0, C.OperationalCredentials.Commands.RemoveFabric(fabricIndex=index)
        )
        assert int(reply.statusCode) == 0
        print("PASS temporary controller fabric removed", flush=True)


try:
    asyncio.run(asyncio.wait_for(trial(), 125))
finally:
    manager.Shutdown()
    stack.Shutdown()
