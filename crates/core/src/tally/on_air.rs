//! Which sources are on program and preview, across every switcher.
//!
//! Each M/E has the sources it puts on program (its program bus, on-air
//! keyers, live layers and, for the main M/E, on-air downstream keyers) and
//! on preview. A switcher that computes its own tally (an ATEM, vMix or
//! TriCaster does) is believed as it reports, for its main M/E; its other
//! M/Es count only where a source is set to carry their program, since what
//! it shows of them itself is in its own tally already. A stale switcher
//! contributes nothing: nobody can vouch for what it has on air, so its
//! lights go out rather than lie.
//!
//! Switchers chain: a source can carry another M/E's program (a software
//! M/E's source fed by a capture of an ATEM's program, or an ATEM input fed
//! by a software M/E's output). An M/E's program is on air when a source
//! carrying it is on program of an M/E that is itself on air; an M/E whose
//! program nothing carries is on air (it goes straight to outputs). Its
//! sources are on air only as far as it is: a camera on the ATEM's program
//! is on preview while the ATEM's feed waits on the software M/E's preview,
//! and off when the software M/E shows something else.
//!
//! [`compute`] answers for every switcher together. [`Switcher::light`]
//! answers for one source on one M/E, whatever carries that M/E's program:
//! it is what a [`super::TallyHub`] shows.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::Light;

/// Whether a source is on program or preview.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceTally {
    pub program: bool,
    pub preview: bool,
}

impl SourceTally {
    /// The one light to show: program over preview.
    pub fn light(self) -> Light {
        if self.program {
            Light::Program
        } else if self.preview {
            Light::Preview
        } else {
            Light::Off
        }
    }
}

/// A keyer, upstream or downstream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Key {
    pub on_air: bool,
    /// The source it shows.
    pub fill: Option<String>,
}

/// A layer over an M/E's background.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layer {
    /// The source it shows on program, while it is live.
    pub live: Option<String>,
    /// The source it is staged to show, which the preview bus shows.
    pub staged: Option<String>,
}

/// What one M/E has on its buses, by source id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MixEffect {
    pub program: Option<String>,
    pub preview: Option<String>,
    pub keyers: Vec<Key>,
    pub layers: Vec<Layer>,
}

/// One switcher, as far as tally goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Switcher {
    /// Its state cannot be trusted as current (it is disconnected).
    pub stale: bool,
    /// Tally as the switcher itself computes it, by source id, once it has
    /// reported one: a source missing from it is off. Without it, tally is
    /// worked out from the M/Es and keyers.
    pub tally: Option<BTreeMap<String, SourceTally>>,
    /// Its M/Es by id. The first is the main one.
    pub mix_effects: BTreeMap<String, MixEffect>,
    /// Downstream keyers, which sit on the main M/E.
    pub dsks: Vec<Key>,
    /// Its sources that carry an M/E's program, each with the
    /// [`program_id`] it carries.
    pub carries: BTreeMap<String, String>,
}

/// The id of the program M/E `me` of `switcher` puts out. The main M/E of a
/// switcher that has its own tally but no M/Es yet is `1`.
pub fn program_id(switcher: &str, me: &str) -> String {
    format!("{switcher}:{me}:pgm")
}

/// The key [`compute`] gives a switcher's source.
pub fn source_ref(switcher: &str, source: &str) -> String {
    format!("{switcher}/{source}")
}

/// The sources an M/E puts on program and preview.
#[derive(Default)]
struct Buses {
    program: BTreeSet<String>,
    preview: BTreeSet<String>,
}

impl Buses {
    /// A switcher's own tally.
    fn reported(tally: &BTreeMap<String, SourceTally>) -> Buses {
        let pick = |on: fn(&SourceTally) -> bool| {
            tally
                .iter()
                .filter(|(_, t)| on(t))
                .map(|(s, _)| s.clone())
                .collect()
        };
        Buses {
            program: pick(|t| t.program),
            preview: pick(|t| t.preview),
        }
    }

