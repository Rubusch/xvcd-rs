[![License: MIT](https://shields.io)](https://opensource.org/licenses/MIT)

# xvcd-rs - Xilinx Virtual Cable (XVC) daemon

`xvcd-rs` serves a JTAG chain that is wired to a local FTDI MPSSE adapter over TCP,
using the Xilinx Virtual Cable protocol. Vivado, `xsdb` or any other XVC client can
then drive that chain as if the cable were plugged into its own host:

```
+--------+   USB    +-----------+   JTAG   +------+
| host    <-------->  FTDI MPSSE <-------->  DUT   |
| xvcd-rs |  TCP/XVC |  adapter   |          |      |
+---------+          +------------+          +------+
```

Inspired by the idea of <https://github.com/tmbinc/xvcd>, `xvcd-rs` is my
implementation approach. I needed it on a Raspberry Pi 4 for remote JTAG debugging
and register access over a USB-connected FTDI/JTAG adapter. In contrast to the
original `xvcd` it defaults to the adapter's hardware **MPSSE** engine (fast,
timing-exact) and only offers slow bitbanging as a fallback.

XVC itself needs only three verbs: `getinfo`, `settck` and `shift` - while
`hw_server` implements the full TCF (Target Communication Framework) as a
proprietary binary. Register read/write, bitstream download, ILA debug core
interaction, etc. work fine; what does not work are the operations AMD reserves
for a direct `hw_server` connection, e.g. burning eFUSES.

**Pure Rust.** The FTDI access goes through [`ftdi-nusb`]/[`nusb`], so there is no
C library to port or build alongside (no `libftdi`, no D2XX driver), no `bindgen`,
and nothing to cross-compile except a linker for the target. On the JTAG host you
need only the resulting binary - no C toolchain, no vendor driver package.

[`ftdi-nusb`]: https://crates.io/crates/ftdi-nusb
[`nusb`]: https://crates.io/crates/nusb

## Hardware setup

Supported adapters (VID `0x0403`):

| Adapter             | PID      | Notes                                                       |
|---------------------|----------|-------------------------------------------------------------|
| FT2232H (`0x6010`)  | `6010`   | default; JTAG on interface A (lower pins), `ACBUS` on high byte |
| FT4232H (`0x6011`)  | `6011`   | pass `--pid 6011`; four ports, JTAG mux often on another port  |

Use **MPSSE mode** (the default, `--mode mpsse`). It generates the TCK/TMS/TDI/TDO
timing in hardware, which is both faster and dramatically more stable than
`--mode bitbang`; only fall back to bitbanging if the adapter cannot do MPSSE.

Some carrier boards multiplex the FTDI JTAG signals with other functions, so a
select line must be driven *before* the JTAG chain becomes alive. Use
`--init-gpio` (low byte, e.g. `BDBUS5` on channel B) or `--init-gpio-high` (high
byte `ACBUS`, FT2232 only, addressed with the JTAG channel index):

```
# FT4232H: select JTAG mode via BDBUS5 (output, high) on channel B
$ sudo xvcd-rs --pid 6011 --init-gpio 1:0x20:0x20

# FT2232H: select JTAG mode via ACBUS5 (output, high) while JTAG runs on port A
$ sudo xvcd-rs --init-gpio-high 0:0x20:0x60
```

`value`/`direction` are hex (optional `0x` prefix); set only the direction bits of
the select line(s) so unrelated pins stay untouched. Both options are repeatable.

## Build

Everything builds inside the container defined in `docker/` (rustup with the
aarch64 target, the cross linker, dpkg-dev/debhelper); the top-level
`Makefile` wraps it and is the entry point:

```
$ make test     # native unit tests (cargo test --release --locked)
$ make build    # release build for aarch64 (Raspberry Pi targets)
$ make deb      # Debian package (see below)
$ make check    # crates.io readiness (cargo publish --dry-run)
$ make clean    # remove xvcd-rs/target/
```

The same cargo commands work natively if you have the toolchain (this is
also what `cargo install xvcd-rs` would do). The crate lives in `./xvcd-rs`,
so run them from there:

```
$ cd xvcd-rs
$ cargo build --release
$ ./target/release/xvcd-rs --help
```

Cross-building for a Raspberry Pi (64-bit, `aarch64-unknown-linux-gnu`). The crate
itself brings no C code; a cross build only needs a linker for the target:

```
$ sudo apt install -y gcc-aarch64-linux-gnu
$ rustup target add aarch64-unknown-linux-gnu
```

The crate's `.cargo/config.toml` pins that linker:

```toml
[target.aarch64-unknown-linux-gnu]
linker = "aarch64-linux-gnu-gcc"
```

```
$ cargo build --target aarch64-unknown-linux-gnu --release
```

Find the binary at `./target/aarch64-unknown-linux-gnu/release/xvcd-rs`.

The `make` targets delegate to two scripts, usable directly as well (they
take a different checkout via `SRC=...`):

```
$ ./docker/build.sh                              # default: release aarch64 build
$ ./docker/build.sh cargo test --release --locked
$ ./docker/build-deb.sh                          # see below
```

### Publishing

The publishable crate is exactly the `./xvcd-rs` directory, so `debian/`,
`docker/`, `systemd/` and `docs/` are never part of a release; the root README
travels along as the crate's readme. `make check` (a `cargo publish --dry-run`)
verifies readiness without uploading.

## Debian package

The repository carries a `debian/` directory, so a package (binary plus systemd
unit) can be built directly from it. The easiest route is the container build
script - no build dependencies on the host beyond docker:

```
$ make deb                             # same as ./docker/build-deb.sh
$ ./docker/build-deb.sh                # arm64 (Raspberry Pi OS 64-bit), -> ../xvcd-rs-deb/
$ ./docker/build-deb.sh amd64
$ sudo dpkg -i ../xvcd-rs-deb/xvcd-rs_0.1.0-2_arm64.deb
```

Or natively on any Debian build host:

```
$ dpkg-buildpackage -us -uc -b
```

The package installs

* `/usr/bin/xvcd-rs` - the daemon,
* `/lib/systemd/system/xvcd-rs.service` - a generic unit (FT2232H, port 2542, MPSSE
  channel A),
* documentation.

`dh_auto_test` runs the unit tests; on a cross build the tests are skipped because
the target binaries are not runnable on the build host.

### Service: started, but not enabled

Installing the package **starts** `xvcd-rs` and deliberately does **not enable**
it:

```
$ systemctl status xvcd-rs        # active (running)
$ systemctl is-enabled xvcd-rs    # disabled
```

An XVC daemon holds the JTAG adapter exclusively, so silently coming back after a
host reboot can block the next user of that board and change a rig's state
unexpectedly - a JTAG host in particular should come up in a known, inert state.
Making it persistent is an explicit operator decision:

```
$ sudo systemctl enable --now xvcd-rs      # start at boot from now on
$ sudo systemctl disable xvcd-rs           # back to manual start
```

Two reboot situations are worth separating:

* **The JTAG host reboots.** The adapter is gone anyway, so the daemon being
  stopped after boot is the expected and desired result. Start it when the next
  debug session is set up.
* **The DUT is power-cycled.** Keep the daemon running: an XVC client simply
  reconnects. Restart the service only if the mux/select line has to be driven
  again (that is what `--init-gpio*` does at startup) or after the adapter has
  been unplugged: `sudo systemctl restart xvcd-rs`.

### Board-specific arguments

Do not edit the packaged unit. Put the adapter and mux arguments into a drop-in so
package upgrades never touch them:

```
$ sudo systemctl edit xvcd-rs

  [Service]
  ExecStart=
  ExecStart=/usr/bin/xvcd-rs --pid 6011 --port 2542 --mode mpsse --channel 0 --init-gpio 1:0x20:0x20

$ sudo systemctl restart xvcd-rs
```

The unit runs as root (it opens `/dev/bus/usb` directly) with `Nice=-19`, since
bit-banged and MPSSE transfers are timing sensitive. To run unprivileged instead:
add `User=`/`Group=` and a udev rule for `0403:6010`/`0403:6011`, use a port above
1024, and reset `Nice=` (a negative nice value needs `CAP_SYS_NICE`).

### Manual start

The daemon releases the kernel FTDI drivers when they are in the way, but unloading
them first avoids surprises:

```
$ sudo rmmod ftdi_sio
$ sudo rmmod usbserial
$ sudo xvcd-rs
```

```
$ sudo xvcd-rs --help
Xilinx Virtual Cable Daemon in Rust

Usage: xvcd-rs [OPTIONS]

Options:
  -P, --port <PORT>                     [default: 2542]
  -v, --vid <VID>                       [default: 0403]
  -p, --pid <PID>                       [default: 6010]
  -m, --mode <MODE>                     [default: mpsse] [possible values: bitbang, mpsse]
  -c, --channel <CHANNEL>               Hardware channel port selection index (0 = Channel A, 1 = Channel B, etc.) [default: 0]
      --init-gpio <IFACE:VAL:DIR>       Drive the low byte of an FTDI MPSSE port at startup (hex, IFACE:VAL:DIR, repeatable)
      --init-gpio-high <IFACE:VAL:DIR>  Drive the high byte (ACBUS, FT2232 only) of an FTDI MPSSE port at startup (repeatable)
  -h, --help                            Print help
  -V, --version                         Print version
```

## Client connection

XVC clients connect over TCP. For the AMD tools this goes through the local
`hw_server`, which dials out to the XVC URL:

```
% hw_server &          # 2026.x: the TCF agent; Vivado reaches it on port 3121
```

```tcl
open_hw_manager
connect_hw_server -url localhost:3121
open_hw_target -xvc_url <daemon-host>:2542
get_hw_devices
```

A Zynq / ZynqMP chain then shows the expected devices, e.g. `xczu7_0` plus the ARM
DAP once the processing system has booted (a freshly powered ZynqMP without a
running PS shows the device config TAP first).

Protocol notes: `getinfo` advertises `xvcServer_v1.0` with a 2048 bit shift
maximum; `hw_server` is known to send larger DR shifts anyway (verified working),
and its `settck` request is clamped to a sane minimum period.

## Troubleshooting

### issue: `DR shift through all zeroes`
e.g. in xsdb after connecting...
```
tcfchan#0
xsdb% tar
  1  whole scan chain (DR shift through all zeroes)
```

**fix**: Is the device powered? An IDCODE of `FF FF FF FF` means exactly this: the
chain is not driven - either the DUT is unpowered or a JTAG multiplexer on the
carrier is not selecting the adapter (see `--init-gpio*`).

### issue: `device configuration unstable`
Started in _bitbang_ mode, then
```
tcfchan#0
xsdb% tar
  1  whole scan chain (device configuration unstable)
```

**fix**: Use _mpsse_ mode, which is more stable and faster anyway. Unsure, I've seen
this from time to time, related to the toolchain / library setup. I could run a
version compiled on the one Rust setup pretty stable and never saw that, where
another Rust setup was not able to compile it to get _bitbang_ mode stable. I
dumped a `cargo tree` of the working setup under ./docs.

### issue: `could not get device`
When starting `xvcd-rs`, it stops right away with something like could not get
device.

**fix**: Do you pass the correct VID and PID for the device? Is the device around
and enumerated? Check with `lsusb`; you should see the FTDI along with the `VID:PID`
in use, pass them as CLI args and try again. If the kernel driver holds the
interface, see "Manual start" above. With the systemd service, `Restart=on-failure`
retries every 2 s - watch `journalctl -u xvcd-rs -f` while plugging the adapter in.

### issue: the port is already in use
Only one process can serve one TCP port, and only one process can hold the adapter.

```
$ ss -ltn | grep 2542
$ journalctl -u xvcd-rs -n 20
```

**fix**: stop the other daemon (often a leftover manual `xvcd-rs &` from an
earlier session), or move the service with a `--port` in the drop-in.
