//! Footnotes and headers deleted and taken back while others write in them, some reopening from the
//! snapshot on the way: all end with the same parts and the same state.

use super::*;

/// One random step: footnotes made and deleted (backspace over the mark), headers and footers made,
/// written in and removed, among typing, undo and redo.
fn random_note_command(r: &mut Rng, s: &mut Session) {
    let text = |r: &mut Rng| WORDS[r.below(WORDS.len())].to_string();
    let (id, params): (&str, Value) = match r.below(16) {
        0 | 1 => ("text.insert", json!({"text": text(r)})),
        2 => (["caret.docStart", "caret.docEnd", "caret.left", "caret.right"][r.below(4)], json!({})),
        3 | 4 => ("text.backspace", json!({})),
        5 | 6 => ("references.footnote", json!({"text": text(r)})),
        7 => ("insert.header", json!({"text": text(r)})),
        8 => ("insert.footer", json!({"text": text(r)})),
        9 => ("insert.closeHeader", json!({})),
        10 => ("insert.removeHeader", json!({})),
        11 => ("insert.removeFooter", json!({})),
        12 | 13 => ("edit.undo", json!({})),
        _ => ("edit.redo", json!({})),
    };
    let res = s.run(id, &params);
    if std::env::var("DBG").is_ok() {
        eprintln!("  {id} {params} -> {}", if res.is_ok() { "ok" } else { "err" });
    }
}

/// Every site ends with the same parts and state as the first. (The document's last section, where a
/// header or footer is hooked up, is not in the state yet: not compared here.)
#[test]
fn random_note_commands_converge() {
    let only: Option<u64> = std::env::var("SEED").ok().and_then(|v| v.parse().ok());
    let seeds: u64 = std::env::var("SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let mut parts = 0;
    for seed in 0..seeds {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        for sites in 2..=3 {
            let ss = run_with(seed, sites, 40, random_note_command, true);
            parts += ss[0].doc.parts.len();
            let st0 = ss[0].sync.as_ref().unwrap().local_state();
            for (i, s) in ss.iter().enumerate().skip(1) {
                let what = format!("seed {seed} sites {sites} site {i}");
                let st = s.sync.as_ref().unwrap().local_state();
                assert_eq!(st.reg, st0.reg, "{what}: registers differ");
                let texts = |st: &wordcraft_collab::WordDoc| st.text.0.iter().filter(|(_, d)| !d.is_empty()).map(|(k, d)| (k.clone(), d.clone())).collect::<Vec<_>>();
                assert_eq!(texts(st), texts(st0), "{what}: texts differ");
                assert_eq!(s.doc.parts, ss[0].doc.parts, "{what}: parts differ");
            }
        }
    }
    assert!(only.is_some() || parts > seeds as usize, "the run made hardly any notes or headers: {parts}");
}
