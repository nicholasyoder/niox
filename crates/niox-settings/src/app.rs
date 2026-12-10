//! The window: what it shows of nioxd and its config, and the edits made
//! in it.
//!
//! Everything comes from the [`link`](crate::link) as [`Update`]s and goes
//! back to it as [`Command`]s, so this is plain state and drawing, and the
//! tests drive it with channels in place of nioxd.
//!
//! A change being made (a port typed, a hotkey captured, the peer form)
//! is a [`Draft`] that keeps the config revision it started from, and
//! saving sends that revision. So a change started before the file
//! changed underneath it (a hand edit, another front end) is refused as
//! stale rather than silently applied to a file the user hasn't seen; the
//! draft says so meanwhile. A successful save from this window moves its
//! other drafts on to the new revision, since the only change between
//! the two was that save.

use std::sync::mpsc::{Receiver, Sender};

use eframe::egui::{self, Color32, RichText, Ui};
use niox_ipc::{
    AudioMode, ConfigView, Edit, PeerChanges, PeerConfig, PeerStatus, Refusal, Role, Setting,
    Status, Target,
};

use crate::keys;
use crate::link::{Command, Form, Update};

/// nioxd as the window last heard.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Nioxd {
    Connecting,
    Up(Status),
    /// Unreachable, and why.
    Down(String),
}

/// A change being made, against the config revision it started from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft<T> {
    value: T,
    revision: String,
}

/// Where a hotkey change is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Capture {
    Idle,
    /// nioxd is waiting for the keys; `revision` is the config's when it
    /// started.
    Waiting {
        revision: String,
    },
    /// Captured, to save or cancel.
    Got(Draft<Vec<u16>>),
}

/// The peer form, adding a peer or changing one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PeerForm {
    /// The peer being changed, as it was when the form opened; `None`
    /// when adding one.
    original: Option<PeerConfig>,
    peer: Draft<PeerConfig>,
}

/// The settings window's state.
#[derive(Debug)]
pub struct Settings {
    commands: Sender<Command>,
    updates: Receiver<Update>,
    nioxd: Nioxd,
    /// `None` until first read.
    config: Option<Result<ConfigView, String>>,
    port: Option<Draft<String>>,
    latency: Option<Draft<String>>,
    hotkey: Capture,
    peer_form: Option<PeerForm>,
    /// A peer whose removal is waiting to be confirmed.
    removing: Option<String>,
    /// The form whose edit is on its way to nioxd.
    busy: Option<Form>,
    /// The last edit refused, and the form it came from.
    refused: Option<(Form, Refusal)>,
}

impl Settings {
    pub fn new(commands: Sender<Command>, updates: Receiver<Update>) -> Self {
        Self {
            commands,
            updates,
            nioxd: Nioxd::Connecting,
            config: None,
            port: None,
            latency: None,
            hotkey: Capture::Idle,
            peer_form: None,
            removing: None,
            busy: None,
            refused: None,
        }
    }

