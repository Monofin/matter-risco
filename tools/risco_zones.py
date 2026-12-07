"""Review the running bridge over USB. Serve the editor only on IPv4 loopback."""

import argparse
from html import escape
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import secrets
import threading
import time
from urllib.parse import parse_qs

import serial


class Console:
    def __init__(self, device):
        self.port = serial.Serial(
            baudrate=115200, timeout=0.3, write_timeout=1, exclusive=True
        )
        self.port.port = device
        self.port.dtr = self.port.rts = False
        self.port.open()
        self.lock = threading.Lock()

    def request(self, op, timeout=6):
        with self.lock:
            token = secrets.randbits(32)
            request = json.dumps([token, op], separators=(",", ":")).encode("ascii")
            self.port.write(b"RZ1 " + request + b"\n")
            deadline = time.monotonic() + timeout
            line = bytearray()
            while time.monotonic() < deadline:
                fragment = self.port.read_until(b"\n", 16384)
                line.extend(fragment)
                if len(line) > 16384:
                    raise ValueError("Unexpected USB reply size")
                if not line.endswith(b"\n"):
                    continue
                if line.startswith(b"RZ1 "):
                    try:
                        reply, value = json.loads(line[4:])
                        if reply == token and isinstance(value, dict):
                            return value
                    except (TypeError, ValueError):
                        pass
                line.clear()
            raise TimeoutError("USB did not answer")

    def inventory(self):
        after, generation, rows = 0, None, []
        while True:
            page = self.request({"op": "list", "after": after})
            if generation is not None and page["generation"] != generation:
                raise ValueError("Inventory changed while reading")
            generation = page["generation"]
            rows.extend(page["rows"])
            cursor = page["next"]
            if cursor is None:
                return generation, rows
            if not after < cursor <= 65535:
                raise ValueError("Invalid USB page")
            after = cursor


PROJECTIONS = {
    "contact": ("Contact", "Contact"),
    "door": ("Contact", "Contact"),
    "window": ("Contact", "Contact"),
    "motion": ("Motion", "—"),
    "pir": ("Motion", "Occupancy"),
    "vibration": ("Motion", "—"),
    "smoke": ("Smoke", "—"),
    "heat": ("—", "—"),
    "water_leak": ("Leak", "Leak"),
    "carbon_monoxide": ("Carbon monoxide", "—"),
}


