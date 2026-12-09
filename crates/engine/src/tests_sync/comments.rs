//! Comments written at once by two people: nothing anyone wrote is lost, and both end the same.

use super::*;

/// Both send what they have; the server orders `first`'s batch first; both receive everything.
fn exchange(a: &mut Session, b: &mut Session, first: usize, rev: &mut u64) {
    let mut out: Vec<(usize, u64, Vec<WordOp>)> = Vec::new();
    for (i, s) in [&mut *a, &mut *b].into_iter().enumerate() {
        while let Some(x) = s.sync.as_mut().unwrap().next_send() {
            out.push((i, x.base, x.ops));
        }
    }
    out.sort_by_key(|(i, ..)| usize::from(*i != first));
    for (from, base, ops) in out {
        *rev += 1;
        for (i, s) in [&mut *a, &mut *b].into_iter().enumerate() {
            s.sync_receive(&Entry { rev: *rev, base, own: i == from, ops: ops.clone() }).unwrap();
        }
    }
}

/// Each comment: (text, parent's text, resolved), sorted.
pub(super) fn comments(s: &Session) -> Vec<(String, Option<String>, bool)> {
    let text = |id: u32| s.doc.comments.get(&id).map(|c| s.doc.plain_text(wordcraft_doc::StoryRef::Part(c.part)).trim().to_string());
    let mut v: Vec<_> = s.doc.comments.iter().map(|(id, c)| (text(*id).unwrap_or_default(), c.parent.and_then(text), c.resolved)).collect();
    v.sort();
    v
}

/// Two sites with one comment ("t") on the first word, both having seen it.
fn with_thread() -> (Session, Session, u32, u64) {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    a.run("caret.docStart", &json!({})).unwrap();
    let id = a.run("review.newComment", &json!({"text": "t"})).unwrap()["id"].as_u64().unwrap() as u32;
    let mut rev = 0;
    exchange(&mut a, &mut b, 0, &mut rev);
    assert_eq!(comments(&a), comments(&b));
    (a, b, id, rev)
}

#[test]
fn two_new_comments_at_once_both_stay() {
    for first in [0, 1] {
        let init = start();
        let mut a = site(&init, 1);
        let mut b = site(&init, 2);
        a.run("caret.docStart", &json!({})).unwrap();
        b.run("caret.docStart", &json!({})).unwrap();
        a.run("review.newComment", &json!({"text": "from a"})).unwrap();
        b.run("review.newComment", &json!({"text": "from b"})).unwrap();
        let mut rev = 0;
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert_eq!(a.doc.body, b.doc.body);
        assert!(got.iter().any(|c| c.0 == "from a") && got.iter().any(|c| c.0 == "from b"), "first {first}: {got:?}");
    }
}