    fn tally(&self, source: &str) -> SourceTally {
        SourceTally {
            program: self.program.contains(source),
            preview: self.preview.contains(source),
        }
    }
}

impl Switcher {
    fn main(&self) -> Option<&String> {
        self.mix_effects.keys().next()
    }

    /// What M/E `id` has on its buses, from its rows, keyers and layers.
    fn buses(&self, id: &str) -> Buses {
        let Some(me) = self.mix_effects.get(id) else {
            return Buses::default();
        };
        let on_air = |keys: &[Key]| -> Vec<String> {
            keys.iter()
                .filter(|k| k.on_air)
                .filter_map(|k| k.fill.clone())
                .collect()
        };
        let mut program: BTreeSet<String> = me.program.iter().cloned().collect();
        program.extend(on_air(&me.keyers));
        // Downstream keyers sit on the M/E that feeds the switcher's program.
        if self.main().is_some_and(|m| m == id) {
            program.extend(on_air(&self.dsks));
        }
        program.extend(me.layers.iter().filter_map(|l| l.live.clone()));
        let mut preview: BTreeSet<String> = me.preview.iter().cloned().collect();
        preview.extend(me.layers.iter().filter_map(|l| l.staged.clone()));
        Buses { program, preview }
    }

    /// Each M/E's buses. The switcher's own tally, where it has one, is its
    /// main M/E's, and is the whole answer for the switcher but for the
    /// other M/Es that are `carried`.
    fn mixes(&self, carried: impl Fn(&str) -> bool) -> BTreeMap<String, Buses> {
        let mut own = BTreeMap::new();
        if let Some(t) = &self.tally {
            let main = self.main().map_or("1", |m| m);
            own.insert(main.to_string(), Buses::reported(t));
        }
        for id in self.mix_effects.keys() {
            if self.tally.is_none() || (!own.contains_key(id) && carried(id)) {
                own.insert(id.clone(), self.buses(id));
            }
        }
        own
    }

    /// The light of `source` on M/E `me` alone. The switcher's own tally,
    /// where it has one, is its main M/E's; the others are worked out from
    /// their rows, keyers and layers.
    pub fn light(&self, me: &str, source: &str) -> Light {
        if self.stale {
            return Light::Off;
        }
        let buses = match &self.tally {
            Some(t) if self.main().is_some_and(|m| m == me) => Buses::reported(t),
            _ => self.buses(me),
        };
        buses.tally(source).light()
    }
}

/// Where an M/E's program reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Air {
    Program,
    Preview,
    Off,
}

/// One M/E and its switcher.
struct Node<'a> {
    switcher: &'a str,
    buses: Buses,
}

/// What carries each program: (switcher, source).
type Carriers<'a> = BTreeMap<&'a str, Vec<(&'a str, &'a str)>>;

/// The tally of every source on program or preview, by [`source_ref`], from
/// every switcher by its id. A source that is neither is left out.
pub fn compute(switchers: &BTreeMap<String, Switcher>) -> BTreeMap<String, SourceTally> {
    let live = || switchers.iter().filter(|(_, s)| !s.stale);
    let mut carriers: Carriers = BTreeMap::new();
    for (id, switcher) in live() {
        for (source, program) in &switcher.carries {
            carriers.entry(program).or_default().push((id, source));
        }
    }
    // M/Es by the program id they publish.
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    for (id, switcher) in live() {
        let carried = |me: &str| carriers.contains_key(program_id(id, me).as_str());
        for (me, buses) in switcher.mixes(carried) {
            nodes.insert(
                program_id(id, &me),
                Node {
                    switcher: id,
                    buses,
                },
            );
        }
    }

    let mut memo: BTreeMap<String, Air> = BTreeMap::new();
    let mut tally: BTreeMap<String, SourceTally> = BTreeMap::new();
    for (program, node) in &nodes {
        let air = air_of(program, &nodes, &carriers, &mut memo, &mut BTreeSet::new());
        for source in &node.buses.program {
            let t = tally.entry(source_ref(node.switcher, source)).or_default();
            match air {
                Air::Program => t.program = true,
                Air::Preview => t.preview = true,
                Air::Off => {}
            }
        }
        if air == Air::Program {
            for source in &node.buses.preview {
                tally
                    .entry(source_ref(node.switcher, source))
                    .or_default()
                    .preview = true;
            }
        }
    }
    tally.retain(|_, t| t.program || t.preview);
    tally
}

