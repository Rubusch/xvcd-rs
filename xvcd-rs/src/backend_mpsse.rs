/// ==================================================================================
/// TECHNICAL DOCUMENTATION: XVC JTAG PROTOCOL TO FTDI MPSSE PIN MATRIX OVER USB
/// ==================================================================================
///
/// 1. PROTOCOL ARCHITECTURE & SYNCHRONIZATION
/// ----------------------------------------------------------------------------------
/// The Xilinx Virtual Cable (XVC) protocol operates over a raw TCP socket, packing
/// vectors into atomic payloads consisting of an ASCII command string, a 32-bit bit
/// length metadata header, and two consecutive LSB-first arrays: TMS and TDI.
///
/// To prevent packet fragmentation and cross-boundary misalignment, the network layer
/// leverages a lookahead sliding-window buffer. Slices are drained explicitly only when
/// the full payload boundary (`total_expected_packet_len`) is satisfied, guaranteeing
/// that raw bytes never map out of phase into hardware transmission channels.
///
/// 2. FTDI MPSSE HARDWARE CONSTRAINTS (SPI vs. JTAG AN_108 ARCHITECTURAL COMPLIANCE)
/// ----------------------------------------------------------------------------------
/// The FTDI MPSSE command processor (per official AN_108 specifications) differentiates
/// between standard multi-byte/bit synchronous data bursts (like SPI) and dynamic state
/// transitions required by the JTAG TAP controller state machine.
///
/// - HIGH-SPEED BYTE PATH (0x39): Used exclusively when the TMS stream slice remains
///   continuously low (0x00) across explicit byte boundaries. This executes high-density
///   payload data bursts (e.g., FPGA bitstreams) at frequencies up to 30 MHz.
///
/// - SPEC-VALIDATED TMS-PIN PATH (0x6B): When TMS contains active transitions moving
///   between TAP states, the engine drops into a precise bit-by-bit stream loop.
///   For AN_108 "Clock Data to/from TMS Pin" commands (0x6B and 0x6E), the internal
///   silicon architecture dictates a strict hardware pin matrix layout for single-bit
///   instruction parameters:
///
///      * Bit 0: Drives the physical TMS pin state on the wire.
///      * Bit 7: Drives the physical TDI pin state on the wire.
///      * Bits 1-6: Completely ignored by the internal command processor.
///
///   Mismatches (such as placing TDI into Bit 1 via `(tdi << 1) | tms`) force the hardware
///   to register TDI as dead-low (0x00) for all transitions. This causes the target board
///   to receive corrupted instructions, drop its state tracking locks, and float the TDO
///   pin continuously high—triggering "too many devices" scan loop crashes in `xsdb`.
///
/// 3. TIMING EDGES AND BIT-ALIGNMENT UNPACKING
/// ----------------------------------------------------------------------------------
/// - Clock-Edge Sampling: To eliminate clock-edge racing and signal timing violations,
///   the fallback path utilizes command 0x6B. This forces data out on the negative TCK
///   edge and samples TDO back on the positive TCK edge, keeping it perfectly in phase
///   with the fast byte path (0x39).
///
/// - Response Alignment: When a single-bit command is executed with a length parameter
///   of 0x00 (1 bit), the FTDI engine captures the state of the TDO line and automatically
///   packs that single isolated bit into Bit 7 (MSB) of the returned response byte, padding
///   the remaining bits (6 down to 0) with internal high markers.
///
///   The fallback logic intercepts each returned container byte sequentially, extracts the
///   valid bit from Bit 7 (`(rx_buf[i] >> 7) & 1`), and shifts it into the target network
///   array using an LSB-first packing format (`tdo_val << bit_idx`). This strips out the
///   internal hardware padding, maintains perfect alignment, and successfully maps the
///   nested AMD Xilinx Zynq UltraScale+ multi-core TAP topology back to the host debugger.
/// ==================================================================================
/// REFERENCES & CRITICAL DOCUMENT SECTIONS (FTDI AN_108):
/// ----------------------------------------------------------------------------------
/// * Section 3.3 (Clock Data Bytes In/Out Examples - Page 11):
///   Outlines multi-byte data clocking mechanics, confirming why the fast path (0x39)
///   requires length bytes (Length Low, Length High) followed directly by data payload.
///
/// * Section 3.5 (Clock Data Bits In/Out Examples - Page 14):
///   Explains execution behavior, sequencing rules, and turnarounds of bit-mode opcodes.
///
/// * Section 3.5.3 (Clock Data to/from TMS Pin - Page 15):
///   Explicitly defines command structures for 0x6B and 0x6E workflows. Verifies the
///   underlying hardware configuration constraint: "Bit 0 is the first bit clocked
///   out [TMS] ... Bit 7 is the TDI data bit."
///
/// * AMD Xilinx Virtual Cable (XVC) Protocol Description Software Guide
/// ==================================================================================

