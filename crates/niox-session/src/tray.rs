//! The tray icon: a StatusNotifierItem (`ksni`, D-Bus only, no GUI
//! toolkit) showing where focus is and whether nioxd is reachable, with a
//! menu to switch focus, mute clients, toggle follow-focus, turn niox
//! itself off and on, and open the settings window. While niox is off
//! the item stays registered — nioxd still answers the control socket
//! — showing only that it's off and the way back on.
//!
//! The item registers with the session bus's StatusNotifierWatcher. With
//! none (stock GNOME, a lingering user with no desktop) it waits, and the
//! icon appears once a tray host does; a host that restarts (plasmashell)
//! gets it again. Nothing here holds up the rest of niox-session: menu
//! actions go to a thread of their own ([`run_actions`]), and a tray that
//! can't start at all (no session bus) is logged and left out.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};

use ksni::blocking::{Handle, TrayMethods as _};
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, OfflineReason, ToolTip};
use niox_ipc::{AudioMode, Client, ClientError, Edit, PeerChanges, Role, Setting, Target};
use tracing::{debug, info, warn};

use crate::audio::Audio;
use crate::view::{Peer, View};

/// The settings window's binary, launched from the menu.
const SETTINGS: &str = "niox-settings";
/// The tray icon, from the hicolor theme; panels recolor it. (Not an
/// overlay for the states: Plasma draws a themed icon without one.)
const ICON: &str = "niox-symbolic";
/// While the keyboard and mouse in use drive this machine (its own, with
/// focus here rather than on a client, or a host's with its focus here):
/// the arrows in the palette's highlight color.
const ICON_FOCUSED: &str = "niox-focused-symbolic";
/// While nioxd can't be reached: faint.
const ICON_OFFLINE: &str = "niox-offline-symbolic";
/// While nioxd is on but niox is turned off: the arrows' shafts without
/// their heads, faint like the offline one.
const ICON_DISABLED: &str = "niox-disabled-symbolic";

/// What the tray shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Model {
    /// nioxd's state; `None` while it can't be reached.
    pub nioxd: Option<View>,
    /// Clients muted by hand.
    pub muted: BTreeSet<String>,
}

/// Something picked from the menu, for [`run_actions`] to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Focus(Target),
    Skip {
        peer: String,
        skip: bool,
    },
    Mute {
        peer: String,
        muted: bool,
    },
    AudioMode(AudioMode),
    /// Turn niox itself on or off (`[niox] enabled`).
    Enabled(bool),
    /// Open the settings window, with the tray host's XDG activation
    /// token if it gave one (so the window may take focus on Wayland).
    Settings {
        token: Option<String>,
    },
}

/// The running tray item, if it could start. Cheap to clone.
#[derive(Clone)]
pub struct Tray {
    handle: Option<Handle<Item>>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray")
            .field("running", &self.handle.is_some())
            .finish()
    }
}

impl Tray {
    /// Registers the tray item, sending what's picked from its menu to
    /// `actions`.
    pub fn start(actions: Sender<Action>) -> Self {
        let item = Item {
            model: Model::default(),
            actions,
        };
        // A missing watcher isn't an error: the item waits for one.
        match item.assume_sni_available(true).spawn() {
            Ok(handle) => {
                debug!("tray item registered");
                Self {
                    handle: Some(handle),
                }
            }
            Err(e) => {
                warn!("no tray icon: {e}");
                Self { handle: None }
            }
        }
    }

    /// No tray item: tests.
    #[cfg(test)]
    pub fn none() -> Self {
        Self { handle: None }
    }

    /// Shows nioxd's state (`None`: unreachable).
    pub fn set_view(&self, view: Option<&View>) {
        self.update(|m| {
            if m.nioxd.as_ref() != view {
                m.nioxd = view.cloned();
            }
        });
    }

    /// Shows which clients are muted by hand.
    pub fn set_muted(&self, muted: BTreeSet<String>) {
        self.update(|m| m.muted = muted);
    }

