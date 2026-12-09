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
use craft_collab_ot::text::{Delta, TextOp};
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
            text.insert(k.clone(), serde_json::to_value(v.diff(c)).ok()?);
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

/// `hidden`(meta의 `hidden`, [`hidden_meta`]의 patch)을 `st`에 적용한다. 모두 검사한 뒤에만 적용하고, 맞지 않으면
/// 아무것도 바꾸지 않고 까닭을 돌려준다. 적용한 키 수를 돌려준다.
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
    let before = st.clone();
    for op in &ops {
        if let Err(e) = st.apply(op) {
            *st = before;
            return Err(format!("hidden을 적용하지 못했다: {e}"));
        }
    }
    Ok(count)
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
}
