//! Fonts an end user adds at run time, without rebuilding (#582).
//!
//! The bundled faces (and the system fonts) stay the baseline: a user font only adds faces, never
//! replaces one (a face whose family and style are already loaded is skipped), so documents that
//! don't name it keep their metrics. A file is checked before anything is added: its size is
//! capped, WOFF and WOFF2 are unwrapped, and every face must parse and map characters.
//!
//! Desktop: [`FontDb::load_user_fonts`] names a folder (the app's `fonts` folder); the fonts there
//! load at start-up and each font added later is copied there (unwrapped from WOFF/WOFF2). Without
//! a folder (the web, tests, `WORDCRAFT_NO_PREFS`) added fonts last for the session; the web
//! shell keeps them in the browser itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use skrifa::MetadataProvider;
use skrifa::raw::FileRef;

use super::{FontBytes, FontDb, enumerate_faces, make_face};

/// Largest font file accepted (as given: TTF, OTF, TTC, WOFF or WOFF2).
pub const MAX_FONT_FILE_BYTES: usize = 50 << 20;
/// Largest font a WOFF/WOFF2 file may unwrap to.
const MAX_DECODED_BYTES: usize = 128 << 20;
/// Most faces one file may add (collections, variable fonts' named instances).
const MAX_FACES_PER_FILE: usize = 256;
/// Most user fonts at once.
const MAX_USER_FONTS: usize = 1000;
/// File extensions [`FontDb::load_user_fonts`] reads (fonts are stored unwrapped).
const STORED_EXTS: &[&str] = &["ttf", "otf", "ttc", "otc"];
/// Extensions a font file the user picks or drops may have.
pub const FONT_FILE_EXTS: &[&str] = &["ttf", "otf", "ttc", "otc", "woff", "woff2"];

/// Is `name` (a file name or path) named like a font file?
pub fn is_font_file_name(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    ext.is_some_and(|e| FONT_FILE_EXTS.contains(&e.as_str()))
}

/// Why a font couldn't be added or removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserFontError {
    Empty,
    TooLarge {
        bytes: usize,
    },
    /// Not a font file this reads (TrueType, OpenType, collections, WOFF, WOFF2).
    NotAFont,
    /// A WOFF/WOFF2 file that couldn't be unwrapped.
    BadWebFont(String),
    /// A font file that doesn't parse, or has no usable face.
    Unusable(String),
    /// Every face in the file is already available.
    AlreadyAvailable(Vec<String>),
    TooMany,
    /// The family isn't one the user added (bundled and system fonts can't be removed).
    NotUserFont(String),
}

impl std::fmt::Display for UserFontError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UserFontError::Empty => write!(f, "the font file is empty"),
            UserFontError::TooLarge { bytes } => {
                write!(f, "the font file is too large ({} MB; at most {} MB)", bytes.div_ceil(1 << 20), MAX_FONT_FILE_BYTES >> 20)
            }
            UserFontError::NotAFont => write!(f, "not a font file (TrueType, OpenType, TTC, WOFF or WOFF2)"),
            UserFontError::BadWebFont(e) => write!(f, "the web font couldn't be read: {e}"),
            UserFontError::Unusable(e) => write!(f, "the font couldn't be read: {e}"),
            UserFontError::AlreadyAvailable(families) => write!(f, "already available: {}", families.join(", ")),
            UserFontError::TooMany => write!(f, "too many added fonts (at most {MAX_USER_FONTS}); remove some first"),
            UserFontError::NotUserFont(family) => write!(f, "{family:?} isn't a font you added"),
        }
    }
}

impl std::error::Error for UserFontError {}

/// A font file the user added.
#[derive(Clone, Debug, PartialEq)]
pub struct UserFont {
    /// Its file name in the user font folder (unique among the user fonts), also the key the web
    /// shell stores it under.
    pub file: String,
    /// The faces it added: (typographic family, style).
    pub faces: Vec<(String, String)>,
    /// Where it is stored (desktop); `None` when it lasts for the session only.
    pub path: Option<PathBuf>,
    face_ids: Vec<u32>,
}

impl UserFont {
    /// The families it added (typographic names, in file order, each once).
    pub fn families(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for (family, _) in &self.faces {
            if !v.iter().any(|f| f.eq_ignore_ascii_case(family)) {
                v.push(family.clone());
            }
        }
        v
    }
}

/// What [`FontDb::install_font`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct Installed {
    pub font: UserFont,
    /// The font was added for this session but couldn't be stored for the next one.
    pub warning: Option<String>,
}

#[derive(Default)]
pub(super) struct UserFonts {
    fonts: Vec<UserFont>,
    dir: Option<PathBuf>,
}

/// The kind of font file `bytes` holds, from its signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontFormat {
    TrueType,
    OpenType,
    Collection,
    Woff,
    Woff2,
}

pub fn sniff(bytes: &[u8]) -> Option<FontFormat> {
    match bytes.get(..4)? {
        [0, 1, 0, 0] | b"true" | b"typ1" => Some(FontFormat::TrueType),
        b"OTTO" => Some(FontFormat::OpenType),
        b"ttcf" => Some(FontFormat::Collection),
        b"wOFF" => Some(FontFormat::Woff),
        b"wOF2" => Some(FontFormat::Woff2),
        _ => None,
    }
}

