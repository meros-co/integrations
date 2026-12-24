//! The catalog: every device spec, parsed once from the embedded YAML, plus
//! the parameter validation every command passes through before a module sees
//! it. SPEC.md §4 defines the rules; this is their only implementation.

use std::collections::BTreeMap;

use crate::value::{Map, Value};
use regex::Regex;
use serde::{Deserialize, Serialize};

include!(concat!(env!("OUT_DIR"), "/embedded_specs.rs"));

/// Command parameters or settings after validation: every declared value that
/// is present or has a default, and nothing else.
pub type Params = Map<String, Value>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSpec {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub category: String,
    #[serde(default)]
    pub implementation: Implementation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A native addition to a spec-driven device, for what the format cannot
    /// express (a notification channel), named so it is never hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    pub source: Vec<Source>,
    /// Every port the integration uses, with its default: the device's
    /// control port (which `OpenRequest::port` overrides), and any push,
    /// feedback, notification or discovery ports. A `port` of `None` means
    /// there is no default and one must be given.
    #[serde(default)]
    pub ports: Vec<PortSpec>,
    #[serde(default)]
    pub settings: BTreeMap<String, ParamSpec>,
    pub models: Vec<ModelSpec>,
    #[serde(default)]
    pub commands: BTreeMap<String, CommandSpec>,
    #[serde(default)]
    pub quirks: Vec<Quirk>,
    /// Telemetry fields, keyed by dotted path with `*` for a channel number.
    #[serde(default)]
    pub state: BTreeMap<String, StateField>,
    /// Every periodic read and how often it runs: a native module's as
    /// declared, a spec-driven device's poll groups (and its native
    /// extension's own reads) worked out from its telemetry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub polls: Vec<PollSpec>,
    /// Every subscription the integration renews on a timer and how often:
    /// a native module's as declared, a spec-driven device's
    /// `telemetry.subscribe` worked out from its telemetry. Not polls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renewals: Vec<RenewalSpec>,
    /// Continuous media the device's module publishes, such as a camera's
    /// live view, keyed by stream name. Watched with `Core::open_stream`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub streams: BTreeMap<String, StreamSpec>,
    /// Wire behavior for spec-driven devices, kept verbatim for the spec engine.
    #[serde(default, skip_serializing)]
    pub transport: Option<Value>,
    #[serde(default, skip_serializing)]
    pub on_connect: Vec<Value>,
    /// Subscriptions, polls and update rules for spec-driven telemetry.
    #[serde(default, skip_serializing)]
    pub telemetry: Option<Value>,
    /// Numeric response code to failure message, used with `code_range`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub codes: BTreeMap<String, String>,
    /// Named value conversions (a fader law), used by the `to.` and `from.`
    /// template directives; kept verbatim for the spec engine.
    #[serde(default, skip_serializing)]
    pub conversions: Option<Value>,
    /// Named value tables (an enumeration's wire words), used by the `map.`
    /// template directive; kept verbatim for the spec engine.
    #[serde(default, skip_serializing)]
    pub maps: Option<Value>,
}

/// One port an integration uses (SPEC.md §2, Ports).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortSpec {
    /// The default; `None` when there is none and it must be given.
    pub port: Option<u16>,
    /// `tcp`, `udp`, `http`, `https`, `ws`, `wss`, `tls`, `ssh` or `icmp`
    /// (ICMP echo, with no number).
    pub protocol: String,
    /// `control` (where commands go; `OpenRequest::port` overrides it),
    /// `push`, `feedback`, `notification` or `discovery`.
    pub role: String,
    /// Who listens on it: `device` (the default) or `core`.
    #[serde(default = "device_listener")]
    pub listener: String,
    /// The setting that changes it, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    /// When it applies, if not always: a setting's value or a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn device_listener() -> String {
    "device".into()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Implementation {
    #[default]
    Spec,
    Native,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dcas: Option<u32>,
    pub supports: Vec<String>,
    pub verification: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub params: BTreeMap<String, ParamSpec>,
    #[serde(default = "default_returns")]
    pub returns: String,
    /// Wire behavior for spec-driven commands, kept verbatim for the spec engine.
    #[serde(default, skip_serializing)]
    pub send: Option<Value>,
    #[serde(default, skip_serializing)]
    pub expect: Option<Value>,
    /// The selection settings (`select`) the command's messages name: it
    /// fails until each is chosen. Worked out from the spec, not declared.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// How long each of the command's messages may wait for its answer, in
    /// place of the transport's timeout: a firmware upload or a slow
    /// operation the vendor documents (SPEC.md §4, "Timeouts").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

fn default_returns() -> String {
    "ack".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamSpec {
    #[serde(rename = "type")]
    pub kind: ParamType,
    /// A short name for a person: what a form or button shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What the value means, its unit and numbering, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    /// A string that may hold line breaks, tabs and other control
    /// characters (a script, a note): accepted only because every template
    /// sends it through `:json`, which escapes them (SPEC.md §4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multiline: bool,
    /// A float that also takes the string `"-inf"`: a level a native module
    /// can set to silence, as its state reports it (SPEC.md §4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub negative_infinity: bool,
    /// A setting that picks one of the account's things (a broadcast, a
    /// channel, a plan): it may be left empty when the device is opened, and
    /// `command` lists the choices (SPEC.md §2, "Settings chosen after
    /// signing in").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<Select>,
}

/// A selection setting's choices (SPEC.md §2, "Settings chosen after
/// signing in"): the command listing them, and where each choice's id and
/// name are in its result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Select {
    /// The command that lists the choices; it does not name the setting, so
    /// it works before the setting is chosen.
    pub command: String,
    /// The JSON path of the array of choices in the command's result; the
    /// result itself when left out (an array, or one object, one choice).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<String>,
    /// The JSON path of a choice's id, the setting's value, in each choice.
    pub id: String,
    /// A regex whose first group is the id within the text at `id`, for a
    /// service that names a thing by a path (Vimeo's `/live_events/123`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_match: Option<String>,
    /// The JSON path of the name a person chooses by, in each element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The command's parameters that take the value of another setting,
    /// chosen first: parameter name to setting name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    /// State that belongs to the thing chosen and is not keyed by it: each
    /// path, and everything under it, leaves state when the choice changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clears: Vec<String>,
}

/// Whether a `send` item, probe or message names `{settings.<name>}`.
pub(crate) fn names_setting(item: &Value, name: &str) -> bool {
    let text = match item {
        Value::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
        other => std::borrow::Cow::Owned(other.to_string()),
    };
    let needle = format!("{{settings.{name}");
    text.match_indices(&needle)
        .any(|(at, _)| matches!(text.as_bytes().get(at + needle.len()), Some(b'}' | b':')))
}

/// Each poll group's key under `polled` in state (SPEC.md §8, "When each
/// poll group was last answered"): its `name`, or its place from 1.
pub(crate) fn poll_group_names(telemetry: Option<&Value>) -> Vec<String> {
    match telemetry.and_then(|t| t.get("poll")) {
        Some(Value::Array(groups)) => groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                g.get("name")
                    .and_then(Value::as_str)
                    .map_or_else(|| (i + 1).to_string(), str::to_string)
            })
            .collect(),
        Some(_) => vec!["1".into()],
        None => Vec::new(),
    }
}

