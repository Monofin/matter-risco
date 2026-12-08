#!/usr/bin/env python3
"""Configure one Risco appliance via its local USB port. Requires esptool 5."""
import argparse
import getpass
import hashlib
import ipaddress
import json
import os
import secrets
import struct
import sys
import zlib
from pathlib import Path

MAGIC = b"RISCOP01"
BANK = 8192
HEADER = struct.Struct("<8sIII")
PORT = 51826
KINDS = {
    "contact",
    "door",
    "window",
    "motion",
    "pir",
    "vibration",
    "smoke",
    "heat",
    "water_leak",
    "carbon_monoxide",
}


def pack(generation, obj):
    data = json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode()
    if not 0 < generation < 2**32 or len(data) > BANK - HEADER.size:
        raise ValueError("Profile exceeds the supported size or generation")
    checksum = zlib.crc32(struct.pack("<II", generation, len(data)) + data)
    return HEADER.pack(MAGIC, generation, len(data), checksum) + data


def unpack(raw):
    magic, seq, length, crc = HEADER.unpack_from(raw)
    if magic != MAGIC or not seq or not 0 < length <= BANK - HEADER.size:
        return None
    if zlib.crc32(raw[8:16] + raw[20 : 20 + length]) != crc:
        return None
    return seq, json.loads(raw[20 : 20 + length])


def profile_partition(table):
    for off in range(0, len(table) - 31, 32):
        magic = table[off : off + 2]
        if magic == b"\xeb\xeb":
            if hashlib.md5(table[:off]).digest() != table[off + 16 : off + 32]:
                raise ValueError("Invalid partition table checksum")
            break
    else:
        raise ValueError("No signed-off partition layout on this device")
    for k in range(0, off, 32):
        magic, kind, subtype, addr, size, label, flags = struct.unpack_from(
            "<HBBII16sI", table, k
        )
        if (magic, kind, subtype, size, label.rstrip(b"\0"), flags) == (
            0x50AA,
            1,
            0x40,
            2 * BANK,
            b"risco_profile",
            0,
        ):
            return addr
    raise ValueError("Install the Risco firmware and partition table first")


def setup_code():
    while True:
        code = f"{secrets.randbelow(100_000_000):08}"
        if len(set(code)) > 1 and code not in {"12345678", "87654321"}:
            return code[:3] + "-" + code[3:5] + "-" + code[5:]


def apple_profile(old, enabled):
    if not old:
        raise ValueError("Configure a panel first")
    apple = old.get("apple_home")
    if apple is None:
        if not enabled:
            return old
        code = setup_code()
        while code == old["homekit_code"]:
            code = setup_code()
        apple = dict(setup_code=code, allow_control=False)
    return dict(old, apple_home=dict(apple, enabled=enabled))


def save_apple_card(path, profile):
    apple = profile.get("apple_home")
    if not apple or not apple["enabled"]:
        raise ValueError("Apple endpoint is disabled")
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as f:
        print("Risco Apple " + profile["instance"][:6], apple["setup_code"], sep="\n", file=f)


def zone_assignments(zones):
    if not isinstance(zones, dict):
        raise ValueError("Expected zone numbers with detector functions")
    result = {}
    for key, entry in zones.items():
        if (
            not isinstance(key, str)
            or not key.isascii()
            or not key.isdigit()
            or not 1 <= int(key) <= 65533
            or key != str(int(key))
        ):
            raise ValueError("Invalid zone number")
        if isinstance(entry, str):
            entry = {"kind": entry}
        if (
            not isinstance(entry, dict)
            or entry.get("kind") not in KINDS
            or set(entry) - {"kind", "name", "battery_powered"}
        ):
            raise ValueError("Unknown detector assignment")
        name = entry.get("name", f"Zone {key}")
        if (
            not isinstance(name, str)
            or not name.strip()
            or not isinstance(entry.get("battery_powered", False), bool)
        ):
            raise ValueError("Invalid detector metadata")
        result[key] = dict(entry, name=name)
    return result