    /// Takes in what the link has sent since the last frame.
    fn receive(&mut self) {
        while let Ok(update) = self.updates.try_recv() {
            self.update(update);
        }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Status(Ok(status)) => self.nioxd = Nioxd::Up(status),
            Update::Status(Err(why)) => self.nioxd = Nioxd::Down(why),
            Update::Config(config) => self.config = Some(config),
            Update::Edited {
                form,
                revision,
                result,
            } => {
                if self.busy.as_ref() == Some(&form) {
                    self.busy = None;
                }
                match result {
                    Ok(edited) => {
                        self.saved(&form);
                        self.rebase(&revision, &edited.revision);
                        if self.refused.as_ref().is_some_and(|(f, _)| *f == form) {
                            self.refused = None;
                        }
                    }
                    Err(refusal) => self.refused = Some((form, refusal)),
                }
            }
            Update::Hotkey(result) => {
                let Capture::Waiting { revision } = &self.hotkey else {
                    return;
                };
                match result {
                    Ok(keys) => {
                        self.hotkey = Capture::Got(Draft {
                            value: keys,
                            revision: revision.clone(),
                        });
                    }
                    Err(message) => {
                        self.hotkey = Capture::Idle;
                        self.refused = Some((Form::Hotkey, Refusal::from(message)));
                    }
                }
            }
        }
    }

    /// Clears what `form` was changing, now that it's saved.
    fn saved(&mut self, form: &Form) {
        match form {
            Form::Port => self.port = None,
            Form::Latency => self.latency = None,
            Form::Hotkey => self.hotkey = Capture::Idle,
            Form::Peer => self.peer_form = None,
            Form::RemovePeer(name) => {
                if self.removing.as_ref() == Some(name) {
                    self.removing = None;
                }
            }
            Form::AudioEnabled | Form::AudioMode | Form::SkipPeer(_) => {}
        }
    }

    /// Moves drafts made against `from` on to `to`: this window's save
    /// changed the file from one to the other, and nothing else did.
    fn rebase(&mut self, from: &str, to: &str) {
        let mut revisions: Vec<&mut String> = Vec::new();
        revisions.extend(self.port.as_mut().map(|d| &mut d.revision));
        revisions.extend(self.latency.as_mut().map(|d| &mut d.revision));
        revisions.extend(self.peer_form.as_mut().map(|f| &mut f.peer.revision));
        match &mut self.hotkey {
            Capture::Idle => {}
            Capture::Waiting { revision } => revisions.push(revision),
            Capture::Got(draft) => revisions.push(&mut draft.revision),
        }
        for revision in revisions {
            if revision == from {
                *revision = to.to_owned();
            }
        }
    }

    fn send(&mut self, form: Form, revision: &str, edits: Vec<Edit>) {
        if self.refused.as_ref().is_some_and(|(f, _)| *f == form) {
            self.refused = None;
        }
        let command = Command::Edit {
            form: form.clone(),
            revision: revision.to_owned(),
            edits,
        };
        if self.commands.send(command).is_ok() {
            self.busy = Some(form);
        }
    }

    /// Draws the window. Once there's something to show beyond
    /// "Connecting", returns how much taller (or, negative, shorter) it
    /// would need to be to show everything without scrolling.
    pub fn ui(&mut self, ui: &mut Ui) -> Option<f32> {
        self.receive();
        let shown = egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| self.contents(ui));
        let settled = match &self.nioxd {
            Nioxd::Connecting => false,
            Nioxd::Down(_) => true,
            Nioxd::Up(_) => self.config.is_some(),
        };
        settled.then(|| shown.content_size.y - shown.inner_rect.height())
    }

    fn contents(&mut self, ui: &mut Ui) {
        let status = match &self.nioxd {
            Nioxd::Connecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting to nioxd…");
                });
                return;
            }
            Nioxd::Down(why) => {
                problem(ui, &format!("Can't reach nioxd: {why}"));
                ui.label(
                    "Check that nioxd is running (systemctl status nioxd) and that \
                     you're in the niox group.",
                );
                return;
            }
            Nioxd::Up(status) => status.clone(),
        };
        let config = match &self.config {
            None => None,
            Some(Ok(config)) => Some(config.clone()),
            Some(Err(why)) => {
                problem(ui, &format!("Can't read nioxd's config: {why}"));
                None
            }
        };

        section(ui, "This machine", |ui| {
            self.machine(ui, &status, config.as_ref());
        });
        if let Some(config) = &config {
            section(ui, "Peers", |ui| self.peers(ui, &status, config));
            section(ui, "Hotkey", |ui| self.hotkey(ui, &status, config));
            section(ui, "Audio", |ui| {
                self.audio(ui, status.focus.is_some(), config);
            });
        }
    }

    /// This machine: its public key, port, and nioxd's version.
    fn machine(&mut self, ui: &mut Ui, status: &Status, config: Option<&ConfigView>) {
        egui::Grid::new("machine")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Public key");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&status.public_key).monospace());
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(status.public_key.clone());
                    }
                });
                ui.end_row();

                let label = ui.label("Port");
                match config {
                    Some(config) => self.port(ui, config, label.id),
                    None => {
                        ui.label(status.port.to_string());
                    }
                }
                ui.end_row();

                ui.label("nioxd");
                ui.label(&status.version);
                ui.end_row();

                ui.label("State");
                if status.enabled {
                    ui.label("on");
                } else {
                    ui.label("off — turn it on from the tray menu or `nioxctl on`");
                }
                ui.end_row();
            });
    }

    fn port(&mut self, ui: &mut Ui, config: &ConfigView, label: egui::Id) {
        let busy = self.busy.is_some();
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let mut text = match &self.port {
                    Some(draft) => draft.value.clone(),
                    None => config.port.to_string(),
                };
                let edit = ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut text).desired_width(70.0),
                );
                let edit = edit.labelled_by(label);
                if edit.changed() {
                    let revision = self.port.as_ref().map_or(&config.revision, |d| &d.revision);
                    self.port = Some(Draft {
                        value: text,
                        revision: revision.clone(),
                    });
                }
                if let Some(draft) = self.port.clone() {
                    let save = ui.add_enabled(!busy, egui::Button::new("Save"));
                    let submitted =
                        edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if save.clicked() || (submitted && !busy) {
                        match draft.value.trim().parse::<u16>() {
                            Ok(port) => self.send(
                                Form::Port,
                                &draft.revision,
                                vec![Edit::Set(Setting::Port(Some(port)))],
                            ),
                            Err(_) => {
                                self.refused = Some((
                                    Form::Port,
                                    Refusal::from("must be a number from 1 to 65535".to_owned()),
                                ));
                            }
                        }
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Revert")).clicked() {
                        self.port = None;
                        self.forget(&Form::Port);
                    }
                }
            });
            self.outcome(
                ui,
                &Form::Port,
                &["transport.port"],
                self.port.as_ref().map(|d| &d.revision),
                config,
            );
        });
    }

    /// The peers: a row each, and the form to add or change one.
    fn peers(&mut self, ui: &mut Ui, status: &Status, config: &ConfigView) {
        let busy = self.busy.is_some();
        let form_open = self.peer_form.is_some();
        if config.peers.is_empty() {
            ui.weak("No peers yet. Add the machines this one shares with.");
        } else {
            let has_clients = config.peers.iter().any(|p| p.role == Role::Client);
            egui::Grid::new("peers")
                .num_columns(if has_clients { 6 } else { 5 })
                .striped(true)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.strong("Name");
                    ui.strong("Address");
                    ui.strong("Role");
                    ui.strong("State");
                    if has_clients {
                        ui.strong("Skip")
                            .on_hover_text("Keep out of the hotkey's focus cycle");
                    }
                    ui.label("");
                    ui.end_row();
                    for peer in &config.peers {
                        let name = ui.label(RichText::new(&peer.name).strong());
                        ui.label(&peer.address);
                        ui.label(match peer.role {
                            Role::Client => "client",
                            Role::Host => "host",
                        });
                        let (state, tone) = peer_state(status, peer);
                        badge(ui, &state, tone);
                        if has_clients {
                            if peer.role == Role::Client {
                                let mut skip = peer.skip;
                                let free = !busy && !form_open;
                                let toggle = ui
                                    .add_enabled(free, egui::Checkbox::without_text(&mut skip))
                                    .labelled_by(name.id)
                                    .on_hover_text("Keep out of the hotkey's focus cycle");
                                if toggle.changed() {
                                    let edit = Edit::SetPeer {
                                        name: peer.name.clone(),
                                        changes: PeerChanges {
                                            skip: Some(skip),
                                            ..PeerChanges::default()
                                        },
                                    };
                                    self.send(
                                        Form::SkipPeer(peer.name.clone()),
                                        &config.revision,
                                        vec![edit],
                                    );
                                }
                            } else {
                                ui.label("");
                            }
                        }
                        ui.horizontal(|ui| {
                            if self.removing.as_ref() == Some(&peer.name) {
                                ui.label("Remove?");
                                if ui
                                    .add_enabled(!busy, egui::Button::new("Yes, remove"))
                                    .clicked()
                                {
                                    let edit = Edit::RemovePeer {
                                        name: peer.name.clone(),
                                    };
                                    self.send(
                                        Form::RemovePeer(peer.name.clone()),
                                        &config.revision,
                                        vec![edit],
                                    );
                                }
                                if ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked() {
                                    self.removing = None;
                                    self.forget(&Form::RemovePeer(peer.name.clone()));
                                }
                            } else {
                                let free = !busy && !form_open;
                                if ui.add_enabled(free, egui::Button::new("Edit")).clicked() {
                                    self.peer_form = Some(PeerForm {
                                        original: Some(peer.clone()),
                                        peer: Draft {
                                            value: peer.clone(),
                                            revision: config.revision.clone(),
                                        },
                                    });
                                    self.forget(&Form::Peer);
                                }
                                if ui.add_enabled(free, egui::Button::new("Remove")).clicked() {
                                    self.removing = Some(peer.name.clone());
                                }
                            }
                        });
                        ui.end_row();
                    }
                });
            let row_refusal = self
                .refused
                .as_ref()
                .and_then(|(form, refusal)| match form {
                    Form::RemovePeer(_) | Form::SkipPeer(_) => Some(refusal.clone()),
                    _ => None,
                });
            if let Some(refusal) = row_refusal {
                error(ui, &refusal_text(&refusal, &[], config));
            }
        }
        ui.add_space(6.0);
        if self.peer_form.is_some() {
            self.peer_form(ui, config);
        } else if ui
            .add_enabled(!busy, egui::Button::new("Add a peer…"))
            .clicked()
        {
            self.peer_form = Some(PeerForm {
                original: None,
                peer: Draft {
                    value: PeerConfig {
                        name: String::new(),
                        address: String::new(),
                        public_key: String::new(),
                        role: Role::Client,
                        skip: false,
                    },
                    revision: config.revision.clone(),
                },
            });
            self.forget(&Form::Peer);
        }
    }

    fn peer_form(&mut self, ui: &mut Ui, config: &ConfigView) {
        let Some(mut form) = self.peer_form.clone() else {
            return;
        };
        let busy = self.busy.is_some();
        let refusal = self
            .refused
            .as_ref()
            .filter(|(f, _)| *f == Form::Peer)
            .map(|(_, r)| r.clone());
        // The error for one of the form's fields, if it's about that one.
        let about = |suffix: &str| {
            refusal
                .as_ref()
                .filter(|r| peer_field(r.field.as_deref()) == Some(suffix))
                .map(|r| refusal_text(r, &[r.field.as_deref().unwrap_or_default()], config))
        };
        let mut save = false;
        let mut cancel = false;
        egui::Frame::group(ui.style())
            .fill(ui.visuals().window_fill)
            .corner_radius(6.0)
            .inner_margin(10.0)
            .show(ui, |ui| {
                ui.strong(match &form.original {
                    Some(peer) => format!("Change {}", peer.name),
                    None => "Add a peer".to_owned(),
                });
                ui.add_enabled_ui(!busy, |ui| {
                    egui::Grid::new("peer-form")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            let peer = &mut form.peer.value;
                            text_field(ui, "Name", &mut peer.name, 200.0, about("name"));
                            text_field(ui, "Address", &mut peer.address, 200.0, about("address"));
                            text_field(
                                ui,
                                "Public key",
                                &mut peer.public_key,
                                380.0,
                                about("public_key"),
                            );
                            ui.label("Role");
                            ui.vertical(|ui| {
                                ui.radio_value(
                                    &mut peer.role,
                                    Role::Client,
                                    "Client: this machine's keyboard and mouse drive it",
                                );
                                ui.radio_value(
                                    &mut peer.role,
                                    Role::Host,
                                    "Host: its keyboard and mouse drive this machine",
                                );
                                if let Some(text) = about("role") {
                                    error(ui, &text);
                                }
                            });
                            ui.end_row();
                            if peer.role == Role::Client {
                                ui.label("Focus cycle");
                                ui.vertical(|ui| {
                                    ui.checkbox(
                                        &mut peer.skip,
                                        "Skip when cycling with the hotkey",
                                    );
                                    if let Some(text) = about("skip") {
                                        error(ui, &text);
                                    }
                                });
                                ui.end_row();
                            }
                        });
                    ui.weak(
                        "The address is an IP or hostname, with a port if it isn't the \
                     default. The public key is the one shown on that machine.",
                    );
                    ui.horizontal(|ui| {
                        save = ui.button("Save").clicked();
                        cancel = ui.button("Cancel").clicked();
                        if busy {
                            ui.spinner();
                        }
                    });
                });
                if let Some(refusal) = &refusal
                    && !["name", "address", "public_key", "role", "skip"]
                        .contains(&peer_field(refusal.field.as_deref()).unwrap_or_default())
                {
                    error(ui, &refusal_text(refusal, &[], config));
                }
                if form.peer.revision != config.revision {
                    stale_note(ui);
                }
            });
        if cancel {
            self.peer_form = None;
            self.forget(&Form::Peer);
            return;
        }
        let revision = form.peer.revision.clone();
        let edit = save.then(|| peer_edit(&form));
        self.peer_form = Some(form);
        match edit {
            Some(Some(edit)) => self.send(Form::Peer, &revision, vec![edit]),
            // Saved with nothing changed.
            Some(None) => {
                self.peer_form = None;
                self.forget(&Form::Peer);
            }
            None => {}
        }
    }

    /// The hotkey, changed by capturing the new one.
    fn hotkey(&mut self, ui: &mut Ui, status: &Status, config: &ConfigView) {
        let busy = self.busy.is_some();
        let hosts_clients = status.focus.is_some();
        egui::Grid::new("hotkey")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Switch focus");
                keycaps(ui, &config.hotkey);
                ui.end_row();
            });
        if !hosts_clients {
            ui.weak("This machine hosts no clients, so it doesn't use a hotkey.");
            return;
        }
        match self.hotkey.clone() {
            Capture::Idle => {
                if ui
                    .add_enabled(!busy, egui::Button::new("Change…"))
                    .clicked()
                    && self.commands.send(Command::CaptureHotkey).is_ok()
                {
                    self.forget(&Form::Hotkey);
                    self.hotkey = Capture::Waiting {
                        revision: config.revision.clone(),
                    };
                }
            }
            Capture::Waiting { .. } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        "Press the new hotkey on this machine's keyboard: one key, or \
                         two with the first held.",
                    );
                });
            }
            Capture::Got(draft) => {
                ui.horizontal(|ui| {
                    ui.label("New hotkey:");
                    keycaps(ui, &draft.value);
                    if ui.add_enabled(!busy, egui::Button::new("Save")).clicked() {
                        let edit = Edit::Set(Setting::Hotkey(Some(draft.value.clone())));
                        self.send(Form::Hotkey, &draft.revision, vec![edit]);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked() {
                        self.hotkey = Capture::Idle;
                        self.forget(&Form::Hotkey);
                    }
                });
            }
        }
        let revision = match &self.hotkey {
            Capture::Got(draft) => Some(draft.revision.clone()),
            _ => None,
        };
        self.outcome(ui, &Form::Hotkey, &["km.hotkey"], revision.as_ref(), config);
    }

    /// Audio: on or off, and on a machine that hosts clients, the mode
    /// and the latency target (which are about playing clients' audio).
    fn audio(&mut self, ui: &mut Ui, hosts_clients: bool, config: &ConfigView) {
        let busy = self.busy.is_some();
        let audio = config.audio;
        ui.add_enabled_ui(!busy, |ui| {
            let mut enabled = audio.enabled;
            if ui
                .checkbox(&mut enabled, "Share audio with peers")
                .changed()
            {
                let edit = Edit::Set(Setting::AudioEnabled(Some(enabled)));
                self.send(Form::AudioEnabled, &config.revision, vec![edit]);
            }
        });
        self.outcome(ui, &Form::AudioEnabled, &["audio.enabled"], None, config);
        if !audio.enabled || !hosts_clients {
            return;
        }
        ui.add_enabled_ui(!busy, |ui| {
            ui.label("When clients send audio to this machine:");
            let mut mode = audio.mode;
            let mix = ui.radio_value(&mut mode, AudioMode::AlwaysMix, "Play every client's");
            let follow = ui.radio_value(
                &mut mode,
                AudioMode::FollowFocus,
                "Play only the client with keyboard and mouse focus",
            );
            if (mix.changed() || follow.changed()) && mode != audio.mode {
                let edit = Edit::Set(Setting::AudioMode(Some(mode)));
                self.send(Form::AudioMode, &config.revision, vec![edit]);
            }
        });
        self.outcome(ui, &Form::AudioMode, &["audio.mode"], None, config);

        ui.horizontal(|ui| {
            let label = ui.label("Latency (ms)");
            let mut text = match &self.latency {
                Some(draft) => draft.value.clone(),
                None => audio.latency_ms.to_string(),
            };
            let edit = ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut text).desired_width(60.0),
                )
                .labelled_by(label.id);
            if edit.changed() {
                let revision = self
                    .latency
                    .as_ref()
                    .map_or(&config.revision, |d| &d.revision);
                self.latency = Some(Draft {
                    value: text,
                    revision: revision.clone(),
                });
            }
            if let Some(draft) = self.latency.clone() {
                let submitted = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let save = ui.add_enabled(!busy, egui::Button::new("Save"));
                if save.clicked() || (submitted && !busy) {
                    match draft.value.trim().parse::<u64>() {
                        Ok(ms) => self.send(
                            Form::Latency,
                            &draft.revision,
                            vec![Edit::Set(Setting::AudioLatencyMs(Some(ms)))],
                        ),
                        Err(_) => {
                            self.refused = Some((
                                Form::Latency,
                                Refusal::from("must be a whole number of milliseconds".to_owned()),
                            ));
                        }
                    }
                }
                if ui.add_enabled(!busy, egui::Button::new("Revert")).clicked() {
                    self.latency = None;
                    self.forget(&Form::Latency);
                }
            }
        });
        ui.weak("How far behind clients' audio plays here, to ride out network hiccups.");
        let revision = self.latency.as_ref().map(|d| d.revision.clone());
        self.outcome(
            ui,
            &Form::Latency,
            &["audio.latency_ms"],
            revision.as_ref(),
            config,
        );
    }

    /// Under a form: its refusal, if the last one was its, and a note if
    /// its draft predates the file as it is now.
    fn outcome(
        &self,
        ui: &mut Ui,
        form: &Form,
        fields: &[&str],
        draft: Option<&String>,
        config: &ConfigView,
    ) {
        if let Some((f, refusal)) = &self.refused
            && f == form
        {
            error(ui, &refusal_text(refusal, fields, config));
        } else if draft.is_some_and(|r| *r != config.revision) {
            stale_note(ui);
        }
    }

    /// Drops `form`'s refusal, once what it was about is gone.
    fn forget(&mut self, form: &Form) {
        if self.refused.as_ref().is_some_and(|(f, _)| f == form) {
            self.refused = None;
        }
    }
}