/// What a spec-driven device's telemetry sends again at its own `every_ms`
/// beside its poll groups and `subscribe` (SPEC.md, Native modules, Polls
/// and Renewals), by the name it takes under `polls` or `renewals`:
/// `websocket` (in a list of websockets, `websocket_<n>`, its place from 1)
/// and `zeromq`, each with its `every_ms` where it gives one.
pub(crate) fn resent_telemetry(telemetry: Option<&Value>) -> Vec<(String, Option<u64>)> {
    let every = |v: &Value| v.get("every_ms").and_then(Value::as_u64);
    let mut out = Vec::new();
    match telemetry.and_then(|t| t.get("websocket")) {
        Some(Value::Array(list)) => {
            for (i, w) in list.iter().enumerate() {
                out.push((format!("websocket_{}", i + 1), every(w)));
            }
        }
        Some(w) => out.push(("websocket".into(), every(w))),
        None => {}
    }
    if let Some(p) = telemetry
        .and_then(|t| t.get("zeromq"))
        .and_then(|z| z.get("publish"))
    {
        out.push(("zeromq".into(), every(p)));
    }
    out
}

/// A spec-driven device's declared poll or renewal of what its telemetry
/// sends again: `Ok(true)` where `name` is one and runs at the `every_ms`
/// its telemetry gives, `Ok(false)` where `name` is no such send.
fn check_resent(
    telemetry: Option<&Value>,
    what: &str,
    name: &str,
    every: Option<&PollEvery>,
) -> Result<bool, String> {
    let Some((_, sent)) = resent_telemetry(telemetry)
        .into_iter()
        .find(|(n, _)| n == name)
    else {
        return Ok(false);
    };
    match (sent, every) {
        (None, _) => Err(format!(
            "{what}.{name}: its telemetry sends nothing again (no every_ms)"
        )),
        (Some(ms), Some(PollEvery::Fixed(d))) if *d == ms => Ok(true),
        (Some(ms), _) => Err(format!(
            "{what}.{name}: its telemetry sends again every {ms} ms; every_ms says otherwise"
        )),
    }
}