def make_profile(panel, zones):
    pin = str(panel["pin"])
    if not (pin.isascii() and pin.isalnum() and 1 <= len(pin) <= 32):
        raise ValueError("Invalid local panel access code")
    host = panel["host"]
    port = panel["port"]
    serial = panel["serial"]
    if (
        not isinstance(host, str)
        or not host
        or len(host) > 253
        or not isinstance(port, int)
        or not 1 <= port <= 65535
        or not isinstance(serial, str)
        or not 0 < len(serial) <= 80
    ):
        raise ValueError("Invalid panel endpoint or identity")
    zones = zone_assignments(zones)
    return dict(
        panel=dict(host=host, port=port, pin=pin, serial=serial),
        zones=zones,
        active=False,
        allow_control=False,
        partition=1,
        instance=secrets.token_hex(12),
        homekit_code=setup_code(),
        configuration_number=1,
    )


def panel_port_profile(old, args):
    """Turn the panel-side port on or off, moving the panel's address with it."""
    if not old:
        raise ValueError("Configure a panel first")
    new = dict(old, panel=dict(old["panel"]))
    if args.panel_ip:
        new["panel"]["host"] = str(ipaddress.IPv4Address(args.panel_ip))
    if args.disable_panel_port:
        port = old.get("panel_port")
        if port:
            new["panel_port"] = dict(port, enabled=False)
        return new
    link = ipaddress.IPv4Interface(args.enable_panel_port)
    if not 8 <= link.network.prefixlen <= 30:
        raise ValueError("Use a prefix from /8 to /30 for the panel link")
    panel = ipaddress.IPv4Address(new["panel"]["host"])
    hosts = set(link.network.hosts())
    if panel not in hosts or link.ip not in hosts or panel == link.ip:
        raise ValueError("Give the panel its own address on the link with --panel-ip")
    new["panel_port"] = dict(
        old.get("panel_port") or {},
        enabled=True,
        address=str(link.ip),
        prefix=link.network.prefixlen,
    )
    new["panel_port"].setdefault("cloud_relay", False)
    return new


def cloud_relay_profile(old, enabled):
    port = (old or {}).get("panel_port")
    if not port or not port.get("enabled"):
        raise ValueError("Enable the panel port first")
    return dict(old, panel_port=dict(port, cloud_relay=enabled))


def read_profile(args):
    if args.profile_stdin:
        src = json.load(sys.stdin)
        panel, zones = src["panel"], src.get("zones", {})
    else:
        zones = json.loads(args.zones.read_text()) if args.zones else {}
        if args.ha_entries:
            entries = json.loads(args.ha_entries.read_text())["data"]["entries"]
            local = [
                e
                for e in entries
                if e["domain"] == "risco" and e["data"].get("type") == "local"
            ]
            if len(local) != 1:
                raise ValueError("Expected exactly one local HA Risco entry")
            e = local[0]
            panel = dict(
                host=e["data"]["host"],
                port=e["data"]["port"],
                pin=e["data"]["pin"],
                serial=e["unique_id"],
            )
        else:
            panel = dict(
                host=input("Panel host: "),
                port=int(input("TCP port [1000]: ") or 1000),
                serial=input("Panel serial: "),
                pin=getpass.getpass("Local panel access code: "),
            )
    return make_profile(panel, zones)


def panel_port_status(enabled, relay):
    if enabled is None:
        return ""
    if not enabled:
        return "; panel port off"
    return "; panel port on, cloud relay " + ("on" if relay else "off")


def prepare_loader(console, args):
    """Finish the current session, or return status directly on supported firmware."""
    try:
        capabilities = console.request({"op": "partition"})
    except TimeoutError:
        if not (args.offline_reset or args.manual or args.ha_entries or args.profile_stdin):
            raise ValueError("USB management unavailable; use --offline-reset for a stopped appliance")
        capabilities = {}
    if capabilities.get("prepare_reset"):
        if args.status and not (args.apple_card or args.matter_card or args.pairing_card):
            state = console.request({"op": "profile_status"})
            apple = ("control enabled" if state["apple_control"] else "read-only") if state["apple_enabled"] else "disabled"
            return (f"Profile generation {state['generation']}; {state['zones']} detector assignments; "
                    f"panel {'active' if state['active'] else 'in standby'}; "
                    f"control {'enabled' if state['control'] else 'disabled'}; "
                    f"Matter {'enabled' if state['matter'] else 'disabled'}; Apple endpoint {apple}"
                    + panel_port_status(state.get("panel_port"), state.get("cloud_relay")))
        if console.request({"op": "prepare_reset"}, timeout=28).get("ready") is not True:
            raise ValueError("Panel session could not be released")

    return None


