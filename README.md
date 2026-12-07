# Local Risco bridge

One authenticated local panel session supplies both frontends. Apple Home can pair with a native HomeKit accessory for the alarm and its sensors. A Matter controller such as Home Assistant can independently subscribe to the supported sensors. Neither frontend needs HA, MQTT or a cloud account to run.

| Installed function | Native HomeKit | Matter |
| --- | --- | --- |
| Alarm partition | Security System. Current state includes triggered. Supported targets are stay, away and disarmed. | Sensor projection only |
| Door, window or contact | Contact Sensor | Contact Sensor |
| Confirmed passive infrared detector | Motion Sensor | Occupancy Sensor, following the panel’s active and clear reports |
| Motion detector of unknown technology | Motion Sensor | Omitted until the detector type is known |
| Shock or vibration | Motion Sensor with the configured shock detector name | Omitted |
| Confirmed smoke detector | Smoke Sensor | Omitted |
| Confirmed CO detector | Carbon Monoxide Sensor | Omitted |
| Water-leak detector | Leak Sensor | Water Leak Detector |
| Heat-threshold relay | Available in the source model | Omitted |

A binary heat input supplies neither a temperature reading nor a smoke indication. The binary smoke and CO inputs supply no self-test or end-of-service information. A panel alarm flag is distinct from the current physical input. Battery-powered zones expose the reported low-battery flag in HomeKit. A lost panel connection makes the HomeKit readings unavailable and the Matter endpoints unreachable.

## Deployment

The Linux build runs the HomeKit and Matter frontends together. The wired microcontroller has its own build, USB configuration interface and deployment instructions. [Waveshare ESP32-S3-ETH appliance](firmware/waveshare-s3/README.md)