/// The font file in `bytes` as plain OpenType (TTF/OTF/TTC) bytes: WOFF and WOFF2 are unwrapped.
/// Checks the size and the signature only; [`FontDb::install_font`] checks the faces.
pub fn decode_font_file(bytes: &[u8]) -> Result<Vec<u8>, UserFontError> {
    if bytes.is_empty() {
        return Err(UserFontError::Empty);
    }
    if bytes.len() > MAX_FONT_FILE_BYTES {
        return Err(UserFontError::TooLarge { bytes: bytes.len() });
    }
    let decoded = match sniff(bytes).ok_or(UserFontError::NotAFont)? {
        FontFormat::TrueType | FontFormat::OpenType | FontFormat::Collection => return Ok(bytes.to_vec()),
        FontFormat::Woff => unwrap_web_font(|| wuff::decompress_woff1(bytes))?,
        FontFormat::Woff2 => unwrap_web_font(|| wuff::decompress_woff2(bytes))?,
    };
    if decoded.len() > MAX_DECODED_BYTES {
        return Err(UserFontError::TooLarge { bytes: decoded.len() });
    }
    match sniff(&decoded) {
        Some(FontFormat::TrueType | FontFormat::OpenType | FontFormat::Collection) => Ok(decoded),
        _ => Err(UserFontError::BadWebFont("it doesn't hold a TrueType or OpenType font".into())),
    }
}

/// Run a WOFF/WOFF2 decoder. The decoder checks its input, but it is third-party code reading
/// hostile bytes: a panic in it is caught (native) and reported as a damaged file.
fn unwrap_web_font(decode: impl FnOnce() -> Result<Vec<u8>, wuff::WuffErr>) -> Result<Vec<u8>, UserFontError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(UserFontError::BadWebFont(format!("{e:?}"))),
        Err(_) => Err(UserFontError::BadWebFont("damaged file".into())),
    }
}

/// A file name for a user font from the name it came with: letters, digits, spaces, `-` and `_`
/// of its stem (others become `_`, at most 64), and the extension of its unwrapped format.
fn stored_name(name: &str, sfnt: &[u8]) -> String {
    // The last component, whichever separator the name came with.
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base);
    let mut clean: String = stem.chars().take(64).map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') { c } else { '_' }).collect();
    clean = clean.trim().to_string();
    if clean.is_empty() || clean.starts_with('-') {
        clean = format!("font{clean}");
    }
    let ext = match sniff(sfnt) {
        Some(FontFormat::OpenType) => "otf",
        Some(FontFormat::Collection) => "ttc",
        _ => "ttf",
    };
    format!("{clean}.{ext}")
}

impl FontDb {
    /// A counter that changes whenever user fonts are added or removed: a UI caching the font
    /// list or a layout redraws when it moves.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn read_user(&self) -> std::sync::RwLockReadGuard<'_, UserFonts> {
        self.user.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_user(&self) -> std::sync::RwLockWriteGuard<'_, UserFonts> {
        self.user.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The fonts the user added, in the order added.
    pub fn user_fonts(&self) -> Vec<UserFont> {
        self.read_user().fonts.clone()
    }

    /// The folder user fonts are stored in, if any ([`FontDb::load_user_fonts`]).
    pub fn user_font_dir(&self) -> Option<PathBuf> {
        self.read_user().dir.clone()
    }

    /// Add the font file `bytes` (TTF, OTF, TTC, WOFF or WOFF2) named `name` (its file name, for
    /// the stored copy). Every face is checked first; faces whose family and style are already
    /// available are skipped (the bundled baseline is never replaced). With a user font folder the
    /// font is stored there too, for the next start.
    pub fn install_font(&self, name: &str, bytes: &[u8]) -> Result<Installed, UserFontError> {
        let sfnt = decode_font_file(bytes)?;
        let mut font = self.add_user_faces(name, sfnt.clone(), None)?;
        let warning = match self.user_font_dir() {
            Some(dir) => match write_unique(&dir, &font.file, &sfnt) {
                Ok(path) => {
                    font.file = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(font.file);
                    font.path = Some(path);
                    None
                }
                Err(e) => {
                    log::warn!("couldn't store the font {name} in {}: {e}", dir.display());
                    Some(format!("added for this session only: couldn't store it in {}: {e}", dir.display()))
                }
            },
            None => None,
        };
        if let Some(f) = self.write_user().fonts.iter_mut().find(|f| f.face_ids == font.face_ids) {
            f.file.clone_from(&font.file);
            f.path.clone_from(&font.path);
        }
        Ok(Installed { font, warning })
    }

