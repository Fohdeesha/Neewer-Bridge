//! Light model capability catalog (`models.toml`).
//!
//! A reliable file store of every known Neewer model and what it can do, so that
//! `add` doesn't need the user to hand-specify CCT range / RGB capability /
//! driver — it identifies the light from its advertised BLE name and fills those
//! in automatically (the same idea as NeewerLite's `lights.json`).
//!
//! The catalog is embedded in the binary (`include_str!`) so it always ships
//! and a release can never lose it; updating it means regenerating the file
//! and rebuilding (there is no runtime override path).

use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::profile::Profile;

/// One model's capabilities. Mirrors a `[[model]]` block in `models.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct Model {
    /// Friendly model name (shown to the user; written as the light's name).
    pub name: String,
    /// Numeric product IDs that appear in `NW-<id>&...` advertised names.
    #[serde(default)]
    pub product_ids: Vec<String>,
    /// Model-name substrings for older lights that advertise their name directly.
    #[serde(default)]
    pub name_matches: Vec<String>,
    /// BLE command family: `classic` | `infinity` | `home`.
    pub driver: String,
    /// Whether the light is colour-capable (drives profile selection).
    pub supports_rgb: bool,
    /// Whether the light supports green/magenta tint in CCT mode.
    #[serde(default)]
    pub supports_gm: bool,
    /// CCT scaling range, raw ×100K (25 = 2500K, 100 = 10000K).
    pub cct_min: u8,
    pub cct_max: u8,
    /// The app's `commandType`: **2** = Infinity — advanced modes (XY/RGBCW/FX)
    /// need the MAC-embedded frames (`0xB7`/`0xA9`/`0x91`), HW-verified on the
    /// TL120C; **0/1** = the direct frames (`0xB9`/`0xA8`/`0x8B`), HW-verified on
    /// the TL21C (FX renders via direct `0x8B` only). Drives driver dispatch.
    #[serde(default = "default_cmd_type")]
    pub cmd_type: u8,
    // --- Extra capability metadata (from the Android DeviceConfigInfo table).
    //     Recorded for future FX/advanced-mode work; not used by v1 profiles yet.
    /// Direct R/G/B/C/W mixing mode (opcode 0xA8).
    #[serde(default)]
    pub supports_rgbcw: bool,
    /// CIE xy colour-coordinate mode (opcode 0xB9).
    #[serde(default)]
    pub supports_xy: bool,
    /// Hardware DMX-512 input + addressing (opcode 0xCA).
    #[serde(default)]
    pub supports_dmx: bool,
    /// Built-in effect engine (the 18-effect "FX" picker, opcode 0x91).
    #[serde(default)]
    pub supports_fx: bool,
    /// Pixel/segment effect class (0 = none; 1/2 = pixel-effect family).
    #[serde(default)]
    pub pixel_classify: u8,
}

/// Absent in a hand-added `[[model]]` block ⇒ 1 (direct frames): every model the
/// extractor emits carries an explicit value, so the default only covers
/// hand-curated legacy entries, which predate the MAC-embedded frame family.
fn default_cmd_type() -> u8 {
    1
}

impl Model {
    /// The DMX profile that best fits this model's capability. Colour-capable
    /// lights get the full `advanced` mode-channel personality (CCT/HSI/RGBCW/XY/
    /// FX, all gated live by the mode channel); bi-colour ⇒ `cct_gm` if it has GM,
    /// else `cct`.
    pub fn profile(&self) -> Profile {
        if self.supports_rgb {
            Profile::Advanced
        } else if self.supports_gm {
            Profile::CctGm
        } else {
            Profile::Cct
        }
    }
}

/// What kind of light it is, by its looks: which drawing the web page shows for
/// it. The page draws each of these (`web/app.js`); a test keeps the two lists
/// in step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    Tube,
    TubeGrip,
    TubeStand,
    Bar,
    WideBar,
    Cylinder,
    Mat,
    Torch,
    Ring,
    Round,
    Bulb,
    TwinArm,
    Tent,
    SoftPanel,
    YokePanel,
    PocketPanel,
    SmallPanel,
    DoorPanel,
    SmallHead,
    Head,
    /// Not a model the catalog knows.
    Unknown,
}