use crate::xvc_server::JtagController;
use ftdi_nusb::blocking::FtdiDevice;
use ftdi_nusb::mpsse::MpsseContext;
use ftdi_nusb::Interface;
use futures_lite::future::block_on;

const MPSSE_CHUNK_BITS: u32 = 1024;

/// One GPIO line programming step executed at startup
/// (`--init-gpio` / `--init-gpio-high`).
///
/// Some boards route a JTAG multiplexer or similar control signal to spare
/// FTDI GPIO pins instead of to the JTAG pins themselves. Since the daemon
/// claims the JTAG interface exclusively, it has to drive those lines too,
/// otherwise the mux keeps pointing at some other JTAG domain and the
/// expected target chain is simply not visible on the cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpioInitSpec {
    /// FTDI interface index the byte belongs to (0 = A, 1 = B).
    pub interface: u8,
    /// false: low byte of the MPSSE port (ADBUS/BDBUS, command 0x80),
    /// true: high byte of the MPSSE port (ACBUS, command 0x81, FT2232 only).
    pub high_byte: bool,
    /// Pin levels to drive (bit set = output high).
    pub value: u8,
    /// Pin directions (bit set = output).
    pub direction: u8,
}

pub struct FtdiMpsseBackend {
    device: Option<FtdiDevice>,
    mpsse: Option<MpsseContext>,
    /// Handles to auxiliary interfaces programmed through GpioInitSpec.
    /// They are kept open on purpose: closing them would release the USB
    /// interface and let the system (or a subsequent open) reset the pin
    /// latches that hold the board multiplexer in place.
    _gpio_holds: Vec<(FtdiDevice, MpsseContext)>,
}

