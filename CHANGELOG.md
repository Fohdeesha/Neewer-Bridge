# Changelog

What changed in each Neewer-Bridge release. Format: [Keep a
Changelog](https://keepachangelog.com/en/1.1.0/). Versions: [Semantic
Versioning](https://semver.org/). Each section here is also that release's
notes on GitHub.

## [1.13.1] - 2026-12-30

### Fixed

- A light could get lost after a failed connect and stay gone until it was switched off and on. The bridge now gets it back by itself.

## [1.13.0] - 2026-12-30

### Added

- Update a light's firmware from the web page: open the light, choose the file, hold `update`.
- Heads up: anyone who can open the page can do that too. Set a password under `[web]` if that bothers you.
- Firmware files are checked by the light's name inside them, so one for another hardware version is refused too.
- The page shows the firmware version of the TL21C.
- The Debian package stops Realtek RTL8761B dongles (TP-Link UB500 and others) from changing channels every 3 seconds. That kept dropping lights with a weak signal.
- Heads up: plug the dongle in again or reboot once after installing, or that does nothing yet.

### Changed

- `ota` copes much better with a weak signal.
- Heads up: `ota --chunk-delay-ms` now goes from 0 to 100, and starts at 30.

## [1.12.0] - 2026-12-24

### Added

- A web page on port 8092: see how your lights are doing, add, move, rename or remove them, blink one to find it, reconnect it, reset Bluetooth.
- Heads up: the page is on by default and anyone on your network can open it. Set a password or turn it off under `[web]`.
- `[ble] adapter` takes an adapter's address, and `adapters` shows them.
- `ota` refuses a firmware file named for another model. `--ignore-model` overrides it.

### Changed

- Heads up: if `[ble] adapter` names an adapter that isn't there, the bridge no longer uses a different one. The service waits for it.
- Adapter resets are rationed, so one bad light can't keep dropping the rest.
- A light that keeps failing to connect is tried less often while others are connected, so it bothers them less.
- The log repeats itself a lot less.

### Fixed

- A light that keeps dropping, or was only heard for a moment, no longer gets the adapter reset again and again.
- With no lights set up, the bridge leaves the adapter alone.
- With two or more adapters, it uses the same one every time.
- Stopping takes a second or two instead of up to 30.
- A failed connect no longer hangs for 30 seconds.
- Lights come back sooner after the adapter hangs, and also when it hears them but can't get through to any.
- A bluetoothd that stops answering gets restarted.
- Lights can't flash back on while the failsafe has them off.
- A lost D-Bus connection gets replaced.
- ArtNet gear that sends the same sequence number every time works.
- The .deb leaves `ControllerMode` alone once you've deleted or changed it.
- Lots of small fixes: hues could be a degree off, `add` hides lights you already have, `ota` gives up when a light keeps asking for the same data, `test` spaces out its frames, stopping a command with Ctrl-C lets go of the light, merged lights stay as they were through a restart, scans keep out of the way of an adapter reset.

## [1.11.2] - 2026-12-09

### Fixed

- A light that a short Bluetooth hiccup left half-disconnected is noticed and reset, instead of ignoring commands for hours.
- A light that can't reconnect because Linux never finished closing its old connection gets a reset after 2 minutes instead of 20.
- A light that keeps failing to connect no longer makes the bridge restart its Bluetooth session every few hours.
- Restarting the Bluetooth session no longer leaves the old one open.

## [1.11.1] - 2026-12-02

### Fixed

- After a restart, a light that's advertising but can't connect now gets the adapter reset too, not just lights that were connected before.

## [1.11.0] - 2026-12-01

### Fixed

- Notices when Linux's Bluetooth discovery gets stuck (lights that drop can't reconnect) and power-cycles the adapter.
- A light that's advertising but can't connect for 20 minutes gets an adapter reset, then a bluetoothd restart 2 hours later. Lights that are off or out of battery are left alone.
- The adapter power-cycle works even when Linux refuses to power the adapter off.

### Changed

- Only scans for Bluetooth LE devices (every Neewer light is LE).
- The .deb sets `ControllerMode = le` in `/etc/bluetooth/main.conf`, turning classic Bluetooth off on the machine. Removing the package undoes it, and a value you set yourself is left alone.

