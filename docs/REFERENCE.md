# Reference

The detail behind the [README](../README.md) and the [Quickstart](../QUICKSTART.md): how the bridge talks to the panel, every Linux setting, zone management, deployment, Home Assistant migration, testing and licences. Appliance build and USB options are in [firmware/waveshare-s3/README.md](../firmware/waveshare-s3/README.md).

## How the bridge talks to the panel

The bridge uses the same local protocol as Risco's configuration software, over TCP to the IP module (port 1000 by default).

- **Login.** It asks for the panel's Remote ID, requests a local session, sends the configuration-software access code, then checks the panel's serial number against the one you configured. A wrong code or serial stops the bridge from retrying, so it can't trigger a lockout.
- **Reading.** On each connection it reads the panel's zone inventory (labels, alarm types, partitions, link types) and a full status snapshot. After that it follows the panel's own push notifications, with a periodic keep-alive.
- **Writing.** It sends arm, stay, disarm or bypass only when a paired HomeKit admin asks and control is enabled. It then reads the panel back and reports success only when the new state is confirmed.
- **Sessions.** The panel allows one local session. The bridge logs out cleanly (`DCN`) on shutdown, before a firmware update and when told to stand by. After a failure it reconnects with a back-off from 5 to 60 seconds.
- **Security.** The traffic is "encrypted" with an XOR keystream derived from the Remote ID, which the panel hands to anyone who asks. Treat the link as plain text. That's why the [two-port deployment](#deployment-on-a-two-port-host) keeps it off the home LAN.

The Risco Cloud and the iRISCO app use a separate outbound connection from the IP module (to `riscocloud.com`, TCP 33000), and work alongside the bridge.

## Linux configuration

Build with `cargo build --release --locked` and run `matter-risco STATE_DIR`. Give the service its own folder with mode 0700. Inside it:

| File | Mode | What it holds |
| --- | --- | --- |
| `bridge.json` | 0600 | The configuration below. Contains the Matter passcode. |
| `panel-code` | 0600 | The panel access code. |
| `homekit-code` | 0600 | The HomeKit setup code, in Apple's `XXX-XX-XXX` format. Read only on first start. |
| `apple-homekit-code` | 0600 | Setup code for the optional second Apple Home endpoint. |
| `hap-pairings.json`, `apple-pairings.json` | created | HomeKit identity and paired controllers. |
| `fabrics/` | created | Matter fabrics. |
| `catalogue.json` | created | Discovery mode: inventory and your zone choices. |
| `control.sock` | created | Discovery mode: the zone-management socket. |

`bridge.json` fields:

