//! 저장본을 다시 읽으면 part id(머리글·바닥글·각주·미주·글상자·주석 글)가 새로 매겨지고, 주석에는 저장할 때
//! 정해진 `durableId`·`dateUtc`가 붙는다. 방의 다른 참가자는 원래 id로 op를 보내므로 늦게 들어오거나 다시 연
//! 참가자에게는 그 편집이 들어가지 않는다. 그래서 저장할 때 참조 순서대로 part id와 주석의 두 값을 `meta`에 적어
//! 두고([`snapshot_meta`]), 다시 읽은 문서를 그 값으로 되돌린다([`restore`]).
//!
//! 참조 순서는 번호와 상관없이 정해진다: 주석(번호 순, 저장본에서도 주석 번호는 그대로다), 구역마다 머리글·바닥글,
//! 그다음 본문과 이미 찾은 part를 차례로 읽으며 만나는 각주·미주 참조와 글상자(그룹 안 포함), 글상자의 다음 글상자.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use wordcraft_doc::{Block, Document, InlineObject, StoryRef};

/// 참조 순서로 늘어놓은 part id(처음 만난 것만).
fn order(doc: &Document) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |id: u32, out: &mut Vec<u32>, any: bool| {
        if (any || doc.parts.contains_key(&id)) && seen.insert(id) {
            out.push(id);
        }
    };
    // 주석의 part는 문서에 없어도 센다: 주석은 빈 주석으로 저장되고 다시 읽으면 새 part를 받으므로(동시 편집으로
    // 주석의 part 레지스터만 지워진 경우), 그 part도 저장 때의 번호로 되돌려야 참조 수가 맞는다.
    for c in doc.comments.values() {
        add(c.part, &mut out, true);
    }
    for (_, s) in doc.sections() {
        for h in [s.headers, s.footers] {
            for id in [h.default, h.first, h.even].into_iter().flatten() {
                add(id, &mut out, false);
            }
        }
    }
    // 본문, 그다음 찾은 part를 찾은 순서대로 읽는다(읽으면서 늘어난다).
    let mut i = 0;
    loop {
        let story = match i {
            0 => StoryRef::Body,
            n => match out.get(n - 1) {
                Some(id) => StoryRef::Part(*id),
                None => break,
            },
        };
        i += 1;
        let mut found = Vec::new();
        for path in doc.para_paths(story) {
            let Some(p) = doc.para(story, &path) else { continue };
            for o in &p.objects {
                match o {
                    InlineObject::NoteRef { id, .. } => found.push(*id),
                    o => found.extend(o.text_boxes()),
                }
            }
        }
        if let StoryRef::Part(id) = story {
            found.extend(doc.parts.get(&id).and_then(|p| p.body.next));
        }
        for id in found {
            add(id, &mut out, false);
        }
    }
    out
}

/// 저장본과 함께 둘 값: `parts`(참조 순서의 part id), `comments`(주석 번호 -> 저장 전 `durableId`·`dateUtc`).
pub fn snapshot_meta(doc: &Document) -> Value {
    let comments: Map<String, Value> =
        doc.comments.iter().map(|(id, c)| (id.to_string(), json!({ "durableId": c.durable_id, "dateUtc": c.date_utc }))).collect();
    json!({ "parts": order(doc), "comments": comments })
}