def run(args):
    import esptool
    from contextlib import redirect_stdout
    from risco_zones import Console

    console = Console(args.port)
    try:
        status = prepare_loader(console, args)
        if status is not None:
            return status
    finally:
        console.port.close()

    private_terminal = sys.stdout.isatty()
    with open(os.devnull, "w") as quiet, redirect_stdout(quiet):
        rom = esptool.detect_chip(
            args.port, connect_mode="usb-reset", connect_attempts=3
        )
        with rom:
            if rom.CHIP_NAME != "ESP32-S3":
                raise ValueError("Expected an ESP32-S3")
            chip = rom.run_stub()
            try:
                addr = profile_partition(esptool.read_flash(chip, 0x8000, 0x1000))
                banks = [
                    esptool.read_flash(chip, addr + i * BANK, BANK) for i in range(2)
                ]
                parsed = [unpack(bank) for bank in banks]
                valid = [i for i, x in enumerate(parsed) if x]
                if not valid and any(bank != b"\xff" * BANK for bank in banks):
                    raise ValueError(
                        "Both profile banks invalid; refusing to replace identity"
                    )
                newest = max(valid, key=lambda i: parsed[i][0]) if valid else None
                seq, old = parsed[newest] if valid else (0, None)
                if (
                    args.status
                    or args.show_setup_code
                    or args.pairing_card
                    or (args.apple_card and not args.enable_apple_home)
                    or args.matter_card
                ):
                    if not old:
                        return "Unconfigured"
                    if args.apple_card:
                        save_apple_card(args.apple_card, old)
                        return "Private Apple Home pairing card saved"
                    if args.matter_card:
                        setup = old.get("matter")
                        if not setup:
                            raise ValueError("Matter is disabled")
                        with os.fdopen(
                            os.open(
                                args.matter_card,
                                os.O_CREAT | os.O_EXCL | os.O_WRONLY,
                                0o600,
                            ),
                            "w",
                        ) as f:
                            from matter_pairing_code import manual_code, pretty

                            code = manual_code(setup["passcode"], setup["discriminator"])
                            json.dump(dict(setup, manual_code=pretty(code)), f)
                        return "Private Matter commissioning details saved (manual_code is what you type in)"
                    if args.pairing_card:
                        with os.fdopen(
                            os.open(
                                args.pairing_card,
                                os.O_CREAT | os.O_EXCL | os.O_WRONLY,
                                0o600,
                            ),
                            "w",
                        ) as f:
                            print(
                                "Risco " + old["instance"][:6],
                                old["homekit_code"],
                                sep="\n",
                                file=f,
                            )
                        return "Private HomeKit pairing card saved"
                    if args.show_setup_code:
                        if not private_terminal:
                            raise ValueError(
                                "Show the setup code only on a private terminal"
                            )
                        return old["homekit_code"]
                    apple = old.get("apple_home", {})
                    apple_state = ("control enabled" if apple.get("allow_control") else "read-only") if apple.get("enabled") else "disabled"
                    matter = "enabled" if old.get("matter") else "disabled"
                    port = old.get("panel_port") or {}
                    return (f"Profile generation {seq}; {len(old['zones'])} detector assignments; panel {'active' if old['active'] else 'in standby'}; control {'enabled' if old['allow_control'] else 'disabled'}; Matter {matter}; Apple endpoint {apple_state}"
                        + panel_port_status(bool(port.get("enabled")), port.get("cloud_relay")))
                if args.zone_overrides is not None:
                    if not old:
                        raise ValueError("Configure a panel first")
                    new = dict(
                        old,
                        zones=args.assignments,
                        configuration_number=old["configuration_number"] % 65535 + 1,
                    )
                elif args.enable_apple_home or args.disable_apple_home:
                    new = apple_profile(old, args.enable_apple_home)
                    if args.apple_card:
                        save_apple_card(args.apple_card, new)
                elif args.enable_apple_control or args.disable_apple_control:
                    if not old or not old.get("apple_home", {}).get("enabled"):
                        raise ValueError("Enable the Apple endpoint first")
                    new = dict(old, apple_home=dict(old["apple_home"], allow_control=args.enable_apple_control))
                elif args.enable_matter or args.disable_matter:
                    if not old:
                        raise ValueError("Configure a panel first")
                    new = dict(old)
                    if args.enable_matter and not old.get("matter"):
                        while True:
                            pin = secrets.randbelow(99999998) + 1
                            if pin % 11111111 and pin not in (12345678, 87654321):
                                break
                        new["matter"] = {
                            "passcode": pin,
                            "discriminator": secrets.randbelow(4096),
                        }
                    if args.disable_matter:
                        new.pop("matter", None)
                elif args.enable_panel_port or args.disable_panel_port:
                    new = panel_port_profile(old, args)
                elif args.enable_cloud_relay or args.disable_cloud_relay:
                    new = cloud_relay_profile(old, args.enable_cloud_relay)
                elif args.enable_control or args.disable_control:
                    if not old:
                        raise ValueError("Configure a panel first")
                    new = dict(old, allow_control=args.enable_control)
                elif args.activate or args.standby:
                    if not old:
                        raise ValueError("Configure a panel first")
                    new = dict(old, active=args.activate)
                else:
                    new = args.profile
                    if old and new["panel"]["serial"] == old["panel"]["serial"]:
                        if old.get("apple_home"):
                            new["apple_home"] = old["apple_home"]
                        if old.get("matter"):
                            new["matter"] = old["matter"]
                        if old.get("panel_port"):
                            new["panel_port"] = old["panel_port"]
                        new.update(
                            instance=old["instance"],
                            homekit_code=old["homekit_code"],
                            configuration_number=old["configuration_number"]
                            + (new["zones"] != old["zones"]),
                        )
                    if new["configuration_number"] > 65535:
                        new["configuration_number"] = 1
                if new == old:
                    return "Already configured as requested"
                nxt = 1 - newest if valid else 0
                blob = pack(seq + 1, new)
                esptool.write_flash(chip, [(addr + nxt * BANK, blob)], no_progress=True)
                actual = esptool.read_flash(chip, addr + nxt * BANK, len(blob))
                if actual != blob:
                    raise ValueError("Profile readback failed")
                return f"Verified generation {seq+1}, {len(new['zones'])} zones; panel {'active' if new['active'] else 'in standby'}"
            finally:
                chip.watchdog_reset()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--port", required=True, help="USB serial path for this appliance")
    p.add_argument("--offline-reset", action="store_true", help="Allow loader access when a stopped appliance cannot answer USB management")
    action = p.add_mutually_exclusive_group(required=True)
    for name in (
        "manual",
        "profile-stdin",
        "activate",
        "standby",
        "status",
        "show-setup-code",
        "enable-apple-home",
        "disable-apple-home",
        "enable-apple-control",
        "disable-apple-control",
        "enable-matter",
        "disable-matter",
        "enable-control",
        "disable-control",
        "disable-panel-port",
        "enable-cloud-relay",
        "disable-cloud-relay",
    ):
        action.add_argument("--" + name, action="store_true")
    action.add_argument("--ha-entries", type=Path, help="HA core.config_entries file")
    action.add_argument(
        "--matter-card",
        type=Path,
        help="Create a private file of Matter commissioning parameters",
    )
    action.add_argument(
        "--pairing-card",
        type=Path,
        help="Create a new owner-only file with the HomeKit setup code",
    )
    action.add_argument(
        "--zone-overrides",
        type=Path,
        help="Replace reviewed per-zone detector assignments without changing credentials",
    )
    action.add_argument(
        "--enable-panel-port",
        metavar="BRIDGE_IP/PREFIX",
        help="Use the second Ethernet port for the panel, e.g. 192.168.250.1/30",
    )
    p.add_argument(
        "--panel-ip",
        help="The panel's address, with --enable-panel-port or --disable-panel-port",
    )
    p.add_argument("--apple-card", type=Path, help="Write a private Apple pairing card with --enable-apple-home or --status")
    p.add_argument(
        "--zones",
        type=Path,
        help="JSON mapping of panel zone numbers to kinds and names",
    )
    args = p.parse_args()
    if args.apple_card and not (args.enable_apple_home or args.status):
        p.error("--apple-card requires --enable-apple-home or --status")
    if args.panel_ip and not (args.enable_panel_port or args.disable_panel_port):
        p.error("--panel-ip requires --enable-panel-port or --disable-panel-port")
    try:
        if args.zone_overrides is not None:
            args.assignments = zone_assignments(
                json.loads(args.zone_overrides.read_text())
            )
        if args.manual or args.ha_entries or args.profile_stdin:
            args.profile = read_profile(args)
        print(run(args))
    except (KeyError, ValueError, OSError) as err:
        sys.exit(
            f"Provisioning failed ({type(err).__name__}); check USB, profile and partition layout"
        )


if __name__ == "__main__":
    main()
