//! Simultaneous editing at the engine level: sessions in sync mode run real commands (typing,
//! tables, Undo/Redo), a server in the middle orders and delays the ops, and every document ends up equal.

#[cfg(not(target_arch = "wasm32"))]
mod bench;
mod comments;
mod notes;
mod snapshot;

use std::collections::VecDeque;

use serde_json::{Value, json};
use wordcraft_collab::{Entry, WordOp, sync_document};
use wordcraft_doc::Document;

use crate::{Selection, Session};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn site(doc: &Document, i: u64) -> Session {
    let mut s = Session::new(doc.clone());
    s.enable_sync(0, 0).unwrap();
    s.sync.as_mut().unwrap().ids.add_lease(i * 1_000_000, 1_000_000);
    s
}

fn start() -> Document {
    let mut s = Session::new(Document::default());
    for t in ["first paragraph", "second paragraph"] {
        s.run("text.insert", &json!({"text": t})).unwrap();
        s.run("text.newParagraph", &json!({})).unwrap();
    }
    s.doc.clone()
}

const WORDS: [&str; 5] = ["a", "bc", "é", "😀", "xyz"];

fn random_command(r: &mut Rng, s: &mut Session) {
    let (id, params): (&str, Value) = match r.below(16) {
        0..=4 => ("text.insert", json!({"text": WORDS[r.below(WORDS.len())]})),
        5 => ("text.newParagraph", json!({})),
        6 => ("text.backspace", json!({})),
        7 => ("caret.left", json!({})),
        8 => ("caret.right", json!({})),
        9 => ("caret.docEnd", json!({})),
        10 => ("caret.docStart", json!({})),
        11 => ("insert.table", json!({"rows": 2, "cols": 2})),
        12 => (["table.insertRowBelow", "table.insertColumnRight", "table.deleteRow", "table.deleteColumn"][r.below(4)], json!({})),
        13 | 14 => ("edit.undo", json!({})),
        _ => ("edit.redo", json!({})),
    };
    // Commands the caret position makes unavailable (a table command outside a table) just fail.
    let res = s.run(id, &params);
    if std::env::var("DBG").is_ok() {
        eprintln!("  {id} {params} -> {}", if res.is_ok() { "ok" } else { "err" });
    }
}

fn brief(d: &Document) -> Vec<String> {
    d.body
        .iter()
        .map(|b| match &**b {
            wordcraft_doc::Block::Para(p) => format!("P{:?}/{:?}", p.text, p.runs.iter().map(|r| r.len).collect::<Vec<_>>()),
            wordcraft_doc::Block::Table(t) => format!("T{}x{}", t.rows.len(), t.grid.len()),
        })
        .collect()
}

fn check_projection(s: &Session, what: &str) {
    let mut proj = Document::default();
    sync_document(s.sync.as_ref().unwrap().local_state(), &mut proj).unwrap();
    assert!(proj.body == s.doc.body, "{what}: projection != document\n proj {:#?}\n doc  {:#?}", brief(&proj), brief(&s.doc));
}

fn run(seed: u64, sites: usize, steps: usize) {
    run_with(seed, sites, steps, random_command, false);
}

/// Everyone sends what they have, in site order; everyone receives everything.
fn exchange_all(ss: &mut [&mut Session], rev: &mut u64) {
    let mut out: Vec<(usize, u64, Vec<WordOp>)> = Vec::new();
    for (i, s) in ss.iter_mut().enumerate() {
        while let Some(x) = s.sync.as_mut().unwrap().next_send() {
            out.push((i, x.base, x.ops));
        }
    }
    for (from, base, ops) in out {
        *rev += 1;
        for (i, s) in ss.iter_mut().enumerate() {
            s.sync_receive(&Entry { rev: *rev, base, own: i == from, ops: ops.clone() }).unwrap();
        }
    }
}