    fn update(&self, change: impl FnOnce(&mut Model)) {
        if let Some(handle) = &self.handle {
            handle.update(|item: &mut Item| change(&mut item.model));
        }
    }
}

/// Carries out menu actions until every sender is gone: focus and the
/// audio mode through nioxd's control socket, mutes in `audio`, and the
/// settings window through the user's service manager.
pub fn run_actions(socket: &Path, audio: &Audio, tray: &Tray, actions: &Receiver<Action>) {
    for action in actions {
        match action {
            Action::Focus(target) => {
                if let Err(e) = Client::connect(socket).and_then(|mut c| c.focus(target)) {
                    warn!("switching focus: {:#}", anyhow::Error::from(e));
                }
            }
            Action::Skip { peer, skip } => match set_peer_skip(socket, &peer, skip) {
                Ok(()) => info!(peer, skip, "peer skip set"),
                Err(e) => warn!("setting skip for {peer:?}: {:#}", anyhow::Error::from(e)),
            },
            Action::Mute { peer, muted } => {
                audio.set_muted(&peer, muted);
                tray.set_muted(audio.muted());
            }
            Action::AudioMode(mode) => match set_audio_mode(socket, mode) {
                Ok(()) => info!(mode = mode.as_str(), "audio mode set"),
                Err(e) => warn!("setting the audio mode: {:#}", anyhow::Error::from(e)),
            },
            Action::Enabled(enabled) => match set_enabled(socket, enabled) {
                Ok(()) => info!(
                    enabled,
                    "niox {}",
                    if enabled { "turned on" } else { "turned off" }
                ),
                Err(e) => warn!("turning niox off/on: {:#}", anyhow::Error::from(e)),
            },
            Action::Settings { token } => open_settings(token.as_deref()),
        }
    }
}

/// Edits `audio.mode` in nioxd's config, trying again if the file
/// changed under the first attempt.
fn set_audio_mode(socket: &Path, mode: AudioMode) -> Result<(), ClientError> {
    let mut client = Client::connect(socket)?;
    let mut attempts = 2;
    loop {
        let config = client.config()?;
        if config.audio.mode == mode {
            return Ok(());
        }
        let edit = Edit::Set(Setting::AudioMode(Some(mode)));
        match client.edit(&config.revision, vec![edit]) {
            Err(ClientError::Refused { stale: true, .. }) if attempts > 1 => attempts -= 1,
            result => return result.map(|_| ()),
        }
    }
}

/// Edits `niox.enabled` in nioxd's config, trying again if the file
/// changed under the first attempt. Works while niox is off, too:
/// nioxd answers the control socket either way.
fn set_enabled(socket: &Path, enabled: bool) -> Result<(), ClientError> {
    let mut client = Client::connect(socket)?;
    let mut attempts = 2;
    loop {
        let config = client.config()?;
        if config.enabled == enabled {
            return Ok(());
        }
        let edit = Edit::Set(Setting::NioxEnabled(Some(enabled)));
        match client.edit(&config.revision, vec![edit]) {
            Err(ClientError::Refused { stale: true, .. }) if attempts > 1 => attempts -= 1,
            result => return result.map(|_| ()),
        }
    }
}

/// Edits a peer's `skip` flag in nioxd's config, trying again if the file
/// changed under the first attempt.
fn set_peer_skip(socket: &Path, peer: &str, skip: bool) -> Result<(), ClientError> {
    let mut client = Client::connect(socket)?;
    let mut attempts = 2;
    loop {
        let config = client.config()?;
        if config
            .peers
            .iter()
            .any(|p| p.name == peer && p.skip == skip)
        {
            return Ok(());
        }
        let edit = Edit::SetPeer {
            name: peer.to_owned(),
            changes: PeerChanges {
                skip: Some(skip),
                ..PeerChanges::default()
            },
        };
        match client.edit(&config.revision, vec![edit]) {
            Err(ClientError::Refused { stale: true, .. }) if attempts > 1 => attempts -= 1,
            result => return result.map(|_| ()),
        }
    }
}

