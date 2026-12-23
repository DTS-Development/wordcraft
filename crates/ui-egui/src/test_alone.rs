//! Tests that add fonts to the process-wide font database, or whose result depends on all of its
//! fonts, each run in a process of their own.

const ALONE: &str = "WORDCRAFT_TEST_ALONE";

/// True in the process made for the test `name` (its path with the crate); installed fonts are off
/// there, as on the web. Elsewhere this runs that process, fails if the test does, and returns false.
pub(crate) fn alone(name: &str) -> bool {
    if std::env::var_os(ALONE).is_some() {
        wordcraft_fonts::FontDb::global().set_system_fallback(false);
        return true;
    }
    let name = name.split_once("::").map_or(name, |(_, path)| path);
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", name, "--nocapture"]).env(ALONE, "1").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && text.contains("1 passed"), "{name}:\n{text}");
    false
}