/// What the host stores for the room ([`Session::sync_snapshot`]): the confirmed document's bytes and `meta`.
fn stored(s: &Session) -> (Vec<u8>, Value) {
    let opts = crate::cmd::file::export_options(s, &json!({}));
    let (bytes, meta) = s.sync_snapshot("room.docx", &opts).unwrap().unwrap();
    // The part ids always come back: one who joins never has new part numbers (every later edit of a part would
    // trip on them, and the hidden state would have to carry every part).
    let mut back = crate::io::open_bytes("room.docx", &bytes).unwrap();
    assert!(wordcraft_collab::part_ids::restore(&mut back, &meta), "part ids do not come back: {}", meta["parts"]);
    (bytes, meta)
}

/// `s` reopened at `rev` from the snapshot the host stores for it (its bytes and `meta`), as a late joiner
/// (`reset` false, its id lease kept) or as the host's reload of the same session (`reset` true), started the way
/// the host starts it. `hidden` false leaves the snapshot's hidden state (`meta.hidden`) out, as an older meta.
fn reopen(s: &mut Session, rev: u64, reset: bool, hidden: bool) {
    let (bytes, meta) = stored(s);
    let doc = crate::io::open_bytes("room.docx", &bytes).unwrap();
    let ids: Vec<u64> = serde_json::from_value(meta["ids"].clone()).unwrap();
    let hidden = meta.get("hidden").filter(|_| hidden);
    if reset {
        s.set_document(doc);
        s.restore_snapshot_meta(&meta);
        let old = s.sync_old.take().unwrap();
        let (lost, refused) = s.sync_reset_with(old, rev, Some(&ids), hidden).unwrap();
        assert_eq!(refused, None);
        // With the id table every edit not confirmed yet is laid on again.
        assert_eq!(lost, 0, "unconfirmed edits lost in the reload");
    } else {
        let lease = s.sync.take().unwrap().ids;
        *s = Session::new(doc);
        s.restore_snapshot_meta(&meta);
        s.enable_sync_with_ids(rev, 0, &ids).unwrap();
        if let Some(h) = hidden {
            s.add_sync_hidden(h).unwrap();
        }
        s.sync.as_mut().unwrap().ids = lease;
    }
}

