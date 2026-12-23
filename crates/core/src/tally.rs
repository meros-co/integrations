//! Tally for a consumer's own things (a camera app's cameras, a monitor
//! app's streams): whether each is on program or preview, from the
//! switchers the user set up. Each source names one switcher and the input
//! that is this thing on it: ATEM, vMix, OBS Studio, TriCaster, TSL UMD
//! (which Ross and most other switchers send) and Tally Arbiter.
//!
//! A [`TallyHub`] opens each switcher once in a core of its own, however
//! many keys watch it, and keeps every key's light current from the
//! switchers' state. It only receives: it never sends tally anywhere.
//! Built with the `tally` feature, which builds in the six integrations.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::value::{Map, Value};
use crate::{Core, CoreOptions, DeviceId, Event, OpenRequest};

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
    /// A Blackmagic ATEM: the key is source `input` on M/E `me`. `port`
    /// is the switcher's UDP port when it is not 9910.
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
    /// A NewTek TriCaster: the key is source `input` (INPUT1, ...).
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
        let on = |program: bool, preview: bool| {
            if program {
                Light::Program
            } else if preview {
                Light::Preview
            } else {
                Light::Off
            }
        };
        match self {
            TallySource::Atem { me, input, .. } => {
                let m = &state["mes"][me.to_string()];
                on(
                    m["program"].as_i64() == Some(*input),
                    m["preview"].as_i64() == Some(*input),
                )
            }
            // vMix's TALLY digits count an input on program as an overlay or
            // a stinger too; until the first TALLY line arrives, the active
            // and preview inputs stand in for them.
            TallySource::Vmix { input, .. } if state["tally"].is_object() => {
                let t = &state["tally"][input.to_string()];
                on(
                    t["program"].as_bool() == Some(true),
                    t["preview"].as_bool() == Some(true),
                )
            }
            TallySource::Vmix { input, .. } => on(
                state["program"].as_i64() == Some(*input),
                state["preview"].as_i64() == Some(*input),
            ),
            TallySource::Tricaster { input, .. } => {
                let is = |k: &str| {
                    state["switcher"][k]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(input))
                };
                on(is("program"), is("preview"))
            }
            TallySource::Obs { name, .. } => {
                let shows = |scene_key: &str| {
                    let Some(scene) = state[scene_key].as_str() else {
                        return false;
                    };
                    scene == name
                        || state["scene_items"][scene]
                            .as_object()
                            .is_some_and(|items| {
                                items.values().any(|i| {
                                    i["source"].as_str() == Some(name)
                                        && i["enabled"].as_bool() != Some(false)
                                })
                            })
                };
                on(shows("program_scene"), shows("preview_scene"))
            }
            TallySource::Tsl { screen, index, .. } => {
                let d = &state["screens"][screen.to_string()]["displays"][index.to_string()];
                let colors: Vec<&str> = [&d["tally"]["lh"], &d["tally"]["text"], &d["tally"]["rh"]]
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect();
                // TSL 3.1/4.0 carry four on/off lamps: 1 program, 2 preview.
                let lamp = |n: &str| d["lamps"][n].as_bool() == Some(true);
                on(
                    colors.contains(&"red") || lamp("1"),
                    colors.contains(&"green") || lamp("2"),
                )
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
                on(
                    d["program"].as_bool() == Some(true),
                    d["preview"].as_bool() == Some(true),
                )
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
        let core = Core::with_options(options.devices(SPECS)).map_err(|e| format!("tally: {e}"))?;
        let mut opened: HashMap<String, Result<DeviceId, String>> = HashMap::new();
        let mut entries = Vec::new();
        for (key, source) in sources {
            let request = source.request(&core);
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
}
