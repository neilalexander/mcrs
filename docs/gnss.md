# GNSS on the Heltec T096

The T096 carries a UC6580 receiver. This documents how MCRS drives it: the runtime loop, the
knobs, the commands and what the output means.

## Hardware

| Signal | Pin | Notes |
|---|---|---|
| Module TX | P0.23 | MCU receive |
| Module RX | P0.25 | MCU transmit; nothing is sent to the module |
| `GPS_EN` | P0.06 | Active low |
| `GNSS_RST` | P1.14 | Active low |
| `Vext` | P0.26 | Powers the receiver **and** the TFT |

Start-up order is rail, enable, reset asserted for 100 ms, reset released. That is the order
Heltec's own firmware uses; reversing the last two steps does not stop the receiver working, but
there is no reason to differ.

The UART is 115200 8N1 with no flow control. Nothing is transmitted to the module, so its own
configuration is left at whatever the firmware inside it defaults to.

## Runtime loop

The board task has three states, chosen once at start-up from the config:

| State | Condition | Behaviour |
|---|---|---|
| Disabled | `gps.enabled` off | `Vext` driven low, enable inactive, reset asserted. The UART is never opened. |
| Continuous | enabled, `gps.interval 0` | Receiver powered for the life of the boot, sentences read as they arrive |
| Polled | enabled, `gps.interval 1..168` | Receiver powered until it holds a fix, then shut down until the next interval |

Constants that shape the loop:

| Constant | Value | Meaning |
|---|---|---|
| `GNSS_POLL_TIMEOUT_SECONDS` | 240 | Longest a poll waits to *refresh* a fix it already holds |
| `GNSS_IDLE_TICK_SECONDS` | 5 | How often the idle wait notices a `gps poll` request |
| `GNSS_FIX_TTL_SECONDS` | 300 | Fix lifetime when the receiver runs continuously |
| `GNSS_VIEW_WINDOW_SECONDS` | 60 | How long a constellation's satellite count is trusted |
| `GNSS_SETTLE_MICRODEGREES` | 300 (≈33 m) | Agreement required between two fixes before either is stored |
| `GNSS_PERSIST_THRESHOLD_MICRODEGREES` | 1000 (≈110 m) | Movement needed before the stored location is replaced |

Reading is a loop of 64-byte reads with a 2 s timeout. Bytes are assembled into a line buffer of
96 bytes; an over-long sentence is discarded rather than truncated. Every sentence is checksum
checked, and nothing is accepted from a sentence that fails.

Each sentence type does one job:

| Sentence | Used for |
|---|---|
| GGA | Position, fix quality, satellites used |
| RMC | UTC date and time, only when it reports an active fix |
| GSV | Satellites in view per constellation, and each satellite's C/N0 |
| GSA | 2D or 3D fix type, and HDOP |

The per-constellation counts are summed, with a constellation dropped once it has not reported
for 60 s. That is what `view` shows.

**Acquiring the first fix.** A poll that starts without a fix has no time limit: it stays powered
until sentences produce one, then shuts the receiver down and hands over to the interval. That
matters at install time, when a cold receiver may need minutes, and after a move, when the old
position is gone. A poll that already holds a fix gets the 240 s window instead, which is enough to
refresh it.

The trade-off is deliberate and worth stating: a node that is powered on with no sky view will
keep the receiver running indefinitely, which is a continuous tens-of-milliamps drain until it
either fixes or the battery is removed.

**Fix lifetime.** A fix is usable until its age passes the lifetime the board set at start-up:
300 s when continuous, and `interval + 240 s + 600 s` when polled, so the position survives the
gap and is still advertised when the next poll comes round. Past that the position is dropped and
adverts fall back to the configured `identity.lat`/`identity.lon`.

**Persisting the location.** When two consecutive fixes agree within about 33 m, and the result is
more than about 110 m from the stored location, it replaces `identity.lat`/`identity.lon` and is
saved. A stationary node therefore writes once and then never again, and a moved node records the
new place across reboots. The two-sample check stops a wild first fix from overwriting the stored
position.

