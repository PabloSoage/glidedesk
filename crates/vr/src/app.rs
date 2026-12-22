//! The command line.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use driver_glidedesk::config;
use glidedesk_client::trust::{self, Trust};
use glidedesk_proto::vr::{DEFAULT_PORT, StreamSettings};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::headset::{Device, Simulated};
use crate::session;
use crate::steamvr::SteamVr;

/// VR games rendered by another computer: SteamVR runs there, the headset is here.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Without one, asks what this computer does.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// On the computer with the headset: play what the other one renders.
    Connect(Connect),
    /// On the computer that renders: set up its SteamVR.
    Host {
        #[command(subcommand)]
        command: Host,
    },
}

#[derive(Subcommand)]
enum Host {
    /// Add the driver to SteamVR and choose a password.
    Install {
        /// Part of the name of the GPU that renders and encodes (the largest NVIDIA one
        /// otherwise).
        #[arg(long, default_value = "")]
        gpu: String,
        #[arg(long)]
        port: Option<u16>,
        /// Speed of the slowest cable on the way, in Mbit/s, less some room.
        #[arg(long)]
        send_mbps: Option<u32>,
        #[arg(
            long,
            env = "GLIDEDESK_VR_PASSWORD",
            hide_env_values = true,
            hide = true
        )]
        password: Option<String>,
    },
    /// Take the driver out of SteamVR.
    Uninstall,
    /// Send a moving test picture instead of SteamVR's: to try the network and the headset.
    Test,
}

#[derive(Args)]
struct Connect {
    /// The computer that renders (the last one, if left out).
    host: Option<String>,
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    #[arg(
        long,
        env = "GLIDEDESK_VR_PASSWORD",
        hide_env_values = true,
        hide = true
    )]
    password: Option<String>,
    /// SHA-256 fingerprint of the other computer's certificate.
    #[arg(long)]
    fingerprint: Option<String>,
    /// Most bits per second, in Mbit/s.
    #[arg(long, default_value_t = 200)]
    bitrate: u32,
    /// Resolution of each eye, in percent of the headset's normal one.
    #[arg(long, default_value_t = 100)]
    resolution: u32,
    /// Sharpness kept at the edges of the view, in percent (100: the whole picture sharp,
    /// about twice the pixels to encode and decode).
    #[arg(long, default_value_t = 45)]
    edges: u32,
    /// 8-bit colour: for GPUs that decode no 10-bit HEVC.
    #[arg(long)]
    eight_bit: bool,
    /// Leave the sound on the other computer.
    #[arg(long)]
    mute: bool,
    /// No headset: a simulated one that looks around, and measurements.
    #[arg(long)]
    simulate: bool,
    /// Refresh rate of the simulated headset.
    #[arg(long, default_value_t = 90.0)]
    refresh: f32,
    /// GPU of the simulated headset (part of its name).
    #[arg(long, default_value = "")]
    gpu: String,
    /// Stop after this many seconds.
    #[arg(long)]
    seconds: Option<u64>,
    /// Save the last picture shown (PNG).
    #[arg(long)]
    save: Option<PathBuf>,
    /// Lose this percentage of the packets, to see what happens.
    #[arg(long, default_value_t = 0.0, hide = true)]
    drop: f32,
}

/// What `connect` remembers.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Remembered {
    last: String,
    /// `host:port` to the fingerprint of its certificate.
    known: std::collections::BTreeMap<String, String>,
}

impl Remembered {
    fn path() -> PathBuf {
        config::dir().join("vr-connect.toml")
    }

    fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(config::dir())?;
        std::fs::write(Self::path(), toml::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub fn ask(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

pub fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_env("GLIDEDESK_LOG")
        .unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let cli = Cli::parse();
    // Started with a double click: the window would close before anything can be read.
    let clicked = cli.command.is_none() && std::io::stdin().is_terminal();
    let r = match cli.command {
        Some(c) => run(c),
        None => guide(),
    };
    let code = match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    };
    if clicked {
        let _ = ask("Press Enter to close.");
    }
    code
}

/// For whoever opens the program with nothing on the command line.
fn guide() -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("say what to do: connect or host (--help)");
    }
    println!("glidedesk VR {}\n", env!("CARGO_PKG_VERSION"));
    println!("  1. The headset is plugged into this computer: connect to the one that renders");
    println!("  2. This computer renders the games: add glidedesk to its SteamVR");
    println!("  3. Take glidedesk out of this computer's SteamVR");
    match ask("1, 2 or 3?")?.as_str() {
        "1" => {
            let last = Remembered::load().last;
            let hint = if last.is_empty() {
                String::new()
            } else {
                format!(" [{last}]")
            };
            let host = ask(&format!(
                "Name or address of the computer that renders{hint}:"
            ))?;
            let mut args = vec!["glidedesk-vr".to_owned(), "connect".to_owned()];
            if !host.is_empty() {
                args.push(host);
            }
            run(Cli::try_parse_from(args)?.command.context("no command")?)
        }
        "2" => run(Command::Host {
            command: Host::Install {
                gpu: String::new(),
                port: None,
                send_mbps: None,
                password: None,
            },
        }),
        "3" => run(Command::Host {
            command: Host::Uninstall,
        }),
        _ => bail!("nothing done"),
    }
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Connect(c) => connect(c),
        Command::Host { command } => match command {
            Host::Install {
                gpu,
                port,
                send_mbps,
                password,
            } => crate::setup::install(gpu, port, send_mbps, password),
            Host::Uninstall => crate::setup::uninstall(),
            Host::Test => crate::pattern::serve(),
        },
    }
}

fn connect(c: Connect) -> Result<()> {
    let mut remembered = Remembered::load();
    let host = match c.host {
        Some(h) => h,
        None if !remembered.last.is_empty() => remembered.last.clone(),
        None => bail!("which computer? glidedesk-vr connect <host>"),
    };
    let name = format!("{host}:{}", c.port);
    let trust = if let Some(f) = &c.fingerprint {
        Trust {
            pinned: Some(trust::parse_fingerprint(f).map_err(anyhow::Error::msg)?),
            confirm: None,
        }
    } else if let Some(f) = remembered.known.get(&name) {
        Trust {
            pinned: Some(trust::parse_fingerprint(f).map_err(anyhow::Error::msg)?),
            confirm: None,
        }
    } else {
        let name = name.clone();
        Trust {
            pinned: None,
            confirm: Some(Arc::new(move |fp| {
                println!(
                    "First connection to {name}. The fingerprint of its certificate is\n  {}",
                    trust::hex(fp)
                );
                println!("(the other computer shows it with: glidedesk-vr host install)");
                std::io::stdin().is_terminal()
                    && ask("Is it the right computer? (y/n)").is_ok_and(|a| {
                        matches!(a.to_lowercase().as_str(), "y" | "yes" | "s" | "si" | "sí")
                    })
            })),
        }
    };
    let password = match c.password {
        Some(p) => p,
        None => rpassword::prompt_password(format!("Password of {host}: "))?,
    };

    let device: Arc<dyn Device> = if c.simulate {
        Arc::new(Simulated::new(c.refresh))
    } else {
        Arc::new(SteamVr::new()?)
    };
    let headset = device.headset();
    info!(
        headset.manufacturer,
        headset.model, headset.refresh, "Headset"
    );
    // The Index's own 100 %. SteamVR's recommendation depends on how fast this computer's
    // GPU is, and it is not the one that renders.
    let normal = if headset.model.contains("Index") {
        [2016, 2240]
    } else {
        headset.render
    };
    let scale = c.resolution.clamp(30, 200) as f32 / 100.0;
    let opts = session::Options {
        port: c.port,
        password,
        trust,
        stream: StreamSettings {
            eye: normal.map(|v| (v as f32 * scale) as u32),
            edge: c.edges.clamp(20, 100) as f32 / 100.0,
            center: 0.45,
            max_bitrate: c.bitrate.clamp(20, 1000) * 1_000_000,
            ten_bit: !c.eight_bit,
        },
        gpu: c.gpu,
        sound: !c.mute,
        seconds: c.seconds,
        save: c.save,
        drop: c.drop / 100.0,
        host: host.clone(),
    };
    session::run(&opts, device, |fp| {
        remembered.last = host;
        remembered.known.insert(name, trust::hex(fp));
        if let Err(e) = remembered.save() {
            tracing::warn!(error = format!("{e:#}"), "Not remembering this computer");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