/// Starts the settings window as a transient unit of the user's service
/// manager, so it runs outside niox-session's sandbox (a GL driver may
/// need writable executable memory) and its lifetime isn't tied to this
/// process.
fn open_settings(token: Option<&str>) {
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--quiet", "--collect", "--property=Type=exec"]);
    if let Some(token) = token {
        cmd.arg(format!("--setenv=XDG_ACTIVATION_TOKEN={token}"));
    }
    cmd.arg(SETTINGS);
    match cmd.output() {
        Ok(out) if out.status.success() => info!("opened the settings window"),
        Ok(out) => warn!(
            "opening the settings window: systemd-run {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => warn!("opening the settings window: running systemd-run: {e}"),
    }
}

/// Whether the settings window is installed: in `$PATH`.
fn settings_installed() -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| is_file(&dir.join(SETTINGS))))
}

fn is_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file())
}

/// The ksni item.
#[derive(Debug)]
struct Item {
    model: Model,
    actions: Sender<Action>,
}

impl Item {
    fn send(&self, action: Action) {
        // Only fails once niox-session is exiting.
        let _ = self.actions.send(action);
    }
}

impl ksni::Tray for Item {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "niox".into()
    }

    fn title(&self) -> String {
        "niox".into()
    }

    fn icon_name(&self) -> String {
        icon(&self.model).into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: icon(&self.model).into(),
            title: "niox".into(),
            description: summary(&self.model)
                .iter()
                .map(|line| escape_markup(line))
                .collect::<Vec<_>>()
                .join("<br/>"),
            ..ToolTip::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        menu(&self.model, settings_installed())
    }

    fn watcher_online(&self) {
        debug!("tray host is back");
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        debug!(?reason, "no tray host; the icon shows once one starts");
        true
    }
}

/// The clients and hosts among `view`'s peers.
fn by_role(view: &View, role: Role) -> impl Iterator<Item = &Peer> {
    view.peers.iter().filter(move |p| p.role == role)
}

/// The icon for the state `model` shows.
fn icon(model: &Model) -> &'static str {
    let Some(view) = &model.nioxd else {
        return ICON_OFFLINE;
    };
    if !view.enabled {
        return ICON_DISABLED;
    }
    let here = view.focus == Some(Target::Host);
    let driven = by_role(view, Role::Host).any(|p| p.focused);
    if here || driven { ICON_FOCUSED } else { ICON }
}

/// The tooltip's lines, as plain text.
fn summary(model: &Model) -> Vec<String> {
    let Some(view) = &model.nioxd else {
        return vec!["nioxd isn't running".into()];
    };
    if !view.enabled {
        return vec!["niox is turned off".into()];
    }
    let mut lines = Vec::new();
    match &view.focus {
        Some(Target::Host) => lines.push("Keyboard and mouse: this machine".into()),
        Some(Target::Client(name)) => lines.push(format!("Keyboard and mouse: {name}")),
        None => {}
    }
    for host in by_role(view, Role::Host) {
        lines.push(match (host.connected, host.focused) {
            (_, true) => format!("Controlled from {}", host.name),
            (true, false) => format!("{}: connected, focus elsewhere", host.name),
            (false, _) => format!("{}: disconnected", host.name),
        });
    }
    if lines.is_empty() {
        lines.push("No peers configured".into());
    }
    lines
}

/// The menu for `model`; "Settings…" only if `settings` (it's
/// installed).
fn menu(model: &Model, settings: bool) -> Vec<MenuItem<Item>> {
    let mut items = Vec::new();
    match &model.nioxd {
        None => items.push(label("nioxd isn't running")),
        Some(view) => {
            if view.enabled {
                focus_items(view, &mut items);
                audio_items(view, &model.muted, &mut items);
                host_items(view, &mut items);
            } else {
                items.push(label("niox is turned off"));
            }
            power_items(view, &mut items);
        }
    }
    if settings {
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.push(
            StandardItem {
                label: "Settings…".into(),
                icon_name: "preferences-system".into(),
                activate: Box::new(|this: &mut Item| {
                    let token = ksni::current_xdg_activation_token();
                    this.send(Action::Settings { token });
                }),
                ..StandardItem::default()
            }
            .into(),
        );
    }
    items
}