impl Shape {
    /// Model-name beginnings and the shape they mean. The longest one that fits
    /// a name wins, so an exception (`RGB168`, a pocket panel) can stand beside
    /// its family (`RGB`, panels with barn doors).
    const BY_NAME: &'static [(&'static str, Shape)] = &[
        ("TL", Shape::Tube), ("GC", Shape::Tube),
        ("BH", Shape::TubeGrip), ("CL124", Shape::TubeGrip), ("CT", Shape::TubeGrip),
        ("TL40", Shape::TubeStand),
        ("TL21", Shape::Bar),
        ("TL98", Shape::WideBar),
        ("TL97", Shape::Cylinder),
        ("AF", Shape::Mat), ("FL", Shape::Mat),
        ("FL12", Shape::Torch),
        ("RGB18", Shape::Ring), ("RL", Shape::Ring), ("RP", Shape::Ring), ("RB", Shape::Ring), ("RH", Shape::Ring),
        ("SRP", Shape::Ring), ("WRP", Shape::Ring), ("ZRP", Shape::Ring),
        ("GR", Shape::Round), ("R06", Shape::Round),
        ("A19", Shape::Bulb), ("T100", Shape::Bulb),
        ("BH40", Shape::TwinArm),
        ("ZK", Shape::Tent),
        ("GL", Shape::SoftPanel), ("BP", Shape::SoftPanel), ("NL116", Shape::SoftPanel), ("NL192", Shape::SoftPanel),
        ("AP300", Shape::YokePanel), ("AP600", Shape::YokePanel),
        ("SL", Shape::PocketPanel), ("RGB168", Shape::PocketPanel), ("RGB176", Shape::PocketPanel),
        ("RGB190", Shape::PocketPanel), ("RGB-P", Shape::PocketPanel), ("RGB C80", Shape::PocketPanel),
        ("BP66", Shape::PocketPanel),
        ("RGB62", Shape::SmallPanel), ("VL", Shape::SmallPanel),
        ("RGB", Shape::DoorPanel), ("SNL", Shape::DoorPanel), ("NL", Shape::DoorPanel), ("AP", Shape::DoorPanel),
        ("PL", Shape::DoorPanel),
        ("FS60", Shape::SmallHead), ("FS100", Shape::SmallHead),
        ("FS", Shape::Head), ("FS600", Shape::Head), ("CB", Shape::Head), ("AS", Shape::Head), ("MS", Shape::Head),
        ("HS", Shape::Head), ("HB", Shape::Head), ("X2", Shape::Head), ("Apollo", Shape::Head),
    ];

    /// The shape for a light known only by what someone called it: only a name
    /// that reads like a model number (`TL60`, not `Table`) says anything.
    pub fn guess(name: &str) -> Shape {
        let first = name.split_whitespace().next().unwrap_or_default();
        if first.contains(|c: char| c.is_ascii_digit()) {
            Self::of(name)
        } else {
            Shape::Unknown
        }
    }

    fn of(model: &str) -> Shape {
        Self::BY_NAME
            .iter()
            .filter(|(start, _)| model.starts_with(start))
            .max_by_key(|(start, _)| start.len())
            .map_or(Shape::Unknown, |(_, shape)| *shape)
    }
}

