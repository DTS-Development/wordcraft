//! The host's snapshot path: the confirmed document saved as a file with its `meta`, opened by
//! someone joining later, sync started from it. The joiner must hold the same state as the room,
//! ids included, or the edits that come after do not land on it.

use super::*;

/// What the host stores for the room (`sync_snapshot`): the confirmed document's bytes and `meta`.
fn host_snapshot(s: &Session) -> (Vec<u8>, Value) {
    let sync = s.sync.as_ref().unwrap();
    let mut doc = s.doc.clone();
    sync_document(sync.confirmed_state(), &mut doc).unwrap();
    let ids = wordcraft_collab::id_table(sync.confirmed_state(), &doc).unwrap();
    let opts = crate::cmd::file::export_options(s, &json!({}));
    let bytes = crate::io::save_bytes_with("room.docx", &doc, None, &opts).unwrap();
    let mut meta = wordcraft_collab::part_ids::snapshot_meta(&doc);
    meta["ids"] = json!(ids);
    (bytes, meta)
}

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
    let (bytes, meta) = host_snapshot(&a);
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
    let (bytes, meta) = host_snapshot(&a);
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
    let (bytes, meta) = host_snapshot(&b);
    let mut c = join(&bytes, &json!({ "ids": meta["ids"] }), 1, 3);
    for (i, ops) in log.iter().enumerate().skip(1) {
        let rev = i as u64 + 1;
        c.sync_receive(&Entry { rev, base: rev - 1, own: false, ops: ops.clone() }).unwrap();
    }
    assert_eq!(c.doc.comments.keys().collect::<Vec<_>>(), a.doc.comments.keys().collect::<Vec<_>>());
    assert_eq!(super::comments::comments(&c), super::comments::comments(&a));
    assert_eq!(c.doc.body, a.doc.body);
}