    /// Add the font file `bytes` for a host page that names its family (the admin's font list),
    /// and let it win: its faces go by `family` (as well as their own names), and a face of the
    /// same family and style that is already loaded, a bundled one included, is replaced by it, as
    /// a `FontFace` the page registers beats an installed font in a browser. The file's own
    /// typographic family still finds it, but a legacy family name it had ("Roboto Light") does not.
    /// A replaced bundled fallback face stays what [`FontDb::face`] falls back to. Lookups made before
    /// are forgotten ([`FontDb::generation`]). Kept for this run only, not listed as a user font.
    /// Returns how many faces went in.
    pub fn install_uploaded_font(&self, family: &str, bytes: &[u8]) -> Result<usize, UserFontError> {
        let family: String = family.trim().chars().take(super::MAX_FAMILY_NAME).collect();
        if family.is_empty() {
            return Err(UserFontError::Unusable("no family name".into()));
        }
        let sfnt = decode_font_file(bytes)?;
        if FileRef::new(&sfnt).is_err() {
            return Err(UserFontError::Unusable("not a valid OpenType file".into()));
        }
        let found = enumerate_faces(&sfnt);
        if found.is_empty() {
            return Err(UserFontError::Unusable("no face with a family name".into()));
        }
        if found.len() > MAX_FACES_PER_FILE {
            return Err(UserFontError::Unusable(format!("more than {MAX_FACES_PER_FILE} faces")));
        }
        let data = Arc::new(sfnt);
        let mut new = Vec::new();
        for f in found {
            let label = format!("{} {}", f.family, f.style);
            let mut face = make_face(FontBytes::Owned(data.clone()), f.index, f.family, f.style, f.legacy, f.coords)
                .ok_or_else(|| UserFontError::Unusable(format!("{label} doesn't parse")))?;
            if face.skrifa().is_none_or(|s| s.charmap().mappings().next().is_none()) {
                return Err(UserFontError::Unusable(format!("{label} maps no characters")));
            }
            face.local_names = f.local;
            // The page's name is the one documents and the font list use; the file's own typographic
            // family stays as the legacy family, which `find` tries only when no typographic family
            // matches. A legacy family the file had of its own is no longer a name for it.
            if !face.family.eq_ignore_ascii_case(&family) {
                face.legacy_family = face.family.clone();
                face.family.clone_from(&family);
            }
            new.push(Arc::new(face));
        }
        let count = new.len();
        {
            let mut faces = self.faces.write().unwrap_or_else(|e| e.into_inner());
            // An upload takes the place of the face it replaces: load order decides between the
            // fallback faces, so at the end another Korean font would draw what this one drew.
            let mut gone = Vec::new();
            let uploads = new.clone();
            for g in std::mem::take(&mut *faces) {
                if !uploads.iter().any(|f| f.same_name(&g)) {
                    faces.push(g);
                    continue;
                }
                faces.extend(new.extract_if(.., |f| f.same_name(&g)));
                gone.push(g);
            }
            // A bundled one still draws the characters the upload lacks. An earlier upload doesn't.
            let mut replaced = self.replaced.write().unwrap_or_else(|e| e.into_inner());
            replaced.extend(gone.iter().filter(|g| matches!(g.bytes, FontBytes::Static(_))).cloned());
            drop(replaced);
            // A replaced bundled fallback face stays the last resort of `face()`: only text that
            // names the upload gets it, as with a `FontFace` in a browser. A second upload keeps
            // the first one's record (the bundled face, not the earlier upload).
            let mut baseline = self.replaced_fallback.write().unwrap_or_else(|e| e.into_inner());
            for g in gone.into_iter().filter(|g| g.family.eq_ignore_ascii_case(super::FALLBACK_FAMILY)) {
                if !baseline.iter().any(|b| b.style.eq_ignore_ascii_case(&g.style)) {
                    baseline.push(g);
                }
            }
            drop(baseline);
            faces.extend(new);
        }
        self.fonts_changed();
        Ok(count)
    }

    /// Add the fonts a document embeds (#1171) for this run: not recorded as user fonts, never
    /// stored. Faces already available are kept. Lookups made while the family was missing are
    /// forgotten ([`FontDb::generation`]), so text set in it now resolves to it. Each file comes
    /// with the name the document's font table gives it, which its faces answer to as well: Word
    /// embeds a subset ("embed only the characters used") under a made-up family
    /// (`___WRD_EMBED_SUB_46`), and the text asks for it by the table's name (#2240). Returns how
    /// many faces were added.
    pub fn add_document_fonts(&self, files: Vec<(Vec<u8>, String)>) -> usize {
        let added = self.add_fonts(files.into_iter().map(|(data, name)| (data, Some(name))).collect());
        if added > 0 {
            self.fonts_changed();
        }
        added
    }

    /// Check the faces in `sfnt` and add the new ones, recording them as a user font.
    fn add_user_faces(&self, name: &str, sfnt: Vec<u8>, path: Option<PathBuf>) -> Result<UserFont, UserFontError> {
        if self.read_user().fonts.len() >= MAX_USER_FONTS {
            return Err(UserFontError::TooMany);
        }
        if FileRef::new(&sfnt).is_err() {
            return Err(UserFontError::Unusable("not a valid OpenType file".into()));
        }
        let found = enumerate_faces(&sfnt);
        if found.is_empty() {
            return Err(UserFontError::Unusable("no face with a family name".into()));
        }
        if found.len() > MAX_FACES_PER_FILE {
            return Err(UserFontError::Unusable(format!("more than {MAX_FACES_PER_FILE} faces")));
        }
        let file = stored_name(name, &sfnt);
        let data = Arc::new(sfnt);
        let mut new = Vec::new();
        for f in found {
            let label = format!("{} {}", f.family, f.style);
            let face = make_face(FontBytes::Owned(data.clone()), f.index, f.family, f.style, f.legacy, f.coords)
                .ok_or_else(|| UserFontError::Unusable(format!("{label} doesn't parse")))?;
            if face.skrifa().is_none_or(|s| s.charmap().mappings().next().is_none()) {
                return Err(UserFontError::Unusable(format!("{label} maps no characters")));
            }
            new.push(Arc::new(face));
        }
        let families = |faces: &[Arc<super::FontFace>]| {
            let mut v: Vec<String> = faces.iter().map(|f| f.family.clone()).collect();
            v.dedup();
            v
        };
        let mut user = self.write_user();
        // Unique among the user fonts (the folder is checked when writing).
        let file = unique_name(&file, |n| user.fonts.iter().any(|f| f.file.eq_ignore_ascii_case(n)));
        let added: Vec<Arc<super::FontFace>> = {
            let mut faces = self.faces.write().unwrap_or_else(|e| e.into_inner());
            let fresh: Vec<_> = new
                .iter()
                .filter(|f| !faces.iter().any(|g| g.family.eq_ignore_ascii_case(&f.family) && g.style.eq_ignore_ascii_case(&f.style)))
                .cloned()
                .collect();
            faces.extend(fresh.iter().cloned());
            fresh
        };
        if added.is_empty() {
            return Err(UserFontError::AlreadyAvailable(families(&new)));
        }
        let font = UserFont {
            file,
            faces: added.iter().map(|f| (f.family.clone(), f.style.clone())).collect(),
            path,
            face_ids: added.iter().map(|f| f.id).collect(),
        };
        user.fonts.push(font.clone());
        drop(user);
        self.fonts_changed();
        Ok(font)
    }