/// Whether a spec-driven transport waits for the answer to each poll item,
/// so a poll group's answers can be timed: HTTP and OSC over TCP always, a
/// line or OSC transport whose device answers, a websocket whose replies
/// `reply_match` tells from its pushes.
pub(crate) fn polls_answered(transport: &Value) -> bool {
    let reply = transport.get("reply").and_then(Value::as_str);
    match transport.get("type").and_then(Value::as_str) {
        Some("http" | "osc-tcp") => true,
        Some("line-tcp") => reply != Some("none"),
        Some("osc-udp" | "line-udp") => reply == Some("to-source"),
        Some("ws") => reply != Some("none") && transport.get("reply_match").is_some(),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    Int,
    Float,
    Bool,
    Enum,
    String,
    /// Any JSON value, for a request body whose shape the device's own API
    /// documents and validates. Sent as compact JSON.
    Json,
    /// Bytes, given as a base64 string (RFC 4648, padding optional) or as a
    /// host file, `{"file": "<path>"}`, and sent as they are: an HTTP request
    /// body or a multipart part (an image, a show file). A file is streamed
    /// from disk as it is sent. `max_length` limits the bytes.
    Binary,
    /// A host file a response body is saved to, given as `{"file":
    /// "<path>"}`: a recording, a snapshot, a configuration backup. The
    /// body is streamed to disk as it arrives (SPEC.md §4, "Saving a
    /// response to a file").
    Save,
}

/// The path of a `save` parameter: an object whose only member is `file`, a
/// non-empty string naming a file (not a folder) in a folder that exists.
pub(crate) fn save_file(name: &str, value: &Value) -> Result<std::path::PathBuf, String> {
    let path =
        binary_file(value).ok_or_else(|| format!("'{name}' must be {{\"file\": \"<path>\"}}"))?;
    let path = std::path::PathBuf::from(path);
    if path.is_dir() {
        return Err(format!("'{name}': {} is a folder", path.display()));
    }
    if path.file_name().is_none() {
        return Err(format!("'{name}': {} names no file", path.display()));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if !parent.is_dir() {
        return Err(format!(
            "'{name}': the folder {} does not exist",
            parent.display()
        ));
    }
    Ok(path)
}

/// The path of a `binary` parameter given as a host file: an object whose
/// only member is `file`, a non-empty string.
pub(crate) fn binary_file(value: &Value) -> Option<&str> {
    let map = value.as_object()?;
    match (map.len(), map.get("file")) {
        (1, Some(Value::String(path))) if !path.is_empty() => Some(path),
        _ => None,
    }
}

/// The length of the host file a `binary` parameter names, once it has been
/// opened for reading. Its contents are never read here, nor quoted.
pub(crate) fn binary_file_len(name: &str, path: &str) -> Result<u64, String> {
    let meta = std::fs::File::open(path)
        .and_then(|file| file.metadata())
        .map_err(|e| format!("'{name}': the file {path} cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("'{name}': {path} is not a file"));
    }
    Ok(meta.len())
}

/// A `binary` parameter's bytes: standard base64, with or without padding.
pub(crate) fn decode_binary(text: &str) -> Option<Vec<u8>> {
    use base64::engine::{general_purpose, DecodePaddingMode, GeneralPurpose};
    use base64::Engine;
    const B64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        general_purpose::PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    B64.decode(text).ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateField {
    #[serde(rename = "type")]
    pub kind: String,
    /// The unit the value is reported in, a symbol with no number in front
    /// (SPEC.md §1, Units and scale).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// What one step of the reported number is worth in `unit`: the quantity
    /// is the value times this (0.1 for tenths). 1 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// In place of `unit`: the state naming the unit, for a device whose
    /// unit the operator chooses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_from: Option<UnitFrom>,
    pub description: String,
}

/// A unit named by another state (SPEC.md §1, Units and scale).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitFrom {
    /// The declared string state whose value names the unit.
    pub state: String,
    /// Each value of that state and the unit it means.
    pub units: BTreeMap<String, String>,
}

/// One periodic read of a device and how often it runs (SPEC.md, Native
/// modules, Polls): a native module's, as its spec declares it, or a
/// spec-driven poll group, built from `telemetry.poll`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PollSpec {
    /// Its key under `polled` in state, where it has a stamp.
    pub name: String,
    /// How often it runs; `None` with `once`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_ms: Option<PollEvery>,
    /// Read on connecting (and on each reconnection) only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
    /// The setting it runs only while set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The interval in milliseconds at the settings' defaults: worked out
    /// from the spec, not declared. `None` for `once`, and for a setting
    /// with no default.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

/// A poll's interval: fixed, or an `int` setting's value times `scale`
/// milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PollEvery {
    Fixed(u64),
    Setting {
        setting: String,
        #[serde(default = "one", skip_serializing_if = "is_one")]
        scale: u64,
    },
}

/// One subscription renewed on a timer and how often (SPEC.md, Native
/// modules, Renewals): a native module's, as its spec declares it, or a
/// spec-driven device's `telemetry.subscribe`, sent again at its `every_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenewalSpec {
    pub name: String,
    /// How often it is renewed.
    pub every_ms: PollEvery,
    /// The setting it runs only while set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_set: Option<String>,
    /// What it renews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renews: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The interval in milliseconds at the settings' defaults: worked out
    /// from the spec, not declared. `None` for a setting with no default.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

fn one() -> u64 {
    1
}

fn is_one(n: &u64) -> bool {
    *n == 1
}

/// A poll's or renewal's interval in milliseconds at the settings'
/// defaults: `None` for a setting with no default.
fn interval_at_defaults(
    settings: &BTreeMap<String, ParamSpec>,
    every: &PollEvery,
) -> Result<Option<u64>, String> {
    Ok(match every {
        PollEvery::Fixed(ms) => Some(*ms),
        PollEvery::Setting { setting, scale } => settings
            .get(setting)
            .ok_or_else(|| format!("no setting '{setting}'"))?
            .default
            .as_ref()
            .and_then(Value::as_u64)
            .map(|n| n * scale),
    })
}

/// A stream a native module publishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSpec {
    /// The frame encoding: `jpeg`, or `meros-preview` (a Meros Camera's
    /// preview frame as the camera frames it).
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The models that have it; every model when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quirk {
    pub models: Vec<String>,
    pub severity: String,
    pub text: String,
}

impl DeviceSpec {
    /// Whether the core only listens, on every port the integration uses, so
    /// it reaches out to no device and can be opened without a host.
    pub fn core_listens_only(&self) -> bool {
        !self.ports.is_empty() && self.ports.iter().all(|p| p.listener == "core")
    }

    /// Whether these (validated) settings have the core host a session for
    /// any host to join (`link` `rtp_host`, the MIDI integrations' hosted
    /// RTP-MIDI session), so the device can be opened without a host.
    pub fn hosts_session(&self, settings: &Params) -> bool {
        settings.get("link").and_then(Value::as_str) == Some("rtp_host")
    }

    /// Whether a device with these (validated) settings can be opened without
    /// a host: the core only listens, hosts the session, or, for
    /// `generic-snmp` with a `trap_port`, receives any sender's notifications.
    pub fn may_omit_host(&self, settings: &Params) -> bool {
        self.core_listens_only()
            || self.hosts_session(settings)
            || (self.id == "generic-snmp"
                && settings.get("trap_port").is_some_and(|p| !p.is_null()))
    }

    pub fn model(&self, id: &str) -> Option<&ModelSpec> {
        self.models.iter().find(|m| m.id == id)
    }

    /// Parse a spec, and add what its settings and telemetry imply.
    pub(crate) fn from_yaml(text: &str) -> Result<DeviceSpec, String> {
        let mut spec: DeviceSpec = crate::yaml::from_str(text).map_err(|e| e.to_string())?;
        spec.expand_select()?;
        spec.expand_polled()?;
        spec.expand_polls()?;
        spec.expand_renewals()?;
        Ok(spec)
    }

    /// The settings chosen after signing in (`select`): each is checked, and
    /// each command lists those its messages name in `needs`.
    fn expand_select(&mut self) -> Result<(), String> {
        let selects: Vec<(String, Select)> = self
            .settings
            .iter()
            .filter_map(|(n, s)| s.select.clone().map(|sel| (n.clone(), sel)))
            .collect();
        for (name, select) in &selects {
            let setting = &self.settings[name];
            if setting.required || setting.default.is_some() {
                return Err(format!(
                    "settings.{name}: a select setting is chosen after opening, so it is \
                     neither required nor given a default"
                ));
            }
            let command = self.commands.get(&select.command).ok_or_else(|| {
                format!("settings.{name}.select: no command '{}'", select.command)
            })?;
            if command.returns != "value" {
                return Err(format!(
                    "settings.{name}.select: '{}' must return the list (returns: value)",
                    select.command
                ));
            }
            if command
                .send
                .as_ref()
                .is_some_and(|s| names_setting(s, name))
            {
                return Err(format!(
                    "settings.{name}.select: '{}' names the setting it lists the choices for",
                    select.command
                ));
            }
            if let Some(pattern) = &select.id_match {
                let re = Regex::new(pattern)
                    .map_err(|e| format!("settings.{name}.select.id_match: {e}"))?;
                if re.captures_len() < 2 {
                    return Err(format!(
                        "settings.{name}.select.id_match: the id is its first group"
                    ));
                }
            }
            for path in &select.clears {
                let declared = self.state.keys().any(|k| {
                    k == path
                        || k.strip_prefix(path.as_str())
                            .is_some_and(|rest| rest.starts_with('.'))
                });
                if !declared {
                    return Err(format!(
                        "settings.{name}.select.clears: '{path}' is no declared state"
                    ));
                }
            }
            for (param, from) in &select.params {
                if !command.params.contains_key(param) {
                    return Err(format!(
                        "settings.{name}.select.params: '{}' has no parameter '{param}'",
                        select.command
                    ));
                }
                if !self.settings.contains_key(from) || from == name {
                    return Err(format!(
                        "settings.{name}.select.params: '{from}' is not another setting"
                    ));
                }
            }
        }
        for command in self.commands.values_mut() {
            let Some(send) = &command.send else { continue };
            command.needs = selects
                .iter()
                .filter(|(n, _)| names_setting(send, n))
                .map(|(n, _)| n.clone())
                .collect();
        }
        Ok(())
    }

    /// `polls`: a spec-driven device's poll groups put first, then each
    /// poll's interval at the settings' defaults.
    fn expand_polls(&mut self) -> Result<(), String> {
        if self.implementation == Implementation::Spec {
            let telemetry = self.telemetry.as_ref();
            for poll in &self.polls {
                let resent = check_resent(telemetry, "polls", &poll.name, poll.every_ms.as_ref())?;
                if !resent && self.extension.is_none() {
                    return Err(format!(
                        "polls.{}: a spec-driven device's polls are its telemetry.poll groups; only a native extension's own reads, and a websocket or zeromq every_ms that reads state, are declared",
                        poll.name
                    ));
                }
            }
            let groups: Vec<Value> = match telemetry.and_then(|t| t.get("poll")) {
                Some(Value::Array(g)) => g.clone(),
                Some(one) => vec![one.clone()],
                None => Vec::new(),
            };
            let mut derived = Vec::new();
            for (name, group) in poll_group_names(telemetry).into_iter().zip(&groups) {
                let every = group.get("every_ms").and_then(Value::as_u64);
                let once = group.get("once").and_then(Value::as_bool) == Some(true);
                if every.is_none() && !once {
                    return Err(format!(
                        "telemetry.poll: group {name} gives neither every_ms nor once"
                    ));
                }
                derived.push(PollSpec {
                    name,
                    every_ms: every.map(PollEvery::Fixed),
                    once: every.is_none(),
                    when_set: None,
                    reads: None,
                    note: None,
                    interval_ms: None,
                });
            }
            derived.append(&mut self.polls);
            self.polls = derived;
        }
        for poll in &mut self.polls {
            poll.interval_ms = match &poll.every_ms {
                Some(every) => interval_at_defaults(&self.settings, every)
                    .map_err(|e| format!("polls.{}: {e}", poll.name))?,
                None if poll.once => None,
                None => return Err(format!("polls.{}: give every_ms or once", poll.name)),
            };
        }
        Ok(())
    }

    /// `renewals`: a spec-driven device's `telemetry.subscribe`, where it is
    /// sent again at an interval, put first as `subscribe`, then each
    /// renewal's interval at the settings' defaults.
    fn expand_renewals(&mut self) -> Result<(), String> {
        if self.implementation == Implementation::Spec {
            for r in &self.renewals {
                let resent = check_resent(
                    self.telemetry.as_ref(),
                    "renewals",
                    &r.name,
                    Some(&r.every_ms),
                )?;
                if r.name != "subscribe" && (resent || self.extension.is_some()) {
                    continue;
                }
                return Err(format!(
                    "renewals.{}: a spec-driven device's telemetry.subscribe renewal is worked out \
                     from its telemetry; only a native extension's own, websocket or \
                     zeromq is declared",
                    r.name
                ));
            }
            let every = self
                .telemetry
                .as_ref()
                .and_then(|t| t.get("subscribe"))
                .and_then(|s| s.get("every_ms"))
                .and_then(Value::as_u64);
            if let Some(ms) = every {
                self.renewals.insert(
                    0,
                    RenewalSpec {
                        name: "subscribe".into(),
                        every_ms: PollEvery::Fixed(ms),
                        when_set: None,
                        renews: None,
                        note: None,
                        interval_ms: None,
                    },
                );
            }
        }
        for (i, r) in self.renewals.iter().enumerate() {
            if self.renewals[..i].iter().any(|o| o.name == r.name) {
                return Err(format!("renewals: two renewals named '{}'", r.name));
            }
        }
        for r in &mut self.renewals {
            r.interval_ms = interval_at_defaults(&self.settings, &r.every_ms)
                .map_err(|e| format!("renewals.{}: {e}", r.name))?;
        }
        if let Some(r) = self
            .renewals
            .iter()
            .find(|r| self.polls.iter().any(|p| p.name == r.name))
        {
            return Err(format!(
                "renewals.{}: also a poll; a periodic send is a poll or a renewal, never both",
                r.name
            ));
        }
        Ok(())
    }

    /// The `polled.<group>` state of a spec-driven device whose transport
    /// waits for each poll item's answer (SPEC.md §8).
    fn expand_polled(&mut self) -> Result<(), String> {
        if self.transport.is_some()
            && self
                .state
                .keys()
                .any(|k| k == "polled" || k.starts_with("polled."))
        {
            return Err("state: polled.* is the core's own; leave it out".into());
        }
        let Some(transport) = self.transport.as_ref() else {
            return Ok(());
        };
        if !polls_answered(transport) {
            return Ok(());
        }
        let telemetry = self.telemetry.as_ref();
        let groups: Vec<Value> = match telemetry.and_then(|t| t.get("poll")) {
            Some(Value::Array(g)) => g.clone(),
            Some(one) => vec![one.clone()],
            None => Vec::new(),
        };
        let names = poll_group_names(telemetry);
        for (name, group) in names.iter().zip(&groups) {
            let every = match group.get("every_ms").and_then(Value::as_u64) {
                Some(ms) => format!("polled every {ms} ms"),
                None => "read once on connecting".into(),
            };
            let key = format!("polled.{name}");
            if self.state.contains_key(&key) {
                return Err(format!("telemetry.poll: two groups named '{name}'"));
            }
            self.state.insert(
                key,
                StateField {
                    kind: "int".into(),
                    unit: Some("s".into()),
                    scale: None,
                    unit_from: None,
                    description: format!(
                        "When the poll group {name} ({every}) was last answered, in Unix \
                         seconds: its data is as old as this"
                    ),
                },
            );
        }
        Ok(())
    }
}

/// Specs keyed by id: every embedded one, or a core's selection of them.
#[derive(Debug, Clone, Serialize)]
pub struct Catalog {
    pub devices: BTreeMap<String, DeviceSpec>,
}

impl Catalog {
    /// Parse the embedded specs. A spec that fails to parse is a build defect,
    /// caught by the test suite, so this panics rather than returning a partial
    /// catalog that silently lacks a device.
    pub fn embedded() -> Catalog {
        let mut devices = BTreeMap::new();
        for (file, text) in EMBEDDED_SPECS {
            let spec = DeviceSpec::from_yaml(text)
                .unwrap_or_else(|e| panic!("embedded spec {file}.yaml does not parse: {e}"));
            devices.insert(spec.id.clone(), spec);
        }
        Catalog { devices }
    }

    pub fn device(&self, id: &str) -> Option<&DeviceSpec> {
        self.devices.get(id)
    }

    /// Keep only the named specs, for a product that uses only some devices.
    /// Each name is a spec id, a vendor group (`vendor-sennheiser`: those of
    /// the vendor's integrations this build includes) or `all`. A name this
    /// build cannot meet is an error that says why: unknown, or an integration
    /// whose feature the build left out.
    pub fn select(mut self, ids: &[String]) -> Result<Catalog, String> {
        if ids.is_empty() {
            return Err(
                "the device selection is empty: leave it out to include every device".into(),
            );
        }
        let mut keep = std::collections::BTreeSet::new();
        for id in ids {
            if id == "all" {
                keep.extend(self.devices.keys().cloned());
                continue;
            }
            if let Some((group, specs)) = VENDOR_GROUPS.iter().find(|(group, _)| group == id) {
                let built: Vec<&str> = specs
                    .iter()
                    .copied()
                    .filter(|spec| self.devices.contains_key(*spec))
                    .collect();
                if built.is_empty() {
                    return Err(format!(
                        "vendor group '{group}' has no integration in this build: enable the \
                         '{group}' feature, or the feature of one of its integrations ({})",
                        specs.join(", ")
                    ));
                }
                keep.extend(built.into_iter().map(String::from));
                continue;
            }
            if self.devices.contains_key(id) {
                keep.insert(id.clone());
                continue;
            }
            return Err(match feature(id) {
                Some(feature) => {
                    format!("device '{id}' is not in this build: it needs the '{feature}' feature")
                }
                None => format!("unknown device '{id}' in the selection"),
            });
        }
        self.devices.retain(|id, _| keep.contains(id));
        Ok(self)
    }

    /// Every spec in `specs/`, read from the source tree whatever the build's
    /// features, for tests of the spec engine itself.
    #[cfg(test)]
    pub(crate) fn source_tree() -> Catalog {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../specs");
        let mut devices = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "yaml") {
                let spec = DeviceSpec::from_yaml(&std::fs::read_to_string(&path).unwrap())
                    .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
                devices.insert(spec.id.clone(), spec);
            }
        }
        Catalog { devices }
    }
}