impl FtdiMpsseBackend {
    pub async fn new(
        vid: u16,
        pid: u16,
        channel_index: u8,
        gpio_inits: Vec<GpioInitSpec>,
    ) -> Result<Self, String> {
        // --channel selects the FTDI interface (channel) that physically carries
        // the JTAG signals. Multi-interface adapters (FT2232H/FT4232H) may wire
        // JTAG to any port; the others can be attached to ftdi_sio for consoles.
        let interface = match channel_index {
            0 => Interface::A,
            1 => Interface::B,
            // No FTDI part has an MPSSE engine on channels C/D (FT4232H ports
            // C/D are UART/FIFO only). Reject early with an explanation instead
            // of letting shift transactions fail later with capture errors.
            other => return Err(format!(
                "Invalid MPSSE channel {} (MPSSE exists on channel 0 = A or 1 = B only)", other
            )),
        };

        log::info!("Initializing MPSSE Hardware Backend (VID: {:04x}, PID: {:04x}, Channel: {})...", vid, pid, channel_index);

        for spec in &gpio_inits {
            if spec.interface > 1 {
                return Err(format!(
                    "Invalid --init-gpio interface {} (MPSSE GPIO exists on interface 0 = A or 1 = B only)",
                    spec.interface
                ));
            }
        }

        tokio::task::spawn_blocking(move || {
            // Opening an FTDI interface performs a device-wide USB reset
            // (ftdi-nusb from_device_info), which wipes MPSSE configuration
            // AND the GPIO latches on every port of the chip. Therefore all
            // interfaces must be opened first, auxiliary GPIO lines are
            // programmed next, and the JTAG interface's MPSSE engine is
            // (re-)initialized as the very last step so nothing resets it.
            let mut device = FtdiDevice::open_with_interface(vid, pid, interface)
                .map_err(|e| format!("Failed establishing FTDI device handle: {:?}", e))?;

            // Auxiliary interfaces (distinct from the JTAG one) that GPIO
            // specs refer to, opened but not yet programmed.
            let mut aux_devices: Vec<(u8, FtdiDevice)> = Vec::new();
            let aux_indexes: Vec<u8> = {
                let mut v: Vec<u8> = gpio_inits
                    .iter()
                    .map(|s| s.interface)
                    .filter(|i| *i != channel_index)
                    .collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            for aux_index in aux_indexes {
                let aux_interface = if aux_index == 0 { Interface::A } else { Interface::B };
                let aux_device = FtdiDevice::open_with_interface(vid, pid, aux_interface)
                    .map_err(|e| format!(
                        "Failed establishing FTDI handle for --init-gpio interface {}: {:?}",
                        aux_index, e
                    ))?;
                aux_devices.push((aux_index, aux_device));
            }

            // Program the auxiliary ports first (this also puts their pins in
            // MPSSE GPIO mode); their handles stay claimed afterwards.
            let mut gpio_holds: Vec<(FtdiDevice, MpsseContext)> = Vec::new();
            for (aux_index, mut aux_device) in aux_devices {
                let mut aux_ctx = block_on(MpsseContext::init(aux_device.as_async_mut(), 1_000_000))
                    .map_err(|e| format!(
                        "Failed initializing MPSSE GPIO context on interface {}: {:?}",
                        aux_index, e
                    ))?;
                for spec in gpio_inits.iter().filter(|s| s.interface == aux_index) {
                    let result = block_on(async {
                        let mut session = aux_ctx.session(aux_device.as_async_mut())?;
                        if spec.high_byte {
                            session.set_gpio_high(spec.value, spec.direction).await
                        } else {
                            session.set_gpio_low(spec.value, spec.direction).await
                        }
                    });
                    result.map_err(|e| format!(
                        "Failed driving --init-gpio {:X}:{:X}:{:X} on interface {}: {:?}",
                        aux_index, spec.value, spec.direction, aux_index, e
                    ))?;
                    log::info!(
                        "Startup GPIO on FTDI interface {} {}: value 0x{:02X}, direction 0x{:02X}",
                        aux_index,
                        if spec.high_byte { "high byte" } else { "low byte" },
                        spec.value,
                        spec.direction
                    );
                }
                gpio_holds.push((aux_device, aux_ctx));
            }

            // (Re-)initialize the JTAG MPSSE engine: the auxiliary opens
            // above issued USB resets after our first open, so configure the
            // engine only now to make sure its settings survive.
            let mpsse = block_on(MpsseContext::init(device.as_async_mut(), 1_000_000))
                .map_err(|e| format!("Failed initializing MPSSE engine context: {:?}", e))?;

            let mut backend = FtdiMpsseBackend {
                device: Some(device),
                mpsse: Some(mpsse),
                _gpio_holds: gpio_holds,
            };

            let freq_hz = 1_000_000_000_u64 / 500;
            let dev_ref = backend.device.as_mut().unwrap();
            let clock_result = block_on(async {
                let mut session = backend.mpsse.as_mut().unwrap().session(dev_ref.as_async_mut())?;
                session.set_clock(freq_hz as u32).await
            });
            if let Err(e) = clock_result {
                log::error!("Failed to configure initial clock state: {:?}", e);
            }

            let init_pins = [0x80, 0x0A, 0x0B];
            if let Err(e) = dev_ref.write_all(&init_pins) {
                log::error!("Failed to dispatch MPSSE JTAG pin configuration sequence: {:?}", e);
            } else {
                log::debug!("MPSSE JTAG lines hardware state aligned (TCK=0, TDI=1, TMS=1).");
            }

            // GPIO specs that live on the JTAG interface itself (typically
            // the FT2232 high byte, ACBUS, which is controlled by the same
            // MPSSE engine as the JTAG signals) go out last.
            for spec in gpio_inits.iter().filter(|s| s.interface == channel_index) {
                let result = block_on(async {
                    let mut session = backend.mpsse.as_mut().unwrap().session(dev_ref.as_async_mut())?;
                    if spec.high_byte {
                        session.set_gpio_high(spec.value, spec.direction).await
                    } else {
                        session.set_gpio_low(spec.value, spec.direction).await
                    }
                });
                result.map_err(|e| format!(
                    "Failed driving --init-gpio on JTAG interface {}: {:?}",
                    channel_index, e
                ))?;
                log::info!(
                    "Startup GPIO on JTAG interface {} {}: value 0x{:02X}, direction 0x{:02X}",
                    channel_index,
                    if spec.high_byte { "high byte" } else { "low byte" },
                    spec.value,
                    spec.direction
                );
            }

            Ok(backend)
        })
        .await
        .map_err(|e| format!("Thread join failure during initialization: {}", e))?
    }
}

/// Encode a shift where every TMS bit is 0 (stays inside the current TAP
/// state) using the MPSSE byte engine: one `0x39` block (out on -ve, in on
/// +ve, LSB first) for the whole `tdi` slice.
///
/// `0x39` only clocked TDI and never touched TMS, so the TMS pad has to be
/// actively driven low first; otherwise it keeps the level left by the
/// previous `0x6B` bit (often high) and the TAP walks out of ShiftDR on the
/// first TCK edge. TCK stays low (no spurious edge), TDI idles high until
/// `0x39` drives it.
fn build_byte_mode_cmd(tdi: &[u8]) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(tdi.len() + 9);
    cmd.push(0x80); // Set Data Bits Low Byte: value, direction
    cmd.push(0x02); // TCK=0, TDI=1, TMS=0 (TDO is an input)
    cmd.push(0x0B); // direction: TCK/TDI/TMS outputs, TDO input
    cmd.push(0x39); // Out on -ve, In on +ve (Bytes, LSB first)
    let len_minus_1 = (tdi.len() - 1) as u16;
    cmd.push((len_minus_1 & 0xFF) as u8);
    cmd.push((len_minus_1 >> 8) as u8);
    cmd.extend_from_slice(tdi);
    cmd.push(0x87); // Send Immediate Flush
    cmd
}

