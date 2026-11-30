//! Optional craft-fonts build input (https://github.com/storytold/craft-fonts, recipe from its
//! `docs/integration.md`). With `CRAFT_FONTS_DIR=<checkout>` the fonts in its
//! `fonts/manifest.txt` are embedded as `CRAFT_FONTS`; unset, `CRAFT_FONTS` is empty. Web
//! (wasm32) builds embed only the UI face, BIZ UDPGothic Regular, any `Kore` face and the
//! Office-compatible Latin set (`OFFICE_FAMILIES`), to stay within the web size budget. With `CRAFT_FONTS_REQUIRED` (releases), a native build also fails when the checkout
//! has no font for a CJK interface language (Japanese, Simplified Chinese), as an outdated pin
//! once did (#241). It only reads the local checkout: no network.
//!
//! `CRAFT_FONTS_EMBED=base` (web builds only): of the fonts a web build would embed, only the
//! fallback faces stay in the binary ([`BASE_FACES`]). The others are listed in `LAZY_FONTS`
//! (names, the characters they map, where they stand in the load order) without their data: the
//! web app serves them as files beside itself and fetches a family the first time a document
//! needs it (`FontDb::want_lazy`, `FontDb::add_lazy`). The set is most of the wasm, so a host that
//! wants a small first download builds this way. Unset (or `all`), everything is embedded.
use std::fmt::Write as _;
use std::path::PathBuf;

use skrifa::MetadataProvider;
use skrifa::raw::FileRef;
use skrifa::string::StringId;

fn main() {
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_DIR");
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_REQUIRED");
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_EMBED");
    let mut src = String::from("pub static CRAFT_FONTS: &[CraftFont] = &[\n");
    // Each embedded font's manifest line number (`CRAFT_ORDER[i]` for `CRAFT_FONTS[i]`), and the
    // fonts left out: a left-out font that is fetched later is loaded where it would have stood.
    let mut order = String::from("pub static CRAFT_ORDER: &[usize] = &[");
    let mut lazy = String::from("pub static LAZY_FONTS: &[LazyFont] = &[\n");
    if let Some(dir) = std::env::var_os("CRAFT_FONTS_DIR").map(PathBuf::from) {
        match craft_fonts(&dir) {
            Ok(Generated { entries, orders, lazy: left_out, covered }) => {
                src.push_str(&entries);
                order.push_str(&orders);
                lazy.push_str(&left_out);
                // Each CJK interface language needs its own face: without the Chinese one, Chinese
                // menus fall back to the Japanese face and show boxes for simplified hanzi (#241).
                let wasm = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|a| a == "wasm32");
                if std::env::var_os("CRAFT_FONTS_REQUIRED").is_some() && !wasm {
                    for s in REQUIRED_SCRIPTS.iter().filter(|s| !covered.iter().any(|c| c == *s)) {
                        println!("cargo::error=CRAFT_FONTS_DIR={}: no {s} font in fonts/manifest.txt (craft-fonts too old?)", dir.display());
                    }
                }
            }
            // A build that asks for a particular embedding must not quietly ship without fonts.
            Err(e) if std::env::var_os("CRAFT_FONTS_REQUIRED").is_some() || std::env::var_os("CRAFT_FONTS_EMBED").is_some_and(|v| !v.is_empty()) => {
                println!("cargo::error=CRAFT_FONTS_DIR={}: {e}", dir.display());
            }
            Err(e) => println!("cargo::warning=building without craft-fonts: CRAFT_FONTS_DIR={}: {e}", dir.display()),
        }
    }
    src.push_str("];\n");
    order.push_str("];\n");
    lazy.push_str("];\n");
    src.push_str(&order);
    src.push_str(&lazy);
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default()).join("craft_fonts.rs");
    if let Err(e) = std::fs::write(&out, src) {
        println!("cargo::error=writing {}: {e}", out.display());
    }
}

/// The families (all styles) the web build keeps besides the UI and Korean faces.
const OFFICE_FAMILIES: &[&str] = &["Carlito", "Caladea", "Liberation Sans", "Liberation Serif", "Liberation Mono"];

