# Wired Risco appliance

New here? The [Quickstart](../../QUICKSTART.md) walks through building, flashing, configuring and pairing step by step. This page is the full reference for the appliance.

The Waveshare ESP32-S3-ETH uses the W5500 Ethernet controller, 16 MiB flash and 8 MiB octal PSRAM. The Risco client, state model, HomeKit protocol and Matter sensor endpoints are Rust. The board support uses ESP-IDF for Ethernet, flash storage and DNS-SD. Wi-Fi and Bluetooth are disabled. The appliance can read one Risco partition and its configured zones.

## Build and upgrade

Use the Espressif Xtensa Rust 1.95.0.0 toolchain with rust-src, ldproxy, ESP-IDF 5.4.1 and its matching C tools. Run the following inside this directory with the IDF environment active.

The ESP32 build uses a small calling-convention patch to the pinned Tokio source. Its scheduler constructor takes the final three options together so its arguments fit the Xtensa windowed ABI registers. This avoids the over-aligned stack argument fault documented in [LLVM issue 208946](https://github.com/llvm/llvm-project/issues/208946). Prepare the dependency with Python 3.12+ and Git. An existing Tokio crate archive can be supplied as the script’s first argument for offline builds. The script verifies the upstream checksum before applying the patch. The host build uses upstream Tokio.

```sh
python3 prepare_tokio.py
ESP_IDF_VERSION=v5.4.1 ESP_IDF_TOOLS_INSTALL_DIR=fromenv cargo +esp build --release --locked
esptool --chip esp32s3 elf2image --flash-mode dio --flash-freq 40m --flash-size 16MB \
  --elf-sha256-offset 0xb0 -o app.bin target/xtensa-esp32s3-espidf/release/risco-appliance
```

For the first installation, back up and verify the entire flash. Generate the partition table from `partitions.csv` with IDF's `gen_esp32part.py`. Write the matching IDF bootloader at 0, the table at 0x8000 and the application at 0x10000. Subsequent compatible builds update the application partition only. This preserves the profile, accessory identity and controller pairings. Restore the previous application to that partition to roll back an application upgrade. The original full-device backup is needed to restore an earlier flash layout.

## Configure by USB

Install esptool 5 on the setup computer. The setup tool reboots the attached appliance into the ROM loader for each operation. It verifies the partition table and reads back each update. Keep commissioning cards outside the source and build directories.

```sh
python3 ../../tools/risco_setup.py --port "$PORT" --manual
python3 ../../tools/risco_setup.py --port "$PORT" --status
python3 ../../tools/risco_setup.py --port "$PORT" --pairing-card /private/location/apple-home.txt
```

The manual prompt asks for the panel endpoint, serial and local access code. A new profile starts in standby. On activation the appliance authenticates the expected panel and enumerates its configured zone slots. It reads each installed zone’s panel label, alarm type, partition membership, and link technology on panels that provide it. The panel’s alarm programming and a detector’s physical function are separate fields.

The bridge publishes sensors for its configured partition. Water and carbon monoxide have specific alarm types. A fire loop can have a heat or smoke detector, and an instant intruder input could be a contact or a motion detector. These zones remain in the inventory for review. An optional `--zones` file supplies confirmed detector functions, for example `{"2":"door","20":"smoke"}`. Use `--zone-overrides FILE` to replace or reaffirm the assignments on an existing appliance. USB provisioning restarts the board. The appliance uses the panel’s label when it has one. An override can include a display name for the initial standby profile.

A complete scan replaces the cached inventory. Failed scans keep the previous catalogue with readings unavailable. The bridge repeats discovery on reconnection, including after an observed exit from panel programming. Renaming an input preserves its zone-based accessory ID. An assignment is suspended when a previously observed slot disappears or its alarm type or link changes. Reaffirm the assignments after checking the new detector. Replacing a detector without any visible configuration change cannot be detected from the panel inventory.

The Linux inspection command `matter-risco STATE_DIR --inventory` reads the same inventory and prints its zone records as JSON. It takes the local panel session, so use it when that session is available. Its output contains private installation labels.

Pipe a JSON object with `panel` and optional `zones` to `--profile-stdin` for a selective import. While in standby the appliance advertises its cached HomeKit accessories and reports their readings unavailable.

Use `--activate` when the panel session is available. Use `--standby` to release it. HomeKit control is a separate local option, `--enable-control` or `--disable-control`. Enabling it grants authorised paired HomeKit controllers the ability to request a mode change using the stored panel credential. The panel must confirm the new state. Check the existing alarm access policy before granting this permission.

A second native HomeKit endpoint can serve Apple Home while HA keeps its existing pairing. Run the USB setup tool with `--enable-apple-home --apple-card /private/path/apple-card`. The card names the accessory and contains its setup code. Pair that accessory in Apple Home. It listens on TCP 51827 and has its own persistent identity and controller list. Both endpoints share one panel connection. The Apple endpoint starts read-only. Use `--enable-apple-control` or `--disable-apple-control` for its partition and configured bypass writes. The original endpoint's control setting is independent. Use `--disable-apple-home` to withdraw the second endpoint and retain its pairing for later. USB profile changes restart the appliance, briefly interrupting both connections. Keep existing scene accessories until their replacements have been checked in Apple Home.

Matter is opt-in using `--enable-matter`. It shares the panel readings and publishes supported sensor endpoints. `--matter-card PATH` saves the private commissioning parameters, including the `manual_code` you type into a Matter controller. `--disable-matter` stops the Matter service. Controller fabrics persist until removed by the controller. The bench build uses the upstream Matter development attestation identity.

An optional second W5500 module on the header pins can give the panel a private cable to the bridge. `--enable-panel-port BRIDGE_IP/PREFIX --panel-ip PANEL_IP` turns it on and moves the panel's address to that link. `--enable-cloud-relay` carries the panel's Risco Cloud connection across it without routing. The port has a static address and no gateway, and HomeKit refuses connections that arrive on it. Wiring and panel settings are in [A second port on the appliance](../../docs/REFERENCE.md#a-second-port-on-the-appliance).

The setup tool stores the panel credential and private setup data in local flash. Physical access allows them to be recovered on an unencrypted board. Two profile banks protect an update interrupted by power loss. HomeKit pairings and Matter fabric state use separate NVS namespaces. A full-device backup made after provisioning also contains credentials.

## Qualification

An independent HomeKit client paired over W5500 Ethernet and verified encrypted partition and zone reads, a simulated smoke input change and refusal of a disabled arm command. The combined firmware advertised HomeKit and Matter on the same interface. A Project CHIP controller commissioned a temporary fabric, read the bridged sensor inventory and checked that every endpoint reported unreachable while the panel was in standby. The controller then removed that fabric. Apple Home and Home Assistant commissioning are separate acceptance checks.

## Review detected zones over USB

The Zones editor reads the appliance’s last complete installer inventory. The panel remains the authority for installed slots, names and partition membership. Use **Needs review** to identify ambiguous detectors, or **All zones** to change an existing classification or keep a zone unpublished. Opening either view reads the current catalogue. A save from an outdated page asks for a refresh. A successful save persists the choice and rebuilds the affected presentation without rebooting the appliance. Controllers may briefly reconnect when the accessory list changes. Discovery requires an active panel session. An appliance in standby can display its cached inventory.

On the USB host, install pySerial and run the helper with the bridge’s serial device.

```sh
python3 tools/risco_zones.py /dev/serial/by-id/YOUR_BRIDGE
```

Open `http://127.0.0.1:8765/`. When using another computer, forward that same port with `ssh -L 127.0.0.1:8765:127.0.0.1:8765 YOUR_USB_HOST`. The helper binds IPv4 loopback. Local processes with access to the port or serial device are inside the trust boundary. Stop the helper to release the serial device. Under **Partition**, choose how HomeKit presents an ordinary partial set, Stay or Night. This applies both to confirmed panel reports and to HomeKit targets. Each partition defaults to Stay. Group-arm reports remain separate. Saving the mapping does not send a panel command. Credential provisioning uses the separate setup tool.

See [state coverage](STATE-COVERAGE.md) for detector types, alarm modes, availability and projection gaps.

Under **All zones**, choose **Expose bypass switch** for each published detector that needs one. The switch appears alongside the detector. Turning it on requests exclusion from the alarm. The detector continues to report its input. Removing the switch withdraws the HomeKit control and leaves the panel's bypass state untouched. Writes require the bridge's existing control permission and an available partition mode. On a Linux bridge the corresponding HomeKit configuration field is `bypass_switches`, an array of zone numbers. The default is empty.

Risco offers one toggle command for bypass. The bridge serializes its commands, reads the zone, sends at most one toggle if needed and verifies the bypass flag. Other panel clients, including the keypad, can still change bypass between those exchanges. A transport failure after a toggle can leave its outcome unknown until the next valid observation.
