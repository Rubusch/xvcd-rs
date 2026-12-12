---
name: xvcd-rs
description: Build, debug and extend xvcd-rs, the Rust Xilinx Virtual Cable (XVC)
  daemon for FTDI MPSSE/bitbang JTAG adapters. Covers the XVC wire protocol, MPSSE
  encoding, ftdi-nusb usage, GPIO mux init options, Debian packaging and the
  systemd install policy, plus the build/test loop.
---

# xvcd-rs

XVC daemon in Rust: TCP server speaking the Xilinx Virtual Cable protocol
(`getinfo`, `settck`, `shift`) on top of an FTDI MPSSE JTAG adapter
(FT2232H PID `0x6010`, FT4232H PID `0x6011`, VID `0x0403`). Pure Rust: the
USB/JTAG side is `ftdi-nusb` + `nusb`, so there is no C library to build or
cross-compile (only a linker for the target).

Repository layout: crate in `./xvcd-rs`, packaging in `./debian`, the canonical
unit in `./systemd/xvcd-rs.service`.

## Build & test loop

- Native unit tests: `cargo test` (x86 host). All tests must pass before
  anything is flashed to a target.
- Cross release build (aarch64, e.g. Raspberry Pi OS targets):
  `cargo build --target aarch64-unknown-linux-gnu --release`
  with `gcc-aarch64-linux-gnu` and `.cargo/config.toml` linker set
  (see README). Or use the shipped container: `./docker/build.sh` (default:
  release aarch64) or `./docker/build.sh cargo test --release` (native tests);
  image `xvcd-rs-build`, cargo caches in `xvcd-rs-cargo-*` docker volumes.
- The daemon needs raw USB access: user in `plugdev` (udev) or root; it
  detaches `ftdi_sio`/`usbserial` itself, but `rmmod` of stale bindings
  helps when the port is busy.

## Debian packaging (`debian/`)