## [1.10.4] - 2026-11-12

### Added

- `[ble] refresh_secs` (default 5): resends each light's current colour every few seconds, so a missed command or a light changed by hand gets put right. Effects aren't resent.

### Fixed

- Failed-write log lines now say why the write failed.

## [1.10.3] - 2026-11-12

### Fixed

- A light could miss the command right after reconnecting and keep its old colour. Writes to a light are now spaced at least 50 ms apart.
- Restarting the bridge no longer flashes connected lights warm white.

## [1.10.2] - 2026-11-12

### Fixed

- Notices a Bluetooth adapter that has stopped hearing anything while no light is connected, and resets it (Linux).

## [1.10.1] - 2026-11-05

### Fixed

- A Bluetooth write that never completes no longer freezes that light. Writes give up after 10 seconds.

## [1.10.0] - 2026-11-05

### Added

- Notices a Bluetooth adapter that has stopped sending anything while Linux still says the lights are connected, and resets it (Linux).

### Fixed

- On Linux, a light whose status queries keep getting refused now counts as disconnected and reconnects.

## [1.9.0] - 2026-11-03

### Added

- A `.deb` for Debian 12+ and Ubuntu 22.04+ that runs the bridge as a systemd service, with its config in `/etc/neewer-bridge/`.
- `run --wait-for-adapter` waits for a Bluetooth adapter to show up instead of exiting.
- `systemctl status` shows how many lights are connected.

### Changed

- SIGTERM stops the bridge cleanly, like Ctrl-C.
- Config errors exit with status 78.
- The packaged binary always uses `/etc/neewer-bridge/config.toml`.
- No colour codes in the log unless it's going to a terminal.
- In the systemd journal: no doubled timestamps, and every line at its real priority.

## [1.8.0] - 2026-10-16

### Fixed

- If the Bluetooth adapter disappears or comes back under a new name (hci0 to hci1), the bridge notices within about 15 seconds and switches to it.
- With no adapter after a restart, the bridge waits for one instead of backing off for minutes.
- Lights keep their state across the bridge's internal restarts instead of going back to the startup default.
- A scan that can't start is retried at the normal pace instead of about once a second.
- Recovery rate limits now hold across the bridge's internal restarts.

### Added

- If scans can't start at all for two minutes, the bridge power-cycles the adapter (and restarts bluetoothd if needed).

## [1.7.0] - 2026-09-11

### Fixed

- A stuck BlueZ device record can't take the whole fleet down anymore. The bridge spots it, parks that light and clears it by power-cycling the adapter or restarting bluetoothd.
- A watchdog restarts the bridge if its Bluetooth session stops working.
- Any internal failure restarts the bridge in-process instead of leaving it half dead.

### Added

- `[ble] stale_link_recovery = "auto" | "adapter" | "off"` sets how far that recovery may go.

## [1.6.0] - 2026-08-26

### Fixed

- The discovery scan could get stuck "already in progress" forever, scanning nonstop. It now clears that and retries.
- Error log lines show the real cause instead of just the outer message.
- `artnet-send --universe` could send to the wrong universe on an out-of-range value; it's checked now.
- The `ZRP` model can be added (its `cmd_type` was being rejected).
- `ota --settle-secs 0` no longer skips the link check before flashing.
- A connection probe that recovers now says so at info level.
- Two lights with the same name get a MAC suffix in the log so you can tell them apart.
- `artnet-send --seconds` actually limits the runtime now.
- `inspect`, `ota` and `test` always let go of the light when they finish.
- HARDWARE-BRINGUP.md no longer mentions log lines that don't exist.

### Changed

- `[logging] console = false` with no `file` is refused (it logged nothing at all).
- `ota --settle-secs` must be 1 to 3600.
- `artnet-send --universe` must be 0 to 32767.

## [1.5.0] - 2026-08-25

### Fixed

- `artnet-send` can send to IPv6 and broadcast addresses.
- `-v` no longer lowers a log level that was set higher in the config.
- The failsafe logs when ArtNet comes back.
- Two spellings of the same bind address are caught at config load.
- Over-long pixel palettes through the library are clamped (the bridge itself never sends one).

### Changed