/// Where a program reaches, following what carries it downstream.
fn air_of(
    program: &str,
    nodes: &BTreeMap<String, Node>,
    carriers: &Carriers,
    memo: &mut BTreeMap<String, Air>,
    visiting: &mut BTreeSet<String>,
) -> Air {
    if let Some(air) = memo.get(program) {
        return *air;
    }
    let Some(carried_by) = carriers.get(program) else {
        return Air::Program;
    };
    // A loop (two M/Es each showing the other) reaches nowhere.
    if !visiting.insert(program.to_string()) {
        return Air::Off;
    }
    let mut air = Air::Off;
    for &(switcher, source) in carried_by {
        let downstream = nodes.iter().filter(|(_, n)| {
            n.switcher == switcher
                && (n.buses.program.contains(source) || n.buses.preview.contains(source))
        });
        for (id, node) in downstream {
            let there = air_of(id, nodes, carriers, memo, visiting);
            let on = node.buses.tally(source);
            if on.program && there == Air::Program {
                air = Air::Program;
            } else if air == Air::Off
                && ((on.program && there == Air::Preview) || (on.preview && there == Air::Program))
            {
                air = Air::Preview;
            }
        }
        if air == Air::Program {
            break;
        }
    }
    visiting.remove(program);
    memo.insert(program.to_string(), air);
    air
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(on_air: bool, fill: &str) -> Key {
        Key {
            on_air,
            fill: Some(fill.into()),
        }
    }

    fn on(program: bool, preview: bool) -> SourceTally {
        SourceTally { program, preview }
    }

    fn switcher() -> Switcher {
        Switcher {
            mix_effects: BTreeMap::from([(
                "1".into(),
                MixEffect {
                    program: Some("1".into()),
                    preview: Some("2".into()),
                    keyers: vec![key(true, "5"), key(false, "6")],
                    layers: Vec::new(),
                },
            )]),
            dsks: vec![key(true, "7")],
            ..Default::default()
        }
    }

    fn alone(s: Switcher) -> BTreeMap<String, SourceTally> {
        compute(&BTreeMap::from([("sw".to_string(), s)]))
    }

    #[test]
    fn computes_from_mes_and_on_air_keyers() {
        let t = alone(switcher());
        let on = |r: &str| t.get(r).copied().unwrap_or_default();
        assert!(on("sw/1").program && !on("sw/1").preview);
        assert!(on("sw/2").preview && !on("sw/2").program);
        assert!(on("sw/5").program, "on-air keyer fill");
        assert!(!t.contains_key("sw/6"), "off-air keyer fill");
        assert!(on("sw/7").program, "on-air DSK fill");
    }

    #[test]
    fn believes_the_switchers_own_tally() {
        let mut s = switcher();
        s.tally = Some(BTreeMap::from([("3".into(), on(true, false))]));
        assert_eq!(alone(s).keys().collect::<Vec<_>>(), vec!["sw/3"]);
    }

    #[test]
    fn a_stale_switcher_lights_nothing() {
        let mut s = switcher();
        s.stale = true;
        assert_eq!(s.light("1", "1"), Light::Off);
        assert!(alone(s).is_empty());
    }

    #[test]
    fn live_layers_are_on_program_and_staged_ones_on_preview() {
        let mut s = switcher();
        s.mix_effects.get_mut("1").unwrap().layers = vec![
            Layer {
                live: Some("8".into()),
                staged: None,
            },
            Layer {
                live: None,
                staged: Some("9".into()),
            },
        ];
        let t = alone(s);
        assert_eq!(t["sw/8"], on(true, false));
        assert_eq!(t["sw/9"], on(false, true));
    }

    #[test]
    fn one_m_e_s_light_counts_its_own_keyers_and_the_main_one_s_dsks() {
        let mut s = switcher();
        s.mix_effects.insert(
            "2".into(),
            MixEffect {
                program: Some("3".into()),
                preview: Some("5".into()),
                keyers: vec![key(true, "4")],
                layers: Vec::new(),
            },
        );
        assert_eq!(s.light("1", "5"), Light::Program, "M/E 1's keyer");
        assert_eq!(s.light("1", "7"), Light::Program, "the DSK");
        assert_eq!(s.light("1", "3"), Light::Off);
        assert_eq!(s.light("2", "3"), Light::Program);
        assert_eq!(s.light("2", "4"), Light::Program, "M/E 2's keyer");
        assert_eq!(s.light("2", "5"), Light::Preview);
        assert_eq!(s.light("2", "7"), Light::Off, "DSKs are not on M/E 2");
        // The switcher's own tally is the main M/E's.
        s.tally = Some(BTreeMap::from([("9".into(), on(true, false))]));
        assert_eq!(s.light("1", "9"), Light::Program);
        assert_eq!(s.light("1", "1"), Light::Off, "missing from its tally");
        assert_eq!(s.light("2", "4"), Light::Program);
        assert_eq!(s.light("3", "9"), Light::Off, "no such M/E");
    }

    /// An ATEM (with its own tally) whose program a capture input brings
    /// into a software M/E, which also has a graphics source.
    fn hybrid(software_program: &str, software_preview: &str) -> BTreeMap<String, Switcher> {
        let atem = Switcher {
            tally: Some(BTreeMap::from([
                ("cam1".into(), on(true, false)),
                ("cam2".into(), on(false, true)),
            ])),
            ..Default::default()
        };
        let software = Switcher {
            mix_effects: BTreeMap::from([(
                "1".into(),
                MixEffect {
                    program: Some(software_program.into()),
                    preview: Some(software_preview.into()),
                    ..Default::default()
                },
            )]),
            carries: BTreeMap::from([("1".into(), program_id("atem", "1"))]),
            ..Default::default()
        };
        BTreeMap::from([("atem".into(), atem), ("sw".into(), software)])
    }

    #[test]
    fn hardware_tally_follows_its_program_through_a_software_m_e() {
        let on = |t: &BTreeMap<String, SourceTally>, r: &str| t.get(r).copied().unwrap_or_default();
        // The ATEM's feed on the software M/E's program: its program camera
        // is on air, its preview camera on preview.
        let t = compute(&hybrid("1", "2"));
        assert!(on(&t, "atem/cam1").program);
        assert!(on(&t, "atem/cam2").preview && !on(&t, "atem/cam2").program);
        assert!(on(&t, "sw/1").program);
        // The feed waiting on the software preview: the ATEM's program camera
        // would go on air at the next take, so it's on preview.
        let t = compute(&hybrid("2", "1"));
        assert!(!on(&t, "atem/cam1").program && on(&t, "atem/cam1").preview);
        assert!(
            !t.contains_key("atem/cam2"),
            "a preview behind a preview is off"
        );
        assert!(on(&t, "sw/2").program);
    }

    #[test]
    fn software_tally_follows_its_program_into_a_hardware_switcher() {
        let mut state = hybrid("2", "1");
        state.get_mut("sw").unwrap().carries.clear();
        // The software M/E's output goes into ATEM input 5.
        let atem = state.get_mut("atem").unwrap();
        atem.carries.insert("5".into(), program_id("sw", "1"));
        atem.tally
            .as_mut()
            .unwrap()
            .insert("5".into(), on(false, true));
        let t = compute(&state);
        assert!(
            !t.get("sw/2").is_some_and(|t| t.program),
            "not on air until the ATEM takes it"
        );
        assert!(t.get("sw/2").is_some_and(|t| t.preview));
        let atem = state.get_mut("atem").unwrap();
        atem.tally.as_mut().unwrap().get_mut("5").unwrap().program = true;
        let t = compute(&state);
        assert!(t.get("sw/2").is_some_and(|t| t.program));
    }

    #[test]
    fn a_second_m_e_is_on_air_only_through_the_first() {
        let mut state = hybrid("1", "2");
        let sw = state.get_mut("sw").unwrap();
        sw.carries.insert("3".into(), program_id("sw", "2"));
        sw.mix_effects.insert(
            "2".into(),
            MixEffect {
                program: Some("2".into()),
                ..Default::default()
            },
        );
        let t = compute(&state);
        // M/E 1 shows the capture, so M/E 2's program (gfx) isn't on air.
        assert!(!t.get("sw/2").is_some_and(|t| t.program));
        let sw = state.get_mut("sw").unwrap();
        sw.mix_effects.get_mut("1").unwrap().program = Some("3".into());
        let t = compute(&state);
        assert!(t.get("sw/2").is_some_and(|t| t.program));
        assert!(!t.get("atem/cam1").is_some_and(|t| t.program));
    }

    #[test]
    fn two_m_es_showing_each_other_reach_nowhere() {
        let me = |source: &str| MixEffect {
            program: Some(source.into()),
            ..Default::default()
        };
        let s = Switcher {
            mix_effects: BTreeMap::from([("1".into(), me("b")), ("2".into(), me("a"))]),
            carries: BTreeMap::from([
                ("a".into(), program_id("sw", "1")),
                ("b".into(), program_id("sw", "2")),
            ]),
            ..Default::default()
        };
        assert!(alone(s).is_empty());
    }

    /// `carried` with its program `me` brought into source `feed` of another
    /// switcher, which has these sources on program and preview.
    fn into_another(
        id: &str,
        carried: &Switcher,
        me: &str,
        program: &str,
        preview: &str,
    ) -> BTreeMap<String, SourceTally> {
        let other = Switcher {
            mix_effects: BTreeMap::from([(
                "1".into(),
                MixEffect {
                    program: Some(program.into()),
                    preview: Some(preview.into()),
                    ..Default::default()
                },
            )]),
            carries: BTreeMap::from([("feed".into(), program_id(id, me))]),
            ..Default::default()
        };
        let mut t = compute(&BTreeMap::from([
            (id.to_string(), carried.clone()),
            ("other".to_string(), other),
        ]));
        t.retain(|r, _| !r.starts_with("other/"));
        t
    }

    fn lit(list: &[(&str, SourceTally)]) -> BTreeMap<String, SourceTally> {
        list.iter().map(|(r, t)| (r.to_string(), *t)).collect()
    }

    #[test]
    fn a_tricaster_s_own_tally_follows_its_main_program() {
        let row = |source: &str| MixEffect {
            program: Some(source.into()),
            ..Default::default()
        };
        let tc = Switcher {
            tally: Some(BTreeMap::from([
                ("input1".into(), on(true, false)),
                ("ddr1".into(), on(true, false)),
                ("input2".into(), on(false, true)),
            ])),
            mix_effects: BTreeMap::from([
                ("main".into(), row("input1")),
                ("v1".into(), row("input3")),
            ]),
            ..Default::default()
        };
        assert_eq!(
            into_another("tc", &tc, "main", "feed", "x"),
            lit(&[
                ("tc/input1", on(true, false)),
                ("tc/ddr1", on(true, false)),
                ("tc/input2", on(false, true)),
            ])
        );
        assert_eq!(
            into_another("tc", &tc, "main", "x", "feed"),
            lit(&[("tc/input1", on(false, true)), ("tc/ddr1", on(false, true))])
        );
        assert!(into_another("tc", &tc, "main", "x", "y").is_empty());
    }

    /// An ATEM with its own tally: input 1 on program with input 3 keyed
    /// over it, input 2 on preview. M/E 2 has input 4 with 5 keyed over it,
    /// and 6 on preview.
    fn two_m_e_atem() -> Switcher {
        let me = |program: &str, preview: &str, fill: &str| MixEffect {
            program: Some(program.into()),
            preview: Some(preview.into()),
            keyers: vec![key(true, fill)],
            layers: Vec::new(),
        };
        Switcher {
            tally: Some(BTreeMap::from([
                ("1".into(), on(true, false)),
                ("2".into(), on(false, true)),
                ("3".into(), on(true, false)),
                ("4".into(), on(false, false)),
            ])),
            mix_effects: BTreeMap::from([
                ("1".into(), me("1", "2", "3")),
                ("2".into(), me("4", "6", "5")),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn an_atem_s_first_m_e_carried_lights_its_own_tally_as_far_as_it_reaches() {
        let atem = two_m_e_atem();
        assert_eq!(
            into_another("atem", &atem, "1", "feed", "x"),
            lit(&[
                ("atem/1", on(true, false)),
                ("atem/2", on(false, true)),
                ("atem/3", on(true, false)),
            ])
        );
        assert_eq!(
            into_another("atem", &atem, "1", "x", "feed"),
            lit(&[("atem/1", on(false, true)), ("atem/3", on(false, true))])
        );
        assert!(into_another("atem", &atem, "1", "x", "y").is_empty());
    }

    #[test]
    fn an_atem_s_second_m_e_carried_adds_its_sources_to_the_atem_s_own_tally() {
        let atem = two_m_e_atem();
        // M/E 1's program is carried by nothing: it stays as reported.
        let own = [
            ("atem/1", on(true, false)),
            ("atem/2", on(false, true)),
            ("atem/3", on(true, false)),
        ];
        let with = |more: &[(&str, SourceTally)]| lit(&[&own, more].concat());
        assert_eq!(
            into_another("atem", &atem, "2", "feed", "x"),
            with(&[
                ("atem/4", on(true, false)),
                ("atem/5", on(true, false)),
                ("atem/6", on(false, true)),
            ])
        );
        assert_eq!(
            into_another("atem", &atem, "2", "x", "feed"),
            with(&[("atem/4", on(false, true)), ("atem/5", on(false, true))])
        );
        assert_eq!(into_another("atem", &atem, "2", "x", "y"), with(&[]));
    }

    #[test]
    fn an_m_e_nothing_carries_adds_nothing_to_a_switcher_s_own_tally() {
        let own = lit(&[
            ("sw/1", on(true, false)),
            ("sw/2", on(false, true)),
            ("sw/3", on(true, false)),
        ]);
        assert_eq!(alone(two_m_e_atem()), own);
        // Nor does one only a disconnected switcher carries.
        let gone = Switcher {
            stale: true,
            carries: BTreeMap::from([("feed".into(), program_id("sw", "2"))]),
            ..Default::default()
        };
        let state = BTreeMap::from([("gone".into(), gone), ("sw".into(), two_m_e_atem())]);
        assert_eq!(compute(&state), own);
    }

    #[test]
    fn a_switcher_with_no_m_es_yet_puts_out_its_own_tally_as_m_e_1() {
        let mut atem = two_m_e_atem();
        atem.mix_effects.clear();
        assert_eq!(
            into_another("atem", &atem, "1", "x", "feed"),
            lit(&[("atem/1", on(false, true)), ("atem/3", on(false, true))])
        );
    }
}
