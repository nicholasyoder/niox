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
mod fit;
mod keys;
mod link;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Context as _;
use clap::Parser;
use eframe::egui;
use nix::fcntl::{Flock, FlockArg};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::app::Settings;
use crate::fit::Fit;

/// The Wayland app_id (and X11 class), matching niox-settings.desktop.
const APP_ID: &str = "niox-settings";
/// The window's width, enough for a public key and the peer table. Its
/// height follows its contents ([`fit`]).
const WIDTH: f32 = 640.0;
/// The tallest the window grows on its own when the screen's size is
/// unknown (Wayland doesn't say).
const MAX_HEIGHT: f32 = 760.0;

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
            .with_inner_size([WIDTH, 560.0])
            .with_min_inner_size([480.0, fit::MIN_HEIGHT]),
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
            Ok(Box::new(Window {
                settings: Settings::new(commands, updates),
                fit: Fit::default(),
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
    .context("running the window")
}

struct Window {
    settings: Settings,
    fit: Fit,
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let extra = egui::CentralPanel::default()
            .show(ui, |ui| self.settings.ui(ui))
            .inner;
        let ctx = ui.ctx();
        // The window's own size: its inner_rect is unknown on Wayland,
        // where a window has no position.
        let (size, monitor) = ctx.input(|i| (i.viewport_rect().size(), i.viewport().monitor_size));
        let max = monitor.map_or(MAX_HEIGHT, |m| m.y * 0.8);
        if let Some(height) = self.fit.step(size.y, extra, max, Instant::now()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(size.x, height)));
        }
        if self.fit.waiting() {
            ctx.request_repaint_after(fit::RETRY);
        }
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
