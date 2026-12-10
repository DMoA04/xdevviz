# xdevviz

A small native OpenXR overlay for Linux and [Monado](https://monado.freedesktop.org/)
that draws your tracked devices (controllers, Lighthouse/SlimeVR trackers, ...)
in 3D, similar to SteamVR's dashboard device view. It is meant to be used
together with [WayVR](https://github.com/wayvr-org/wayvr): by default the
devices only appear while WayVR's overlay is open.

It ships two binaries:

* **`xdevviz`**: the overlay. One shape per device with an X/Y/Z axis gizmo,
  greyed out while not tracked, hidden when lost. Optionally draws Valve
  Index controllers and Vive/Tundra trackers with their real 3D models.
* **`xdevviz-probe`**: a small diagnostics tool, see
  [Troubleshooting](#troubleshooting-a-device-doesnt-show-up).

> [!NOTE]
> **This project is vibecoded.** Nearly all of the code was written by an AI
> assistant (Claude), directed and tested on real hardware by me. I'm not a
> Rust programmer: I know a little Java and Python, some of the theory, and
> whether things work in the headset or not. Design decisions were checked
> against Monado's, WayVR's and the crates' actual source, and everything
> here has been tested in VR, but expect the code to read like it was written
> by an AI. Issues and corrections from people who know Rust, Vulkan or
> OpenXR better are very welcome.
>
> See also [vr-tracker-overlay](https://git.insberr.com/insberr/vr-tracker-overlay),
> an independent project that takes the same approach (Monado's
> `XR_MNDX_xdev_space` + `XR_EXTX_overlay`) with axis gizmos, device labels
> and a floor grid.

## Requirements

* Linux with **Monado** as the active OpenXR runtime. xdevviz uses two
  Monado-specific extensions, `XR_MNDX_xdev_space` and `XR_EXTX_overlay`,
  so it won't work on other runtimes (SteamVR, WiVRn's client side, ...).
* The Khronos OpenXR loader (`libopenxr_loader.so`) at run time. Building
  doesn't need it.
* A Vulkan 1.1 capable GPU driver.
* Rust 1.77 or newer.
* Optional: WayVR (for the "show with WayVR" behaviour, via `wayvrctl`),
  SteamVR files on disk (for `--models`).

## Build and install

```sh
# Arch: the `openxr` package is the loader. Other distros: libopenxr-loader / openxr-devel.
sudo pacman -S --needed rust openxr
cargo install --path . --locked     # -> ~/.cargo/bin/xdevviz and xdevviz-probe
```

Or just `cargo build --release` and run from `target/release/`.

Shaders are precompiled SPIR-V in `shaders/` (committed), so building needs
no shader compiler. After editing a shader, run `shaders/compile.sh`
(needs `glslc`, from `shaderc`).

## Usage

Start Monado first (e.g. with [Envision](https://gitlab.com/gabmus/envision)
or `monado-service`), then:

```sh
xdevviz                 # devices, shown while WayVR's overlay is open
xdevviz --always        # devices all the time (no WayVR needed)
xdevviz --placement 4   # draw below WayVR, so its panels cover the devices
xdevviz --models        # Knuckles as 3D models (see below)
```

| Option | Effect |
|---|---|
| `--always` | Show devices all the time, not only while WayVR is open |
| `--wayvrctl PATH` | The `wayvrctl` to ask whether WayVR is open. Default: PATH, then `~/.cargo/bin`, then `~/.local/bin` |
| `--placement N` | Overlay z-order. WayVR uses 5; the default 6 draws above it, so devices are always visible |
| `--no-controllers`, `--no-trackers` | Hide a device class |
| `--only TEXT` / `--exclude TEXT` | Filter by name or serial (case insensitive, repeatable), e.g. `--exclude FOOT` |
| `--scale F` | Size multiplier for shapes and gizmos |
| `--no-gizmo` | No axis gizmos |
| `--models`, `--model-dir DIR` | 3D models instead of boxes |
| `--local` | Use the LOCAL reference space even if STAGE exists |
| `--tint`, `--self-test` | Debug aids, see `--help` |

### What you see

Controllers are light-blue boxes along the grip, trackers are flat purple
pucks, each with a red/green/blue X/Y/Z gizmo while tracked. An untracked
device turns grey and see-through, and disappears after 10 s, or as soon as
it is more than 2.5 m from your head (Lighthouse controllers sometimes claim
to be tracked while drifting away). The headset itself is skipped.

### Placement and WayVR's skybox

By default xdevviz draws above WayVR (placement 6), so the devices are
always visible, at the cost of covering WayVR's panels where they overlap.
`--placement 4` draws below WayVR instead, but if WayVR's skybox is enabled
and no game is running, the skybox then hides the devices completely.

### 3D models (`--models`, bring your own)

`--models` draws devices with their real 3D models instead of boxes:

| Device | Model | Shipped by |
|---|---|---|
| Valve Index controllers (Knuckles) | `valve_controller_knu_1_0_left/right` | SteamVR (`drivers/indexcontroller`) |
| HTC Vive Tracker 1.0 / 2.0 | `vr_tracker_vive_1_0` | SteamVR (`drivers/htc`) |
| HTC Vive Tracker 3.0 | `vr_tracker_vive_3_0` | SteamVR (`drivers/htc`) |
| Tundra Tracker | `tundra_tracker` | Tundra Labs' SteamVR driver |

**No models ship with xdevviz:** they are other companies' assets, so they
are read at runtime from your own SteamVR install (`$STEAMVR_PATH`, or
Steam's default library under `~/.local/share/Steam` or `~/.steam/steam`).
Other devices, such as SlimeVR trackers, stay boxes. Vive and Tundra tracker
support is untested on real trackers so far: reports are welcome.

To use your own models, put them in a folder laid out like SteamVR's,
`<dir>/<name>/<name>.obj` (with its `.mtl` and diffuse PNG), and point
`--model-dir <dir>` at it, or use `~/.local/share/xdevviz/models`. Both are
searched before SteamVR, under the model names in the table above. An
optional `<name>.json` with a SteamVR-style `components.grip` entry says
where the grip sits in the model (Monado's controller pose is the grip);
without it, the model's origin is taken as the grip. A device whose model
is missing or broken keeps its box, with a message saying why. A `models/`
folder in the repo is gitignored, so models can't be committed by accident.

### Start automatically with Envision

Envision runs plugins from `.desktop` files with `X-XR-Plugin=true`: it
runs their `X-XR-Plugin-Exec` command right after Monado starts and sends
SIGTERM when VR stops. Install the entry with an absolute path (Envision's
environment may not have `~/.cargo/bin` on `PATH`) and the flags you want:

```sh
sed -e "s|^X-XR-Plugin-Exec=.*|X-XR-Plugin-Exec=$HOME/.cargo/bin/xdevviz|" \
    -e "s|^Exec=.*|Exec=$HOME/.cargo/bin/xdevviz|" \
    packaging/xdevviz.desktop > ~/.local/share/applications/xdevviz.desktop
```

Then enable **xdevviz** on Envision's Plugins page. After a rebuild, run
`cargo install --path . --locked` again; the next VR start picks it up.

## Troubleshooting: a device doesn't show up

Run `xdevviz-probe --list-only`. It lists every device Monado knows, and
whether it can be drawn (`space=yes`). `space=no` means Monado has no pose
for that device, which xdevviz can't work around. Without `--list-only` it
prints live poses and tracking flags. It is safe to run next to a game.

## SlimeVR trackers

SlimeVR trackers can reach Monado in two ways, under different names:

* **Through `steamvr_lh`** (`LH_LOAD_SLIMEVR=1`), which loads SlimeVR's
  OpenVR driver. Every tracker is named `SlimeVR Virtual Tracker`, with the
  body part in the serial (`human://CHEST`, ...). Use the serial with
  `--only`/`--exclude`.
* **Through Monado's `solarxr` driver**, which connects to the SlimeVR
  server's `SlimeVRRpc` socket **when Monado starts**. It creates one
  `SolarXR IPC Connection` device (body tracking, can't be drawn) and one
  `SolarXR Tracker "<name>"` per tracker. `SOLARXR_RAW_TRACKERS=1` exposes the
  raw IMU trackers instead of SlimeVR's synthetic body-part ones.

Either way, start the SlimeVR server before Monado: Monado has no device
hotplug yet.

## How it works

* **`XR_MNDX_xdev_space`, not actions.** Action spaces need interaction
  profiles and bindings, and trackers generally have none. This Monado
  extension exposes Monado's internal device list directly: name, serial and
  an `XrSpace` per device. It isn't in the Khronos registry, so `openxr-sys`
  has no bindings; `src/xdev.rs` transcribes them from Monado's
  `XR_MNDX_xdev_space.h` and loads the functions with
  `xrGetInstanceProcAddr`.
* **`XR_EXTX_overlay`.** xdevviz runs as an overlay session next to the game
  and WayVR, submitting a transparent projection layer with premultiplied
  alpha. `--placement` is the overlay's z-order among overlay apps.
* **Vulkan via `XR_KHR_vulkan_enable2`** and `ash`, no engine. Boxes are one
  instanced draw of a unit cube; models are OBJ + PNG with a depth prepass so
  a faded model looks like one clean shell.
* **WayVR visibility** comes from one long-lived `wayvrctl batch` process
  polled on a background thread (`window-list --visible`), so no WayVR code is
  linked and a hung WayVR can't stall the frame loop.
* **STAGE, falling back to LOCAL.** STAGE is the room-fixed, floor-level
  frame of your tracking setup and survives recenters.

## Known limitations

* Monado only, Linux only.
* The device list is a startup snapshot: Monado's xdev list has no hotplug
  (its generation number is always 1). Devices that appear later need a
  Monado restart.
* Devices without a recognized pose input (`space=no`) can't be drawn.
* Models are only mapped for Index controllers and Vive/Tundra trackers;
  other devices stay boxes.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. Unless you explicitly state otherwise, any contribution you
intentionally submit for inclusion in this work, as defined in the Apache-2.0
license, is dual-licensed as above, without any additional terms or conditions.

`src/xdev.rs` transcribes struct layouts and constants from Monado's
`XR_MNDX_xdev_space.h` (Boost Software License 1.0). No WayVR (GPL-3.0) code is
included: only its approach (which structs it chains, which extensions it
enables) was studied.