/// The edit the peer form makes; `None` if nothing changed.
fn peer_edit(form: &PeerForm) -> Option<Edit> {
    let new = &form.peer.value;
    let trimmed = PeerConfig {
        name: new.name.trim().to_owned(),
        address: new.address.trim().to_owned(),
        public_key: new.public_key.trim().to_owned(),
        role: new.role,
        skip: new.role == Role::Client && new.skip,
    };
    let Some(old) = &form.original else {
        return Some(Edit::AddPeer { peer: trimmed });
    };
    let differs = |a: &String, b: &String| (a != b).then(|| a.clone());
    let changes = PeerChanges {
        name: differs(&trimmed.name, &old.name),
        address: differs(&trimmed.address, &old.address),
        public_key: differs(&trimmed.public_key, &old.public_key),
        role: (trimmed.role != old.role).then_some(trimmed.role),
        skip: (trimmed.skip != old.skip).then_some(trimmed.skip),
    };
    (changes != PeerChanges::default()).then(|| Edit::SetPeer {
        name: old.name.clone(),
        changes,
    })
}

/// Which of a peer's fields a config error names: `peer[1] ("desk").address`
/// is `address`.
fn peer_field(field: Option<&str>) -> Option<&str> {
    let field = field?;
    field
        .starts_with("peer[")
        .then(|| field.rsplit_once('.').map(|(_, f)| f))
        .flatten()
}

