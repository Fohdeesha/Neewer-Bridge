# Neewer-Bridge

Control Neewer LED lights from anything that speaks ArtNet (QLC+, a lighting
console, openHAB...). The bridge receives DMX over the network and drives the
lights over Bluetooth. Windows and Linux, one config file, and a web page to
see how the lights are doing. Tested against real TL120C, TL21C, TL60 RGB, and
TL97C fixtures.

![The web page: every light with its colour, its connection and its last 24 hours](docs/web-page.png)

## Getting started

1. Download the zip for your OS from the
   [releases page](https://github.com/Fohdeesha/Neewer-Bridge/releases) and
   unzip it anywhere. You need a Bluetooth LE adapter; a cheap USB dongle is
   fine. (Or [build from source](#building-from-source). On Debian or Ubuntu
   there is also a `.deb` that runs the bridge as a service — see
   [below](#running-as-a-service-debian--ubuntu).)

2. Add your lights. Power them on and make sure the Neewer phone app isn't
   connected to them (a light stops advertising while the app holds it), then:

   ```
   neewer-bridge add
   ```

   This scans, blinks the light it found so you know which one it is, asks for
   an ArtNet universe and DMX address, and writes the entry to `config.toml`
   (creating it from the bundled `config.example.toml` the first time, so you
   get the fully commented file). Run it once per light; lights already in the
   config aren't listed again. The model is recognized from the Bluetooth name
   (140 models known), so the driver, channel profile, and CCT range are filled
   in for you. `neewer-bridge lights` shows the channel map you ended up with.

3. Start the bridge:

   ```
   neewer-bridge
   ```

4. Point your ArtNet source at this machine's IP (standard port 6454) on the
   universe and address you picked.

The bridge also has a [web page](#web-page) at `http://<this machine>:8092`,
where you can add lights instead of using the command line.

Lights are bound by MAC address, so the DMX mapping survives reboots and
doesn't depend on what order things power on in. A light that drops, loses
power, or goes out of range reconnects on its own.

## Running as a service (Debian / Ubuntu)

On Debian 12 or later, or Ubuntu 22.04 or later, install the `.deb` from the
releases page instead of the zip:

```
sudo apt install ./neewer-bridge_*_amd64.deb
```

That installs the binary, a systemd service that starts the bridge at boot,
and the config at `/etc/neewer-bridge/config.toml`. The config is created from
the example on the first install, and upgrades never touch it. Then:

```
sudo neewer-bridge add                  # add your lights (or use the web page)
sudo systemctl restart neewer-bridge    # apply them (the web page does this itself)
systemctl status neewer-bridge          # how many lights are connected
journalctl -u neewer-bridge -f          # the log
```

The installed `neewer-bridge` always uses `/etc/neewer-bridge/config.toml`,
whatever directory you run it from, so it sees the same config as the
service. Stop the service before using `test` or `ota` on a light it is
driving. If the adapter isn't there yet at boot (a USB dongle that shows up
late), the service waits for it. A broken config stops the service instead of
restarting it over and over; `journalctl -u neewer-bridge` says what's wrong.
To upgrade, install the newer `.deb` the same way. `apt remove` keeps your
config, `apt purge` deletes it.

The package also sets `ControllerMode = le` in `/etc/bluetooth/main.conf`,
which turns classic Bluetooth off (the lights are Bluetooth LE only, and the
classic side has wedged scanning on cheap adapters). Classic devices such as
headphones won't work on that adapter while it's set. Removing the package
takes the line out again, and a `ControllerMode` you set yourself is left
alone. If you want classic Bluetooth back, delete the line and run
`sudo systemctl restart bluetooth`; upgrades won't put it back.

If your dongle has a Realtek RTL8761B in it (TP-Link UB500 and many others),
the package also stops it from changing radio channels every three seconds,
which used to drop lights with a weak signal. Plug the dongle in again or
reboot once for that to take effect. It's one small file,
`/lib/firmware/updates/rtl_bt/rtl8761bu_config.bin`: delete it to undo it, or
remove the package.

## Web page

Open `http://<this machine>:8092` in a browser. It shows every light: whether
it's connected, its signal, its last 24 hours, and the colour it's being sent.
You can add, rename, re-patch and remove lights, blink one to find it, make it
reconnect, and reset Bluetooth. It doesn't control the lights; that's what DMX
is for.

It can also update a light: open the light, choose Neewer's `.bin` file under
`firmware`, and hold `update`. That takes a few minutes, ten with a weak signal,
and the light has to stay powered. If it breaks off, the light keeps its old
firmware. A file for another light is refused.

The page is open to anyone on your network. Set a `password` under `[web]` in
the config to change that, or `enabled = false` to turn the page off. The
password travels unencrypted, so don't put the page on the internet with only
that in front of it.

## Commands

Run `neewer-bridge <command> --help` for the flags on each.

| Command | What it does |
|---|---|
| `run` | The bridge itself. This is the default, so plain `neewer-bridge` works. |
| `scan` | List nearby lights (name, MAC, signal). |
| `add` | Add a light to the config. Interactive, or scriptable with `--mac`. |
| `lights` | Show configured lights and their DMX channel mapping. |
| `test <MAC>` | Connect one light and prove control: blink, set white, plus optional colour/mode/status probes. |
| `monitor` | Print incoming ArtNet without touching any lights. |
| `artnet-send` | Send test DMX values without needing a console. |
| `models` | List the built-in model catalog. |
| `adapters` | List Bluetooth adapters and their addresses. |
| `inspect <MAC>` | Dump a device's GATT services (for unknown lights). |
| `ota <MAC>` | Flash Neewer firmware to a light. `--check` dry-runs, `--confirm` writes. Refuses a file for another light. Stop the bridge first, or use the web page. |

`-v` turns on debug logging (shows every BLE write as hex), `-vv` adds the
Bluetooth wire logs. `--config PATH` points at a different config file; by
default the bridge uses `config.toml` next to the binary if there is one,
otherwise the one in the current directory (the `.deb`'s binary always uses
`/etc/neewer-bridge/config.toml`).

## Configuration

The bridge reads `config.toml`. The zip ships `config.example.toml` — a
commented template covering every field — which `add` copies for you on first
use, or you can copy it yourself:

```
cp config.example.toml config.toml       # Linux
copy config.example.toml config.toml     # Windows
```

Your `config.toml` is never part of a release, so unzipping a new version over
an existing install leaves your settings alone. `add` writes light entries for
you, so you rarely need to touch this by hand. The short version:

```toml
[artnet]
bind_ip = "0.0.0.0"
port    = 6454

[ble]
adapter  = "default"    # or a position ("0"), an id ("hci1"), an address, or part of the name
flush_hz = 15           # max BLE updates per light per second
refresh_secs = 5        # resend unchanged colours every 5 s in case a light missed one; 0 = off
stale_link_recovery = "auto"   # Linux: how far the bridge may go to reset the Bluetooth stack (see the example config)

[failsafe]              # what to do when ArtNet for a universe stops arriving
mode         = "hold"   # hold | blackout | poweroff
timeout_secs = 0        # 0 = hold the last state forever

[web]                   # the web page
enabled  = true
port     = 8092
password = ""           # empty = none

[logging]
level   = "info"
console = true
# file  = "neewer-bridge.log"   # optional rotating log file

[[lights]]
mac      = "AA:BB:CC:DD:EE:FF"
name     = "Key light"
profile  = "rgb"        # channel layout, see below
universe = 0
address  = 1            # 1-based DMX start channel
```

A broken config is a hard error; the bridge never silently falls back to
defaults. That includes a key it doesn't recognise — a typo like `flush_hzz`
is refused, naming the bad key and the valid ones, rather than quietly running
on the default, and settings that would silently do nothing (a zero rotation
size, or `console = false` with no log `file`, which would hide even fatal
errors) are refused the same way. The startup log prints the absolute path of
the config it loaded.

## DMX profiles

The profile sets a light's channel layout. `add` picks a sensible one for the
model; change it in the config if you want something else.

| Profile | Ch | Layout |
|---|---|---|
| `cct`      | 2  | Dimmer, CCT |
| `cct_gm`   | 3  | Dimmer, CCT, green/magenta |
| `hsi`      | 3  | Dimmer, Hue, Saturation |
| `rgb`      | 3  | Red, Green, Blue |
| `rgbcw`    | 5  | Red, Green, Blue, Cool White, Warm White |
| `full`     | 5  | Dimmer, Mode (CCT/HSI), CCT/Hue, GM/Sat |
| `advanced` | 10 | Mode-select, Dimmer, then 8 mode-specific channels |
| `pixel`    | 20 | Dimmer, Effect, Speed, Direction, then 8 pairs of Hue+Sat |

`rgb` is the easiest way to get colour: three plain R/G/B channels, converted
to the light's HSI mode internally, so it works on every colour model. In
openHAB that's a single 3-channel DMX `color` thing per light, no rules needed.

`rgbcw` passes all five channels straight through to the light's native RGBCW
mode, one channel per LED bank (needs a model that has one, like the TL120C).
It lines up with openHAB's `color` (3ch) + `tunablewhite` (2ch) things patched
back to back.

`advanced` exposes every built-in mode through one mode-select channel (ch1),
with ch2 as dimmer and ch3 onward reinterpreted per mode:

| ch1 | Mode | Channels |
|---|---|---|
| 0–31 | CCT | ch3 CCT, ch4 GM |
| 32–63 | HSI | ch3 Hue, ch4 Sat |
| 64–95 | FX | ch3 effect 1–18, ch4 speed, ch5–9 effect params |
| 128–159 | RGBCW | ch3–7 R, G, B, CW, WW |
| 192–231 | XY | ch3 X, ch4 Y |

The 18 FX effects: Lightning, Paparazzi, Defective bulb, Explosion, Welding,
CCT-flash, HUE-flash, CCT-pulse, HUE-pulse, Cop-Car, Candlelight, HUE-loop,
CCT-loop, INT-loop, TV-screen, Fireworks, Party, Music.

`pixel` (TL-series tubes) splits the tube into 8 segments and drives one of 5
animated effects across them, selected on ch2: ColorReplacement (0–51),
SingleColorMoving (52–102), TwoColorMoving (103–153), ThreeColorMoving
(154–204), Fire (205–255). For the moving/fire effects, segment 1 is the
background colour. The effects always animate; there is no truly static
per-segment mode over BLE.

Not every model supports every mode (XY, RGBCW, and pixel in particular vary).
The catalog knows what each model can do (`neewer-bridge models`); a mode the
light doesn't have is simply ignored.

## Multiple DMX sources

The bridge can listen on several ports/IPs at once and merge the streams per
channel, like a hardware DMX merger. Typical setup: openHAB drives the everyday
state on the standard port while a console overrides on a second one.

```toml
[artnet]
merge = "ltp"            # ltp | htp | lowest
merge_timeout_secs = 10  # silent source drops out of the merge; 0 = never

[[artnet.inputs]]        # each block adds another listener
name = "console"
port = 6455
```

`htp` takes the highest value per channel, `lowest` the lowest. `ltp` (the
default) gives each channel to whichever source changed it most recently.
That's last-*changed*, not last-received, so a source re-streaming the same
values never steals a channel back from one that actually changed it. When a
source goes silent its channels fall back to the remaining sources.
`neewer-bridge monitor` prints each input's packets plus the merged result,
which is the easiest way to check a merge setup.

Give every source its own input block. Merging works per *input*, not per
sender, so two sources pointed at the same port share one lane and the merge
can no longer tell them apart. The bridge warns if it spots this, but the fix
is a separate `[[artnet.inputs]]` entry (its own port, or its own `bind_ip`)
for each source.

## Troubleshooting

- **Everything is white and colour changes only the brightness.** The lights
  are on the wrong profile, usually because the bridge loaded a different
  config than you think: it prefers `config.toml` next to the binary over the
  one in your working directory. Run `neewer-bridge lights` to see which
  profile each light actually loaded, and check the `loaded config` line in the
  startup log.
- **The web page doesn't open.** Check the log for `the web page is at`, which
  has the address. If another program has the port, the log says so; pick
  another `port` under `[web]`. A firewall on the machine has to let it through.
- **The web page opens but says to use the IP address.** Without a password the
  page only answers to an IP address or a local name (`something.local`, `.lan`,
  a bare name). Set a password to reach it under a real domain name.
- **A light never connects and the log says nothing about it.** Check for a
  `still not discovered` warning — that means the bridge has never seen the
  light advertise at all, so it is powered off, out of range, or the `mac` in
  the config is wrong.
- **`scan` finds nothing, or only phones.** A Neewer light stops advertising
  while the phone app is connected to it. Close the app, put the light in
  Bluetooth mode, retry.
- **`scan` doesn't show a light you know is on.** Already-configured lights
  are hidden; use `scan --all` to see everything.
- **A light stopped responding and is stuck on its last colour.** Almost
  always a weak Bluetooth link. Move the light or the adapter closer and it
  reconnects on its own; RSSI is logged per light so you can spot a marginal
  placement. If it stays dead even right next to the adapter, power-cycle it.
- **A light is stuck in an FX effect.** Effects latch. Power-cycle it, or run
  `neewer-bridge test <MAC>`, which resets it to white.
- **One light never responds while the others do.** Its channels are probably
  past the end of what your console sends — a light at channel 26 needs a source
  sending at least 28 channels. The log warns when this happens, naming the
  light and its channel range; `neewer-bridge lights` shows where each one sits.
- **ArtNet isn't arriving.** Check the source targets this host's IP and the
  right universe. `neewer-bridge monitor` shows what's actually being received.
- **Every light dropped for a few seconds and the log mentions a reset.** On
  Linux, Bluetooth can get stuck in ways only a reset clears: the adapter stops
  passing data or hearing anything, scans stop working, bluetoothd stops
  answering, or BlueZ still calls a light connected that is long gone. The bridge
  notices, logs what it found, and power-cycles the adapter, then restarts
  bluetoothd if that wasn't enough. Resets are rationed, so one bad light can't
  keep dropping the others. How far it may go is `stale_link_recovery` in the
  config. By hand: `sudo systemctl restart bluetooth`.
- **One light won't reconnect while the others are fine.** If the log says it's
  not advertising, it's off, flat or out of range, and nothing is reset for it.
  If it is advertising but hasn't been able to connect for 20 minutes, the
  adapter gets a reset, and another one two hours later if that didn't help.
- **The log says the Bluetooth adapter disappeared.** It was unplugged, or the
  kernel reset it, which can bring it back under a new name (`hci0` becomes
  `hci1`). The bridge recognizes it by its address and carries on when it's back.
- **The log says no adapter matches.** `[ble] adapter` names one that isn't
  there, and the bridge won't use another instead. The service waits for it;
  started by hand, the bridge stops. `neewer-bridge adapters` lists what there
  is.

## Building from source

Needs the [Rust toolchain](https://rustup.rs), 1.88 or newer. On Linux, also
`libdbus-1-dev` and `pkg-config`. On Windows, the MSVC build tools.

```sh
git clone https://github.com/Fohdeesha/Neewer-Bridge.git
cd Neewer-Bridge
cargo build --release
# binary at target/release/neewer-bridge
```

## License

MIT — see [LICENSE](LICENSE).