/// Scripts a release build (`CRAFT_FONTS_REQUIRED`, native) must embed a font for: the CJK
/// interface languages' (Japanese, Simplified Chinese).
const REQUIRED_SCRIPTS: &[&str] = &["Jpan", "Hans"];

/// The faces a `CRAFT_FONTS_EMBED=base` web build keeps in the binary (family, style): the
/// Korean and Japanese fallback faces, which also draw the interface, and NanumGothic's Bold. The
/// Bold stays because the common Korean document fonts (Malgun Gothic, Gulim, Dotum…) are drawn
/// with NanumGothic: without it their bold text would be emboldened by hand until it arrived.
const BASE_FACES: &[(&str, &str)] = &[("NanumGothic", "Regular"), ("NanumGothic", "Bold"), ("BIZ UDPGothic", "Regular")];

/// What the manifest turns into.
struct Generated {
    /// One `CraftFont { .. }` initialiser per embedded font.
    entries: String,
    /// The embedded fonts' manifest line numbers, comma-separated.
    orders: String,
    /// One `LazyFont { .. }` initialiser per font left out (`CRAFT_FONTS_EMBED=base`).
    lazy: String,
    /// The scripts the embedded fonts cover.
    covered: Vec<String>,
}

/// Is this a web build that leaves the set out (`CRAFT_FONTS_EMBED=base`)? Any other build embeds
/// it; a value that is neither `base` nor `all` is an error, not a silently full build.
fn base_only(wasm: bool) -> Result<bool, String> {
    match std::env::var("CRAFT_FONTS_EMBED").unwrap_or_default().as_str() {
        "" | "all" => Ok(false),
        "base" => Ok(wasm),
        other => Err(format!("CRAFT_FONTS_EMBED={other}: expected `base` or `all`")),
    }
}

/// The `LazyFont { .. }` initialiser of a font left out of the binary: what the app must know
/// about the file without having it. `file` is its path under the font set, which is also where
/// the web app fetches it from (relative to the page).
fn lazy_font(family: &str, style: &str, file: &str, scripts: &[&str], order: usize, data: &[u8]) -> Result<String, String> {
    if file.starts_with('/') || file.split('/').any(|p| p.is_empty() || p == "." || p == "..") || file.contains('\\') {
        return Err(format!("{file}: not a plain relative path"));
    }
    let font = skrifa::FontRef::from_index(data, 0).map_err(|e| format!("{file}: {e}"))?;
    let english = |id: StringId| font.localized_strings(id).english_or_first().map(|s| s.to_string()).filter(|s| !s.is_empty());
    // The file's own family names, when they differ from the manifest's: documents may use them.
    let mut names: Vec<String> = Vec::new();
    for n in [english(StringId::TYPOGRAPHIC_FAMILY_NAME), english(StringId::FAMILY_NAME)].into_iter().flatten() {
        if !n.eq_ignore_ascii_case(family) && !names.iter().any(|m| m.eq_ignore_ascii_case(&n)) {
            names.push(n);
        }
    }
    // The family's names in other languages (나눔명조), as the font list shows them: the
    // typographic family's when the font has typographic names, else the legacy family's.
    let id = if font.localized_strings(StringId::TYPOGRAPHIC_FAMILY_NAME).next().is_some() {
        StringId::TYPOGRAPHIC_FAMILY_NAME
    } else {
        StringId::FAMILY_NAME
    };
    let mut local: Vec<(String, String)> = Vec::new();
    for s in font.localized_strings(id) {
        let Some(lang) = s.language().map(str::to_ascii_lowercase) else { continue };
        if lang == "en" || lang.starts_with("en-") {
            continue;
        }
        let name = s.chars().take(128).collect::<String>().trim().to_string();
        if name.is_empty() || name.eq_ignore_ascii_case(family) || local.iter().any(|(l, n)| *l == lang && *n == name) || local.len() >= 64 {
            continue;
        }
        local.push((lang, name));
    }
    // An East Asian font, as `FontFace::is_east_asian` tells: by its OS/2 code pages (Shift-JIS,
    // GB2312, Wansung, Big5, Johab) or, without them, by mapping common ideographs.
    let east_asian = {
        use skrifa::raw::TableProvider;
        match font.os2().ok().and_then(|t| t.ul_code_page_range_1()) {
            Some(pages) if pages != 0 => pages & (0b1_1111 << 17) != 0,
            _ => ['中', '国', '日'].iter().all(|c| font.charmap().map(*c).is_some()),
        }
    };
    let attributes = font.attributes();
    let italic = !matches!(attributes.style, skrifa::attribute::Style::Normal) || style.to_ascii_lowercase().contains("italic");
    // The characters the file maps, as sorted, disjoint, inclusive ranges.
    let count = match FileRef::new(data) {
        Ok(FileRef::Collection(c)) => c.len().min(256),
        _ => 1,
    };
    let mut points: Vec<u32> = Vec::new();
    for i in 0..count {
        if let Ok(f) = skrifa::FontRef::from_index(data, i) {
            points.extend(f.charmap().mappings().map(|(cp, _)| cp));
        }
    }
    points.sort_unstable();
    points.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for cp in points {
        match ranges.last_mut() {
            Some(last) if last.1.checked_add(1) == Some(cp) => last.1 = cp,
            _ => ranges.push((cp, cp)),
        }
    }
    let quoted = |v: &[&str]| v.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(", ");
    Ok(format!(
        "    LazyFont {{ family: {family:?}, style: {style:?}, scripts: &[{}], path: {file:?}, order: {order}, names: &[{}], local: &[{}], weight: {:?}, italic: {italic}, east_asian: {east_asian}, coverage: &[{}] }},\n",
        quoted(scripts),
        quoted(&names.iter().map(String::as_str).collect::<Vec<_>>()),
        local.iter().map(|(l, n)| format!("({l:?}, {n:?})")).collect::<Vec<_>>().join(", "),
        attributes.weight.value(),
        ranges.iter().map(|(a, b)| format!("({a}, {b})")).collect::<Vec<_>>().join(", "),
    ))
}

