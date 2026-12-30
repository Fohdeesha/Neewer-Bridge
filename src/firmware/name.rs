//! Is this file for this light? And which version is it?
//!
//! The light accepts any image whose bytes add up, so an image for another model
//! has to be refused here ([`check_model`]). The best witness is the image itself:
//! at start the program gives its radio the name the light advertises, so that
//! name stands in it, down to the hardware revision (`NW-20240061` is the third
//! TL60 RGB). All but three of the 108 images Neewer publishes have it. The name
//! of the file is the second witness, and the only one for the version.

use std::sync::OnceLock;

use anyhow::{bail, Result};
use tracing::{info, warn};

use crate::models::Catalog;

/// Parse a "MAJOR.MINOR.PATCH" version string into 3 bytes for the OTA header.
pub fn parse_version_triplet(s: &str) -> Result<[u8; 3]> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        bail!("version must be MAJOR.MINOR.PATCH (e.g. 3.0.5), got {s:?}");
    }
    let mut v = [0u8; 3];
    for (i, p) in parts.iter().enumerate() {
        v[i] = p
            .parse::<u8>()
            .map_err(|_| anyhow::anyhow!("version component {p:?} is not a 0-255 number"))?;
    }
    Ok(v)
}

/// Derive the firmware version from a Neewer OTA filename, which embeds it as
/// `V<maj>.<min>.<patch>` (e.g. `TL60-3_V3.0.5_20250908.bin`). Case-insensitive.
/// Returns `None` if no such marker parses — the caller then requires an explicit
/// `--version` (better than silently stamping a wrong default into the header).
pub fn version_from_filename(name: &str) -> Option<[u8; 3]> {
    let bytes = name.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b'V' && c != b'v' {
            continue;
        }
        // Candidate: digits '.' digits '.' digits immediately after the V. A
        // trailing dot is trimmed so `…V1.2.3.bin` doesn't capture the extension
        // separator as a fourth (empty) component.
        let rest = &name[i + 1..];
        let end = rest
            .char_indices()
            .find(|(_, ch)| !ch.is_ascii_digit() && *ch != '.')
            .map(|(j, _)| j)
            .unwrap_or(rest.len());
        if let Ok(v) = parse_version_triplet(rest[..end].trim_end_matches('.')) {
            return Some(v);
        }
    }
    None
}

/// What the letters behind a model's number say about the light. Neewer ends
/// names in `B` for bi-colour, `C` or `RGB` for colour, `D` for daylight only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    BiColour,
    Colour,
    Daylight,
}

/// A model as some name spells it: `TL` 60 in `TL60-3_V3.0.5_20250908.bin`, `CB`
/// 60 bi-colour in `CB60 BI_V1.2.6.bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Designation {
    /// The part of the name that was read, upper-cased.
    text: String,
    letters: String,
    number: u32,
    kind: Option<Kind>,
    /// The letters and digits after it: `PRO` for the SL90 Pro, `3V305...` above.
    rest: String,
    /// More letters follow without a break, so it is only a part of some longer
    /// name: `CB200` in `CB200BPRO`. A version does not count (`PL60V001`).
    cut_off: bool,
}

/// What may stand between a model's letters, its number and its kind.
const SEPARATORS: [char; 3] = [' ', '-', '_'];

/// Split `s` behind its leading run of characters that satisfy `f`.
fn split_run(s: &str, f: fn(char) -> bool) -> (&str, &str) {
    s.split_at(s.find(|c| !f(c)).unwrap_or(s.len()))
}

