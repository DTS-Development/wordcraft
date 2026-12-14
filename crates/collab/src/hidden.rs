//! 저장본(docx)이 담지 못하는 state를 저장본과 함께 넘긴다.
//!
//! 늦게 들어오는 참가자는 저장본 바이트를 읽어 state를 만든다. 그런데 파일은 동시 편집이 만든 state를 다 담지
//! 못한다: 부모 메모가 지워져 숨긴 답글과 그 본문 앵커, 누가 동시에 지워 레지스터 없이 남은 part 글, 연결이
//! 끊긴 머리글, 각주 안의 각주, 파일 왕복으로 달라지는 구역 값, part 번호를 되돌리지 못해 새로 매겨진 part.
//! 이 값이 나중에 남의 편집으로 다시 쓰이면 저장본으로 들어온 참가자만 갈라진다.
//!
//! 그래서 저장하는 쪽이 저장한 바이트를 다시 읽어 만든 state(늦은 참가자가 만들 것과 같다)에서 확정 state로 가는
//! 차이(patch)를 meta에 싣고([`hidden_meta`]), 들어오는 쪽이 읽은 state에 그 차이를 적용한다([`overlay`]).
//! 글은 읽은 글 -> 확정 글의 delta(없는 글은 빈 글 기준), 레지스터는 값 또는 `null`(지움)이다. 표 행·열 순서(seq)는
//! 싣지 않는다(id 표가 맞춘다). 저장하는 쪽은 patch를 읽은 state에 적용해 확정 state가 되는지 확인한 뒤에만
//! 싣는다. 받는 쪽은 키 형식·개수·delta 길이를 모두 검사한 뒤에만 적용하고, 하나라도 맞지 않으면 아무것도 바꾸지
//! 않는다(덮은 state가 문서로 만들어지는지는 호출하는 쪽이 본다).

use craft_collab_ot::core::Doc;
use craft_collab_ot::reg::RegOp;
use craft_collab_ot::text::{Delta, Insert, Op, TextOp};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use crate::state::{WordDoc, WordOp};

/// 한 번에 적용할 수 있는 키 수(조작된 meta 방어).
const MAX_KEYS: usize = 100_000;
/// 레지스터 키 길이 한도.
const MAX_KEY_LEN: usize = 256;
/// patch 형식 번호. 이 번호가 아닌 `hidden`(게시되지 않은 옛 "없는 키만" 형식 등)은 적용하지 않는다.
const VERSION: u64 = 2;

