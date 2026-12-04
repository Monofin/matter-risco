# Risco state coverage

The panel supplies three different reports. The zone report describes an input, the partition report describes the alarm and its arming mode, and the system report describes the panel. A cleared input and a cleared alarm are independent events.

| Panel observation | Native HomeKit | Matter projection in this bridge |
|---|---|---|
| Door, window or other confirmed contact opens or closes | Contact detected / not detected | Boolean State, true when closed |
| Confirmed PIR activates or clears | Motion detected | PIR occupancy |
| Other motion or vibration input activates or clears | Motion detected. Vibration loses its distinct meaning. | Omitted |
| Confirmed smoke or carbon monoxide input activates or clears | Smoke detected or CO detected | Omitted |
| Leak input activates or clears | Leak detected | Water leak |
| Heat threshold relay operates | Omitted. The relay supplies neither a temperature nor smoke detection. | Omitted |
| Battery flag on a declared battery-powered detector | Normal / low | Omitted |
| Missing sample, inactive session, supervised detector lost or communication trouble | Primary characteristic unavailable | Endpoint unreachable, primary read unavailable |
| Zone armed and zone alarmed, independent of input | Two read-only manufacturer characteristics for the HA status integration. | Omitted |
| Zone bypass | Optional Switch. On means bypassed. Detection remains independent. | Omitted |
| Zone tamper, trouble, soak test or 24-hour mode | Omitted | Omitted |
| Selected partition disarmed, full armed or stay armed | Disarmed, Away, and the selected partial-set mode (Stay or Night). Confirmed modes can also be targets when control is enabled. | Omitted |
| Selected partition has its general alarm flag | Triggered. Underlying known arm mode remains the target. | Omitted |
| Group arm, conflicting arm flags or missing partition | Mode unavailable. A reported general alarm on an existing partition still takes precedence for current state. | Omitted |
| Entry or exit countdown | No qualified panel mapping | Omitted |
| Partition readiness, zone open, reset required, inactivity, trouble and separate duress, false-code, fire, medical or panic indications | No individual indication | Omitted |
| Panel power, backup battery, communications, clock or enclosure fault | Eight read-only manufacturer characteristics for HA. Installer programming transitions also drive inventory refresh. | Omitted |

## Limits of the evidence

Only one partition is projected. A fire-response zone can be a heat or smoke detector. A reviewed detector function supplies that distinction. A lost detector can have outstanding alarm history. Unavailability does not acknowledge an alarm. Unrecognised or model-specific flags are not preserved in a diagnostic record. New firmware flags can therefore go unnoticed, and ancillary conditions can be lost even when an ordinary value looks valid.

The USB partition setting maps ordinary partial set to Stay or Night. Group combinations remain distinct from that choice. Apple also defines tamper and fault characteristics, which merit a service-by-service implementation. A distinct cause or readiness flag belongs in the panel model even when neither controller can render it. The two upstream decoders disagree on the case of the zone battery flag. This build follows PyRisco's lowercase spelling. The panel family and firmware need to be established before broadening that mapping.

The Rust regression tests exercise active, clear, alarm-only, unavailable and recovery readings. Controller tests use an isolated panel simulator. The HA bench also exercises a door-open device trigger, a PIR state trigger and the diagnostic entities through simulated faults and recovery. Physical alarm causes, other firmware and production automations require installation qualification.

[PyRisco zone decoder](https://github.com/OnFreund/pyrisco/blob/master/pyrisco/local/zone.py) · [PyRisco partition decoder](https://github.com/OnFreund/pyrisco/blob/master/pyrisco/local/partition.py) · [Risco LAN Bridge device decoders](https://github.com/TJForc/risco-lan-bridge/tree/master/lib/Devices) · [Apple security system states](https://developer.apple.com/documentation/homekit/hmcharacteristicvaluecurrentsecuritysystemstate)