/// The sites after `steps` random commands (`command`) passed on in a random order, all received.
/// With `reopens`, now and then a site with nothing of its own waiting reopens from the snapshot instead
/// (late join or reload), and the server replays the log to it as transform context.
fn run_with(seed: u64, sites: usize, steps: usize, command: fn(&mut Rng, &mut Session), reopens: bool) -> Vec<Session> {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    // Draws for reloads with an edit not sent yet come from their own stream, so a seed's other steps stay as they were.
    let mut rp = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let init = start();
    let mut ss: Vec<Session> = (0..sites).map(|i| site(&init, i as u64 + 1)).collect();
    let mut log = 0u64;
    let mut entries: Vec<Entry> = Vec::new();
    let mut up: Vec<VecDeque<(u64, Vec<WordOp>)>> = vec![VecDeque::new(); sites];
    let mut down: Vec<VecDeque<Entry>> = vec![VecDeque::new(); sites];
    let mut origin: Vec<VecDeque<usize>> = vec![VecDeque::new(); sites];
    let mut budget = steps;
    let _ = &mut origin;
    loop {
        let mut evs = vec![];
        for c in 0..sites {
            if budget > 0 {
                evs.push((0, c));
            }
            if !up[c].is_empty() {
                evs.push((1, c));
            }
            if !down[c].is_empty() {
                evs.push((2, c));
            }
        }
        if evs.is_empty() {
            break;
        }
        let (k, c) = evs[r.below(evs.len())];
        match k {
            0 => {
                budget -= 1;
                if std::env::var("DBG").is_ok() {
                    eprintln!("site {c}:");
                }
                let was = brief(&ss[c].doc);
                if reopens && r.below(20) == 0 && !ss[c].sync.as_ref().unwrap().has_pending() {
                    let rev = ss[c].sync.as_ref().unwrap().rev();
                    let reset = r.below(2) == 0;
                    if std::env::var("DBG").is_ok() {
                        eprintln!("  reopen at rev {rev} (reset {reset})");
                    }
                    // A reload now and then with an edit of mine not sent yet: it is carried over the reload (over
                    // what the file changed and the hidden state put back) and sent after.
                    if reset && rp.below(2) == 0 {
                        command(&mut rp, &mut ss[c]);
                    }
                    let before = ss[c].sync.as_ref().unwrap().confirmed_state().clone();
                    let local_before = ss[c].sync.as_ref().unwrap().local_state().clone();
                    reopen(&mut ss[c], rev, reset, true);
                    // 저장본과 숨은 state로 다시 만든 확정 state는 닫기 전과 같다(다르면 여기서 바로 드러난다).
                    let after = ss[c].sync.as_ref().unwrap().confirmed_state();
                    // 빈 글은 없는 글과 같다.
                    let texts = |st: &wordcraft_collab::WordDoc| st.text.0.iter().filter(|(_, d)| !d.is_empty()).map(|(k, d)| (k.clone(), d.clone())).collect::<Vec<_>>();
                    assert_eq!(texts(after), texts(&before), "seed {seed} site {c}: text after reopening");
                    assert_eq!(after.reg, before.reg, "seed {seed} site {c}: registers after reopening");
                    // The id table gives tables, rows and columns back in the same order.
                    assert_eq!(after.seqs, before.seqs, "seed {seed} site {c}: sequences after reopening");
                    // My edits not confirmed yet are where I made them: the state with them is as before too.
                    let local = ss[c].sync.as_ref().unwrap().local_state();
                    assert_eq!(texts(local), texts(&local_before), "seed {seed} site {c}: my edits after reopening");
                    assert_eq!(local.reg, local_before.reg, "seed {seed} site {c}: my registers after reopening");
                    ss[c].sync.as_mut().unwrap().welcome_floor(0);
                    for e in &entries[..rev as usize] {
                        ss[c].sync_receive(&Entry { own: false, ..e.clone() }).unwrap_or_else(|x| panic!("seed {seed}: replay {x}"));
                    }
                } else {
                    command(&mut r, &mut ss[c]);
                }
                check_projection(&ss[c], &format!("seed {seed} site {c} after command (was {was:?})"));
            }
            1 => {
                let (base, ops) = up[c].pop_front().unwrap();
                log += 1;
                entries.push(Entry { rev: log, base, own: false, ops: ops.clone() });
                for (i, q) in down.iter_mut().enumerate() {
                    q.push_back(Entry { rev: log, base, own: i == c, ops: ops.clone() });
                }
            }
            _ => {
                let e = down[c].pop_front().unwrap();
                if std::env::var("DBG").is_ok() {
                    eprintln!("site {c} receives rev {} own {}", e.rev, e.own);
                }
                ss[c].sync_receive(&e).unwrap_or_else(|x| panic!("seed {seed}: {x}"));
                // 캐럿·선택은 항상 문서 안의 자리다.
                let s = &ss[c];
                assert_eq!(s.doc.clamp(&s.sel.anchor), s.sel.anchor, "seed {seed} site {c}: anchor outside the document");
                assert_eq!(s.doc.clamp(&s.sel.focus), s.sel.focus, "seed {seed} site {c}: focus outside the document");
            }
        }
        for i in 0..sites {
            while let Some(b) = ss[i].sync.as_mut().unwrap().next_send() {
                up[i].push_back((b.base, b.ops));
            }
        }
    }
    for (i, s) in ss.iter().enumerate() {
        let sy = s.sync.as_ref().unwrap();
        assert!(!sy.has_pending(), "seed {seed} site {i}: pending left");
        assert_eq!(s.doc.body, ss[0].doc.body, "seed {seed} site {i}: body differs");
        let mut proj = Document::default();
        sync_document(sy.local_state(), &mut proj).unwrap();
        if proj.body != s.doc.body {
            let brief = |d: &Document| d.body.iter().map(|b| match &**b {
                wordcraft_doc::Block::Para(p) => format!("P{:?}/{:?}/{:?}", p.text, p.runs.iter().map(|r| r.len).collect::<Vec<_>>(), p.props != Default::default()),
                wordcraft_doc::Block::Table(t) => format!("T{}x{}", t.rows.len(), t.grid.len()),
            }).collect::<Vec<_>>();
            panic!("seed {seed} site {i}: projection != document\n proj {:#?}\n doc  {:#?}", brief(&proj), brief(&s.doc));
        }
    }
    ss
}

