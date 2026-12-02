# Changelog

All notable changes to Neewer-Bridge are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project adheres to [Semantic Versioning](https://semver.org/):
**MAJOR** = breaking config/CLI/protocol-behaviour changes, **MINOR** = new
features (new commands, profiles, supported models), **PATCH** = fixes.

Release procedure: bump `version` in `Cargo.toml`, add an entry here, commit,
then tag `vX.Y.Z` and push the tag — GitHub Actions builds the Windows/Linux
binaries, runs the tests, and publishes the GitHub release automatically (with
this file's entry as the release notes). The binary prints its version on
startup (first log line) and via `neewer-bridge --version`.

## [1.11.1] — 2026-12-02

### Fixed

- **The reset for a light that cannot get in now also covers the first
  connect after a restart (Linux).** 1.11.0 only counted lights that had
  connected since the bridge started, so after a reboot or an upgrade a light
  that was advertising but could not connect was never helped. A light that is
  switched off is still left alone: it is never heard advertising.

## [1.11.0] — 2026-12-01

### Fixed

- **Lights that dropped could stay disconnected for days while the others
  worked (Linux).** From 2026-11-15 to 12-01 two lights could not reconnect: the
  kernel's Bluetooth discovery had got stuck after the adapter refused to cancel
  a classic-Bluetooth inquiry, and in that state Linux runs no scan, so a
  connect waits for an advertisement it never sees. BlueZ still accepted every
  scan, the connected lights kept working, and no check noticed. Three changes:
  - The bridge now scans for Bluetooth LE devices only (every Neewer light is
    LE). It used to ask for a combined LE and classic scan, which runs the
    inquiry that got stuck.
  - It now notices a stuck discovery: if scans are accepted but not one command
    reaches the adapter for 3 minutes, it logs an error, says so in the service
    status line, and power-cycles the adapter (then restarts bluetoothd if that
    was not enough). A discovery that keeps getting stuck again soon after is
    reset less and less often, at most once an hour.
  - A light that was connected, is still advertising, and has not managed to
    reconnect for 20 minutes, with no other check able to say why, gets an
    adapter power-cycle, and a bluetoothd restart two hours later if it is still
    out. Then nothing more until it comes back. A light that has gone quiet
    (switched off, battery flat, out of range) gets one line in the log and is
    left alone, so it never costs the other lights a reset.

  All of this follows `stale_link_recovery`; `off` only logs.
- **The adapter power-cycle works on a stuck adapter too (Linux).** Linux
  powers an adapter off by first stopping its discovery, and refuses ("Busy")
  if the adapter will not stop, which is exactly the state above, so the reset
  meant to clear it could not run, and a bluetoothd restart could not either.
  When the power-off is refused, the bridge now takes the device down directly
  (what `hciconfig hci0 down` does), which needs nothing from the adapter.

### Changed

- **The Debian package turns classic Bluetooth off in bluetoothd**: it adds
  `ControllerMode = le` to `/etc/bluetooth/main.conf` and restarts bluetoothd.
  Removing the package takes the line out again. An admin's own
  `ControllerMode` setting is left alone. This keeps every other scan on the
  machine from running a classic inquiry too; classic Bluetooth devices (audio,
  keyboards) on the same adapter stop working while it is set.

## [1.10.4] — 2026-11-12

### Added

- **`[ble] refresh_secs` (default 5): each light's unchanged state is resent
  every few seconds.** The bridge used to write a light only when the console
  changed something, so a command the light lost, or a light switched off or
  changed at its own buttons, stayed wrong until the next change. Now a powered
  light in a steady mode (CCT, HSI, XY, RGBCW) gets its power-on and colour
  frames again every 5 s, and a light the poweroff failsafe turned off gets its
  power-off frame again. Effects and pixel animations are not resent, since that
  would restart them; they still get the one extra send a second after the light
  powers on. Nothing is resent while values are changing (a fade), and a light
  with `power_on_connect = false` is still left alone until the console says
  something. `0` turns the refresh off; the maximum is 3600.
  Note: a config that sets `refresh_secs` will not load in 1.10.3 or older
  (unknown keys are refused), so remove the line before downgrading.

### Fixed

- A session that ended on a failed write logged only `writing command …`, not
  why the write failed. The log line now carries the whole cause.

## [1.10.3] — 2026-11-12

### Fixed

- **A light could miss the command sent right after it reconnected and keep its
  old colour.** On connecting, the bridge sent "power on" and the light's state
  0.3 ms apart. A fixture loses a frame that arrives right behind another (measured
  on a TL120C: 4 times in 10 back to back, never at 20 ms or more), so the state
  was often dropped, and since the bridge only resends a state that changes, it
  stayed dropped. From 11-10 to 11-12 this kept the lights on in their old colours
  after every reconnect while openHAB was sending "off". Every frame to a light now
  goes out at least 50 ms after the one before it, and after a power-on the state
  is sent once more a second later.
- **A restart no longer flashes the lights warm white.** At a fresh start a light
  that is still connected (a service restart or an upgrade keeps the links) used
  to get the startup baseline, 3200K at 50 %, before the console's state arrived.
  The baseline now waits up to 4 seconds for the console; with no ArtNet at all
  the light still gets it.

## [1.10.2] — 2026-11-12

### Fixed

- **A Bluetooth controller that stops hearing is now noticed and reset (Linux).**
  On 2026-11-11 the adapter stalled, Linux dropped every light, and the controller
  then kept answering commands while receiving nothing at all, so every reconnect
  timed out. The stalled-controller check added in 1.10.0 only judges while a light
  is connected, so the lights stayed dark for six hours with nothing done about it.
  The bridge now counts the advertisements the controller receives. If no light is
  connected and none arrives from any device for 3 minutes, it logs an error, says
  so in the service status line, and runs the usual steps: an adapter power-cycle,
  then a bluetoothd restart. If neither helps, it tries again every 30 minutes.
  `stale_link_recovery = "off"` only logs it. A false alarm can only happen when
  every light is off and nothing else nearby transmits, and then a power-cycle
  drops nothing.

## [1.10.1] — 2026-11-05

### Fixed

- **A Bluetooth write the operating system never completes no longer freezes
  that light.** Every write now gives up after 10 seconds, the same way connects,
  disconnects and the connection probe already did, and the light reconnects.
  On Windows a write had no time limit at all; on Linux the Bluetooth library
  already stopped waiting after 30 seconds, and now it is 10.

## [1.10.0] — 2026-11-05

Recovery from a Bluetooth controller that stops passing traffic while Linux still
reports every light as connected. It left a fleet dark for seven hours while the
service status said "4 of 5 lights connected" and the bridge logged nothing.
MINOR: new behaviour, and the connection-probe warning reads differently.

### Added

- **Stalled-controller detection (Linux).** If writes keep being accepted but the
  kernel sends the adapter no packet for 90 seconds, the bridge logs an error,
  says so in the service status line, and clears it the way it clears a stale
  device record: an adapter power-cycle, then a bluetoothd restart. A step counts
  as having worked only once data comes back from a light. While the stall lasts
  the steps are tried again every 10 minutes. `stale_link_recovery = "off"` only
  logs it.

### Fixed

- **A light whose status queries are refused now counts as a dead link on Linux.**
  BlueZ exposes nothing readable on these lights, so the connection probe never
  ran there: only a colour change could notice a link that had gone, and a static
  scene never made one. Three refused rounds in a row now end the session.
  `connection probe failed` no longer says "(GATT read)" in its message; a `probe`
  field says which check ran, and `session active` shows it too.

## [1.9.0] — 2026-11-03

A Debian package that runs the bridge as a systemd service, and the changes
the bridge needed to behave well as one. MINOR: new packaging and new
behaviour, and configuration errors now exit with a different status.

### Added

- **A `.deb` for Debian 12+ and Ubuntu 22.04+** on every release, next to the
  zips. It installs `/usr/bin/neewer-bridge`, a `neewer-bridge` systemd service
  that starts at boot, and `/etc/neewer-bridge/`. The live `config.toml` there
  is created from `config.example.toml` on the first install and is never
  touched by an upgrade; `apt purge` removes it. The service restarts the
  bridge if it crashes, waits for the Bluetooth adapter if it starts first,
  logs to the journal, and reports how many lights are connected in
  `systemctl status`. The release workflow install-tests every package on a
  real systemd machine (install, stop, crash, config error, upgrade, remove,
  purge) before publishing it.
- **`run --wait-for-adapter`**: with no Bluetooth adapter at startup, wait for
  one instead of exiting. The service uses it, because a USB dongle (especially
  one attached over the network) can appear after the service has started.
- **systemd notifications.** Under a `Type=notify` unit the bridge reports
  ready once it is running (or waiting for its adapter), keeps the status line
  current ("running — 4 of 5 lights connected"), and says when it is stopping.
  Outside systemd this does nothing.

### Changed

- **SIGTERM stops the bridge cleanly**, like Ctrl-C (it used to kill it
  outright). A stop request is also no longer lost if it arrives while the
  bridge is between two waits, such as a restart backoff. A second Ctrl-C or
  SIGTERM during shutdown exits at once.
- **Configuration errors exit with status 78** (EX_CONFIG) instead of 1: a
  missing, unreadable or invalid config. The service uses it to fail once
  instead of restarting every few seconds over a config that cannot load.
- **The binary installed in `/usr/bin` by the package always uses
  `/etc/neewer-bridge/config.toml`** unless `--config` says otherwise, so a
  `config.toml` in whatever directory a command is run from can never shadow
  the service's. Zip installs resolve the config exactly as before.
- **Console colour only on a terminal.** Log output piped to a file or another
  program no longer carries colour escape codes (`NO_COLOR` is still honoured).
- **Logging to the systemd journal**: lines carry no timestamp of their own
  (journald adds one) and each is stored at its real priority, so
  `journalctl -u neewer-bridge -p warning` shows exactly the warnings and
  errors — including every line of a multi-line error.

## [1.8.0] — 2026-10-16

On the test rig the USB Bluetooth dongle stopped answering a scan command, the
kernel reset it, and it came back under a new name (`hci0` became `hci1`). The
bridge kept talking to the adapter that no longer existed and drove nothing for
12 hours 40 minutes, while every light it was sent commands for held its last
colour. This release makes the bridge notice and recover from that and from
its close relatives. MINOR because of the new self-recovery behaviour.

### Fixed

- **A Bluetooth adapter that disappeared and came back under a new name left
  the bridge dark for good.** Every scan failed, every light sat "not
  discovered", and the stack watchdog never fired, because the peripheral
  listing each missing light polls still succeeds against a vanished adapter
  on BlueZ: it returns an empty list. The watchdog now also checks, every 5 s,
  that the adapter the bridge is using is still there. If the platform answers
  that it is gone for 15 s, the bridge restarts and picks up whichever adapter
  is present now. "Could not ask" (bluetoothd down or frozen) never counts as
  gone, so a bluetoothd restart or a busy daemon does not trigger it.
- **A restart with no adapter present backed off as if from a crash**, so a
  dongle that came back a few minutes later could wait up to five more minutes
  to be used. The bridge now waits for an adapter to appear, checks every 5 s,
  and starts the moment one is listed. It says that it is waiting once a
  minute, since no light is driven meanwhile. The first start still fails fast
  when there is no adapter.
- **A restart re-seeded every light with the startup baseline** (3200K at 50%).
  A streaming console overwrites that within a second, but with the ArtNet
  source down the baseline stuck, so an internal restart changed what the room
  showed. Each light now starts a restart where the previous run left it.
- **A discovery scan that could not start was retried about once a second**
  rather than once per `scan_pause_secs` whenever the lights kept failing to
  connect straight away. Each retry logged a warning, which came to about
  2,500 lines an hour on the test rig. Retries now wait the full pause.
- **The recovery ladder's rate limits reset on every internal restart.** One
  adapter power-cycle per two minutes and one bluetoothd restart per ten are
  now enforced across the bridge's own restarts too, so a fault that also
  makes the bridge restart cannot earn a fresh power-cycle each time.

### Added

- **Recovery when discovery scans cannot start at all.** If every attempt to
  start a discovery scan fails for two minutes while a light is waiting to be
  found (a wedged controller, or an adapter that refuses to power on), the bridge
  power-cycles the adapter, and in `auto` restarts bluetoothd if that was not
  enough. It goes through the same rate-limited gate as the stale-record
  recovery, so the two never cycle the adapter separately. It runs once per
  episode, never repeatedly, and `[ble] stale_link_recovery = "off"` turns it
  off along with the rest.

## [1.7.0] — 2026-09-11

The whole fleet on the test rig went dark for four days while the bridge
reported itself healthy. This release fixes the mechanism, makes the bridge
recover on its own, and adds one config key. MINOR because of the new key and
the new self-restart behaviour.

### Fixed

- **A stale BlueZ device record could take the entire fleet down, permanently.**
  When a marginal light's link died in a way that left bluetoothd still
  reporting it `Connected`, every reconnect cycle's `Disconnect()` was answered
  by nothing — on Linux 6.11+ the kernel reports "Disconnected (0x0e)" for a
  connection it no longer has, which bluetoothd 5.82 treats as a failure and
  never cleans up — and every un-answered call occupied one of the 128 pending
  replies the D-Bus daemon allows per connection, for ever (the system bus never
  expires them). After 128 cycles (about 75 minutes) the daemon refused every
  call from the bridge's connection, including the peripheral listing every
  other light depends on; the process stayed up, logging one throttled warning
  per light per minute, for four days. The disconnect is now bounded (10 s,
  not the library's 30 s), a hung one is recognised as the stale-record
  signature and never retried, the light is parked off the bus, and a
  fleet-wide, rate-limited recovery ladder clears the record: an adapter
  power-cycle, then a bluetoothd restart through systemd (Linux only;
  `[ble] stale_link_recovery`, default `auto`). A record is only called stale
  when the platform positively reports the light connected and a second
  bounded disconnect hangs as well, so a daemon that is merely busy for a
  moment does not trigger the ladder. Reproduced and verified on the rig
  against two live stale records: both cleared and every present light held a
  real link again within 50 s of start. bluez fixed the daemon side in 5.84
  (commit 8c9977b021, bluez issue #1421); Debian 13 ships 5.82 without that
  patch, which is why the bridge handles it itself.
- **The bridge never noticed that its Bluetooth session had stopped working.**
  A stack watchdog now watches the shared BLE calls: the exact "pending
  replies" refusal, or two minutes with no successful call at all, restarts the
  bridge.
- **Any internal failure after a successful start is now survivable.** A task
  that dies, or the watchdog above, tears the whole bridge down and rebuilds it
  in-process after a backoff (5 s doubling to 5 min, reset after a healthy
  run), replacing the BLE session only when it is known to be poisoned so that
  a restart cannot leak a bus connection. The first start still fails fast on a
  bad config, a busy port or a missing adapter. Ctrl-C still exits.

### Added

- `[ble] stale_link_recovery = "auto" | "adapter" | "off"` — how far the
  stale-record recovery may go. `off` only parks the light and logs.

## [1.6.0] — 2026-08-26

Fixes from a further full-source audit. MINOR rather than PATCH because three
of them **reject input that used to be accepted** (see *Changed* below).

### Fixed

- **The discovery-scan coordinator could wedge permanently, leaving the adapter
  scanning continuously forever.** If a scan session was already active — ours,
  left behind by a `stop_scan` that didn't take, or stale in the BLE backend —
  BlueZ answers `Operation already in progress`, and the coordinator only warned
  and retried, so it could never get back in sync. Found on the test rig, where
  a live bridge had been in exactly that state for **15+ hours**: zero
  successful discoveries for the whole run, ~4 warnings a minute (each claiming
  "will retry" as though transient), and the adapter scanning non-stop — the
  precise load this module exists to prevent on a cheap controller. The failure
  path now clears the stale session and retries once, which a hardware
  reproduction proves recovers it (3 plain retries stay wedged; `stop_scan` then
  `start_scan` succeeds).
- **Log lines hid the cause of the errors they reported.** `error = %e` on an
  `anyhow` chain prints only the outermost context, so the wedge above surfaced
  as `start_scan failed (check Bluetooth permissions / adapter power)` with the
  actual `Operation already in progress` discarded — which is why it took a
  hardware session to diagnose at all. The scan-start failure and the four
  per-light failures that carry a context chain (`session ended`,
  `connect/verify failed`, `error listing peripherals`, `notify subscribe
  failed`) now print `{e:#}`.
- **`artnet-send --universe` was not range-checked, so it sent to a different
  universe than it reported.** The Art-Net Port-Address is 15 bits, so the
  encoder masks the `Net` byte — `--universe 40000` went out as universe 7232,
  and `--universe 32768` (one past the maximum, the likeliest typo there is)
  went out as **universe 0**, driving whatever is patched there while the
  success line still said 32768. Measured with a live `monitor`, not inferred.
  `--address` already had this check, as does a light's `universe` in config;
  this was the one path that skipped it. The error now names the universe the
  packet would actually have reached.
- **A model in the shipped catalog could not be added at all.** `ZRP` carries
  the app's `commandType = 3` while config validation capped `cmd_type` at 2, so
  `add` built an entry and then refused to write it — in the interactive path
  after the scan, the blink and every prompt, complaining about a field the user
  never typed. Only `cmd_type == 2` is special to the driver (MAC-embedded
  advanced frames), so the bound was simply wrong; it is now the catalog's real
  range, and a new test walks every catalog model through the validator so the
  two can never drift apart again.
- **`ota --settle-secs 0` skipped the pre-flash link check and still announced
  "link held steady — OK to proceed".** The check loop ran zero times, so
  `is_connected` was never called, on the one safety gate before a multi-minute
  firmware write. The connectivity check now runs at least once whatever the
  window is, and reports the elapsed time from the clock rather than a tick
  count.
- **A connection probe that recovered said so only at `debug`.** Every probe
  failure warns, so at the default `info` level a link blip that cleared after
  one or two misses left a `connection probe failed` warning standing with
  nothing after it — on exactly the marginal-RSSI fixtures where it fires most.
  The probe decision is now an explicit state machine (`Healthy` / `Recovered` /
  `Failed` / `Dead`) and the recovery edge logs at `info`. Same treatment for a
  notify stream that comes back after a subscribe failure warned about it.
- **Two lights sharing a name were indistinguishable in the log.** `add` fills
  the name from the model catalog, so adding two TL120Cs names **both** of them
  `TL120C`, and every per-light line (`connecting`, `session active`, `power
  on`, the starved-channel warning) carries only that name. Colliding labels now
  gain a MAC suffix — the short form where that separates them, the full MAC
  where it does not — and the `configuring light` startup line prints the label
  each fixture ended up with. Unique names are untouched.
- **`--seconds` did not bound `artnet-send`'s runtime.** The loop slept a whole
  packet period after its last send, so `--hz 0.001 --seconds 1` sent one packet
  and then sat for ~17 minutes. The wait is now clipped to what is left of the
  window (measured: 2 s instead of 1000 s; a normal 40 Hz stream is unchanged).
- **`inspect`, `ota` and `test` could return while still holding the light.**
  Each had hand-placed disconnects on some paths, but every `?` between the
  connect and them returned with the connection open, so the fixture did not
  re-advertise until the OS reaped the process. Each command now has a single
  release point that no path can skip.
- **`HARDWARE-BRINGUP.md` told the operator to look for log lines that no longer
  exist** (`BLE scan started`; `ArtNet lost — applying failsafe`, which is now
  per-universe). Corrected against the source, along with the liveness-probe
  step — a healthy probe is deliberately silent.

### Changed

- **`[logging] console = false` with no `file` is now refused.** It installed no
  log destination at all, so the binary wrote nothing whatsoever — measured: a
  failing command exited 1 with zero bytes of output, the error included. Set a
  `file`, or leave the console on.
- **`ota --settle-secs` must be 1..=3600.** A zero-second stability check is not
  one (see above).
- **`artnet-send --universe` must be 0..=32767**, the real Port-Address range.
- The bring-up byte-table test moved from `tests/` into the library. It was in a
  git-excluded directory, so it had never been in a clone and never ran in CI —
  the tracked, public doc it pins had no guard against drifting from the code.

## [1.5.0] — 2026-08-25

### Fixed

- **`artnet-send` could not reach an IPv6 or a broadcast target.** The sender
  socket was hard-bound to IPv4 and never enabled broadcast, so `--target
  localhost` on a dual-stack machine (where the name resolves to `::1` first)
  and `--target ::1` both died with a bare `os error 10047` /
  `EAFNOSUPPORT`, and `--target 255.255.255.255` with `os error 10013` /
  `EACCES` — broadcast being ordinary Art-Net addressing. The target is now
  resolved once, up front, IPv4 preferred (Art-Net is an IPv4 protocol and the
  bridge's own default bind is `0.0.0.0`); the socket is bound to the matching
  family; and broadcast is enabled for IPv4 destinations. A hostname is also no
  longer re-resolved for every packet of a stream.
- **`-v` could make a log sink *less* verbose.** The flag replaced the
  configured level outright, so a sink set to `file_level = "trace"` was
  silently demoted to `debug` the moment `-v` was passed — the flag documented
  as "increase verbosity" removed records. `-v`/`-vv` now raise the level and
  never lower it.
- **The failsafe never said when ArtNet came back.** It warned once on entering
  `blackout`/`poweroff` and then went quiet, so a log left running for weeks
  kept a "signal lost" warning as its last word on a universe that had long
  since recovered. It now logs a matching "ArtNet resumed … failsafe released"
  line, as every other latched warning in the bridge already did.
- **Two spellings of one bind address passed config validation and then failed
  at bind.** `::1` and `0:0:0:0:0:0:0:1` on the same port were compared as text,
  so the duplicate-input check missed them and the bridge died with a bare
  `EADDRINUSE` instead of naming the two inputs. Addresses are compared parsed
  now, matching what the wildcard check already did.
- A pixel frame built with an over-long palette through the public
  `pixel::palette` / `pixel::raw_frame` API would declare a wrapped length byte
  (83 colour blocks declared LEN 1 for a 257-byte payload). Over-long effect
  data is clamped, so the declared length always describes the real payload —
  the same guard `ota::block_frame` and the OTA header already carry. Not
  reachable through the bridge or any profile, which cap the palette at 8.

### Changed

- **`add --mac` now requires `--universe` and `--address` at argument parsing.**
  It reported the missing flag before, but only *after* creating `config.toml`
  from the shipped example — so a failed `add` left a config behind that turned
  the next run's actionable "no config file" hint into a confusing "no
  `[[lights]]` configured".
- **`test` rejects flag combinations it cannot honour** instead of silently
  ignoring one. `--status` short-circuits before everything else and `--set`
  before the probes, so `--status --set …` ran only the status read (having
  already validated and rejected a bad spec it would never send) and `--set …
  --colors` ran only the `--set`. `--status`, `--set`, and the visual probes
  (`--colors`/`--modes`/`--pixel`) are now mutually exclusive; the probes still
  combine freely with each other.
- The bridge no longer builds merge state for universes nothing is patched to.
  ArtNet is routinely broadcast, so `run` could allocate a lane set and run a
  full 512-channel merge for every foreign universe on the wire, up to its
  1024-universe cap, for results nothing would ever read. `monitor` still shows
  every universe — it exists to report what is actually arriving.

## [1.4.0] — 2026-08-25

### Changed

- **A key the config doesn't recognise is now a hard error.** A typo was
  silently dropped and the default used in its place, so `flush_hzz = 40` ran
  the bridge at 15 Hz and `adress = 26` left a light on channel 1, with nothing
  in the log to say why. Every section rejects unknown keys now, naming the bad
  one and listing the valid ones. A config carrying a stray key that used to
  load will need it removed or corrected.

## [1.3.0] — 2026-08-25

### Fixed

- **The ArtNet-loss failsafe could never fire on a shared lighting network.**
  Any valid ArtDmx reaching the port reset the idle clock, whatever universe it
  was for — so on a network where consoles and nodes broadcast ArtNet (the
  normal case), traffic for universes the bridge drives nothing on kept
  `blackout`/`poweroff` permanently at bay. Only ArtDmx for a universe that has
  a configured light now counts as signal.
- **The failsafe is now timed per universe.** It used to be one global clock, so
  a live source on one universe vouched for every other: lights on a universe
  whose source had died held their last state indefinitely. Each universe is
  timed on its own and only its own lights are acted on.
- **A light that was never discovered logged nothing at `info`.** A light that
  is powered off, out of range, or has a mistyped `mac` was completely silent
  after the startup line (only a light that connects *and fails* warned). The
  wait is now announced once and re-reported every 60 s while it continues.
- The `ota` header-resend abort message had ~30 stray spaces in the middle of
  it (a lost line continuation).
- `add --profile`'s help text omitted `rgb`, and `test --set`'s omitted
  `raw:<hex>` and `cctgm:`.
- **`artnet-send` crashed with a raw panic on some flag values.** `--seconds=-5`,
  `--seconds nan` and `--hz 1e-30` all reached `Duration::from_secs_f64`, which
  panics on a negative, NaN or overflowing value. Both flags are now range-checked
  up front (`--hz` 0.001-10000, `--seconds` greater than 0 up to 86400) and report
  a normal error. `--hz 0` and negative rates are errors too, where they previously
  fell through to a silent single-packet send.
- **`test --set` could send a different effect from the one it printed.** Only the
  upper bound of each id was checked, so `0` reached the builders' catch-all arms:
  `fx:0` went out as effect 1 (Lightning) and `pixfx:0` as ColorShift, both logged
  as "#0". Every id now carries a lower bound, `cctgm`'s green/magenta is rejected
  outside ±50 instead of being silently clamped, and `pixel:` hues outside 0-360
  are rejected instead of being wrapped modulo 360. A `pixel:` effect that is in
  range but doesn't render over direct BLE now says it is falling back to
  ColorReplacement rather than echoing the id it was given.
- **`add` rewrites the config atomically** (temp file, flush, rename) instead of
  truncating it in place. A crash or power loss mid-write could previously leave
  the live `config.toml` empty or half-written — the one file the
  `config.example.toml` split exists to protect. Existing file permissions are
  carried over.
- **`test --set warmdim` could not actually rescue a light stuck on an effect.**
  It sent the 2-byte CCT frame, which a fixture running a pixel effect ignores
  outright (hardware-proven on a TL120C: the tube kept scrolling through it, and
  through a pixel STOP frame too). The app's 4-byte CCT form exits the effect
  immediately, as does an HSI frame — so the bridge itself recovers a light stuck
  in pixel mode as soon as it next drives it; this only ever affected the probe
  commands. `warmdim`, the `--pixel`/`--modes` between-demo baseline, and
  `test --set`'s reset frame now all use the 4-byte form, so the documented
  escape hatch works in the one situation it exists for. `--set cct:` still emits
  the 2-byte form on purpose — that spec exists to probe it, and `cctgm:` probes
  the 4-byte one.
- **Retracted a false protocol claim about pixel mode.** The docs and probe code
  said a running pixel effect ignores a new effect/palette until a CCT frame
  clears a "latch". Hardware-disproven on a TL120C: from a running effect, both a
  palette change and an effect+speed change took effect immediately with zero CCT
  frames on the wire. The `pixel` DMX profile was always correct — it sends no CCT
  clear and follows live changes normally. No behaviour changed; the probe
  commands still paint a CCT-white baseline first, but for its real reason (a
  frame the fixture ignores then leaves the light white, so "ignored" is
  distinguishable from "worked").
- **A Bluetooth adapter that went away turned into a permanent warning flood.**
  While any light is disconnected the bridge polls the adapter's device list
  every 2 seconds, and every failure logged a warning — so an unplugged dongle
  or a Bluetooth stack that stopped answering produced roughly thirty lines a
  minute, per missing light, for as long as it lasted, churning the rotating log
  file. The first failure still warns immediately; repeats are capped at one a
  minute and carry the number suppressed, so the real rate stays visible.
- **The discovery-scan coordinator and the ArtNet-loss failsafe were
  unsupervised.** Both loop forever and both were spawned detached, so a panic
  in either was silent: no light would ever be discovered again, or the rig
  would never go safe, while the bridge carried on logging as though healthy.
  Both now bring the process down with a named error, exactly as a crashed light
  actor or ArtNet listener already did.
- **`test --driver` accepted any string.** An unrecognised name fell through to
  classic frames with no complaint, so `--driver classik` silently probed the
  wrong protocol family — and the "you used auto, so these were classic
  commands" hint at the end only fired for the exact string `auto`. Unknown
  names are now rejected before the adapter is even opened, listing the valid
  ones, as `add` and config validation already did.
- **`scan` could leave a scan running on the adapter.** If listing peripherals
  failed after the scan window, the error propagated without stopping the scan —
  the same bug already fixed in `find_by_mac`, and precisely the adapter load
  the duty-cycled scan coordinator exists to avoid.
- **Config validation missed some spellings of the wildcard bind address.**
  `::0` and `0:0:0:0:0:0:0:0` are the same address as `::`, but only three
  literal strings were compared, so sharing a port with one of them produced a
  bare "address already in use" at bind time instead of the explanatory error.
  Addresses are parsed now rather than string-matched.
- **The OTA block encoder could emit a wrapped length byte** for a block longer
  than the device's negotiated block size — 300 bytes declared 44, and a
  65535-byte "OTA_PRO" block declared 0. Not reachable from the flasher, which
  slices to the right size, but a malformed frame in the middle of a firmware
  write is the one thing this module must never produce; over-long data is now
  clamped, as the header's name field already was.
- **On Windows the startup log printed the config path in extended-length form**
  (`\\?\C:\...`) while every other mention of the same file — including the
  "exists but FAILED to load" warning on the next line — printed it plainly.
  That line is the first troubleshooting step in the README, so one run no
  longer shows one path two ways.
- The ArtNet sequence tracker's defensive key cap now holds *at* its limit
  rather than one over it, and only a genuinely new sender can trigger the
  reset. It used to clear the whole table on any packet once over the cap,
  discarding live sequence state for senders that were already tracked.

### Added

- The bridge warns when two ArtNet sources send the same universe to a single
  input. Merging works per input, not per sender, so they share a merge lane and
  the merge rules can no longer tell them apart — `ltp` overrides stop being
  sticky. The fix is a separate `[[artnet.inputs]]` entry per source, which the
  README and `config.example.toml` now say explicitly.

### Changed

- Config validation rejects three things it used to accept silently: two ArtNet
  inputs resolving to the same log label (which made `monitor`/`run` lines
  impossible to attribute), and `[logging] max_size_mb`/`max_files` of `0` when
  a log file is configured (they read as "unlimited" but were clamped to 1, so
  you silently got a 1 MB, 1-file log).
- `neewer-bridge lights` with no config file now reports how to create one,
  like `run` does, instead of a bare "No such file or directory".
- Commands that never read the config (`adapters`, `models`, `artnet-send`) no
  longer warn that it is missing — that is normal for them, and they are exactly
  what a new user runs before creating one. A config that exists but fails to
  load is still reported for every command, since that also means `[logging]`
  quietly fell back to defaults.
- Declared a minimum supported Rust version of **1.88** (`rust-version` in
  `Cargo.toml`), verified by building and testing the locked tree on it. The
  floor comes from a transitive dependency, not this crate's own code. An older
  toolchain now fails with "requires rustc 1.88" instead of a wall of compile
  errors.

### Performance

- **Finding a light by MAC no longer costs a D-Bus round trip per nearby
  device.** `find_scanned` (polled every 2 s per disconnected light) and
  `find_by_mac` asked *every* discovered peripheral for its properties just to
  compare addresses; on BlueZ that is a `get_device_info` call each, plus a
  string allocation. They now match on the address the adapter's own device
  listing already provided — free — and ask only the matching peripheral.
  Measured on the test rig (28 BLE devices in range, two lights searching):
  **313 → 12 `org.bluez.Device1.GetAll` calls per 30 s, a ~23× reduction**, on
  the same adapter the duty-cycled scan exists to keep unloaded. A peripheral
  whose properties can't be read is also no longer discarded outright: it is
  matched by MAC and connected to anyway.

### Internal

- The config file is read and parsed once per invocation instead of two or three
  times, and stat'ed once — so the config state the startup log announces is
  provably the one the command acts on.
- The OTA flashing command moved to its own module (`src/commands/ota.rs`); no
  behaviour change.
- The fatal-error path drops the logging guards before exiting, so a queued
  final `ERROR` cannot be lost with the non-blocking file writer.
- `Config::load_or_default` (unreachable after the single-parse change) was
  replaced by `Config::for_command`, which the binary actually calls — one
  definition of the missing-vs-broken rule instead of two, one of them dead.
- `pixel::rendered_effect` is now the single source of `paint`'s
  unsupported-effect fallback, so a caller can report what really goes on the
  wire without duplicating the dispatch table.
- Corrected comments that still described the always-on discovery scan removed
  in 1.1.x (`ble::start_scan`, `bridge`'s module doc), and the merge
  shared-source warning's stated granularity (it latches per input, not per
  input and universe).
- The `test` command and its probe machinery — `--colors`, `--modes`,
  `--pixel`, `--status` and the whole `--set` spec language — moved to
  `src/commands/probe.rs`, leaving `commands/mod.rs` to the commands that read
  or write config or shovel ArtNet. `test` itself is orchestration now, with
  each probe its own function; the encoder family it drives is an enum instead
  of a string re-matched at three call sites.
- `test --set` parses its spec before opening the adapter, so a typo fails in
  milliseconds instead of after a scan and a full connect. (`artnet-send`
  already validated its flags before binding a socket, for the same reason.)
- The OTA command builds its header with `Header::for_image` instead of a hand
  written struct literal: the image size and check-code — the two fields the
  device validates the whole transfer against — had two independent derivations,
  one of which was never called.
- `home::brightness` gained the byte-pinned test each of its siblings already
  had, and now records why the bridge itself never calls it.

## [1.2.1] — 2026-08-24

### Fixed

- **A single oversized UDP datagram could crash the whole bridge on Windows.**
  `recv_from` into the old 1024-byte buffer fails with WSAEMSGSIZE there (Linux
  silently truncates instead), and a listener error is deliberately fatal — so
  any packet over 1024 bytes sent to the ArtNet port took the bridge down. The
  receive buffer now covers the maximum UDP payload, and Windows' spurious
  connection-reset notifications on UDP sockets are ignored instead of fatal.
- **`power_on_connect = false` powered the light OFF at connect.** It now means
  what it says: the bridge sends nothing at all to that light — no power, no
  colour — until the first ArtNet data for it arrives. (The failsafe's poweroff
  still applies after reconnects once the light is being driven.)
- `add` could replace a config file it failed to read (permissions, disk error,
  non-UTF-8 bytes) with one containing only the new light; every read failure
  except "file does not exist" is now a hard error that leaves the file alone.
- A crashed per-light task now brings the bridge down with a clear error
  (restartable by a supervisor) instead of leaving that one light silently
  dead — stuck on its last colour, never reconnecting — while the bridge
  reported healthy.
- Status notifications with a valid-looking header but a corrupt body are now
  dropped: replies are checksum-verified whenever the complete frame is present
  (truncated notifications still decode, matching the official app's behaviour).
- The model catalog carried the CB200B Pro twice under two spellings; the
  duplicate is folded away (140 models) and a test now rejects any future
  case-insensitive duplicates.
- `test --set rgbcw:` accepted a brightness up to 255 and sent it as-is; it is
  now validated to the documented 0–100 like every other probe.
- A light name containing the DEL control character no longer makes `add` fail.
- `ota`: a resend request arriving before the first firmware block now re-sends
  the OTA header (bounded retries) instead of stalling into a timeout.

## [1.2.0] — 2026-08-24

### Changed

- **The release zips now ship `config.example.toml` instead of `config.toml`.**
  Unzipping a new version over an existing install used to overwrite the live
  configuration — every light, address, and setting — because the archive
  contained a file with exactly that name. The bundled file is now a template
  the bridge never reads, so upgrading in place leaves `config.toml` alone.
  Copy it once (`cp config.example.toml config.toml`) when setting up, or let
  `add` do it for you.
- The shipped template no longer contains the developer's own fixtures, which a
  fresh install would otherwise have tried to connect to. It carries a
  commented-out `[[lights]]` block instead.

### Added

- `neewer-bridge add` creates `config.toml` from the bundled
  `config.example.toml` when there isn't one yet, so a first-run config keeps
  every documented default and comment rather than holding only the light that
  was just added.
- A missing config now says how to make one — naming the example file on disk —
  instead of `run` failing with a bare "No such file or directory".

## [1.1.2] — 2026-08-24

### Fixed

- **One light silently ignored while the others work.** If a light's DMX
  channels ran past the end of the data a console was actually sending (a wrong
  `address`, or a console configured for a smaller universe), the bridge skipped
  that light with nothing in the log — it just sat on its last colour, looking
  like dead hardware. It now warns once naming the light and its channel range,
  and logs again when the data covers it (the light still holds its last state,
  as before).
- **Firmware OTA header with a long device name.** The `0x96` header's
  single-byte length field wrapped for names of 245 characters or more (the name
  defaults to the firmware filename's stem), producing a frame whose declared
  length disagreed with its contents — which these two-chip fixtures re-frame
  by. The cosmetic name is now trimmed to fit.
- **`artnet-send` with an out-of-range `--address`.** Channel values placed past
  channel 512 were dropped when the packet was encoded, and the command still
  reported a successful send. It now refuses the patch with a clear message.
- **`test --set` with an out-of-range value.** Numbers wider than the field they
  land in wrapped silently (`…:300` became `44`), so the probe reported a value
  it never sent. Out-of-range arguments are now rejected; `--set raw:<hex>`
  remains the escape hatch for deliberately out-of-spec frames.

### Changed

- `run` validates its configuration up front, so a malformed config reported by
  a library caller is a plain startup error rather than a panic in a background
  task. (Nothing changes for the CLI, which already validated on load.)

## [1.1.1] — 2026-08-18

### Changed

- **Log timestamps are now local time in a short `MM-DD HH:MM:SS` form** (e.g.
  `07-10 09:25:01`) instead of the RFC-3339 UTC stamp
  (`2026-07-10T09:25:01.627109Z`). Applies to both the console and the log
  file. Nothing else about the log lines changed.

## [1.1.0] — 2026-07-20

### Added

- **Multiple ArtNet inputs with per-channel DMX merge.** The bridge can now
  listen for ArtNet on several sockets at once — extra UDP ports and/or
  different bind IPs — and merge the streams per channel before driving the
  lights, like a hardware DMX merger. Each `[[artnet.inputs]]` config block
  adds a listener (up to 8 total, each with optional `name`, `bind_ip`,
  `port`); the existing `[artnet] bind_ip`/`port` is always input 0.
- **Merge modes** (`[artnet] merge`): `htp` (highest takes precedence),
  `lowest`, and `ltp` (default) — latest takes precedence per channel, where
  "latest" means the source that most recently **changed** the value, not the
  one that last re-sent it: a source streaming unchanged refreshes never
  steals a channel back from a live override.
- **Source expiry** (`[artnet] merge_timeout_secs`, default 10, `0` = never):
  a source silent past the timeout is dropped from the merge — its HTP/lowest
  contribution disappears, and LTP channels it owned fall back to the most
  recently active remaining source. A channel with no live source holds its
  last value (total loss remains the `[failsafe]`'s job).
- `monitor` now listens on **every** configured input, tags each logged packet
  with its input label, and (with multiple inputs) logs the merged output
  whenever it changes — a live view of the exact merge pipeline `run` uses.

### Changed

- ArtDmx sequence tracking is now per input (so one console feeding two inputs
  keeps independent sequence streams). Single-input configs behave exactly as
  before; the merge settings are inactive until a second input is added.
- Config validation now rejects `[artnet] port = 0` (it would bind an
  arbitrary ephemeral port — never useful for a listener) and a wildcard
  (`0.0.0.0`) input sharing a port with another input (the OS would refuse
  the second bind at startup anyway; two *specific* IPs may share a port).

## [1.0.0] — 2026-07-18

First versioned release. Everything below is the state of the project as of
this date — hardware-validated on a five-light fleet (2× TL120C, TL60 RGB,
TL21C, TL97C) deployed on Linux/BlueZ.

### Core bridge

- ArtNet (ArtDmx) → Neewer BLE bridge: UDP listener, DMX channel mapper,
  one coalescing actor per configured light (`run`, the default command).
- Deterministic binding by **MAC address** — mapping is independent of
  power-on / discovery / connection order.
- Per-light DMX profiles: `cct`, `cct_gm`, `hsi`, `rgb` (R/G/B→HSI, the
  openHAB-friendly default), `rgbcw` (native 5-ch passthrough), `full`,
  `advanced` (10-ch mode-select: CCT/HSI/FX/RGBCW/XY bands), `pixel`
  (20-ch, 8-segment colour + 5 effects).
- Protocol drivers: classic `0x78` (incl. MAC-addressed Infinity frames,
  selected per model via `cmd_type`), Neewer Home `0x7A`. Encoders byte-exact
  against the decompiled NEEWER Studio app; 100+ unit tests.
- 141-model capability catalog (`models.toml`) extracted from the app;
  `add` auto-identifies a light and fills driver/profile/CCT range.
- Reliability: connection-health probing with recycle-on-failure, jittered
  reconnect backoff (no fleet-wide reconnect storms), write coalescing at a
  capped flush rate, on-demand duty-cycled discovery scanning (kind to cheap
  adapters), ArtDmx sequence tracking (stale-packet drop), configurable
  failsafe (`hold`/`blackout`/`poweroff`).
- Configurable logging: console + size-rotating file sinks with per-sink
  levels; startup logs the version, the loaded config path, and each light's
  profile/channel span.

### CLI

- `run` (default), `scan`, `add` (interactive blink-to-identify or scripted),
  `test` (guided one-frame probes, `--status`, `--colors`, `--modes`,
  `--pixel`, `raw:` spelunking), `ota` (firmware flashing over the custom
  `0x78` block protocol — check-code validated, no-brick by construction),
  `lights`, `models`, `adapters`, `inspect`, `monitor`, `artnet-send`.
- `--version` prints the release; the version is also the first startup
  log line.

[1.1.0]: https://github.com/Fohdeesha/Neewer-Bridge/releases/tag/v1.1.0
[1.0.0]: https://github.com/Fohdeesha/Neewer-Bridge/releases/tag/v1.0.0
