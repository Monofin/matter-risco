# matter-risco

**Your Risco alarm in Apple Home and Matter, with no cloud or hub in between.**

matter-risco is a small bridge that sits on your home network and talks to a Risco alarm panel over its IP module. It shows the alarm and its detectors to Apple Home as a native HomeKit accessory, and to Matter controllers such as Home Assistant as Matter sensors. Everything stays on your LAN. You don't need Home Assistant, MQTT, Homebridge or a Risco Cloud account for it to work.

It was built for, and runs every day on, a **Risco LightSYS 2**. Other Risco panels that speak the same local protocol (the one used by Risco's configuration software and by [PyRisco](https://github.com/OnFreund/pyrisco)) should work, but haven't been tried.

## What you get

| On the panel | In Apple Home (HomeKit) | In Matter (e.g. Home Assistant) |
| --- | --- | --- |
| The alarm (one partition) | Security System: Disarmed, Away, Stay or Night, and Triggered. Arming from your phone is optional and off by default. | — |
| Door and window contacts | Contact sensors | Contact sensors |
| PIR motion detectors | Motion sensors | Occupancy sensors |
| Smoke and CO detectors | Smoke and CO sensors | — |
| Water leak detectors | Leak sensors | Water leak detectors |
| Zone bypass (optional, per zone) | A switch next to the detector | — |
| Panel trouble (mains, battery, tamper, comms) | Read by the optional [Home Assistant add-on](docs/REFERENCE.md#risco-bridge-status-for-home-assistant) | — |

The bridge asks the panel which zones are installed, so you don't have to type them in. Leak and CO zones are recognised automatically. For others, such as a "fire" zone that could be a smoke or a heat detector, you confirm what each one is in a small web page. Detectors show as unavailable whenever the bridge can't reach the panel. It never shows a stale "all clear".

## Two ways to run it

**1. A tiny wired appliance (recommended).** This is a [Waveshare ESP32-S3-ETH](https://docs.waveshare.com/ESP32-S3-ETH), a board about the size of a matchbox with an Ethernet port, powered over USB. You flash it once, configure it over USB, plug it into the network near the panel and forget about it. It boots in seconds and restarts itself if anything goes wrong. An optional second Ethernet module lets the panel plug straight into the bridge, off your home network.

**2. A Linux service.** The same code runs as a normal service on any Linux machine, such as a Raspberry Pi, a NanoPi or a home server. A small two-port box can sit inside the alarm enclosure, with one port to the panel and one to your network, which keeps the panel off your home LAN altogether. See [Deployment on a two-port host](docs/REFERENCE.md#deployment-on-a-two-port-host).

**[→ Quickstart: from a bare board to Apple Home](QUICKSTART.md)**

## What you need

- A Risco panel with an **IP module** (for example the RP432IP on a LightSYS 2) connected to your network. The module should have a fixed or reserved IP address.
- The panel's **access code** for the configuration software. It's the code Risco's PC software uses to connect, factory default `5678`. Your installer may have changed it. It is *not* your keypad user code.
- The panel's **serial number**. The [Quickstart](QUICKSTART.md#2-collect-your-panel-details) shows how to read it.
- For the appliance: the Waveshare board, a USB-C data cable and an Ethernet cable. For the Linux service: any Linux machine on the same network.
- An iPhone with Apple Home, a Matter controller such as Home Assistant, or both.

## Things to know before you start

- **Only one program can talk to the panel at a time.** If you use the Home Assistant Risco integration (local mode), the Risco configuration software or another bridge, stop it while matter-risco runs. The Risco Cloud and the iRISCO app are fine. They use a separate channel and keep working alongside the bridge.
- **The access code is powerful.** It's an installer-level code that can reprogram the panel, and the panel's "encryption" is weak. Keep the bridge and the panel on a network you trust. If your panel still uses the default `5678` and Remote ID `0001`, ask your installer to change both. The bridge doesn't need anything else from the panel, and it sends commands only when you allow arming from HomeKit.
- **Arming from your phone is off by default.** When you turn it on, only paired HomeKit admins can arm or disarm. The bridge confirms every change by reading the panel back. A command the panel didn't act on shows as failed rather than pretending it worked.
- **This is not a monitoring service.** It's a convenience bridge, not a certified alarm-signalling path. Keep whatever monitoring or notification you rely on today.

## Status

This is a working hobby project, used in one home. The HomeKit side is in daily use with Apple Home and Home Assistant. The Matter side passes bench tests with the Matter reference controller but isn't in daily use yet, and it's off by default on the appliance. It uses Matter development credentials, so controllers will warn that the device is uncertified. That's expected.

Known gaps: only one partition is shown, entry and exit countdowns aren't shown, and a zone's tamper or trouble flags aren't passed on individually. [STATE-COVERAGE.md](firmware/waveshare-s3/STATE-COVERAGE.md) has the full state-by-state detail.

## Documentation

- [QUICKSTART.md](QUICKSTART.md): build, flash, configure and pair, plus troubleshooting.
- [docs/REFERENCE.md](docs/REFERENCE.md): Linux configuration, discovery mode, zone management, Home Assistant migration, the two-port deployment, testing and licences.
- [firmware/waveshare-s3/README.md](firmware/waveshare-s3/README.md): appliance build details and every USB setup option.
- [firmware/waveshare-s3/STATE-COVERAGE.md](firmware/waveshare-s3/STATE-COVERAGE.md): exactly which panel states reach HomeKit and Matter.

## Licence

MIT or Apache-2.0, at your option. Some bundled code keeps its upstream licence; see [Licences and notices](docs/REFERENCE.md#licences-and-notices). Risco, LightSYS, Apple Home, HomeKit and Matter are trademarks of their owners. This project isn't affiliated with or endorsed by any of them.