/// Every designation in `name`, in order. Version markers and other codes that
/// look like one come out too (`V3`); no model is called that.
fn designations(name: &str) -> Vec<Designation> {
    // `curl -O` leaves a space as it stands in the address.
    let name = name.replace("%20", " ").to_uppercase();
    let mut found = Vec::new();
    let mut rest = name.as_str();
    while let Some(at) = rest.find(|c: char| c.is_ascii_alphabetic()) {
        let from = &rest[at..];
        let (letters, after) = split_run(from, |c| c.is_ascii_alphabetic());
        rest = after;
        let digits = after.strip_prefix(SEPARATORS).unwrap_or(after);
        let (digits, tail) = split_run(digits, |c| c.is_ascii_digit());
        let Ok(number) = digits.parse() else { continue };
        let (kind, tail) = split_kind(tail);
        found.push(Designation {
            text: from[..from.len() - tail.len()].to_string(),
            // `RGBC80` is the RGB C80 without its space.
            letters: letters.strip_prefix("RGB").filter(|l| !l.is_empty()).unwrap_or(letters).to_string(),
            number,
            kind,
            rest: tail.chars().filter(char::is_ascii_alphanumeric).collect(),
            cut_off: tail.starts_with(|c: char| c.is_ascii_alphabetic())
                && !tail.strip_prefix('V').is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit())),
        });
        rest = tail;
    }
    found
}

/// The kind named right behind a model's number, and what comes after it.
fn split_kind(tail: &str) -> (Option<Kind>, &str) {
    let spaced = tail.strip_prefix(SEPARATORS);
    let from = spaced.unwrap_or(tail);
    let (word, _) = split_run(from, |c| c.is_ascii_alphanumeric());
    // A version or revision can follow without a break: `AP100CV001`, `F600B2`.
    let bare = word.trim_end_matches(|c: char| c.is_ascii_digit());
    let bare = if bare == word { bare } else { bare.strip_suffix('V').unwrap_or(bare) };
    let kind = match (bare, spaced) {
        ("BI", _) | ("B", None) => Kind::BiColour,
        ("RGB", _) | ("C", None) => Kind::Colour,
        ("5600K", _) | ("D", None) => Kind::Daylight,
        _ => return (None, tail),
    };
    (Some(kind), &from[bare.len()..])
}

impl Designation {
    /// Whether both can be one model written two ways. Names lose letters
    /// (`TL60` for the TL60 RGB, `NL480` for the SNL480) and gain words (`PRO`, a
    /// revision), so only another number, unrelated letters or two kinds that
    /// contradict each other set two models apart.
    fn may_be(&self, other: &Designation) -> bool {
        let (a, b) = (self.letters.as_str(), other.letters.as_str());
        let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
        // One letter in common is no relation: `L1KYS` is a board, not a GL1.
        let related = short == long
            || (short.len() > 1 && (long.starts_with(short) || long.ends_with(short)));
        let same_kind = self.kind.is_none() || other.kind.is_none() || self.kind == other.kind;
        self.number == other.number && related && same_kind
    }

    /// Whether this spells out all of `model`, leaving no letter or word to guess.
    fn spells_out(&self, model: &Designation) -> bool {
        (!self.cut_off || !model.rest.is_empty())
            && self.letters == model.letters
            && self.number == model.number
            && self.kind == model.kind
            && self.rest.starts_with(&model.rest)
    }
}

/// Every catalog model with its designation, but for the few without a number.
fn catalog() -> &'static [(&'static str, Designation)] {
    static CACHE: OnceLock<Vec<(&'static str, Designation)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let models = Catalog::builtin().models.iter();
        models.filter_map(|m| Some((m.name.as_str(), designations(&m.name).into_iter().next()?))).collect()
    })
}

/// Whether the catalog has a model with these letters and this number. One letter
/// is thin evidence (build hashes hold `a19` too), so there the kind has to be
/// named as well.
fn in_catalog(d: &Designation) -> bool {
    catalog().iter().any(|(_, m)| {
        m.letters == d.letters
            && m.number == d.number
            && (d.letters.len() > 1 || (d.kind.is_some() && d.kind == m.kind))
    })
}