- `add --mac` needs `--universe` and `--address` up front.
- `test` refuses flag combinations it can't do instead of ignoring one.
- No merge work for universes nothing is patched to.

## [1.4.0] - 2026-08-25

### Changed

- Unknown config keys are an error now, naming the bad key (typos used to be silently ignored).

## [1.3.0] - 2026-08-25

Never released on its own; these shipped in 1.4.0.

### Fixed

- The ArtNet-loss failsafe works on networks with other ArtNet traffic, and is timed per universe.
- A light that's never found shows up in the log every minute.
- `artnet-send` no longer panics on odd `--hz` or `--seconds` values.
- `test --set` checks every value's range instead of wrapping it.
- `add` writes the config atomically.
- `test --set warmdim` actually gets a light out of a pixel effect.
- Fixed a wrong claim about pixel mode in the docs (no behaviour change).
- An unplugged adapter no longer floods the log.
- The scan coordinator and the failsafe take the bridge down if they crash, instead of dying silently.
- `test --driver` rejects unknown names.
- `scan` no longer leaves a scan running when it fails.
- More spellings of the wildcard bind address are caught at config load.
- The OTA encoder clamps over-long blocks.
- Windows config paths no longer show a `\\?\` prefix.
- The ArtNet sequence tracker no longer wipes live senders when it hits its cap.

### Added

- Warns when two ArtNet sources send the same universe into one input.

### Changed

- Config validation rejects duplicate input labels and a zero log size or file count.
- `lights` with no config says how to make one.
- Commands that don't use the config no longer warn that it's missing.
- Building needs Rust 1.88 or newer.

### Performance

- Finding a light by MAC is much cheaper on BlueZ (about 25 times fewer D-Bus calls).

## [1.2.1] - 2026-08-24

### Fixed

- One oversized UDP packet could crash the bridge on Windows.
- `power_on_connect = false` no longer turns the light off at connect; it sends nothing until ArtNet arrives.
- `add` no longer replaces a config it failed to read.
- A crashed light task stops the bridge with an error instead of leaving that light dead.
- Corrupt status replies are dropped.
- Removed a duplicate from the model catalog (now 140 models).
- `test --set rgbcw:` checks brightness is 0 to 100.
- A light name with a DEL character no longer breaks `add`.
- `ota` resends the header when the light asks early, instead of stalling.

## [1.2.0] - 2026-08-24

### Changed

- The zips ship `config.example.toml` instead of `config.toml`, so unzipping an update no longer overwrites your config.
- The example config no longer includes the dev's own lights.

### Added

- `add` creates `config.toml` from the example if there isn't one.
- A missing config says how to make one.

## [1.1.2] - 2026-08-24

### Fixed

- A light patched past the end of the DMX data gets a warning instead of being silently ignored.
- The OTA header no longer breaks with a very long device name.
- `artnet-send` refuses an `--address` past channel 512.
- `test --set` refuses values too big for their field.

### Changed

- `run` checks the config up front.

## [1.1.1] - 2026-08-18

### Changed

- Log timestamps are local time, `MM-DD HH:MM:SS`.

## [1.1.0] - 2026-07-20

### Added

- Multiple ArtNet inputs (`[[artnet.inputs]]`, up to 8), merged per channel like a hardware DMX merger.
- Merge modes `htp`, `lowest` and `ltp` (default: the last source to change a channel wins).
- `merge_timeout_secs` (default 10) drops a source that goes quiet.
- `monitor` listens on every input and shows the merged output.

### Changed

- Sequence tracking is per input.
- `port = 0`, and a wildcard input sharing a port with another, are refused.

## [1.0.0] - 2026-07-18

First release.

- ArtNet to Neewer Bluetooth bridge, each light bound to its DMX channels by MAC address.
- Profiles: `cct`, `cct_gm`, `hsi`, `rgb`, `rgbcw`, `full`, `advanced`, `pixel`.
- 141-model catalog; `add` identifies a light and fills in its settings.
- Reconnects, write coalescing, on-demand scanning and a configurable failsafe.
- Console and rotating file logs.
- Commands: `run`, `scan`, `add`, `test`, `ota`, `lights`, `models`, `adapters`, `inspect`, `monitor`, `artnet-send`.