/// Encode `count` bits of a shift with the per-bit engine: one `0x6B` command
/// (out on -ve, in on +ve, Bits) per bit. Each command byte carries TDI in
/// bit 7 and TMS in bit 0; the sampled TDO comes back in bit 7 of the reply.
fn build_bits_mode_cmd(tms: &[u8], tdi: &[u8], start_bit: u32, count: u32) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(count as usize * 3 + 1);
    for i in 0..count {
        let absolute_bit_idx = start_bit + i;
        let byte_idx = (absolute_bit_idx / 8) as usize;
        let bit_idx = (absolute_bit_idx % 8) as u8;
        let tms_val = (tms[byte_idx] >> bit_idx) & 1;
        let tdi_val = (tdi[byte_idx] >> bit_idx) & 1;
        cmd.push(0x6B);
        cmd.push(0x00); // Shift exactly 1 bit
        cmd.push((tdi_val << 7) | tms_val);
    }
    cmd.push(0x87); // Send Immediate Flush
    cmd
}

impl JtagController for FtdiMpsseBackend {
    async fn set_tck_period(&mut self, period_ns: u32) -> u32 {
        let period_ns = std::cmp::max(period_ns, 33); // Cap frequency safely around 30 MHz
        let freq_hz = std::cmp::min(1_000_000_000_u64 / (period_ns as u64), 30_000_000);
        let freq_32 = freq_hz as u32;

        log::debug!("Clock scaling request: {} ns period -> target frequency {} Hz", period_ns, freq_32);

        let mut dev = match self.device.take() {
            Some(d) => d,
            None => {
                log::error!("Device reference missing during clock update attempt. Internal state reset required.");
                return period_ns;
            }
        };
        let mut ctx = self.mpsse.take().expect("MPSSE context vanished");

        let res = tokio::task::spawn_blocking(move || {
            let result = block_on(async {
                let mut session = ctx.session(dev.as_async_mut())?;
                session.set_clock(freq_32).await
            });
            match result {
                Ok(()) => Ok((dev, ctx)),
                Err(e) => Err((dev, ctx, e)),
            }
        }).await;

        match res {
            Ok(Ok((returned_dev, returned_ctx))) => {
                self.device = Some(returned_dev);
                self.mpsse = Some(returned_ctx);
                log::debug!("MPSSE hardware clock scaled to {} Hz", freq_32);
            }
            Ok(Err((returned_dev, returned_ctx, err))) => {
                self.device = Some(returned_dev);
                self.mpsse = Some(returned_ctx);
                log::error!("Failed to re-scale the internal MPSSE hardware clock: {:?}", err);
            }
            Err(join_err) => {
                log::error!("Runtime failure on clock management worker thread: {}", join_err);
            }
        }

        period_ns
    }