**Clock.** RMC time is adopted when it runs more than 60 s ahead of the current clock. It is never
stepped backwards, because the remote-session checks depend on time moving forward.

**Manual poll.** `gps poll <minutes>` records a request; the idle wait notices it within 5 s and
powers the receiver for up to that long, without changing the schedule.

## Configuration

| Key | Values | Default | Applied |
|---|---|---|---|
| `gps.enabled` | `on` / `off` | `off` | Start-up |
| `gps.interval` | hours; `0` continuous, `1`–`168` otherwise | `0` | Start-up |

Both persist in `app.conf`. Because they decide whether the rail and UART are brought up at all,
changing either needs a restart, and the `set` replies say so.

With `gps.enabled` off the rail, enable and reset are driven to their off states rather than left
floating.

## Commands

| Command | Purpose |
|---|---|
| `gps` | Fix state, position and counters |
| `gps poll <minutes>` | Power the receiver now for up to N minutes (1–1440) |
| `gps.raw` | The most recent GSV sentence, exactly as received |
| `get gps.enabled` | `> on` or `> off` |
| `get gps.interval` | `> 0 (continuous)` or `> 6 hours` |
| `set gps.enabled on\|off` | Persist and report that a restart is needed |
| `set gps.interval <hours>` | Persist and report that a restart is needed |

`gps poll` declines when there is nothing to gain: `OK - receiver is already running
continuously`, or `OK - already have a fix from Ns ago` when a fix from the last 15 minutes is
held.

### Reading `gps`

```
GPS: 3D fix, lat=54.631872 lon=-1.417309 sats=30, fix 0s ago; nmea 2111488B 36170 ok 1 bad 1218 gga, view 49 cno 44 hdop 0.59, last 0s ago
GPS: no fix; nmea 57792B 1185 ok 2 bad 60 gga, view 18 cno 0 hdop 99.99, last 0s ago
GPS: disabled (gps.enabled off)
```

| Field | Meaning |
|---|---|
| `3D fix` / `2D fix` | From the receiver's GSA; falls back to the satellite count when GSA is absent |
| `sats` | Satellites used in the solution |
| `fix Ns/m ago` | Age of the stored fix |
| `nmea …B` | Bytes received since boot |
| `… ok` / `… bad` | Sentences that passed and failed the checksum |
| `… gga` | GGA sentences decoded |
| `view` | Satellites in view, summed across constellations, last 60 s |
| `cno` | Strongest signal, dB-Hz |
| `hdop` | Horizontal dilution of precision; 99.99 is the receiver's "no geometry" marker |
| `last` | Age of the newest sentence of any kind |

### Interpreting a failure

| Output | Reading |
|---|---|
| `disabled (gps.enabled off)` | Expected: the receiver was never powered |
| `no receiver`, `last never` | Nothing arriving: UART, power or wiring |
| `view` high, `cno` 0, `hdop` 99.99 | Receiver is running but hearing nothing. Satellites in view come from the almanac; empty C/N0 is the real signal. Indoors behind glass this is normal. |
| `cno` > 30, `hdop` still 99.99 | Signals are good, geometry is not yet a solution; keep waiting |
| `bad` climbing | Garbage bytes: wrong baud, or a floating line |
| `last` climbing, `view`/`cno` turning to `?` | The receiver is powered down with a fix held, which is the polled state working |
| Counters climbing indefinitely with no fix | Expected: a poll without a fix does not time out. If the site has no sky view, the receiver keeps running until the battery is removed. |

## Power

The receiver draws tens of milliamps whenever it is powered, and it shares `Vext` with the display,
so `gps.enabled` off switches both. For a solar site the useful setting is a handful of polls a
day: `gps.interval 6` is four, `24` is one.

A poll that already holds a fix is awake for at most 240 s. A poll that has no fix is not bounded,
because giving up is what would leave a newly installed or newly moved node without a position.
On a site with no sky view that means the receiver runs until the battery is removed, so check the
antenna before deploying one.
