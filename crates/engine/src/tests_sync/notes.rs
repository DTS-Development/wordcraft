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

/// A last section from a remote edit that no file can hold (thousands of columns, a negative margin, a size
/// that is not finite) is put in the range the file reader gives, the same on both; a field of the wrong type
/// keeps the document's value instead of stopping the sync.
#[test]
fn a_remote_last_section_out_of_range_is_put_in_range() {
    let init = start();
    let (mut a, mut b) = (site(&init, 1), site(&init, 2));
    let page_h = a.doc.last_section.page_h;
    let ops: Vec<WordOp> = [
        ("ls:columns", json!({"count": 4_000_000_000u64, "space": -3.0, "widths": vec![[100.0, 1e39]; 1000]})),
        ("ls:marginTop", json!(-50.0)),
        ("ls:pageW", json!(1e39)),
        ("ls:pageH", json!("x")),
    ]
    .into_iter()
    .map(|(k, v)| serde_json::from_value(json!({"t": "reg", "key": k, "v": v})).unwrap())
    .collect();
    for s in [&mut a, &mut b] {
        s.sync_receive(&Entry { rev: 1, base: 0, own: false, ops: ops.clone() }).unwrap();
    }
    assert_eq!(a.doc.last_section, b.doc.last_section);
    let l = &a.doc.last_section;
    assert_eq!((l.columns.count, l.columns.widths.len(), l.columns.space), (45, 45, 0.0));
    assert!(l.columns.widths.iter().all(|(w, sp)| *w == 100.0 && *sp == 0.0));
    assert_eq!(l.margin_top, 50.0);
    assert_eq!(l.page_w, wordcraft_doc::section::SectionProps::default().page_w);
    assert_eq!(l.page_h, page_h, "the field that does not read keeps the document's value");
}

/// Many last-section keys no section field has, with one field that does not read: only the known fields are
/// looked at (time grows with the number of keys, not its square), the junk changes nothing, and both agree.
#[test]
fn many_unknown_last_section_keys_are_passed_over() {
    let init = start();
    let (mut a, mut b) = (site(&init, 1), site(&init, 2));
    let page_h = a.doc.last_section.page_h;
    let time = |n: usize, s: &mut Session, rev: u64| {
        let mut ops: Vec<WordOp> = (0..n).map(|i| serde_json::from_value(json!({"t": "reg", "key": format!("ls:junk{i}"), "v": 0})).unwrap()).collect();
        ops.push(serde_json::from_value(json!({"t": "reg", "key": "ls:pageH", "v": "x"})).unwrap());
        ops.push(serde_json::from_value(json!({"t": "reg", "key": "ls:landscape", "v": true})).unwrap());
        let t = std::time::Instant::now();
        s.sync_receive(&Entry { rev, base: rev - 1, own: false, ops }).unwrap();
        t.elapsed()
    };
    let small = time(10_000, &mut a, 1);
    let large = time(100_000, &mut b, 1);
    eprintln!("10k keys {small:?}, 100k keys {large:?}");
    // Squared, ten times the keys would take a hundred times as long; allow for noise well below that.
    assert!(large < small * 40 + std::time::Duration::from_secs(2), "10k {small:?}, 100k {large:?}");
    for s in [&a, &b] {
        assert_eq!(s.doc.last_section.page_h, page_h, "the field that does not read keeps the document's value");
        assert!(s.doc.last_section.landscape);
    }
}

/// A middle section's settings arriving with one field that does not read: that field takes its default, the
/// rest are kept, nobody's sync breaks.
#[test]
fn a_remote_middle_section_with_a_bad_field_still_reads() {
    let init = start();
    let (mut a, mut b) = (site(&init, 1), site(&init, 2));
    let section = json!({"pageW": "x", "landscape": true, "columns": {"count": 900}, "junk": 1});
    let op: WordOp =
        serde_json::from_value(json!({"t": "text", "key": "body", "d": [{"insert": "a"}, {"insert": {"p": 1}, "attributes": {"$section": section}}]})).unwrap();
    for s in [&mut a, &mut b] {
        s.sync_receive(&Entry { rev: 1, base: 0, own: false, ops: vec![op.clone()] }).unwrap();
    }
    let sec = |s: &Session| s.doc.body.iter().find_map(|b| match &**b {
        wordcraft_doc::Block::Para(p) => p.section.clone(),
        _ => None,
    });
    let (sa, sb) = (sec(&a).expect("the section arrived"), sec(&b).unwrap());
    assert_eq!(sa, sb);
    let d = wordcraft_doc::section::SectionProps::default();
    assert_eq!((sa.page_w, sa.landscape, sa.columns.count), (d.page_w, true, 45));
}

/// A section read from a file is already in range: putting it in range changes nothing.
#[test]
fn a_section_read_from_a_file_is_left_as_it_is() {
    let mut s = Session::new(Document::new());
    for (id, v) in [
        ("layout.columns", json!({"count": 3, "apply": "document"})),
        ("layout.orientation", json!({"value": "landscape"})),
        ("layout.margins", json!({"preset": "wide"})),
    ] {
        s.run(id, &v).unwrap_or_else(|e| panic!("{id}: {e:?}"));
    }
    let mut d = s.doc.clone();
    let l = &mut d.last_section;
    l.columns.widths = vec![(100.0, 10.0), (200.0, 0.0)];
    l.columns.count = 2;
    l.line_numbers = Some(wordcraft_doc::section::LineNumbering { count_by: 5, start: 3, distance: 12.0, ..Default::default() });
    l.doc_grid = Some(wordcraft_doc::section::DocGrid { line_pitch: 20.0, char_space: 100, ..Default::default() });
    l.footnote_pr.num_start = Some(4);
    l.page_num_start = Some(7);
    let back = wordcraft_docx::read(&wordcraft_docx::write(&d).unwrap()).unwrap();
    let mut sane = back.last_section.clone();
    sane.sanitize();
    assert_eq!(sane, back.last_section);
    assert_eq!(back.last_section.columns.widths.len(), 2, "the file held the settings: {:?}", back.last_section);
}