    async fn shift(&mut self, bits: u32, tms: &[u8], tdi: &[u8], tdo: &mut [u8]) -> Result<(), String> {
        if bits == 0 { return Ok(()); }
        for byte in tdo.iter_mut() { *byte = 0x00; }

        let mut device = match self.device.take() {
            Some(d) => d,
            None => return Err("Aborting transaction: physical hardware layer reference has dropped out.".to_string())
        };
        let ctx = self.mpsse.take().expect("MPSSE state configuration unallocated");

        log::trace!("[JTAG SHIFT] Transmitting operational frame: {} bits", bits);

        let tms_vec = tms.to_vec();
        let tdi_vec = tdi.to_vec();
        let tdo_len = tdo.len();

        let execution_result = tokio::task::spawn_blocking(move || -> Result<(FtdiDevice, MpsseContext, Vec<u8>), (FtdiDevice, MpsseContext, String)> {
            use std::io::Read;
            let mut bits_processed = 0u32;
            let mut finished_tdo = vec![0u8; tdo_len];

            while bits_processed < bits {
                let chunk_bits = std::cmp::min(bits - bits_processed, MPSSE_CHUNK_BITS);
                let full_bytes = (chunk_bits / 8) as usize;
                let start_byte_offset = (bits_processed / 8) as usize;

                let mut can_use_byte_mode = (chunk_bits % 8 == 0) && (bits_processed % 8 == 0);
                if can_use_byte_mode {
                    for byte_idx in start_byte_offset..(start_byte_offset + full_bytes) {
                        if tms_vec[byte_idx] != 0x00 {
                            can_use_byte_mode = false;
                            break;
                        }
                    }
                }

                let (cmd_buffer, expected_bytes_count) = if can_use_byte_mode {
                    (
                        build_byte_mode_cmd(&tdi_vec[start_byte_offset..(start_byte_offset + full_bytes)]),
                        full_bytes,
                    )
                } else {
                    (
                        build_bits_mode_cmd(&tms_vec, &tdi_vec, bits_processed, chunk_bits),
                        chunk_bits as usize,
                    )
                };

                if let Err(e) = device.write_all(&cmd_buffer) {
                    let msg = if can_use_byte_mode {
                        format!("Byte block dispatch failed: {:?}", e)
                    } else {
                        format!("Bit string block dispatch failed: {:?}", e)
                    };
                    return Err((device, ctx, msg));
                }

                let mut chunk_rx = vec![0u8; expected_bytes_count];
                let read_result = device.read_exact(&mut chunk_rx);

                if can_use_byte_mode {
                    if let Err(e) = read_result {
                        return Err((device, ctx, format!("Incomplete byte response capture: {:?}", e)));
                    }
                    finished_tdo[start_byte_offset..(start_byte_offset + full_bytes)].copy_from_slice(&chunk_rx);
                } else {
                    if let Err(e) = read_result {
                        return Err((device, ctx, format!("Incomplete bit stream capture: {:?}", e)));
                    }
                    for i in 0..chunk_bits {
                        let absolute_bit_idx = bits_processed + i;
                        let byte_idx = (absolute_bit_idx / 8) as usize;
                        let bit_idx = (absolute_bit_idx % 8) as u8;

                        // Single-bit commands return the sampled TDO value inside Bit 7 (MSB)
                        let tdo_val = (chunk_rx[i as usize] >> 7) & 1;
                        finished_tdo[byte_idx] |= tdo_val << bit_idx;
                    }
                }

                bits_processed += chunk_bits;
            }
            Ok((device, ctx, finished_tdo))
        })
        .await
        .map_err(|e| format!("MPSSE worker thread panicked: {}", e))?;

        match execution_result {
            Ok((returned_device, returned_ctx, finished_tdo)) => {
                log::trace!("  <- Hardware TDO Sample Array (hex): {:02x?}", &finished_tdo[0..std::cmp::min(finished_tdo.len(), 16)]);
                self.device = Some(returned_device);
                self.mpsse = Some(returned_ctx);
                tdo.copy_from_slice(&finished_tdo);

                log::trace!("[XVC SHIFT COMPLETE] Network socket payload synchronized. Array (hex): {:02x?}", &finished_tdo[0..std::cmp::min(finished_tdo.len(), 16)]);

                if finished_tdo.len() >= 4 {
                    // XVC packs the TDO vector in shift order: byte 0 bit 0 is
                    // the first shifted-out bit. A JTAG IDCODE also shifts out
                    // LSB first, so the first four bytes read as a little
                    // endian u32 (e.g. 0x5BA00477 for a ZynqMP TAP).
                    let mut first_word = [0u8; 4];
                    first_word.copy_from_slice(&finished_tdo[0..4]);
                    let parsed_signature = u32::from_le_bytes(first_word);
                    log::trace!("  [CORE LOGIC ANALYZER] Extracted Scan Chain IDCODE token: 0x{:08X}", parsed_signature);
                }
                Ok(())
            }
            Err((returned_device, returned_ctx, error_msg)) => {
                self.device = Some(returned_device);
                self.mpsse = Some(returned_ctx);
                log::error!("  [CRITICAL] MPSSE Transaction Aborted: {}", error_msg);
                Err(format!("MPSSE Shift Transaction Failure: {}", error_msg))
            }
        }
    }
}

