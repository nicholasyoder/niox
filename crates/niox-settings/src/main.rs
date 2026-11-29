//! niox-settings: the settings window, an egui front end on nioxd's
//! control socket. See ARCHITECTURE.md, "Control plane".
//!
//! It shows this machine's public key and port, the peers, the hotkey,
//! and the audio settings, and changes them with `edit` requests: nioxd
//! is the only writer of its config, and its validation errors show next
//! to the field they're about. It subscribes for status, so it stays
//! current while open, and rereads the config every couple of seconds so
//! a hand edit shows too ([`link`]).
//!
//! The tray icon in niox-session starts it. One instance runs at a time:
//! a second launch finds the first's lock in `$XDG_RUNTIME_DIR` and
//! exits.

mod app;
mod keys;
mod link;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use eframe::egui;
use nix::fcntl::{Flock, FlockArg};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::app::Settings;

/// The Wayland app_id (and X11 class), matching niox-settings.desktop.
const APP_ID: &str = "niox-settings";

#[derive(Debug, Parser)]
#[command(version, about = "niox settings window")]
struct Args {
    /// nioxd's control socket.
    #[arg(long, value_name = "PATH", default_value = niox_ipc::DEFAULT_SOCKET)]
    socket: PathBuf,
}

fn main() -> anyhow::Result<()> {
    init_logging();
    let args = Args::parse();
    let Some(_lock) = single_instance() else {
        info!("the settings window is already open");
        return Ok(());
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title("niox Settings")
            .with_inner_size([720.0, 640.0])
            .with_min_inner_size([480.0, 360.0]),
        // Non-Latin peer names render from the system's fonts.
        system_font_fallback: true,
        ..eframe::NativeOptions::default()
    };
    eframe::run_native(
        APP_ID,
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let (commands, updates) = link::start(args.socket, move || ctx.request_repaint());
            Ok(Box::new(Window(Settings::new(commands, updates))))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
    .context("running the window")
}

struct Window(Settings);

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| self.0.ui(ui));
    }
}

/// Takes the instance lock, `$XDG_RUNTIME_DIR/niox-settings.lock`.
/// `None` if another instance holds it. Without a runtime dir there's no
/// lock, and nothing stops a second window.
fn single_instance() -> Option<Option<Flock<File>>> {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        warn!("XDG_RUNTIME_DIR isn't set; not checking for another window");
        return Some(None);
    };
    let path = PathBuf::from(dir).join("niox-settings.lock");
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => {
            warn!(
                "opening {}: {e}; not checking for another window",
                path.display()
            );
            return Some(None);
        }
    };
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Some(Some(lock)),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => None,
        Err((_, e)) => {
            warn!(
                "locking {}: {e}; not checking for another window",
                path.display()
            );
            Some(None)
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter);

    if std::env::var_os("JOURNAL_STREAM").is_some()
        && let Ok(journald) = tracing_journald::layer()
    {
        registry.with(journald).init();
        return;
    }
    registry
        .with(tracing_subscriber::fmt::layer().with_writer(io::stderr))
        .init();
}