def zones_page(generation, rows, all_zones, token):
    parts = [
        '<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">'
        "<title>Risco zones</title><main><h1>Risco zones</h1><nav>"
        '<a href="/">Needs review</a> · <a href="/all">All zones</a> · <a href="/partition">Partition</a></nav>'
        "<p>Last complete panel inventory. Changes apply to the bridge.</p>"
    ]
    selected = [r for r in rows if all_zones or r["review"]]
    if not rows:
        parts.append(
            "<p>No installed zones in the saved inventory.</p>"
            if generation
            else "<p>Waiting for the first complete panel inventory.</p>"
        )
    elif not selected:
        parts.append("<p>All installed zones in this partition have been reviewed.</p>")
    for r in selected:
        zone = int(r["id"])
        kind = r["kind"]
        title = escape(r["name"] or f"Zone {zone}")
        hk, matter = PROJECTIONS.get(kind, ("—", "—"))
        parts.append(
            f'<section><h2>{title}</h2><p>Zone {zone} · Panel type {int(r["alarm_type"])}'
            f' · Link {escape(r["link"] or "unspecified")} · Partition mask {escape(r["partitions"])}'
            f" · HomeKit {hk} · Matter {matter}</p>"
        )
        if r["included"]:
            parts.append(
                f'<form method="post" action="/review"><input type="hidden" name="csrf" value="{token}">'
                f'<input type="hidden" name="id" value="{zone}">'
                f'<input type="hidden" name="generation" value="{generation}">'
                f'<label>Detector function <select name="kind" required>'
            )
            if r["review"]:
                parts.append(
                    '<option value="" selected disabled>Choose a function</option>'
                )
            choices = {"hidden": "Keep unpublished"}
            for k in PROJECTIONS:
                if (
                    r["alarm_type"] in (27, 29)
                    and k != {27: "water_leak", 29: "carbon_monoxide"}[r["alarm_type"]]
                ):
                    continue
                choices[k] = k.replace("_", " ").capitalize()
            for k, label in choices.items():
                checked = (
                    " selected" if k == kind or (k == "hidden" and r["hidden"]) else ""
                )
                parts.append(f'<option value="{k}"{checked}>{label}</option>')
            parts.append("</select></label> <button>Save</button></form>")
            if kind is not None:
                exposed = r.get("bypass_switch", False)
                label = "Remove bypass switch" if exposed else "Expose bypass switch"
                parts.append(
                    f'<form method="post" action="/bypass-switch"><input type="hidden" name="csrf" value="{token}">'
                    f'<input type="hidden" name="id" value="{zone}"><input type="hidden" name="generation" value="{generation}">'
                    f'<button name="expose" value="{int(not exposed)}">{label}</button></form>'
                )
        else:
            parts.append("<p>Outside the selected partition.</p>")
        parts.append("</section>")
    return "".join(parts) + "</main></html>"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def check_host(self):
        if self.headers.get("Host") != self.server.authority:
            self.send_error(403)
            return False
        return True

    def respond(self, code, body):
        data = body.encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header(
            "Content-Security-Policy",
            "default-src 'none'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'",
        )
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if not self.check_host():
            return
        if self.path not in ("/", "/all", "/partition"):
            return self.send_error(404)
        try:
            if self.path == "/partition":
                settings = self.server.console.request({"op": "partition"})
                partition = int(settings["partition"])
                mode = settings["partial_set"]
                choices = {"stay": "Stay", "night": "Night"}
                if mode not in choices:
                    raise ValueError("Unknown partial-set mapping")
                options = "".join(
                    f'<option value="{k}"{" selected" if mode == k else ""}>{v}</option>'
                    for k, v in choices.items()
                )
                return self.respond(
                    200,
                    '<!doctype html><meta charset="utf-8"><title>Partition</title>'
                    f'<main><a href="/all">Zones</a><h1>Partition {partition}</h1>'
                    f'<form method="post" action="/partition"><input type="hidden" name="csrf" value="{self.server.csrf}">'
                    f'<input type="hidden" name="partition" value="{partition}">'
                    f'<input type="hidden" name="expected" value="{mode}">'
                    f'<label>HomeKit mode for partial set <select name="value">{options}</select></label> '
                    "<button>Save</button></form></main>",
                )
            generation, rows = self.server.console.inventory()
            self.respond(
                200, zones_page(generation, rows, self.path == "/all", self.server.csrf)
            )
        except (OSError, ValueError, KeyError):
            self.respond(
                503, "Could not read a consistent inventory over USB. Refresh to retry."
            )

    def do_POST(self):
        if not self.check_host():
            return
        if self.path not in ("/review", "/partition", "/bypass-switch"):
            return self.send_error(404)
        if self.headers.get("Origin") != "http://" + self.server.authority:
            return self.send_error(403)
        try:
            size = int(self.headers.get("Content-Length", 0))
            if not 0 < size <= 512:
                return self.send_error(413)
            form = parse_qs(self.rfile.read(size).decode("ascii"), strict_parsing=True)
            if not secrets.compare_digest(form["csrf"][0], self.server.csrf):
                return self.send_error(403)
            if self.path == "/partition":
                expected, value = form["expected"][0], form["value"][0]
                if expected not in ("stay", "night") or value not in ("stay", "night"):
                    return self.send_error(400)
                op = dict(
                    op="set_partial",
                    partition=int(form["partition"][0]),
                    expected=expected,
                    value=value,
                )
            elif self.path == "/bypass-switch":
                expose = form["expose"][0]
                if expose not in ("0", "1"):
                    return self.send_error(400)
                op = dict(
                    op="expose_bypass",
                    generation=int(form["generation"][0]),
                    id=int(form["id"][0]),
                    enabled=expose == "1",
                )
            else:
                kind = form["kind"][0]
                if kind != "hidden" and kind not in PROJECTIONS:
                    return self.send_error(400)
                op = dict(
                    op="review",
                    generation=int(form["generation"][0]),
                    id=int(form["id"][0]),
                    kind=None if kind == "hidden" else kind,
                )
        except (KeyError, ValueError):
            return self.send_error(400)
        try:
            result = self.server.console.request(op)
            if result.get("saved") is not True:
                return self.respond(
                    409,
                    escape(result.get("error", "Review declined"))
                    + ' · <a href="/">Reload</a>',
                )
        except (OSError, ValueError):
            return self.respond(
                503, 'Save unconfirmed. <a href="/all">Read back the inventory</a>.'
            )
        self.send_response(303)
        self.send_header(
            "Location", "/partition" if self.path == "/partition" else "/all"
        )
        self.end_headers()


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("device")
    args.add_argument("--listen-port", type=int, default=8765)
    opts = args.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", opts.listen_port), Handler) as http:
        http.authority = "127.0.0.1:" + str(http.server_port)
        http.csrf = secrets.token_urlsafe(32)
        http.console = Console(opts.device)
        try:
            print("Zones editor on http://" + http.authority, flush=True)
            http.serve_forever()
        finally:
            http.console.port.close()


if __name__ == "__main__":
    main()
