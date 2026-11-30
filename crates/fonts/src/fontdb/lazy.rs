//! Fonts a web build left out of the binary (`CRAFT_FONTS_EMBED=base`, see `build.rs`) and
//! fetches when a document needs them.
//!
//! The database knows such a font's names, the characters it maps and where it stands in the load
//! order ([`LazyFont`]), but not its data. A family is asked for ([`FontDb::want_lazy`]) the first
//! time text names it, or a name it is the substitute for, and when it is what the full set would
//! have picked for a character the requested font lacks. The web shell takes what was asked for
//! ([`FontDb::take_wanted`]), fetches the files and hands them over ([`FontDb::add_lazy`]): the
//! faces go in where the embedded build has them, and [`FontDb::generation`] moves, so the
//! document is laid out again and ends up as the embedded build draws it. Until then, and when a
//! fetch fails, the text is drawn with what is loaded. Each family is asked for once.
//!
//! Nothing here does anything in a build that embeds the set: the list is empty.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use skrifa::raw::FileRef;

use super::{FontBytes, FontDb, FontFace, enumerate_faces, fallback_key, face_fallback_key, make_face, static_weight};
use crate::LazyFont;

/// Where a craft-fonts font stands among the craft-fonts fonts in the load order: the lower, the
/// earlier ([`craft_rank`]).
pub(super) type CraftRank = (bool, bool, bool, usize);

/// Where a face stands in the load order of the embedded build: the bundled fonts (0), then the
/// craft-fonts ones (1) by rank. Faces added at run time come after both.
pub(super) type Place = (u8, CraftRank);

/// After every bundled and craft-fonts face: a font added at run time.
const RUNTIME: Place = (2, (false, false, false, 0));

/// The load order of the craft-fonts fonts ([`FontDb::with_font_dirs`]). The PPM set is Korean
/// first: the Japanese faces come last there, and first elsewhere. Among the Japanese ones the
/// Mincho families lead and Regular comes before the other styles
/// ([`crate::japanese_document_fonts`]); the rest keep the manifest's order.
pub(super) fn craft_rank(scripts: &[&str], family: &str, style: &str, order: usize) -> CraftRank {
    let japanese = scripts.contains(&"Jpan");
    let last = if cfg!(feature = "ppm-host") { japanese } else { !japanese };
    (last, japanese && !family.contains("Mincho"), japanese && style != "Regular", order)
}

/// How far a left-out family has got. A family not recorded hasn't been asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    /// Asked for: waiting to be taken by the shell, or being fetched.
    Asked,
    /// Its faces are in the database.
    Loaded,
    /// The fetch failed or the files were unusable: not asked for again.
    Failed,
}

#[derive(Default)]
struct State {
    status: HashMap<&'static str, Status>,
    /// Families asked for that the shell hasn't taken yet.
    queue: Vec<&'static str>,
    /// The place of each bundled and craft-fonts face, by face id.
    places: HashMap<u32, Place>,
}

pub(super) struct Lazy {
    fonts: &'static [LazyFont],
    state: Mutex<State>,
    /// Is the queue non-empty? Read every frame by the shell.
    queued: AtomicBool,
}

impl Lazy {
    pub(super) fn new(fonts: &'static [LazyFont], places: Vec<(u32, Place)>) -> Self {
        Self { fonts, state: Mutex::new(State { places: places.into_iter().collect(), ..State::default() }), queued: AtomicBool::new(false) }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask for `family` (a [`LazyFont::family`]) unless it has been asked for.
    fn ask(&self, state: &mut State, family: &'static str) {
        if !state.status.contains_key(family) {
            state.status.insert(family, Status::Asked);
            state.queue.push(family);
            self.queued.store(true, Ordering::Release);
        }
    }
}

impl FontDb {
    /// Did the build leave fonts out of the binary, to be fetched when needed?
    pub fn has_lazy(&self) -> bool {
        !self.lazy.fonts.is_empty()
    }

    /// Note that text names `name`: when it is a family the build left out of the binary (by any
    /// of its names) that hasn't been fetched, the family is queued for [`FontDb::take_wanted`]
    /// (once) and this returns true: its faces are expected. False for any other name, and for a
    /// left-out family that is loaded or whose fetch failed.
    pub fn want_lazy(&self, name: &str) -> bool {
        let Some(font) = self.lazy.fonts.iter().find(|f| f.named(name)) else { return false };
        let mut state = self.lazy.state();
        self.lazy.ask(&mut state, font.family);
        state.status.get(font.family) == Some(&Status::Asked)
    }