/// The manifest's fonts: embedded (`CraftFont`) or, in a `CRAFT_FONTS_EMBED=base` web build, left
/// out and described (`LazyFont`).
fn craft_fonts(dir: &std::path::Path) -> Result<Generated, String> {
    let manifest = dir.join("fonts/manifest.txt");
    println!("cargo::rerun-if-changed={}", manifest.display());
    let text = std::fs::read_to_string(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let wasm = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|a| a == "wasm32");
    let base_only = base_only(wasm)?;
    let mut out = String::new();
    let mut orders = String::new();
    let mut lazy = String::new();
    let mut covered = Vec::new();
    for (order, line) in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).enumerate() {
        let f: Vec<&str> = line.split(" | ").map(str::trim).collect();
        let [family, style, file, scripts, ..] = f.as_slice() else {
            return Err(format!("malformed manifest line: {line}"));
        };
        // The web build keeps the UI face, a Korean face (Hangul draws as boxes without one) and the
        // Office-compatible Latin set (what the server's PDF renderer draws Calibri, Cambria, Arial… with).
        let korean = scripts.split(',').any(|s| s.trim() == "Kore");
        if wasm && !(*family == "BIZ UDPGothic" && *style == "Regular") && !korean && !OFFICE_FAMILIES.contains(family) {
            continue;
        }
        let path = dir.join(file).canonicalize().map_err(|e| format!("{file}: {e}"))?;
        println!("cargo::rerun-if-changed={}", path.display());
        if base_only && !BASE_FACES.contains(&(*family, *style)) {
            let data = std::fs::read(&path).map_err(|e| format!("{file}: {e}"))?;
            let scripts: Vec<&str> = scripts.split(',').map(str::trim).collect();
            lazy.push_str(&lazy_font(family, style, file, &scripts, order, &data)?);
            continue;
        }
        let _ = write!(orders, "{order}, ");
        covered.extend(scripts.split(',').map(|s| s.trim().to_string()));
        let scripts: Vec<String> = scripts.split(',').map(|s| format!("{:?}", s.trim())).collect();
        let _ = writeln!(
            out,
            "    CraftFont {{ family: {family:?}, style: {style:?}, scripts: &[{}], bytes: include_bytes!({:?}) }},",
            scripts.join(", "),
            path.display().to_string(),
        );
    }
    Ok(Generated { entries: out, orders, lazy, covered })
}
