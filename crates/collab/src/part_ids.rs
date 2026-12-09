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
/// 대체 `parts`: 다시 읽은 문서 `back`의 참조 순서마다 저장한 문서 `saved`의 part 번호를 하나씩 짝짓는다.
/// - 주석의 part는 주석 번호로 짝짓는다(주석 번호는 저장 전후로 같고, 레지스터가 지워져 `saved.parts`에 없는
///   번호여도 된다).
/// - 나머지는 두 번 훑는다: 먼저 종류·글이 같은 것을 모두 짝짓고, 그다음 남은 것끼리 종류로 짝짓는다. 후보는
///   `saved`의 참조 순서대로 앞에서부터 쓴다(다시 읽을 때 글이 바뀌는 part — 잠기지 않은 DATE·TIME 필드 — 가
///   같은 종류의 다른 part 번호를 빼앗지 않게).
/// - 짝이 없으면 쓰지 않은 번호를 준다.
///
/// 이 목록은 `back`의 참조 순서와 길이가 같고 번호가 겹치지 않으니 같은 바이트를 읽은 참가자에게서 [`restore`]가
/// 성공한다. 짝이 틀려도 남은 차이는 숨은 state patch가 맞춘다(patch가 클 뿐 결과는 같다).
pub fn paired_parts(saved: &Document, back: &Document) -> Vec<u32> {
    use std::collections::{HashMap, VecDeque};
    let text = |d: &Document, id: u32| d.plain_text(StoryRef::Part(id));
    let have = order(back);
    let mut out: Vec<Option<u32>> = vec![None; have.len()];
    let mut used: BTreeSet<u32> = BTreeSet::new();
    // 주석: 다시 읽은 주석의 part -> 같은 번호 주석의 저장 때 part.
    let by_comment: BTreeMap<u32, u32> =
        back.comments.iter().filter_map(|(c, b)| saved.comments.get(c).map(|s| (b.part, s.part))).collect();
    for (slot, id) in out.iter_mut().zip(&have) {
        if let Some(&want) = by_comment.get(id)
            && used.insert(want)
        {
            *slot = Some(want);
        }
    }
    // 나머지 후보: saved의 참조 순서, 그다음 참조되지 않은 part(번호 순). 주석이 가져간 번호는 뺀다.
    let mut cands: Vec<u32> = order(saved).into_iter().filter(|id| saved.parts.contains_key(id)).collect();
    let listed: BTreeSet<u32> = cands.iter().copied().collect();
    cands.extend(saved.parts.keys().copied().filter(|id| !listed.contains(id)));
    cands.retain(|id| !used.contains(id));
    let mut exact: HashMap<(wordcraft_doc::PartKind, String), VecDeque<u32>> = HashMap::new();
    let mut loose: HashMap<wordcraft_doc::PartKind, VecDeque<u32>> = HashMap::new();
    for id in cands {
        let kind = saved.parts[&id].kind;
        exact.entry((kind, text(saved, id))).or_default().push_back(id);
        loose.entry(kind).or_default().push_back(id);
    }
    // 큐 앞에서 아직 쓰지 않은 번호를 꺼낸다(다른 큐에서 쓴 번호는 건너뛴다).
    let take = |q: Option<&mut VecDeque<u32>>, used: &mut BTreeSet<u32>| {
        let q = q?;
        while let Some(id) = q.pop_front() {
            if used.insert(id) {
                return Some(id);
            }
        }
        None
    };
    // part가 없는 참조(주석이 아닌데 다시 읽은 문서에 part가 없는 경우)는 종류를 몰라 짝짓지 않는다.
    let kinds: Vec<Option<wordcraft_doc::PartKind>> = have.iter().map(|id| back.parts.get(id).map(|p| p.kind)).collect();
    for ((slot, id), kind) in out.iter_mut().zip(&have).zip(&kinds) {
        if slot.is_none()
            && let Some(kind) = kind
        {
            *slot = take(exact.get_mut(&(*kind, text(back, *id))), &mut used);
        }
    }
    for (slot, kind) in out.iter_mut().zip(&kinds) {
        if slot.is_none()
            && let Some(kind) = kind
        {
            *slot = take(loose.get_mut(kind), &mut used);
        }
    }
    let mut spare = (1..=u32::MAX).rev().filter(|n| !saved.parts.contains_key(n) && !used.contains(n));
    out.into_iter().zip(have).map(|(slot, id)| slot.or_else(|| spare.next()).unwrap_or(id)).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use wordcraft_doc::{Comment, PartKind};

    /// A comment whose part the read-back document lacks gets an unused number, not a panic; the other comment
    /// still pairs by its comment number.
    #[test]
    fn a_comment_without_its_part_on_reading_back_gets_a_spare_number() {
        let mut saved = Document::default();
        let a = saved.add_part(PartKind::Comment, Vec::new());
        let b = saved.add_part(PartKind::Comment, Vec::new());
        saved.comments.insert(1, Comment { part: a, ..Default::default() });
        saved.comments.insert(2, Comment { part: b, ..Default::default() });
        let mut back = Document::default();
        let kept = back.add_part(PartKind::Comment, Vec::new());
        back.comments.insert(1, Comment { part: 77, ..Default::default() });
        back.comments.insert(2, Comment { part: kept, ..Default::default() });
        let got = paired_parts(&saved, &back);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], a, "comment 1 pairs by its number even without its part");
        assert_eq!(got[1], b);
        // A comment the saved document lacks, with no part on reading back either: an unused number.
        back.comments.insert(3, Comment { part: 99, ..Default::default() });
        let got = paired_parts(&saved, &back);
        assert_eq!(got.len(), 3);
        assert!(!saved.parts.contains_key(&got[2]) && got[2] != a && got[2] != b);
    }
}