/// 앞의 0, 부호, 공백이 없는 십진수만(같은 번호를 다른 키로 쓰지 못하게).
fn number(n: &str) -> Option<u64> {
    if n.is_empty() || (n.len() > 1 && n.starts_with('0')) || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// 글 키: 본문, `part:<번호>`, 표 칸 `cell:<행 id>.<열 id>`.
fn text_key(k: &str) -> bool {
    k == "body"
        || k.strip_prefix("part:").and_then(number).is_some_and(|n| u32::try_from(n).is_ok())
        || k.strip_prefix("cell:").and_then(|c| c.split_once('.')).is_some_and(|(r, c)| number(r).is_some() && number(c).is_some())
}

/// `k`의 글(없으면 빈 글: 없는 글과 빈 글은 같게 본다).
fn text_of<'a>(st: &'a WordDoc, k: &str, empty: &'a Delta) -> &'a Delta {
    st.text.0.get(k).unwrap_or(empty)
}

/// 두 state에서 글이나 레지스터가 다른 키.
fn differing(a: &WordDoc, b: &WordDoc) -> Vec<String> {
    let empty = Delta::new();
    let keys: BTreeSet<&String> = a.text.0.keys().chain(b.text.0.keys()).collect();
    let mut out: Vec<String> = keys.into_iter().filter(|k| text_of(a, k, &empty) != text_of(b, k, &empty)).cloned().collect();
    let regs: BTreeSet<&String> = a.reg.0.keys().chain(b.reg.0.keys()).collect();
    out.extend(regs.into_iter().filter(|k| a.reg.0.get(*k) != b.reg.0.get(*k)).cloned());
    out
}

/// `visible`(저장본 바이트를 다시 읽어 만든 state)에서 `confirmed`(방의 확정 state)로 가는 patch. 같으면 `None`.
/// 싣지 못하는 차이(글 키 형식이 아닌 글, 긴 레지스터 키, 표 행·열 순서)는 `skipped`에 적는다. patch를
/// `visible`에 적용해 보아 실은 키가 `confirmed`와 같아지지 않으면 싣지 않는다(그 까닭도 `skipped`에).
pub fn hidden_meta(confirmed: &WordDoc, visible: &WordDoc, skipped: &mut Vec<String>) -> Option<Value> {
    let empty = Delta::new();
    let mut text = Map::new();
    let keys: BTreeSet<&String> = confirmed.text.0.keys().chain(visible.text.0.keys()).collect();
    for k in keys {
        let (c, v) = (text_of(confirmed, k, &empty), text_of(visible, k, &empty));
        if c == v {
            continue;
        }
        if text_key(k) {
            text.insert(k.clone(), serde_json::to_value(diff_by_paragraph(v, c)).ok()?);
        } else {
            skipped.push(k.clone());
        }
    }
    let mut reg = Map::new();
    let keys: BTreeSet<&String> = confirmed.reg.0.keys().chain(visible.reg.0.keys()).collect();
    for k in keys {
        let c = confirmed.reg.0.get(k);
        if c == visible.reg.0.get(k) {
            continue;
        }
        if !k.is_empty() && k.len() <= MAX_KEY_LEN {
            reg.insert(k.clone(), c.cloned().unwrap_or(Value::Null));
        } else {
            skipped.push(k.clone());
        }
    }
    let seqs: BTreeSet<&String> = confirmed.seqs.keys().chain(visible.seqs.keys()).collect();
    skipped.extend(seqs.into_iter().filter(|k| confirmed.seq_ids(k) != visible.seq_ids(k)).map(|k| format!("seq {k}")));
    if text.is_empty() && reg.is_empty() {
        return None;
    }
    let n = text.len() + reg.len();
    let hidden = json!({ "v": VERSION, "n": n, "text": text, "reg": reg });
    // 실을 patch가 실제로 확정 state를 만드는지 본다(싣지 못한 키만 다를 수 있다).
    let mut check = visible.clone();
    let wrong: Vec<String> = match overlay(&mut check, &hidden) {
        Ok(_) => differing(&check, confirmed).into_iter().filter(|k| !skipped.contains(k)).collect(),
        Err(e) => vec![e],
    };
    if !wrong.is_empty() {
        skipped.push(format!("patch not carried, it does not give the confirmed state: {:?}", &wrong[..wrong.len().min(5)]));
        return None;
    }
    Some(hidden)
}

/// 저장본 meta 한도(호스트의 collab-meta 한도와 같다).
pub const META_LIMIT: usize = 2 * 1024 * 1024;

/// `meta`에 `hidden`을 싣는다. 실은 meta가 `limit` 바이트를 넘으면 싣지 않고 false(그 참가자는 숨은 state 없이
/// 저장본대로 들어온다).
pub fn attach(meta: &mut Value, hidden: Value, limit: usize) -> bool {
    meta["hidden"] = hidden;
    if serde_json::to_vec(meta).map_or(true, |b| b.len() > limit) {
        if let Some(o) = meta.as_object_mut() {
            o.remove("hidden");
        }
        return false;
    }
    true
}

/// `hidden`(meta의 `hidden`, [`hidden_meta`]의 patch)을 `st`에 적용한다. 모두 검사한 뒤에만 적용하고, 검사에서
/// 맞지 않으면 아무것도 바꾸지 않고 까닭을 돌려준다. 적용한 키 수를 돌려준다. 검사를 지난 뒤 적용 중에 실패하면
/// `st`는 일부만 바뀌었을 수 있다(호출하는 쪽은 모두 버릴 사본에 적용한다: 되돌리려고 state를 복제하지 않는다).
pub fn overlay(st: &mut WordDoc, hidden: &Value) -> Result<usize, String> {
    let empty = Map::new();
    let obj = hidden.as_object().ok_or("hidden이 객체가 아니다")?;
    if obj.get("v").and_then(Value::as_u64) != Some(VERSION) {
        return Err(format!("hidden 형식 번호가 {VERSION}이 아니다(옛 형식은 무시한다)"));
    }
    let text = match obj.get("text") {
        None => &empty,
        Some(v) => v.as_object().ok_or("hidden.text가 객체가 아니다")?,
    };
    let reg = match obj.get("reg") {
        None => &empty,
        Some(v) => v.as_object().ok_or("hidden.reg가 객체가 아니다")?,
    };
    let n = obj.get("n").and_then(Value::as_u64).ok_or("hidden.n이 없다")?;
    let count = text.len() + reg.len();
    if count > MAX_KEYS || n != count as u64 {
        return Err(format!("hidden 개수가 맞지 않는다({n} / {count})"));
    }
    let mut ops = Vec::with_capacity(count);
    for (k, v) in text {
        if !text_key(k) {
            return Err(format!("hidden 글 키 형식: {k}"));
        }
        let d: Delta = serde_json::from_value(v.clone()).map_err(|e| format!("hidden 글 {k}: {e}"))?;
        // 지금 글에 그대로 적용되는 delta여야 한다(길이 안, 글자·embed 경계에서만 자름).
        if d.is_empty() {
            return Err(format!("hidden 글 {k}가 비었다"));
        }
        st.text.0.get(k).unwrap_or(&Delta::new()).check_on(&d).map_err(|e| format!("hidden 글 {k}가 지금 글에 맞지 않는다: {e}"))?;
        ops.push(WordOp::Text(TextOp { key: k.clone(), delta: d }));
    }
    for (k, v) in reg {
        if k.is_empty() || k.len() > MAX_KEY_LEN {
            return Err(format!("hidden 레지스터 키 형식: {k}"));
        }
        ops.push(WordOp::Reg(match v {
            Value::Null => RegOp::del(k.clone()),
            v => RegOp::set(k.clone(), v.clone()),
        }));
    }
    // 길이를 맞춰 두었으니 적용은 실패하지 않을 것이다. 그래도 실패하면 처음 상태로 돌린다.
    for op in &ops {
        if let Err(e) = st.apply(op) {
            return Err(format!("hidden을 적용하지 못했다: {e}"));
        }
    }
    Ok(count)
}

/// 단락 맞춤의 Myers 걸음(D) 한도. 바뀐 단락 수가 아니다: 단락 하나가 바뀌면 지우기·넣기 두 걸음이라 2000이면
/// 바뀐 단락 약 1000개까지 맞춘다. 넘으면 가운데를 한 덩어리로 글자 비교하는데, 큰 서식 문서에서는 그 patch가
/// 2MB를 넘어 hidden이 빠지고 wasm 메모리도 270~350MB 늘었다. trace는 (D+1)²칸이라 2000에서 wasm32 약 16.0MB(15.3MiB)다.
/// 500(바뀐 단락 약 250개)으로는 서식 있는 7000단락 문서에서 260단락만 달라도 hidden이 빠졌다. 측정 근거:
/// 작업 노트 collab-notes-1125/word-measure-1214.md(12-14).
const MAX_PARA_EDITS: usize = 2000;

/// 단락 표시 embed(`{"p": ..}`)로 끝나는 op 묶음으로 나눈다(마지막 묶음은 표시 없이 끝날 수 있다).
fn paragraphs(d: &Delta) -> Vec<&[Op]> {
    let ops = d.ops();
    let mut out = Vec::new();
    let mut from = 0;
    for (i, op) in ops.iter().enumerate() {
        if matches!(op, Op::Insert { ins: Insert::Embed(Value::Object(m)), .. } if m.contains_key("p")) {
            out.push(&ops[from..=i]);
            from = i + 1;
        }
    }
    if from < ops.len() {
        out.push(&ops[from..]);
    }
    out
}

/// `a`의 앞에서부터 같은 `b` 짝(Myers, 다른 곳 수 D에 대해 O((N+M)·D), 시간·메모리는 D² 이내). D가 `max_d`를
/// 넘으면 `None`.
fn matches_of<T: PartialEq>(a: &[T], b: &[T], max_d: usize) -> Option<Vec<(usize, usize)>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m) as usize;
    let off = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    // trace[d]: 단계 d를 마친 뒤 대각선 -d..=d의 끝 x.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=(max.min(max_d) as isize) {
        let mut done = false;
        for k in (-d..=d).step_by(2) {
            let i = (k + off) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                done = true;
            }
        }
        trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
        if done {
            // 끝에서 거슬러 오르며 대각선(같은 짝)을 모은다.
            let mut out = Vec::new();
            let (mut x, mut y) = (n, m);
            for d in (1..=d).rev() {
                let k = x - y;
                let prev = &trace[d as usize - 1];
                let at = |k: isize| prev[(k + d - 1) as usize];
                let pk = if k == -d || (k != d && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
                let px = at(pk);
                let py = px - pk;
                // 단계 d의 한 걸음은 (px, py)에서 아래(pk = k + 1) 또는 오른쪽으로 가고, 그 뒤가 대각선이다.
                let (mx, my) = if pk == k + 1 { (px, py + 1) } else { (px + 1, py) };
                while x > mx && y > my {
                    x -= 1;
                    y -= 1;
                    out.push((x as usize, y as usize));
                }
                x = px;
                y = py;
            }
            while x > 0 && y > 0 {
                x -= 1;
                y -= 1;
                out.push((x as usize, y as usize));
            }
            out.reverse();
            return Some(out);
        }
    }
    None
}

