//! Tests that add fonts to the process-wide font database, or whose result depends on all of its
//! fonts, each run in a process of their own.

const ALONE: &str = "WORDCRAFT_TEST_ALONE";

/// Keeps a process from reading the folders of `wordcraft_fonts::system_font_dirs`.
#[cfg(target_os = "macos")]
const NO_INSTALLED_FONTS: &str = r#"(version 1)(allow default)(deny file-read* (subpath "/System/Library/Fonts") (subpath "/Library/Fonts") (subpath (string-append (param "HOME") "/Library/Fonts")) (regex #"^/System/Library/Assets"))"#;

/// True in the process made for the test `name` (its path with the crate). Installed fonts don't
/// stand in for missing characters there, and on macOS aren't found by name either, as on the web.
/// Elsewhere this runs that process, fails if the test does, and returns false.
pub(crate) fn alone(name: &str) -> bool {
    if std::env::var_os(ALONE).is_some() {
        let db = wordcraft_fonts::FontDb::global();
        db.set_system_fallback(false);
        #[cfg(target_os = "macos")]
        assert_eq!(db.load_system_fonts(), 0, "installed fonts are readable");
        return true;
    }
    let name = name.split_once("::").map_or(name, |(_, path)| path);
    let exe = std::env::current_exe().unwrap();
    #[cfg(not(target_os = "macos"))]
    let mut command = std::process::Command::new(exe);
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
        c.arg("-D").arg(format!("HOME={}", std::env::var("HOME").unwrap())).args(["-p", NO_INSTALLED_FONTS]).arg(exe);
        c
    };
    let out = command.args(["--exact", name, "--nocapture"]).env(ALONE, "1").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && text.contains("1 passed"), "{name}:\n{text}");
    false
}