#[test]
fn engine_sessions_converge_with_commands_and_undo() {
    let only: Option<u64> = std::env::var("SEED").ok().and_then(|v| v.parse().ok());
    for seed in 0..200 {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        for sites in 2..=3 {
            run(seed, sites, 40);
        }
    }
}

#[test]
fn undo_takes_back_only_my_own_edits() {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    a.run("caret.docStart", &json!({})).unwrap();
    a.run("text.insert", &json!({"text": "A:"})).unwrap();
    b.run("caret.docEnd", &json!({})).unwrap();
    b.run("text.insert", &json!({"text": ":B"})).unwrap();
    let ba = a.sync.as_mut().unwrap().next_send().unwrap();
    let bb = b.sync.as_mut().unwrap().next_send().unwrap();
    let ea = Entry { rev: 1, base: ba.base, own: false, ops: ba.ops };
    let eb = Entry { rev: 2, base: bb.base, own: false, ops: bb.ops };
    a.sync_receive(&Entry { own: true, ..ea.clone() }).unwrap();
    a.sync_receive(&eb).unwrap();
    b.sync_receive(&ea).unwrap();
    b.sync_receive(&Entry { own: true, ..eb }).unwrap();
    assert_eq!(a.doc.body, b.doc.body);
    // A undoes: its "A:" goes, B's ":B" stays.
    assert!(a.run("edit.undo", &json!({})).is_ok());
    let text = a.doc.plain_text(wordcraft_doc::StoryRef::Body);
    assert!(!text.contains("A:"), "{text}");
    assert!(text.contains(":B"), "{text}");
    // And B gets the same document.
    let bu = a.sync.as_mut().unwrap().next_send().unwrap();
    b.sync_receive(&Entry { rev: 3, base: bu.base, own: false, ops: bu.ops }).unwrap();
    assert_eq!(a.doc.body, b.doc.body);
    // Redo brings it back.
    assert!(a.run("edit.redo", &json!({})).is_ok());
    assert!(a.doc.plain_text(wordcraft_doc::StoryRef::Body).contains("A:"));
}

/// 스텝을 만든 명령 id는 실행 취소와 다시 실행을 거쳐도 남는다(동시 편집이든 아니든). 입력은 id가 없다.
#[test]
fn undo_steps_keep_the_command_that_made_them() {
    let init = start();
    for mut s in [Session::new(init.clone()), site(&init, 1)] {
        s.run("caret.docEnd", &json!({})).unwrap();
        s.run("text.insert", &json!({"text": "A"})).unwrap();
        s.run("insert.table", &json!({"rows": 2, "cols": 2})).unwrap();
        let both = [("insert.table", "Table"), ("", "Typing")];
        assert_eq!(s.undo_commands(), both);
        s.run("edit.undo", &json!({})).unwrap();
        assert_eq!(s.undo_commands(), both[1..]);
        s.run("edit.redo", &json!({})).unwrap();
        assert_eq!(s.undo_commands(), both);
    }
}

