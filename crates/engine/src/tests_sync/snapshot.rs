//! The host's snapshot path: the confirmed document saved as a file with its `meta`, opened by
//! someone joining later, sync started from it. The joiner must hold the same state as the room,
//! ids included, or the edits that come after do not land on it.

use super::*;

/// Someone joining at `rev` from the stored snapshot, as the host starts them.
fn join(bytes: &[u8], meta: &Value, rev: u64, lease: u64) -> Session {
    let doc = crate::io::open_bytes("room.docx", bytes).unwrap();
    let mut s = Session::new(doc);
    s.restore_snapshot_meta(meta);
    let ids: Option<Vec<u64>> = meta.get("ids").and_then(|v| serde_json::from_value(v.clone()).ok());
    match ids {
        Some(t) => s.enable_sync_with_ids(rev, 0, &t).unwrap(),
        None => s.enable_sync(rev, 0).unwrap(),
    }
    if let Some(h) = meta.get("hidden") {
        s.add_sync_hidden(h).unwrap();
    }
    s.sync.as_mut().unwrap().ids.add_lease(lease * 1_000_000, 1_000_000);
    s
}

/// The keys whose values differ between two states.
fn state_diff(a: &wordcraft_collab::WordDoc, b: &wordcraft_collab::WordDoc) -> Vec<String> {
    let mut out = Vec::new();
    let text = |d: &wordcraft_collab::WordDoc| -> std::collections::BTreeMap<String, String> {
        d.text.0.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.clone(), serde_json::to_string(v).unwrap())).collect()
    };
    let (ta, tb) = (text(a), text(b));
    for k in ta.keys().chain(tb.keys()).collect::<std::collections::BTreeSet<_>>() {
        if ta.get(k) != tb.get(k) {
            out.push(format!("text {k}: {:?} / {:?}", ta.get(k), tb.get(k)));
        }
    }
    for k in a.reg.0.keys().chain(b.reg.0.keys()).collect::<std::collections::BTreeSet<_>>() {
        if a.reg.0.get(k) != b.reg.0.get(k) {
            out.push(format!("reg {k}: {:?} / {:?}", a.reg.0.get(k), b.reg.0.get(k)));
        }
    }
    let seqs = |d: &wordcraft_collab::WordDoc| -> std::collections::BTreeMap<String, Vec<u64>> {
        d.seqs.keys().map(|k| (k.clone(), d.seq_ids(k))).filter(|(_, v)| !v.is_empty()).collect()
    };
    let (sa, sb) = (seqs(a), seqs(b));
    for k in sa.keys().chain(sb.keys()).collect::<std::collections::BTreeSet<_>>() {
        if sa.get(k) != sb.get(k) {
            out.push(format!("seq {k}: {:?} / {:?}", sa.get(k), sb.get(k)));
        }
    }
    out
}

/// A room whose document has every kind of part (header, footer, footnote, endnote, text box,
/// comment with a reply), a table and a tracked change, made by `a` and seen by `b`.
fn room() -> (Session, Session, u64) {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    let run = |s: &mut Session, id: &str, v: Value| {
        s.run(id, &v).unwrap_or_else(|e| panic!("{id}: {e:?}"));
    };
    run(&mut a, "insert.header", json!({"text": "head"}));
    run(&mut a, "insert.closeHeader", json!({}));
    run(&mut a, "insert.footer", json!({"text": "foot"}));
    run(&mut a, "insert.closeHeader", json!({}));
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "caret.right", json!({}));
    run(&mut a, "references.footnote", json!({}));
    run(&mut a, "text.insert", json!({"text": "fn"}));
    run(&mut a, "caret.docEnd", json!({}));
    let mut rev = 0;
    exchange_all(&mut [&mut a, &mut b], &mut rev);
    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "references.endnote", json!({}));
    run(&mut b, "text.insert", json!({"text": "en"}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "insert.textBox", json!({"text": "box"}));
    // Out of the text box, back in the body. (A comment anchored inside a text box does not survive
    // the docx round trip; that is a gap of the file format code, not of the ids.)
    b.sel = Selection::caret(b.doc.start_of(wordcraft_doc::StoryRef::Body));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "insert.table", json!({"rows": 2, "cols": 2}));
    run(&mut b, "caret.docStart", json!({}));
    let id = b.run("review.newComment", &json!({"text": "c"})).unwrap()["id"].as_u64().unwrap();
    run(&mut b, "review.reply", json!({"id": id, "text": "r"}));
    run(&mut b, "review.trackChanges", json!({"value": true}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "text.insert", json!({"text": "tracked"}));
    exchange_all(&mut [&mut a, &mut b], &mut rev);
    (a, b, rev)
}

