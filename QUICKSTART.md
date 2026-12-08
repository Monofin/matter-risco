# Quickstart

This guide takes you from a bare Waveshare ESP32-S3-ETH board to your Risco alarm showing up in Apple Home, and optionally in Home Assistant over Matter. Allow an hour, most of it waiting for the first build. If you'd rather run on Linux, skip to [Running on Linux instead](#running-on-linux-instead).

You'll use a terminal on a Mac or Linux computer (Windows with WSL works too). Commands start from the root of this repository unless the step says otherwise.

## 1. Get the panel ready

1. **Check the IP module is on your network.** On a LightSYS 2 this is the RP432IP plug-in module. Give it a fixed address, either a static IP in the panel's installer menu or a DHCP reservation in your router. Note the address. The bridge connects to the module's "panel port", which is `1000` unless your installer changed it.
2. **Free up the local connection.** The panel accepts one local connection at a time. Turn off anything else that uses it: the Home Assistant Risco integration in *local* mode, Homebridge Risco plugins, or the Risco configuration software. The Risco Cloud and the iRISCO app can stay as they are.
3. **Consider changing the default codes.** If the panel still has the factory configuration-software access code `5678` and Remote ID `0001`, ask your installer to change them (or change them yourself in the installer menu, if you're comfortable there). Anyone on your network who knows these codes can reprogram the panel.

## 2. Collect your panel details

You need four things:

| What | Where to find it |
| --- | --- |
| IP address of the IP module | Your router's client list, or the panel's installer menu |
| Panel port | `1000` unless changed |
| Access code | The configuration-software code, `5678` by default. Not your keypad code. |
| Panel serial number | See below |

The bridge checks the serial on every connection, so it can never talk to the wrong panel. To read it, install [PyRisco](https://github.com/OnFreund/pyrisco) on any computer on the same network and run this with your own address and code:

```sh
pip install pyrisco
python3 - <<'EOF'
import asyncio
from pyrisco import RiscoLocal

async def main():
    panel = RiscoLocal("192.168.1.50", 1000, "5678")   # your IP, port and access code
    await panel.connect()
    print("Panel serial:", panel.id)
    await panel.disconnect()

asyncio.run(main())
EOF
```

If you already use the Home Assistant Risco integration in local mode, you can skip this. In step 6 the setup tool can copy all four details from Home Assistant's configuration instead.

## 3. Install the tools

You need:

- **Rust for the ESP32**, through Espressif's installer:
  ```sh
  cargo install espup ldproxy
  espup install --toolchain-version 1.95.0.0
  . ~/export-esp.sh          # run this in every new terminal you build from
  ```
- **Python 3.12 or newer**, with Git.
- **esptool 5** and **pySerial**, which the flashing and setup tools use:
  ```sh
  pip install "esptool>=5" pyserial
  ```

The first firmware build also downloads ESP-IDF 5.4.1, Espressif's SDK, by itself. That's about 1 GB, once.

## 4. Build the firmware

```sh
cd firmware/waveshare-s3
python3 prepare_tokio.py
ESP_IDF_VERSION=v5.4.1 cargo +esp build --release --locked
esptool --chip esp32s3 elf2image --flash-mode dio --flash-freq 40m --flash-size 16MB \
  --elf-sha256-offset 0xb0 -o app.bin target/xtensa-esp32s3-espidf/release/risco-appliance
```

`prepare_tokio.py` fetches and patches one dependency to work around a compiler bug on this chip. It checks the download's checksum first. The first build takes a while. Later builds take seconds.

## 5. Flash the board (first time only)

Plug the board into your computer with a USB-C **data** cable and find its port. On Linux it's usually `/dev/ttyACM0`; `ls /dev/serial/by-id/` shows a stable name. On a Mac it looks like `/dev/cu.usbmodem…`.

```sh
export PORT=/dev/ttyACM0     # yours

# 1. Keep a copy of whatever is on the board now (16 MB, takes a few minutes)
esptool --chip esp32s3 --port "$PORT" read-flash 0 ALL original-flash.bin

# 2. Build the partition table that keeps your settings safe across upgrades
python3 "$(find .embuild -name gen_esp32part.py | head -1)" partitions.csv partitions.bin

# 3. Write the bootloader, the partition table and the app
esptool --chip esp32s3 --port "$PORT" write-flash --flash-mode dio --flash-freq 40m --flash-size 16MB \
  0x0 target/xtensa-esp32s3-espidf/release/bootloader.bin \
  0x8000 partitions.bin \
  0x10000 app.bin
```

The board restarts and waits to be configured.

## 6. Configure it over USB

Go back to the repository root and run the setup tool. It asks for the four details from step 2. The access code isn't echoed.

```sh
cd ../..
python3 tools/risco_setup.py --port "$PORT" --manual
```

If you use the Home Assistant Risco integration in local mode, copy the details from Home Assistant instead. Copy `.storage/core.config_entries` from your Home Assistant config folder to this computer first, and delete the copy afterwards.

```sh
python3 tools/risco_setup.py --port "$PORT" --ha-entries core.config_entries
```

The bridge stores the details in its own flash. It creates a random identity and HomeKit setup code, and starts in **standby**, which means not yet connected to the panel.

## 7. Plug it in and connect to the panel

Connect the board to your network with an Ethernet cable. Keep USB plugged in for power, into a USB charger or the computer. The board gets its address by DHCP. Then tell it to connect:

```sh
python3 tools/risco_setup.py --port "$PORT" --activate
python3 tools/risco_setup.py --port "$PORT" --status
```

The bridge logs in to the panel, reads its list of installed zones and starts publishing them. If `--status` reports a problem, see [Troubleshooting](#troubleshooting).

## 8. Confirm what each zone is

The panel says where each zone is installed and what alarm response it has. It doesn't always say what kind of detector it is. Water leak and CO zones are published straight away. A "fire" zone could be smoke or heat, and an "instant" zone could be a door contact or a motion sensor, so those wait for you to confirm.

```sh
python3 tools/risco_zones.py "$PORT"
```

Open <http://127.0.0.1:8765/>. **Needs review** lists the zones waiting for you. Pick a type for each, or hide it. **All zones** lets you change anything later, add a bypass switch to a zone, and choose whether "partial set" shows as Stay or Night. Changes apply in a few seconds without a restart. Stop the tool with Ctrl-C when you're done, because it holds the USB port.

## 9. Add it to Apple Home

Write the HomeKit setup code to a private file:

```sh
python3 tools/risco_setup.py --port "$PORT" --pairing-card ~/risco-homekit.txt
cat ~/risco-homekit.txt
```

The file shows the accessory's name (for example *Risco 3fa2c1*) and an 8-digit code. Then pair it:

1. In the Home app, tap **+**, then **Add Accessory**.
2. Tap **More options…**. The bridge appears by name. Tap it.
3. Approve "Uncertified Accessory" and enter the code from the file.
4. Assign the alarm and the sensors to rooms.

Delete the card file afterwards, or keep it somewhere private. Anyone with the code can pair while the bridge is unpaired.

**Using Home Assistant as well?** A HomeKit accessory can only be paired with one controller. If Home Assistant already owns the main accessory (through **HomeKit Device**), add a second accessory just for Apple Home:

```sh
python3 tools/risco_setup.py --port "$PORT" --enable-apple-home --apple-card ~/risco-apple.txt
```

Pair *Risco Apple …* in the Home app as above. Both share one panel connection.

## 10. Optional: allow arming from your phone

By default HomeKit can see the alarm but not change it. To let paired admins arm and disarm:

```sh
python3 tools/risco_setup.py --port "$PORT" --enable-control          # main accessory
python3 tools/risco_setup.py --port "$PORT" --enable-apple-control    # the Apple Home accessory, if you added one
```

Remember this lets the bridge send arm and disarm commands with the stored access code. Check that fits how you want the alarm used.

## 11. Optional: Matter, for Home Assistant and others

Matter publishes the contact, motion and leak sensors. It doesn't publish the alarm itself.

```sh
python3 tools/risco_setup.py --port "$PORT" --enable-matter
python3 tools/risco_setup.py --port "$PORT" --matter-card ~/risco-matter.json
cat ~/risco-matter.json
```

The card's `manual_code` (for example `3497-011-2332`) is what you type in. In Home Assistant go to **Settings → Devices & services → Add device → Add Matter device**, choose **No, it's new**, then enter the code by hand. Expect a warning that the device is uncertified. The bridge uses Matter development credentials.

## 12. Optional: keep the panel off your home network

With a small W5500 Ethernet module wired to the board's header, the panel can plug straight into the bridge instead of into your network. The bridge then talks to the panel on that private cable, and can carry the panel's Risco Cloud connection without routing anything else. The wiring and settings are in [A second port on the appliance](docs/REFERENCE.md#a-second-port-on-the-appliance).

## Updating later

Build again (step 4), then write only the app. Your settings, pairings and zone choices live elsewhere in flash and aren't touched.

```sh
cd firmware/waveshare-s3
esptool --chip esp32s3 --port "$PORT" write-flash 0x10000 app.bin
```

To roll back, write the previous `app.bin` the same way. Keep a copy of each one you install.

## Troubleshooting

**Watching the bridge's log.** The board prints what it's doing on the USB port. Open it without resetting the board:

```sh
python3 -m serial.tools.miniterm --dtr 0 --rts 0 "$PORT" 115200
```

Healthy start-up looks like `Risco HomeKit ready; zones=21 panel_active=true` followed by `Panel snapshot complete`. Quit with Ctrl-].

| What you see | What it usually means |
| --- | --- |
| `Panel session ended: TimedOut` repeating | The IP address or port is wrong, the IP module is offline, or something else holds the panel's one local connection (step 1.2). The bridge keeps retrying with growing gaps up to a minute. |
| `Panel session ended: ConnectionRefused` | The panel turned down the local session, usually because another program is connected (step 1.2). |
| `Panel session ended: PermissionDenied` | The access code was refused, or the serial number doesn't match this panel. The bridge stops retrying so it can't lock anything out. Check both (step 2) and run `--manual` again. |
| All sensors show "No Response" in Apple Home | The bridge can't reach the panel. It deliberately shows unavailable rather than old values. Check the log. |
| The bridge doesn't appear under **More options…** | The phone and the bridge must be on the same network, and multicast (mDNS) must pass between them. Some mesh Wi-Fi "guest" or "IoT" networks block it. Check the board has an address in your router. |
| Sensors appeared, but a zone is missing | It's waiting for review (step 8), it's hidden, or it belongs to another partition. Only partition 1 is shown. |
| Arming from the Home app says "No Response" or fails | Control is off (step 10), the panel refused (for example a zone is open), or the panel didn't confirm the new state within about 20 seconds. |
| `--status` or the zones page can't talk to the board | Close any other program using the USB port, such as a serial monitor or `risco_zones.py` in another terminal. |
| You need the panel's connection for the Risco software | Run `--standby`. The bridge logs out and stays off the panel until `--activate`. |

## Running on Linux instead

The same bridge runs as a Linux service. Build it with stable Rust:

```sh
cargo build --release --locked
sudo install -m 0755 target/release/matter-risco /usr/local/bin/
```

Create a private state folder with the panel code, a HomeKit setup code and a config file:

```sh
sudo install -d -m 0700 /var/lib/matter-risco
cd /var/lib/matter-risco
printf '%s' 'YOUR-ACCESS-CODE' | sudo tee panel-code >/dev/null
printf '%s' '314-15-926'       | sudo tee homekit-code >/dev/null   # pick your own 8 digits
sudo chmod 600 panel-code homekit-code
```

`bridge.json` (mode 0600):

```json
{
  "discover": true,
  "panel_address": "192.168.1.50:1000",
  "panel_serial": "YOUR-PANEL-SERIAL",
  "instance_id": "0123456789abcdef01234567",
  "matter_port": 5540,
  "discriminator": 2718,
  "passcode": 48291736,
  "homekit": {
    "name": "Risco",
    "bind": "192.168.1.20:51826",
    "partition_id": 1,
    "partition_name": "House alarm"
  }
}
```

Replace `instance_id` with your own 24 hex digits (`openssl rand -hex 12`) and keep it forever: it's the bridge's identity. Set `bind` to the Linux machine's own LAN address. Choose your own Matter `passcode` (8 digits, not a simple pattern) and `discriminator` (0 to 4095). `python3 tools/matter_pairing_code.py PASSCODE DISCRIMINATOR` prints the code you'll type into a Matter controller. Then run `matter-risco /var/lib/matter-risco`, or use the systemd unit in [docs/REFERENCE.md](docs/REFERENCE.md#running-as-a-systemd-service), and pair as in steps 9 and 11. In the Home app the bridge appears under the `name` from `bridge.json`, and its code is the one in `homekit-code`. Zone review on Linux uses a small text protocol on a local socket instead of the web page. [Discovery mode](docs/REFERENCE.md#discovery-mode) shows how.
