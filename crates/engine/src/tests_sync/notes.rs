//! Footnotes and headers deleted and taken back while others write in them, some reopening from the
//! snapshot on the way: all end with the same document and the same state.

use super::*;

/// One random step: footnotes made and deleted (backspace over the mark), headers and footers made,
/// written in and removed, page setup changed, among typing, undo and redo.
fn random_note_command(r: &mut Rng, s: &mut Session) {
    let text = |r: &mut Rng| WORDS[r.below(WORDS.len())].to_string();
    let (id, params): (&str, Value) = match r.below(19) {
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
        14 => ("layout.margins", json!({"preset": (["normal", "narrow", "wide"][r.below(3)])})),
        15 => ("layout.orientation", json!({"value": (["portrait", "landscape"][r.below(2)])})),
        16 => ("layout.columns", json!({"count": 1 + r.below(3), "apply": "document"})),
        _ => ("edit.redo", json!({})),
    };
    let res = s.run(id, &params);
    if std::env::var("DBG").is_ok() {
        eprintln!("  {id} {params} -> {}", if res.is_ok() { "ok" } else { "err" });
    }
}

/// Every site ends with the same parts, last section (where headers and footers are hooked up) and
/// state as the first. Seed 0 left the last section different before it was in the state.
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
                assert_eq!(s.doc.last_section, ss[0].doc.last_section, "{what}: last section differs");
            }
        }
    }
    assert!(only.is_some() || parts > seeds as usize, "the run made hardly any notes or headers: {parts}");
}

/// A room whose state has no `ls:` registers (started by 0.15): the last section stays as the file has
/// it, and a change to it goes out as just the fields that changed and reaches the other.
#[test]
fn a_last_section_change_reaches_the_other_from_a_015_state() {
    let init = start();
    let (mut a, mut b) = (site(&init, 1), site(&init, 2));
    for s in [&mut a, &mut b] {
        let sy = s.sync.as_mut().unwrap();
        let st = sy.confirmed_state().clone();
        let mut old = st.clone();
        old.reg.0.retain(|k, _| !k.starts_with("ls:"));
        assert_ne!(old.reg, st.reg, "a 0.16 state has the last section");
        let mut d = s.doc.clone();
        sync_document(&old, &mut d).unwrap();
        assert_eq!(d.last_section, s.doc.last_section, "without ls: the document's own last section stays");
    }
    a.run("layout.orientation", &json!({"value": "landscape"})).unwrap();
    let ops = a.sync.as_mut().unwrap().next_send().unwrap().ops;
    assert!(ops.iter().all(|op| matches!(op, WordOp::Reg(r) if r.key.starts_with("ls:"))), "{ops:?}");
    b.sync_receive(&Entry { rev: 1, base: 0, own: false, ops: ops.clone() }).unwrap();
    a.sync_receive(&Entry { rev: 1, base: 0, own: true, ops }).unwrap();
    assert!(b.doc.last_section.landscape);
    assert_eq!(a.doc.last_section, b.doc.last_section);
}
