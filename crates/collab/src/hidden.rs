//! 보이지 않는 state를 저장본과 함께 넘긴다.
//!
//! 저장본(docx)은 보이는 문서라서 state의 일부가 빠진다: 부모 메모가 지워져 숨긴 답글의 레지스터와 글, 누가
//! 동시에 지워 레지스터 없이 남은 part 글. 이 값이 나중에 다른 길(남의 편집, 그 글을 기준으로 한 op)로 다시
//! 쓰이면 저장본으로 들어온 참가자만 그 값을 몰라 갈라진다. 그래서 저장할 때 확정 state와 보이는 문서로 다시
//! 만든 state의 차이를 meta에 싣고([`hidden_meta`]), 들어올 때 state에 덮는다([`overlay`]).
//!
//! 싣는 것은 보이는 문서로 만든 state에 없는 키뿐이고, 키는 `part:<번호>`(글·레지스터)와 `cm:<번호>`(레지스터)
//! 만이다. 또 동시 편집으로 단락 끝 표시 없이 끝난 글(본문·part·칸)은 보이는 문서가 끝에 단락 표시를 하나 더하므로,
//! 그 키를 `open`에 적어 들어올 때 그 표시를 뺀다. 덮을 때는 키 형식·개수·값 모양과 한 part를 두 메모가 쓰지 않는지, 메모가 가리키는 part가 메모 part인지를 모두 검사하고, 하나라도 맞지 않으면
//! 아무것도 덮지 않는다. 이미 있는 키는 덮지 않는다.

use craft_collab_ot::text::{Delta, Insert, Op};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use crate::state::WordDoc;

/// 한 번에 덮을 수 있는 키 수(조작된 meta 방어).
const MAX_KEYS: usize = 100_000;