/// The catalog models a file is named for.
enum Named {
    /// It spells this one out. If there are two in it, the longer one:
    /// `SL90_Pro.bin` is not the SL90's, although the SL90 is in there too.
    Outright(&'static str),
    /// It could mean any of these.
    Perhaps(Vec<&'static str>),
}

fn models_named(file: &[Designation]) -> Named {
    let models = catalog().iter();
    let spelled_out = models.clone().filter(|(_, m)| file.iter().any(|d| d.spells_out(m)));
    match spelled_out.max_by_key(|(_, m)| m.rest.len()) {
        Some((model, _)) => Named::Outright(model),
        None => {
            Named::Perhaps(models.filter(|(_, m)| file.iter().any(|d| d.may_be(m))).map(|(name, _)| *name).collect())
        }
    }
}

/// The light's model, from its Bluetooth name. `None` when that is not certain:
/// the catalog also matches part of a name (a GL100C would pass for the GL1),
/// which is no ground for refusing an image.
fn light_model(ble_name: &str) -> Option<&'static (&'static str, Designation)> {
    // Behind the `&` is a network id, whose digits can look like a product id.
    let name = ble_name.split('&').next().unwrap_or_default();
    let model = Catalog::builtin().identify(name)?;
    let light = catalog().iter().find(|(m, _)| *m == model.name)?;
    let certain = model.product_ids.iter().any(|id| name.contains(id.as_str()))
        || designations(name).iter().any(|d| d.may_be(&light.1));
    certain.then_some(light)
}

/// Models whose images Neewer's download server hands out under another model's
/// name, with the name on the file.
const PUBLISHED_AS: [(&str, &str); 4] =
    [("AP150B", "AP100B"), ("AP150C", "AP100C"), ("MS150C", "SL90"), ("PL60B", "AP100B")];

/// Whether an image is for a light.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelCheck {
    /// It is.
    Same { light: String },
    /// It is for another one.
    Different { image: String, light: String },
    /// Nothing settles it.
    Unknown { why: String },
}

/// What the Bluetooth names of Neewer lights begin with.
const PREFIXES: [&str; 4] = ["NEEWER-", "NWR-", "NW-", "NH-"];

