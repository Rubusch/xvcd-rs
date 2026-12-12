use clap::{Parser, ValueEnum};

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendMode {
    Bitbang,
    Mpsse,
}

#[derive(Parser, Debug, Clone)]
#[command(name = "xvcd-rs", version, about = "Xilinx Virtual Cable Daemon in Rust", long_about = None)]
pub struct CliArgs {
    #[arg(short = 'P', long, default_value = "2542")]
    pub port: u16,

    #[arg(short, long, default_value = "0403", value_parser = parse_hex_u16)]
    pub vid: u16,

    #[arg(short, long, default_value = "6010", value_parser = parse_hex_u16)]
    pub pid: u16,

    #[arg(short, long, value_enum, default_value_t = BackendMode::Mpsse)]
    pub mode: BackendMode,

    /// Hardware channel port selection index (0 = Channel A, 1 = Channel B, etc.)
    #[arg(short, long, default_value = "0")]
    pub channel: u8,

    /// Drive the low byte of an FTDI MPSSE port at startup.
    /// Format: <interface>:<value>:<direction>, hex with optional 0x prefix
    /// (interface is decimal, 0 = A, 1 = B). Repeatable. Example:
    /// --init-gpio 1:0x20:0x20 drives BDBUS5 high as output on channel B
    /// (board JTAG multiplexer select).
    #[arg(long, value_name = "IFACE:VAL:DIR", value_parser = parse_init_gpio)]
    pub init_gpio: Vec<crate::backend_mpsse::GpioInitSpec>,

    /// Drive the high byte (ACBUS, FT2232 only) of an FTDI MPSSE port at
    /// startup. Same IFACE:VAL:DIR format as --init-gpio; the high byte of
    /// the JTAG interface's own port (ACBUS while JTAG runs on port A) is
    /// addressed with IFACE = <channel>. Repeatable. Example:
    /// --init-gpio-high 0:0x20:0x60 sets ACBUS5 high, ACBUS5/6 outputs.
    #[arg(long, value_name = "IFACE:VAL:DIR", value_parser = parse_init_gpio_high)]
    pub init_gpio_high: Vec<crate::backend_mpsse::GpioInitSpec>,
}

fn parse_init_gpio(s: &str) -> Result<crate::backend_mpsse::GpioInitSpec, String> {
    parse_gpio_spec(s, false)
}

fn parse_init_gpio_high(s: &str) -> Result<crate::backend_mpsse::GpioInitSpec, String> {
    parse_gpio_spec(s, true)
}

fn parse_gpio_spec(s: &str, high_byte: bool) -> Result<crate::backend_mpsse::GpioInitSpec, String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Expected IFACE:VAL:DIR (e.g. 1:0x20:0x20), got '{}'",
            s
        ));
    }
    let interface = parts[0]
        .parse::<u8>()
        .map_err(|e| format!("Invalid interface '{}' (decimal 0 or 1): {}", parts[0], e))?;
    let value = parse_hex_u8(parts[1])
        .map_err(|e| format!("Invalid value '{}': {}", parts[1], e))?;
    let direction = parse_hex_u8(parts[2])
        .map_err(|e| format!("Invalid direction '{}': {}", parts[2], e))?;
    Ok(crate::backend_mpsse::GpioInitSpec {
        interface,
        high_byte,
        value,
        direction,
    })
}

fn parse_hex_u8(s: &str) -> Result<u8, std::num::ParseIntError> {
    let clean = s.strip_prefix("0x").unwrap_or(s);
    u8::from_str_radix(clean, 16)
}

