//! Tally for a consumer's own things (a camera app's cameras, a monitor
//! app's streams): whether each is on program or preview, from the
//! switchers the user set up. Each source names one switcher and the input
//! that is this thing on it: ATEM, vMix, OBS Studio, TriCaster, TSL UMD
//! (which Ross and most other switchers send) and Tally Arbiter.
//!
//! A [`TallyHub`] opens each switcher once in a core of its own, however
//! many keys watch it, and keeps every key's light current from the
//! switchers' state. A switcher that is not connected lights nothing. It
//! only receives: it never sends tally anywhere.
//!
//! What counts as on program or preview is worked out in one place
//! ([`compute`] and [`Switcher`]), which a consumer that keeps its own
//! switchers can use without a hub.
//!
//! Built with the `tally` feature, which builds in the six integrations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::value::{Map, Value};
use crate::{Connection, Core, CoreOptions, DeviceId, Event, OpenRequest};

mod on_air;

pub use on_air::{compute, program_id, source_ref, Key, Layer, MixEffect, SourceTally, Switcher};

/// The integrations a hub opens, one per kind of source.
pub const SPECS: [&str; 6] = [
    "blackmagic-atem",
    "vmix",
    "obs-studio",
    "newtek-tricaster",
    "tsl-umd-listener",
    "tally-arbiter",
];

/// One tally source, as the consumer configures it (JSON, camelCase, tagged
/// by "kind").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TallySource {
    /// A Blackmagic ATEM: the key is source `input` on M/E `me`, keyers
    /// included. `port` is the switcher's UDP port when it is not 9910.
    Atem {
        host: String,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default = "one")]
        me: u32,
        input: i64,
    },
    /// vMix: the key is input number `input`. `port` is the TCP API's port
    /// when it is not 8099.
    Vmix {
        host: String,
        #[serde(default)]
        port: Option<u16>,
        input: i64,
    },
    /// OBS Studio: on program when the program scene is `name`, or shows a
    /// source called `name`.
    Obs {
        host: String,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        password: String,
        name: String,
    },
    /// A NewTek TriCaster: the key is source `input` (INPUT1, ...; case
    /// does not matter) on program through any layer.
    Tricaster { host: String, input: String },
    /// TSL UMD (3.1, 4.0, 5.0) sent to this device on UDP `port` by the
    /// switcher at `host` (each switcher is its own device in the core):
    /// display `index` on `screen`; red is program, green preview.
    Tsl {
        host: String,
        port: u16,
        #[serde(default)]
        screen: u32,
        index: u32,
    },
    /// Tally Arbiter (Socket.IO, port 4455 by default): the key is device
    /// `device_id` (an id or the exact device name), registered as a
    /// listener client of it. A login is optional.
    TallyArbiter {
        host: String,
        #[serde(default)]
        port: Option<u16>,
        device_id: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    },
}

fn one() -> u32 {
    1
}

/// A tally light, ordered so the higher of two is the one to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Light {
    Off,
    Preview,
    Program,
}