/// Undo 목록(드롭다운)은 내 스텝만 보이고, 남의 편집이 와도 늘거나 줄지 않는다. 남이 표 구조를 바꾼 뒤에도
/// 내 앞 스텝은 버려지지 않고 되돌릴 수 있다.
#[test]
fn undo_list_shows_only_my_steps_even_after_remote_structure_changes() {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    a.run("caret.docEnd", &json!({})).unwrap();
    a.run("insert.table", &json!({"rows": 2, "cols": 2})).unwrap();
    let ba = a.sync.as_mut().unwrap().next_send().unwrap();
    b.sync_receive(&Entry { rev: 1, base: ba.base, own: false, ops: ba.ops }).unwrap();
    a.sync_receive(&Entry { rev: 1, base: 0, own: true, ops: vec![] }).ok();
    let mine = a.undo_history().iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(!mine.is_empty());
    // B가 표에 열을 넣고 글을 쓴다(B의 스텝).
    b.run("table.insertColumnRight", &json!({})).ok();
    b.run("text.insert", &json!({"text": "B"})).unwrap();
    let bb = b.sync.as_mut().unwrap().next_send().unwrap();
    a.sync_receive(&Entry { rev: 2, base: bb.base, own: false, ops: bb.ops }).unwrap();
    assert_eq!(a.undo_history().iter().map(|s| s.to_string()).collect::<Vec<_>>(), mine, "남의 편집은 내 undo 목록에 끼지 않는다");
    assert!(!b.undo_history().is_empty());
    // 내 표 삽입 스텝은 표 구조가 바뀐 뒤에도 되돌려진다.
    assert!(a.undo_steps(1) >= 1);
    assert!(a.doc.body.iter().all(|b| !matches!(&**b, wordcraft_doc::Block::Table(_))), "표가 사라진다");
}

/// Keys the way a person types them (`\n` is Enter), one command per character.
fn type_keys(s: &mut Session, keys: &str) {
    for c in keys.chars() {
        let (id, p) = if c == '\n' { ("text.newParagraph", json!({})) } else { ("text.insert", json!({"text": c.to_string()})) };
        s.run(id, &p).unwrap_or_else(|e| panic!("{id}: {e}"));
    }
}

/// What the document looks like after typing `keys` and undoing `n` times, without and with sync.
fn undone(keys: &str, as_one: bool, n: usize) -> (Vec<String>, Vec<String>) {
    let go = |mut s: Session| {
        s.run("caret.docEnd", &json!({})).unwrap();
        if as_one {
            s.run("text.insert", &json!({"text": keys})).unwrap();
        } else {
            type_keys(&mut s, keys);
        }
        for _ in 0..n {
            s.run("edit.undo", &json!({})).unwrap();
        }
        brief(&s.doc)
    };
    let init = start();
    let plain = go(Session::new(init.clone()));
    (plain, go(site(&init, 1)))
}

/// Undo after an AutoCorrect or AutoFormat during simultaneous editing takes back the same steps as
/// without it: first the automatic change, then the typing (review W1).
#[test]
fn undo_after_an_automatic_change_matches_undo_without_sync() {
    for (keys, as_one) in [("teh ", false), ("teh ", true), ("---\n", false)] {
        for n in 1..=2 {
            let (plain, synced) = undone(keys, as_one, n);
            assert_eq!(synced, plain, "{keys:?} as_one={as_one} undo x{n}");
        }
    }
}

/// And the others see the same document after each undo.
#[test]
fn undo_after_an_automatic_change_reaches_the_others() {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    a.run("caret.docEnd", &json!({})).unwrap();
    type_keys(&mut a, "teh ");
    let mut rev = 0;
    let mut pass = |a: &mut Session, b: &mut Session| {
        while let Some(x) = a.sync.as_mut().unwrap().next_send() {
            rev += 1;
            let e = Entry { rev, base: x.base, own: false, ops: x.ops };
            a.sync_receive(&Entry { own: true, ..e.clone() }).unwrap();
            b.sync_receive(&e).unwrap();
        }
        assert_eq!(a.doc.body, b.doc.body);
    };
    pass(&mut a, &mut b);
    assert!(brief(&a.doc).iter().any(|p| p.contains("the ") || p.contains("The ")), "{:?}", brief(&a.doc));
    a.run("edit.undo", &json!({})).unwrap();
    pass(&mut a, &mut b);
    assert!(brief(&b.doc).iter().any(|p| p.contains("teh ")), "{:?}", brief(&b.doc));
    a.run("edit.undo", &json!({})).unwrap();
    pass(&mut a, &mut b);
    assert_eq!(brief(&b.doc), brief(&init));
}

