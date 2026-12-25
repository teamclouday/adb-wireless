use clap::{Parser, Subcommand};
use std::sync::OnceLock;
use std::time::Duration;

mod utility;
use utility::{
    CliError, DeviceWaitResult, PairService, PortMapping, adb_connect_device, adb_ensure_running,
    adb_list_devices, adb_pair_device, adb_reverse_port, adb_wait_for_device, init_adb_path,
    serial_matches_guid,
};

#[derive(Parser)]
#[command(
    name = "adb-wireless",
    version = "1.1",
    about = "CLI tool to generate QR code for adb wireless connection"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    #[arg(short, long, help = "Show debug information", global = true)]
    debug: bool,

    #[arg(
        long,
        value_name = "PATH",
        help = "Path to the adb executable (default: adb from PATH, or ADB env var)",
        global = true
    )]
    adb: Option<std::path::PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Generate QR code for adb wireless connection")]
    Pair,
    #[command(about = "Map TCP ports from device to host")]
    Reverse {
        #[arg(
            help = "Port mappings in the format <device_port>:<host_port>",
            required = true,
            value_name = "PORT:PORT"
        )]
        ports: Vec<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    if cli.debug {
        let _ = DEBUG_FLAG.set(true);
    }

    if let Err(err) = run_cli(cli) {
        eprintln!("Error: {}", err);
        std::process::exit(1);
    }
}

static DEBUG_FLAG: OnceLock<bool> = OnceLock::new();

pub fn is_debug() -> bool {
    *DEBUG_FLAG.get().unwrap_or(&false)
}

pub fn debug_println(msg: &str) {
    if is_debug() {
        println!("[DEBUG] {}", msg);
    }
}

fn print_qr_code(text: &str) -> Result<(), CliError> {
    // qr2term's print_qr uses a 2-module quiet zone, below the 4-module QR spec.
    // Render with the standard quiet zone so phone cameras scan it reliably.
    let mut matrix = qr2term::qr::Qr::from(text)?.to_matrix();
    matrix.surround(4, qr2term::render::QrLight);
    qr2term::render::Renderer::default().print_stdout(&matrix);
    Ok(())
}

fn run_cli(cli: Cli) -> Result<(), CliError> {
    debug_println("Starting ADB wireless tool");
    init_adb_path(cli.adb.as_deref())?;
    adb_ensure_running()?;

    match cli.command {
        Commands::Reverse { ports } => {
            debug_println("Listing connected devices");
            let devices = adb_list_devices()?;

            if devices.is_empty() {
                return Err(CliError::NoDevicesFound);
            }
            let selected_device = if devices.len() > 1 {
                let selected_index = dialoguer::Select::new()
                    .with_prompt("Select a device")
                    .items(&devices)
                    .default(0)
                    .interact()
                    .map_err(|e| CliError::UnexpectedError(e.to_string()))?;
                devices[selected_index].clone()
            } else {
                devices[0].clone()
            };

            // Handle reverse port mapping
            for port in ports {
                let mapping = PortMapping::new(&port)?;
                debug_println(&format!(
                    "Reversing port {} to {} on device {}",
                    mapping.device_port, mapping.host_port, selected_device
                ));
                adb_reverse_port(&selected_device, &mapping)?;
                println!(
                    "Reversed port {}:{}",
                    mapping.device_port, mapping.host_port
                );
            }
        }
        Commands::Pair => {
            debug_println("Starting pairing service");
            let mut service = PairService::new()?;

            print_qr_code(&service.qrtext())?;
            println!(
                "QR code generated. On your phone, open Settings > Developer options > Wireless debugging > Pair device with QR code and scan it."
            );

            debug_println("Waiting for device to pair...");
            let device = service.wait_for_pairing()?;
            println!(
                "Device found at {}:{}, pairing...",
                device.address, device.pairing_port
            );
            debug_println(&format!(
                "Pairing device: address={}, pairing_port={}",
                device.address, device.pairing_port
            ));
            let pair_result =
                adb_pair_device(device.address, device.pairing_port, &service.password)?;
            let guid = pair_result.guid;
            match guid.as_deref() {
                Some(guid) => debug_println(&format!("Paired successfully (guid={guid})")),
                None => debug_println("Paired successfully (device GUID not found in adb output)"),
            }
            println!("Paired successfully. Waiting for ADB connection...");

            // After a successful pairing, adb itself connects to the device's
            // _adb-tls-connect service using the device GUID. Wait for that
            // connection first so we don't create a duplicate ip:port transport.
            if let Some(guid) = guid.as_deref() {
                match adb_wait_for_device(
                    |serial| serial_matches_guid(serial, guid),
                    Duration::from_secs(10),
                )? {
                    DeviceWaitResult::Connected(serial) => {
                        println!("Device connected ({serial})");
                        return Ok(());
                    }
                    DeviceWaitResult::NotReady { serial, state } => {
                        return Err(CliError::UnexpectedError(format!(
                            "Device {serial} is not ready (state: {state})"
                        )));
                    }
                    DeviceWaitResult::NotFound => {
                        debug_println(
                            "ADB auto-connect not detected yet; resolving the connect service explicitly...",
                        );
                    }
                }
            }

            // Fallback for environments where ADB's own mDNS discovery did not
            // pick up the connect service: resolve it ourselves and connect by IP:port.
            let (address, debugging_port) = service.wait_for_connect(&device, guid.as_deref())?;
            debug_println(&format!(
                "Connect service resolved: address={}, debugging_port={}",
                address, debugging_port
            ));

            // Check once more in case auto-connect finished while browsing.
            if let Some(guid) = guid.as_deref() {
                match adb_wait_for_device(
                    |serial| serial_matches_guid(serial, guid),
                    Duration::ZERO,
                )? {
                    DeviceWaitResult::Connected(serial) => {
                        println!("Device connected ({serial})");
                        return Ok(());
                    }
                    DeviceWaitResult::NotReady { serial, state } => {
                        return Err(CliError::UnexpectedError(format!(
                            "Device {serial} is not ready (state: {state})"
                        )));
                    }
                    DeviceWaitResult::NotFound => {}
                }
            }

            adb_connect_device(address, debugging_port)?;
            let transport_serial = format!("{}:{}", address, debugging_port);
            match adb_wait_for_device(
                |serial| {
                    serial == transport_serial
                        || guid
                            .as_deref()
                            .is_some_and(|guid| serial_matches_guid(serial, guid))
                },
                Duration::from_secs(10),
            )? {
                DeviceWaitResult::Connected(serial) => {
                    println!("Device connected ({serial})");
                }
                DeviceWaitResult::NotReady { serial, state } => {
                    return Err(CliError::UnexpectedError(format!(
                        "Device {serial} is not ready (state: {state})"
                    )));
                }
                DeviceWaitResult::NotFound => {
                    return Err(CliError::UnexpectedError(format!(
                        "Timed out waiting for device {transport_serial} to come online"
                    )));
                }
            }
        }
    }

    Ok(())
}