/// What to show for `refusal`, with other peers named as in `config`.
/// Shown next to one of `fields`, an error about it drops its prefix
/// naming the file and field.
fn refusal_text(refusal: &Refusal, fields: &[&str], config: &ConfigView) -> String {
    if refusal.stale {
        return "The config file changed since this change was started, so it wasn't \
                saved. Revert or cancel to see the file as it is now."
            .to_owned();
    }
    let text = match refusal.field.as_deref() {
        Some(field) if fields.contains(&field) => {
            let prefix = format!("{field}: ");
            match refusal.message.find(&prefix) {
                Some(at) => &refusal.message[at + prefix.len()..],
                None => &refusal.message,
            }
        }
        _ => &refusal.message,
    };
    name_peers(text, &config.peers)
}

/// `text` with each `peer[N]` that isn't followed by its name (as in
/// "duplicate of peer[1]") replaced by that peer's name. An edit adds a
/// peer after the others and changes one in place, so the numbers in its
/// errors are the peers' places in `peers`.
fn name_peers(text: &str, peers: &[PeerConfig]) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("peer[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "peer[".len()..];
        let numbered = after.split_once(']').and_then(|(n, tail)| {
            let peer = peers.get(n.parse::<usize>().ok()?)?;
            (!tail.starts_with(" (")).then_some((peer, tail))
        });
        match numbered {
            Some((peer, tail)) => {
                out.push_str(&format!("{:?}", peer.name));
                rest = tail;
            }
            None => {
                out.push_str("peer[");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// How a peer is doing, for its state's color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Off,
    Waiting,
    Up,
    /// Keyboard and mouse focus is involved.
    Focus,
}

/// How `peer` is doing, by nioxd's status.
fn peer_state(status: &Status, peer: &PeerConfig) -> (String, Tone) {
    let Some(live): Option<&PeerStatus> = status.peer(&peer.name) else {
        return ("not loaded yet".to_owned(), Tone::Waiting);
    };
    let focused_here = status.focus == Some(Target::Client(peer.name.clone()));
    let (text, tone) = match (live.role, live.connected) {
        (_, false) => ("disconnected", Tone::Off),
        (Role::Client, true) if focused_here => ("has focus", Tone::Focus),
        (Role::Client, true) if !live.is_ready() => ("connecting", Tone::Waiting),
        (Role::Client, true) if live.skip => ("connected, skipped", Tone::Up),
        (Role::Host, true) if live.focused => ("controlling this machine", Tone::Focus),
        (_, true) => ("connected", Tone::Up),
    };
    (text.to_owned(), tone)
}

/// `text` after a dot colored by `tone`.
fn badge(ui: &mut Ui, text: &str, tone: Tone) {
    let dark = ui.visuals().dark_mode;
    let color = match tone {
        Tone::Off => ui.visuals().weak_text_color(),
        Tone::Waiting if dark => Color32::from_rgb(0xe0, 0xa0, 0x30),
        Tone::Waiting => Color32::from_rgb(0xb0, 0x70, 0x00),
        Tone::Up if dark => Color32::from_rgb(0x50, 0xc8, 0x78),
        Tone::Up => Color32::from_rgb(0x1a, 0x8a, 0x40),
        Tone::Focus => ui.visuals().hyperlink_color,
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, color);
        ui.label(text);
    });
}

/// A titled group around `add`'s widgets, as wide as the window.
fn section(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(6.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(15.0));
            ui.add_space(4.0);
            add(ui);
        });
    ui.add_space(8.0);
}