/// Between opening a synced document and its first sync state nothing may change it (W4): an edit made then
/// would join the confirmed revision unseen by the others. Moving the caret and opening another file still work.
#[test]
fn edits_wait_until_simultaneous_editing_is_connected() {
    let mut s = Session::new(start());
    s.sync_waiting = true;
    for id in ["text.insert", "edit.undo", "edit.redo", "edit.undoTo"] {
        let r = s.run(id, &json!({"text": "x", "count": 1}));
        assert!(matches!(&r, Err(crate::CmdError::Disabled(m)) if m == crate::session::SYNC_WAITING_TEXT), "{id}: {r:?}");
    }
    assert!(s.run("caret.docEnd", &json!({})).is_ok());
    s.sync_waiting = false;
    assert!(s.run("text.insert", &json!({"text": "x"})).is_ok());
}

/// Undo puts the caret back where it was before the step even after someone else typed in front of it
/// (S1): the step's place moves with the others' edits.
#[test]
fn undo_puts_the_caret_back_where_it_was_after_others_typed_in_front() {
    let init = start();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    a.run("caret.docStart", &json!({})).unwrap();
    for _ in 0..5 {
        a.run("caret.right", &json!({})).unwrap();
    }
    a.run("caret.right", &json!({})).unwrap();
    a.run("caret.left", &json!({})).unwrap();
    let at = a.sel.focus.clone();
    assert_eq!(at.off, 5);
    a.run("text.insert", &json!({"text": "hello"})).unwrap();
    b.run("caret.docStart", &json!({})).unwrap();
    b.run("text.insert", &json!({"text": "XX"})).unwrap();
    let bb = b.sync.as_mut().unwrap().next_send().unwrap();
    let ba = a.sync.as_mut().unwrap().next_send().unwrap();
    a.sync_receive(&Entry { rev: 1, base: bb.base, own: false, ops: bb.ops }).unwrap();
    a.sync_receive(&Entry { rev: 2, base: ba.base, own: true, ops: ba.ops }).unwrap();
    a.run("edit.undo", &json!({})).unwrap();
    assert_eq!(a.doc.plain_text(wordcraft_doc::StoryRef::Body).lines().next(), Some("XXfirst paragraph"));
    assert_eq!(a.sel.focus, wordcraft_doc::Pos { off: 7, ..at }, "after the two letters B typed in front");
}

/// A's edit, then B's typed into the empty last paragraph arrives (before A's own comes back), then A undoes.
fn undo_after_others_typed_elsewhere(edit: &dyn Fn(&mut Session)) -> (Session, Session) {
    undo_after_others_typed_elsewhere_from(&start(), edit)
}

fn undo_after_others_typed_elsewhere_from(init: &Document, edit: &dyn Fn(&mut Session)) -> (Session, Session) {
    let init = init.clone();
    let mut plain = Session::new(init.clone());
    edit(&mut plain);
    plain.run("edit.undo", &json!({})).unwrap();
    let mut a = site(&init, 1);
    let mut b = site(&init, 2);
    edit(&mut a);
    b.run("caret.docEnd", &json!({})).unwrap();
    b.run("text.insert", &json!({"text": "ZZ"})).unwrap();
    let bb = b.sync.as_mut().unwrap().next_send().unwrap();
    let ba = a.sync.as_mut().unwrap().next_send().unwrap();
    a.sync_receive(&Entry { rev: 1, base: bb.base, own: false, ops: bb.ops }).unwrap();
    a.sync_receive(&Entry { rev: 2, base: ba.base, own: true, ops: ba.ops }).unwrap();
    a.run("edit.undo", &json!({})).unwrap();
    (plain, a)
}