/// Joining from the stored file: the same state as the room (part ids, comments and all), and the
/// edits after that land on the joiner the same as on everyone.
#[test]
fn one_who_joins_from_the_stored_file_has_the_rooms_ids() {
    let (mut a, mut b, mut rev) = room();
    assert!(a.doc.parts.len() >= 6, "the room has every kind of part: {:?}", a.doc.parts.values().map(|p| p.kind).collect::<Vec<_>>());
    let (bytes, meta) = stored(&a);
    let mut c = join(&bytes, &meta, rev, 3);
    let diff = state_diff(c.sync.as_ref().unwrap().confirmed_state(), a.sync.as_ref().unwrap().confirmed_state());
    assert!(diff.is_empty(), "joiner / room:\n{}", diff.join("\n"));
    // Everyone edits every part after that.
    let cid = *a.doc.comments.keys().next().unwrap();
    a.run("review.editComment", &json!({"id": cid, "text": "c2"})).unwrap();
    let parts: Vec<u32> = b.doc.parts.keys().copied().collect();
    for p in parts {
        let at = b.doc.start_of(wordcraft_doc::StoryRef::Part(p));
        b.sel = Selection::caret(at);
        b.run("text.insert", &json!({"text": "+"})).unwrap();
    }
    exchange_all(&mut [&mut a, &mut b, &mut c], &mut rev);
    let diff = state_diff(c.sync.as_ref().unwrap().local_state(), a.sync.as_ref().unwrap().local_state());
    assert!(diff.is_empty(), "after edits, joiner / room:\n{}", diff.join("\n"));
    assert_eq!(c.doc.body, a.doc.body);
    assert_eq!(c.doc.parts, a.doc.parts);
    assert_eq!(c.doc.comments, a.doc.comments);
}

/// A snapshot stored before the part ids were in `meta` (only `ids`): opened and synced as before.
#[test]
fn an_older_snapshot_without_part_ids_still_starts_syncing() {
    let (a, _b, rev) = room();
    let (bytes, meta) = stored(&a);
    let old = json!({ "ids": meta["ids"] });
    let c = join(&bytes, &old, rev, 3);
    let read = crate::io::open_bytes("room.docx", &bytes).unwrap();
    assert!(c.sync.is_some());
    assert_eq!(c.doc.parts.keys().collect::<Vec<_>>(), read.parts.keys().collect::<Vec<_>>(), "the parts stay as read");
}