    /// Forget cached fallback choices and tell watchers ([`FontDb::generation`]).
    fn fonts_changed(&self) {
        self.fallbacks.write().unwrap_or_else(|e| e.into_inner()).map.clear();
        // By face count alone, a face that took another's place would go unnoticed.
        *self.run_fallbacks.write().unwrap_or_else(|e| e.into_inner()) = super::RunFallbackCache::default();
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Remove the user fonts that added `family` (a typographic or legacy family name): their
    /// faces leave the font list and their stored files are deleted. Text set in the family falls
    /// back as for any font that isn't installed. Bundled and system fonts can't be removed.
    pub fn remove_user_font(&self, family: &str) -> Result<Vec<UserFont>, UserFontError> {
        let mut user = self.write_user();
        let ids: Vec<u32> = {
            let faces = self.read_faces();
            faces.iter().filter(|f| f.named(family)).map(|f| f.id).collect()
        };
        let (gone, kept): (Vec<UserFont>, Vec<UserFont>) = std::mem::take(&mut user.fonts)
            .into_iter()
            .partition(|u| u.faces.iter().any(|(f, _)| f.eq_ignore_ascii_case(family)) || u.face_ids.iter().any(|i| ids.contains(i)));
        user.fonts = kept;
        drop(user);
        if gone.is_empty() {
            return Err(UserFontError::NotUserFont(family.to_string()));
        }
        let drop_ids: Vec<u32> = gone.iter().flat_map(|u| u.face_ids.iter().copied()).collect();
        self.faces.write().unwrap_or_else(|e| e.into_inner()).retain(|f| !drop_ids.contains(&f.id));
        for u in &gone {
            if let Some(p) = &u.path
                && let Err(e) = std::fs::remove_file(p)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!("couldn't delete the font file {}: {e}", p.display());
            }
        }
        self.fonts_changed();
        Ok(gone)
    }

    /// Use `dir` as the user font folder: load the fonts stored there (each checked like an added
    /// font; one that fails is logged and skipped) and store fonts added later there. The folder is
    /// made when the first font is stored. Returns the fonts loaded and the files skipped (with
    /// why).
    pub fn load_user_fonts(&self, dir: &Path) -> (Vec<UserFont>, Vec<(String, String)>) {
        self.write_user().dir = Some(dir.to_path_buf());
        let mut loaded = Vec::new();
        let mut skipped = Vec::new();
        let Ok(rd) = std::fs::read_dir(dir) else { return (loaded, skipped) };
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| STORED_EXTS.contains(&e.to_ascii_lowercase().as_str())))
            .collect();
        paths.sort();
        for p in paths {
            let file = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let read = match std::fs::metadata(&p) {
                Ok(m) if m.len() > MAX_FONT_FILE_BYTES as u64 => {
                    Err(UserFontError::TooLarge { bytes: usize::try_from(m.len()).unwrap_or(usize::MAX) })
                }
                Ok(_) => std::fs::read(&p).map_err(|e| UserFontError::Unusable(e.to_string())),
                Err(e) => Err(UserFontError::Unusable(e.to_string())),
            };
            let r = read.and_then(|b| decode_font_file(&b)).and_then(|sfnt| self.add_user_faces(&file, sfnt, Some(p.clone())));
            match r {
                Ok(mut f) => {
                    // Its own file name, so removing it deletes this file.
                    if let Some(u) = self.write_user().fonts.iter_mut().find(|u| u.face_ids == f.face_ids) {
                        u.file.clone_from(&file);
                    }
                    f.file = file;
                    loaded.push(f);
                }
                Err(e) => {
                    log::warn!("skipped the user font {}: {e}", p.display());
                    skipped.push((file, e.to_string()));
                }
            }
        }
        (loaded, skipped)
    }
}

/// `name`, or `name` with `-2`, `-3`… before its extension, the first that `taken` refuses.
fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    (2..10_000).map(|n| format!("{stem}-{n}.{ext}")).find(|n| !taken(n)).unwrap_or_else(|| format!("{stem}-x.{ext}"))
}