/// Every Bluetooth name that stands in an image, without the network id some have
/// behind a `&`. Most images hold one, a few also that of a relative.
pub fn names_inside(image: &[u8]) -> Vec<String> {
    let of_a_name = |b: &u8| b.is_ascii_alphanumeric() || b" -_.()+".contains(b);
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = image[at..].iter().position(|&b| b == b'N') {
        at += next;
        let here = &image[at..];
        let Some(prefix) = PREFIXES.iter().find(|p| here.starts_with(p.as_bytes())) else {
            at += 1;
            continue;
        };
        let end = here.iter().take(40).position(|b| !of_a_name(b)).unwrap_or(prefix.len());
        let name = String::from_utf8_lossy(&here[..end.max(prefix.len())]).trim_end().to_string();
        at += prefix.len();
        // Three letters are little; in a megabyte of anything they turn up by chance.
        if name.len() >= prefix.len() + 3 && !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// Whether an image is for the light with this Bluetooth name. `inside` is what
/// [`names_inside`] found in it, `file` what it is called.
pub fn check_model(inside: &[String], file: &str, ble_name: &str) -> ModelCheck {
    // Behind the `&` is a network id.
    let own = ble_name.split('&').next().unwrap_or_default().trim_end();
    let model = |name: &str| Catalog::builtin().identify(name).map(|m| m.name.as_str());
    let shown = |name: &str| match model(name) {
        // `NEEWER-TL21C` says it all; a number wants the model in front.
        Some(m) if !name.ends_with(m) => format!("{m} ({name})"),
        Some(m) => m.to_string(),
        None => name.to_string(),
    };
    // An older program may call the light by its model where a newer one has the
    // number, so those two say nothing about each other's revision.
    let numbered = |name: &str| name.trim_start_matches(|c| c != '-').starts_with("-20");
    let relative = |n: &&String| numbered(n) != numbered(own) && model(n).is_some() && model(n) == model(own);
    let by_inside = match inside {
        [] => ModelCheck::Unknown { why: "only the name of the file could say so".into() },
        _ if inside.iter().any(|n| n == own) => ModelCheck::Same { light: shown(own) },
        [first, ..] => match inside.iter().find(relative) {
            Some(n) => ModelCheck::Unknown { why: format!("it is for the {}, and the light calls itself {own}", shown(n)) },
            None if own.is_empty() => {
                ModelCheck::Unknown { why: format!("it is for the {}, and the light has no name", shown(first)) }
            }
            None => ModelCheck::Different { image: shown(first), light: shown(own) },
        },
    };
    // The name of the file can speak against an image, never for it: that of the
    // T100C has the name of the MS60C left in it.
    match (by_inside, check_file_name(file, ble_name)) {
        (different @ ModelCheck::Different { .. }, _) | (_, different @ ModelCheck::Different { .. }) => different,
        (ModelCheck::Unknown { .. }, ModelCheck::Unknown { why }) if inside.is_empty() => ModelCheck::Unknown { why },
        (by_inside, _) => by_inside,
    }
}

/// Compare the model an image file is named for with the light's.
fn check_file_name(file: &str, ble_name: &str) -> ModelCheck {
    let Some((light, own)) = light_model(ble_name) else {
        let why = format!("the light's Bluetooth name {ble_name:?} is not in the model list");
        return ModelCheck::Unknown { why };
    };
    let named = designations(file);
    if named.iter().any(|d| d.may_be(own)) {
        return match models_named(&named) {
            Named::Outright(model) if model == *light => ModelCheck::Same { light: light.to_string() },
            Named::Outright(model) => ModelCheck::Different { image: model.to_string(), light: light.to_string() },
            Named::Perhaps(models) if models == [*light] => ModelCheck::Same { light: light.to_string() },
            Named::Perhaps(mut models) => {
                models.retain(|m| m != light);
                let why = format!("the file name fits the {} and the light is a {light}", models.join(", "));
                ModelCheck::Unknown { why }
            }
        };
    }
    let Some(image) = named.iter().find(|d| in_catalog(d)) else {
        let why = format!("the file name {file:?} does not say which model it is for");
        return ModelCheck::Unknown { why };
    };
    let published = PUBLISHED_AS.iter().filter(|(model, _)| model == light);
    if published.flat_map(|(_, name)| designations(name)).any(|d| d.may_be(image)) {
        let why = format!("Neewer names {light} images {:?} as well", image.text);
        return ModelCheck::Unknown { why };
    }
    ModelCheck::Different { image: image.text.clone(), light: light.to_string() }
}

/// Refuse an image for another model, unless told to go ahead. When nothing
/// settles it, say so and leave it to the user.
pub fn model_gate(inside: &[String], file: &str, ble_name: &str, ignore_model: bool) -> Result<()> {
    match check_model(inside, file, ble_name) {
        ModelCheck::Same { light } => info!(%light, "the image is for this light"),
        ModelCheck::Unknown { why } => warn!(
            "cannot tell whether this image is for this light: {why}. Make sure it is; the light \
             accepts any image whose bytes add up"
        ),
        ModelCheck::Different { image, light } if ignore_model => {
            warn!(%image, %light, "the image is for another light; going ahead (--ignore-model)")
        }
        ModelCheck::Different { image, light } => bail!(
            "{file} is for the {image}, but this light is a {light} (Bluetooth name {ble_name:?}). \
             The light would accept it all the same: it only checks that the bytes add up. If you \
             are sure it is the right image, add --ignore-model"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The outcome without its wording.
    fn verdict(file: &str, ble_name: &str) -> &'static str {
        match check_file_name(file, ble_name) {
            ModelCheck::Same { .. } => "same",
            ModelCheck::Different { .. } => "different",
            ModelCheck::Unknown { .. } => "unknown",
        }
    }

    #[test]
    fn an_image_named_for_another_model_is_refused() {
        for (ble_name, file, image, light) in [
            ("NW-20240061&00000000", "TL120-2_V2.0.5_20250905.bin", "TL120", "TL60 RGB"),
            ("NW-20240047&FFFFFFFF", "1757903747974-1757753409201-TL60-3_V3.0.5_20250908.bin", "TL60", "TL120C"),
            ("NEEWER-TL21C", "TL97C V0.3.1.bin", "TL97C", "TL21C"),
            // The same number is not the same light.
            ("NW-20240061&00000000", "_PL60V001.bin", "PL60", "TL60 RGB"),
            // Nor is the other colour engine of the same light.
            ("NW-20210034&00000000", "MS60C.bin", "MS60C", "MS60B"),
            ("NW-20220014&00000000", "CB60 RGB_V1.2.3_20230711.bin", "CB60 RGB", "CB60B"),
            ("NW-20230052&00000000", "Neewer_All_FS150B_20240831V1.33.32.bin", "FS150B", "FS150 5600K"),
            ("NEEWER-AP100B", "1757918967926-1757914074812-_AP100CV001.bin", "AP100C", "AP100B"),
            // `L1` is a board in there, not a GL1.
            ("NEEWER-GL1C", "CB300C_20250925_L1KYS_Ver1223.bin", "CB300C", "GL1C"),
        ] {
            let expected = ModelCheck::Different { image: image.into(), light: light.into() };
            assert_eq!(check_file_name(file, ble_name), expected, "{file} on {ble_name}");
        }

        let (file, ble_name) = ("TL120-2_V2.0.5_20250905.bin", "NW-20240061&00000000");
        let shown = format!("{:#}", model_gate(&[], file, ble_name, false).unwrap_err());
        for part in [file, "TL120", "TL60 RGB", ble_name, "--ignore-model"] {
            assert!(shown.contains(part), "{part:?} missing: {shown}");
        }
        model_gate(&[], file, ble_name, true).expect("--ignore-model goes ahead");
        // Not knowing is a warning, never a refusal.
        model_gate(&[], "app.bin", ble_name, false).unwrap();
        model_gate(&[], file, "", false).unwrap();
    }

    #[test]
    fn the_name_inside_an_image_settles_it() {
        // As they stand in real images: the command that names the radio, a format
        // string, a leftover of another light.
        let tl60_3 = b"\x80\x0e\0\x20AT+NAME\0NW-20240061&%s\r\n\0NW-\x01NNNW-20240061\0NEEWER-%s".as_slice();
        let tl21c = b"xxAT+NAMENEEWER-TL21C\r\n".as_slice();
        let tl97c_2 = b"NEEWER-RL45C\0NEEWER-TL97C-2\0".as_slice();
        let t100c = b"AT+NAME-NEEWER-T100C\r\nAT+NAME-NW-20210035&00000000\r\n".as_slice();
        assert_eq!(names_inside(tl60_3), ["NW-20240061"]);
        assert_eq!(names_inside(tl21c), ["NEEWER-TL21C"]);
        assert_eq!(names_inside(tl97c_2), ["NEEWER-RL45C", "NEEWER-TL97C-2"]);
        assert_eq!(names_inside(t100c), ["NEEWER-T100C", "NW-20210035"]);
        assert_eq!(names_inside(b"nothing in here, NW-1, NEEWER"), [""; 0]);
        // Up to the last byte, and one that goes on for ever.
        assert_eq!(names_inside(b"NEEWER-"), [""; 0]);
        assert_eq!(names_inside(&[b'N'; 5000]), [""; 0]);

        let check = |image: &[u8], file, light| match check_model(&names_inside(image), file, light) {
            ModelCheck::Same { light } => format!("same: {light}"),
            ModelCheck::Different { image, light } => format!("{image}, not {light}"),
            ModelCheck::Unknown { why } => format!("unknown: {why}"),
        };
        // Whatever the file is called.
        for file in ["TL60-3_V3.0.5_20250908.bin", "app.bin", ""] {
            assert_eq!(check(tl60_3, file, "NW-20240061&00000000"), "same: TL60 RGB (NW-20240061)");
        }
        assert_eq!(check(tl21c, "TL21C_V0.1.4.bin", "NEEWER-TL21C"), "same: TL21C");
        // Another revision of the same light, which the name of the file does not show.
        assert_eq!(
            check(tl60_3, "TL60_V3.0.5.bin", "NW-20210036&00000000"),
            "TL60 RGB (NW-20240061), not TL60 RGB (NW-20210036)"
        );
        assert_eq!(check(tl97c_2, "app.bin", "NEEWER-TL97C"), "RL45C, not TL97C");
        // Another light, however the file is called.
        assert_eq!(check(tl21c, "TL60-3_V3.0.5.bin", "NW-20240061&0"), "TL21C, not TL60 RGB (NW-20240061)");
        // This light by the inside, another one by the file.
        assert_eq!(check(t100c, "t100c-2.bin", "NW-20210035&00000000"), "T100C, not MS60C");
        assert_eq!(check(t100c, "t100c-2.bin", "NEEWER-T100C"), "same: T100C");
        // The same light with the name of an older program: fine, but not certain.
        assert!(check(tl60_3, "TL60-3_V3.0.5.bin", "NEEWER-TL60 RGB").starts_with("unknown: it is for the TL60 RGB (NW-"));
        assert!(check(tl21c, "TL21C_V0.1.3.bin", "").starts_with("unknown"));
        // Nothing inside: the name of the file can speak against it, never for it.
        assert_eq!(check(b"", "TL60-3_V3.0.5.bin", "NW-20240061&0"), "unknown: only the name of the file could say so");
        assert_eq!(check(b"", "TL120-2_V2.0.5.bin", "NW-20240061&0"), "TL120, not TL60 RGB");
    }

    /// Names of real images on Neewer's download server, with the model each one
    /// is for. They shorten the model, decorate it, and sometimes say another.
    #[test]
    fn neewers_own_file_names_are_never_refused() {
        for (model, file) in [
            ("BH-30S RGB", "1757918368874-1757914505331-_RGB_BH30S_1.bin"),
            ("CB100C", "1773986838469-1773977214880-AA_CB100_20260317_V175.bin"),
            ("CB200B PRO", "1744448920727-1744276342740-CB200B PRO-3_V3.0.5_20250321.bin"),
            ("CB60 RGB", "1689669911896-CB60%20RGB_V1.2.3_20230711.bin"),
            ("CB60B", "1730430141267-1726109248047-CB60 BI_V1.2.6_20240912.bin"),
            ("CL124 RGB(II)", "1757897457025-1757743304476-CL124 RGB(II).bin"),
            ("CL124-RGB", "1757903792008-1757743219594-CL124_RGB.bin"),
            ("FL100C", "1765528003162-1761287050330-FL100 V1.0.43.bin"),
            ("FS150 5600K", "1709259811324-1709258045561-Neewer_All_FS150D_20240229V1.35.9.bin"),
            ("FS600C", "1761562733124-FS600C_20251025_L1KYSB2_Ver1217.bin"),
            ("GL1 PRO", "1686365351854-GL1 PRO_V1.0.9_20230423.bin"),
            ("HB60B", "1773727270332-1773717623614-HB60B_PRO_V1.0.16_20260317.bin"),
            ("MS150", "1714463356605-1714202727554-ms150.bin"),
            ("MS60C", "1733803017537-1733798444447-MS60C-2.bin"),
            ("RGB C80", "1757918515621-1757915121088-_RGBC80.bin"),
            ("RGB1200", "1757915781041-1757914979178-_RGB1200_1.bin"),
            ("RGB176 A1", "1757896926487-1757747216814-RGB176A1.bin"),
            ("RL45B", "1742453456681-1742433085377-NEEWER_ALL_RL45B-2_20250306_VER01.21.29.bin"),
            ("SL90", "1689670509262-SL90 V1.2.7 20230717.bin"),
            ("SL90 Pro", "1757903234676-1757743029790-SL90_Pro.bin"),
            ("T100C", "1786612932639-1786604695465-t100c-2.bin"),
            ("TL120C", "1757897216035-1757753485667-TL120_V1.2.8_20250905.bin"),
            ("TL120C", "TL120-2_V2.0.5_20250905.bin"),
            ("TL40", "1722849009112-1722846457818-TL40-1.7.0.bin"),
            ("TL60 RGB", "1698757486800-1698738669973-TL60_V1.3.10_20231031(TL60RGB).bin"),
            ("TL60 RGB", "TL60-3_V3.0.5_20250908.bin"),
        ] {
            assert_eq!(verdict(file, &format!("NEEWER-{model}")), "same", "{file} on a {model}");
        }
        // Too vague, or another model's name: the user has to judge.
        for (model, file) in [
            ("AP150B", "1757919082047-1757914423461-_AP100B.bin"),
            ("AP150C", "1757919132826-1757914167668-_PL150CV001.bin"),
            ("AP150C", "1758587337619-1758506523667-_AP100CV001.bin"),
            ("FS600C", "1761562840935-F600C-2_20251025_L2HLXB_Ver2015.bin"),
            ("GL25C", "1724896375344-1724741326341-app.bin"),
            ("MS150C", "1708519576554-1706699954899-SL90.bin"),
            ("PL60B", "1757918653934-1757914326246-_AP100B.bin"),
            ("PL60C", "1757918694021-1757914749596-_PL60V001.bin"),
            ("TL97C", "1762850957246-T197C_APP_019.bin"),
        ] {
            assert_eq!(verdict(file, &format!("NEEWER-{model}")), "unknown", "{file} on a {model}");
        }
        // Not seen there, but cut short the same way.
        assert_eq!(verdict("AP150D_V1.0.0.bin", "NEEWER-Apollo 150D"), "same");
        assert_eq!(verdict("NL480_V1.0.0.bin", "NEEWER-SNL480"), "unknown", "the NL480S or the SNL480");
    }

    #[test]
    fn a_sibling_with_the_same_number_is_another_model() {
        for (model, file) in [
            // Real file names from Neewer's server, on the wrong one of the two.
            ("SL90", "1757903234676-1757743029790-SL90_Pro.bin"),
            ("SL90 Pro", "1689670509262-SL90 V1.2.7 20230717.bin"),
            ("GL1C", "1686365351854-GL1 PRO_V1.0.9_20230423.bin"),
            ("HS60C", "HS60C PRO_V1.0.0.bin"),
            ("RGB660", "RGB660 PRO_V1.0.0.bin"),
            ("CB200C", "CB200_V1.0.0.bin"),
        ] {
            assert_eq!(verdict(file, &format!("NEEWER-{model}")), "different", "{file} on a {model}");
        }
    }

    #[test]
    fn no_model_is_refused_an_image_named_for_itself() {
        let has_number = |name: &str| name.contains(|c: char| c.is_ascii_digit());
        for model in &Catalog::builtin().models {
            let name = &model.name;
            let mut lights = vec![format!("NEEWER-{name}"), format!("NWR-{name}"), format!("NW-{name}&00000000")];
            lights.extend(model.product_ids.iter().map(|id| format!("NW-{id}&FFFFFFFF")));
            let plain: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
            let mut spellings = vec![name.clone(), name.to_lowercase(), plain, name.replace('-', " ")];
            spellings.extend(["_", "-", "", "%20"].map(|with| name.replace(' ', with)));
            // Cut down to letters and number, as in `TL120` for the TL120C, if
            // that is not another model.
            let short = designations(name).first().map(|d| format!("{}{}", d.letters, d.number));
            spellings.extend(short.filter(|short| Catalog::builtin().models.iter().all(|m| m.name != *short)));
            for light in &lights {
                for spelled in &spellings {
                    for file in [
                        format!("{spelled}.bin"),
                        format!("{spelled}-2.bin"),
                        format!("{spelled}_1.bin"),
                        format!("{spelled}V001.bin"),
                        format!("{spelled}_V1.2.3_20250908 (1).bin"),
                        format!("1757903747974-1757753409201-_{spelled}.bin"),
                        format!("NEEWER_ALL_{spelled}_20240528_VER01.21.27.bin"),
                    ] {
                        assert_ne!(verdict(&file, light), "different", "{file} on {light}");
                    }
                }
                let expected = if has_number(name) { "same" } else { "unknown" };
                assert_eq!(verdict(&format!("{name}_V1.2.3.bin"), light), expected, "{name} on {light}");
            }
        }
    }

    #[test]
    fn every_model_is_refused_an_image_with_another_number() {
        // The first number in a name, and whether two letters or more precede it.
        let number = |name: &str| -> Option<(u32, bool)> {
            let at = name.find(|c: char| c.is_ascii_digit())?;
            let digits: String = name[at..].chars().take_while(char::is_ascii_digit).collect();
            let letters = name[..at].chars().rev().skip_while(|c| *c == '-' || *c == ' ');
            Some((digits.parse().ok()?, letters.take_while(char::is_ascii_alphabetic).count() > 1))
        };
        let models = &Catalog::builtin().models;
        let mut refused = 0;
        for light in models {
            let Some((ours, _)) = number(&light.name) else { continue };
            for image in models {
                let Some((theirs, clear)) = number(&image.name) else { continue };
                let published = |(m, file): &(&str, &str)| *m == light.name && image.name.starts_with(file);
                if ours == theirs || !clear || PUBLISHED_AS.iter().any(published) {
                    continue;
                }
                let file = format!("{}_V1.2.3_20250908.bin", image.name);
                let ble_name = format!("NEEWER-{}", light.name);
                assert_eq!(verdict(&file, &ble_name), "different", "{file} on {ble_name}");
                refused += 1;
            }
        }
        assert!(refused > 15_000, "only {refused} pairs were compared");
    }

    #[test]
    fn digits_and_fragments_are_not_taken_for_a_model() {
        let tl60 = "NW-20240061&00000000";
        // 20230108 is the HB80C's product id, and also a date; a19 is in a hash.
        for file in ["app_20230108.bin", "20210006.bin", "app_V1.0_0a19f2c3.bin", "firmware.bin", "V3.0.5.bin", ""] {
            assert_eq!(verdict(file, tl60), "unknown", "{file:?}");
        }
        // The catalog finds the GL1 in GL100C and the X2 in X200.
        for (ble_name, file) in [("NEEWER-GL100C", "GL100C_V1.0.0.bin"), ("NEEWER-X200", "TL60-3_V3.0.5.bin")] {
            assert_eq!(verdict(file, ble_name), "unknown", "{file} on {ble_name}");
        }
        // Lights the list does not have, one with a TL60's product id as network id.
        for ble_name in ["", "NW-20240012&00000000", "NW-20240012&20210036", "NH-PD20250030"] {
            assert_eq!(verdict("TL120-2_V2.0.5_20250905.bin", ble_name), "unknown", "{ble_name:?}");
        }
    }

    #[test]
    fn version_triplet_parses_and_rejects() {
        assert_eq!(parse_version_triplet("3.0.5").unwrap(), [3, 0, 5]);
        assert_eq!(parse_version_triplet("10.20.30").unwrap(), [10, 20, 30]);
        assert!(parse_version_triplet("3.0").is_err());
        assert!(parse_version_triplet("3.0.5.1").is_err());
        assert!(parse_version_triplet("3.0.x").is_err());
        assert!(parse_version_triplet("3.0.999").is_err()); // >255
    }

    #[test]
    fn version_from_real_neewer_filenames() {
        // The actual OTA-server naming scheme.
        assert_eq!(version_from_filename("TL60-3_V3.0.5_20250908.bin"), Some([3, 0, 5]));
        assert_eq!(version_from_filename("TL120-2_V2.0.5_20250905.bin"), Some([2, 0, 5]));
        // Case-insensitive marker.
        assert_eq!(version_from_filename("tube_v1.2.3.bin"), Some([1, 2, 3]));
        // A lone V that isn't a version marker doesn't fool it (later marker wins).
        assert_eq!(version_from_filename("Verbatim_V4.5.6.bin"), Some([4, 5, 6]));
        // No marker → None (caller must require --version).
        assert_eq!(version_from_filename("firmware.bin"), None);
        assert_eq!(version_from_filename("TL60_20250908.bin"), None);
        assert_eq!(version_from_filename("V3.0.bin"), None); // not a triplet
    }
}