/// A 0.15 room's log (ops written out in the 0.15 wire shape: a comment, a reply, and a reply whose
/// comment is gone) replayed by a 0.16 page, and by one who joins from a 0.15 snapshot `meta` (only
/// `ids`): both read it and end the same. The reply without its comment is hidden in 0.16.
#[test]
fn a_016_page_reads_a_015_log_and_meta() {
    let reg = r#"{"author":"A","date":"2026-12-01T00:00:00Z","initials":"A","resolved":false"#;
    let body = r#"{"body":{"anchor":"top","autoFit":false,"inset":null,"next":null,"vert":"horz"},"kind":"comment"}"#;
    let log = [
        format!(
            r#"[{{"t":"reg","key":"part:7","v":{body}}},{{"t":"text","key":"part:7","d":[{{"insert":"c"}},{{"insert":{{"p":1}}}}]}},{{"t":"reg","key":"cm:5","v":{reg},"parent":null,"part":7}}}}]"#
        ),
        format!(
            r#"[{{"t":"reg","key":"part:9","v":{body}}},{{"t":"text","key":"part:9","d":[{{"insert":"r"}},{{"insert":{{"p":1}}}}]}},{{"t":"reg","key":"cm:8","v":{reg},"parent":5,"part":9}}}}]"#
        ),
        format!(
            r#"[{{"t":"reg","key":"part:11","v":{body}}},{{"t":"text","key":"part:11","d":[{{"insert":"o"}},{{"insert":{{"p":1}}}}]}},{{"t":"reg","key":"cm:10","v":{reg},"parent":4,"part":11}}}}]"#
        ),
    ];
    let log: Vec<Vec<WordOp>> = log.iter().map(|j| serde_json::from_str(j).unwrap_or_else(|e| panic!("{e}: {j}"))).collect();
    let init = start();
    let mut a = site(&init, 1);
    for (i, ops) in log.iter().enumerate() {
        let rev = i as u64 + 1;
        a.sync_receive(&Entry { rev, base: rev - 1, own: false, ops: ops.clone() }).unwrap();
    }
    assert_eq!(a.doc.comments.keys().copied().collect::<Vec<_>>(), vec![5, 8], "the reply without its comment is hidden");
    // Joining at rev 1 from a 0.15 snapshot (only `ids`), then the rest of the log.
    let mut b = site(&init, 2);
    b.sync_receive(&Entry { rev: 1, base: 0, own: false, ops: log[0].clone() }).unwrap();
    let (bytes, meta) = stored(&b);
    let mut c = join(&bytes, &json!({ "ids": meta["ids"] }), 1, 3);
    for (i, ops) in log.iter().enumerate().skip(1) {
        let rev = i as u64 + 1;
        c.sync_receive(&Entry { rev, base: rev - 1, own: false, ops: ops.clone() }).unwrap();
    }
    assert_eq!(c.doc.comments.keys().collect::<Vec<_>>(), a.doc.comments.keys().collect::<Vec<_>>());
    assert_eq!(super::comments::comments(&c), super::comments::comments(&a));
    assert_eq!(c.doc.body, a.doc.body);
}

/// A reload with an edit of mine not confirmed yet, from a snapshot whose hidden state changes the body ahead of
/// that edit (as a hidden comment's anchor the file left out does): the edit lands where I made it, after the
/// text the hidden state puts back, not one place early.
#[test]
fn an_unconfirmed_edit_lands_in_place_over_the_hidden_state() {
    let init = start();
    let mut s = site(&init, 1);
    s.run("caret.docEnd", &json!({})).unwrap();
    s.run("text.insert", &json!({"text": "X"})).unwrap();
    assert!(s.sync.as_ref().unwrap().has_pending());
    let (bytes, meta) = stored(&s);
    let ids: Vec<u64> = serde_json::from_value(meta["ids"].clone()).unwrap();
    // What the file left out, ahead of the edit: one character at the start of the body.
    let hidden = json!({"v": 2, "n": 1, "text": {"body": {"ops": [{"insert": "Q"}]}}, "reg": {}});
    s.set_document(crate::io::open_bytes("room.docx", &bytes).unwrap());
    s.restore_snapshot_meta(&meta);
    let old = s.sync_old.take().unwrap();
    let (lost, refused) = s.sync_reset_with(old, 0, Some(&ids), Some(&hidden)).unwrap();
    assert_eq!((lost, refused), (0, None));
    let text = s.doc.plain_text(wordcraft_doc::StoryRef::Body);
    assert!(text.starts_with("Qfirst paragraph"), "{text:?}");
    assert!(!text.contains("paragraphX"), "the edit is not one place early: {text:?}");
    assert!(text.trim_end().ends_with('X'), "{text:?}");
}