    /// The font files of the families asked for since the last call ([`FontDb::want_lazy`], or a
    /// character only a left-out font draws): the web shell fetches each [`LazyFont::path`] and
    /// hands the files to [`FontDb::add_lazy`]. Empty in a build that embeds the set.
    pub fn take_wanted(&self) -> Vec<&'static LazyFont> {
        if !self.lazy.queued.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let families = std::mem::take(&mut self.lazy.state().queue);
        self.lazy.fonts.iter().filter(|f| families.contains(&f.family)).collect()
    }

    /// Add the fetched files of left-out families: each [`LazyFont::path`] with its data, or
    /// `None` when the fetch failed. A family goes in whole or not at all: it needs its Regular
    /// file (every file, for a family without one), so text is never set in a family that has
    /// only its bold. Its faces are placed where the embedded build has them, which keeps the
    /// fallback order, and count as the build's own fonts. Lookups made before are forgotten
    /// ([`FontDb::generation`]) when anything was added, once for the whole call, so the caller
    /// should hand over everything it fetched together. A family that didn't make it is not
    /// asked for again. Returns how many faces were added.
    pub fn add_lazy(&self, files: Vec<(&'static str, Option<Vec<u8>>)>) -> usize {
        let mut fetched: Vec<(&'static LazyFont, Option<Vec<u8>>)> = Vec::new();
        for (path, data) in files {
            if let Some(font) = self.lazy.fonts.iter().find(|f| f.path == path) {
                // Unreadable data (a server's error page) is a failed fetch.
                let usable = |d: &Vec<u8>| d.len() <= super::user::MAX_FONT_FILE_BYTES && FileRef::new(d).is_ok() && !enumerate_faces(d).is_empty();
                fetched.push((font, data.filter(usable)));
            }
        }
        let mut families: Vec<&'static str> = Vec::new();
        for (font, _) in &fetched {
            if !families.contains(&font.family) {
                families.push(font.family);
            }
        }
        let complete = |family: &str| {
            let has_regular = self.lazy.fonts.iter().any(|f| f.family == family && f.style == "Regular");
            self.lazy
                .fonts
                .iter()
                .filter(|f| f.family == family && (f.style == "Regular" || !has_regular))
                .all(|f| fetched.iter().any(|(g, data)| g.path == f.path && data.is_some()))
        };
        let (good, bad): (Vec<&'static str>, Vec<&'static str>) = families.into_iter().partition(|f| complete(f));
        let mut new: Vec<(Place, Arc<FontFace>)> = Vec::new();
        for (font, data) in fetched {
            let Some(data) = data.filter(|_| good.contains(&font.family)) else { continue };
            // Kept for the rest of the run, like the embedded fonts: faces are never unloaded.
            let data: &'static [u8] = Box::leak(data.into_boxed_slice());
            let place = (1, craft_rank(font.scripts, font.family, font.style, font.order));
            for f in enumerate_faces(data) {
                if let Some(mut face) = make_face(FontBytes::Static(data), f.index, f.family, f.style, f.legacy, f.coords) {
                    face.local_names = f.local;
                    new.push((place, Arc::new(face)));
                }
            }
        }
        let mut added = 0;
        {
            let mut faces = self.faces.write().unwrap_or_else(|e| e.into_inner());
            let mut state = self.lazy.state();
            for (place, face) in new {
                if faces.iter().any(|g| g.family.eq_ignore_ascii_case(&face.family) && g.style.eq_ignore_ascii_case(&face.style)) {
                    continue;
                }
                // Before the first face that stands later: a fetched font sits where the embedded
                // build has it, ahead of the fonts added at run time.
                let at = faces.iter().position(|g| state.places.get(&g.id).copied().unwrap_or(RUNTIME) > place).unwrap_or(faces.len());
                state.places.insert(face.id, place);
                faces.insert(at, face);
                added += 1;
            }
            for family in good {
                state.status.insert(family, Status::Loaded);
            }
            for family in bad {
                state.status.insert(family, Status::Failed);
            }
        }
        if added > 0 {
            self.fonts_changed();
        }
        added
    }

    /// Is `name` a left-out East Asian family that is on its way ([`FontDb::want_lazy`])? Until
    /// its faces arrive nothing else can tell that it is one.
    pub fn lazy_east_asian(&self, name: &str) -> bool {
        let Some(font) = self.lazy.fonts.iter().find(|f| f.named(name)) else { return false };
        self.lazy.state().status.get(font.family) == Some(&Status::Asked) && self.lazy.fonts.iter().any(|f| f.family == font.family && f.east_asian)
    }

    /// The left-out families that aren't loaded and have a file `keep` accepts, in manifest
    /// order, for the font lists. A family whose fetch failed stays listed (text set in it is
    /// drawn with a fallback face).
    pub fn lazy_families(&self, keep: impl Fn(&LazyFont) -> bool) -> Vec<String> {
        let state = self.lazy.state();
        let mut out: Vec<String> = Vec::new();
        for f in self.lazy.fonts {
            if state.status.get(f.family) != Some(&Status::Loaded)
                && keep(f)
                && !out.iter().any(|o| o == f.family)
            {
                out.push(f.family.to_string());
            }
        }
        out
    }

    /// Every name the font list may show a left-out family by (the manifest's and the localized
    /// ones), loaded or not: an entry drawn before its font arrived is drawn again.
    pub fn lazy_family_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in self.lazy.fonts {
            for name in std::iter::once(f.family).chain(f.local.iter().map(|(_, n)| *n)) {
                if !out.iter().any(|o| o == name) {
                    out.push(name.to_string());
                }
            }
        }
        out
    }

    /// The names in other languages of the left-out families that aren't loaded (a loaded one's
    /// faces carry their own).
    pub(super) fn lazy_local_names(&self) -> Vec<super::LocalName> {
        if self.lazy.fonts.is_empty() {
            return Vec::new();
        }
        let state = self.lazy.state();
        let mut out: Vec<super::LocalName> = Vec::new();
        for f in self.lazy.fonts.iter().filter(|f| state.status.get(f.family) != Some(&Status::Loaded)) {
            for (lang, name) in f.local {
                if !out.iter().any(|n| n.lang == *lang && n.name == *name) {
                    out.push(super::LocalName { lang: (*lang).to_string(), name: (*name).to_string(), english: f.family.to_string() });
                }
            }
        }
        out
    }

    /// A fallback search chose `found` among the loaded faces (`None`: no loaded face will do).
    /// When a left-out font that would do (`covers`) stands before it in the fallback order, the
    /// embedded build picks that font: ask for its family, so the search gives the same answer
    /// once it is loaded. `rtl` and `complex` are the search's ([`super::fallback_order`]).
    pub(super) fn want_lazy_fallback(&self, found: Option<&FontFace>, covers: &dyn Fn(&LazyFont) -> bool, rtl: bool, complex: Option<char>) {
        if self.lazy.fonts.is_empty() {
            return;
        }
        let mut state = self.lazy.state();
        let chosen = found.map(|f| (face_fallback_key(f, rtl, complex), state.places.get(&f.id).copied().unwrap_or(RUNTIME)));
        let key = |f: &LazyFont| {
            // Whether a file not yet here has layout tables isn't known: taken to have them.
            let key = fallback_key(f.family, || true, f.italic, static_weight(f.weight, f.family), rtl, complex);
            (key, (1, craft_rank(f.scripts, f.family, f.style, f.order)))
        };
        let best = self
            .lazy
            .fonts
            .iter()
            .filter(|f| !state.status.contains_key(f.family))
            .map(|f| (key(f), f))
            .filter(|(k, f)| chosen.is_none_or(|c| *k < c) && covers(f))
            .min_by_key(|(k, _)| *k);
        if let Some((_, font)) = best {
            self.lazy.ask(&mut state, font.family);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> Vec<u8> {
        let full = format!("{}/../../ppm/fonts-ko/{path}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&full).unwrap_or_else(|e| panic!("{full}: {e}"))
    }

    fn leak<T>(v: Vec<T>) -> &'static [T] {
        Box::leak(v.into_boxed_slice())
    }

    /// A left-out font as `build.rs` describes it, from the file itself.
    fn lazy(family: &'static str, style: &'static str, scripts: &'static [&'static str], path: &'static str, order: usize) -> LazyFont {
        let data = file(path);
        let coverage = leak(super::super::coverage_ranges(&data).into_vec());
        let italic = style.contains("Italic");
        LazyFont { family, style, scripts, path, order, names: &[], local: &[("ko", "게으른글꼴")], weight: if style.contains("Bold") { 700.0 } else { 400.0 }, italic, east_asian: scripts.contains(&"Kore"), coverage }
    }

    /// The base build of the PPM set: NanumGothic Regular and BIZ UDPGothic embedded, Carlito,
    /// Caladea, Liberation Sans and NanumMyeongjo left out.
    fn db() -> FontDb {
        let embedded = [(&["Kore", "Latn"][..], "NanumGothic", "fonts/nanum-gothic/NanumGothic-Regular.ttf", 0), (&["Jpan"][..], "BIZ UDPGothic", "fonts/biz-udpgothic/BIZUDPGothic-Regular.ttf", 29)];
        let craft = embedded.into_iter().map(|(scripts, family, path, order)| (craft_rank(scripts, family, "Regular", order), leak(file(path)))).collect();
        let left_out = vec![
            lazy("NanumMyeongjo", "Regular", &["Kore", "Latn"], "fonts/nanum-myeongjo/NanumMyeongjo-Regular.ttf", 2),
            lazy("Carlito", "Regular", &["Latn"], "fonts/carlito/Carlito-Regular.ttf", 9),
            lazy("Carlito", "Bold", &["Latn"], "fonts/carlito/Carlito-Bold.ttf", 10),
            lazy("Caladea", "Regular", &["Latn"], "fonts/caladea/Caladea-Regular.ttf", 13),
            lazy("Caladea", "Bold", &["Latn"], "fonts/caladea/Caladea-Bold.ttf", 14),
            lazy("Liberation Sans", "Regular", &["Latn"], "fonts/liberation-sans/LiberationSans-Regular.ttf", 17),
        ];
        FontDb::with_fonts(vec![], craft, leak(left_out))
    }

    fn paths(fonts: &[&LazyFont]) -> Vec<&'static str> {
        fonts.iter().map(|f| f.path).collect()
    }

    /// A left-out family is asked for once, by any of its names, and nothing changes until its
    /// files arrive.
    #[test]
    fn a_left_out_family_is_asked_for_once() {
        let db = db();
        assert!(db.take_wanted().is_empty());
        assert!(!db.want_lazy("NanumGothic") && !db.want_lazy("Source Sans 3") && !db.want_lazy("Calibri"), "not left out");
        assert!(db.take_wanted().is_empty());
        assert!(db.want_lazy("carlito"));
        assert!(db.want_lazy("Carlito"), "still expected");
        assert!(db.want_lazy("게으른글꼴"), "a localized name names its family (the first with it)");
        let wanted = db.take_wanted();
        assert_eq!(paths(&wanted), ["fonts/nanum-myeongjo/NanumMyeongjo-Regular.ttf", "fonts/carlito/Carlito-Regular.ttf", "fonts/carlito/Carlito-Bold.ttf"]);
        assert!(db.take_wanted().is_empty(), "taken once");
        assert!(db.want_lazy("Carlito") && db.take_wanted().is_empty(), "being fetched: not queued again");
        assert!(!db.has_family("Carlito"));
        assert_eq!(db.generation(), 0);
    }

    /// Fetched faces are found by name with their styles, sit where the embedded build has them
    /// and count as the build's own fonts; the generation moves once per call.
    #[test]
    fn fetched_faces_stand_where_the_embedded_build_has_them() {
        let db = db();
        assert!(db.want_lazy("Caladea") && db.want_lazy("Carlito"));
        let files = db.take_wanted().iter().map(|f| (f.path, Some(file(f.path)))).collect::<Vec<_>>();
        assert_eq!(files.len(), 4);
        assert_eq!(db.face("Caladea", "Bold").family, crate::FALLBACK_FAMILY, "not there yet");
        assert_eq!(db.add_lazy(files), 4);
        assert_eq!(db.generation(), 1, "one change for everything fetched together");
        for family in ["Caladea", "Carlito"] {
            assert!(db.has_family(family));
            for style in ["Regular", "Bold"] {
                let f = db.face(family, style);
                assert_eq!((f.family.as_str(), f.style.as_str()), (family, style));
            }
            assert!(!db.want_lazy(family), "loaded: nothing more to fetch");
        }
        assert!(db.take_wanted().is_empty());
        // Load order: bundled, NanumGothic, Carlito (manifest order, before Caladea although it
        // was listed later in the call), Caladea, and the Japanese face in its place.
        let order: Vec<String> = db.read_faces().iter().map(|f| format!("{} {}", f.family, f.style)).collect();
        let at = |name: &str| order.iter().position(|o| o == name).unwrap_or_else(|| panic!("{name} in {order:?}"));
        assert!(at("Source Sans 3 Regular") < at("NanumGothic Regular"));
        assert!(at("NanumGothic Regular") < at("Carlito Regular"));
        assert!(at("Carlito Regular") < at("Carlito Bold") && at("Carlito Bold") < at("Caladea Regular") && at("Caladea Regular") < at("Caladea Bold"));
        let japanese_last = cfg!(feature = "ppm-host");
        assert_eq!(at("Caladea Bold") < at("BIZ UDPGothic Regular"), japanese_last);
        assert_eq!(at("BIZ UDPGothic Regular") < at("NanumGothic Regular"), !japanese_last);
        // The build's own fonts: hidden from the PPM menu like the embedded Latin ones, not "added".
        assert!(db.bundled_without_hangul().contains("carlito"));
        assert!(!db.runtime_families().contains("carlito"));
        assert!(!db.lazy_families(|_| true).iter().any(|f| f == "Carlito"));
        // A font added at run time afterwards comes after them, and a later fetch still goes before it.
        assert_eq!(db.add_document_fonts(vec![(file("fonts/black-han-sans/BlackHanSans-Regular.ttf"), "Black Han Sans".into())]), 1);
        assert!(db.want_lazy("Liberation Sans"));
        let files = db.take_wanted().iter().map(|f| (f.path, Some(file(f.path)))).collect::<Vec<_>>();
        assert_eq!(db.add_lazy(files), 1);
        let order: Vec<String> = db.read_faces().iter().map(|f| f.family.clone()).collect();
        let at = |name: &str| order.iter().position(|o| o == name).unwrap_or_else(|| panic!("{name} in {order:?}"));
        assert!(at("Caladea") < at("Liberation Sans") && at("Liberation Sans") < at("Black Han Sans"));
    }

    /// A family whose Regular didn't arrive (a failed fetch, a server's error page) adds nothing,
    /// changes nothing and is not asked for again.
    #[test]
    fn a_family_without_its_regular_is_not_added() {
        let db = db();
        assert!(db.want_lazy("Carlito") && db.want_lazy("Caladea"));
        assert_eq!(db.take_wanted().len(), 4);
        let files = vec![
            ("fonts/carlito/Carlito-Regular.ttf", None),
            ("fonts/carlito/Carlito-Bold.ttf", Some(file("fonts/carlito/Carlito-Bold.ttf"))),
            ("fonts/caladea/Caladea-Regular.ttf", Some(b"<!DOCTYPE html><title>Not found</title>".to_vec())),
            ("fonts/caladea/Caladea-Bold.ttf", Some(file("fonts/caladea/Caladea-Bold.ttf"))),
            ("fonts/not-in-the-list.ttf", Some(file("fonts/carlito/Carlito-Regular.ttf"))),
        ];
        assert_eq!(db.add_lazy(files), 0);
        assert_eq!(db.generation(), 0, "nothing to lay out again");
        assert!(!db.has_family("Carlito") && !db.has_family("Caladea"));
        assert!(!db.want_lazy("Carlito") && !db.want_lazy("Caladea") && db.take_wanted().is_empty(), "asked for once");
        assert!(db.lazy_families(|_| true).iter().any(|f| f == "Carlito"), "still listed");
        // A missing Bold alone is no obstacle: the Regular serves, emboldened when drawn.
        let db2 = self::db();
        assert!(db2.want_lazy("Carlito"));
        assert_eq!(db2.add_lazy(vec![("fonts/carlito/Carlito-Regular.ttf", Some(file("fonts/carlito/Carlito-Regular.ttf"))), ("fonts/carlito/Carlito-Bold.ttf", None)]), 1);
        assert_eq!(db2.face("Carlito", "Bold").style, "Regular");
    }

    /// A character no loaded face draws asks for the left-out family that draws it, and falls
    /// back to it once it is there; a character a loaded face draws asks for a left-out one only
    /// when the embedded build would have picked that one.
    #[test]
    fn a_character_only_a_left_out_font_draws_asks_for_it() {
        let db = db();
        // Hangul and Latin are drawn by what is loaded: nothing is fetched for them.
        assert_eq!(db.fallback_for('가', u32::MAX).map(|f| f.family.clone()).as_deref(), Some("NanumGothic"));
        assert!(db.fallback_for('a', u32::MAX).is_some());
        assert!(db.take_wanted().is_empty());
        // Hebrew: only Liberation Sans, which was left out.
        assert!(db.fallback_for('א', u32::MAX).is_none());
        assert!(db.fallback_for_run(&['א', 'ב'], u32::MAX, false, false).is_none());
        let wanted = db.take_wanted();
        assert_eq!(paths(&wanted), ["fonts/liberation-sans/LiberationSans-Regular.ttf"]);
        assert_eq!(db.add_lazy(wanted.iter().map(|f| (f.path, Some(file(f.path)))).collect()), 1);
        assert_eq!(db.fallback_for('א', u32::MAX).map(|f| f.family.clone()).as_deref(), Some("Liberation Sans"), "the miss was forgotten");
        assert_eq!(db.fallback_for_run(&['א', 'ב'], u32::MAX, false, false).map(|f| f.family.clone()).as_deref(), Some("Liberation Sans"));
    }

    /// A character a loaded face draws asks for a left-out font only when the embedded build
    /// would have picked that one: the PPM order puts the Korean set before the Japanese face,
    /// so there CJK punctuation a left-out NanumGothic has is fetched; elsewhere the Japanese face leads.
    #[test]
    fn a_left_out_font_that_stands_first_is_asked_for() {
        let japanese = (craft_rank(&["Jpan"], "BIZ UDPGothic", "Regular", 29), leak(file("fonts/biz-udpgothic/BIZUDPGothic-Regular.ttf")));
        let korean = lazy("NanumGothic", "Regular", &["Kore", "Latn"], "fonts/nanum-gothic/NanumGothic-Regular.ttf", 0);
        let db = FontDb::with_fonts(vec![], vec![japanese], leak(vec![korean]));
        assert!(db.lazy.fonts[0].covers('、') && !db.lazy.fonts[0].covers('丁'));
        assert_eq!(db.fallback_for('、', u32::MAX).map(|f| f.family.clone()).as_deref(), Some("BIZ UDPGothic"));
        let ppm = cfg!(feature = "ppm-host");
        assert_eq!(paths(&db.take_wanted()), if ppm { vec!["fonts/nanum-gothic/NanumGothic-Regular.ttf"] } else { vec![] });
        // A character the left-out font lacks, and Latin (a bundled face stands before both), never.
        assert!(db.fallback_for('a', u32::MAX).is_some() && db.fallback_for('丁', u32::MAX).is_some_and(|f| f.family == "BIZ UDPGothic"));
        assert!(db.take_wanted().is_empty());
        if ppm {
            assert_eq!(db.add_lazy(vec![("fonts/nanum-gothic/NanumGothic-Regular.ttf", Some(file("fonts/nanum-gothic/NanumGothic-Regular.ttf")))]), 1);
            assert_eq!(db.fallback_for('、', u32::MAX).map(|f| f.family.clone()).as_deref(), Some("NanumGothic"), "as the embedded build draws it");
        }
    }

    /// The font list offers the left-out families (all, or those that draw Hangul) by their
    /// localized names until they are loaded.
    #[test]
    fn left_out_families_are_listed_for_the_font_menu() {
        let db = db();
        assert_eq!(db.lazy_families(|_| true), ["NanumMyeongjo", "Carlito", "Caladea", "Liberation Sans"]);
        assert_eq!(db.lazy_families(|f| f.covers('가')), ["NanumMyeongjo"]);
        assert_eq!(db.lazy_families(|f| f.east_asian), ["NanumMyeongjo"]);
        // Chosen in the font box before it is there: known to be an East Asian font all the same.
        assert!(!db.lazy_east_asian("NanumMyeongjo"), "not asked for yet");
        assert!(db.want_lazy("NanumMyeongjo") && db.want_lazy("Carlito"));
        assert!(db.lazy_east_asian("nanummyeongjo") && !db.lazy_east_asian("Carlito") && !db.lazy_east_asian("NanumGothic"));
        assert!(db.localized_names("ko").iter().any(|(e, l)| e == "NanumMyeongjo" && l == "게으른글꼴"));
        assert!(!db.has_family("게으른글꼴"), "listed, but not available until fetched");
    }
}