| Field | Required | Meaning |
| --- | --- | --- |
| `panel_address` | yes | IP module address and port, e.g. `"192.168.1.50:1000"`. |
| `panel_serial` | yes | The panel's serial number. The bridge refuses any other panel. |
| `instance_id` | yes | 24 hex digits, chosen once and kept. It's the bridge's identity. |
| `matter_port`, `passcode`, `discriminator` | yes | Matter listening port (normally 5540) and commissioning details. |
| `homekit` | for HomeKit | See the next table. |
| `discover` | no | `true` to publish what the panel reports. See [Discovery mode](#discovery-mode). |
| `sensor_zones` | no | Zone number → `{"kind", "name", "battery_powered"}`. In discovery mode, these are your assignments for zones the panel type doesn't classify. |
| `contact_zones` | no | Older shorthand: a list of zone numbers that are contacts. |
| `apple_home` | no | Discovery mode: `{"allow_control": false}` adds a second endpoint for Apple Home on the next TCP port. |
| `matter_interface` | no | Network interface for Matter on a host with more than one port, e.g. `"lan0"`. |
| `cloud_relay` | no | Two-port hosts: `{"listen": "192.168.250.1:33000"}` carries the panel's Risco Cloud connection without routing. Optional `upstream_host` (default `riscocloud.com`) and `upstream_port` (default `33000`). See [Deployment on a two-port host](#deployment-on-a-two-port-host). |

`homekit` fields:

| Field | Default | Meaning |
| --- | --- | --- |
| `name` | | Accessory name shown when pairing. |
| `bind` | | The host's LAN address and port, e.g. `"192.168.1.20:51826"`. A loopback address disables advertising, which is useful for tests. |
| `partition_id` | | The Risco partition to show (one only). |
| `partition_name` | | Name of the Security System accessory. |
| `allow_partition_control` | `false` | Let paired HomeKit admins arm and disarm. |
| `partial_set` | `"stay"` | Show the panel's partial set as `"stay"` or `"night"`. |
| `bypass_switches` | `[]` | Zone numbers that get a bypass switch (static mode). |
| `configuration_number` | `1` | Increase when you change the accessory layout by hand (static mode). |
| `max_connections` | `16` | Concurrent HomeKit connections. |
| `refuse_local` | `[]` | Local addresses HomeKit closes connections on without reading them. The appliance uses it for its panel-side port. On Linux, binding to the LAN address already does the job. |

Detector kinds: `contact`, `door`, `window`, `motion`, `pir`, `vibration`, `smoke`, `heat`, `water_leak` and `carbon_monoxide`. Use `pir` only for a confirmed passive infrared detector, because only that becomes a Matter occupancy sensor. `heat` is accepted but not published, because a heat relay reports neither a temperature nor smoke.

Other modes:

- `matter-risco STATE_DIR --inventory` prints the panel's zone inventory as JSON and exits. It takes the panel's one local session while it runs. The output contains your zone labels.
- `matter-risco STATE_DIR --observe-homekit` prints each zone's HomeKit reading as JSON lines, without starting HomeKit or Matter.

Stop the service before backing up or restoring the state folder. With the same panel and zone numbers, a restored folder keeps every controller's pairing and room assignment. Run one instance per folder.

### Running as a systemd service

```ini
[Unit]
Description=Risco to HomeKit and Matter bridge
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/matter-risco /var/lib/matter-risco
User=matter-risco
StateDirectory=matter-risco
StateDirectoryMode=0700
Restart=always
RestartSec=10
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
CapabilityBoundingSet=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
SystemCallFilter=@system-service
MemoryMax=128M

[Install]
WantedBy=multi-user.target
```

SIGTERM, which is what `systemctl stop` sends, logs out of the panel before the bridge exits.

## Discovery mode

With `"discover": true` the Linux service runs the same supervisor as the appliance.

- The panel's inventory decides which zones exist. Water-leak and CO zones are published by type. `sensor_zones` and `contact_zones` become assignments for zones the panel can't classify.
- The `homekit` section is required. Its `partition_id`, `allow_partition_control` and `configuration_number` play the roles of the appliance's partition, control setting and starting revision.
- The catalogue (inventory, your reviews, the partial-set mapping and bypass switches) is kept in `catalogue.json`. When the layout changes, the HomeKit endpoints restart with a new configuration number, and the panel session carries on without logging in again.
- If a zone disappears, or its alarm type or link changes, its assignment is suspended until you confirm it again.

Zone management uses the appliance's line protocol on `control.sock`, reachable only by the service user. Each request is one line, `RZ1 [token, {"op": ...}]`, answered by `RZ1 [token, reply]`:

| Operation | Fields | Does |
| --- | --- | --- |
| `list` | `after` | One page of zones after the given zone number, with what each is published as and whether it needs review. |
| `review` | `generation`, `id`, `kind` (or `null` to hide) | Confirm or hide a zone. `generation` comes from `list`, so a stale page is refused. |
| `expose_bypass` | `generation`, `id`, `enabled` | Add or remove a zone's bypass switch. |
| `set_partial` | `partition`, `expected`, `value` | Show partial set as `"stay"` or `"night"`. |
| `partition` | | The current partition and partial-set mapping. |
| `profile_status` | | A summary of the settings. |
| `prepare_reset` | | Log out of the panel for maintenance. The bridge resumes after 30 seconds. |

```sh
echo 'RZ1 [1,{"op":"list","after":0}]' | socat - UNIX-CONNECT:/var/lib/matter-risco/control.sock
```

## Deployment on a two-port host

A small Linux box with two Ethernet ports can sit inside or beside the panel, so the panel's protocol and access code never touch the home network. One port (`panel0` below) is a short cable to the IP module. The other (`lan0`) goes to the home LAN. The appliance can do the same with a second Ethernet module: see [A second port on the appliance](#a-second-port-on-the-appliance).

- Give `panel0` a static `/30`, for example host `192.168.250.1`, panel `192.168.250.2`. Program the panel with that static IP and mask `255.255.255.252`. Its gateway and DNS don't matter, because nothing is routed.
- Set `homekit.bind` to the `lan0` address, `"matter_interface": "lan0"` and `"panel_address": "192.168.250.2:1000"`.
- Power the box from the panel's battery-backed supply through a 12 V to 5 V converter, or from a Risco power-supply expander, so it keeps running through a mains cut. The main board's auxiliary output is shared with keypads and detectors.

**Keeping the Risco Cloud.** If the panel reports to the Risco Cloud, don't route it. Let the bridge carry that one connection instead:

1. Add `"cloud_relay": {"listen": "192.168.250.1:33000"}` to `bridge.json`.
2. In the panel's cloud settings (installer menu or Risco's configuration software), change the server from `riscocloud.com` to `192.168.250.1`, and leave the port at `33000`.