fn parse_hex_u16(s: &str) -> Result<u16, String> {
    let clean = s.strip_prefix("0x").unwrap_or(s);
    u16::from_str_radix(clean, 16).map_err(|e| format!("Invalid hex numeric value '{}': {}", s, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_default_argument_fallback() {
        let args = CliArgs::try_parse_from(["xvcd-rs"]);
        assert!(args.is_ok());

        let config = args.unwrap();
        assert_eq!(config.port, 2542);
        assert_eq!(config.vid, 0x0403);
        assert_eq!(config.pid, 0x6010);
        assert_eq!(config.mode, BackendMode::Mpsse);
        assert_eq!(config.channel, 0);
    }

    #[test]
    fn test_cli_custom_hex_and_port_parsing_long() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "--port", "3000",
            "--vid", "0xabcd",
            "--pid", "1234",
            "--mode", "mpsse",
            "--channel", "1"
        ]);
        assert!(args.is_ok());

        let config = args.unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.vid, 0xabcd);
        assert_eq!(config.pid, 0x1234);
        assert_eq!(config.mode, BackendMode::Mpsse);
        assert_eq!(config.channel, 1);
    }

    #[test]
    fn test_cli_custom_hex_and_port_parsing_long_hex() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "--port", "3000",
            "--vid", "0xabcd",
            "--pid", "0x1234",
            "--mode", "mpsse",
            "--channel", "2"
        ]);
        assert!(args.is_ok());

        let config = args.unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.vid, 0xabcd);
        assert_eq!(config.pid, 0x1234);
        assert_eq!(config.mode, BackendMode::Mpsse);
        assert_eq!(config.channel, 2);
    }

    #[test]
    fn test_cli_custom_hex_and_port_parsing_short() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "-P", "3000",
            "-v", "0xabcd",
            "-p", "1234",
            "-m", "mpsse",
            "-c", "1"
        ]);
        assert!(args.is_ok());

        let config = args.unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.vid, 0xabcd);
        assert_eq!(config.pid, 0x1234);
        assert_eq!(config.mode, BackendMode::Mpsse);
        assert_eq!(config.channel, 1);
    }

    #[test]
    fn test_cli_hex_parsing_variations() {
        // Verify both standard raw hex strings and 0x-prefixed variants evaluate identically
        let args_raw = CliArgs::try_parse_from(["xvcd-rs", "--vid", "0403", "--pid", "6011"]);
        let args_prefix = CliArgs::try_parse_from(["xvcd-rs", "--vid", "0x0403", "--pid", "0x6011"]);

        assert!(args_raw.is_ok());
        assert!(args_prefix.is_ok());

        assert_eq!(args_raw.unwrap().vid, 0x0403);
        assert_eq!(args_prefix.unwrap().vid, 0x0403);
    }

    #[test]
    fn test_cli_short_flags_combination() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "-P", "9000",
            "-v", "0403",
            "-p", "6010",
            "-m", "bitbang",
            "-c", "1"
        ]);
        assert!(args.is_ok());

        let config = args.unwrap();
        assert_eq!(config.port, 9000);
        assert_eq!(config.mode, BackendMode::Bitbang);
        assert_eq!(config.channel, 1);
    }

    #[test]
    fn test_cli_invalid_hex_rejection() {
        let args = CliArgs::try_parse_from(["xvcd-rs", "--vid", "not_a_hex_value"]);
        assert!(args.is_err());

        let err_msg = args.unwrap_err().to_string();
        assert!(err_msg.contains("Invalid hex numeric value"));
    }

    #[test]
    fn test_cli_invalid_port_rejection() {
        let args = CliArgs::try_parse_from(["xvcd-rs", "--port", "70000"]); // Port value out of u16 range
        assert!(args.is_err());
    }

    #[test]
    fn test_cli_invalid_mode_rejection() {
        let args = CliArgs::try_parse_from(["xvcd-rs", "--mode", "unknown_mode"]);
        assert!(args.is_err());
    }

    #[test]
    fn test_cli_init_gpio_parsing() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "--init-gpio", "1:0x20:0x20",
            "--init-gpio-high", "0:20:60",
        ])
        .expect("--init-gpio options should parse");

        assert_eq!(args.init_gpio.len(), 1);
        assert_eq!(
            args.init_gpio[0],
            crate::backend_mpsse::GpioInitSpec {
                interface: 1,
                high_byte: false,
                value: 0x20,
                direction: 0x20,
            }
        );
        assert_eq!(args.init_gpio_high.len(), 1);
        assert_eq!(
            args.init_gpio_high[0],
            crate::backend_mpsse::GpioInitSpec {
                interface: 0,
                high_byte: true,
                value: 0x20,
                direction: 0x60,
            }
        );
    }

    #[test]
    fn test_cli_init_gpio_repeatable() {
        let args = CliArgs::try_parse_from([
            "xvcd-rs",
            "--init-gpio", "1:0x20:0x20",
            "--init-gpio", "1:0x00:0x10",
        ])
        .expect("repeated --init-gpio should parse");
        assert_eq!(args.init_gpio.len(), 2);
    }

    #[test]
    fn test_cli_init_gpio_rejection() {
        // missing field
        assert!(CliArgs::try_parse_from(["xvcd-rs", "--init-gpio", "1:0x20"]).is_err());
        // non-numeric interface
        assert!(CliArgs::try_parse_from(["xvcd-rs", "--init-gpio", "A:0x20:0x20"]).is_err());
        // out of range byte value
        assert!(CliArgs::try_parse_from(["xvcd-rs", "--init-gpio", "1:0x1FF:0x20"]).is_err());
    }
}