// Note:
// The USB transport itself (ftdi-nusb, live enumeration, physical endpoints)
// is deliberately not mocked here. The command encoders above are pure and
// unit-tested; the abstract XVC protocol layer is tested in xvc_server.rs
// against a mock JtagController; end-to-end reliability additionally comes
// from verified hardware runs (see the project README / repo skill).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_mode_block_pins_exact_mpsse_encoding() {
        // TMS pad forced low, then one 0x39 block streaming TDI LSB first.
        assert_eq!(
            build_byte_mode_cmd(&[0xA5, 0x5A]),
            vec![0x80, 0x02, 0x0B, 0x39, 0x01, 0x00, 0xA5, 0x5A, 0x87]
        );
        // Length field is (n - 1), u16 little endian.
        assert_eq!(
            build_byte_mode_cmd(&[0xFF]),
            vec![0x80, 0x02, 0x0B, 0x39, 0x00, 0x00, 0xFF, 0x87]
        );
        let long = vec![0x5Au8; 300];
        let cmd = build_byte_mode_cmd(&long);
        assert_eq!(cmd[4] as u16 + ((cmd[5] as u16) << 8), 299);
    }

    #[test]
    fn bits_mode_block_pins_exact_mpsse_encoding() {
        // One 0x6B per bit, LSB-first through the payload: the command byte
        // carries TDI in bit 7 and TMS in bit 0 (FTDI AN_108, "Clock Data
        // to/from TMS Pin").
        let tms = [0b0000_0011u8];
        let tdi = [0b1000_0001u8];
        assert_eq!(
            build_bits_mode_cmd(&tms, &tdi, 0, 8),
            vec![
                0x6B, 0x00, 0x81, // bit0: tdi=1 tms=1
                0x6B, 0x00, 0x01, // bit1: tdi=0 tms=1
                0x6B, 0x00, 0x00, // bit2: tdi=0 tms=0
                0x6B, 0x00, 0x00, // bit3
                0x6B, 0x00, 0x00, // bit4
                0x6B, 0x00, 0x00, // bit5
                0x6B, 0x00, 0x00, // bit6
                0x6B, 0x00, 0x80, // bit7: tdi=1 tms=0
                0x87,
            ]
        );
        // Zero bits still produce a valid flush-only block (no 0x6B).
        assert_eq!(build_bits_mode_cmd(&[0], &[0], 0, 0), vec![0x87]);
    }

    #[test]
    fn bits_mode_reads_absolute_bit_indices_across_byte_bounds() {
        // Start mid-vector at bit 6: bits 6/7 come from byte 0, bits 8/9 from
        // byte 1. Getting this offset wrong silently shifts the wrong payload
        // bits whenever a chunk does not start on a byte boundary.
        let tms = [0b0100_0000u8, 0b0000_0010u8];
        let tdi = [0b0100_0000u8, 0b1000_0001u8];
        let cmd = build_bits_mode_cmd(&tms, &tdi, 6, 4);
        assert_eq!(
            cmd,
            vec![
                0x6B, 0x00, 0x81, // bit6:  tdi=1 tms=1
                0x6B, 0x00, 0x00, // bit7:  tdi=0 tms=0
                0x6B, 0x00, 0x80, // bit8:  byte1 bit0, tdi=1 tms=0
                0x6B, 0x00, 0x01, // bit9:  byte1 bit1, tdi=0 tms=1
                0x87,
            ]
        );
    }
}