- Native: `dpkg-buildpackage -us -uc -b`. Cross: add `-aarm64` (or
  `armhf`, ...). `debian/rules` maps `DEB_HOST_ARCH` to a Rust target triple
  (Debian's GNU type is not a triple) and passes `--target` to cargo; a cross
  build skips `cargo test` (target binaries are not runnable) and writes a
  stubbed `shlibs:Depends=` because `dpkg-shlibdeps` has no target arch
  database - the runtime libraries are then named explicitly in `control`.
- Use `-d` when cargo/rustc come from rustup rather than Debian packages.
- `dpkg-buildpackage` writes its artifacts to the *parent* of the source dir
  and finishes with `dh_clean`; build from a copy and collect artifacts
  outside the checkout so nothing of a package build is ever committed.
  `./docker/build-deb.sh [ARCH]` (default arm64, artifacts to
  `../xvcd-rs-deb/`, override with `SRC=`/`OUT=`) does exactly this in the
  build container.
- The unit has exactly one source of truth: `systemd/xvcd-rs.service`.
  `override_dh_installsystemd` copies it to `debian/xvcd-rs.service` and calls
  `dh_installsystemd --no-enable`. Do not keep a second copy under `debian/`.
- `cargo package`/`publish --dry-run` work (`readme = "../README.md"` is
  packaged as `README.md`). Never publish to crates.io unless asked.

## Service policy: installed running, never enabled

The package **starts** `xvcd-rs` but does **not enable** it: an XVC daemon
holds the adapter exclusively, so it must not silently return after a host
reboot. Enabling is an explicit operator decision.

- `dh_installsystemd --no-enable` alone leaves the daemon *stopped*: the
  generated `deb-systemd-invoke` call refuses to start a unit that is not
  enabled ("... is a disabled or a static unit, not starting it."). Starting
  is done by `debian/postinst` after the `#DEBHELPER#` marker, with
  `systemctl start xvcd-rs.service || true` so a missing or busy adapter
  never fails the installation.
- Board arguments (adapter PID, channel, mux GPIO init) go in a drop-in
  `/etc/systemd/system/xvcd-rs.service.d/override.conf` with `ExecStart=`
  followed by the real command line. Write the drop-in **before**
  `dpkg -i`, so the start performed by the package already uses it.
- Reboot semantics: a *JTAG host* reboot leaving the daemon stopped is
  correct. A *DUT* power cycle is not a reason to restart the daemon (clients
  just reconnect); restart it only to re-assert `--init-gpio*` or after the
  adapter was unplugged.

## XVC wire protocol (verified against hw_server/Vivado)

- Handshake: client connects, sends `getinfo:`; reply exactly
  `xvcServer_v1.0:<maxshift>\n` (we advertise 2048). All lengths in the
  replies are the decimal bit count.
- `shift:<len_bits>`: payload is `<len/8 bytes TMS vector>` immediately
  followed by `<len/8 bytes TDI>`; TMS is the *first* buffer. Both must be
  consumed; respond with the TDO bytes.
- `settck:<u32LE period_ps>`: set the clock period in picoseconds. Clamp
  to a sane minimum (we floor at 33 ns); hw_server may ask for values far
  faster than the adapter can deliver (it sends 100 ps).
- Clients may send DR shifts longer than the advertised `maxshift`
  (observed >8000 bits from hw_server despite 2048) - handle them.
- A final `shift` with a zero-length or unsupported verb should close the
  connection cleanly (clients treat disconnect as end-of-session).

## JTAG/chain facts used by tests

- `0xFF FF FF FF` TDO during IDCODE scan means an unpowered or
  mux-disabled chain (MISO stuck high); a dead chain must be visibly
  different from a valid IDCODE.
- Zynq-7: single static PL TAP. ZynqMP: chain head is the device config
  TAP when freshly powered without PS boot; after PS boot the head becomes
  the ARM DAP (`0x5BA00477`) followed by the PL TAP.
- IDCODE decode: `rev=(id>>27)&0xF`, `part=(id>>11)&0xFFFF`,
  `mfr=(id>>1)&0x7FF` (Xilinx `0x049`, config TAPs report `0x093`).

## MPSSE encoding notes (mode mpsse)

- Prefer mpsse in every deployment; bitbang is a fallback and produces
  unstable chains ("device configuration unstable").
- Per-bit clocking with TMS: command `0x6B`, one bit per transfer byte,
  byte value `(tdi<<7)|tms` (TDI is bit 7, TMS is bit 0 of the command
  byte; the pin-level JTAG signals are the port's low-byte MPSSE pins).
- Multi-byte runs inside a shift use the byte-oriented MPSSE command
  (`0x39`); keep bit- and byte-path boundaries consistent with the TMS
  vector so the final capture bit still clocks TDO in.
- `--channel N` selects the FTDI port used for the MPSSE JTAG session.

## GPIO mux init (`--init-gpio`, `--init-gpio-high`)

Some boards route JTAG through a GPIO multiplexer that must be selected at
daemon startup, before the first shift:

- `--init-gpio <iface>:<val>:<dir>`: low byte (xDBUS) of MPSSE port
  `iface` (0=A, 1=B). Example `1:0x20:0x20` = drive BDBUS5 high as output
  (FT4232H JTAG mux select on port B).
- `--init-gpio-high <iface>:<val>:<dir>`: high byte (xACBUS) of port
  `iface`; on FT2232 the ACBUS belongs to port A, so while JTAG runs on
  channel 0 address it as `0:...`. Example `0:0x20:0x60` = ACBUS5 output
  high, ACBUS5+6 direction bits only, leaving other pins untouched.
- Values parse as hex with optional `0x` prefix; `--pid`/`--vid` are hex
  too (default pid `6010`).

## ftdi-nusb port pattern (0.3.x)

- The backend keeps a `blocking::FtdiDevice` in its struct; MPSSE session
  ops go through `ctx.session(dev.as_async_mut())?`.
- Async MPSSE calls are driven with `futures_lite::future::block_on`
  inside `tokio::task::spawn_blocking` - never hold the tokio runtime for
  the blocking USB transfer, and never `.await` the session inside a
  runtime worker that also serves the TCP side.
- Raw bulk transfers (bitbang mode) bypass the session API and go straight
  to the nusb pipe.
- Watch `usb_reset()` port-index semantics across ftdi-nusb versions;
  re-check when bumping.

## Debugging on a live chain

1. Manual start with `RUST_LOG=info` (or `debug`), check it claims the
   right PID and channel. As a service: `journalctl -u xvcd-rs -f`
   (`Restart=on-failure`, 2 s retry, so plug-in events are visible).
2. Local smoke test with a small Python XVC client: `getinfo`, then an
   IDCODE scan (`1` × 5 TMS, 32-clock DR, 5 × `0`) - expect a plausible
   IDCODE, not `FF FF FF FF` or `00 00 00 00`.
3. Repeat the IDCODE read at several clock rates (100 kHz … 5 MHz) and
   check determinism before trusting a run.
4. End-to-end with real tools: start the AMD `hw_server`, then
   `open_hw_manager` / `connect_hw_server -url localhost:3121` /
   `open_hw_target -xvc_url <host>:2542` and check `get_hw_devices`.
5. `DR shift through all zeroes` from the client: DUT unpowered.
   `device configuration unstable`: bitbang mode artifacts - use mpsse.
