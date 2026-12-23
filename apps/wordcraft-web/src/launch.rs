//! Whether the page starts WordCraft, decided from build and page facts only (testable natively).
//!
//! The PPM build (`ppm/build-web.sh`, feature `ppm-host`) is always host mode: it runs only inside
//! the PPM page that frames it (a same-origin parent with `?host=parent`), which owns the files.
//! Opened on its own it shows [`need_host`] and starts nothing: no document, no pickers.
//! The upstream build (no feature) is unchanged.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use wordcraft_ui_egui::i18n::{self, Lang};

/// Whether this build is the PPM one. A compile-time value: no URL flag or stored setting turns it off.
pub const HOST_BUILD: bool = cfg!(feature = "ppm-host");

/// A string only the PPM build contains (`ppm/build-web.sh` looks for it in the wasm), logged once at start.
#[cfg(feature = "ppm-host")]
pub const HOST_MARKER: &str = "wordcraft-ppm-host-build";

/// The language of what the page says when the app isn't there to say it: the page's `?lang=` with
/// `?host=parent` (as [`crate::prefs::restore`] reads it), otherwise Korean, as before.
pub fn page_language(host_param: Option<&str>, lang: Option<&str>) -> Lang {
    Lang::from_code(i18n::host_language(lang.filter(|_| host_param == Some("parent")))).unwrap_or(Lang::EN)
}

/// What the page shows when the PPM build is opened without PPM.
pub fn need_host(language: Lang) -> &'static str {
    i18n::tr(language, "Open this from PPM")
}

/// Shown in place of the app when the PPM build can't start; `error` stays as the browser gives it.
pub fn start_failed(language: Lang, error: &str) -> String {
    let failed = i18n::fmt(i18n::tr(language, "WordCraft failed to start: {error}"), &[("error", error)]);
    format!("<p>{failed}</p><p>{}</p>", i18n::tr(language, "A browser with WebGPU or WebGL2 is required."))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// Start the editor; `host` says it is locked to its parent page.
    Start { host: bool },
    /// Show [`need_host`] only.
    NeedHost,
}

/// `bridge`: the page is framed by a same-origin parent that asked for `?host=parent`.
pub fn decide(host_build: bool, bridge: bool) -> Launch {
    match (host_build, bridge) {
        (true, false) => Launch::NeedHost,
        (true, true) => Launch::Start { host: true },
        (false, _) => Launch::Start { host: false },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ppm_build_without_a_parent_opens_nothing() {
        assert_eq!(decide(true, false), Launch::NeedHost);
    }

    #[test]
    fn the_ppm_build_with_a_parent_starts_locked() {
        assert_eq!(decide(true, true), Launch::Start { host: true });
    }

    /// The start page says it is loading before the program is here, so it has its own copy of the text.
    #[test]
    fn the_start_page_waits_in_the_catalogs_words() {
        let page = include_str!("../index.html");
        assert!(page.contains("<div id=\"wordcraft_loading\">Loading WordCraft&hellip;</div>"));
        assert!(page.contains("getElementById(\"wordcraft_loading\")"));
        for code in ["ko", "ja"] {
            let text = i18n::tr(Lang::from_code(code).unwrap(), "Loading WordCraft…");
            assert!(text != "Loading WordCraft…" && page.contains(&format!("{code}: \"{text}\"")), "{code}: {text}");
        }
    }

    #[test]
    fn the_page_speaks_the_language_asked_for() {
        let parent = |lang| page_language(Some("parent"), lang);
        assert_eq!(need_host(parent(None)), "PPM에서 열어 주세요");
        assert_eq!(need_host(parent(Some("fr"))), "PPM에서 열어 주세요");
        assert_eq!(need_host(parent(Some("ja-JP"))), "PPM から開いてください");
        assert_eq!(need_host(parent(Some("en_US"))), "Open this from PPM");
        assert_eq!(page_language(None, Some("ja")).code(), "ko", "`lang` is read only with `host=parent`");
        assert_eq!(
            start_failed(parent(Some("en")), "x {error}"),
            "<p>WordCraft failed to start: x {error}</p><p>A browser with WebGPU or WebGL2 is required.</p>"
        );
        for lang in [None, Some("ja")] {
            let text = start_failed(parent(lang), "JsValue(x)");
            assert!(text.contains("JsValue(x)") && !text.contains("failed") && !text.contains("required"), "{text}");
        }
    }

    /// The upstream build behaves as before, framed or not: it is never locked.
    #[test]
    fn the_upstream_build_is_unchanged() {
        assert_eq!(decide(false, false), Launch::Start { host: false });
        assert_eq!(decide(false, true), Launch::Start { host: false });
    }
}
