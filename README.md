# MCRS

MCRS is an alternative and somewhat opinionated MeshCore repeater firmware written in
Rust using Embassy. It is designed to be fully protocol-compatible with the existing
MeshCore network and devices, but with several notable improvements over the official
firmware:

* **Responsive:** The asynchronous task design handles radio, hardware and network
  activity without polling and without allowing one interface to hold up other interfaces
  or unrelated tasks. With no busy main loop, the CPU can idle between events, reducing
  power use and extending battery life.
* **Hardened:** Extensive error handling and validation, particularly in the packet decoder.
  Malformed, truncated and deliberately crafted malicious packets are caught and dropped
  before they can affect repeater state. The packet decoder has been fuzzed extensively
  to avoid unexpected crashes or side effects.
* **Considerate:** Channel Activity Detection (CAD) support for avoiding transmitting
  when the channel is busy, with bounded random backoffs and queued sends to smooth out
  contention. Accurate airtime calculations feed a rolling budget that enforces the
  correct duty cycle when configured.
* **Predictable:** Buffers, queues and internal state have explicit capacities and
  every access is bounds-checked. Rust is memory-safe by default and prevents situations
  where one memory region can overflow into another, avoiding silent memory corruption.

MCRS supports the following features:

* Remote management:
  * Remote configuration and CLI access via remote repeater management.
  * CLI access also available via serial port and, optionally, via telnet over Wi-Fi.
* Remote telemetry, including the neighbour list:
  * Sensors are not yet supported.
* Regions:
  * Allow or deny regions and setting the default advert region works using standard `region put`, `region allowf`, `region denyf`, `region save` CLI commands.
  * Supports `region default` for scoping adverts to a default region.
  * Supports `region capture` for redirecting unscoped flood traffic that arrives directly to the repeater into the default region scope before repeating.
* Loop detection:
  * Four modes: `minimal`, `moderate`, `strict` and `off`.
* Wi-Fi connectivity:
  * OTA firmware updates with A/B partitions in either AP or STA mode.
  * Automatic NTP clock sync in STA mode every hour, avoiding the need for manual clock sync.
  * Telnet CLI access with `wifi.telnet = true` in STA mode, for easier remote management on trusted networks.
* Hardware shortcut for sending zero-hop adverts by pressing-and-holding the `PRG`/`USER` button.
* All Heltec v3/v4/WSL3 images include MQTT support. Configure up to three brokers for packet reporting over Wi-Fi.

Note: The storage format is different to the official MeshCore firmware, so a repeater that is switched to this firmware will come up with a fresh configuration and will need to be reconfigured. The default admin password is `meshcore`.

Note: MCRS currently defaults to the UK frequency 869.618MHz at 62.5KHz BW, SF8, CR8. Overriding this at build-time is still to be done.

Codex helped to write some, but not all, of this code. Special thanks to the https://coreprotocol.org team as their documentation made this possible. Fuzzing code is provided for the packet decoder.

### Hardware

* Heltec v3: Tested, working.
* Heltec v4: Tested on v4.3, working, but other board revisions untested.
* Heltec WSL3: Untested.
* Heltec T096: Tested, working. The GNSS receiver is supported: its fix is
  reported by `gps` and used for the position in adverts. The display is not driven.
  `gps.enabled` defaults to off, since the receiver shares `Vext` with the display;
  `gps.interval` powers it for one fix per interval (0 keeps it continuous) so a
  solar site can poll a position a few times a day instead of running it. A poll
  with no fix stays powered until it locks, then follows the interval.
* Seeed Solar P1: Tested, working.
* Seeed XIAO nRF52840: Tested, working.
* RAK4631: Tested, working.

### Importing an existing identity

To keep an existing MeshCore identity, copy the output of its local `get prv.key`
command and use `set prv.key <hex>` on MCRS, then reboot. The command accepts
both 64-character seeds and 128-character MeshCore expanded private keys.
It reports the new public key so you can compare it before rebooting.

Setting a key replaces the previous stored key. `get prv.key` returns the stored
format; configuration files use `identity.seed` or `identity.expanded`, respectively.
The running identity changes on reboot.

### Configuration

See [CONFIG.md](CONFIG.md) for more information on configuring an MCRS repeater.

### OTA updates

Start an update with the `ota start` command on the management CLI. `ota status`
shows how the update stands, and `ota stop` stops it.

On ESP32-based Heltec boards, `ota start` serves the OTA upload page over Wi-Fi on port 80.
Only `-upgrade.bin` images should be uploaded for OTA.

If connected to an existing Wi-Fi network, the OTA page will become available
over plain HTTP on port 80 on the connected Wi-Fi network. If Wi-Fi is not
configured, the repeater will instead start its own Wi-Fi access point and assigns
itself the IP address `192.168.4.1/24`.

On the nRF52840 boards, `ota start` reboots into the bootloader ([Adafruit_nRF52_Bootloader_OTAFIX](https://github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX)) in OTA mode where the Nordic DFU app may be used to upload a `.zip` image.

### Fuzzing

Fuzzing uses `cargo-fuzz`, which requires nightly Rust:

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run protocol_packet
cargo +nightly fuzz run protocol_payloads
```

### Opinions

The firmware has some opinionated defaults when compared to the official repeater firmware:

* Flood adverts are not sent automatically by default. Flooded adverts are extremely wasteful
  and take up a lot of airtime across long distances, so should be avoided wherever possible.
* Zero-hop adverts are sent every 4 hours to populate neighbour lists, this is not currently
  configurable. It is useful to know about repeaters nearby and to be able to see neighbours
  in repeater telemetry, but we avoid sending information about them too often.
* The default flood max for flood adverts, both scoped and unscoped, is 3 hops. This is configurable
  but the default should prevent the spread of flood adverts from going too far.
* The default flood max for unscoped traffic is 5 hops.
* There is no default flood max for scoped traffic. We want to encourage regions being used to
  sufficiently contain flood traffic, as this will be essential to avoid mesh scaling issues.
* Flood loop detection defaults to `minimal`, which drops at 4/2/1 matches for 1/2/3-byte paths.
* Guest telemetry access is always allowed without a password. Everyone likes being able to see
  which repeaters can hear which other repeaters, so that anyone can help to improve coverage
  when needed.

### Licence

MIT. Copyright © 2026 Neil Alexander.
