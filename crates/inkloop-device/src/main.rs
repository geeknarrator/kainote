mod app;
mod client;
mod hotkey;
mod launcher;

use anyhow::Result;
use clap::Parser;
use inkloop_protocol::DEFAULT_PORT;

use crate::app::App;
use crate::client::DaemonClient;

#[derive(Parser)]
#[command(
    name = "inkloop-device",
    about = "Fast Rust e-ink review & annotation UI for reMarkable 1 (and Mac simulator)"
)]
struct Cli {
    /// Companion daemon base URL (e.g. http://127.0.0.1:8787 on Mac or http://10.11.99.2:8787 on rM1 USB)
    #[arg(long)]
    server: Option<String>,

    /// Optional bearer token (or set INKLOOP_TOKEN)
    #[arg(long)]
    token: Option<String>,

    /// Mac simulator window scale divisor (2 = 702x936, 1 = native 1404x1872)
    #[arg(long, default_value_t = 2)]
    scale: usize,

    /// Run using the native reMarkable 1 /dev/fb0 + evdev driver (Linux only)
    #[arg(long)]
    rm1: bool,

    /// Show the Swiss Hardware boot OS selector (exits 10 for Inkloop, 20 for stock reMarkable OS)
    #[arg(long)]
    launcher: bool,

    /// Run background hardware chord listener (Left+Right buttons toggle Inkloop <-> reMarkable OS)
    #[arg(long)]
    hotkey_daemon: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.hotkey_daemon {
        return hotkey::run_hotkey_daemon();
    }

    if cli.launcher {
        let choice = if cli.rm1 {
            #[cfg(target_os = "linux")]
            {
                let mut backend = inkloop_hal::rm1::Rm1Backend::open()?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(not(target_os = "linux"))]
            {
                anyhow::bail!("--rm1 is only supported on Linux (reMarkable 1 hardware)");
            }
        } else {
            #[cfg(feature = "sim")]
            {
                let mut backend = inkloop_hal::sim::SimBackend::new(
                    "Inkloop — Boot Selector Simulator",
                    cli.scale,
                )?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(all(not(feature = "sim"), target_os = "linux"))]
            {
                let mut backend = inkloop_hal::rm1::Rm1Backend::open()?;
                launcher::run_boot_launcher(&mut backend)?
            }
            #[cfg(all(not(feature = "sim"), not(target_os = "linux")))]
            {
                anyhow::bail!(
                    "build with `--features sim` for the desktop simulator or cross-compile for Linux rM1"
                );
            }
        };
        std::process::exit(choice.exit_code());
    }
    let default_server = if cfg!(target_os = "linux") {
        // Default host IP over reMarkable 1 USB Ethernet (rM1 is 10.11.99.1, host Mac is 10.11.99.2)
        format!("http://10.11.99.2:{DEFAULT_PORT}")
    } else {
        format!("http://127.0.0.1:{DEFAULT_PORT}")
    };
    let server = cli
        .server
        .or_else(|| std::env::var("INKLOOP_SERVER").ok())
        .unwrap_or(default_server);
    let token = cli.token.or_else(|| std::env::var("INKLOOP_TOKEN").ok());

    let client = DaemonClient::new(&server, token);
    let mut app = App::new(client);

    if cli.rm1 {
        #[cfg(target_os = "linux")]
        {
            let mut backend = inkloop_hal::rm1::Rm1Backend::open()?;
            return app.run(&mut backend);
        }
        #[cfg(not(target_os = "linux"))]
        {
            anyhow::bail!("--rm1 is only supported on Linux (reMarkable 1 hardware)");
        }
    }

    #[cfg(feature = "sim")]
    {
        let mut backend =
            inkloop_hal::sim::SimBackend::new("Inkloop — reMarkable 1 Simulator", cli.scale)?;
        return app.run(&mut backend);
    }

    #[cfg(all(not(feature = "sim"), target_os = "linux"))]
    {
        let mut backend = inkloop_hal::rm1::Rm1Backend::open()?;
        return app.run(&mut backend);
    }

    #[cfg(all(not(feature = "sim"), not(target_os = "linux")))]
    {
        anyhow::bail!(
            "build with `--features sim` for the desktop simulator or cross-compile for Linux rM1"
        );
    }
}
