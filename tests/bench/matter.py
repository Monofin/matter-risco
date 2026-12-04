"""Companion to homekit.py. Shares only a private directory and bench network namespace."""
import asyncio
import pathlib
import sys
import chip.native
from chip.ChipStack import ChipStack
from chip.CertificateAuthority import CertificateAuthorityManager
from chip.clusters import Objects as C

work=pathlib.Path(sys.argv[1])
chip.native.Init(999)
stack=ChipStack(persistentStoragePath=str(work/"matter-controller.json"))
manager=CertificateAuthorityManager(stack)
ca=manager.NewCertificateAuthority()
admin=ca.NewFabricAdmin(vendorId=0xfff1,fabricId=1)
ctrl=admin.NewController(nodeId=112233,paaTrustStorePath=sys.argv[2])

async def verify():
    async with asyncio.timeout(90):
        while not (work/"ready").exists():await asyncio.sleep(.05)
        await ctrl.CommissionIP("::1",int((work/"ready").read_text()),77)
        async def readings():
            contact=C.BooleanState.Attributes.StateValue
            occ=C.OccupancySensing.Attributes.Occupancy
            r=await ctrl.ReadAttribute(77,[(2,contact),(4,occ),(6,contact)])
            return (r[2][C.BooleanState][contact],int(r[4][C.OccupancySensing][occ]),r[6][C.BooleanState][contact])
        parts=C.Descriptor.Attributes.PartsList
        inventory=await ctrl.ReadAttribute(77,[(1,parts)])
        assert set(inventory[1][C.Descriptor][parts])=={2,4,6}
        assert await readings()==(True,0,False)
        (work/"closed").touch()
        while not (work/"opened").exists():await asyncio.sleep(.05)
        async with asyncio.timeout(8):
            while await readings()!=(False,1,True):await asyncio.sleep(.05)
        (work/"matter-pass").touch()

try:
    asyncio.run(verify())
finally:
    manager.Shutdown()
    stack.Shutdown()