/// The keys of a hotkey as keycaps, joined by "+".
fn keycaps(ui: &mut Ui, codes: &[u16]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (i, &code) in codes.iter().enumerate() {
            if i > 0 {
                ui.label("+");
            }
            egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(keys::name(code)).strong());
                });
        }
    });
}

/// A labelled text field in a two-column grid, with `error` under it.
fn text_field(
    ui: &mut Ui,
    label: &str,
    value: &mut String,
    width: f32,
    error_text: Option<String>,
) {
    let label = ui.label(label);
    ui.vertical(|ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(width))
            .labelled_by(label.id);
        if let Some(text) = error_text {
            error(ui, &text);
        }
    });
    ui.end_row();
}

fn error(ui: &mut Ui, text: &str) {
    let color = ui.visuals().error_fg_color;
    ui.label(RichText::new(text).color(color));
}

fn problem(ui: &mut Ui, text: &str) {
    egui::Frame::group(ui.style()).show(ui, |ui| error(ui, text));
}

fn stale_note(ui: &mut Ui) {
    ui.label(
        RichText::new(
            "The config file changed after this change was started; saving it will be \
             refused.",
        )
        .color(Color32::from_rgb(0xc0, 0x80, 0x00)),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver, Sender};

    use egui::accesskit::Role as A11y;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use niox_ipc::protocol::PROTOCOL_VERSION;
    use niox_ipc::{AudioSettings, Edited};

    use super::*;

    struct Test {
        harness: Harness<'static, Settings>,
        updates: Sender<Update>,
        commands: Receiver<Command>,
    }

    impl Test {
        /// A window that has heard nothing yet.
        fn new() -> Self {
            let (commands, sent) = mpsc::channel();
            let (updates, received) = mpsc::channel();
            let harness = Harness::builder()
                .with_size([900.0, 1000.0])
                .build_ui_state(
                    |ui, s: &mut Settings| {
                        s.ui(ui);
                    },
                    Settings::new(commands, received),
                );
            Self {
                harness,
                updates,
                commands: sent,
            }
        }

        /// A window showing `status()` and `config("r1")`.
        fn up() -> Self {
            let mut t = Self::new();
            t.send(Update::Status(Ok(status())));
            t.send(Update::Config(Ok(config("r1"))));
            t
        }

        fn send(&mut self, update: Update) {
            self.updates.send(update).unwrap();
            self.step();
        }

        fn click(&mut self, label: &str) {
            self.harness
                .get_by_role_and_label(A11y::Button, label)
                .click();
            self.step();
        }

        /// Replaces the text in the field labelled `label`.
        fn type_into(&mut self, label: &str, text: &str) {
            let field = self.harness.get_by_role_and_label(A11y::TextInput, label);
            field.focus();
            self.step();
            self.harness
                .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
            self.step();
            self.harness
                .get_by_role_and_label(A11y::TextInput, label)
                .type_text(text);
            self.step();
        }

        /// A few frames: not `run`, which waits for a spinner to settle.
        fn step(&mut self) {
            self.harness.run_steps(4);
        }

        /// The text in the field labelled `label`.
        fn value(&self, label: &str) -> String {
            self.harness
                .get_by_role_and_label(A11y::TextInput, label)
                .value()
                .unwrap_or_default()
        }

        fn shows(&self, text: &str) -> bool {
            self.harness.query_by_label_contains(text).is_some()
        }

        fn sent(&self) -> Option<Command> {
            self.commands.try_recv().ok()
        }

        fn edit(&self) -> (Form, String, Vec<Edit>) {
            match self.sent() {
                Some(Command::Edit {
                    form,
                    revision,
                    edits,
                }) => (form, revision, edits),
                other => panic!("expected an edit, got {other:?}"),
            }
        }
    }

    fn status() -> Status {
        Status {
            version: "0.2.2".into(),
            protocol: PROTOCOL_VERSION,
            public_key: "HOSTKEY".into(),
            port: 4777,
            enabled: true,
            focus: Some(Target::Host),
            peers: vec![PeerStatus {
                name: "desk".into(),
                address: "10.0.0.2".into(),
                role: Role::Client,
                connected: false,
                in_focus_cycle: false,
                ready: false,
                skip: false,
                focused: false,
            }],
            audio: AudioSettings::default(),
        }
    }

    fn desk() -> PeerConfig {
        PeerConfig {
            name: "desk".into(),
            address: "10.0.0.2".into(),
            public_key: "DESKKEY".into(),
            role: Role::Client,
            skip: false,
        }
    }

    fn config(revision: &str) -> ConfigView {
        ConfigView {
            revision: revision.into(),
            port: 4777,
            hotkey: vec![125, 41],
            enabled: true,
            audio: AudioSettings::default(),
            peers: vec![desk()],
        }
    }

    fn edited(form: Form, from: &str, to: &str) -> Update {
        Update::Edited {
            form,
            revision: from.into(),
            result: Ok(Edited {
                revision: to.into(),
                changes: vec![],
            }),
        }
    }

    fn refused(form: Form, from: &str, refusal: Refusal) -> Update {
        Update::Edited {
            form,
            revision: from.into(),
            result: Err(refusal),
        }
    }

    #[test]
    fn connecting_then_unreachable() {
        let mut t = Test::new();
        t.step();
        assert!(t.shows("Connecting to nioxd"));
        t.send(Update::Status(Err(
            "connecting to /run/niox/niox.sock: denied".into(),
        )));
        assert!(t.shows("Can't reach nioxd: connecting to /run/niox/niox.sock: denied"));
        assert!(!t.shows("Public key"));
    }

    #[test]
    fn shows_the_machine_peers_hotkey_and_audio() {
        let t = Test::up();
        assert!(t.shows("HOSTKEY"));
        assert_eq!(t.value("Port"), "4777");
        assert!(t.shows("10.0.0.2"));
        assert!(t.shows("disconnected"));
        assert!(t.shows("Left Meta") && t.shows("Grave"));
        assert!(t.shows("Share audio with peers"));
        assert_eq!(t.value("Latency (ms)"), "200");
    }

    #[test]
    fn copies_the_public_key() {
        let mut t = Test::up();
        t.harness
            .get_by_role_and_label(A11y::Button, "Copy")
            .click();
        t.harness.step();
        let copied = t
            .harness
            .output()
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(text) if text == "HOSTKEY"));
        assert!(copied);
    }

    #[test]
    fn status_events_repaint_the_peers() {
        let mut t = Test::up();
        let mut status = status();
        status.peers[0].connected = true;
        status.peers[0].ready = true;
        status.peers[0].in_focus_cycle = true;
        t.send(Update::Status(Ok(status.clone())));
        assert!(t.shows("connected"));
        assert!(!t.shows("disconnected"));
        status.peers[0].skip = true;
        status.peers[0].in_focus_cycle = false;
        t.send(Update::Status(Ok(status.clone())));
        assert!(t.shows("connected, skipped"));
        status.focus = Some(Target::Client("desk".into()));
        t.send(Update::Status(Ok(status)));
        assert!(t.shows("has focus"));
    }

    #[test]
    fn toggles_peer_skip_in_the_table_and_in_the_form() {
        let mut t = Test::up();
        t.harness
            .get_by_role_and_label(A11y::CheckBox, "desk")
            .click();
        t.step();
        assert_eq!(
            t.edit(),
            (
                Form::SkipPeer("desk".into()),
                "r1".into(),
                vec![Edit::SetPeer {
                    name: "desk".into(),
                    changes: PeerChanges {
                        skip: Some(true),
                        ..PeerChanges::default()
                    },
                }]
            )
        );
        t.send(edited(Form::SkipPeer("desk".into()), "r1", "r2"));
        let mut c2 = config("r2");
        c2.peers[0].skip = true;
        t.send(Update::Config(Ok(c2)));

        // Editing the peer shows the checkbox and lets it be cleared.
        t.click("Edit");
        t.harness
            .get_by_role_and_label(A11y::CheckBox, "Skip when cycling with the hotkey")
            .click();
        t.step();
        t.click("Save");
        assert_eq!(
            t.edit(),
            (
                Form::Peer,
                "r2".into(),
                vec![Edit::SetPeer {
                    name: "desk".into(),
                    changes: PeerChanges {
                        skip: Some(false),
                        ..PeerChanges::default()
                    },
                }]
            )
        );
    }

    #[test]
    fn adds_a_peer() {
        let mut t = Test::up();
        t.click("Add a peer…");
        t.type_into("Name", "laptop");
        t.type_into("Address", " laptop.lan ");
        t.type_into("Public key", "LAPTOPKEY");
        t.click("Save");
        assert_eq!(
            t.edit(),
            (
                Form::Peer,
                "r1".into(),
                vec![Edit::AddPeer {
                    peer: PeerConfig {
                        name: "laptop".into(),
                        address: "laptop.lan".into(),
                        public_key: "LAPTOPKEY".into(),
                        role: Role::Client,
                        skip: false,
                    }
                }]
            )
        );

        // nioxd's error shows by the field it names.
        t.send(refused(
            Form::Peer,
            "r1",
            Refusal {
                message: "invalid config /etc/niox/niox.toml: peer[1] (\"laptop\").public_key: \
                          not valid base64"
                    .into(),
                field: Some("peer[1] (\"laptop\").public_key".into()),
                stale: false,
            },
        ));
        assert!(t.harness.query_by_label("not valid base64").is_some());

        t.type_into("Public key", "GOODKEY");
        t.click("Save");
        t.edit();
        t.send(edited(Form::Peer, "r1", "r2"));
        // The form closes.
        assert!(
            t.harness
                .query_by_role_and_label(A11y::TextInput, "Name")
                .is_none()
        );
        assert!(!t.shows("not valid base64"));
    }

    #[test]
    fn changes_only_what_was_changed_in_a_peer() {
        let mut t = Test::up();
        t.click("Edit");
        assert!(t.shows("Change desk"));
        t.harness
            .get_by_role_and_label(
                A11y::RadioButton,
                "Host: its keyboard and mouse drive this machine",
            )
            .click();
        t.step();
        t.click("Save");
        assert_eq!(
            t.edit().2,
            [Edit::SetPeer {
                name: "desk".into(),
                changes: PeerChanges {
                    role: Some(Role::Host),
                    ..PeerChanges::default()
                }
            }]
        );
    }

    #[test]
    fn removes_a_peer_once_confirmed() {
        let mut t = Test::up();
        t.click("Remove");
        assert!(t.sent().is_none());
        t.click("Yes, remove");
        assert_eq!(
            t.edit(),
            (
                Form::RemovePeer("desk".into()),
                "r1".into(),
                vec![Edit::RemovePeer {
                    name: "desk".into()
                }]
            )
        );
    }

    #[test]
    fn sets_the_hotkey_by_capture() {
        let mut t = Test::up();
        t.click("Change…");
        assert_eq!(t.sent(), Some(Command::CaptureHotkey));
        assert!(t.shows("Press the new hotkey"));
        t.send(Update::Hotkey(Ok(vec![29, 56])));
        assert!(t.shows("Left Ctrl") && t.shows("Left Alt"));
        t.click("Save");
        assert_eq!(
            t.edit(),
            (
                Form::Hotkey,
                "r1".into(),
                vec![Edit::Set(Setting::Hotkey(Some(vec![29, 56])))]
            )
        );
        t.send(edited(Form::Hotkey, "r1", "r2"));
        assert!(
            t.harness
                .query_by_role_and_label(A11y::Button, "Change…")
                .is_some()
        );
    }

    #[test]
    fn a_capture_that_times_out_says_so() {
        let mut t = Test::up();
        t.click("Change…");
        t.sent();
        t.send(Update::Hotkey(Err(
            "no key combination was pressed within 10s".into(),
        )));
        assert!(t.shows("no key combination was pressed"));
        assert!(
            t.harness
                .query_by_role_and_label(A11y::Button, "Change…")
                .is_some()
        );
    }

    #[test]
    fn no_hotkey_change_without_clients() {
        let mut t = Test::new();
        let mut status = status();
        status.focus = None;
        t.send(Update::Status(Ok(status)));
        t.send(Update::Config(Ok(config("r1"))));
        assert!(t.shows("hosts no clients"));
        assert!(
            t.harness
                .query_by_role_and_label(A11y::Button, "Change…")
                .is_none()
        );
    }

    #[test]
    fn toggles_audio() {
        let mut t = Test::up();
        t.harness
            .get_by_role_and_label(
                A11y::RadioButton,
                "Play only the client with keyboard and mouse focus",
            )
            .click();
        t.step();
        assert_eq!(
            t.edit(),
            (
                Form::AudioMode,
                "r1".into(),
                vec![Edit::Set(Setting::AudioMode(Some(AudioMode::FollowFocus)))]
            )
        );
        t.send(edited(Form::AudioMode, "r1", "r2"));
        t.harness.get_by_label("Share audio with peers").click();
        t.step();
        assert_eq!(t.edit().2, [Edit::Set(Setting::AudioEnabled(Some(false)))]);
    }

    #[test]
    fn a_validation_error_shows_by_its_field() {
        let mut t = Test::up();
        t.type_into("Latency (ms)", "5");
        t.click("Save");
        assert_eq!(
            t.edit(),
            (
                Form::Latency,
                "r1".into(),
                vec![Edit::Set(Setting::AudioLatencyMs(Some(5)))]
            )
        );
        t.send(refused(
            Form::Latency,
            "r1",
            Refusal {
                message: "invalid config /etc/niox/niox.toml: audio.latency_ms: 5 is out of \
                          range (10..=2000)"
                    .into(),
                field: Some("audio.latency_ms".into()),
                stale: false,
            },
        ));
        assert!(
            t.harness
                .query_by_label("5 is out of range (10..=2000)")
                .is_some()
        );
        // Not a number never reaches nioxd.
        t.type_into("Latency (ms)", "abc");
        t.click("Save");
        assert!(t.sent().is_none());
        assert!(t.shows("whole number"));
    }

    #[test]
    fn a_change_started_before_a_hand_edit_is_refused() {
        let mut t = Test::up();
        t.type_into("Port", "4800");
        // The file is edited by hand meanwhile.
        let mut newer = config("r2");
        newer.port = 4790;
        t.send(Update::Config(Ok(newer)));
        assert!(t.shows("saving it will be refused"));
        assert_eq!(t.value("Port"), "4800");
        t.click("Save");
        assert_eq!(
            t.edit(),
            (
                Form::Port,
                "r1".into(),
                vec![Edit::Set(Setting::Port(Some(4800)))]
            )
        );
        t.send(refused(
            Form::Port,
            "r1",
            Refusal {
                message: "/etc/niox/niox.toml has changed since this edit was made".into(),
                field: None,
                stale: true,
            },
        ));
        assert!(t.shows("so it wasn't saved"));
        t.click("Revert");
        assert_eq!(t.value("Port"), "4790");
        assert!(!t.shows("wasn't saved"));
    }

    #[test]
    fn a_save_here_keeps_other_changes_current() {
        let mut t = Test::up();
        t.type_into("Port", "4800");
        t.harness
            .get_by_role_and_label(
                A11y::RadioButton,
                "Play only the client with keyboard and mouse focus",
            )
            .click();
        t.step();
        t.edit();
        t.send(edited(Form::AudioMode, "r1", "r2"));
        t.send(Update::Config(Ok(config("r2"))));
        assert!(!t.shows("saving it will be refused"));
        t.click("Save");
        assert_eq!(t.edit().1, "r2");
    }

    #[test]
    fn an_unreadable_config_still_shows_the_key() {
        let mut t = Test::new();
        t.send(Update::Status(Ok(status())));
        t.send(Update::Config(Err(
            "invalid config: audio.mode: unknown mode".into(),
        )));
        assert!(t.shows("Can't read nioxd's config: invalid config"));
        assert!(t.shows("HOSTKEY"));
        assert!(!t.shows("Peers"));
    }

    #[test]
    fn errors_name_other_peers() {
        let peers = [
            desk(),
            PeerConfig {
                name: "laptop".into(),
                ..desk()
            },
        ];
        assert_eq!(
            name_peers("10.0.0.2:4777 is already used by peer[1]", &peers),
            "10.0.0.2:4777 is already used by \"laptop\""
        );
        assert_eq!(
            name_peers("peer[2] (\"x\").name: duplicate of peer[0]", &peers),
            "peer[2] (\"x\").name: duplicate of \"desk\""
        );
        assert_eq!(name_peers("peer[9] and peer[", &peers), "peer[9] and peer[");
    }

    #[test]
    fn audio_mode_and_latency_only_where_clients_play() {
        let mut t = Test::new();
        let mut status = status();
        status.focus = None;
        t.send(Update::Status(Ok(status)));
        t.send(Update::Config(Ok(config("r1"))));
        assert!(t.shows("Share audio with peers"));
        assert!(!t.shows("Play every client's"));
        assert!(
            t.harness
                .query_by_role_and_label(A11y::TextInput, "Latency (ms)")
                .is_none()
        );
    }

    #[test]
    fn peer_fields_from_errors() {
        assert_eq!(
            peer_field(Some("peer[1] (\"a.b\").address")),
            Some("address")
        );
        assert_eq!(peer_field(Some("peer[0].name")), Some("name"));
        assert_eq!(peer_field(Some("audio.mode")), None);
        assert_eq!(peer_field(None), None);
    }
}
