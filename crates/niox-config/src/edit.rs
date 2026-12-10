//! Editing the config file on request, keeping it as it was written.
//!
//! Front ends never write the file: nioxd applies their [`Edit`]s to the
//! text with `toml_edit`, so comments, ordering, and hand formatting
//! survive, and validates the result before anything is written. An edit
//! names the [`revision`] of the text it was made against, so one made
//! before a hand edit (or another front end's) is refused rather than
//! silently undoing it.

use blake2::{Blake2s256, Digest as _};
use toml_edit::{ArrayOfTables, DocumentMut, Item, RawString, Table, TableLike, Value};

use crate::{AudioMode, Config, ConfigError, Hotkey, PublicKey, Role, raw};

/// One change to the config. [`apply`] takes a list of them and applies
/// them all or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Appends a `[[peer]]` table.
    AddPeer(NewPeer),
    /// Changes the given fields of the peer named `name`.
    SetPeer { name: String, changes: PeerChanges },
    /// Removes the peer named `name`.
    RemovePeer { name: String },
    /// Sets one `[niox]`, `[transport]`, `[km]`, or `[audio]` field.
    Set(Setting),
}

/// A peer to add. The strings are validated with the rest of the file, so
/// a bad one is reported by field like any other config error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPeer {
    pub name: String,
    pub address: String,
    pub public_key: String,
    pub role: Role,
    pub skip: bool,
}

/// The fields of a peer to change; `None` leaves one as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerChanges {
    pub name: Option<String>,
    pub address: Option<String>,
    pub public_key: Option<String>,
    pub role: Option<Role>,
    pub skip: Option<bool>,
}

/// A field outside the peers, and its new value. `None` removes the field
/// from the file, so the default applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// `niox.enabled`.
    NioxEnabled(Option<bool>),
    /// `transport.port`.
    Port(Option<u16>),
    /// `km.hotkey`, as evdev key codes.
    Hotkey(Option<Vec<u16>>),
    /// `audio.enabled`.
    AudioEnabled(Option<bool>),
    /// `audio.mode`.
    AudioMode(Option<AudioMode>),
    /// `audio.latency_ms`.
    AudioLatencyMs(Option<u64>),
}

impl Setting {
    /// The field's name, as in config errors: `audio.mode`.
    pub fn field(&self) -> &'static str {
        match self {
            Setting::NioxEnabled(_) => "niox.enabled",
            Setting::Port(_) => "transport.port",
            Setting::Hotkey(_) => "km.hotkey",
            Setting::AudioEnabled(_) => "audio.enabled",
            Setting::AudioMode(_) => "audio.mode",
            Setting::AudioLatencyMs(_) => "audio.latency_ms",
        }
    }

    fn path(&self) -> (&'static str, &'static str) {
        match self {
            Setting::NioxEnabled(_) => ("niox", "enabled"),
            Setting::Port(_) => ("transport", "port"),
            Setting::Hotkey(_) => ("km", "hotkey"),
            Setting::AudioEnabled(_) => ("audio", "enabled"),
            Setting::AudioMode(_) => ("audio", "mode"),
            Setting::AudioLatencyMs(_) => ("audio", "latency_ms"),
        }
    }

    fn value(&self) -> Option<Value> {
        match self {
            Setting::NioxEnabled(v) => v.map(Value::from),
            Setting::Port(v) => v.map(|p| i64::from(p).into()),
            Setting::Hotkey(v) => v.as_ref().map(|keys| {
                keys.iter()
                    .map(|&k| i64::from(k))
                    .collect::<toml_edit::Array>()
                    .into()
            }),
            Setting::AudioEnabled(v) => v.map(Value::from),
            Setting::AudioMode(v) => v.map(|m| m.as_str().into()),
            // Out-of-range values are left for validation to report;
            // anything past i64 is out of range anyway.
            Setting::AudioLatencyMs(v) => v.map(|ms| i64::try_from(ms).unwrap_or(i64::MAX).into()),
        }
    }
}

/// Identifies one version of the config text: a hash of it, as hex.
/// Any change to the file, even whitespace, gives a new revision.
pub fn revision(text: &str) -> String {
    let hash = Blake2s256::digest(text.as_bytes());
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// The config as front ends see it to edit: everything but the private
/// key, with defaults filled in, and peers' addresses as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editable {
    /// The [`revision`] of the text this was read from.
    pub revision: String,
    pub enabled: bool,
    pub port: u16,
    pub hotkey: Hotkey,
    pub audio: crate::Audio,
    pub peers: Vec<EditablePeer>,
}