The bridge accepts that connection only from the panel's address, one at a time, opens its own connection to `riscocloud.com:33000` and copies bytes both ways. It never forwards packets, so `ip_forward` stays at 0, and nothing else on the panel side can reach your LAN or the internet. The cloud's address is looked up afresh for every connection. The log shows `Cloud relay connected` and, when it ends, the bytes each way.

nftables rules for the host then allow HomeKit, Matter and mDNS on `lan0`, and only the relay and replies from the panel:

```
table inet risco {
  set admin { type ipv4_addr; flags interval; elements = { 192.168.1.0/24 } }
  chain input {
    type filter hook input priority 0; policy drop;
    ct state established,related accept
    iif lo accept
    iifname "panel0" ip saddr 192.168.250.2 tcp dport 33000 accept
    iifname "lan0" tcp dport { 51826, 51827 } accept
    iifname "lan0" udp dport { 5540, 5353 } accept
    iifname "lan0" ip6 nexthdr icmpv6 accept
    iifname "lan0" tcp dport 22 ip saddr @admin accept
  }
  chain forward {
    type filter hook forward priority 0; policy drop;
  }
  chain output {
    type filter hook output priority 0; policy accept;
    oifname "panel0" ip daddr != 192.168.250.2 drop
  }
}
```

Without the cloud, drop `cloud_relay` and the `tcp dport 33000` rule.

To switch from the appliance, put the appliance in standby first (`tools/risco_setup.py --port … --standby`), then start the service. Never run both against one panel.

## A second port on the appliance

The Waveshare board's own Ethernet chip is wired internally, but its header has free pins for a second W5500 module, such as the common blue "W5500 Ethernet module" boards with a 2×5 header. The panel then plugs into that module and stays off your home network, as in the two-port deployment above. The second port only starts when you turn it on, so the same firmware runs unchanged on a board without the module.

**Wiring.** Pin numbers are the Pico-style header positions printed on the Waveshare board.

| W5500 module | ESP32-S3 | Header pin |
| --- | --- | --- |
| SCLK | GPIO40 | 11 |
| MOSI (MOSI/SI) | GPIO41 | 10 |
| MISO (MISO/SO) | GPIO42 | 9 |
| CS (SCS) | GPIO39 | 12 |
| INT | GPIO38 | 14 |
| RST | GPIO21 | 35 |
| 3.3V | 3V3 out | 36 |
| GND | GND | 13 |

Leave the module's 5V pin unconnected. Keep the wires short, ideally under 10 cm. The link runs at 10 MHz.

**Turning it on.** Program the panel's IP module with a static address on a private link, for example `192.168.250.2` with mask `255.255.255.252`. Then tell the bridge its own address on that link and the panel's new one:

```sh
python3 tools/risco_setup.py --port "$PORT" --enable-panel-port 192.168.250.1/30 --panel-ip 192.168.250.2
python3 tools/risco_setup.py --port "$PORT" --enable-cloud-relay     # only if the panel uses the Risco Cloud
```

With the cloud relay on, set the panel's cloud server to `192.168.250.1`, port `33000`, as described above. `--status` shows whether the panel port and the relay are on. `--disable-panel-port --panel-ip ADDRESS` moves the panel back to the LAN, and `--disable-cloud-relay` stops the relay.

