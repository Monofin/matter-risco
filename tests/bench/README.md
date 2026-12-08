# Controller interoperability trial

Use an isolated Linux network namespace with IPv6 loopback and unused ports TCP 51826 and UDP 5540. The bridge and simulated panel are local to this test. The test creates a private temporary identity and random setup codes on each run.

For native HAP, run the following with aiohomekit and pyrisco installed in the test interpreter.

```sh
python homekit.py /absolute/path/to/matter-risco
```

For both protocols, create a new owner-only temporary directory. Make it available to both test interpreters inside the same isolated network namespace. Start the HAP trial with its path in MATTER_PROOF_DIR. Concurrently run the following with the Project CHIP controller Python environment and its development PAA certificates. The CHIP runtime also needs a writable private storage location for its platform settings.

```sh
python matter.py "$MATTER_PROOF_DIR" /path/to/development-paa-certificates
```

Both programs must exit successfully. The first exercises HomeKit pairing, encrypted notifications and partition controls while the second commissions the Matter bridge and reads three endpoints before and after the same simulated panel transitions. The HomeKit controller then checks loss of the panel and reuses its pairing after the Rust process restarts. The shared directory and controller logs can contain commissioning material and should stay private.

Set `RISCO_HA_PROOF=1` when running `homekit.py` in the HA Core image to exercise the two-bridge path. Give the container an internal network with a multicast-capable interface. The simulator, Rust executable and two HAP controllers use loopback. The test imports a synthetic pairing into a fresh HA config directory, waits for confirmed event subscriptions, invokes the native HA services, then pairs an independent client to HA’s outgoing bridge and exercises the alarm again. All keys and settings are temporary fixture data.

Mount `ha/custom_components/risco_bridge_status` read-only at `/component` and set `RISCO_HA_COMPONENT=/component` for this run. The trial checks a door-open device trigger and a motion state trigger, all eight panel diagnostics, and both zone flags for seven fixture detectors. It also checks unavailable states and recovery after panel disconnection and after a HomeKit Device integration reload.

## Two-port isolation

```sh
python cloud_relay.py /absolute/path/to/matter-risco
```

The simulated panel and a fake Risco Cloud run on loopback. The test checks that the cloud relay carries the panel connection both ways, drops a stranger without dialling the cloud, and that HomeKit closes a connection on a refused local address. It needs no network access.