/// The Cargo feature that builds an integration in, whether or not this build
/// has it: the spec id itself. `None` for an id no spec has.
pub fn feature(id: &str) -> Option<&'static str> {
    ALL_SPECS
        .iter()
        .find(|(spec, _, _)| *spec == id)
        .map(|(spec, _, _)| *spec)
}

/// Every integration in the source tree: its spec id (also its feature
/// name), whether this build includes it, and its vendor group.
pub fn integrations() -> &'static [(&'static str, bool, &'static str)] {
    ALL_SPECS
}

/// Every vendor group feature and the integrations it enables. A vendor
/// group's name can also be given in a core's `devices` selection.
pub fn vendor_groups() -> &'static [(&'static str, &'static [&'static str])] {
    VENDOR_GROUPS
}

/// Validate `given` against `declared`, applying defaults.
///
/// Rejects unknown names, missing required values, wrong types, out-of-range
/// values, strings over length, strings failing their pattern, and strings
/// containing control characters. Never clamps or strips: a corrected value
/// would produce a device state the caller did not ask for.
pub fn validate(declared: &BTreeMap<String, ParamSpec>, given: &Params) -> Result<Params, String> {
    for name in given.keys() {
        if !declared.contains_key(name) {
            return Err(format!("unknown parameter '{name}'"));
        }
    }

    let mut out = Params::new();
    for (name, spec) in declared {
        let value = match given.get(name) {
            Some(Value::Null) | None => match spec.default.as_ref() {
                Some(default) => default.clone(),
                None if spec.required => return Err(format!("'{name}' is required")),
                None => continue,
            },
            Some(v) => v.clone(),
        };
        check_value(name, spec, &value)?;
        out.insert(name.clone(), value);
    }
    Ok(out)
}