impl Model {
    /// How to draw it.
    pub fn shape(&self) -> Shape {
        Shape::of(&self.name)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Catalog {
    #[serde(default, rename = "model")]
    pub models: Vec<Model>,
}

/// The catalog embedded at build time.
const BUILTIN_TOML: &str = include_str!("../models.toml");

impl Catalog {
    /// Parse a catalog from TOML text.
    pub fn parse(text: &str) -> Result<Catalog> {
        toml::from_str(text).context("parsing model catalog TOML")
    }

    /// The built-in catalog (parsed once, cached). Panics only if the embedded
    /// `models.toml` is malformed — which a unit test guards against.
    pub fn builtin() -> &'static Catalog {
        static CACHE: OnceLock<Catalog> = OnceLock::new();
        CACHE.get_or_init(|| Catalog::parse(BUILTIN_TOML).expect("embedded models.toml is valid"))
    }

    /// Identify a light from its advertised BLE name (e.g. `NW-20240047&00000000`
    /// or `NEEWER-RGB660`). Product-ID matches win over name matches; among name
    /// matches the longest (most specific) substring wins, so `RGB660 PRO` beats
    /// `RGB660` and `SL90 Pro` beats `SL90`.
    pub fn identify(&self, ble_name: &str) -> Option<&Model> {
        let hay = ble_name.to_uppercase();

        // 1) High-confidence: a product ID appears verbatim in the name.
        for m in &self.models {
            if m.product_ids.iter().any(|id| hay.contains(&id.to_uppercase())) {
                return Some(m);
            }
        }

        // 2) Fall back to name-substring match, preferring the longest hit.
        let mut best: Option<(&Model, usize)> = None;
        for m in &self.models {
            for nm in &m.name_matches {
                if hay.contains(&nm.to_uppercase()) {
                    let len = nm.len();
                    if best.map(|(_, b)| len > b).unwrap_or(true) {
                        best = Some((m, len));
                    }
                }
            }
        }
        best.map(|(m, _)| m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_parses_and_is_nonempty() {
        let c = Catalog::builtin();
        assert!(c.models.len() > 30, "expected a populated catalog");
        // Every entry must declare at least one way to be matched.
        for m in &c.models {
            assert!(
                !m.product_ids.is_empty() || !m.name_matches.is_empty(),
                "model {} has no product_ids or name_matches",
                m.name
            );
            // Equal is allowed: fixed-CCT lights (e.g. Apollo 150D @ 5600K).
            assert!(m.cct_min <= m.cct_max, "model {} bad cct range", m.name);
        }
    }

    #[test]
    fn every_model_has_a_drawing() {
        for m in &Catalog::builtin().models {
            assert_ne!(m.shape(), Shape::Unknown, "no shape for {}", m.name);
        }
        for (name, shape) in [
            ("TL120C", Shape::Tube), ("TL60 RGB", Shape::Tube), ("TL21C", Shape::Bar), ("TL97C", Shape::Cylinder),
            ("RGB18(II)", Shape::Ring), ("RGB190", Shape::PocketPanel), ("RGB1", Shape::DoorPanel),
            ("RGB1200", Shape::DoorPanel), ("FS60C", Shape::SmallHead), ("FS600C", Shape::Head),
            ("NL140", Shape::DoorPanel), ("NL116SAI", Shape::SoftPanel), ("BP66S", Shape::PocketPanel),
        ] {
            assert_eq!(Shape::of(name), shape, "{name}");
        }
        assert_eq!(Shape::of("something else"), Shape::Unknown);
        assert_eq!(Shape::guess("TL60"), Shape::Tube);
        for name in ["", "Table", "GL overhead", "Key 1"] {
            assert_eq!(Shape::guess(name), Shape::Unknown, "{name}");
        }
    }

    #[test]
    fn identifies_tl120c_by_product_id() {
        let c = Catalog::builtin();
        // Both the documented batch and the user's newer batch resolve to TL120C.
        for name in ["NW-20240047&00000000", "NW-20230031&FFFFFFFF"] {
            let m = c.identify(name).expect("should match TL120C");
            assert_eq!(m.name, "TL120C");
            assert!(m.supports_rgb);
            assert_eq!((m.cct_min, m.cct_max), (25, 100));
            assert_eq!(m.profile(), Profile::Advanced);
            assert!(m.supports_fx);
            assert_eq!(m.driver, "classic");
        }
    }

    #[test]
    fn name_match_prefers_longest_and_specific() {
        let c = Catalog::builtin();
        // "RGB660 PRO" must not be swallowed by the "RGB660" entry.
        assert_eq!(c.identify("NEEWER-RGB660 PRO").unwrap().name, "RGB660 PRO");
        assert_eq!(c.identify("NEEWER-RGB660").unwrap().name, "RGB660");
        // SL90 Pro vs SL90.
        assert_eq!(c.identify("NEEWER-SL90 Pro").unwrap().name, "SL90 Pro");
    }

    #[test]
    fn bi_color_profile_selection() {
        let c = Catalog::builtin();
        let ms60b = c.identify("NEEWER-MS60B").unwrap();
        assert!(!ms60b.supports_rgb);
        assert_eq!(ms60b.profile(), Profile::Cct); // no GM
    }

    #[test]
    fn extracts_advanced_capabilities_from_android_table() {
        let c = Catalog::builtin();
        // TL120C: full RGB + RGBCW + XY + pixel, CCT 2500-10000K.
        let tl = c.identify("NW-20240047&00000000").unwrap();
        assert!(tl.supports_rgbcw && tl.supports_xy && tl.pixel_classify > 0);
        // HS60C PRO: the DMX-capable model from the protocol analysis (type 208).
        let hs = c.identify("NEEWER-HS60C PRO").unwrap();
        assert!(hs.supports_dmx && hs.supports_xy && hs.supports_rgbcw);
        // A bi-colour studio panel stays bi-colour.
        assert!(!c.identify("NEEWER-SNL660").unwrap().supports_rgb);
        // cmd_type: TL120C is Infinity (MAC frames); TL21C is direct — and its
        // hardware-verified override holds (FX works via 0x8B). GM is subtle to
        // the eye but works (its twin, the TL97C, shows the value on its display).
        assert_eq!(tl.cmd_type, 2);
        let tl21 = c.identify("NEEWER-TL21C").unwrap();
        assert_eq!(tl21.cmd_type, 1);
        assert!(tl21.supports_fx && tl21.supports_gm && tl21.supports_rgb);
        assert_eq!((tl21.cct_min, tl21.cct_max), (25, 85));
        // Catalog is now broad (extracted from the Android DeviceConfigInfo table).
        assert!(c.models.len() > 100, "expected the full extracted catalog");
    }

    /// The embedded catalog must be internally consistent: `identify` matches
    /// case-insensitively, so two models whose names differ only in case are the
    /// same model twice — the later block is unreachable dead weight and drifts
    /// silently if only one copy gets a future correction. Same for a product ID
    /// or name_match claimed by two models: whichever the match loop visits
    /// first wins, invisibly.
    #[test]
    fn catalog_has_no_case_insensitive_duplicates() {
        let c = Catalog::builtin();
        let mut names = std::collections::HashMap::new();
        let mut matches = std::collections::HashMap::new();
        let mut pids = std::collections::HashMap::new();
        for m in &c.models {
            if let Some(prev) = names.insert(m.name.to_uppercase(), m.name.clone()) {
                panic!("duplicate model name (case-insensitive): {prev:?} vs {:?}", m.name);
            }
            for nm in &m.name_matches {
                if let Some(prev) = matches.insert(nm.to_uppercase(), (m.name.clone(), nm.clone())) {
                    panic!(
                        "name_match {nm:?} of model {:?} duplicates {prev:?} (case-insensitive)",
                        m.name
                    );
                }
            }
            for id in &m.product_ids {
                if let Some(prev) = pids.insert(id.clone(), m.name.clone()) {
                    panic!("product id {id:?} of model {:?} already claimed by {prev:?}", m.name);
                }
            }
        }
    }

    /// `add` builds a `[[lights]]` entry straight out of a catalog row and then
    /// validates the whole file before writing it, so a model whose fields the
    /// validator rejects is a light that simply **cannot be added** — and in the
    /// interactive path that failure lands after the scan, the blink and every
    /// prompt, naming a field the user never typed.
    ///
    /// That happened: `ZRP` carries the app's `commandType = 3` while the
    /// validator capped `cmd_type` at 2. This is the gate that keeps the catalog
    /// and `Config::validate` in step — including if `models.toml` is ever
    /// regenerated with a wider `commandType`, which must fail HERE (loudly, in
    /// CI) rather than in a user's `add`.
    #[test]
    fn every_model_produces_a_config_the_validator_accepts() {
        use crate::config::{Config, LightCfg};
        let mut rejected = Vec::new();
        for m in &Catalog::builtin().models {
            let mut cfg = Config::default();
            cfg.lights.push(LightCfg {
                mac: "AA:BB:CC:DD:EE:FF".into(),
                name: Some(m.name.clone()),
                driver: m.driver.clone(),
                profile: m.profile().as_str().to_string(),
                universe: 0,
                address: 1,
                power_on_connect: true,
                cct_min: m.cct_min,
                cct_max: m.cct_max,
                cmd_type: m.cmd_type,
            });
            if let Err(e) = cfg.validate() {
                rejected.push(format!("  {}: {e}", m.name));
            }
        }
        assert!(
            rejected.is_empty(),
            "these catalog models build a config `add` would refuse to write:\n{}",
            rejected.join("\n")
        );
    }

    #[test]
    fn unknown_returns_none() {
        let c = Catalog::builtin();
        assert!(c.identify("LHB-B35DA7F3").is_none()); // a Valve base station
        assert!(c.identify("").is_none());
    }
}