**What the bridge does on that port.** It has a fixed address, with no gateway, DNS, DHCP or IPv6, and the bridge never routes between the ports. HomeKit closes any connection that arrives on the panel-side address, and mDNS and Matter run only on the LAN port. If the module is missing or not responding, the log shows `Panel port did not start` and the bridge carries on with its LAN port.

## Home Assistant

### Moving from the Risco integration

To try the bridge, pair it with Home Assistant's **HomeKit Device** integration. Home Assistant imports the Security System as an alarm panel, the detectors as binary sensors and any bypass switches as switches. Its **HomeKit Bridge** can carry on exporting those entities to Apple Home. Only one program can hold the panel session at a time, throughout.

1. Back up the Home Assistant configuration. Note the alarm and sensor entity IDs, device triggers and HomeKit Bridge filters. Check which panel trouble flags your automations use against the [state coverage](../firmware/waveshare-s3/STATE-COVERAGE.md).
2. Disable the Risco integration and let the bridge take the session. Check that fresh readings arrive before changing anything else. Keep entity IDs where you can, and rebind device-ID triggers by hand. Automations that used "Home" for partial set need a look if you map partial set to Night.
3. Test a detector in both directions, an arm and disarm with readback, and the state after a controller reconnect. To roll back, put the bridge in standby before re-enabling the Risco integration.
4. To let Apple Home own the bridge directly, either use the appliance's second Apple endpoint (Quickstart step 9) or move the pairing from Home Assistant to Apple Home. Apple Home sees new accessories, so rooms, scenes and automations need reassigning.

[HomeKit Device](https://www.home-assistant.io/integrations/homekit_controller/) · [HomeKit Bridge](https://www.home-assistant.io/integrations/homekit/)

### Risco Bridge Status for Home Assistant

The optional **Risco Bridge Status** custom integration adds read-only binary sensors to the devices that HomeKit Device created. Each zone gets "armed" and "alarmed" indicators. The panel gets low battery, AC trouble, three monitoring-station faults, phone-line trouble, clock trouble and case tamper. It uses the existing HomeKit pairing. It doesn't add tiles in Apple Home.

Copy `ha/custom_components/risco_bridge_status` into your Home Assistant `custom_components/` folder and restart. Pair the bridge through **HomeKit Device**, then add **Risco Bridge Status** and choose the bridge. Tested with Home Assistant Core 2026.11.3. It uses HomeKit Device's internal session API, so check it after Home Assistant upgrades. Removing it leaves the HomeKit pairing alone.

## Testing

`cargo test --release --locked --workspace` runs the unit and protocol tests. The [bench tests](../tests/bench/README.md) run the real binary against a simulated panel, with independent HomeKit and Matter controllers. They cover smoke on and clear, contact polarity, PIR occupancy, leaks, alarm readback, refusals, disconnects and restarts. `tests/bench/discovery.py` covers discovery mode, the catalogue, socket management, session handover and logout on shutdown. `tests/bench/cloud_relay.py` covers the cloud relay (both directions, strangers refused before the cloud is dialled) and HomeKit refusing a panel-side address.

The Matter side uses development attestation credentials. A real panel, the Apple Home app and Home Assistant's Matter integration each need their own acceptance check on your installation.

## Licences and notices

The project's own code is available under MIT or Apache-2.0. The native HomeKit transport and the local SRP changes keep their upstream licences and provenance: see the [HAP transport and SRP notices](../crates/hap-ip/README.md) and the [PyRisco local-protocol notice](../notices/PyRisco-MIT.txt).

The Matter code generator pulls in three MPL-2.0 packages: `brownstone`, `indent_write` and `nom-supreme`. Cargo fetches them from upstream, and this repository contains no copies or patches. The appliance builds against ESP-IDF 5.4.1 and Espressif mDNS 1.11.1. Both are Apache-2.0 at the top level, and individual SDK components carry their own notices. Collect those notices before you distribute a firmware binary.

Dependency checks, from the repository root:

```sh
for manifest in Cargo.toml firmware/waveshare-s3/Cargo.toml bench/waveshare-s3-eth/Cargo.toml; do
    cargo deny --locked --all-features --manifest-path "$manifest" --config deny.toml check || exit 1
done
```