#[test]
fn two_replies_at_once_both_stay() {
    for first in [0, 1] {
        let (mut a, mut b, id, mut rev) = with_thread();
        a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
        b.run("review.reply", &json!({"id": id, "text": "rb"})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert!(
            got.contains(&("ra".into(), Some("t".into()), false)) && got.contains(&("rb".into(), Some("t".into()), false)),
            "first {first}: {got:?}"
        );
    }
}

#[test]
fn a_reply_while_the_comment_is_edited_and_resolved_both_stay() {
    for first in [0, 1] {
        let (mut a, mut b, id, mut rev) = with_thread();
        a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
        b.run("review.editComment", &json!({"id": id, "text": "t2"})).unwrap();
        b.run("review.resolveComment", &json!({"id": id, "value": true})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert!(got.contains(&("ra".into(), Some("t2".into()), false)) && got.contains(&("t2".into(), None, true)), "first {first}: {got:?}");
    }
}

#[test]
fn a_reply_to_a_comment_deleted_at_once_goes_with_it() {
    for first in [0, 1] {
        let (mut a, mut b, id, mut rev) = with_thread();
        a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
        b.run("review.deleteComment", &json!({"id": id})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert_eq!(a.doc.body, b.doc.body);
        // The delete wins: no reply is left hanging off a comment that is gone.
        assert!(got.is_empty(), "first {first}: {got:?}");
    }
}

#[test]
fn undo_takes_back_only_my_reply() {
    for first in [0, 1] {
        let (mut a, mut b, id, mut rev) = with_thread();
        a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
        b.run("review.reply", &json!({"id": id, "text": "rb"})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        a.run("edit.undo", &json!({})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert_eq!(got, vec![("rb".into(), Some("t".into()), false), ("t".into(), None, false)], "first {first}");
        a.run("edit.redo", &json!({})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        assert_eq!(comments(&a), comments(&b), "first {first}");
        assert!(comments(&b).contains(&("ra".into(), Some("t".into()), false)), "first {first}");
    }
}

#[test]
fn a_reply_to_a_deleted_comment_comes_back_when_the_delete_is_undone() {
    for first in [0, 1] {
        let (mut a, mut b, id, mut rev) = with_thread();
        a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
        b.run("review.deleteComment", &json!({"id": id})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        // Both go on editing; b takes back its delete: the thread comes back with the reply.
        a.run("caret.docEnd", &json!({})).unwrap();
        a.run("text.insert", &json!({"text": "x"})).unwrap();
        b.run("edit.undo", &json!({})).unwrap();
        exchange(&mut a, &mut b, first, &mut rev);
        let got = comments(&a);
        assert_eq!(got, comments(&b), "first {first}");
        assert_eq!(a.doc.body, b.doc.body);
        assert_eq!(got, vec![("ra".into(), Some("t".into()), false), ("t".into(), None, false)], "first {first}");
    }
}

/// a replies while b deletes the comment; then a reopens from the snapshot (joins late, or the host
/// reloads it) and b takes back its delete: all see the thread back with the reply.
#[test]
fn a_reply_hidden_by_a_delete_comes_back_for_one_who_reopened_from_the_snapshot() {
    for first in [0, 1] {
        for reset in [false, true] {
            let (mut a, mut b, id, mut rev) = with_thread();
            a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap();
            b.run("review.deleteComment", &json!({"id": id})).unwrap();
            exchange(&mut a, &mut b, first, &mut rev);
            assert!(comments(&a).is_empty());
            reopen(&mut a, rev, reset, false);
            b.run("edit.undo", &json!({})).unwrap();
            exchange_all(&mut [&mut a, &mut b], &mut rev);
            let what = format!("first {first} reset {reset}");
            assert_eq!(comments(&a), comments(&b), "{what}");
            assert_eq!(a.doc.comments, b.doc.comments, "{what}");
            assert_eq!(a.doc.body, b.doc.body, "{what}");
            assert_eq!(comments(&b), vec![("ra".into(), Some("t".into()), false), ("t".into(), None, false)], "{what}");
            // And taken back again: gone for both.
            b.run("edit.redo", &json!({})).unwrap();
            exchange_all(&mut [&mut a, &mut b], &mut rev);
            assert!(comments(&a).is_empty() && comments(&b).is_empty(), "{what}");
        }
    }
}

/// Server order `rev + 1` for `from`'s next batch; everyone in `ss` receives it.
fn post(ss: &mut [&mut Session], from: usize, rev: &mut u64) {
    let x = ss[from].sync.as_mut().unwrap().next_send().expect("a batch to send");
    *rev += 1;
    for (i, s) in ss.iter_mut().enumerate() {
        s.sync_receive(&Entry { rev: *rev, base: x.base, own: i == from, ops: x.ops.clone() }).unwrap();
    }
}

/// a replies and, before hearing of b's delete, resolves the comment; the delete is ordered between the
/// two. The reply is hidden (its comment is gone) when b reopens from the stored file; a's resolve then
/// brings the comment back (the last write wins) with the reply. b, holding only the file and its meta,
/// sees the reply's text too, and a's later edit to it lands the same on both.
#[test]
fn a_reply_shown_again_after_a_reopen_has_its_text() {
    for reset in [false, true] {
        let (mut a, mut b, id, mut rev) = with_thread();
        let reply = a.run("review.reply", &json!({"id": id, "text": "ra"})).unwrap()["id"].as_u64().unwrap();
        let x = a.sync.as_mut().unwrap().next_send().unwrap();
        a.run("review.resolveComment", &json!({"id": id, "value": true})).unwrap();
        b.run("review.deleteComment", &json!({"id": id})).unwrap();
        post(&mut [&mut a, &mut b], 1, &mut rev);
        rev += 1;
        for (i, s) in [&mut a, &mut b].into_iter().enumerate() {
            s.sync_receive(&Entry { rev, base: x.base, own: i == 0, ops: x.ops.clone() }).unwrap();
        }
        assert!(comments(&b).is_empty(), "reset {reset}: the reply is hidden");
        reopen(&mut b, rev, reset, true);
        post(&mut [&mut a, &mut b], 0, &mut rev);
        let what = format!("reset {reset}");
        assert!(comments(&a).iter().any(|c| c.0 == "ra"), "{what}: the reply is back: {:?}", comments(&a));
        assert_eq!(comments(&b), comments(&a), "{what}");
        a.run("review.editComment", &json!({"id": reply, "text": "ra2"})).unwrap();
        exchange_all(&mut [&mut a, &mut b], &mut rev);
        assert_eq!(comments(&b), comments(&a), "{what}");
        assert!(comments(&b).iter().any(|c| c.0 == "ra2"), "{what}");
    }
}

/// One random step of the comment fuzz: comments made, replied to, edited, resolved and deleted,
/// among typing and undo.
fn random_comment_command(r: &mut Rng, s: &mut Session) {
    let ids: Vec<u32> = s.doc.comments.keys().copied().collect();
    let some = |r: &mut Rng| ids.get(r.below(ids.len().max(1))).copied().unwrap_or(0);
    let text = |r: &mut Rng| WORDS[r.below(WORDS.len())].to_string();
    let (id, params): (&str, Value) = match r.below(14) {
        0 | 1 => ("text.insert", json!({"text": text(r)})),
        2 => (["caret.docStart", "caret.docEnd", "caret.left", "caret.right"][r.below(4)], json!({})),
        3 => ("text.backspace", json!({})),
        4 | 5 => ("review.newComment", json!({"text": text(r)})),
        6..=8 => ("review.reply", json!({"id": some(r), "text": text(r)})),
        9 => ("review.editComment", json!({"id": some(r), "text": text(r)})),
        10 => ("review.resolveComment", json!({"id": some(r), "value": r.below(2) == 0})),
        11 => ("review.deleteComment", json!({"id": some(r)})),
        12 => ("edit.undo", json!({})),
        _ => ("edit.redo", json!({})),
    };
    let res = s.run(id, &params);
    if std::env::var("DBG").is_ok() {
        eprintln!("  {id} {params} -> {}", if res.is_ok() { "ok" } else { "err" });
    }
}

/// Several people working on a few comments at once, with undo and redo, some reopening from the
/// snapshot on the way: all end with the same body, the same comments and the same comment texts.
#[test]
fn random_comment_commands_converge() {
    let only: Option<u64> = std::env::var("SEED").ok().and_then(|v| v.parse().ok());
    let seeds: u64 = std::env::var("SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let mut replies: u64 = 0;
    for seed in 0..seeds {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        replies += comment_seed(seed);
    }
    assert!(only.is_some() || replies > seeds, "the run made hardly any replies: {replies}");
}

/// One seed of the comment fuzz with 2 and 3 people; the replies it ended with.
fn comment_seed(seed: u64) -> u64 {
    let mut replies = 0;
    for sites in 2..=3 {
        let ss = run_with(seed, sites, 40, random_comment_command, true);
        replies += ss[0].doc.comments.values().filter(|c| c.parent.is_some()).count() as u64;
        for (i, s) in ss.iter().enumerate().skip(1) {
            assert_eq!(s.doc.comments, ss[0].doc.comments, "seed {seed} sites {sites} site {i}: comments differ");
            assert_eq!(comments(s), comments(&ss[0]), "seed {seed} sites {sites} site {i}: comment texts differ");
        }
    }
    replies
}

/// A comment deleted while someone re-creates it (undo of a delete) left text in a part whose
/// register was gone; re-creating that part again sent a change against that text, which one who
/// reopened from the snapshot does not have. The re-created part now gets a new number.
#[test]
fn comment_seed_484_converges() {
    comment_seed(484);
}

/// One who reopened from the snapshot did not have the state the document does not show (a hidden
/// reply's register, text left in a part without a register) and diverged when that state came back
/// by another path than my own undo: another's edit racing the delete (618, 729), a change against
/// the left text (1029); or the body ended without its paragraph mark, which the shown document adds
/// back (1123). The snapshot's `meta.hidden` now carries it.
#[test]
fn comment_seeds_after_reopening_converge() {
    for seed in [618, 729, 1029, 1123] {
        comment_seed(seed);
    }
}
