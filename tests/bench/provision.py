"""Profile storage checks. No hardware or credentials are required."""

import importlib.util
import struct
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call
from hashlib import md5

spec = importlib.util.spec_from_file_location(
    "setup", Path(__file__).resolve().parents[2] / "tools/risco_setup.py"
)
setup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(setup)


class Provision(unittest.TestCase):
    def test_interrupted_update_keeps_last_verified_bank(self):
        old = setup.pack(3, {"active": False})
        new = setup.pack(4, {"active": True})
        for end in range(len(new)):
            truncated = new[:end].ljust(setup.BANK, b"\xff")
            valid = [p for p in (setup.unpack(old), setup.unpack(truncated)) if p]
            self.assertEqual(max(valid), (3, {"active": False}))
        self.assertEqual(setup.unpack(new), (4, {"active": True}))

    def test_apple_identity_survives_disable_and_keeps_primary(self):
        original = {"instance": "bench", "allow_control": False, "homekit_code": setup.setup_code()}
        on = setup.apple_profile(original, True)
        self.assertNotEqual(on["apple_home"]["setup_code"], original["homekit_code"])
        self.assertFalse(on["apple_home"]["allow_control"])
        self.assertEqual(original, {k: v for k, v in on.items() if k != "apple_home"})
        self.assertEqual(setup.apple_profile(setup.apple_profile(on, False), True), on)

    def test_status_uses_running_profile(self):
        console = Mock()
        console.request.side_effect = [{"prepare_reset": True},
            dict(generation=4, zones=2, active=True, control=False, matter=False,
                 apple_enabled=True, apple_control=True)]
        args = SimpleNamespace(status=True, apple_card=None, matter_card=None, pairing_card=None)
        self.assertIn("Apple endpoint control enabled", setup.prepare_loader(console, args))
        self.assertEqual(console.request.call_args_list,
                         [call({"op": "partition"}), call({"op": "profile_status"})])

    def test_refused_logout_stops_loader(self):
        console = Mock()
        console.request.side_effect = [{"prepare_reset": True}, {"ready": False}]
        with self.assertRaisesRegex(ValueError, "session could not be released"):
            setup.prepare_loader(console, SimpleNamespace(status=False))

    def test_partition_lookup_checks_checksum(self):
        row = struct.pack(
            "<HBBII16sI", 0x50AA, 1, 0x40, 0xFE0000, 2 * setup.BANK, b"risco_profile", 0
        )
        table = row + bytes.fromhex("ebeb") + b"\xff" * 14 + md5(row).digest()
        self.assertEqual(setup.profile_partition(table), 0xFE0000)
        with self.assertRaises(ValueError):
            setup.profile_partition(table[:-1] + bytes([table[-1] ^ 1]))


if __name__ == "__main__":
    unittest.main()