fn number(key: &str, prefix: &str) -> Option<u32> {
    let n = key.strip_prefix(prefix)?;
    // 앞의 0, 부호, 공백이 없는 십진수만(같은 번호를 다른 키로 쓰지 못하게).
    if n.is_empty() || (n.len() > 1 && n.starts_with('0')) || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// 단락 끝 표시를 뺄 수 있는 글 키: 본문, `part:<번호>`, 표 칸(`<행 id>.<열 id>`).
fn open_key(k: &str) -> bool {
    k == "body"
        || number(k, "part:").is_some()
        || k.split_once('.').is_some_and(|(r, c)| number(r, "").is_some() && number(c, "").is_some())
}

/// 속성 없는 단락 끝 표시(끝 표시 없는 글을 투영할 때 더해지는 것).
fn bare_mark(op: &Op) -> bool {
    matches!(op, Op::Insert { ins: Insert::Embed(v), attrs: None } if *v == json!({ "p": 1 }))
}

/// `visible`이 `confirmed` 끝에 속성 없는 단락 끝 표시 하나를 더한 것인가.
fn opened(confirmed: &Delta, visible: &Delta) -> bool {
    match visible.ops().split_last() {
        Some((last, rest)) => bare_mark(last) && Delta::from_ops(rest.to_vec()) == *confirmed,
        None => false,
    }
}

/// `confirmed`(방의 확정 state)에 있고 `visible`(저장본 문서로 다시 만든 state)에 없는 `part:`·`cm:` 키.
/// 그리고 단락 끝 표시 없이 끝나 보이는 문서에서 표시가 더해진 글 키(`open`).
/// 없으면 `None`. 다른 키가 다르면 싣지 않고 그 키를 `skipped`에 적는다.
pub fn hidden_meta(confirmed: &WordDoc, visible: &WordDoc, skipped: &mut Vec<String>) -> Option<Value> {
    let mut text = Map::new();
    let mut open = Vec::new();
    for (k, d) in &confirmed.text.0 {
        if d.is_empty() {
            continue;
        }
        if let Some(v) = visible.text.0.get(k).filter(|v| !v.is_empty()) {
            if v != d {
                if open_key(k) && opened(d, v) {
                    open.push(Value::String(k.clone()));
                } else {
                    skipped.push(k.clone());
                }
            }
            continue;
        }
        if number(k, "part:").is_some() {
            text.insert(k.clone(), serde_json::to_value(d).ok()?);
        } else {
            skipped.push(k.clone());
        }
    }
    let mut reg = Map::new();
    for (k, v) in &confirmed.reg.0 {
        if visible.reg.0.contains_key(k) {
            continue;
        }
        if number(k, "part:").is_some() || number(k, "cm:").is_some() {
            reg.insert(k.clone(), v.clone());
        } else {
            skipped.push(k.clone());
        }
    }
    if text.is_empty() && reg.is_empty() && open.is_empty() {
        return None;
    }
    let n = text.len() + reg.len() + open.len();
    Some(json!({ "n": n, "text": text, "reg": reg, "open": open }))
}

/// 저장본 meta 한도(호스트의 collab-meta 한도와 같다).
pub const META_LIMIT: usize = 2 * 1024 * 1024;

/// `meta`에 `hidden`을 싣는다. 실은 meta가 `limit` 바이트를 넘으면 싣지 않고 false(그 참가자는 지금처럼 숨은
/// state 없이 들어온다).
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

/// `hidden`(meta의 `hidden`)을 `st`에 덮는다. 모두 검사한 뒤에만 덮고, 맞지 않으면 아무것도 바꾸지 않고 까닭을
/// 돌려준다. 덮은 키 수를 돌려준다.
pub fn overlay(st: &mut WordDoc, hidden: &Value) -> Result<usize, String> {
    let empty = Map::new();
    let obj = hidden.as_object().ok_or("hidden이 객체가 아니다")?;
    let text = match obj.get("text") {
        None => &empty,
        Some(v) => v.as_object().ok_or("hidden.text가 객체가 아니다")?,
    };
    let reg = match obj.get("reg") {
        None => &empty,
        Some(v) => v.as_object().ok_or("hidden.reg가 객체가 아니다")?,
    };
    let open: &[Value] = match obj.get("open") {
        None => &[],
        Some(v) => v.as_array().ok_or("hidden.open이 배열이 아니다")?,
    };
    let n = obj.get("n").and_then(Value::as_u64).ok_or("hidden.n이 없다")?;
    let count = text.len() + reg.len() + open.len();
    if count > MAX_KEYS || n != count as u64 {
        return Err(format!("hidden 개수가 맞지 않는다({n} / {count})"));
    }
    let mut texts = Vec::with_capacity(text.len());
    for (k, v) in text {
        number(k, "part:").ok_or_else(|| format!("hidden 글 키 형식: {k}"))?;
        if st.text.0.get(k).is_some_and(|d| !d.is_empty()) {
            return Err(format!("이미 있는 글을 덮으려 한다: {k}"));
        }
        let d: Delta = serde_json::from_value(v.clone()).map_err(|e| format!("hidden 글 {k}: {e}"))?;
        // 문서 글은 삽입만으로 된 delta다.
        if d.is_empty() || d.base_len() != 0 {
            return Err(format!("hidden 글 {k}가 문서 글이 아니다"));
        }
        texts.push((k.clone(), d));
    }
    let mut opens = BTreeSet::new();
    for k in open {
        let k = k.as_str().filter(|k| open_key(k)).ok_or_else(|| format!("hidden.open 키 형식: {k}"))?;
        // 있는 글이고 속성 없는 단락 끝 표시로 끝나야 한다(그 표시만 뺀다). 같은 키를 두 번 빼지 않는다.
        let ends = st.text.0.get(k).and_then(|d| d.ops().last()).is_some_and(bare_mark);
        if !ends || text.contains_key(k) || !opens.insert(k.to_string()) {
            return Err(format!("hidden.open {k}의 끝 표시를 뺄 수 없다"));
        }
    }
    let mut used: BTreeSet<u64> = st
        .reg
        .0
        .iter()
        .filter(|(k, _)| k.starts_with("cm:"))
        .filter_map(|(_, v)| v.get("part").and_then(Value::as_u64))
        .collect();
    for (k, v) in reg {
        if st.reg.0.contains_key(k) {
            return Err(format!("이미 있는 레지스터를 덮으려 한다: {k}"));
        }
        let o = v.as_object().ok_or_else(|| format!("hidden 레지스터 {k}가 객체가 아니다"))?;
        if number(k, "part:").is_some() {
            o.get("kind").and_then(Value::as_str).ok_or_else(|| format!("hidden part {k}에 kind가 없다"))?;
        } else if number(k, "cm:").is_some() {
            let part = o.get("part").and_then(Value::as_u64).filter(|p| u32::try_from(*p).is_ok()).ok_or_else(|| format!("hidden 메모 {k}에 part가 없다"))?;
            // 한 part를 두 메모가 쓰면 안 된다(이미 있는 메모나 다른 숨은 메모가 쓰는 part). part 레지스터 자체는
            // 없어도(방에서 지워진 채 남은 메모) 있어도(숨은 답글의 part가 보이는 state에 남음) 된다.
            if !used.insert(part) {
                return Err(format!("hidden 메모 {k}의 part {part}를 다른 메모가 쓴다"));
            }
            // part 레지스터가 있으면 메모 part여야 한다(각주·머리글 part를 메모 글로 쓰지 못하게).
            let pk = crate::ops::part_key(part as u32);
            if let Some(pr) = reg.get(&pk).or_else(|| st.reg.0.get(&pk))
                && pr.get("kind").and_then(Value::as_str) != Some("comment")
            {
                return Err(format!("hidden 메모 {k}의 part {part}가 메모 part가 아니다"));
            }
            match o.get("parent") {
                None | Some(Value::Null) => {}
                Some(p) if p.as_u64().is_some() => {}
                Some(_) => return Err(format!("hidden 메모 {k}의 parent 형식")),
            }
        } else {
            return Err(format!("hidden 레지스터 키 형식: {k}"));
        }
    }
    for k in opens {
        if let Some(d) = st.text.0.get_mut(&k) {
            let ops = d.ops();
            *d = Delta::from_ops(ops[..ops.len() - 1].to_vec());
        }
    }
    for (k, d) in texts {
        st.text.0.insert(k, d);
    }
    for (k, v) in reg {
        st.reg.0.insert(k.clone(), v.clone());
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part() -> Value {
        json!({ "body": { "anchor": "top", "autoFit": false, "inset": null, "next": null, "vert": "horz" }, "kind": "comment" })
    }
    fn reply(part: u32) -> Value {
        json!({ "author": "A", "date": "", "initials": "A", "parent": 4, "part": part, "resolved": false })
    }
    fn good() -> Value {
        json!({ "n": 3, "text": { "part:9": { "ops": [{ "insert": "r" }, { "insert": { "p": 1 } }] } }, "reg": { "part:9": part(), "cm:8": reply(9) } })
    }
    fn base() -> WordDoc {
        let mut st = WordDoc::default();
        st.reg.0.insert("part:1".into(), part());
        st.text.0.insert("part:1".into(), Delta::new().insert("c", None));
        st.reg.0.insert("cm:2".into(), json!({ "author": "A", "date": "", "initials": "A", "parent": null, "part": 1, "resolved": false }));
        st
    }

    /// What the confirmed state has and the shown document's state does not: carried and laid back the same.
    #[test]
    fn the_hidden_state_goes_out_and_comes_back() {
        let visible = base();
        let mut confirmed = base();
        overlay(&mut confirmed, &good()).unwrap();
        let mut skipped = Vec::new();
        let h = hidden_meta(&confirmed, &visible, &mut skipped).unwrap();
        assert!(skipped.is_empty());
        let mut joined = base();
        assert_eq!(overlay(&mut joined, &h), Ok(3));
        assert_eq!(joined, confirmed);
        assert_eq!(hidden_meta(&visible, &visible, &mut skipped), None, "nothing hidden, nothing carried");
    }

    /// Text that lost its last paragraph mark to simultaneous editing gets one back in the shown document;
    /// the key is carried in `open` and that mark comes off again, only that one.
    #[test]
    fn an_unterminated_text_comes_back_unterminated() {
        let mark = || json!({ "p": 1 });
        let mut confirmed = base();
        confirmed.text.0.insert("body".into(), Delta::new().insert("a", None).insert_embed(mark(), None).insert("b", None));
        confirmed.text.0.insert("7.3".into(), Delta::new().insert("x", None));
        let mut visible = confirmed.clone();
        for k in ["body", "7.3"] {
            let d = visible.text.0.get_mut(k).unwrap();
            *d = d.clone().insert_embed(mark(), None);
        }
        let mut skipped = Vec::new();
        let h = hidden_meta(&confirmed, &visible, &mut skipped).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(h["open"], json!(["7.3", "body"]));
        let mut joined = visible.clone();
        assert_eq!(overlay(&mut joined, &h), Ok(2));
        assert_eq!(joined, confirmed);

        // A mark with properties is a real paragraph end: not taken for a lost one.
        let mut styled = visible.clone();
        let mut a = craft_collab_ot::text::Attrs::new();
        a.insert("align".into(), json!("center"));
        let d = Delta::new().insert("a", None).insert_embed(mark(), None).insert("b", None).insert_embed(mark(), Some(a));
        styled.text.0.insert("body".into(), d);
        let h = hidden_meta(&confirmed, &styled, &mut skipped).unwrap();
        assert_eq!(h["open"], json!(["7.3"]));
        assert_eq!(skipped, ["body"]);
    }

    /// A tampered or mismatched `hidden` is refused whole: nothing laid on, no panic, no shown part overwritten.
    #[test]
    fn a_wrong_hidden_is_refused_and_changes_nothing() {
        let mut bad: Vec<Value> = Vec::new();
        let edit = |f: &dyn Fn(&mut Value)| {
            let mut h = good();
            f(&mut h);
            h
        };
        bad.push(json!("x"));
        bad.push(json!({ "text": {}, "reg": {} }));
        bad.push(edit(&|h| h["n"] = json!(2)));
        bad.push(edit(&|h| {
            h["n"] = json!(4);
            h["text"]["body"] = json!({ "ops": [{ "insert": "x" }] });
        }));
        bad.push(edit(&|h| {
            h["n"] = json!(4);
            h["text"]["part:09"] = json!({ "ops": [{ "insert": "x" }] });
        }));
        bad.push(edit(&|h| {
            h["n"] = json!(4);
            h["text"]["part:1"] = json!({ "ops": [{ "insert": "x" }] });
        }));
        bad.push(edit(&|h| {
            h["n"] = json!(4);
            h["reg"]["part:1"] = part();
        }));
        bad.push(edit(&|h| h["text"]["part:9"] = json!({ "ops": [{ "retain": 3 }, { "insert": "x" }] })));
        bad.push(edit(&|h| h["text"]["part:9"] = json!("nope")));
        bad.push(edit(&|h| h["reg"]["cm:8"] = reply(1)));
        bad.push(edit(&|h| h["reg"]["cm:8"]["parent"] = json!("4")));
        bad.push(edit(&|h| {
            h["n"] = json!(4);
            h["reg"]["sty:x"] = json!({});
        }));
        bad.push(edit(&|h| h["reg"]["part:9"] = json!({ "body": {} })));
        bad.push(edit(&|h| h["text"] = json!([])));
        bad.push(edit(&|h| h["reg"]["part:9"]["kind"] = json!("footnote")));
        for open in [json!(["part:1"]), json!(["body"]), json!(["sty:x"]), json!([3]), json!("part:1")] {
            bad.push(edit(&|h| {
                h["n"] = json!(4);
                h["open"] = open.clone();
            }));
        }
        for (i, h) in bad.iter().enumerate() {
            let mut st = base();
            let before = st.clone();
            assert!(overlay(&mut st, h).is_err(), "case {i}: {h}");
            assert_eq!(st, before, "case {i}: nothing laid on");
        }
    }

    /// Over the meta limit the hidden state is left out and the meta is as before.
    #[test]
    fn a_hidden_state_over_the_limit_is_left_out() {
        let mut meta = json!({ "ids": [1, 2] });
        assert!(!attach(&mut meta, good(), 40));
        assert_eq!(meta, json!({ "ids": [1, 2] }));
        assert!(attach(&mut meta, good(), META_LIMIT));
        assert_eq!(meta["hidden"], good());
    }
}