/// A comment whose text part the room has dropped (its `part:` register deleted while the comment stays) is saved
/// as an empty comment and read back with a new part. The part ids still come back, so one who joins from the file
/// has the room's numbers and the hidden state stays small (it does not have to carry every part).
#[test]
fn a_comment_without_its_part_keeps_the_part_ids_on_reload() {
    let init = start();
    let mut s = site(&init, 1);
    s.run("caret.docStart", &json!({})).unwrap();
    s.run("review.newComment", &json!({"text": "kept"})).unwrap();
    s.run("caret.docEnd", &json!({})).unwrap();
    let gone = s.run("review.newComment", &json!({"text": "gone"})).unwrap()["id"].as_u64().unwrap() as u32;
    let part = s.doc.comments[&gone].part;
    let mut rev = 0;
    while let Some(b) = s.sync.as_mut().unwrap().next_send() {
        rev += 1;
        s.sync_receive(&Entry { rev, base: b.base, own: true, ops: b.ops }).unwrap();
    }
    // Another drops the part's register (as a concurrent delete can leave it).
    let drop: Vec<WordOp> = serde_json::from_value(json!([{"t": "reg", "key": format!("part:{part}")}])).unwrap();
    rev += 1;
    s.sync_receive(&Entry { rev, base: rev - 1, own: false, ops: drop }).unwrap();
    assert!(s.doc.comments.contains_key(&gone) && !s.doc.parts.contains_key(&part));
    let (bytes, meta) = stored(&s);
    let mut back = crate::io::open_bytes("room.docx", &bytes).unwrap();
    assert!(wordcraft_collab::part_ids::restore(&mut back, &meta), "part ids come back: {}", meta["parts"]);
    assert_eq!(back.comments[&gone].part, part);
    let kept = s.doc.comments.iter().find(|(i, _)| **i != gone).unwrap().1.part;
    assert!(back.parts.contains_key(&kept));
    // The hidden state only takes the dropped part away again; the other part is not in it.
    let hidden = &meta["hidden"];
    assert!(hidden["text"].get(format!("part:{kept}")).is_none(), "{hidden}");
}

/// A note reference the file does not keep (one inside a note): the reference count read back differs from the
/// saved one, so the parts are paired by kind and text instead. One who joins from the file still has the room's
/// part numbers, and the hidden state mends the rest.
#[test]
fn a_note_reference_the_file_drops_keeps_the_part_ids_on_reload() {
    let init = start();
    let mut s = site(&init, 1);
    s.run("caret.docStart", &json!({})).unwrap();
    s.run("references.footnote", &json!({"text": "outer"})).unwrap();
    s.run("references.footnote", &json!({"text": "inner"})).unwrap();
    let in_note = s.doc.parts.keys().any(|id| {
        s.doc.para_paths(wordcraft_doc::StoryRef::Part(*id)).iter().any(|p| {
            s.doc.para(wordcraft_doc::StoryRef::Part(*id), p).is_some_and(|p| p.objects.iter().any(|o| matches!(o, wordcraft_doc::InlineObject::NoteRef { .. })))
        })
    });
    assert!(in_note, "a note reference inside a note");
    let mut rev = 0;
    while let Some(b) = s.sync.as_mut().unwrap().next_send() {
        rev += 1;
        s.sync_receive(&Entry { rev, base: b.base, own: true, ops: b.ops }).unwrap();
    }
    let (bytes, meta) = stored(&s);
    let mut back = crate::io::open_bytes("room.docx", &bytes).unwrap();
    assert!(wordcraft_collab::part_ids::restore(&mut back, &meta), "part ids come back: {}", meta["parts"]);
    // The parts the file still points at have the room's numbers (the inner note, which nothing in the file points
    // at any more, is put back by the hidden state).
    let refs: Vec<u32> = serde_json::from_value(meta["parts"].clone()).unwrap();
    assert!(!refs.is_empty() && refs.iter().all(|id| s.doc.parts.contains_key(id) && back.parts.contains_key(id)), "{refs:?}");
    // Joining from it gives the room's state.
    let before = s.sync.as_ref().unwrap().confirmed_state().clone();
    reopen(&mut s, rev, false, true);
    let after = s.sync.as_ref().unwrap().confirmed_state();
    let texts = |st: &wordcraft_collab::WordDoc| st.text.0.iter().filter(|(_, d)| !d.is_empty()).map(|(k, d)| (k.clone(), d.clone())).collect::<Vec<_>>();
    assert_eq!(texts(after), texts(&before));
    assert_eq!(after.reg, before.reg);
}