/// 다시 읽은 문서를 저장 때의 part id와 주석 값으로 되돌린다. `meta`에 목록이 없거나(옛 저장본) 참조 수가
/// 맞지 않으면 part는 그대로 둔다. part를 되돌렸으면 true.
pub fn restore(doc: &mut Document, meta: &Value) -> bool {
    if let Some(m) = meta.get("comments").and_then(Value::as_object) {
        for (id, c) in doc.comments.iter_mut() {
            if let Some(v) = m.get(&id.to_string()) {
                c.durable_id = v.get("durableId").and_then(Value::as_str).map(str::to_string);
                c.date_utc = v.get("dateUtc").and_then(Value::as_str).map(str::to_string);
            }
        }
    }
    let Some(want) = meta.get("parts").and_then(Value::as_array) else { return false };
    let want: Vec<u32> = want.iter().filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok())).collect();
    let have = order(doc);
    if want.len() != have.len() || want.iter().collect::<BTreeSet<_>>().len() != want.len() {
        return false;
    }
    let mut map: BTreeMap<u32, u32> = have.into_iter().zip(want.iter().copied()).collect();
    // 참조되지 않는 part는 되돌린 id와 겹치지 않는 번호로 옮긴다.
    let taken: BTreeSet<u32> = want.into_iter().collect();
    let mut spare = (1..=u32::MAX).rev().filter(|n| !taken.contains(n) && !doc.parts.contains_key(n));
    for id in doc.parts.keys() {
        if !map.contains_key(id) && taken.contains(id) {
            map.insert(*id, spare.next().unwrap_or(*id));
        }
    }
    remap(doc, &map);
    true
}

/// [`restore`]가 참조 수가 맞지 않아 실패할 때(파일이 담지 못하는 참조: 각주 안 각주 참조 등) 저장하는 쪽이 쓰는
/// 대체 `parts`: 다시 읽은 문서 `back`의 참조 순서마다 저장한 문서 `saved`의 part를 종류·글이 같은 것, 없으면 종류가
/// 같은 것 순으로 하나씩 짝짓고, 짝이 없으면 `saved`에 없는 번호를 준다. 이 목록은 `back`의 참조 순서와 길이가
/// 같으니 같은 바이트를 읽은 참가자에게서 [`restore`]가 성공한다. 짝이 틀려도 남은 차이는 숨은 state patch가
/// 맞춘다(patch가 클 뿐 결과는 같다).
pub fn paired_parts(saved: &Document, back: &Document) -> Vec<u32> {
    let text = |d: &Document, id: u32| d.plain_text(StoryRef::Part(id));
    let mut free: Vec<(u32, wordcraft_doc::PartKind, String)> = saved.parts.iter().map(|(id, p)| (*id, p.kind, text(saved, *id))).collect();
    let mut spare = (1..=u32::MAX).rev().filter(|n| !saved.parts.contains_key(n));
    order(back)
        .into_iter()
        .map(|id| {
            let kind = back.parts[&id].kind;
            let t = text(back, id);
            let at = free.iter().position(|(_, k, x)| *k == kind && *x == t).or_else(|| free.iter().position(|(_, k, _)| *k == kind));
            match at {
                Some(i) => free.swap_remove(i).0,
                None => spare.next().unwrap_or(id),
            }
        })
        .collect()
}

/// part id를 참조하는 모든 자리와 `parts`의 키를 `map`대로 바꾼다.
fn remap(doc: &mut Document, map: &BTreeMap<u32, u32>) {
    let to = |id: u32| map.get(&id).copied().unwrap_or(id);
    let to_opt = |id: &mut Option<u32>| {
        if let Some(i) = id {
            *i = to(*i);
        }
    };
    doc.parts = std::mem::take(&mut doc.parts).into_iter().map(|(id, mut p)| {
        to_opt(&mut p.body.next);
        (to(id), p)
    }).collect();
    for c in doc.comments.values_mut() {
        c.part = to(c.part);
    }
    let sect = |s: &mut wordcraft_doc::SectionProps| {
        for h in [&mut s.headers, &mut s.footers] {
            to_opt(&mut h.default);
            to_opt(&mut h.first);
            to_opt(&mut h.even);
        }
    };
    for b in doc.body.iter_mut() {
        if matches!(&**b, Block::Para(p) if p.section.is_some())
            && let Block::Para(p) = std::sync::Arc::make_mut(b)
            && let Some(s) = p.section.as_mut()
        {
            sect(s);
        }
    }
    sect(&mut doc.last_section);
    let wants = |o: &InlineObject| matches!(o, InlineObject::NoteRef { .. }) || !o.text_boxes().is_empty();
    doc.objects_mut(&wants, &mut |o| {
        if let InlineObject::NoteRef { id, .. } = o {
            *id = to(*id);
        }
        for slot in o.text_box_slots() {
            to_opt(slot);
        }
    });
}