/// A peer in an [`Editable`] config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditablePeer {
    pub name: String,
    /// As written in the file (less surrounding whitespace), rather than
    /// resolved against the default port.
    pub address: String,
    pub public_key: PublicKey,
    pub role: Role,
    pub skip: bool,
}

/// Validates `text` and returns what [`apply`] may edit in it.
pub fn editable(text: &str) -> Result<Editable, ConfigError> {
    let config = crate::parse(text)?;
    // Validation succeeded, so this parses, with the peers in the same
    // order.
    let addresses = raw::parse(text)?.peers.into_iter().map(|p| p.address);
    Ok(Editable {
        revision: revision(text),
        enabled: config.niox.enabled,
        port: config.transport.port,
        hotkey: config.km.hotkey,
        audio: config.audio,
        peers: config
            .peers
            .into_iter()
            .zip(addresses)
            .map(|(p, address)| EditablePeer {
                name: p.name,
                address: address.trim().to_owned(),
                public_key: p.public_key,
                role: p.role,
                skip: p.skip,
            })
            .collect(),
    })
}

/// Applies `edits`, in order, to the config `text`, and validates the
/// result. Returns the new text and the config it holds; the first edit
/// that can't be made, or the result failing validation, is an error
/// naming the field, and nothing is returned.
///
/// Everything not edited is kept as written, comments included. A new
/// peer goes after the last one (or at the end of the file); a field in a
/// table the file doesn't have yet gets the table, before the peers.
pub fn apply(text: &str, edits: &[Edit]) -> Result<(String, Config), ConfigError> {
    let mut doc: DocumentMut = text.parse().map_err(|_| syntax_error(text))?;
    for edit in edits {
        apply_one(&mut doc, edit)?;
    }
    let text = doc.to_string();
    let config = crate::parse(&text)?;
    Ok((text, config))
}

/// The TOML parser's error for `text`, which `toml_edit` failed to parse.
fn syntax_error(text: &str) -> ConfigError {
    match toml::from_str::<toml::Table>(text) {
        Err(e) => ConfigError::Syntax(Box::new(e)),
        Ok(_) => ConfigError::invalid("", "the config couldn't be parsed for editing"),
    }
}

fn apply_one(doc: &mut DocumentMut, edit: &Edit) -> Result<(), ConfigError> {
    match edit {
        Edit::AddPeer(peer) => add_peer(doc, peer),
        Edit::SetPeer { name, changes } => {
            let table = find_peer(peers_mut(doc)?, name)?;
            if let Some(v) = &changes.name {
                set_key(table, "name", Some(v.as_str().into()));
            }
            if let Some(v) = &changes.address {
                set_key(table, "address", Some(v.as_str().into()));
            }
            if let Some(v) = &changes.public_key {
                set_key(table, "public_key", Some(v.as_str().into()));
            }
            if let Some(v) = changes.role {
                set_key(table, "role", Some(v.as_str().into()));
            }
            if let Some(v) = changes.skip {
                if v || has_comment(table, "skip") {
                    set_key(table, "skip", Some(Value::from(v)));
                } else {
                    set_key(table, "skip", None);
                }
            }
            Ok(())
        }
        Edit::RemovePeer { name } => remove_peer(doc, name),
        Edit::Set(setting) => {
            let (name, key) = setting.path();
            let value = setting.value();
            let removing = value.is_none();
            let Some(table) = table_mut(doc, name, !removing)? else {
                // Removing a field from a table that isn't there.
                return Ok(());
            };
            set_key(table, key, value);
            // A table left with nothing in it, nor any comments, goes too.
            if removing && table.is_empty() {
                let commented = doc
                    .get(name)
                    .and_then(Item::as_table)
                    .and_then(|t| t.decor().prefix())
                    .and_then(RawString::as_str)
                    .is_some_and(|p| p.contains('#'));
                if !commented {
                    doc.remove(name);
                }
            }
            Ok(())
        }
    }
}

/// The table named `name` at the top level, created if `create` (placed
/// after the last other table, so before the peers). `None` if it's
/// absent and not created.
fn table_mut<'d>(
    doc: &'d mut DocumentMut,
    name: &str,
    create: bool,
) -> Result<Option<&'d mut dyn TableLike>, ConfigError> {
    if !doc.contains_key(name) {
        if !create {
            return Ok(None);
        }
        let position = last_table_position(doc);
        let mut table = Table::new();
        table.set_position(position);
        doc.insert(name, Item::Table(table));
    }
    match doc.get_mut(name).and_then(Item::as_table_like_mut) {
        Some(table) => Ok(Some(table)),
        None => Err(ConfigError::invalid(name, "is not a table")),
    }
}