impl TallySource {
    /// The integration (spec id) this source is read through.
    pub fn spec(&self) -> &'static str {
        match self {
            TallySource::Atem { .. } => "blackmagic-atem",
            TallySource::Vmix { .. } => "vmix",
            TallySource::Obs { .. } => "obs-studio",
            TallySource::Tricaster { .. } => "newtek-tricaster",
            TallySource::Tsl { .. } => "tsl-umd-listener",
            TallySource::TallyArbiter { .. } => "tally-arbiter",
        }
    }

    /// The key's light from the switcher's state (the core's JSON).
    pub fn light(&self, state: &Value) -> Light {
        match self {
            TallySource::Atem { me, input, .. } => {
                atem(state).light(&me.to_string(), &input.to_string())
            }
            TallySource::Vmix { input, .. } => vmix(state).light("1", &input.to_string()),
            TallySource::Tricaster { input, .. } => {
                tricaster(state).light("main", &input.to_ascii_lowercase())
            }
            TallySource::Obs { name, .. } => obs(state).light("1", name),
            TallySource::Tsl { screen, index, .. } => {
                let d = &state["screens"][screen.to_string()]["displays"][index.to_string()];
                let colors: Vec<&str> = [&d["tally"]["lh"], &d["tally"]["text"], &d["tally"]["rh"]]
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect();
                // TSL 3.1/4.0 carry four on/off lamps: 1 program, 2 preview.
                let lamp = |n: &str| d["lamps"][n].as_bool() == Some(true);
                SourceTally {
                    program: colors.contains(&"red") || lamp("1"),
                    preview: colors.contains(&"green") || lamp("2"),
                }
                .light()
            }
            TallySource::TallyArbiter { device_id, .. } => {
                // The device the listener registered as (an id), else the
                // one whose id or name is the setting.
                let devices = &state["devices"];
                let key = state["listener"]["device_id"]
                    .as_str()
                    .filter(|k| devices.get(*k).is_some());
                let d = match key {
                    Some(k) => &devices[k],
                    None => devices
                        .as_object()
                        .and_then(|m| {
                            m.get(device_id.as_str()).or_else(|| {
                                m.values().find(|d| d["name"].as_str() == Some(device_id))
                            })
                        })
                        .unwrap_or(&Value::Null),
                };
                reported(d).light()
            }
        }
    }

    /// How to open this source's switcher. Sources that reach the same
    /// switcher the same way share one device.
    fn request(&self, core: &Core) -> OpenRequest {
        let model = core
            .catalog()
            .device(self.spec())
            .and_then(|d| d.models.first())
            .map(|m| m.id.clone())
            .unwrap_or_default();
        let mut settings = Map::new();
        let (host, port) = match self {
            TallySource::Atem { host, port, .. } | TallySource::Vmix { host, port, .. } => {
                (host.clone(), *port)
            }
            TallySource::Tricaster { host, .. } => (host.clone(), None),
            TallySource::Obs {
                host,
                port,
                password,
                ..
            } => {
                if !password.is_empty() {
                    settings.insert("password".into(), Value::String(password.clone()));
                }
                (host.clone(), *port)
            }
            TallySource::Tsl { host, port, .. } => (host.clone(), Some(*port)),
            TallySource::TallyArbiter {
                host,
                port,
                device_id,
                username,
                password,
            } => {
                settings.insert("device_id".into(), Value::String(device_id.clone()));
                if !username.is_empty() {
                    settings.insert("username".into(), Value::String(username.clone()));
                    settings.insert("password".into(), Value::String(password.clone()));
                }
                (host.clone(), *port)
            }
        };
        OpenRequest {
            device: self.spec().into(),
            model,
            host,
            port,
            settings,
            monitor: true,
        }
    }
}