The appliance discovers installed zones from the authenticated panel. The Linux service does the same with `"discover": true` (see [Discovery mode](#discovery-mode)); without it, it publishes only its configured zone list. Both support a one-shot `--inventory` inspection. [Zone discovery and detector assignments](firmware/waveshare-s3/README.md#configure-by-usb)

## Configuration

Build with `cargo build --release --locked` and run `matter-risco STATE_DIR`. Give the service its own directory with mode 0700. Put the panel access code in `panel-code` and the instance configuration in `bridge.json`, both mode 0600. The configuration contains the private Matter commissioning passcode. Choose and keep a stable 24-hex-digit `instance_id`, the enrolled panel serial, panel socket address, Matter port, discriminator and a valid unique Matter passcode. Earlier `contact_zones` arrays continue to work.

The following fragment adds a partition and two installed detectors to an existing instance. Replace the example bind address with the bridge host's LAN address. Loopback binding supports isolated verification without a HomeKit discovery advertisement.

```json
{
  "homekit": {
    "name": "Panel bridge",
    "bind": "192.0.2.10:51826",
    "partition_id": 1,
    "partition_name": "House alarm",
    "allow_partition_control": false,
    "configuration_number": 1
  },
  "sensor_zones": {
    "3": {"kind": "smoke", "name": "Smoke detector", "battery_powered": true},
    "7": {"kind": "pir", "name": "Hall motion"}
  }
}
```

Use the panel’s actual zone number. Supported kinds are `contact`, `door`, `window`, `motion`, `pir`, `vibration`, `smoke`, `heat`, `water_leak` and `carbon_monoxide`. Assign `pir` only to a confirmed passive infrared detector. Use `matter-risco STATE_DIR --observe-homekit` for a local readout of the sensor projection.

For native HomeKit, supply a private `homekit-code` file (0600) with a unique setup code in Apple's eight-digit, hyphenated format. On first start the bridge creates `hap-pairings.json`. Stop the instance before backing up or restoring the private state directory, including the HomeKit identity, controller pairings and Matter `fabrics/`. Reusing that state with the same enrolled panel and zone numbers preserves controller references. Increment `configuration_number` when changing the advertised accessory layout. Run one instance per state directory.

Partition control defaults to disabled. When enabled, an authenticated HomeKit administrator may request a supported mode. The bridge sends the command once and reads back the panel. Acknowledgement alone cannot confirm a mode change. A rejected or unconfirmed request fails, and later panel reports still update the displayed state. Group arming without a known whole-partition equivalent leaves the mode unavailable. The separate triggered indication follows the partition alarm flag.

## Discovery mode

Set `"discover": true` to run the same supervisor as the appliance. The panel's inventory decides which zones exist, `sensor_zones` and `contact_zones` become installer assignments for zones the panel type cannot classify, and water-leak and CO zones are published by type. A `homekit` section is required; its `partition_id`, `allow_partition_control` and `configuration_number` play the roles of the appliance profile's partition, control and revision. The catalogue (inventory, reviews, partial-set mapping and bypass switches) persists in `catalogue.json` (0600). A layout change restarts the HomeKit endpoints with a new configuration number while the panel session carries on.

Add `"apple_home": {"allow_control": false}` for a second endpoint on the next TCP port, paired directly with Apple Home. It needs its own private `apple-homekit-code` file and keeps its pairings in `apple-pairings.json`. On a host with more than one network port, set `homekit.bind` to the LAN address and `"matter_interface"` to the LAN interface name.

Zone management uses the appliance's line protocol on the Unix socket `control.sock` in the state directory, reachable only by the service user. Each request is one line, `RZ1 [token, {"op": ...}]`, answered with `RZ1 [token, reply]`. Operations are `list` (`after`), `review` (`generation`, `id`, `kind` or null to hide), `expose_bypass`, `set_partial`, `partition`, `profile_status` and `prepare_reset` (log out of the panel for maintenance, resuming after 30 s). For example:

```sh
echo 'RZ1 [1,{"op":"list","after":0}]' | socat - UNIX-CONNECT:/var/lib/matter-risco/control.sock
```

SIGTERM logs out of the panel before exit, so the appliance or another client can log in straight away. Run only one panel client at a time.

## Bench qualification

Run `cargo test --release --locked --workspace`. The end-to-end trial uses a simulated panel and independent HomeKit and Matter controllers. It exercises both frontends concurrently, including smoke on and clear, contact polarity, PIR occupancy and leak state, alarm-mode readback, refusal, disconnect and restart. See the [bench instructions](tests/bench/README.md). `tests/bench/discovery.py` exercises discovery mode against the simulated panel.

The Matter implementation uses development attestation credentials. The physical panel, Apple Home app and Home Assistant Matter integration need a separate acceptance run. Before replacing an HA HomeKit export, record its room and automation references. Apple will see the new native bridge as a separate accessory. Qualify the new instance read-only first, allowing for the panel's local session limit. Stop the replacement before restoring the previous panel client.

## Upstream notices

The project’s original code is available under MIT or Apache-2.0. The native HAP transport and local SRP changes retain their respective upstream licences and provenance. [HAP transport and SRP notices](crates/hap-ip/README.md) · [PyRisco local-protocol notice](notices/PyRisco-MIT.txt)

The Matter code generator pulls in three MPL-2.0 packages, `brownstone`, `indent_write` and `nom-supreme`. Cargo fetches their upstream sources. The repository contains no local copies or patches to those packages. The ESP appliance also builds against ESP-IDF 5.4.1 and Espressif mDNS 1.11.1. Their top-level licences are Apache-2.0, and individual SDK components carry their own notices. Review the linked components and collect their notices before distributing a firmware binary.

Run the dependency checks from the repository root. The host, appliance and Ethernet bench each have a separate lockfile.

```sh
for manifest in Cargo.toml firmware/waveshare-s3/Cargo.toml bench/waveshare-s3-eth/Cargo.toml; do
    cargo deny --locked --all-features --manifest-path "$manifest" --config deny.toml check || exit 1
done
```

## Staged Home Assistant migration

For a trial, pair the Rust bridge with HA's **HomeKit Device** integration. HA imports the security system as an alarm control panel, the projected detectors as binary sensors, and enabled bypass switches as switches. HA's existing **HomeKit Bridge** can export those entities to Apple Home. The Risco panel needs a single local session owner throughout.

1. Snapshot the HA configuration and registry. Record the existing alarm and sensor entity IDs, device triggers, HomeKit export filters and any accessory-mode entries. Check which panel diagnostics and zone flags the automations consume against the appliance state coverage.
2. For a bounded live trial, disable the old Risco integration, let the Rust bridge take the session, and verify fresh observations in HA before changing exports. Preserve retained entity IDs where possible and explicitly rebind device-ID triggers. Check automations that previously used Home for partial set when the bridge maps it to Night.
3. Keep the HA-to-Apple pairing through the trial. Verify a detector changing in both directions, alarm readback and the reported state after a controller reconnect. For rollback, release the Rust session before re-enabling the old integration and restoring its entity mappings.
4. For direct Apple ownership, remove the accessory pairing from HA and pair the Rust HAP bridge with Apple Home. Replace the relevant HA-exported accessories and expect to reassign Apple rooms, scenes and automations for new accessory identities. Qualify an independent HA feed first if automations must continue reading the alarm. The current Matter projection covers contacts, PIR occupancy and leaks.

[HomeKit Device](https://www.home-assistant.io/integrations/homekit_controller/) · [HomeKit Bridge](https://www.home-assistant.io/integrations/homekit/) · [Panel state coverage](firmware/waveshare-s3/STATE-COVERAGE.md)

### Risco Bridge Status for HA

The standard HomeKit Device integration handles the alarm and physical detectors. The optional **Risco Bridge Status** custom integration adds read-only binary sensors to those same registry devices. It uses the existing authenticated HomeKit pairing to receive diagnostic characteristics. Each eligible zone has independent armed and alarmed indicators. The panel adds low battery, AC trouble, three monitoring-station faults, phone-line trouble, clock trouble and case tamper.

Copy `ha/custom_components/risco_bridge_status` into the HA configuration directory under `custom_components/`. Restart HA, pair the compatible Rust bridge through **HomeKit Device**, then add **Risco Bridge Status** and select that bridge. HA Core 2026.11.3 is the tested version. This component uses the HomeKit Device session API, so requalify it on HA upgrades. Removing the status integration leaves the underlying HomeKit pairing intact.

The bridge reads zone and system snapshots on connection and forwards panel pushes as they arrive. A lost detector can still be armed or alarmed according to the panel. A disconnected panel makes its indications unavailable. Unclassified installed inputs in the selected partition can supply diagnostics before a detector function is assigned. Explicitly unpublished zones stay hidden. The manufacturer characteristics do not add Apple Home tiles.