/// Write `bytes` to a new file in `dir` named `name` (or a numbered variant when that exists),
/// through a temporary file so a crash never leaves half a font.
fn write_unique(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = unique_name(name, |n| dir.join(n).exists());
    let path = dir.join(&name);
    let tmp = dir.join(format!(".{name}.part"));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const FAMILY: &str = "Userfont Sans";

    /// A bundled Source Sans 3 file renamed `family` (as long as the original name).
    pub(crate) fn renamed(file: &str, family: &str) -> Vec<u8> {
        assert_eq!(family.len(), "Source Sans 3".len());
        let mut data = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts").join(file)).unwrap();
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
        for (from, to) in [(utf16("Source Sans 3"), utf16(family)), (b"Source Sans 3".to_vec(), family.as_bytes().to_vec())] {
            let mut i = 0;
            while let Some(at) = data[i..].windows(from.len()).position(|w| w == from) {
                data[i + at..i + at + to.len()].copy_from_slice(&to);
                i += at + to.len();
            }
        }
        data
    }

    fn db() -> FontDb {
        FontDb::with_font_dirs(vec![])
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wc-userfonts-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The tables of a TrueType/OpenType font: (tag, data), in directory order.
    fn tables(font: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        let n = u16::from_be_bytes([font[4], font[5]]) as usize;
        (0..n)
            .map(|i| {
                let r = &font[12 + i * 16..28 + i * 16];
                let off = u32::from_be_bytes(r[8..12].try_into().unwrap()) as usize;
                let len = u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize;
                (r[..4].try_into().unwrap(), font[off..off + len].to_vec())
            })
            .collect()
    }

    /// `font` as a WOFF 1.0 file with every table stored uncompressed (the format allows it).
    fn woff1(font: &[u8]) -> Vec<u8> {
        let mut t = tables(font);
        t.sort_by_key(|x| x.0);
        let mut out = Vec::new();
        let dir_end = 44 + 20 * t.len();
        let mut body = Vec::new();
        let mut dir = Vec::new();
        let mut sfnt_size = 12 + 16 * t.len();
        for (tag, data) in &t {
            let off = dir_end + body.len();
            dir.extend_from_slice(tag);
            dir.extend_from_slice(&(off as u32).to_be_bytes());
            dir.extend_from_slice(&(data.len() as u32).to_be_bytes());
            dir.extend_from_slice(&(data.len() as u32).to_be_bytes());
            dir.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(data);
            body.resize(body.len().next_multiple_of(4), 0);
            sfnt_size += data.len().next_multiple_of(4);
        }
        out.extend_from_slice(b"wOFF");
        out.extend_from_slice(&font[..4]);
        out.extend_from_slice(&((dir_end + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(t.len() as u16).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&(sfnt_size as u32).to_be_bytes());
        out.extend_from_slice(&[0, 1, 0, 0]); // version 1.0
        out.extend_from_slice(&[0; 20]); // no metadata, no private data
        out.extend(dir);
        out.extend(body);
        out
    }

    /// `data` as a brotli stream of uncompressed meta-blocks (RFC 7932 §9.2).
    fn brotli_stored(data: &[u8]) -> Vec<u8> {
        struct Bits {
            out: Vec<u8>,
            acc: u64,
            n: u32,
        }
        impl Bits {
            fn put(&mut self, v: u64, bits: u32) {
                self.acc |= v << self.n;
                self.n += bits;
                while self.n >= 8 {
                    self.out.push(self.acc as u8);
                    self.acc >>= 8;
                    self.n -= 8;
                }
            }
            fn align(&mut self) {
                if self.n > 0 {
                    self.put(0, 8 - self.n);
                }
            }
        }
        let mut b = Bits { out: Vec::new(), acc: 0, n: 0 };
        b.put(0, 1); // WBITS = 16
        for chunk in data.chunks(1 << 16) {
            b.put(0, 1); // ISLAST = 0
            b.put(0, 2); // MNIBBLES = 4
            b.put(chunk.len() as u64 - 1, 16);
            b.put(1, 1); // ISUNCOMPRESSED
            b.align();
            b.out.extend_from_slice(chunk);
        }
        b.put(1, 1); // ISLAST
        b.put(1, 1); // ISLASTEMPTY
        b.align();
        b.out
    }

    /// WOFF2's UIntBase128.
    fn base128(mut v: u32, out: &mut Vec<u8>) {
        let mut bytes = vec![(v & 0x7f) as u8];
        v >>= 7;
        while v > 0 {
            bytes.push((v & 0x7f) as u8 | 0x80);
            v >>= 7;
        }
        out.extend(bytes.into_iter().rev());
    }

    /// `font` (TrueType) as a WOFF2 file with no table transformed (glyf/loca use the null
    /// transform, version 3) and the table data in stored brotli blocks.
    fn woff2(font: &[u8]) -> Vec<u8> {
        let t = tables(font);
        let mut dir = Vec::new();
        let mut stream = Vec::new();
        for (tag, data) in &t {
            let null = if tag == b"glyf" || tag == b"loca" { 3 << 6 } else { 0 };
            dir.push(63 | null);
            dir.extend_from_slice(tag);
            base128(data.len() as u32, &mut dir);
            stream.extend_from_slice(data);
        }
        let compressed = brotli_stored(&stream);
        let mut out = Vec::new();
        out.extend_from_slice(b"wOF2");
        out.extend_from_slice(&font[..4]);
        let total = (48 + dir.len() + compressed.len()).next_multiple_of(4);
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(t.len() as u16).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        let sfnt: usize = 12 + 16 * t.len() + t.iter().map(|(_, d)| d.len().next_multiple_of(4)).sum::<usize>();
        out.extend_from_slice(&(sfnt as u32).to_be_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, 1, 0, 0]);
        out.extend_from_slice(&[0; 20]);
        out.extend(dir);
        out.extend(compressed);
        out.resize(total, 0);
        out
    }

    #[test]
    fn an_added_font_is_listed_resolved_and_measured() {
        let db = db();
        let gen0 = db.generation();
        assert!(!db.has_family(FAMILY));
        let r = db.install_font("Userfont-Regular.ttf", &renamed("SourceSans3-Regular.ttf", FAMILY)).unwrap();
        assert_eq!(r.font.families(), vec![FAMILY.to_string()]);
        assert_eq!(r.font.file, "Userfont-Regular.ttf");
        assert!(r.font.path.is_none() && r.warning.is_none(), "no folder: kept for the session only");
        assert!(db.generation() > gen0);
        assert!(db.families().iter().any(|f| f == FAMILY));
        let face = db.face(FAMILY, "Regular");
        assert_eq!(face.family, FAMILY);
        // Measured with its own glyphs: the copy has Source Sans 3's metrics.
        let src = db.face("Source Sans 3", "Regular");
        let g = face.glyph_for('W');
        assert!(g != 0);
        assert_eq!(face.advance(g), src.advance(src.glyph_for('W')));
        assert_eq!(db.user_fonts().len(), 1);
    }

    #[test]
    fn an_uploaded_font_replaces_a_loaded_one_of_the_same_family_and_style() {
        let db = db();
        let before = db.face("Source Sans 3", "Regular").id();
        let gen0 = db.generation();
        // Another family's file sent as "Source Sans 3": it takes the bundled face's place.
        let bytes = renamed("SourceSans3-Regular.ttf", FAMILY);
        assert_eq!(db.install_uploaded_font("Source Sans 3", &bytes).unwrap(), 1);
        assert!(db.generation() > gen0);
        let after = db.face("Source Sans 3", "Regular");
        assert_ne!(after.id(), before);
        // The page's name finds it, and so does the file's own.
        assert!(db.has_family("Source Sans 3") && db.has_family(FAMILY));
        assert_eq!(db.face(FAMILY, "Regular").id(), after.id());
        // Names nothing has still draw in the bundled fallback, not in the upload.
        let unknown = db.face("No Such Font", "Regular");
        assert_ne!(unknown.id(), after.id());
        assert_eq!(unknown.id(), before);
        assert!(matches!(db.install_uploaded_font(" ", &bytes), Err(UserFontError::Unusable(_))));
    }

    /// The PPM build bundles NanumGothic; uploading it again must leave it in the font list (a
    /// Korean interface lists it by its Korean name, which sorts after the Latin names).
    #[test]
    fn an_uploaded_font_of_a_bundled_family_stays_in_the_font_list() {
        let db = db();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ppm/fonts-ko/fonts/nanum-gothic/NanumGothic-Regular.ttf");
        let bytes = std::fs::read(path).unwrap();
        // As the PPM build has it: the same family loaded already.
        db.install_uploaded_font("NanumGothic", &bytes).unwrap();
        assert_eq!(db.install_uploaded_font("NanumGothic", &bytes).unwrap(), 1, "a second upload replaces it again");
        assert!(db.families().iter().any(|f| f == "NanumGothic"));
        let ko = db.families_in("ko");
        let at = ko.iter().position(|f| f == "NanumGothic" || f == "나눔고딕").unwrap_or_else(|| panic!("{ko:?}"));
        // A Korean name sorts after every Latin one: below the visible part of the menu.
        if ko[at] == "나눔고딕" {
            assert!(ko[at..].iter().all(|f| !f.is_ascii()), "{ko:?}");
        }
        assert!(db.has_family("NanumGothic") && db.is_loaded("NanumGothic"));
        // The PPM font set also bundles NanumGothic Bold.
        assert_eq!(db.styles("NanumGothic").first().map(String::as_str), Some("Regular"));
    }

    /// With the PPM font set (`CRAFT_FONTS_DIR=ppm/fonts-ko`, as `ppm/build-web.sh` sets it) NanumGothic
    /// is a bundled face and is listed; uploading it replaces that face and it stays listed. Does
    /// nothing in a build without the font set.
    #[test]
    fn the_ppm_font_set_lists_nanum_gothic_before_and_after_an_upload() {
        let db = db();
        let Some(nanum) = crate::CRAFT_FONTS.iter().find(|f| f.family == "NanumGothic") else {
            eprintln!("skipped: CRAFT_FONTS_DIR was not set at build time");
            return;
        };
        assert!(db.families().iter().any(|f| f == "NanumGothic"), "bundled, so listed");
        let before = db.face("NanumGothic", "Regular").id();
        assert_eq!(db.install_uploaded_font("NanumGothic", nanum.bytes).unwrap(), 1);
        assert_ne!(db.face("NanumGothic", "Regular").id(), before, "the upload replaced the bundled face");
        assert!(db.families().iter().any(|f| f == "NanumGothic"));
        // A Korean interface lists it by its Korean name, after every Latin name (with the other
        // Korean names of the set).
        let ko = db.families_in("ko");
        let at = ko.iter().position(|f| f == "나눔고딕").unwrap_or_else(|| panic!("{ko:?}"));
        assert!(ko[at..].iter().all(|f| !f.is_ascii()), "{ko:?}");
    }

    /// The PPM font set's file for `family`'s `style` ("Regular", "Bold").
    #[cfg(feature = "ppm-host")]
    fn ppm_font(family: &str, style: &str) -> &'static [u8] {
        let named = |f: &&crate::CraftFont| f.family == family && enumerate_faces(f.bytes).iter().any(|x| x.style == style);
        crate::CRAFT_FONTS.iter().find(named).unwrap_or_else(|| panic!("the font set has no {family} {style}")).bytes
    }

    /// `font` mapping only the characters `keep`: a file that lacks the rest.
    #[cfg(feature = "ppm-host")]
    fn only(font: &[u8], keep: &str) -> Vec<u8> {
        let face = make_face(FontBytes::Owned(Arc::new(font.to_vec())), 0, "x".into(), "Regular".into(), "x".into(), vec![]).unwrap();
        let mut chars: Vec<char> = keep.chars().collect();
        chars.sort_unstable();
        // cmap: one Windows full-Unicode subtable, format 12, one group a character.
        let mut cmap: Vec<u8> = [0u16, 1, 3, 10, 0, 12, 12, 0].iter().flat_map(|v| v.to_be_bytes()).collect();
        for v in [16 + 12 * chars.len() as u32, 0, chars.len() as u32] {
            cmap.extend_from_slice(&v.to_be_bytes());
        }
        for c in chars {
            let gid = face.glyph_for(c);
            assert_ne!(gid, 0, "{c}");
            for v in [c as u32, c as u32, gid] {
                cmap.extend_from_slice(&v.to_be_bytes());
            }
        }
        let t: Vec<_> = tables(font).into_iter().map(|(tag, data)| if &tag == b"cmap" { (tag, cmap.clone()) } else { (tag, data) }).collect();
        super::super::mini_font(&t)
    }

    /// `font` saying it has `weight` (OS/2 usWeightClass), whatever its style is called.
    #[cfg(feature = "ppm-host")]
    fn weighing(font: &[u8], weight: u16) -> Vec<u8> {
        let with = |mut data: Vec<u8>| {
            data[4..6].copy_from_slice(&weight.to_be_bytes());
            data
        };
        let t: Vec<_> = tables(font).into_iter().map(|(tag, data)| if &tag == b"OS/2" { (tag, with(data)) } else { (tag, data) }).collect();
        super::super::mini_font(&t)
    }

    /// Which face draws each of `text`'s characters in `family`, as the layout picks them: the
    /// family's own face, then one face for all it lacks, then a face for each.
    #[cfg(feature = "ppm-host")]
    fn drawn(db: &FontDb, family: &str, bold: bool, text: &str) -> Vec<String> {
        let label = |f: &crate::FontFace| {
            let from = if matches!(f.bytes, FontBytes::Static(_)) { "" } else { "upload " };
            format!("{from}{} {}", f.family, f.style)
        };
        let main = db.face(family, if bold { "Bold" } else { "Regular" });
        let lacks: Vec<char> = text.chars().filter(|c| !main.covers(*c)).collect();
        let run = db.fallback_for_run(&lacks, main.id(), bold, false);
        text.chars()
            .map(|c| {
                if main.covers(c) {
                    return label(&main);
                }
                run.clone().or_else(|| db.fallback_styled(c, main.id(), bold, false)).map_or("none".into(), |f| label(&f))
            })
            .collect()
    }

    /// An upload in a bundled Korean font's name takes that font's place: it draws the Korean of
    /// text whose own font has none, as the bundled one did, and what it lacks is drawn by the
    /// bundled one, not by the next Korean font (a serif). Looking before the upload changes nothing.
    #[cfg(feature = "ppm-host")]
    #[test]
    fn an_uploaded_korean_font_takes_the_bundled_ones_place() {
        if crate::CRAFT_FONTS.is_empty() {
            eprintln!("skipped: CRAFT_FONTS_DIR was not set at build time");
            return;
        }
        // Another design than NanumGothic, so a mix-up can't pass.
        let (full, coding) = (ppm_font("Black Han Sans", "Regular"), ppm_font("NanumGothicCoding", "Bold"));
        let part = only(full, "가A");
        let part_bold = only(coding, "가A");
        // Files whose weight isn't the bundled face's: nearer to and farther from regular.
        let (light, medium, black) = (weighing(full, 300), weighing(full, 500), weighing(coding, 900));
        let part_medium = weighing(&part, 500);
        let g = "NanumGothic";
        let cases: Vec<(&str, Vec<(&str, &[u8])>)> = vec![
            ("none", vec![]),
            ("other name", vec![("Admin Font", full)]),
            ("Regular", vec![(g, full)]),
            ("Regular+Bold", vec![(g, full), (g, coding)]),
            ("the same file", vec![(g, ppm_font(g, "Regular"))]),
            ("Korean name", vec![("나눔고딕", ppm_font(g, "Regular"))]),
            ("part, Regular", vec![(g, &part)]),
            ("part, Regular+Bold", vec![(g, &part), (g, &part_bold)]),
            ("part, then Regular", vec![(g, &part), (g, full)]),
            ("Regular, then part", vec![(g, full), (g, &part)]),
            ("Regular of 300", vec![(g, &light)]),
            ("Regular of 500", vec![(g, &medium)]),
            ("Regular of 500+Bold of 900", vec![(g, &medium), (g, &black)]),
            ("part, Regular of 500", vec![(g, &part_medium)]),
            ("Regular of 500, then Regular", vec![(g, &medium), (g, full)]),
        ];
        let mut table = Vec::new();
        for (case, uploads) in &cases {
            for asked_before in [false, true] {
                for family in [g, "Carlito"] {
                    for bold in [false, true] {
                        let db = db();
                        db.set_system_fallback(false);
                        if asked_before {
                            drawn(&db, family, bold, "가");
                            drawn(&db, family, bold, "가나");
                        }
                        for (name, bytes) in uploads {
                            assert_eq!(db.install_uploaded_font(name, bytes).unwrap(), 1);
                        }
                        let one = drawn(&db, family, bold, "가").join("");
                        let two = drawn(&db, family, bold, "가나").join(" / ");
                        eprintln!("| {case} | {asked_before} | {family} | {bold} | {one} | {two} |");
                        table.push(((*case, asked_before, family, bold), one, two));
                    }
                }
            }
        }
        let (r, b, ur, ub) = ("NanumGothic Regular", "NanumGothic Bold", "upload NanumGothic Regular", "upload NanumGothic Bold");
        let mut wrong = Vec::new();
        for ((case, before, family, bold), one, two) in table {
            let own = family == g;
            // (the face of 가, of 나 beside it)
            let (first, second) = match (case, bold) {
                ("none" | "other name" | "Korean name", false) => (r, r),
                ("none" | "other name" | "Korean name", true) => (b, b),
                // The bundled Bold stays: only Regular was uploaded.
                (_, true) if !case.contains("Bold") => (b, b),
                ("part, Regular" | "Regular, then part" | "part, Regular+Bold" | "part, Regular of 500", false) => (ur, r),
                ("part, Regular+Bold", true) => (ub, b),
                (_, false) => (ur, ur),
                (_, true) => (ub, ub),
            };
            // A font without Korean borrows one face for the whole run, so the one that has it all.
            let pair = if own { format!("{first} / {second}") } else { format!("{second} / {second}") };
            if one != first || two != pair {
                wrong.push(format!("{case}, asked before: {before}, {family}, bold: {bold}: {one}; {two} (want {first}; {pair})"));
            }
        }
        assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn the_bundled_baseline_is_never_replaced() {
        let db = db();
        let before = db.face("Source Sans 3", "Regular").id();
        let bytes = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts/SourceSans3-Regular.ttf")).unwrap();
        assert!(matches!(db.install_font("x.ttf", &bytes), Err(UserFontError::AlreadyAvailable(_))));
        assert_eq!(db.face("Source Sans 3", "Regular").id(), before);
        assert!(db.user_fonts().is_empty());
        assert!(matches!(db.remove_user_font("Source Sans 3"), Err(UserFontError::NotUserFont(_))));
        assert!(db.has_family("Source Sans 3"));
    }

    #[test]
    fn junk_is_rejected_without_adding_anything() {
        let db = db();
        let n = db.families().len();
        let regular = renamed("SourceSans3-Regular.ttf", FAMILY);
        let mut cases: Vec<Vec<u8>> = vec![
            vec![],
            b"not a font at all".to_vec(),
            b"\0\x01\0\0".to_vec(),
            b"\0\x01\0\0\xff\xff\0\0\0\0\0\0".to_vec(),
            b"ttcf\0\x01\0\0\xff\xff\xff\xff".to_vec(),
            b"OTTO\0\x01".to_vec(),
            b"wOFF\0\x01\0\0\0\0\0\x08".to_vec(),
            b"wOF2\0\x01\0\0\xff\xff\xff\xff\0\x05".to_vec(),
            regular[..regular.len() / 3].to_vec(),
        ];
        // Damaged web fonts: every prefix, and flipped bytes through the headers and directory.
        for packed in [woff1(&regular), woff2(&regular)] {
            for cut in [8, 20, 44, 47, 48, 60, 100, 300, packed.len() / 2, packed.len() - 1] {
                cases.push(packed[..cut.min(packed.len())].to_vec());
            }
            for at in 4..200 {
                let mut b = packed.clone();
                b[at] ^= 0xA5;
                cases.push(b);
            }
        }
        for (i, c) in cases.iter().enumerate() {
            let r = db.install_font("junk.ttf", c);
            // A flipped byte inside a table can leave a usable font; the cut-off files can't.
            assert!(i >= 9 || r.is_err(), "case {i}");
        }
        assert_eq!(db.families().len(), n + db.user_fonts().iter().map(|u| u.families().len()).sum::<usize>());
        let mut big = regular.clone();
        big.resize(MAX_FONT_FILE_BYTES + 1, 0);
        assert!(matches!(db.install_font("big.ttf", &big), Err(UserFontError::TooLarge { .. })));
    }

    #[test]
    fn woff_and_woff2_are_unwrapped() {
        let regular = renamed("SourceSans3-Regular.ttf", FAMILY);
        for (name, packed) in [("a.woff", woff1(&regular)), ("a.woff2", woff2(&regular))] {
            assert!(is_font_file_name(name));
            let db = db();
            let r = db.install_font(name, &packed).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(r.font.file, "a.ttf", "stored unwrapped");
            let face = db.face(FAMILY, "Regular");
            assert_eq!(face.family, FAMILY);
            assert!(face.glyph_for('g') != 0);
        }
    }

    #[test]
    fn user_fonts_are_stored_loaded_and_removed() {
        let dir = temp_dir("store");
        let db = db();
        let (loaded, skipped) = db.load_user_fonts(&dir);
        assert!(loaded.is_empty() && skipped.is_empty(), "a missing folder is empty");
        let r = db.install_font("../../evil/Userfont Bold?.woff2", &woff2(&renamed("SourceSans3-Bold.ttf", FAMILY))).unwrap();
        assert!(r.warning.is_none());
        let path = r.font.path.clone().unwrap();
        assert_eq!(path.parent(), Some(dir.as_path()), "a file name can't leave the folder");
        assert_eq!(r.font.file, "Userfont Bold_.ttf");
        assert!(path.exists());
        db.install_font("Userfont-Regular.ttf", &renamed("SourceSans3-Regular.ttf", FAMILY)).unwrap();
        // A damaged file in the folder is skipped, never fatal.
        std::fs::write(dir.join("damaged.ttf"), b"ttcf\0\x01\0\0\xff\xff\xff\xff").unwrap();
        std::fs::write(dir.join("notes.txt"), b"hello").unwrap();

        // The next start loads both from the folder.
        let next = super::super::FontDb::with_font_dirs(vec![]);
        let (loaded, skipped) = next.load_user_fonts(&dir);
        assert_eq!(loaded.len(), 2, "{skipped:?}");
        assert_eq!(skipped.len(), 1);
        assert_eq!(next.styles(FAMILY), vec!["Regular".to_string(), "Bold".to_string()]);
        assert_eq!(next.face(FAMILY, "Bold").style, "Bold");

        // Removing the family deletes both files; text in it falls back.
        let gone = next.remove_user_font(FAMILY).unwrap();
        assert_eq!(gone.len(), 2);
        assert!(!next.has_family(FAMILY));
        assert_eq!(next.face(FAMILY, "Regular").family, super::super::FALLBACK_FAMILY);
        assert!(!path.exists());
        assert!(next.user_fonts().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stored_names_are_safe_and_unique() {
        let ttf = renamed("SourceSans3-Regular.ttf", FAMILY);
        assert_eq!(stored_name("C:\\x\\..\\a.b.TTF", &ttf), "a_b.ttf");
        assert_eq!(stored_name("", &ttf), "font.ttf");
        assert_eq!(stored_name("-rf.otf", b"OTTO"), "font-rf.otf");
        assert_eq!(unique_name("a.ttf", |n| n == "a.ttf" || n == "a-2.ttf"), "a-3.ttf");
    }
}
