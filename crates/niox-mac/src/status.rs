//! What the menu bar item shows: an icon and a few lines of text for
//! the state of niox-mac and its hosts. Platform-independent, so it's
//! tested on Linux too; `menubar` draws it.

/// The state the menu bar item shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// `[niox] enabled`.
    pub enabled: bool,
    /// Why turning niox on failed (a bad config, the port taken), while
    /// it's on but not running.
    pub error: Option<String>,
    /// The configured hosts, in config order.
    pub hosts: Vec<Host>,
}

/// A host and its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    pub connected: bool,
    /// Its focus is on this Mac: its keyboard and mouse drive this Mac.
    pub focused: bool,
}

impl Host {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            connected: false,
            focused: false,
        }
    }
}

/// The menu bar icon. The same states and artwork as niox-session's tray
/// icon on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// A host's keyboard and mouse drive this Mac: drawn in the accent
    /// color.
    Focused,
    /// A host is connected, with its focus elsewhere.
    Connected,
    /// No host is connected, or niox couldn't start: faint.
    Offline,
    /// niox is turned off: faint, the arrows without their heads.
    Disabled,
}

impl Status {
    pub fn icon(&self) -> Icon {
        if !self.enabled {
            Icon::Disabled
        } else if self.error.is_some() {
            Icon::Offline
        } else if self.hosts.iter().any(|h| h.connected && h.focused) {
            Icon::Focused
        } else if self.hosts.iter().any(|h| h.connected) {
            Icon::Connected
        } else {
            Icon::Offline
        }
    }

    /// The lines at the top of the menu, also the icon's tooltip.
    pub fn lines(&self) -> Vec<String> {
        if !self.enabled {
            return vec!["niox is turned off".into()];
        }
        if let Some(error) = &self.error {
            return vec![format!("niox couldn't start: {error}")];
        }
        if self.hosts.is_empty() {
            return vec!["No host configured".into()];
        }
        self.hosts
            .iter()
            .map(|host| match (host.connected, host.focused) {
                (true, true) => format!("Controlled from {}", host.name),
                (true, false) => format!("{}: connected, focus elsewhere", host.name),
                (false, _) => format!("{}: disconnected", host.name),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(hosts: Vec<Host>) -> Status {
        Status {
            enabled: true,
            error: None,
            hosts,
        }
    }

    fn host(name: &str, connected: bool, focused: bool) -> Host {
        Host {
            name: name.into(),
            connected,
            focused,
        }
    }

    #[test]
    fn off_overrides_everything() {
        let status = Status {
            enabled: false,
            error: Some("port taken".into()),
            hosts: vec![host("desk", true, true)],
        };
        assert_eq!(status.icon(), Icon::Disabled);
        assert_eq!(status.lines(), ["niox is turned off"]);
    }

    #[test]
    fn an_error_shows_while_on() {
        let status = Status {
            error: Some("binding UDP port 24800: in use".into()),
            ..on(vec![host("desk", false, false)])
        };
        assert_eq!(status.icon(), Icon::Offline);
        assert_eq!(
            status.lines(),
            ["niox couldn't start: binding UDP port 24800: in use"]
        );
    }

    #[test]
    fn no_hosts() {
        let status = on(Vec::new());
        assert_eq!(status.icon(), Icon::Offline);
        assert_eq!(status.lines(), ["No host configured"]);
    }

    #[test]
    fn hosts_by_session_and_focus() {
        let mut status = on(vec![host("desk", false, false), host("lab", false, false)]);
        assert_eq!(status.icon(), Icon::Offline);
        assert_eq!(status.lines(), ["desk: disconnected", "lab: disconnected"]);

        status.hosts[1].connected = true;
        assert_eq!(status.icon(), Icon::Connected);
        assert_eq!(
            status.lines(),
            ["desk: disconnected", "lab: connected, focus elsewhere"]
        );

        status.hosts[1].focused = true;
        assert_eq!(status.icon(), Icon::Focused);
        assert_eq!(
            status.lines(),
            ["desk: disconnected", "Controlled from lab"]
        );
    }

    #[test]
    fn a_disconnected_host_isnt_focused() {
        // Focus left over from before a disconnect shows as disconnected.
        let status = on(vec![host("desk", false, true)]);
        assert_eq!(status.icon(), Icon::Offline);
        assert_eq!(status.lines(), ["desk: disconnected"]);
    }
}
