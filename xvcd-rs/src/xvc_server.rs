use byteorder::{LittleEndian, ByteOrder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use log::{info, error, debug, trace};


// Note:
// We explicitly allow 'async_fn_in_trait' and maintain 'async fn' signatures
// here because our underlying hardware engines (nusb and ftdi-nusb) rely on
// asynchronous I/O futures. Keeping these traits async ensures proper
// "tokio-cooperation" — when the server is waiting for USB turnaround
// microframes, it yields control back to the Tokio executor, preventing
// thread-stalls and keeping the network socket responsive.
pub const XVC_INFO_STRING: &[u8] = b"xvcServer_v1.0:2048\n";

#[allow(async_fn_in_trait)]
pub trait JtagController: Send + Sync {
    async fn set_tck_period(&mut self, period_ns: u32) -> u32;
    async fn shift(&mut self, bits: u32, tms: &[u8], tdi: &[u8], tdo: &mut [u8]) -> Result<(), String>;
}

pub struct XvcServer {
    listener: TcpListener,
}

impl XvcServer {
    pub async fn new(port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(format!("0.0.0.0:{}", port)).await?;
        Ok(XvcServer { listener })
    }

    pub async fn run<T: JtagController + 'static>(&self, hardware: &mut T) -> std::io::Result<()> {
        info!("xvcd-rs async server listening for connections...");

        loop {
            match self.listener.accept().await {
                Ok((stream, addr)) => {
                    info!("Client connected: {:?}", addr);
                    let _ = stream.set_nodelay(true);
                    if let Err(e) = self.process_xvc_stream(stream, hardware).await {
                        error!("Session network error: {}", e);
                    }
                    info!("Client disconnected from {:?}", addr);
                }
                Err(e) => error!("Connection accept failure: {}", e),
            }
        }
    }

    async fn process_xvc_stream<S: AsyncReadExt + AsyncWriteExt + Unpin, T: JtagController>(&self, mut stream: S, hardware: &mut T) -> std::io::Result<()> {
        let mut cmd_buf = Vec::with_capacity(4096);
        let mut read_raw_buf = [0u8; 2048];

        loop {
            let n = match stream.read(&mut read_raw_buf).await {
                Ok(0) => {
                    debug!("Client clean disconnect or end of stream reached.");
                    break;
                }
                Ok(bytes_read) => bytes_read,
                Err(e) => {
                    error!("Socket processing execution exception: {}", e);
                    return Err(e);
                }
            };

            cmd_buf.extend_from_slice(&read_raw_buf[0..n]);

            while !cmd_buf.is_empty() {
                if cmd_buf.starts_with(b"getinfo:") {
                    debug!("Received 'getinfo:' command token.");
                    stream.write_all(XVC_INFO_STRING).await?;
                    stream.flush().await?;
                    cmd_buf.drain(0..8);

                } else if cmd_buf.starts_with(b"settck:") {
                    if cmd_buf.len() < 7 + 4 {
                        break;
                    }

                    // XVC (XAPP1251): settck:<u32LE period in PICoseconds>.
                    // The JtagController trait works in nanoseconds, so convert
                    // the request down and the configured answer back up.
                    let requested_ps = LittleEndian::read_u32(&cmd_buf[7..11]);
                    let requested_ns = (requested_ps / 1000).max(1);
                    debug!("Received 'settck:' command token. Requested period: {} ps ({} ns)", requested_ps, requested_ns);

                    let configured_ns = hardware.set_tck_period(requested_ns).await;
                    let configured_ps = configured_ns.saturating_mul(1000);
                    debug!("Hardware configured clock period: {} ns ({} ps)", configured_ns, configured_ps);

                    let mut reply = [0u8; 4];
                    LittleEndian::write_u32(&mut reply, configured_ps);
                    stream.write_all(&reply).await?;
                    stream.flush().await?;

                    cmd_buf.drain(0..(7 + 4));

                } else if cmd_buf.starts_with(b"shift:") {
                    if cmd_buf.len() < 6 + 4 {
                        break;
                    }

                    let num_bits = LittleEndian::read_u32(&cmd_buf[6..10]);
                    let byte_len = ((num_bits + 7) / 8) as usize;
                    let total_expected_packet_len = 6 + 4 + (byte_len * 2);

                    if cmd_buf.len() < total_expected_packet_len {
                        break;
                    }

                    debug!("Received 'shift:' command token. Shifting {} bits ({} bytes payload)", num_bits, byte_len);

                    // XVC (XAPP1251 / Xilinx XilinxVirtualCable README):
                    // shift:<u32LE nbits><TMS vector><TDI vector>
                    // — the TMS vector arrives first, the TDI vector second.
                    let start_tms_idx = 6 + 4;
                    let start_tdi_idx = start_tms_idx + byte_len;
                    let end_packet_idx = start_tdi_idx + byte_len;

                    // FIX: Isolate data allocations completely into owned arrays before dispatching to the hardware thread pool
                    let tms_bytes = cmd_buf[start_tms_idx..start_tdi_idx].to_vec();
                    let tdi_bytes = cmd_buf[start_tdi_idx..end_packet_idx].to_vec();
                    let mut tdo_bytes = vec![0u8; byte_len];

                    trace!("Executing JTAG hardware shift sequence flight...");
                    if let Err(e) = hardware.shift(num_bits, &tms_bytes, &tdi_bytes, &mut tdo_bytes).await {
                        error!("JTAG hardware shift engine execution failure: {}", e);
                        return Ok(());
                    }

                    trace!("Flushing sampled TDO array back to network socket.");
                    stream.write_all(&tdo_bytes).await?;
                    stream.flush().await?;

                    cmd_buf.drain(0..total_expected_packet_len);

                } else {
                    if cmd_buf.len() > 16 {
                        error!("Protocol alignment fault. Unknown lookup stream lookahead signature: {:?}", String::from_utf8_lossy(&cmd_buf));
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "XVC framing out-of-sync alignment fault."));
                    }
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::duplex;

    /// JtagController without hardware: records what the protocol layer asked
    /// for, answers TDO from a fixed repeating pattern.
    struct MockJtag {
        shifts: Arc<Mutex<Vec<(u32, Vec<u8>, Vec<u8>)>>>,
        tcks: Arc<Mutex<Vec<u32>>>,
        tdo_pattern: Vec<u8>,
        fail_shift: bool,
    }

    impl MockJtag {
        fn new(tdo_pattern: Vec<u8>) -> (Self, Arc<Mutex<Vec<(u32, Vec<u8>, Vec<u8>)>>>, Arc<Mutex<Vec<u32>>>) {
            let shifts = Arc::new(Mutex::new(Vec::new()));
            let tcks = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    shifts: shifts.clone(),
                    tcks: tcks.clone(),
                    tdo_pattern,
                    fail_shift: false,
                },
                shifts,
                tcks,
            )
        }
    }

    #[allow(async_fn_in_trait)]
    impl JtagController for MockJtag {
        async fn set_tck_period(&mut self, period_ns: u32) -> u32 {
            self.tcks.lock().unwrap().push(period_ns);
            // Same floor as the real MPSSE backend.
            period_ns.max(33)
        }

        async fn shift(&mut self, bits: u32, tms: &[u8], tdi: &[u8], tdo: &mut [u8]) -> Result<(), String> {
            self.shifts.lock().unwrap().push((bits, tms.to_vec(), tdi.to_vec()));
            if self.fail_shift {
                return Err("mock shift failure".to_string());
            }
            for (i, byte) in tdo.iter_mut().enumerate() {
                *byte = self.tdo_pattern[i % self.tdo_pattern.len()];
            }
            Ok(())
        }
    }

    struct Harness {
        client: tokio::io::DuplexStream,
        server: tokio::task::JoinHandle<()>,
    }

    /// Wire a DuplexStream between the test and process_xvc_stream().
    async fn harness(tdo_pattern: Vec<u8>) -> Harness {
        let (client, server_side) = duplex(1 << 20);
        let server = Arc::new(XvcServer::new(0).await.expect("bind port 0"));
        let (mock, _, _) = MockJtag::new(tdo_pattern);
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        Harness { client, server: handle }
    }

    fn shift_packet(bits: u32, tms: &[u8], tdi: &[u8]) -> Vec<u8> {
        let mut p = b"shift:".to_vec();
        let mut n = [0u8; 4];
        LittleEndian::write_u32(&mut n, bits);
        p.extend_from_slice(&n);
        p.extend_from_slice(tms);
        p.extend_from_slice(tdi);
        p
    }

    fn settck_packet(period_ps: u32) -> Vec<u8> {
        let mut p = b"settck:".to_vec();
        let mut n = [0u8; 4];
        LittleEndian::write_u32(&mut n, period_ps);
        p.extend_from_slice(&n);
        p
    }

    #[tokio::test]
    async fn getinfo_answers_server_ident_and_maxshift() {
        let mut h = harness(vec![0x00]).await;
        h.client.write_all(b"getinfo:").await.unwrap();
        let mut buf = vec![0u8; XVC_INFO_STRING.len()];
        h.client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, XVC_INFO_STRING);
        assert!(buf.starts_with(b"xvcServer_v1.0:"));
        assert!(buf.ends_with(b"\n"));
    }

    #[tokio::test]
    async fn settck_converts_ps_to_ns_and_answers_configured_ps() {
        let mut h = harness(vec![0x00]).await;
        // 5 MHz request = 200_000 ps -> 200 ns, accepted unchanged.
        h.client.write_all(&settck_packet(200_000)).await.unwrap();
        let mut reply = [0u8; 4];
        h.client.read_exact(&mut reply).await.unwrap();
        assert_eq!(LittleEndian::read_u32(&reply), 200_000);
    }

    #[tokio::test]
    async fn settck_below_one_ns_rounds_up_without_dividing_by_zero() {
        let (mut client, server_side) = duplex(4096);
        let server = Arc::new(XvcServer::new(0).await.unwrap());
        let (mock, _, tcks) = MockJtag::new(vec![0x00]);
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        // hw_server sends 100 ps here; must not become a 0 ns request.
        client.write_all(&settck_packet(100)).await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        // Controller floor is 33 ns, answered back up as ps.
        assert_eq!(LittleEndian::read_u32(&reply), 33_000);
        assert_eq!(*tcks.lock().unwrap(), vec![1]);
        drop(client);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn shift_passes_tms_vector_first_then_tdi() {
        let tms: Vec<u8> = vec![0b00000011, 0x00, 0x00, 0x00];
        let tdi: Vec<u8> = vec![0xAA, 0xBB, 0xCC, 0xDD];
        let idcode: Vec<u8> = vec![0x77, 0x04, 0xA0, 0x5B];
        let (client, server_side) = duplex(65536);
        let server = Arc::new(XvcServer::new(0).await.unwrap());
        let (mock, shifts, _) = MockJtag::new(idcode.clone());
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        let mut client = client;
        client.write_all(&shift_packet(32, &tms, &tdi)).await.unwrap();

        let mut tdo = [0u8; 4];
        client.read_exact(&mut tdo).await.unwrap();
        assert_eq!(tdo, idcode[..]);

        let recorded = shifts.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        let (bits, got_tms, got_tdi) = &recorded[0];
        assert_eq!(*bits, 32);
        assert_eq!(got_tms, &tms, "first payload vector must reach TMS");
        assert_eq!(got_tdi, &tdi, "second payload vector must reach TDI");
        drop(client);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn shift_rounds_payload_up_to_whole_bytes() {
        let mut h = harness(vec![0xA5, 0x3C]).await;
        // 13 bits -> 2 payload bytes per vector.
        let pkt = shift_packet(13, &[0x07, 0x00], &[0xF0, 0x1E]);
        h.client.write_all(&pkt).await.unwrap();
        let mut tdo = [0u8; 2];
        h.client.read_exact(&mut tdo).await.unwrap();
        assert_eq!(tdo, [0xA5, 0x3C]);
    }

    #[tokio::test]
    async fn shift_larger_than_advertised_maxshift_is_processed() {
        // hw_server sends DR shifts beyond the advertised 2048 bits on real
        // hardware; the daemon must not choke.
        let bits = 8147u32;
        let bytes = ((bits + 7) / 8) as usize;
        let tms = vec![0x00u8; bytes];
        let tdi = vec![0x5Au8; bytes];
        let mut h = harness(vec![0xC3]).await;
        h.client.write_all(&shift_packet(bits, &tms, &tdi)).await.unwrap();
        let mut tdo = vec![0u8; bytes];
        h.client.read_exact(&mut tdo).await.unwrap();
        assert!(tdo.iter().all(|b| *b == 0xC3));
    }

    #[tokio::test]
    async fn commands_split_across_reads_and_pipelined_in_one_read() {
        let (client, server_side) = duplex(1 << 20);
        let server = Arc::new(XvcServer::new(0).await.unwrap());
        let (mock, shifts, _) = MockJtag::new(vec![0x42]);
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        let mut client = client;

        // Pipelined: three commands in a single TCP segment.
        let mut stream_data = b"getinfo:".to_vec();
        stream_data.extend_from_slice(&settck_packet(1_000_000));
        stream_data.extend_from_slice(&shift_packet(8, &[0x01], &[0xFF]));
        client.write_all(&stream_data).await.unwrap();

        let mut buf = vec![0u8; XVC_INFO_STRING.len() + 4 + 1];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf[0..XVC_INFO_STRING.len()], XVC_INFO_STRING);
        assert_eq!(LittleEndian::read_u32(&buf[XVC_INFO_STRING.len()..XVC_INFO_STRING.len() + 4]), 1_000_000);
        assert_eq!(buf[XVC_INFO_STRING.len() + 4], 0x42);

        // Byte-at-a-time feeding of one shift command must reassemble.
        let pkt = shift_packet(8, &[0x03], &[0x0F]);
        for byte in &pkt[..pkt.len() - 1] {
            client.write_all(&[*byte]).await.unwrap();
            tokio::task::yield_now().await;
        }
        client.write_all(&[pkt[pkt.len() - 1]]).await.unwrap();
        let mut tdo = [0u8; 1];
        client.read_exact(&mut tdo).await.unwrap();
        assert_eq!(tdo, [0x42]);
        assert_eq!(shifts.lock().unwrap().len(), 2);
        drop(client);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn unknown_verb_longer_than_lookahead_closes_connection() {
        let (mut client, server_side) = duplex(4096);
        let server = Arc::new(XvcServer::new(0).await.unwrap());
        let (mock, _, _) = MockJtag::new(vec![0x00]);
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        client.write_all(b"bogus-verb-padding-beyond!").await.unwrap();
        // The daemon must tear the session down, not sit on the garbage.
        let mut sink = [0u8; 16];
        let n = client.read(&mut sink).await.unwrap();
        assert_eq!(n, 0, "expected EOF after protocol alignment fault");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn hardware_shift_failure_closes_session_cleanly() {
        let (mut client, server_side) = duplex(4096);
        let server = Arc::new(XvcServer::new(0).await.unwrap());
        let (mut mock, _, _) = MockJtag::new(vec![0x00]);
        mock.fail_shift = true;
        let handle = tokio::spawn(async move {
            let mut hw = mock;
            let _ = server.process_xvc_stream(server_side, &mut hw).await;
        });
        client
            .write_all(&shift_packet(32, &[0x01, 0x00, 0x00, 0x00], &[0x00, 0x00, 0x00, 0x00]))
            .await
            .unwrap();
        let mut sink = [0u8; 32];
        let n = client.read(&mut sink).await.unwrap();
        assert_eq!(n, 0, "expected EOF after hardware shift failure");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn clean_disconnect_ends_session_without_error() {
        let mut h = harness(vec![0x00]).await;
        h.client.write_all(b"getinfo:").await.unwrap();
        let mut buf = vec![0u8; XVC_INFO_STRING.len()];
        h.client.read_exact(&mut buf).await.unwrap();
        drop(h.client);
        // Session task must finish (EOF path), not hang or panic.
        h.server.await.unwrap();
    }
}