fn check_value(name: &str, spec: &ParamSpec, value: &Value) -> Result<(), String> {
    let in_range = |n: f64| -> Result<(), String> {
        if let Some(min) = spec.min {
            if n < min {
                return Err(format!("'{name}' is {n}, below the minimum {min}"));
            }
        }
        if let Some(max) = spec.max {
            if n > max {
                return Err(format!("'{name}' is {n}, above the maximum {max}"));
            }
        }
        Ok(())
    };

    match spec.kind {
        ParamType::Int => {
            let n = value
                .as_i64()
                .ok_or_else(|| format!("'{name}' must be an integer"))?;
            in_range(n as f64)
        }
        ParamType::Float if spec.negative_infinity && value.as_str() == Some("-inf") => Ok(()),
        ParamType::Float => {
            let n = value
                .as_f64()
                .ok_or_else(|| format!("'{name}' must be a number"))?;
            in_range(n)
        }
        ParamType::Bool => value
            .as_bool()
            .map(|_| ())
            .ok_or_else(|| format!("'{name}' must be true or false")),
        ParamType::Json => Ok(()),
        ParamType::Binary => {
            let len = match (value.as_str(), binary_file(value)) {
                (Some(s), _) => decode_binary(s)
                    .ok_or_else(|| format!("'{name}' is not base64"))?
                    .len() as u64,
                (None, Some(path)) => binary_file_len(name, path)?,
                (None, None) => {
                    return Err(format!(
                        "'{name}' must be a base64 string or {{\"file\": \"<path>\"}}"
                    ))
                }
            };
            if let Some(max) = spec.max_length {
                if len > max as u64 {
                    return Err(format!("'{name}' is longer than {max} bytes"));
                }
            }
            Ok(())
        }
        ParamType::Save => save_file(name, value).map(|_| ()),
        ParamType::Enum => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("'{name}' must be a string"))?;
            let values = spec.values.as_deref().unwrap_or_default();
            if values.iter().any(|v| v == s) {
                Ok(())
            } else {
                Err(format!("'{name}' must be one of {values:?}"))
            }
        }
        ParamType::String => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("'{name}' must be a string"))?;
            if !spec.multiline && s.chars().any(|c| (c as u32) < 0x20) {
                return Err(format!("'{name}' contains a control character"));
            }
            if let Some(max) = spec.max_length {
                if s.chars().count() > max {
                    return Err(format!("'{name}' is longer than {max} characters"));
                }
            }
            if let Some(pattern) = &spec.pattern {
                let re = Regex::new(pattern)
                    .map_err(|e| format!("'{name}' has an invalid pattern in its spec: {e}"))?;
                if !re.is_match(s) {
                    return Err(format!("'{name}' does not match {pattern}"));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn spec(yaml: &str) -> BTreeMap<String, ParamSpec> {
        crate::yaml::from_str(yaml).unwrap()
    }

    fn params(v: Value) -> Params {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_float_takes_minus_infinity_only_when_declared() {
        let decl = spec(concat!(
            "gain: { type: float, min: -60.0, max: 6.0, negative_infinity: true }
",
            "level: { type: float, min: -60.0, max: 6.0 }",
        ));
        assert!(validate(&decl, &params(json!({"gain": "-inf"}))).is_ok());
        assert!(validate(&decl, &params(json!({"gain": -6.0}))).is_ok());
        assert!(validate(&decl, &params(json!({"gain": "inf"}))).is_err());
        assert!(validate(&decl, &params(json!({"level": "-inf"}))).is_err());
    }

    #[test]
    fn every_embedded_spec_parses() {
        let catalog = Catalog::embedded();
        assert_eq!(catalog.devices.len(), EMBEDDED_SPECS.len());
        if cfg!(feature = "all") {
            assert_eq!(catalog.devices.len(), ALL_SPECS.len());
        }
        for (file, _) in EMBEDDED_SPECS {
            assert!(
                catalog.devices.contains_key(*file),
                "{file}.yaml's id is not {file}"
            );
        }
        for spec in catalog.devices.values() {
            for model in &spec.models {
                for cmd in &model.supports {
                    assert!(
                        spec.commands.contains_key(cmd),
                        "{}: {} lists unknown {cmd}",
                        spec.id,
                        model.id
                    );
                }
            }
        }
    }

    /// A spec's head: everything a spec needs before what a test gives.
    fn head() -> String {
        [
            "spec: 1",
            "id: t",
            "name: T",
            "vendor: V",
            "category: other",
            "source: [{ title: T }]",
            "models: [{ id: m, name: M, supports: [], verification: none }]",
            "",
        ]
        .join("\n")
    }

    fn parse(lines: &[&str]) -> Result<DeviceSpec, String> {
        DeviceSpec::from_yaml(&(head() + &lines.join("\n") + "\n"))
    }

    #[test]
    fn a_spec_driven_devices_poll_groups_are_listed_with_their_intervals() {
        let spec = parse(&[
            "transport: { type: http, port: 80 }",
            "state: { a: { type: int, description: A } }",
            "telemetry:",
            "  poll:",
            "    - { name: fast, every_ms: 1000, send: [{ method: GET, path: /a }] }",
            "    - { once: true, send: [{ method: GET, path: /b }] }",
            "  updates: []",
        ])
        .unwrap();
        assert_eq!(spec.polls.len(), 2);
        assert_eq!(spec.polls[0].name, "fast");
        assert_eq!(spec.polls[0].interval_ms, Some(1000));
        assert_eq!(
            (spec.polls[1].name.as_str(), spec.polls[1].once),
            ("2", true)
        );
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(out["polls"][0]["every_ms"], 1000);
        assert_eq!(out["polls"][0]["interval_ms"], 1000);
        assert_eq!(out["polls"][1]["once"], true);
        assert!(out["polls"][1].get("interval_ms").is_none());
        // A group that says neither is refused.
        let bare = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry: { poll: { send: [{ method: GET, path: /a }] }, updates: [] }",
        ]);
        assert!(bare.unwrap_err().contains("neither every_ms nor once"));
    }

    #[test]
    fn a_native_polls_interval_comes_from_its_setting() {
        let spec = parse(&[
            "implementation: native",
            "reason: R",
            "settings:",
            "  poll_s: { type: int, default: 5, label: P, description: P }",
            "polls:",
            "  - { name: status, every_ms: { setting: poll_s, scale: 1000 }, reads: Status }",
            "  - { name: slow, every_ms: 60000, reads: Settings }",
        ])
        .unwrap();
        assert_eq!(spec.polls[0].interval_ms, Some(5000));
        assert_eq!(spec.polls[1].interval_ms, Some(60000));
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            out["polls"][0]["every_ms"],
            serde_json::json!({"setting": "poll_s", "scale": 1000})
        );
        assert_eq!(out["polls"][0]["interval_ms"], 5000);
        assert_eq!(out["polls"][0]["reads"], "Status");
    }

    #[test]
    fn renewals_are_listed_apart_from_polls_with_their_intervals() {
        // Spec-driven: telemetry.subscribe sent again at every_ms.
        let spec = parse(&[
            "transport: { type: osc, port: 10023 }",
            "telemetry:",
            "  subscribe: { send: [\"/xremote\"], every_ms: 9000 }",
            "  poll: { once: true, send: [\"/info\"] }",
            "  updates: []",
        ])
        .unwrap();
        assert_eq!(spec.polls.len(), 1);
        assert_eq!(spec.renewals.len(), 1);
        assert_eq!(spec.renewals[0].name, "subscribe");
        assert_eq!(spec.renewals[0].interval_ms, Some(9000));
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            out["renewals"],
            serde_json::json!([{"name": "subscribe", "every_ms": 9000, "interval_ms": 9000}])
        );
        // Native: a setting's value.
        let spec = parse(&[
            "implementation: native",
            "reason: R",
            "settings:",
            "  renew_s: { type: int, default: 20, label: R, description: R }",
            "renewals:",
            "  - { name: push, every_ms: { setting: renew_s, scale: 1000 }, renews: Push }",
        ])
        .unwrap();
        assert!(spec.polls.is_empty());
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            out["renewals"][0],
            serde_json::json!({"name": "push", "every_ms": {"setting": "renew_s", "scale": 1000},
                               "renews": "Push", "interval_ms": 20000})
        );
        // A spec-driven device declares no subscribe renewal of its own.
        let own = parse(&[
            "transport: { type: osc, port: 10023 }",
            "telemetry: { subscribe: { send: [\"/x\"], every_ms: 9000 }, updates: [] }",
            "renewals: [{ name: subscribe, every_ms: 9000, renews: S }]",
        ]);
        let err = own.unwrap_err();
        assert!(err.contains("worked out from its telemetry"), "{err}");
    }

    #[test]
    fn the_catalogs_renewals_say_how_often_they_run() {
        let catalog = Catalog::embedded();
        for spec in catalog.devices.values() {
            for r in &spec.renewals {
                assert!(
                    r.interval_ms.is_some(),
                    "{}: renewal {} has no interval at the defaults",
                    spec.id,
                    r.name
                );
            }
            let subscribe = spec
                .telemetry
                .as_ref()
                .and_then(|t| t.get("subscribe"))
                .and_then(|s| s.get("every_ms"))
                .and_then(Value::as_u64);
            if let Some(ms) = subscribe {
                let r = spec.renewals.iter().find(|r| r.name == "subscribe");
                assert_eq!(r.and_then(|r| r.interval_ms), Some(ms), "{}", spec.id);
            }
        }
        if let Some(cuecore) = catalog.device("visualproductions-cuecore") {
            assert_eq!(cuecore.renewals[0].name, "subscribe");
            assert_eq!(cuecore.renewals[0].interval_ms, Some(30_000));
        }
        if let Some(g4) = catalog.device("sennheiser-ew-g3-g4") {
            let push = g4.renewals.iter().find(|r| r.name == "push").unwrap();
            assert_eq!(push.interval_ms, Some(8_000));
            assert!(g4.polls.iter().all(|p| p.name != "push"));
        }
    }

    #[test]
    fn a_websocket_or_zeromq_read_sent_again_is_a_poll() {
        let spec = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry:",
            "  websocket: { path: /ws, send: '{\"get\":\"state\"}', every_ms: 1000 }",
            "  zeromq:",
            "    subscribe: { port: 1, topics: [a] }",
            "    publish: { port: 2, send: [[g]], every_ms: 30000 }",
            "  poll: { once: true, send: [{ method: GET, path: /a }] }",
            "  updates: []",
            "polls:",
            "  - { name: websocket, every_ms: 1000, reads: State }",
            "  - { name: zeromq, every_ms: 30000, reads: Lists }",
        ])
        .unwrap();
        let names: Vec<_> = spec.polls.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["1", "websocket", "zeromq"]);
        assert_eq!(spec.polls[1].interval_ms, Some(1000));
        assert_eq!(spec.polls[2].interval_ms, Some(30000));
        assert!(spec.renewals.is_empty());
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            out["polls"][1],
            serde_json::json!({"name": "websocket", "every_ms": 1000, "reads": "State",
                               "interval_ms": 1000})
        );
        // Another interval than the telemetry's is refused.
        let off = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry: { websocket: { path: /ws, send: x, every_ms: 1000 }, updates: [] }",
            "polls: [{ name: websocket, every_ms: 5000, reads: S }]",
        ]);
        assert!(off.unwrap_err().contains("sends again every 1000 ms"));
        // So is a read of a websocket that sends nothing again.
        let none = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry: { websocket: { path: /ws, send: x }, updates: [] }",
            "polls: [{ name: websocket, every_ms: 1000, reads: S }]",
        ]);
        assert!(none.unwrap_err().contains("sends nothing again"));
        // A spec-driven device's own name is still refused.
        let own = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry: { websocket: { path: /ws, send: x, every_ms: 1000 }, updates: [] }",
            "polls: [{ name: status, every_ms: 1000, reads: S }]",
        ]);
        assert!(own.unwrap_err().contains("telemetry.poll groups"));
        // And one send is never both a poll and a renewal.
        let both = parse(&[
            "transport: { type: http, port: 80 }",
            "telemetry: { websocket: { path: /ws, send: x, every_ms: 1000 }, updates: [] }",
            "polls: [{ name: websocket, every_ms: 1000, reads: S }]",
            "renewals: [{ name: websocket, every_ms: 1000, renews: S }]",
        ]);
        assert!(both.unwrap_err().contains("never both"));
    }

    #[test]
    fn every_send_again_in_the_catalog_is_a_poll_a_renewal_or_a_keepalive() {
        let catalog = Catalog::embedded();
        for spec in catalog.devices.values() {
            for p in &spec.polls {
                assert!(
                    spec.renewals.iter().all(|r| r.name != p.name),
                    "{}: {} is both a poll and a renewal",
                    spec.id,
                    p.name
                );
            }
            let telemetry = spec.telemetry.as_ref();
            let blocks: Vec<&Value> = match telemetry.and_then(|t| t.get("websocket")) {
                Some(Value::Array(list)) => list.iter().collect(),
                Some(w) => vec![w],
                None => Vec::new(),
            };
            let publish = telemetry
                .and_then(|t| t.get("zeromq"))
                .and_then(|z| z.get("publish"));
            let blocks = blocks.into_iter().chain(publish);
            for ((name, every), block) in resent_telemetry(telemetry).into_iter().zip(blocks) {
                let Some(ms) = every else { continue };
                let poll = spec.polls.iter().find(|p| p.name == name);
                let renewal = spec.renewals.iter().find(|r| r.name == name);
                let keepalive = block.get("keepalive") == Some(&Value::Bool(true));
                let said = usize::from(poll.is_some())
                    + usize::from(renewal.is_some())
                    + usize::from(keepalive);
                assert_eq!(said, 1, "{}: {name} every {ms} ms", spec.id);
                let interval = poll
                    .and_then(|p| p.interval_ms)
                    .or(renewal.and_then(|r| r.interval_ms));
                if !keepalive {
                    assert_eq!(interval, Some(ms), "{}: {name}", spec.id);
                }
            }
        }
        if let Some(freeshow) = catalog.device("freeshow") {
            let ws = freeshow.polls.iter().find(|p| p.name == "websocket");
            assert_eq!(ws.and_then(|p| p.interval_ms), Some(1000));
        }
        if let Some(pixotope) = catalog.device("pixotope") {
            let zmq = pixotope.polls.iter().find(|p| p.name == "zeromq");
            assert_eq!(zmq.and_then(|p| p.interval_ms), Some(30_000));
        }
        if let Some(pharos) = catalog.device("pharos-designer") {
            assert!(pharos.polls.iter().all(|p| p.name != "websocket"));
            assert!(pharos.renewals.iter().any(|r| r.name == "websocket"));
        }
        if let Some(pikvm) = catalog.device("pikvm") {
            assert!(pikvm.polls.iter().all(|p| p.name != "websocket"));
            assert!(pikvm.renewals.is_empty());
        }
    }

    #[test]
    fn every_poll_in_the_catalog_says_how_often_it_runs() {
        let catalog = Catalog::embedded();
        for spec in catalog.devices.values() {
            for p in &spec.polls {
                assert!(
                    p.once || p.every_ms.is_some(),
                    "{}: poll {} has no interval",
                    spec.id,
                    p.name
                );
            }
            // Each poll stamp has its poll.
            for key in spec.state.keys() {
                if let Some(name) = key.strip_prefix("polled.") {
                    assert!(
                        spec.polls.iter().any(|p| p.name == name),
                        "{}: {key} has no poll",
                        spec.id
                    );
                }
            }
            for g in poll_group_names(spec.telemetry.as_ref()) {
                assert!(spec.polls.iter().any(|p| p.name == g), "{}: {g}", spec.id);
            }
        }
        // A native module's own reads, at its setting's default.
        if let Some(ups) = catalog.device("cyberpower-ups") {
            let status = &ups.polls[0];
            assert_eq!(status.name, "status");
            assert_eq!(status.interval_ms, Some(10_000));
        }
    }

    #[test]
    fn a_states_unit_and_scale_reach_the_catalog() {
        let spec = parse(&[
            "implementation: native",
            "reason: R",
            "state:",
            "  volts: { type: int, unit: V, scale: 0.1, description: Tenths }",
            "  unit: { type: string, description: U }",
            "  temp: { type: float, unit_from: { state: unit, units: { c: °C, f: °F } }, description: T }",
        ])
        .unwrap();
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(out["state"]["volts"]["unit"], "V");
        assert_eq!(out["state"]["volts"]["scale"], 0.1);
        assert_eq!(out["state"]["temp"]["unit_from"]["state"], "unit");
        assert_eq!(out["state"]["temp"]["unit_from"]["units"]["f"], "°F");
    }

    /// The features in Cargo.toml's [features], each with its list.
    fn manifest_features() -> BTreeMap<String, Vec<String>> {
        let manifest = include_str!("../Cargo.toml").replace("\r\n", "\n");
        let section = manifest
            .split("\n[features]\n")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .expect("a [features] section");
        let mut features = BTreeMap::new();
        let mut current: Option<(String, String)> = None;
        for line in section.lines() {
            let line = line.split(" #").next().unwrap().trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            match &mut current {
                Some((_, list)) => list.push_str(line),
                None => {
                    let (name, list) = line.split_once(" = ").expect("name = [...]");
                    current = Some((name.to_string(), list.to_string()));
                }
            }
            if current
                .as_ref()
                .is_some_and(|(_, list)| list.ends_with(']'))
            {
                let (name, list) = current.take().unwrap();
                let items = list
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|s| s.trim().trim_matches('"').to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                features.insert(name, items);
            }
        }
        features
    }

    #[test]
    fn the_integration_table_matches_the_cargo_features() {
        let features = manifest_features();
        assert!(
            features["default"].is_empty(),
            "the default is no integration"
        );
        let groups: Vec<String> = VENDOR_GROUPS.iter().map(|(g, _)| g.to_string()).collect();
        assert_eq!(features["all"], groups, "'all' enables every vendor group");
        for (group, specs) in VENDOR_GROUPS {
            let listed = features
                .get(*group)
                .unwrap_or_else(|| panic!("vendor group '{group}' has no feature"));
            assert_eq!(
                listed, *specs,
                "'{group}' must enable exactly its integrations"
            );
        }
        for (spec, built, group) in ALL_SPECS {
            let own = features
                .get(*spec)
                .unwrap_or_else(|| panic!("integration '{spec}' has no feature"));
            assert!(
                own.iter().all(|f| f.starts_with("dep:")),
                "'{spec}' may enable only its own optional dependencies, not {own:?}"
            );
            assert!(VENDOR_GROUPS
                .iter()
                .any(|(g, s)| g == group && s.contains(spec)));
            assert_eq!(
                *built,
                EMBEDDED_SPECS.iter().any(|(file, _)| file == spec),
                "{spec}"
            );
            if cfg!(feature = "all") {
                assert!(built, "'all' is on but '{spec}' is not built");
            }
        }
        for name in features.keys() {
            assert!(
                name == "default"
                    || name == "all"
                    || name == "tally"
                    || groups.contains(name)
                    || ALL_SPECS.iter().any(|(spec, _, _)| spec == name),
                "feature '{name}' is neither an integration, a vendor group, 'all' nor 'tally'"
            );
        }
    }

    #[test]
    fn a_selection_keeps_only_its_devices_and_names_what_is_missing() {
        // Parsed once: parsing every spec for each check takes minutes.
        let embedded = Catalog::embedded();
        let ids: Vec<String> = embedded.devices.keys().take(2).cloned().collect();
        if let Some(first) = ids.first() {
            let selected = embedded.clone().select(&ids).unwrap();
            assert_eq!(selected.devices.keys().cloned().collect::<Vec<_>>(), ids);
            assert!(selected.device(first).is_some());
        }
        let err = embedded
            .clone()
            .select(&["no-such-device".into()])
            .unwrap_err();
        assert!(err.contains("unknown device 'no-such-device'"), "{err}");
        assert!(embedded.clone().select(&[]).is_err());
        if let Some((id, _, _)) = ALL_SPECS.iter().find(|(_, built, _)| !built) {
            let err = embedded.clone().select(&[id.to_string()]).unwrap_err();
            assert!(err.contains(&format!("the '{id}' feature")), "{err}");
        }
        let every = embedded.clone().select(&["all".into()]).unwrap();
        assert_eq!(every.devices.len(), EMBEDDED_SPECS.len());
        for (group, specs) in VENDOR_GROUPS {
            let built: Vec<&str> = specs
                .iter()
                .copied()
                .filter(|s| embedded.device(s).is_some())
                .collect();
            match embedded.clone().select(&[group.to_string()]) {
                Ok(selected) => assert_eq!(selected.devices.keys().collect::<Vec<_>>(), built),
                Err(err) => {
                    assert!(built.is_empty(), "{group}: {err}");
                    assert!(err.contains(&format!("the '{group}' feature")), "{err}");
                }
            }
        }
    }

    #[test]
    fn applies_defaults_and_rejects_unknown() {
        let decl = spec("channel: { type: int, min: 1, max: 4, required: true }\nmuted: { type: bool, default: true }");
        let out = validate(&decl, &params(json!({"channel": 2}))).unwrap();
        assert_eq!(out["muted"], json!(true));
        assert!(validate(&decl, &params(json!({"channel": 2, "extra": 1}))).is_err());
        assert!(validate(&decl, &params(json!({}))).is_err());
    }

    #[test]
    fn rejects_rather_than_clamps() {
        let decl = spec("gain: { type: int, min: -18, max: 42, required: true }");
        assert!(validate(&decl, &params(json!({"gain": 43}))).is_err());
        assert!(validate(&decl, &params(json!({"gain": 1.5}))).is_err());
    }

    #[test]
    fn rejects_control_characters_and_pattern_failures() {
        let decl =
            spec("cue: { type: string, max_length: 8, pattern: \"^[0-9.]+$\", required: true }");
        assert!(validate(&decl, &params(json!({"cue": "1.5"}))).is_ok());
        assert!(validate(&decl, &params(json!({"cue": "1\r\nDelete"}))).is_err());
        assert!(validate(&decl, &params(json!({"cue": "1A"}))).is_err());
        assert!(validate(&decl, &params(json!({"cue": "123456789"}))).is_err());
    }

    /// On Windows an empty host resolves to the computer itself, which hides
    /// a spec that says so and may not: hence from the specs, not by opening.
    #[test]
    fn what_a_spec_says_is_opened_with_no_host_may_be() {
        let catalog = Catalog::source_tree();
        let says_so = |s: &&DeviceSpec| {
            s.quirks.iter().any(|q| {
                let words: Vec<&str> = q.text.split_whitespace().collect();
                words.join(" ").contains("Opened with no host")
            })
        };
        let said: Vec<&DeviceSpec> = catalog.devices.values().filter(says_so).collect();
        assert!(said.len() >= 8, "{} specs say so", said.len());
        // generic-snmp says so of its receiving notifications.
        let settings = json!({"trap_port": 162}).as_object().unwrap().clone();
        let refused: Vec<&str> = said
            .into_iter()
            .filter(|s| !s.may_omit_host(&settings))
            .map(|s| s.id.as_str())
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        // An agent is needed when no notifications are received.
        let snmp = catalog.device("generic-snmp").unwrap();
        assert!(!snmp.may_omit_host(&Params::new()));
        let ups = catalog.device("apc-ups").unwrap();
        assert!(!ups.may_omit_host(&settings));
        let hosted = json!({"link": "rtp_host"}).as_object().unwrap().clone();
        for id in ["generic-midi", "midi-show-control"] {
            assert!(catalog.device(id).unwrap().hosts_session(&hosted), "{id}");
        }
    }
}