/// `a` -> `b`(둘 다 삽입만 있는 글) delta. [`Delta::diff`]와 같은 결과 글을 만들되, 단락 단위로 먼저 맞추고 다른
/// 단락 묶음 안에서만 글자 단위로 비교한다. 그래서 patch 크기와 비교 비용이 실제로 다른 곳에 비례한다(떨어진 두 곳이
/// 달라도 본문 전체를 다시 넣지 않고, 같은 단락은 글자로 펼치지 않는다).
///
/// 단락은 op 슬라이스로 비교하므로 두 delta가 정규형이라고 본다(같은 attrs의 이웃 글은 한 op — `Delta::push`가
/// 합친다). 같은 단락이 다르게 쪼개져 있으면 다른 단락으로 보아 결과는 맞되 patch만 커진다.
fn diff_by_paragraph(a: &Delta, b: &Delta) -> Delta {
    let (pa, pb) = (paragraphs(a), paragraphs(b));
    let pairs = matches_of(&pa, &pb, MAX_PARA_EDITS).unwrap_or_default();
    let len = |ps: &[&[Op]]| ps.iter().flat_map(|p| p.iter()).map(Op::len).sum::<usize>();
    let mut out = Delta::new();
    // 다른 단락 묶음 [ai..aj) -> [bi..bj): 글자 단위로 비교하고 남은 길이는 건너뛴다.
    let gap = |out: &mut Delta, a: &[&[Op]], b: &[&[Op]]| {
        if a.is_empty() && b.is_empty() {
            return;
        }
        let whole = |ps: &[&[Op]]| Delta::from_ops(ps.iter().flat_map(|p| p.iter().cloned()).collect());
        let d = whole(a).diff(&whole(b));
        let rest = len(a) - d.base_len();
        for op in d.ops() {
            out.push(op.clone());
        }
        out.push(Op::Retain { n: rest, attrs: None });
    };
    let (mut i, mut j) = (0, 0);
    for (x, y) in pairs {
        gap(&mut out, &pa[i..x], &pb[j..y]);
        out.push(Op::Retain { n: len(&pa[x..=x]), attrs: None });
        i = x + 1;
        j = y + 1;
    }
    gap(&mut out, &pa[i..], &pb[j..]);
    out.chop()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part() -> Value {
        json!({ "body": { "anchor": "top", "autoFit": false, "inset": null, "next": null, "vert": "horz" }, "kind": "comment" })
    }
    fn mark() -> Value {
        json!({ "p": 1 })
    }
    /// The state read back from the file: one comment, a body, a cell, a header the room no longer has.
    fn visible() -> WordDoc {
        let mut st = WordDoc::default();
        st.reg.0.insert("part:1".into(), part());
        st.text.0.insert("part:1".into(), Delta::new().insert("c", None).insert_embed(mark(), None));
        st.reg.0.insert("cm:2".into(), json!({ "author": "A", "date": "", "initials": "A", "parent": null, "part": 1, "resolved": false }));
        st.text.0.insert("body".into(), Delta::new().insert("ab", None).insert_embed(mark(), None));
        st.text.0.insert("cell:7.3".into(), Delta::new().insert("x", None).insert_embed(mark(), None));
        st.reg.0.insert("part:5".into(), json!({ "kind": "header" }));
        st.text.0.insert("part:5".into(), Delta::new().insert("h", None).insert_embed(mark(), None));
        st
    }
    /// The room's state: a hidden reply (register and text), the body with an anchor the file dropped, a cell
    /// without its last mark, the header gone, a last-section value the file changed.
    fn confirmed() -> WordDoc {
        let mut st = visible();
        st.reg.0.insert("part:9".into(), part());
        st.text.0.insert("part:9".into(), Delta::new().insert("r", None).insert_embed(mark(), None));
        st.reg.0.insert("cm:8".into(), json!({ "author": "A", "date": "", "initials": "A", "parent": 4, "part": 9, "resolved": false }));
        let anchor = json!({ "obj": { "type": "commentStart", "id": 8 } });
        st.text.0.insert("body".into(), Delta::new().insert("a", None).insert_embed(anchor, None).insert("b", None).insert_embed(mark(), None));
        st.text.0.insert("cell:7.3".into(), Delta::new().insert("x", None));
        st.reg.0.remove("part:5");
        st.text.0.remove("part:5");
        st.reg.0.insert("ls:pageW".into(), json!(500.0));
        st
    }

    /// Whatever the file lost or changed is carried and laid back: the joiner's state is the room's.
    #[test]
    fn the_hidden_state_goes_out_and_comes_back() {
        let (c, v) = (confirmed(), visible());
        let mut skipped = Vec::new();
        let h = hidden_meta(&c, &v, &mut skipped).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        let mut joined = v.clone();
        assert_eq!(overlay(&mut joined, &h), Ok(8));
        assert_eq!(differing(&joined, &c), Vec::<String>::new());
        assert_eq!(h["reg"]["part:5"], Value::Null, "a key the room no longer has is taken away");
        assert_eq!(hidden_meta(&v, &v, &mut skipped), None, "nothing differs, nothing carried");
    }

    /// A text the patch cannot carry (here `note:1`, not a text key) is left out and reported; the patch carries the
    /// rest (the check is "the same on the keys it carries").
    #[test]
    fn what_cannot_be_carried_is_reported() {
        let mut c = confirmed();
        c.text.0.insert("note:1".into(), Delta::new().insert("n", None));
        let mut skipped = Vec::new();
        let h = hidden_meta(&c, &visible(), &mut skipped).unwrap();
        assert_eq!(skipped, ["note:1"]);
        assert!(h["text"].get("note:1").is_none());
    }

    /// A tampered or mismatched `hidden` is refused whole: nothing laid on, no panic.
    #[test]
    fn a_wrong_hidden_is_refused_and_changes_nothing() {
        let good = hidden_meta(&confirmed(), &visible(), &mut Vec::new()).unwrap();
        let edit = |f: &dyn Fn(&mut Value)| {
            let mut h = good.clone();
            f(&mut h);
            h
        };
        let with = |k: &str, v: Value| {
            edit(&|h| {
                h["n"] = json!(9);
                h["text"][k] = v.clone();
            })
        };
        let mut bad: Vec<Value> = vec![json!("x"), json!({ "v": 2, "text": {}, "reg": {} })];
        bad.push(edit(&|h| {
            h.as_object_mut().unwrap().remove("v");
        }));
        bad.push(edit(&|h| h["v"] = json!(1)));
        // The unpublished format before the patch (keys missing from the shown state, and `open`).
        bad.push(json!({ "n": 1, "text": { "part:9": { "ops": [{ "insert": "r" }] } }, "reg": {}, "open": [] }));
        bad.push(edit(&|h| h["n"] = json!(2)));
        for k in ["part:09", "part:-1", "part:4294967296", "sty:x", "cell:1", "cell:01.2", "7.3"] {
            bad.push(with(k, json!({ "ops": [{ "insert": "x" }] })));
        }
        // Deltas that do not fit the text they would be laid on.
        bad.push(edit(&|h| h["text"]["cell:7.3"] = json!({ "ops": [{ "retain": 5 }, { "delete": 1 }] })));
        bad.push(with("part:1", json!({ "ops": [{ "retain": 9 }, { "insert": "x" }] })));
        // Cutting an embed in the middle.
        bad.push(with("part:1", json!({ "ops": [{ "retain": 2 }, { "insert": "x" }] })));
        bad.push(edit(&|h| h["text"]["part:9"] = json!("nope")));
        bad.push(edit(&|h| h["text"]["part:9"] = json!({ "ops": [] })));
        bad.push(edit(&|h| {
            h["n"] = json!(9);
            h["reg"]["x".repeat(MAX_KEY_LEN + 1)] = json!(1);
        }));
        bad.push(edit(&|h| h["text"] = json!([])));
        bad.push(edit(&|h| h["reg"] = json!(3)));
        for (i, h) in bad.iter().enumerate() {
            let mut st = visible();
            let before = st.clone();
            assert!(overlay(&mut st, h).is_err(), "case {i}: {h}");
            assert_eq!(st, before, "case {i}: nothing laid on");
        }
    }

    /// Over the meta limit the hidden state is left out and the meta is as before.
    #[test]
    fn a_hidden_state_over_the_limit_is_left_out() {
        let good = hidden_meta(&confirmed(), &visible(), &mut Vec::new()).unwrap();
        let mut meta = json!({ "ids": [1, 2] });
        assert!(!attach(&mut meta, good.clone(), 40));
        assert_eq!(meta, json!({ "ids": [1, 2] }));
        assert!(attach(&mut meta, good.clone(), META_LIMIT));
        assert_eq!(meta["hidden"], good);
    }

    /// A body of some hundred pages whose saved file lacks two comment anchors far apart (as two orphan threads
    /// leave it): the patch carries the two places, not the whole body in between, and stays far under the meta
    /// limit (a plain character diff gives up past its limit and puts the whole middle in).
    #[test]
    fn far_apart_differences_make_a_small_patch() {
        let para = |i: usize| format!("Paragraph {i}: a line of ordinary text that fills a little of a page. ");
        let anchor = |id: u32| json!({ "obj": { "type": "commentStart", "id": id } });
        let (mut seen, mut want) = (Delta::new(), Delta::new());
        for i in 0..5_000 {
            seen = seen.insert(&para(i), None).insert_embed(mark(), None);
            want = want.insert(&para(i), None);
            if i == 10 || i == 4_990 {
                want = want.insert_embed(anchor(i as u32), None);
            }
            want = want.insert_embed(mark(), None);
        }
        let d = diff_by_paragraph(&seen, &want);
        assert_eq!(seen.compose(&d), want);
        let size = serde_json::to_vec(&d).unwrap().len();
        assert!(size < 1_000, "patch of {size} bytes");
        assert!(serde_json::to_vec(&seen.diff(&want)).unwrap().len() > 100_000, "the plain diff is the whole middle");
        let (mut c, mut v) = (WordDoc::default(), WordDoc::default());
        c.text.0.insert("body".into(), want);
        v.text.0.insert("body".into(), seen);
        let h = hidden_meta(&c, &v, &mut Vec::new()).unwrap();
        assert!(serde_json::to_vec(&h).unwrap().len() < 2_000);
    }

    /// A large formatted body whose saved file differs in some 260 paragraphs spread over it (each one costs two
    /// Myers steps, so 520 steps): the paragraphs are still matched, and the hidden state stays small and is
    /// carried. Under a 500-step limit the matching gave up, the plain diff put the whole middle (over 2MB) in and
    /// the hidden state was left out.
    #[test]
    fn many_scattered_differences_in_a_large_formatted_body_are_still_carried() {
        let bold = Some([("b".to_string(), json!(true))].into_iter().collect());
        let words = "ordinary words that fill a line of a page ".repeat(10);
        let anchor = |id: usize| json!({ "obj": { "type": "commentStart", "id": id } });
        let (mut seen, mut want) = (Delta::new(), Delta::new());
        for i in 0..5_200 {
            let head = format!("Paragraph {i}: ");
            seen = seen.insert(&head, bold.clone()).insert(&words, None).insert_embed(mark(), None);
            want = want.insert(&head, bold.clone()).insert(&words, None);
            if i % 20 == 10 {
                want = want.insert_embed(anchor(i), None);
            }
            want = want.insert_embed(mark(), None);
        }
        let (mut c, mut v) = (WordDoc::default(), WordDoc::default());
        c.text.0.insert("body".into(), want);
        v.text.0.insert("body".into(), seen);
        let h = hidden_meta(&c, &v, &mut Vec::new()).unwrap();
        let size = serde_json::to_vec(&h).unwrap().len();
        assert!(size < 100_000, "hidden of {size} bytes");
        let mut meta = json!({ "ids": [1] });
        assert!(attach(&mut meta, h, META_LIMIT));
    }

    /// The limit counts Myers steps and includes its bound: two lists with nothing in common (every element is
    /// removed and added) take exactly `len(a) + len(b)` steps, matched at that limit and not one below it. So
    /// `MAX_PARA_EDITS` lets through `MAX_PARA_EDITS / 2` changed paragraphs.
    #[test]
    fn the_paragraph_limit_counts_steps_and_includes_its_bound() {
        let half = MAX_PARA_EDITS / 2;
        let a: Vec<usize> = (0..half).collect();
        let b: Vec<usize> = (half..2 * half).collect();
        assert_eq!(matches_of(&a, &b, MAX_PARA_EDITS), Some(vec![]));
        assert_eq!(matches_of(&a, &b, MAX_PARA_EDITS - 1), None);
        // Changed elements spread among equal ones: two steps each, the equal ones still matched.
        let c: Vec<usize> = (0..3 * half).map(|i| if i % 3 == 1 { i + 10 * half } else { i }).collect();
        let d: Vec<usize> = (0..3 * half).collect();
        assert_eq!(matches_of(&d, &c, MAX_PARA_EDITS).map(|m| m.len()), Some(2 * half));
        assert_eq!(matches_of(&d, &c, MAX_PARA_EDITS - 1), None);
    }

    /// The paragraph diff gives the same text as the plain one for paragraphs added, removed, changed, moved and
    /// with formatting changed, and when it gives up on matching paragraphs.
    #[test]
    fn the_paragraph_diff_gives_the_target() {
        let bold = Some([("b".to_string(), json!(true))].into_iter().collect());
        let doc = |ps: &[&str]| {
            let mut d = Delta::new();
            for p in ps {
                let (t, attrs) = match p.strip_prefix('*') {
                    Some(t) => (t, bold.clone()),
                    None => (*p, None),
                };
                d = d.insert(t, attrs).insert_embed(mark(), None);
            }
            d
        };
        let cases: Vec<(Vec<&str>, Vec<&str>)> = vec![
            (vec![], vec!["a"]),
            (vec!["a"], vec![]),
            (vec!["a", "b", "c"], vec!["a", "c"]),
            (vec!["a", "c"], vec!["a", "b", "c"]),
            (vec!["a", "b", "c", "d"], vec!["d", "b", "c", "a"]),
            (vec!["one", "two", "three"], vec!["one", "twin", "three"]),
            (vec!["x", "y"], vec!["*x", "y", "z"]),
            (vec!["a", "a", "a", "b"], vec!["b", "a", "a"]),
        ];
        for (a, b) in &cases {
            let (a, b) = (doc(a), doc(b));
            assert_eq!(a.compose(&diff_by_paragraph(&a, &b)), b, "{a:?} -> {b:?}");
            // Without a mark at the end too.
            let (a2, b2) = (a.compose(&Delta::new().retain(a.target_len(), None).insert("tail", None)), b.compose(&Delta::new().retain(b.target_len(), None).insert("end", None)));
            assert_eq!(a2.compose(&diff_by_paragraph(&a2, &b2)), b2);
        }
        let (a, b) = (doc(&["a", "b", "c"]), doc(&["c", "b", "a"]));
        assert_eq!(matches_of(&paragraphs(&a), &paragraphs(&b), 0), None);
        // Random lists of a few paragraphs: the matches found are a common subsequence as long as the longest.
        let mut r: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = |n: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r % n
        };
        let words = ["a", "b", "c", "*a", "dd"];
        for _ in 0..500 {
            let list = |next: &mut dyn FnMut(u64) -> u64| (0..next(8)).map(|_| words[next(5) as usize]).collect::<Vec<_>>();
            let (x, y) = (list(&mut next), list(&mut next));
            let (a, b) = (doc(&x), doc(&y));
            assert_eq!(a.compose(&diff_by_paragraph(&a, &b)), b, "{x:?} -> {y:?}");
            let m = matches_of(&x, &y, usize::MAX).unwrap();
            assert!(m.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1) && m.iter().all(|(i, j)| x[*i] == y[*j]), "{x:?} {y:?} {m:?}");
            let mut lcs = vec![vec![0usize; y.len() + 1]; x.len() + 1];
            for i in (0..x.len()).rev() {
                for j in (0..y.len()).rev() {
                    lcs[i][j] = if x[i] == y[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
                }
            }
            assert_eq!(m.len(), lcs[0][0], "{x:?} {y:?}");
        }
    }

    /// Paragraph matching cost against the D limit (measurement, not run by default):
    /// `cargo test -p wordcraft-collab --release --lib para_match_bench -- --ignored --nocapture`.
    /// A body of 5000 paragraphs whose exactly `k` paragraphs (spread evenly) differ: a changed paragraph is two
    /// Myers steps (one removed, one added), so D is `2k` and the limit `max_d` lets through `max_d / 2` changed
    /// paragraphs.
    #[test]
    #[ignore]
    fn para_match_bench() {
        let para = |i: usize, x: bool| format!("Paragraph {i:05}: a line of ordinary text{} that fills a page. ", if x { " (new)" } else { "" });
        for k in [100, 240, 260, 500, 1000, 2000] {
            let (mut a, mut b) = (Delta::new(), Delta::new());
            for i in 0..5_000 {
                a = a.insert(&para(i, false), None).insert_embed(mark(), None);
                // Exactly k changed: the paragraph where `i * k / 5000` steps up.
                let changed = (i + 1) * k / 5_000 != i * k / 5_000;
                b = b.insert(&para(i, changed), None).insert_embed(mark(), None);
            }
            let (pa, pb) = (paragraphs(&a), paragraphs(&b));
            for max_d in [500, 1000, 2000, 4000] {
                let t = std::time::Instant::now();
                let found = matches_of(&pa, &pb, max_d).is_some();
                let took = t.elapsed().as_secs_f64() * 1e3;
                // trace keeps the 2d + 1 diagonals of each step d it ran: (D + 1)² in all, D = 2k when matched.
                let steps = if found { 2 * k } else { max_d };
                let cells = (steps + 1) * (steps + 1);
                eprintln!(
                    "k {k:>4} max_d {max_d:>4}: matched {found:<5} {took:>7.1} ms, trace {cells} cells ({:.1} MB on wasm32)",
                    (cells * 4) as f64 / 1e6
                );
            }
            let t = std::time::Instant::now();
            let d = diff_by_paragraph(&a, &b);
            let took = t.elapsed().as_secs_f64() * 1e3;
            assert_eq!(a.compose(&d), b);
            eprintln!("k {k:>4} diff_by_paragraph (limit {MAX_PARA_EDITS}): {} KB in {took:.1} ms", serde_json::to_vec(&d).unwrap().len() / 1024);
        }
    }
}
