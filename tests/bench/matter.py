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
        import matter_surface
        await matter_surface.verify([ctrl],77,work,pathlib.Path(__file__).with_name("golden")/"risco-bench-surface.json",
                                    "commission",[(work/"instance").read_text().strip()])
        reach=C.BridgedDeviceBasicInformation.Attributes.Reachable
        async def reachable():
            r=await ctrl.ReadAttribute(77,[(ep,reach) for ep in (2,4,6)])
            return tuple(r[ep][C.BridgedDeviceBasicInformation][reach] for ep in (2,4,6))
        assert await reachable()==(True,True,True)
        (work/"lose-leak").touch()
        while not (work/"leak-lost").exists():await asyncio.sleep(.05)
        async with asyncio.timeout(8):
            while await reachable()!=(True,True,False):await asyncio.sleep(.05)
        # The last reading stays the attribute value while the zone is unknown.
        assert await readings()==(False,1,True)
        (work/"restore-leak").touch()
        while not (work/"leak-restored").exists():await asyncio.sleep(.05)
        async with asyncio.timeout(8):
            while await reachable()!=(True,True,True):await asyncio.sleep(.05)
        assert await readings()==(False,1,True)
        print("PASS Risco Matter: unknown zone unreachable with last reading kept, then recovered",flush=True)
        (work/"matter-pass").touch()

try:
    asyncio.run(verify())
finally:
    manager.Shutdown()
    stack.Shutdown()
