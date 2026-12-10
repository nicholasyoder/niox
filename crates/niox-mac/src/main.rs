//! niox-mac: niox's macOS client. One user-level process, with a menu bar
//! item, that plays a Linux host's keyboard and mouse as Quartz events
//! (see ARCHITECTURE.md, "macOS client"). There's no root service,
//! control socket, or settings window: the config is edited by this
//! binary's subcommands or by hand, and read at startup and whenever
//! niox is turned on from the menu, so changes apply then.
//!
//! Only `run` and the menu bar item are macOS-only. The config and
//! LaunchAgent subcommands and what the menu shows build anywhere, so
//! they're tested on Linux too.

mod agent;
mod config;
#[cfg(target_os = "macos")]
mod menubar;
#[cfg(target_os = "macos")]
mod run;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // The menu bar item's.
mod status;

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context as _;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(version, about = "niox's macOS client")]
struct Args {
    /// Config file to use instead of
    /// ~/Library/Application Support/niox/niox.toml.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// What to do; `run` if none, as when niox.app is opened.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the menu bar item, connect to the configured hosts, and play
    /// their keyboard and mouse (logs to stderr). The default.
    Run,
    /// Print this Mac's public key, creating the config and its key
    /// first if there's none.
    Pubkey,
    /// Add the host whose keyboard and mouse drive this Mac.
    AddHost {
        /// A name for the host, used in logs.
        name: String,
        /// Its address: an IP or hostname, with an optional `:port`.
        address: String,
        /// Its public key (`nioxctl pubkey` on the host).
        public_key: String,
    },
    /// Remove a host added with `add-host`.
    RemoveHost { name: String },
    /// Run niox-mac at login, as a LaunchAgent.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Install the LaunchAgent for this binary and start it.
    Install,
    /// Stop the LaunchAgent and remove it.
    Uninstall,
    /// Restart the LaunchAgent, e.g. to apply a config change, or start it
    /// again after Quit.
    Restart,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let result = home().and_then(|home| {
        let path = args.config.unwrap_or_else(|| niox_config::mac_path(&home));
        dispatch(args.command.unwrap_or(Command::Run), &home, path)
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Before logging is set up, or for a subcommand without any.
            let _ = writeln!(io::stderr(), "niox-mac: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(command: Command, home: &std::path::Path, path: PathBuf) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    match command {
        Command::Run => run(&path),
        Command::Pubkey => {
            let (key, created) = config::pubkey(&path)?;
            if created {
                writeln!(io::stderr(), "created {}", path.display())?;
            }
            writeln!(out, "{key}")?;
            Ok(())
        }
        Command::AddHost {
            name,
            address,
            public_key,
        } => {
            config::add_host(&path, name, address, public_key)?;
            writeln!(out, "{}", config::RESTART_HINT)?;
            Ok(())
        }
        Command::RemoveHost { name } => {
            config::remove_host(&path, name)?;
            writeln!(out, "{}", config::RESTART_HINT)?;
            Ok(())
        }
        Command::Agent { command } => {
            let agent = agent::Agent::new(home);
            match command {
                AgentCommand::Install => {
                    let exe = std::env::current_exe()
                        .and_then(|p| p.canonicalize())
                        .context("finding this binary")?;
                    agent.install(&exe, &path)?;
                    writeln!(
                        out,
                        "installed {}\nlogging to {}",
                        agent.plist().display(),
                        agent.log().display()
                    )?;
                }
                AgentCommand::Uninstall => agent.uninstall()?,
                AgentCommand::Restart => agent.restart()?,
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
fn run(path: &std::path::Path) -> anyhow::Result<()> {
    run::run(path)
}

#[cfg(not(target_os = "macos"))]
fn run(_path: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("`run` works only on macOS")
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME isn't set")
}