/// Turning niox itself off or on. nioxd stays reachable either way, so
/// this is always offered while it answers; while off it's (with
/// Settings…) all the menu holds.
fn power_items(view: &View, items: &mut Vec<MenuItem<Item>>) {
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    let enabled = view.enabled;
    items.push(
        CheckmarkItem {
            label: "niox enabled".into(),
            checked: enabled,
            activate: Box::new(move |this: &mut Item| {
                this.send(Action::Enabled(!enabled));
            }),
            ..CheckmarkItem::default()
        }
        .into(),
    );
}

/// On a host: where focus is, to switch it, and which clients the hotkey
/// skips.
fn focus_items(view: &View, items: &mut Vec<MenuItem<Item>>) {
    let Some(focus) = &view.focus else { return };
    let clients: Vec<&Peer> = by_role(view, Role::Client).collect();
    let mut targets = vec![Target::Host];
    let mut options = vec![RadioItem {
        label: "This machine".into(),
        ..RadioItem::default()
    }];
    for client in &clients {
        let state = match (client.connected, client.ready, client.skip) {
            (_, true, false) => "",
            (_, true, true) => " (skipped)",
            (true, false, false) => " (connecting)",
            (true, false, true) => " (connecting, skipped)",
            (false, _, false) => " (disconnected)",
            (false, _, true) => " (disconnected, skipped)",
        };
        let target = Target::Client(client.name.clone());
        options.push(RadioItem {
            label: format!("{}{state}", menu_text(&client.name)),
            enabled: client.ready || *focus == target,
            ..RadioItem::default()
        });
        targets.push(target);
    }
    let selected = targets.iter().position(|t| t == focus).unwrap_or(0);
    items.push(label("Keyboard and mouse"));
    items.push(
        RadioGroup {
            selected,
            select: Box::new(move |this: &mut Item, i| {
                if let Some(target) = targets.get(i) {
                    this.send(Action::Focus(target.clone()));
                }
            }),
            options,
        }
        .into(),
    );
    if !clients.is_empty() {
        let submenu = clients
            .iter()
            .map(|client| {
                let peer = client.name.clone();
                let skip = client.skip;
                CheckmarkItem {
                    label: menu_text(&peer),
                    checked: skip,
                    activate: Box::new(move |this: &mut Item| {
                        this.send(Action::Skip {
                            peer: peer.clone(),
                            skip: !skip,
                        });
                    }),
                    ..CheckmarkItem::default()
                }
                .into()
            })
            .collect();
        items.push(
            SubMenu {
                label: "Skip in focus cycle".into(),
                submenu,
                ..SubMenu::default()
            }
            .into(),
        );
    }
}

/// On a host with audio on: follow-focus and each client's mute.
fn audio_items(view: &View, muted: &BTreeSet<String>, items: &mut Vec<MenuItem<Item>>) {
    let clients: Vec<&Peer> = by_role(view, Role::Client).collect();
    if !view.audio.enabled || clients.is_empty() {
        return;
    }
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    let follow = view.audio.mode == AudioMode::FollowFocus;
    items.push(
        CheckmarkItem {
            label: "Audio follows focus".into(),
            checked: follow,
            activate: Box::new(move |this: &mut Item| {
                let mode = if follow {
                    AudioMode::AlwaysMix
                } else {
                    AudioMode::FollowFocus
                };
                this.send(Action::AudioMode(mode));
            }),
            ..CheckmarkItem::default()
        }
        .into(),
    );
    for client in clients {
        let peer = client.name.clone();
        let is_muted = muted.contains(&peer);
        items.push(
            CheckmarkItem {
                label: format!("Mute {}", menu_text(&peer)),
                checked: is_muted,
                activate: Box::new(move |this: &mut Item| {
                    this.send(Action::Mute {
                        peer: peer.clone(),
                        muted: !is_muted,
                    });
                }),
                ..CheckmarkItem::default()
            }
            .into(),
        );
    }
}