/// Undoing a deleted selection selects it again as without sync, though B typed in another paragraph (W5).
#[test]
fn undo_of_a_deleted_selection_selects_it_again_after_others_typed_elsewhere() {
    let (plain, a) = undo_after_others_typed_elsewhere(&|s| {
        s.run("caret.docStart", &json!({})).unwrap();
        let p = s.sel.focus.clone();
        s.sel.anchor = wordcraft_doc::Pos { off: 2, ..p.clone() };
        s.sel.focus = wordcraft_doc::Pos { off: 5, ..p };
        s.run("text.backspace", &json!({})).unwrap();
    });
    assert_eq!(a.doc.plain_text(wordcraft_doc::StoryRef::Body).lines().next(), Some("first paragraph"));
    assert_eq!((&a.sel.anchor, &a.sel.focus), (&plain.sel.anchor, &plain.sel.focus));
}

/// Undoing a Backspace that joined two paragraphs puts the caret back at the start of the second (W5).
#[test]
fn undo_of_a_joined_paragraph_puts_the_caret_back_after_others_typed_elsewhere() {
    let (plain, a) = undo_after_others_typed_elsewhere(&|s| {
        s.run("caret.docStart", &json!({})).unwrap();
        s.run("caret.paraDown", &json!({})).unwrap();
        assert_eq!((s.sel.focus.path.0.as_slice(), s.sel.focus.off), (&[1u32][..], 0));
        s.run("text.backspace", &json!({})).unwrap();
    });
    assert_eq!(a.doc.plain_text(wordcraft_doc::StoryRef::Body).lines().take(2).collect::<Vec<_>>(), ["first paragraph", "second paragraph"]);
    assert_eq!((&a.sel.anchor, &a.sel.focus), (&plain.sel.anchor, &plain.sel.focus));
}

/// Undoing a deleted table row puts the caret back in that row, not in the row that took its place, though B typed
/// elsewhere (S10: the step's table no longer has the same rows, so its own selection is used).
#[test]
fn undo_of_a_deleted_row_puts_the_caret_back_in_it_after_others_typed_elsewhere() {
    let mut s = Session::new(start());
    s.run("caret.docEnd", &json!({})).unwrap();
    s.run("insert.table", &json!({"rows": 3, "cols": 2})).unwrap();
    let t = s.doc.body.iter().position(|b| matches!(&**b, wordcraft_doc::Block::Table(_))).unwrap() as u32;
    let cell = |r: u32| wordcraft_doc::Pos { story: wordcraft_doc::StoryRef::Body, path: wordcraft_doc::Path(vec![t, r, 0, 0]), off: 0 };
    for r in 0..3 {
        s.sel = Selection::caret(cell(r));
        s.run("text.insert", &json!({"text": format!("row{r}")})).unwrap();
    }
    let init = s.doc.clone();
    let (plain, a) = undo_after_others_typed_elsewhere_from(&init, &|s| {
        s.sel = Selection::caret(wordcraft_doc::Pos { off: 2, ..cell(1) });
        s.run("table.deleteRow", &json!({})).unwrap();
    });
    assert!(a.doc.plain_text(wordcraft_doc::StoryRef::Body).contains("row1"));
    assert_eq!(plain.sel.focus.path.0[..2], [t, 1]);
    assert_eq!((&a.sel.anchor, &a.sel.focus), (&plain.sel.anchor, &plain.sel.focus));
}

/// Undo and Redo bring back the formatting waiting at the caret as they do without sync (S1).
#[test]
fn undo_brings_back_the_waiting_formatting_as_without_sync() {
    let go = |mut s: Session| {
        s.run("caret.docEnd", &json!({})).unwrap();
        let mut seen = vec![];
        for (id, p) in [("text.insert", json!({"text": "ab"})), ("format.bold", json!({})), ("text.insert", json!({"text": "c"})), ("edit.undo", json!({})), ("edit.undo", json!({})), ("edit.redo", json!({}))] {
            s.run(id, &p).unwrap();
            seen.push(format!("{:?}", s.pending.as_ref().map(|c| c.bold)));
        }
        seen
    };
    let init = start();
    assert_eq!(go(site(&init, 1)), go(Session::new(init)));
}
