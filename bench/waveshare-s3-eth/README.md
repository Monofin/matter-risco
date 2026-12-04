# Waveshare ESP32-S3-ETH wired diagnostic

This standalone Rust firmware uses esp-hal and Embassy with the onboard W5500 in raw Ethernet mode. The diagnostic leaves the wireless radio uninitialised. Use a USB data cable for power and the console, and connect Ethernet to the test LAN. The source uses the [Waveshare ESP32-S3-ETH pin mapping](https://docs.waveshare.com/ESP32-S3-ETH/Development-Environment-Setup-ESP-IDF).

On each boot the firmware maps the octal PSRAM and checks for 8 MiB. It writes 2,097,152 distinct address-derived 32-bit values across the whole mapping, reads them back in reverse order, then repeats with inverted values. All networking starts after both passes. A failure prints the failing byte offset on the USB console.

The board uses a link-local IPv6 address derived from its factory MAC. It exposes a diagnostic UDP echo service on port 42326 and answers mDNS queries for waveshare-s3-bench.local and _s3bench._udp.local. Keep one instance of this fixed-name diagnostic on the test LAN. It contains no panel client or commissioning services.

## Build and check

Build in this directory using the Espressif Xtensa Rust 1.95.0.0 toolchain and the checked-in Cargo.lock.

```sh
cargo build --release --locked
espflash save-image --chip esp32s3 --merge --skip-padding --flash-size 16mb target/xtensa-esp32s3-none-elf/release/wired-bringup bringup.bin
```

Before replacing existing firmware, retain and verify a private full-flash backup for that board. The merged diagnostic image is written at address zero. USB serial device numbers can change on reset. Identify the target by its persistent USB device link.

Run the independent check on a Linux host on the same Ethernet link, with dnslib installed. Pass its LAN interface name.

```sh
python3 check_lan.py enp1s0
```

The client requires fresh IPv6 multicast PTR, SRV, TXT and AAAA replies from the advertised peer on the chosen interface, with hop limit 255. It then verifies three independent random challenges over unicast UDP. The reply includes the successful memory-test result from that boot.