/// A password-protected document's snapshot is encrypted, and what one who opens it with the password gets is
/// what the meta was found against (the saver reads back the plain bytes, not decrypting its own file again).
#[test]
fn a_password_protected_snapshot_is_encrypted_and_reads_back_the_same() {
    let init = start();
    let mut s = site(&init, 1);
    s.password = Some(crate::io::Password::new("pw"));
    s.run("caret.docStart", &json!({})).unwrap();
    s.run("review.newComment", &json!({"text": "c"})).unwrap();
    let mut rev = 0;
    while let Some(b) = s.sync.as_mut().unwrap().next_send() {
        rev += 1;
        s.sync_receive(&Entry { rev, base: b.base, own: true, ops: b.ops }).unwrap();
    }
    let opts = crate::cmd::file::export_options(&s, &json!({}));
    let (bytes, meta) = s.sync_snapshot("room.docx", &opts).unwrap().unwrap();
    assert!(wordcraft_docx::is_encrypted(&bytes));
    let (mut back, encrypted) = crate::io::open_bytes_with("room.docx", &bytes, Some("pw")).unwrap();
    assert!(encrypted);
    assert!(wordcraft_collab::part_ids::restore(&mut back, &meta));
    let ids: Vec<u64> = serde_json::from_value(meta["ids"].clone()).unwrap();
    let st = wordcraft_collab::state_with_ids(&back, &ids).unwrap();
    assert_eq!(&st, s.sync.as_ref().unwrap().confirmed_state());
    assert!(meta.get("hidden").is_none());
}

/// The paired parts when both a reference the file drops (a note inside a note) and a comment without its part
/// (its register dropped) come with notes whose text changes on reading (an unlocked DATE field): comments go by
/// their number, notes by text and then by kind in order, so each part keeps its own room number.
#[test]
fn paired_parts_keep_each_part_its_own_number() {
    let body_end = |s: &mut Session| s.sel = Selection::caret(s.doc.end_of(wordcraft_doc::StoryRef::Body));
    // The room starts on a file saved another day: its date fields show an older date, and reading the room's
    // snapshot back puts today's date in.
    let mut init = Session::new(start());
    init.run("caret.docStart", &json!({})).unwrap();
    init.run("references.footnote", &json!({"text": "outer"})).unwrap();
    init.run("references.footnote", &json!({"text": "inner"})).unwrap();
    for t in ["c", "d", "e"] {
        body_end(&mut init);
        init.run("references.footnote", &json!({"text": t})).unwrap();
        init.run("insert.field", &json!({"instr": "DATE", "result": "then"})).unwrap();
    }
    let mut init = init.doc.clone();
    for id in init.parts.keys().copied().collect::<Vec<_>>() {
        let story = wordcraft_doc::StoryRef::Part(id);
        for path in init.para_paths(story) {
            for o in &mut init.para_mut(story, &path).unwrap().objects {
                if let wordcraft_doc::InlineObject::Field { result, .. } = o {
                    *result = "1/1/2000".into();
                }
            }
        }
    }
    let mut s = site(&init, 1);
    body_end(&mut s);
    let gone = s.run("review.newComment", &json!({"text": "gone"})).unwrap()["id"].as_u64().unwrap() as u32;
    body_end(&mut s);
    s.run("review.newComment", &json!({"text": "kept"})).unwrap();
    let mut rev = 0;
    while let Some(b) = s.sync.as_mut().unwrap().next_send() {
        rev += 1;
        s.sync_receive(&Entry { rev, base: b.base, own: true, ops: b.ops }).unwrap();
    }
    let part = s.doc.comments[&gone].part;
    let drop: Vec<WordOp> = serde_json::from_value(json!([{"t": "reg", "key": format!("part:{part}")}])).unwrap();
    rev += 1;
    s.sync_receive(&Entry { rev, base: rev - 1, own: false, ops: drop }).unwrap();
    let (bytes, meta) = stored(&s);
    let mut back = crate::io::open_bytes("room.docx", &bytes).unwrap();
    assert!(wordcraft_collab::part_ids::restore(&mut back, &meta));
    let parts = |d: &Document| d.comments.iter().map(|(i, c)| (*i, c.part)).collect::<Vec<_>>();
    assert_eq!(parts(&back), parts(&s.doc), "comments keep their parts");
    let notes = |d: &Document| {
        let mut out = Vec::new();
        for path in d.para_paths(wordcraft_doc::StoryRef::Body) {
            for o in &d.para(wordcraft_doc::StoryRef::Body, &path).unwrap().objects {
                if let wordcraft_doc::InlineObject::NoteRef { id, .. } = o {
                    out.push(*id);
                }
            }
        }
        out
    };
    assert_eq!(notes(&back), notes(&s.doc), "the body's notes keep their numbers");
    let first = |d: &Document, id: u32| d.plain_text(wordcraft_doc::StoryRef::Part(id)).trim_start().chars().next();
    for id in notes(&s.doc) {
        assert_eq!(first(&back, id), first(&s.doc, id), "note {id}");
    }
}