/// A source id, which some switchers report as a number.
fn id_of(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn lower(value: &Value) -> Option<String> {
    id_of(value).map(|s| s.to_ascii_lowercase())
}

fn flag(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

fn keys(value: &Value) -> impl Iterator<Item = &String> {
    value.as_object().into_iter().flat_map(|m| m.keys())
}

/// One source's tally as a device reports it.
fn reported(t: &Value) -> SourceTally {
    SourceTally {
        program: flag(&t["program"]),
        preview: flag(&t["preview"]),
    }
}

/// The switcher's own tally, once it has sent one.
fn own_tally(state: &Value) -> Option<BTreeMap<String, SourceTally>> {
    let list = state["tally"].as_object()?;
    Some(
        list.iter()
            .map(|(id, t)| (id.to_ascii_lowercase(), reported(t)))
            .collect(),
    )
}

/// An ATEM: its own tally, each M/E's buses and keyers, and the DSKs. M/E 1
/// is there before any state.
fn atem(state: &Value) -> Switcher {
    let mes = &state["mes"];
    let key = |k: &Value| Key {
        on_air: flag(&k["on_air"]),
        fill: id_of(&k["fill_source"]),
    };
    let one = "1".to_string();
    Switcher {
        tally: own_tally(state),
        mix_effects: keys(mes)
            .chain([&one])
            .map(|id| {
                let m = &mes[id];
                let me = MixEffect {
                    program: id_of(&m["program"]),
                    preview: id_of(&m["preview"]),
                    keyers: keys(&m["usk"]).map(|k| key(&m["usk"][k])).collect(),
                    layers: Vec::new(),
                };
                (id.clone(), me)
            })
            .collect(),
        dsks: keys(&state["dsks"])
            .map(|k| key(&state["dsks"][k]))
            .collect(),
        ..Default::default()
    }
}

/// vMix: its TALLY digits, which count an input on program as an overlay or
/// a stinger too; until the first TALLY line arrives, the active and preview
/// inputs stand in for them.
fn vmix(state: &Value) -> Switcher {
    Switcher {
        tally: own_tally(state),
        mix_effects: BTreeMap::from([(
            "1".to_string(),
            MixEffect {
                program: id_of(&state["program"]),
                preview: id_of(&state["preview"]),
                ..Default::default()
            },
        )]),
        ..Default::default()
    }
}

/// A TriCaster's main switcher: its own tally, its rows (else the switcher
/// dictionary's main sources) and its keys, which are downstream. It reports
/// the main sources in upper case and its tally in lower case.
fn tricaster(state: &Value) -> Switcher {
    let main = &state["switchers"]["main"];
    let row = |row: &str, name: &str| {
        lower(&main["rows"][row]["source"]).or_else(|| lower(&state["switcher"][name]))
    };
    Switcher {
        tally: own_tally(state),
        mix_effects: BTreeMap::from([(
            "main".to_string(),
            MixEffect {
                program: row("a", "program"),
                preview: row("b", "preview"),
                ..Default::default()
            },
        )]),
        dsks: (1..=4)
            .map(|n| {
                let layer = &main["layers"][format!("dsk{n}")];
                let overlay = &state["switcher"]["overlays"][(n - 1).to_string()];
                Key {
                    on_air: flag(&layer["on_air"]),
                    fill: lower(&layer["source"]).or_else(|| lower(&overlay["source"])),
                }
            })
            .collect(),
        ..Default::default()
    }
}

/// OBS: its scenes are the sources of one M/E, and the sources a scene shows
/// are layers over it.
fn obs(state: &Value) -> Switcher {
    let shown = |scene: &Value| -> Vec<String> {
        let items = &state["scene_items"][scene.as_str().unwrap_or_default()];
        keys(items)
            .map(|k| &items[k])
            .filter(|i| i["enabled"].as_bool() != Some(false))
            .filter_map(|i| i["source"].as_str().map(String::from))
            .collect()
    };
    let (program, preview) = (&state["program_scene"], &state["preview_scene"]);
    let live = shown(program).into_iter().map(|s| Layer {
        live: Some(s),
        staged: None,
    });
    let staged = shown(preview).into_iter().map(|s| Layer {
        live: None,
        staged: Some(s),
    });
    Switcher {
        mix_effects: BTreeMap::from([(
            "1".to_string(),
            MixEffect {
                program: id_of(program),
                preview: id_of(preview),
                keyers: Vec::new(),
                layers: live.chain(staged).collect(),
            },
        )]),
        ..Default::default()
    }
}

/// A source as it stands: the key it is for, its light and its switcher's
/// connection.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TallySourceStatus {
    pub key: String,
    pub source: TallySource,
    pub light: Light,
    /// The core's connection status (`connected`, `connecting`,
    /// `disconnected`...), or `failed` when the switcher could not be
    /// opened.
    pub connection: String,
    /// Why the switcher could not be opened.
    pub error: Option<String>,
}

struct Entry {
    key: String,
    source: TallySource,
    device: Result<DeviceId, String>,
}

struct Shared {
    core: Core,
    entries: Vec<Entry>,
    lights: Mutex<HashMap<String, Light>>,
    subscribers: Mutex<Vec<Sender<(String, Light)>>>,
    stop: AtomicBool,
}

impl Shared {
    fn source_light(&self, entry: &Entry) -> Light {
        entry
            .device
            .as_ref()
            .ok()
            .and_then(|id| self.core.snapshot(*id))
            // Nobody can vouch for what a switcher that is not connected has
            // on air, so its lights go out rather than lie.
            .filter(|d| {
                matches!(
                    d.connection,
                    Connection::Connected | Connection::Unmonitored
                )
            })
            .map_or(Light::Off, |d| entry.source.light(&d.state))
    }

    /// Work out again the light of every key watching one of `devices`,
    /// and tell subscribers of each that changed.
    fn update(&self, devices: Option<&HashSet<DeviceId>>) {
        let mut keys: Vec<&str> = Vec::new();
        for e in &self.entries {
            let touched = match (&e.device, devices) {
                (_, None) => true,
                (Ok(id), Some(set)) => set.contains(id),
                (Err(_), Some(_)) => false,
            };
            if touched && !keys.contains(&e.key.as_str()) {
                keys.push(&e.key);
            }
        }
        let mut changed = Vec::new();
        {
            let mut lights = self.lights.lock().unwrap();
            for key in keys {
                let light = self
                    .entries
                    .iter()
                    .filter(|e| e.key == key)
                    .map(|e| self.source_light(e))
                    .max()
                    .unwrap_or(Light::Off);
                if lights.insert(key.to_string(), light) != Some(light) {
                    changed.push((key.to_string(), light));
                }
            }
        }
        if !changed.is_empty() {
            self.subscribers
                .lock()
                .unwrap()
                .retain(|s| changed.iter().all(|c| s.send(c.clone()).is_ok()));
        }
    }
}

/// The tally of every key from every source set up for it. Dropping it, or
/// [`TallyHub::close`], closes its switchers.
pub struct TallyHub {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl TallyHub {
    /// Opens a hub for `sources`, each a key (one of the consumer's things)
    /// and a source for it. A key may have several sources: its light is
    /// the highest of theirs. A source whose switcher cannot be opened is
    /// reported in [`TallyHub::status`]; the others still work.
    pub fn new(sources: Vec<(String, TallySource)>) -> Result<TallyHub, String> {
        TallyHub::with_options(sources, CoreOptions::new())
    }

    /// As [`TallyHub::new`], with the hub's core built from `options` (its
    /// bind address, say). The tally integrations are always built in.
    pub fn with_options(
        sources: Vec<(String, TallySource)>,
        options: CoreOptions,
    ) -> Result<TallyHub, String> {
        TallyHub::open(sources, options, TallySource::request)
    }

    fn open(
        sources: Vec<(String, TallySource)>,
        options: CoreOptions,
        request: impl Fn(&TallySource, &Core) -> OpenRequest,
    ) -> Result<TallyHub, String> {
        let core = Core::with_options(options.devices(SPECS)).map_err(|e| format!("tally: {e}"))?;
        let mut opened: HashMap<String, Result<DeviceId, String>> = HashMap::new();
        let mut entries = Vec::new();
        for (key, source) in sources {
            let request = request(&source, &core);
            let same = crate::value::to_value(&request)
                .map(|v| v.to_string())
                .unwrap_or_default();
            let device = opened
                .entry(same)
                .or_insert_with(|| core.open(request).map_err(|e| e.to_string()))
                .clone();
            entries.push(Entry {
                key,
                source,
                device,
            });
        }
        let lights = entries
            .iter()
            .map(|e| (e.key.clone(), Light::Off))
            .collect();
        let shared = Arc::new(Shared {
            core,
            entries,
            lights: Mutex::new(lights),
            subscribers: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });
        shared.update(None);
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("tally".into())
            .spawn(move || {
                while !worker.stop.load(Ordering::Acquire) {
                    let events = worker.core.block_on(worker.core.next_events(256));
                    let devices: HashSet<DeviceId> = events
                        .iter()
                        .filter_map(|e| match e {
                            Event::State { device, .. }
                            | Event::Connection { device, .. }
                            | Event::Closed { device } => Some(*device),
                            _ => None,
                        })
                        .collect();
                    if !devices.is_empty() {
                        worker.update(Some(&devices));
                    }
                }
            })
            .map_err(|e| format!("tally: {e}"))?;
        Ok(TallyHub {
            shared,
            thread: Some(thread),
        })
    }

    /// The key's light: `Off` for a key the hub does not know.
    pub fn light(&self, key: &str) -> Light {
        self.shared
            .lights
            .lock()
            .unwrap()
            .get(key)
            .copied()
            .unwrap_or(Light::Off)
    }

    /// Every key's light now, then each change as it happens, until the
    /// hub closes.
    pub fn subscribe(&self) -> Receiver<(String, Light)> {
        let (sender, receiver) = channel();
        let mut subscribers = self.shared.subscribers.lock().unwrap();
        let lights = self.shared.lights.lock().unwrap();
        let mut keys: Vec<&String> = Vec::new();
        for e in &self.shared.entries {
            if !keys.contains(&&e.key) {
                keys.push(&e.key);
            }
        }
        for key in keys {
            let _ = sender.send((key.clone(), lights[key]));
        }
        subscribers.push(sender);
        receiver
    }

    /// Each source: its key, light and switcher's connection.
    pub fn status(&self) -> Vec<TallySourceStatus> {
        self.shared
            .entries
            .iter()
            .map(|e| {
                let snapshot = e
                    .device
                    .as_ref()
                    .ok()
                    .and_then(|id| self.shared.core.snapshot(*id));
                TallySourceStatus {
                    key: e.key.clone(),
                    source: e.source.clone(),
                    light: self.shared.source_light(e),
                    connection: snapshot
                        .as_ref()
                        .and_then(|d| crate::value::to_value(&d.connection).ok())
                        .and_then(|v| {
                            v.as_str()
                                .map(String::from)
                                .or_else(|| v["status"].as_str().map(String::from))
                        })
                        .unwrap_or_else(|| "failed".into()),
                    error: e.device.as_ref().err().cloned(),
                }
            })
            .collect()
    }

    /// Closes every switcher, waiting briefly for each to finish.
    pub fn close(self) {}
}

impl Drop for TallyHub {
    fn drop(&mut self) {
        // On a thread of its own: closing blocks on the core's runtime,
        // which cannot be done from inside a consumer's async task.
        let shared = Arc::clone(&self.shared);
        let thread = self.thread.take();
        let closing = std::thread::spawn(move || {
            shared.stop.store(true, Ordering::Release);
            shared.core.interrupt_events();
            if let Some(thread) = thread {
                let _ = thread.join();
            }
            shared.core.close_all_blocking(Duration::from_millis(500));
        });
        let _ = closing.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn each_switcher_s_state_maps_to_this_camera_s_light() {
        let atem = TallySource::Atem {
            host: "a".into(),
            port: None,
            me: 1,
            input: 2,
        };
        assert_eq!(
            atem.light(&json!({"mes": {"1": {"program": 2, "preview": 3}}})),
            Light::Program
        );
        assert_eq!(
            atem.light(&json!({"mes": {"1": {"program": 1, "preview": 2}}})),
            Light::Preview
        );
        assert_eq!(
            atem.light(&json!({"mes": {"2": {"program": 2}}})),
            Light::Off
        );

        let vmix = TallySource::Vmix {
            host: "v".into(),
            port: None,
            input: 4,
        };
        assert_eq!(
            vmix.light(&json!({"program": 4, "preview": 1})),
            Light::Program
        );
        assert_eq!(
            vmix.light(&json!({"program": 1, "preview": 4})),
            Light::Preview
        );
        // Once TALLY has arrived, its digits decide: input 4 on program only
        // as an overlay, while input 1 is the active input.
        let overlaid = json!({"program": 1, "preview": 2, "tally": {
            "1": {"program": true, "preview": false},
            "2": {"program": false, "preview": true},
            "4": {"program": true, "preview": false},
        }});
        assert_eq!(vmix.light(&overlaid), Light::Program);
        let previewed = json!({"program": 1, "preview": 2, "tally": {
            "4": {"program": false, "preview": true},
        }});
        assert_eq!(vmix.light(&previewed), Light::Preview);
        let off = json!({"program": 4, "tally": {"4": {"program": false, "preview": false}}});
        assert_eq!(vmix.light(&off), Light::Off);
        // An input vMix no longer has.
        assert_eq!(vmix.light(&json!({"tally": {"4": null}})), Light::Off);

        let tc = TallySource::Tricaster {
            host: "t".into(),
            input: "INPUT1".into(),
        };
        assert_eq!(
            tc.light(&json!({"switcher": {"program": "input1", "preview": "INPUT2"}})),
            Light::Program
        );

        let obs = TallySource::Obs {
            host: "o".into(),
            port: None,
            password: String::new(),
            name: "Cam A".into(),
        };
        let state = json!({
            "program_scene": "Wide", "preview_scene": "Cam A",
            "scene_items": {"Wide": {"1": {"source": "Cam B", "enabled": true}, "2": {"source": "Cam A", "enabled": false}}},
        });
        assert_eq!(
            obs.light(&state),
            Light::Preview,
            "a hidden item isn't on program"
        );
        let state = json!({"program_scene": "Wide", "scene_items": {"Wide": {"1": {"source": "Cam A", "enabled": true}}}});
        assert_eq!(obs.light(&state), Light::Program);

        let ta = TallySource::TallyArbiter {
            host: "t".into(),
            port: None,
            device_id: "Camera 2".into(),
            username: String::new(),
            password: String::new(),
        };
        assert_eq!(ta.spec(), "tally-arbiter");
        // Registered as a listener: its id is in the state.
        let st = json!({
            "listener": {"device_id": "d2", "registered": true},
            "devices": {"d1": {"name": "Camera 1", "program": true}, "d2": {"name": "Camera 2", "preview": true}},
        });
        assert_eq!(ta.light(&st), Light::Preview);
        // Not registered: found by name.
        let st = json!({"devices": {"d2": {"name": "Camera 2", "program": true, "preview": true}}});
        assert_eq!(ta.light(&st), Light::Program);
        assert_eq!(ta.light(&json!({})), Light::Off);
        let parsed: TallySource =
            serde_json::from_str(r#"{"kind":"tallyArbiter","host":"10.0.0.4","deviceId":"d2"}"#)
                .unwrap();
        assert!(
            matches!(parsed, TallySource::TallyArbiter { ref device_id, port: None, .. } if device_id == "d2")
        );
        let tsl = TallySource::Tsl {
            host: "s".into(),
            port: 8900,
            screen: 0,
            index: 3,
        };
        let red = json!({"screens": {"0": {"displays": {"3": {"tally": {"lh": "red", "text": "off", "rh": "off"}}}}}});
        assert_eq!(tsl.light(&red), Light::Program);
        let lamp2 =
            json!({"screens": {"0": {"displays": {"3": {"lamps": {"1": false, "2": true}}}}}});
        assert_eq!(tsl.light(&lamp2), Light::Preview);
    }

    #[test]
    fn sources_read_from_the_app_s_json() {
        let list: Vec<TallySource> = serde_json::from_str(
            r#"[{"kind":"atem","host":"10.0.0.9","input":3},{"kind":"tsl","host":"10.0.0.8","port":8900,"index":2}]"#,
        )
        .unwrap();
        assert_eq!(
            list[0],
            TallySource::Atem {
                host: "10.0.0.9".into(),
                port: None,
                me: 1,
                input: 3
            }
        );
        assert_eq!(
            list[1],
            TallySource::Tsl {
                host: "10.0.0.8".into(),
                port: 8900,
                screen: 0,
                index: 2
            }
        );
    }

    fn loopback() -> CoreOptions {
        CoreOptions::new().bind_address(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
    }

    /// The core accepts each source's settings (Tally Arbiter's device id
    /// and login among them), even with nothing listening yet; two keys on
    /// one switcher share its device.
    #[test]
    fn the_core_opens_every_kind_of_source() {
        let sources: Vec<TallySource> = serde_json::from_str(
            r#"[{"kind":"tallyArbiter","host":"127.0.0.1","port":1,"deviceId":"Camera 2","username":"producer","password":"x"},
                {"kind":"tsl","host":"127.0.0.1","port":0,"index":1},
                {"kind":"tsl","host":"127.0.0.1","port":0,"index":2},
                {"kind":"atem","host":"127.0.0.1","input":1},
                {"kind":"vmix","host":"127.0.0.1","input":1},
                {"kind":"obs","host":"127.0.0.1","port":1,"name":"Cam"},
                {"kind":"tricaster","host":"127.0.0.1","input":"INPUT1"}]"#,
        )
        .unwrap();
        let keyed = sources
            .into_iter()
            .enumerate()
            .map(|(i, s)| (format!("k{i}"), s))
            .collect();
        let hub = TallyHub::with_options(keyed, loopback()).unwrap();
        for e in &hub.shared.entries {
            assert!(e.device.is_ok(), "{:?}: {:?}", e.source, e.device);
        }
        assert_eq!(hub.shared.entries[1].device, hub.shared.entries[2].device);
        let status = hub.status();
        assert_eq!(status.len(), 7);
        assert!(status
            .iter()
            .all(|s| s.light == Light::Off && s.error.is_none()));
        assert_eq!(hub.light("k0"), Light::Off);
        assert_eq!(hub.light("unknown"), Light::Off);
        hub.close();
    }

    fn on_atem(me: u32, input: i64) -> TallySource {
        TallySource::Atem {
            host: "a".into(),
            port: None,
            me,
            input,
        }
    }

    #[test]
    fn an_atem_s_own_tally_decides_for_its_first_m_e() {
        // Input 3 is keyed over input 1.
        let state = json!({
            "mes": {"1": {"program": 1, "preview": 2}, "2": {"program": 3, "preview": 1}},
            "tally": {
                "1": {"program": true, "preview": false},
                "2": {"program": false, "preview": true},
                "3": {"program": true, "preview": false},
                "4": {"program": false, "preview": false},
            },
        });
        for (input, light) in [
            (1, Light::Program),
            (2, Light::Preview),
            (3, Light::Program),
            (4, Light::Off),
            (5, Light::Off),
        ] {
            assert_eq!(on_atem(1, input).light(&state), light, "input {input}");
        }
        // Its other M/Es go by their own buses.
        assert_eq!(on_atem(2, 3).light(&state), Light::Program);
        assert_eq!(on_atem(2, 1).light(&state), Light::Preview);
        assert_eq!(on_atem(2, 2).light(&state), Light::Off);
    }

    #[test]
    fn atem_keyers_count_on_every_m_e_and_dsks_on_the_first() {
        // As before the first tally arrives.
        let state = json!({
            "mes": {
                "1": {"program": 1, "preview": 2, "usk": {
                    "1": {"on_air": true, "fill_source": 3},
                    "2": {"on_air": false, "fill_source": 4},
                }},
                "2": {"program": 5, "preview": 6, "usk": {
                    "1": {"on_air": true, "fill_source": 7},
                    "2": {"on_air": false, "fill_source": 8},
                }},
            },
            "dsks": {"1": {"on_air": true, "fill_source": 9}, "2": {"on_air": false, "fill_source": 10}},
        });
        for (me, lit) in [(1, [1, 3, 9]), (2, [5, 7, 0])] {
            for input in 1..=10 {
                let light = on_atem(me, input).light(&state);
                assert_eq!(
                    light == Light::Program,
                    lit.contains(&input),
                    "M/E {me} input {input}: {light:?}"
                );
            }
        }
        assert_eq!(on_atem(1, 2).light(&state), Light::Preview);
        assert_eq!(on_atem(2, 6).light(&state), Light::Preview);
    }

    #[test]
    fn a_tricaster_s_layers_light_its_sources() {
        let on = |input: &str, state: &Value| {
            TallySource::Tricaster {
                host: "t".into(),
                input: input.into(),
            }
            .light(state)
        };
        // Before its tally list: the main row, and its keys that are on.
        let mut state = json!({
            "switcher": {
                "program": "INPUT1", "preview": "INPUT2",
                "overlays": {"0": {"source": "GFX1"}, "1": {"source": "GFX2"}},
            },
            "switchers": {"main": {"layers": {
                "dsk1": {"on_air": true},
                "dsk2": {"on_air": false},
                "dsk3": {"on_air": true, "source": "ddr2"},
            }}},
        });
        assert_eq!(on("INPUT1", &state), Light::Program);
        assert_eq!(on("Input2", &state), Light::Preview);
        assert_eq!(on("GFX1", &state), Light::Program);
        assert_eq!(on("GFX2", &state), Light::Off);
        assert_eq!(on("DDR2", &state), Light::Program);
        // Its list then decides, layers included, whatever the case.
        state["tally"] = json!({
            "input3": {"program": true, "preview": false},
            "ddr1": {"program": false, "preview": true},
        });
        assert_eq!(on("INPUT3", &state), Light::Program);
        assert_eq!(on("Ddr1", &state), Light::Preview);
        assert_eq!(on("INPUT1", &state), Light::Off, "missing from the list");
    }

    /// A hub on a simulated TriCaster (the web port is fixed, so the test
    /// opens it on another): the switcher dictionary decides until the
    /// tally list is there, then the list does, layers included.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hub_follows_a_tricaster_s_tally_list() {
        use futures_util::SinkExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::Notify;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let listed = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(Notify::new());
        let (has_list, notify) = (listed.clone(), changed.clone());
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let (has_list, notify) = (has_list.clone(), notify.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = tcp.peek(&mut buf).await.unwrap_or(0);
                    if String::from_utf8_lossy(&buf[..n]).contains("/v1/change_notifications") {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        notify.notified().await;
                        let tally = tokio_tungstenite::tungstenite::Message::text("tally");
                        let _ = ws.send(tally).await;
                        // Stays open until the hub closes it.
                        while let Some(Ok(_)) = futures_util::StreamExt::next(&mut ws).await {}
                        return;
                    }
                    let mut head = Vec::new();
                    while let Ok(n @ 1..) = tcp.read(&mut buf).await {
                        head.extend_from_slice(&buf[..n]);
                        while let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            let request = String::from_utf8_lossy(&head[..end]).into_owned();
                            head.drain(..end + 4);
                            let target = request.split(' ').nth(1).unwrap_or("");
                            let (status, body) = match target {
                                "/v1/live" => (200, "true"),
                                "/v1/dictionary?key=switcher" => (
                                    200,
                                    r#"<switcher_update main_source="INPUT1" preview_source="INPUT2"/>"#,
                                ),
                                "/v1/dictionary?key=tally" if has_list.load(Ordering::SeqCst) => (
                                    200,
                                    r#"<tally><column name="input1" index="0" on_pgm="true" on_prev="false"/><column name="input2" index="1" on_pgm="false" on_prev="false"/><column name="ddr1" index="16" on_pgm="true" on_prev="false"/></tally>"#,
                                ),
                                _ => (404, ""),
                            };
                            let reply = format!(
                                "HTTP/1.1 {status} X\r\ncontent-type: text/xml\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            if tcp.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let keyed = ["INPUT1", "INPUT2", "DDR1"]
            .map(|input| {
                let source = TallySource::Tricaster {
                    host: "127.0.0.1".into(),
                    input: input.into(),
                };
                (input.to_string(), source)
            })
            .to_vec();
        let hub = TallyHub::open(keyed, loopback(), |source, core| OpenRequest {
            port: Some(port),
            ..source.request(core)
        })
        .unwrap();
        let until = |what: &str, lights: [Light; 3]| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while ["INPUT1", "INPUT2", "DDR1"].map(|k| hub.light(k)) != lights {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: {:?}",
                    hub.status()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until("the main row", [Light::Program, Light::Preview, Light::Off]);
        listed.store(true, Ordering::SeqCst);
        changed.notify_one();
        until(
            "the list, with a player on a layer",
            [Light::Program, Light::Off, Light::Program],
        );
        hub.close();
    }
}