/// On a client: each host and whether its focus is here.
fn host_items(view: &View, items: &mut Vec<MenuItem<Item>>) {
    let hosts: Vec<&Peer> = by_role(view, Role::Host).collect();
    if hosts.is_empty() {
        return;
    }
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    for host in hosts {
        let state = match (host.connected, host.focused) {
            (_, true) => "controlling this machine",
            (true, false) => "connected",
            (false, _) => "disconnected",
        };
        items.push(label(&format!("{}: {state}", menu_text(&host.name))));
    }
}

/// A line of text in the menu.
fn label(text: &str) -> MenuItem<Item> {
    StandardItem {
        label: text.into(),
        enabled: false,
        ..StandardItem::default()
    }
    .into()
}

/// `text` for a menu label, where `_` marks an access key.
fn menu_text(text: &str) -> String {
    text.replace('_', "__")
}

/// `text` for the tooltip, which may hold markup.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Hands `audio` and the tray to a thread carrying out menu actions.
pub fn spawn_actions(socket: PathBuf, audio: Arc<Audio>, tray: Tray, actions: Receiver<Action>) {
    let spawned = std::thread::Builder::new()
        .name("tray-actions".into())
        .spawn(move || run_actions(&socket, &audio, &tray, &actions));
    if let Err(e) = spawned {
        warn!("starting the tray's action thread: {e}; its menu won't do anything");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use niox_ipc::AudioSettings;

    use super::*;

    fn view(focus: Option<Target>, peers: Vec<Peer>) -> Model {
        Model {
            nioxd: Some(View {
                enabled: true,
                focus,
                peers,
                audio: AudioSettings::default(),
            }),
            muted: BTreeSet::new(),
        }
    }

    fn host_with(clients: &[(&str, bool)]) -> Model {
        view(
            Some(Target::Host),
            clients
                .iter()
                .map(|&(name, up)| Peer::new(name, Role::Client, up))
                .collect(),
        )
    }

    fn item() -> (Item, Receiver<Action>) {
        let (tx, rx) = mpsc::channel();
        let item = Item {
            model: Model::default(),
            actions: tx,
        };
        (item, rx)
    }

    /// The menu as text: one line per item, `[x]`/`[ ]` for checkmarks,
    /// `(o)`/`( )` for radio options, `>` for submenus (children indented),
    /// `~` for a disabled item.
    fn describe(items: &[MenuItem<Item>]) -> Vec<String> {
        let off = |enabled: bool| if enabled { "" } else { "~" };
        let mut lines = Vec::new();
        for item in items {
            match item {
                MenuItem::Standard(s) => lines.push(format!("{}{}", off(s.enabled), s.label)),
                MenuItem::Checkmark(c) => lines.push(format!(
                    "[{}] {}",
                    if c.checked { "x" } else { " " },
                    c.label
                )),
                MenuItem::RadioGroup(g) => {
                    for (i, o) in g.options.iter().enumerate() {
                        let mark = if i == g.selected { "(o)" } else { "( )" };
                        lines.push(format!("{mark} {}{}", off(o.enabled), o.label));
                    }
                }
                MenuItem::SubMenu(m) => {
                    lines.push(format!("> {}{}", off(m.enabled), m.label));
                    for child in describe(&m.submenu) {
                        lines.push(format!("  {child}"));
                    }
                }
                MenuItem::Separator => lines.push("--".into()),
            }
        }
        lines
    }

    #[test]
    fn unreachable() {
        let model = Model::default();
        assert_eq!(describe(&menu(&model, false)), ["~nioxd isn't running"]);
        assert_eq!(
            describe(&menu(&model, true)),
            ["~nioxd isn't running", "--", "Settings…"]
        );
        assert_eq!(summary(&model), ["nioxd isn't running"]);
        assert_eq!(icon(&model), ICON_OFFLINE);
    }

    #[test]
    fn a_host_switches_focus_skips_mutes_and_toggles_follow_focus() {
        let mut model = host_with(&[("desk", true), ("laptop", false), ("my_pc", true)]);
        if let Some(view) = &mut model.nioxd {
            view.peers[0].skip = true;
            view.peers[0].in_focus_cycle = false;
            view.peers[2].ready = false;
            view.peers[2].in_focus_cycle = false;
        }
        model.muted.insert("desk".into());
        assert_eq!(
            describe(&menu(&model, true)),
            [
                "~Keyboard and mouse",
                "(o) This machine",
                "( ) desk (skipped)",
                "( ) ~laptop (disconnected)",
                "( ) ~my__pc (connecting)",
                "> Skip in focus cycle",
                "  [x] desk",
                "  [ ] laptop",
                "  [ ] my__pc",
                "--",
                "[ ] Audio follows focus",
                "[x] Mute desk",
                "[ ] Mute laptop",
                "[ ] Mute my__pc",
                "--",
                "[x] niox enabled",
                "--",
                "Settings…",
            ]
        );
        assert_eq!(summary(&model), ["Keyboard and mouse: this machine"]);
        assert_eq!(icon(&model), ICON_FOCUSED);

        let (mut it, rx) = item();
        let items = menu(&model, true);
        let MenuItem::RadioGroup(group) = &items[1] else {
            panic!("no focus group")
        };
        // Explicit focus still reaches a skipped ready client.
        (group.select)(&mut it, 1);
        assert_eq!(
            rx.try_recv(),
            Ok(Action::Focus(Target::Client("desk".into())))
        );
        (group.select)(&mut it, 0);
        assert_eq!(rx.try_recv(), Ok(Action::Focus(Target::Host)));

        let MenuItem::SubMenu(skip_menu) = &items[2] else {
            panic!("no skip submenu")
        };
        let MenuItem::Checkmark(skip_desk) = &skip_menu.submenu[0] else {
            panic!("no skip desk item")
        };
        (skip_desk.activate)(&mut it);
        assert_eq!(
            rx.try_recv(),
            Ok(Action::Skip {
                peer: "desk".into(),
                skip: false
            })
        );
        let MenuItem::Checkmark(skip_laptop) = &skip_menu.submenu[1] else {
            panic!("no skip laptop item")
        };
        (skip_laptop.activate)(&mut it);
        assert_eq!(
            rx.try_recv(),
            Ok(Action::Skip {
                peer: "laptop".into(),
                skip: true
            })
        );

        let MenuItem::Checkmark(follow) = &items[4] else {
            panic!("no follow-focus item")
        };
        (follow.activate)(&mut it);
        assert_eq!(rx.try_recv(), Ok(Action::AudioMode(AudioMode::FollowFocus)));
        let MenuItem::Checkmark(desk) = &items[5] else {
            panic!("no mute item")
        };
        (desk.activate)(&mut it);
        assert_eq!(
            rx.try_recv(),
            Ok(Action::Mute {
                peer: "desk".into(),
                muted: false
            })
        );
        let MenuItem::Checkmark(laptop) = &items[6] else {
            panic!("no mute item")
        };
        (laptop.activate)(&mut it);
        assert_eq!(
            rx.try_recv(),
            Ok(Action::Mute {
                peer: "laptop".into(),
                muted: true
            })
        );
    }

    #[test]
    fn focus_on_a_client() {
        let mut model = host_with(&[("desk", true)]);
        if let Some(view) = &mut model.nioxd {
            view.focus = Some(Target::Client("desk".into()));
            view.audio.mode = AudioMode::FollowFocus;
        }
        let items = describe(&menu(&model, false));
        assert_eq!(items[1..3], ["( ) This machine", "(o) desk"]);
        assert_eq!(items[6], "[x] Audio follows focus");
        assert_eq!(summary(&model), ["Keyboard and mouse: desk"]);
        assert_eq!(icon(&model), ICON);

        let (mut it, rx) = item();
        let MenuItem::Checkmark(follow) = &menu(&model, false)[4] else {
            panic!("no follow-focus item")
        };
        (follow.activate)(&mut it);
        assert_eq!(rx.try_recv(), Ok(Action::AudioMode(AudioMode::AlwaysMix)));
    }

    #[test]
    fn a_focused_client_that_drops_stays_selectable() {
        let mut model = host_with(&[("desk", false)]);
        if let Some(view) = &mut model.nioxd {
            view.focus = Some(Target::Client("desk".into()));
        }
        assert_eq!(describe(&menu(&model, false))[2], "(o) desk (disconnected)");
    }

    #[test]
    fn no_audio_items_with_audio_off() {
        let mut model = host_with(&[("desk", true)]);
        if let Some(view) = &mut model.nioxd {
            view.audio.enabled = false;
        }
        assert_eq!(
            describe(&menu(&model, false)),
            [
                "~Keyboard and mouse",
                "(o) This machine",
                "( ) desk",
                "> Skip in focus cycle",
                "  [ ] desk",
                "--",
                "[x] niox enabled",
            ]
        );
    }

    #[test]
    fn a_client_shows_its_hosts() {
        let mut office = Peer::new("office", Role::Host, true);
        office.focused = true;
        let mut model = view(
            None,
            vec![
                office,
                Peer::new("den", Role::Host, true),
                Peer::new("away", Role::Host, false),
            ],
        );
        assert_eq!(
            describe(&menu(&model, false)),
            [
                "~office: controlling this machine",
                "~den: connected",
                "~away: disconnected",
                "--",
                "[x] niox enabled",
            ]
        );
        assert_eq!(
            summary(&model),
            [
                "Controlled from office",
                "den: connected, focus elsewhere",
                "away: disconnected",
            ]
        );
        assert_eq!(icon(&model), ICON_FOCUSED);
        if let Some(view) = &mut model.nioxd {
            view.peers[0].focused = false;
        }
        assert_eq!(icon(&model), ICON);
    }

    #[test]
    fn nothing_configured() {
        let model = view(None, vec![]);
        assert_eq!(describe(&menu(&model, false)), ["[x] niox enabled"]);
        assert_eq!(
            describe(&menu(&model, true)),
            ["[x] niox enabled", "--", "Settings…"]
        );
        assert_eq!(summary(&model), ["No peers configured"]);
    }

    #[test]
    fn turned_off_shows_only_the_way_back_on() {
        let mut model = host_with(&[("desk", true)]);
        if let Some(view) = &mut model.nioxd {
            view.enabled = false;
        }
        assert_eq!(
            describe(&menu(&model, false)),
            ["~niox is turned off", "--", "[ ] niox enabled"]
        );
        assert_eq!(
            describe(&menu(&model, true)),
            [
                "~niox is turned off",
                "--",
                "[ ] niox enabled",
                "--",
                "Settings…"
            ]
        );
        assert_eq!(summary(&model), ["niox is turned off"]);
        assert_eq!(icon(&model), ICON_DISABLED);

        // The checkmark turns it back on…
        let (mut it, rx) = item();
        let MenuItem::Checkmark(power) = &menu(&model, false)[2] else {
            panic!("no power item")
        };
        (power.activate)(&mut it);
        assert_eq!(rx.try_recv(), Ok(Action::Enabled(true)));

        // …and off again while it's on.
        let on = view(None, vec![]);
        let (mut it, rx) = item();
        let MenuItem::Checkmark(power) = &menu(&on, false)[0] else {
            panic!("no power item")
        };
        (power.activate)(&mut it);
        assert_eq!(rx.try_recv(), Ok(Action::Enabled(false)));
    }

    #[test]
    fn the_tooltip_escapes_names() {
        let model = host_with(&[("<b>&", true)]);
        let mut model = model;
        if let Some(view) = &mut model.nioxd {
            view.focus = Some(Target::Client("<b>&".into()));
        }
        let (mut it, _rx) = item();
        it.model = model;
        assert_eq!(
            ksni::Tray::tool_tip(&it).description,
            "Keyboard and mouse: &lt;b&gt;&amp;"
        );
    }
}