/// Where the last table other than the peers sits in the document. A
/// table given this position is written right after it: ties keep
/// document order, and a new table is last in that.
fn last_table_position(doc: &DocumentMut) -> Option<isize> {
    doc.iter()
        .filter_map(|(_, item)| item.as_table())
        .filter_map(Table::position)
        .chain(doc.as_table().position())
        .max()
}

/// Sets `key` to `value`, keeping the comments and spacing around an
/// existing value; `None` removes the key.
fn set_key(table: &mut dyn TableLike, key: &str, value: Option<Value>) {
    let Some(mut value) = value else {
        table.remove(key);
        return;
    };
    match table.get_mut(key) {
        Some(Item::Value(old)) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        Some(item) => *item = Item::Value(value),
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

/// Whether `key` in `table` carries a comment on its key or value.
fn has_comment(table: &dyn TableLike, key: &str) -> bool {
    let has_hash = |s: Option<&RawString>| {
        s.and_then(RawString::as_str)
            .is_some_and(|s| s.contains('#'))
    };
    let key_commented = table
        .key(key)
        .is_some_and(|k| has_hash(k.leaf_decor().prefix()) || has_hash(k.leaf_decor().suffix()));
    let val_commented = table
        .get(key)
        .and_then(Item::as_value)
        .is_some_and(|v| has_hash(v.decor().prefix()) || has_hash(v.decor().suffix()));
    key_commented || val_commented
}

fn peers_mut(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, ConfigError> {
    match doc.get_mut("peer") {
        None => Err(ConfigError::invalid("peer", "no peers are configured")),
        Some(item) => item.as_array_of_tables_mut().ok_or_else(not_tables),
    }
}

fn not_tables() -> ConfigError {
    ConfigError::invalid(
        "peer",
        "isn't written as [[peer]] tables; edit the file by hand",
    )
}

/// The index of the peer named `name`, matched as validation does (less
/// surrounding whitespace).
fn peer_index(peers: &ArrayOfTables, name: &str) -> Result<usize, ConfigError> {
    let name = name.trim();
    peers
        .iter()
        .position(|t| {
            t.get("name")
                .and_then(Item::as_str)
                .is_some_and(|n| n.trim() == name)
        })
        .ok_or_else(|| ConfigError::invalid("peer", format!("no peer named {name:?}")))
}

fn find_peer<'a>(
    peers: &'a mut ArrayOfTables,
    name: &str,
) -> Result<&'a mut dyn TableLike, ConfigError> {
    let i = peer_index(peers, name)?;
    match peers.get_mut(i) {
        Some(table) => Ok(table),
        None => Err(ConfigError::invalid(
            "peer",
            format!("no peer named {name:?}"),
        )),
    }
}

fn add_peer(doc: &mut DocumentMut, peer: &NewPeer) -> Result<(), ConfigError> {
    let mut table = Table::new();
    table.insert("name", toml_edit::value(peer.name.as_str()));
    table.insert("address", toml_edit::value(peer.address.as_str()));
    table.insert("public_key", toml_edit::value(peer.public_key.as_str()));
    table.insert("role", toml_edit::value(peer.role.as_str()));
    if peer.skip {
        table.insert("skip", toml_edit::value(true));
    }

    // The new table goes at the very end of the file, after any comments
    // there (such as the default config's commented-out example), with a
    // blank line between.
    let trailing = doc.trailing().as_str().unwrap_or_default().to_owned();
    if trailing.contains('#') {
        let mut prefix = trailing;
        if !prefix.ends_with("\n\n") {
            prefix.push('\n');
        }
        table.decor_mut().set_prefix(prefix);
        doc.set_trailing("");
    }

    if !doc.contains_key("peer") {
        doc.insert("peer", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    match doc.get_mut("peer") {
        Some(Item::ArrayOfTables(peers)) => {
            peers.push(table);
            Ok(())
        }
        _ => Err(not_tables()),
    }
}

fn remove_peer(doc: &mut DocumentMut, name: &str) -> Result<(), ConfigError> {
    let peers = peers_mut(doc)?;
    let i = peer_index(peers, name)?;
    let prefix = peers
        .get(i)
        .and_then(|t| t.decor().prefix())
        .and_then(RawString::as_str)
        .unwrap_or_default()
        .to_owned();
    peers.remove(i);
    if peers.is_empty() {
        doc.remove("peer");
        // Comments above the last peer that went (such as the example
        // that add_peer moved there) go back to the end of the file.
        if prefix.contains('#') {
            let trailing = doc.trailing().as_str().unwrap_or_default();
            let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
            let trailing = format!("{prefix}{trailing}");
            doc.set_trailing(trailing);
        }
    }
    Ok(())
}
