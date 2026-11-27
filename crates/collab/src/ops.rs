//! 엔진 `Document`와 동시 편집 상태(`WordDoc`) 사이의 다리: 처음 상태 만들기, 편집 한 번의 차분 뽑기,
//! 확정·원격 op 적용.
//!
//! 불변식: 상태(`WordDoc`)의 투영 == 엔진 문서. 로컬 편집은 `diff_docs`로 op를 뽑아 상태에도 적용하고,
//! 원격 op는 `apply_ops`가 상태에 적용한 뒤 바뀐 스토리를 문서에 다시 투영한다.

use craft_collab_ot::core::Doc;
use craft_collab_ot::reg::RegOp;
use wordcraft_doc::{Blocks, Document, Part};

use crate::revs::Revs;
use crate::sections;
use crate::state::{Counter, IdGen, WordDoc, WordOp};
use crate::story::{table_ids, StoryError};
use crate::tables::{diff_story, project_story_with, Ctx};
use serde_json::Value;

pub fn part_key(id: u32) -> String {
    format!("part:{id}")
}

fn part_meta(p: &Part) -> Value {
    serde_json::json!({ "kind": p.kind, "body": p.body })
}

/// 편집 전후의 차이를 op 목록으로 뽑는다(바뀐 게 없으면 빈 목록). `st`는 편집 전 문서의 상태.
/// 새 표·행·칸 id는 `ids`에서 꺼낸다. 상태와 문서가 어긋나 있으면 오류(호출한 쪽이 다시 열어야 한다).
pub fn diff_docs(st: &WordDoc, before: &Document, after: &Document, ids: &mut dyn IdGen) -> Result<Vec<WordOp>, String> {
    diff_docs_with(st, before, after, ids, false)
}

/// `full`이면 `before`는 비어 있다고 보고 본문 밖 정보도 모두 낸다(처음 상태 만들기).
fn diff_docs_with(st: &WordDoc, before: &Document, after: &Document, ids: &mut dyn IdGen, full: bool) -> Result<Vec<WordOp>, String> {
    // 변경 추적: 번호가 아직 없는 것(처음 상태 만들기)은 문서 순서대로 새 번호를 뽑는다.
    let ra = Revs::from_ids(revision_ids(before, after, ids));
    let mut ctx = Ctx { st, ids, out: Vec::new(), rb: Revs::of_doc(before), ra };
    diff_story(&mut ctx, "body", &before.body, &after.body)?;
    for (id, p) in &after.parts {
        let key = part_key(*id);
        match before.parts.get(id) {
            None => {
                ctx.out.push(WordOp::Reg(RegOp::set(key.clone(), part_meta(p))));
                diff_story(&mut ctx, &key, &[], &p.blocks)?;
            }
            Some(b) => {
                if part_meta(b) != part_meta(p) {
                    ctx.out.push(WordOp::Reg(RegOp::set(key.clone(), part_meta(p))));
                }
                diff_story(&mut ctx, &key, &b.blocks, &p.blocks)?;
            }
        }
    }
    for (id, b) in &before.parts {
        if !after.parts.contains_key(id) {
            let key = part_key(*id);
            diff_story(&mut ctx, &key, &b.blocks, &[])?;
            ctx.out.push(WordOp::Reg(RegOp::del(key)));
        }
    }
    let (rb, ra) = (ctx.rb.clone(), ctx.ra.clone());
    sections::diff(before, after, full, (&rb, &ra), &mut ctx.out);
    Ok(ctx.out)
}

/// 문서의 변경 추적 번호들(위치 순서). 번호가 없는 것(0)은 `before`에 같은 내용(종류·글쓴이·날짜·이동 이름)의 변경이
/// 있으면 그 번호를 이어받고(저장본을 다시 열었을 때), 없으면 `ids`에서 새로 뽑는다.
pub(crate) fn revision_ids(before: &Document, after: &Document, ids: &mut dyn IdGen) -> Vec<u64> {
    let mut free: Vec<(u64, &wordcraft_doc::Revision)> = before.revisions.iter().filter(|r| r.id != 0).map(|r| (r.id, r)).collect();
    let same = |a: &wordcraft_doc::Revision, b: &wordcraft_doc::Revision| {
        a.kind == b.kind && a.author == b.author && a.date == b.date && a.move_name == b.move_name
    };
    after
        .revisions
        .iter()
        .map(|r| {
            if r.id != 0 {
                return r.id;
            }
            match free.iter().position(|(_, b)| same(b, r)) {
                Some(i) => free.remove(i).0,
                None => ids.next_id(),
            }
        })
        .collect()
}

/// 문서를 열 때의 확정 상태. 모든 참가자가 같은 파일에서 같은 id를 얻도록 결정적이다(1부터 차례로).
pub fn state_of(doc: &Document) -> Result<WordDoc, String> {
    let mut st = WordDoc::default();
    let empty = Document::default();
    let ops = diff_docs_with(&st, &empty, doc, &mut Counter(0), true)?;
    for op in &ops {
        st.apply(op).map_err(|e| e.to_string())?;
    }
    Ok(st)
}

fn reuse(old: &Blocks, new: Blocks) -> Blocks {
    // 앞뒤로 같은 블록은 옛 Arc를 그대로 쓴다(레이아웃 캐시가 살아 있다).
    let mut new = new;
    let n = old.len().min(new.len());
    let mut pre = 0;
    while pre < n && *old[pre] == *new[pre] {
        new[pre] = old[pre].clone();
        pre += 1;
    }
    let mut suf = 0;
    while suf < n - pre && *old[old.len() - 1 - suf] == *new[new.len() - 1 - suf] {
        let (o, nw) = (old.len() - 1 - suf, new.len() - 1 - suf);
        new[nw] = old[o].clone();
        suf += 1;
    }
    new
}

/// op들을 상태에 적용하고, 문서의 스토리를 상태에 맞게 다시 투영한다(바뀐 블록만 바뀐다).
pub fn apply_ops(st: &mut WordDoc, doc: &mut Document, ops: &[WordOp]) -> Result<(), StoryError> {
    // 본문·부분 스토리의 글 편집은 바뀐 문단만 다시 투영한다. 다른 종류가 하나라도 있으면 전체를 다시 투영한다.
    // 변경 추적 목록이 바뀌면 글 속 표지가 가리키는 위치도 다시 정해야 하니 전체를 다시 투영한다.
    let mut full = ops.iter().any(|op| matches!(op, WordOp::Reg(r) if r.key.starts_with("rv:")));
    // 본문 밖 정보는 그 키가 바뀐 때만 다시 투영한다(스토리보다 먼저: 변경 추적 위치가 거기서 정해진다).
    let sections_touched = ops.iter().any(|op| matches!(op, WordOp::Reg(r) if sections::is_section_key(&r.key)));
    // 시험에서는 증분 결과를 전체 투영과 견준다(들어올 때 이미 같았던 경우만: 정규화 차이는 증분이 만든 것이 아니다).
    #[cfg(test)]
    let was_same = doc.body.len() < 2000 && {
        let mut whole = doc.clone();
        sync_stories(st, &mut whole).is_ok() && whole.body == doc.body && whole.parts == doc.parts
    };
    for op in ops {
        st.apply(op).map_err(|e| StoryError::Bad(e.to_string()))?;
        if full {
            continue;
        }
        match op {
            WordOp::Text(t) if incremental(st, doc, &t.key, &t.delta).is_some() => {
                #[cfg(test)]
                if was_same {
                    let mut whole = doc.clone();
                    sync_stories(st, &mut whole)?;
                    if !(whole.body == doc.body && whole.parts == doc.parts) {
                        let i = whole.body.iter().zip(doc.body.iter()).position(|(a, b)| a != b);
                        panic!("증분 투영이 전체 투영과 다르다: {} {} vs {} 첫 차이 {:?}\ndelta {:?}\nstory {:?}\n증분 {:?}", t.key, whole.body.len(), doc.body.len(), i, t.delta, st.story(&t.key), doc.body.iter().map(|b| match &**b { wordcraft_doc::Block::Para(p) => p.text.clone(), _ => "T".into() }).collect::<Vec<_>>());
                    }
                }
            }
            _ => full = true,
        }
    }
    if sections_touched {
        sections::project(st, doc)?;
    }
    if full {
        sync_stories(st, doc)?;
    }
    Ok(())
}

/// 한 스토리의 글 편집(`delta`)을 이미 적용한 상태 `st`에서 그 스토리의 바뀐 문단만 문서에 다시 투영한다.
/// 할 수 없으면(칸 글, 표가 낀 구간, 모르는 스토리) `None`: 부른 쪽이 전체를 다시 투영한다.
fn incremental(st: &WordDoc, doc: &mut Document, key: &str, delta: &craft_collab_ot::text::Delta) -> Option<()> {
    use craft_collab_ot::text::Op;
    let revs = Revs::of_doc(doc);
    let blocks: &mut Blocks = if key == "body" {
        &mut doc.body
    } else {
        let id: u32 = key.strip_prefix("part:")?.parse().ok()?;
        &mut doc.parts.get_mut(&id)?.blocks
    };
    // 바뀐 구간(편집 전 좌표)과 길이 변화.
    let (mut pos, mut lo, mut hi) = (0usize, usize::MAX, 0usize);
    let mut d: isize = 0;
    for op in delta.ops() {
        match op {
            Op::Retain { n, attrs } => {
                if attrs.is_some() {
                    lo = lo.min(pos);
                    hi = hi.max(pos + n);
                }
                pos += n;
            }
            Op::Insert { ins, .. } => {
                lo = lo.min(pos);
                hi = hi.max(pos);
                d += ins.len() as isize;
            }
            Op::Delete(n) => {
                lo = lo.min(pos);
                hi = hi.max(pos + n);
                pos += n;
                d -= *n as isize;
            }
        }
    }
    if lo == usize::MAX {
        return Some(());
    }
    // 편집 뒤 스토리의 블록 경계(delta_to_blocks와 같은 규칙). 문서의 블록은 위치를 믿지 않고 개수로만 맞춘다.
    let story = st.text.0.get(key)?;
    let spans = block_spans(story)?;
    let n = spans.len();
    if n == 0 {
        return None;
    }
    let hi_new = usize::try_from(hi as isize + d).ok()?.max(lo);
    let find = |p: usize| spans.iter().position(|&(s, e, _)| s <= p && p < e).unwrap_or(n - 1);
    // 앞뒤 한 블록씩 넓힌다(표 앞 글의 단락 닫힘처럼 이웃에 달린 규칙 때문).
    let bi = find(lo).saturating_sub(1);
    let bj = (find(hi_new) + 1).min(n - 1);
    let tail = n - 1 - bj;
    if blocks.len() < bi + tail || spans[bi..=bj].iter().any(|s| s.2) {
        return None;
    }
    let old_end = blocks.len() - tail;
    if blocks[bi..old_end].iter().any(|b| matches!(&**b, wordcraft_doc::Block::Table(_))) {
        return None;
    }
    let slice = story.slice(spans[bi].0, spans[bj].1);
    let new = crate::story::delta_to_blocks(&slice, &mut |_| Err(StoryError::Bad("표".into())), &revs).ok()?;
    let new = reuse(&blocks[bi..old_end].to_vec(), new);
    blocks.splice(bi..old_end, new);
    Some(())
}

/// 스토리 delta의 블록별 `(시작, 끝, 표인가)`. `delta_to_blocks`와 같은 규칙으로 끊는다.
/// 표 id가 겹치면(그쪽이 하나를 버린다) `None`.
fn block_spans(d: &craft_collab_ot::text::Delta) -> Option<Vec<(usize, usize, bool)>> {
    use craft_collab_ot::text::{Insert, Op};
    let (mut out, mut seen) = (Vec::new(), std::collections::BTreeSet::new());
    let (mut pos, mut start, mut dirty) = (0usize, 0usize, false);
    for op in d.ops() {
        let Op::Insert { ins, .. } = op else { return None };
        let end = pos + ins.len();
        match ins {
            Insert::Text(_) => dirty = true,
            Insert::Embed(v) if v.get("p").is_some() => {
                out.push((start, end, false));
                start = end;
                dirty = false;
            }
            Insert::Embed(v) if v.get("table").is_some() => {
                if !seen.insert(v["table"].as_u64()?) {
                    return None;
                }
                if dirty {
                    out.push((start, pos, false));
                }
                out.push((pos, end, true));
                start = end;
                dirty = false;
            }
            Insert::Embed(_) => dirty = true,
        }
        pos = end;
    }
    if dirty {
        out.push((start, pos, false));
    }
    Some(out)
}

/// 상태 -> 문서 전체.
pub fn sync_document(st: &WordDoc, doc: &mut Document) -> Result<(), StoryError> {
    // 변경 추적 목록이 먼저다: 스토리의 표지가 가리킬 위치가 거기서 정해진다.
    sections::project(st, doc)?;
    sync_stories(st, doc)
}

/// 상태 -> 문서의 스토리들. 부분 스토리는 상태의 `part:<id>` 레지스터가 있는 것만 존재한다.
fn sync_stories(st: &WordDoc, doc: &mut Document) -> Result<(), StoryError> {
    let revs = Revs::of_doc(doc);
    let body = project_story_with(st, "body", &revs)?;
    if body != doc.body {
        doc.body = reuse(&doc.body, body);
    }
    let want: Vec<u32> = st
        .reg_map("part:")
        .keys()
        .filter_map(|k| k.parse().ok())
        .collect();
    doc.parts.retain(|id, _| want.contains(id));
    for id in want {
        let key = part_key(id);
        let meta = st.reg.0.get(&key).cloned().unwrap_or(Value::Null);
        let blocks = project_story_with(st, &key, &revs)?;
        let p = doc.parts.entry(id).or_default();
        p.kind = serde_json::from_value(meta.get("kind").cloned().unwrap_or(Value::Null))
            .map_err(|e| StoryError::Bad(e.to_string()))?;
        p.body = serde_json::from_value(meta.get("body").cloned().unwrap_or(Value::Null))
            .map_err(|e| StoryError::Bad(e.to_string()))?;
        if blocks != p.blocks {
            p.blocks = reuse(&p.blocks, blocks);
        }
    }
    Ok(())
}

/// 저장본을 다시 열어도 표·행·열 id가 그대로이게 하는 id 표. `live`는 저장본의 바탕이 된 확정 상태, `doc`은 그것을
/// 투영해 저장한 문서. 돌려주는 목록의 `k`번째 값은 `state_of(doc)`가 `k+1`번째로 뽑는 id에 대응하는 `live`의 id다.
pub fn id_table(live: &WordDoc, doc: &Document) -> Result<Vec<u64>, String> {
    // 저장본을 다시 열면 변경 추적 번호는 없다(저장하지 않는다): 번호 없는 문서로 다시 뽑아야 같은 번호를 얻는다.
    let mut bare = doc.clone();
    bare.revisions.iter_mut().for_each(|r| r.id = 0);
    let fresh = state_of(&bare)?;
    let mut map = std::collections::BTreeMap::new();
    pair_revisions(live, &fresh, &mut map);
    pair_story(live, &fresh, "body", "body", &mut map);
    for id in doc.parts.keys() {
        let key = part_key(*id);
        pair_story(live, &fresh, &key, &key, &mut map);
    }
    let max = map.keys().next_back().copied().unwrap_or(0).max(fresh_max(&fresh));
    // 짝이 없는 id(상태에 없는 것)는 겹치지 않는 값으로 채운다.
    Ok((1..=max).map(|k| map.get(&k).copied().unwrap_or((1 << 40) + k)).collect())
}

/// 두 상태에서 내용이 같은 변경 추적끼리 짝지어 `fresh 번호 -> live 번호`로 적는다.
fn pair_revisions(live: &WordDoc, fresh: &WordDoc, map: &mut std::collections::BTreeMap<u64, u64>) {
    let mut free: Vec<(u64, Value)> = live.reg_map("rv:").into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect();
    for (k, v) in fresh.reg_map("rv:") {
        let Ok(f) = k.parse::<u64>() else { continue };
        if let Some(i) = free.iter().position(|(_, l)| *l == v) {
            map.insert(f, free.remove(i).0);
        }
    }
}

/// 문서에 이미 있는 가장 큰 id: 표·행·열 id, 변경 추적 번호, 목록 번호, 편집 가능 범위 번호.
/// 임대를 요청할 때 `minFrom`으로 보내 서버가 그보다 위의 구간을 주게 한다.
pub fn max_id(st: &WordDoc, doc: &Document) -> u64 {
    let revs = doc.revisions.iter().map(|r| r.id);
    let lists = doc.numbering.abstracts.iter().map(|a| a.id as u64).chain(doc.numbering.nums.iter().map(|n| n.id as u64));
    let perms = doc.perm_ranges().into_iter().map(|r| u64::from(r.id));
    revs.chain(lists).chain(perms).chain(std::iter::once(fresh_max(st))).max().unwrap_or(0)
}

fn fresh_max(st: &WordDoc) -> u64 {
    let seq = st.seqs.iter().flat_map(|(k, s)| {
        let own = k.split(':').nth(1).and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
        s.0.iter().map(|e| e.0).chain(std::iter::once(own))
    });
    seq.max().unwrap_or(0)
}

/// 두 상태에서 같은 자리의 표·행·열을 짝지어 `fresh id -> live id`로 적는다(칸 안의 표는 따라 들어간다).
fn pair_story(live: &WordDoc, fresh: &WordDoc, lk: &str, fk: &str, map: &mut std::collections::BTreeMap<u64, u64>) {
    let (lt, ft) = (table_ids(&live.story(lk)), table_ids(&fresh.story(fk)));
    for (tl, tf) in lt.into_iter().zip(ft) {
        map.insert(tf, tl);
        let rows = live.seq_ids(&format!("rows:{tl}")).into_iter().zip(fresh.seq_ids(&format!("rows:{tf}"))).collect::<Vec<_>>();
        let cols = live.seq_ids(&format!("cols:{tl}")).into_iter().zip(fresh.seq_ids(&format!("cols:{tf}"))).collect::<Vec<_>>();
        for (l, f) in rows.iter().chain(&cols) {
            map.insert(*f, *l);
        }
        for (rl, rf) in &rows {
            for (cl, cf) in &cols {
                pair_story(live, fresh, &format!("cell:{rl}.{cl}"), &format!("cell:{rf}.{cf}"), map);
            }
        }
    }
}

/// 다시 뽑는 id를 정해 둔 순서로 내주는 `IdGen`.
struct Replay<'a>(&'a [u64], usize);

impl IdGen for Replay<'_> {
    fn next_id(&mut self) -> u64 {
        self.1 += 1;
        self.0.get(self.1 - 1).copied().unwrap_or((1 << 41) + self.1 as u64)
    }
}

/// [`state_of`]와 같되 id를 `table`([`id_table`])로 바꿔 뽑는다.
pub fn state_with_ids(doc: &Document, table: &[u64]) -> Result<WordDoc, String> {
    let mut st = WordDoc::default();
    let ops = diff_docs_with(&st, &Document::default(), doc, &mut Replay(table, 0), true)?;
    for op in &ops {
        st.apply(op).map_err(|e| e.to_string())?;
    }
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wordcraft_doc::Block;
    use wordcraft_doc::props::CharProps;
    use wordcraft_doc::{Paragraph, Table};

    fn fixture(name: &str) -> Document {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../ui-egui/tests/fixtures");
        let bytes = std::fs::read(format!("{dir}/{name}")).unwrap();
        wordcraft_docx::read_with_password(&bytes, None).unwrap()
    }

    fn para(t: &str) -> Arc<Block> {
        Arc::new(Block::Para(Paragraph::with_text(t, CharProps::default())))
    }

    /// 상태를 문서에 투영하면 문서와 같다(처음 열 때의 불변식).
    fn assert_projects(st: &WordDoc, doc: &Document) {
        let mut out = Document::default();
        sync_document(st, &mut out).unwrap();
        if out.body != doc.body {
            let i = out.body.iter().zip(doc.body.iter()).position(|(a, b)| a != b).unwrap_or(0);
            let (a, b) = (serde_json::to_string(&out.body[i]).unwrap(), serde_json::to_string(&doc.body[i]).unwrap());
            let k = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(0);
            panic!("블록 {i} 차이 위치 {k}\n투영 {}\n원본 {}", &a[k.saturating_sub(80)..(k + 80).min(a.len())], &b[k.saturating_sub(80)..(k + 80).min(b.len())]);
        }
        assert_eq!(out.parts, doc.parts);
    }

    fn table_doc() -> Document {
        let mut d = Document::default();
        let mut t = Table::new(2, 3, 300.0);
        for (r, row) in t.rows.iter_mut().enumerate() {
            for (c, cell) in row.cells.iter_mut().enumerate() {
                cell.blocks = vec![para(&format!("{r}{c} 칸"))];
            }
        }
        d.body = vec![para("표 앞"), Arc::new(Block::Table(t)), para("표 뒤")];
        d
    }

    #[test]
    fn real_files_project_back() {
        for f in ["tag-jump/order.docx", "tag-jump/jump.docx", "note-jump/note-jump.docx"] {
            let d = fixture(f);
            let st = state_of(&d).unwrap();
            assert_projects(&st, &d);
        }
    }

    #[test]
    fn table_document_projects_back() {
        let d = table_doc();
        let st = state_of(&d).unwrap();
        assert!(st.seqs.keys().any(|k| k.starts_with("rows:")));
        assert_projects(&st, &d);
    }

    /// 편집 전후 문서로 차분을 뽑아 상태에 적용했을 때 문서와 상태가 모두 맞는지.
    fn check_edit(before: &Document, after: &Document) -> Vec<WordOp> {
        let mut st = state_of(before).unwrap();
        let mut next = Counter(1_000_000);
        let ops = diff_docs(&st, before, after, &mut next).unwrap();
        let mut doc = before.clone();
        apply_ops(&mut st, &mut doc, &ops).unwrap();
        assert_eq!(doc.body, after.body, "문서");
        assert_eq!(doc.parts, after.parts, "부분 스토리");
        assert_projects(&st, after);
        // 같은 문서끼리는 변경이 없다.
        assert!(diff_docs(&st, after, after, &mut next).unwrap().is_empty());
        ops
    }

    #[test]
    fn text_edits_and_parts() {
        let a = fixture("note-jump/note-jump.docx");
        let mut b = a.clone();
        b.body[0] = para("고친 첫 단락 😀");
        b.body.push(para("끝에 추가"));
        let first = *a.parts.keys().next().unwrap();
        let removed = b.parts.remove(&first).unwrap();
        b.parts.insert(9000, removed);
        check_edit(&a, &b);
    }

    #[test]
    fn table_cell_text_edit_touches_only_that_cell() {
        let a = table_doc();
        let mut b = a.clone();
        let Block::Table(t) = &**a.body.get(1).unwrap() else { panic!() };
        let mut t2 = t.clone();
        t2.rows[1].cells[2].blocks = vec![para("고친 칸")];
        b.body[1] = Arc::new(Block::Table(t2));
        let ops = check_edit(&a, &b);
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert!(matches!(&ops[0], WordOp::Text(t) if t.key.starts_with("cell:")));
    }

    #[test]
    fn table_structure_edits() {
        let a = table_doc();
        let Block::Table(t) = &**a.body.get(1).unwrap() else { panic!() };
        let with = |f: &dyn Fn(&mut Table)| {
            let mut b = a.clone();
            let mut t2 = t.clone();
            f(&mut t2);
            b.body[1] = Arc::new(Block::Table(t2));
            b
        };
        // 행 삽입(가운데), 행 삭제, 열 삽입(모든 행에 칸 + grid), 속성 변경, 칸 병합 속성.
        check_edit(&a, &with(&|t| t.rows.insert(1, t.rows[0].clone())));
        check_edit(&a, &with(&|t| {
            t.rows.remove(0);
        }));
        check_edit(&a, &with(&|t| {
            for r in &mut t.rows {
                r.cells.insert(1, wordcraft_doc::Cell::with_text("새 열"));
            }
            t.grid.insert(1, 50.0);
        }));
        check_edit(&a, &with(&|t| t.rows[0].cells[0].props.span = 2));
        // 표 통째 삭제와 새 표 삽입.
        let mut gone = a.clone();
        gone.body.remove(1);
        check_edit(&a, &gone);
        check_edit(&gone, &a);
    }

    #[test]
    fn concurrent_structure_and_text_edits_converge() {
        use craft_collab_ot::core::transform_seq;
        let base = table_doc();
        let Block::Table(t) = &**base.body.get(1).unwrap() else { panic!() };
        // 사이트 A: 칸 글을 고친다. 사이트 B: 그 앞에 행을 넣는다.
        let (mut a, mut b) = (base.clone(), base.clone());
        let mut ta = t.clone();
        ta.rows[1].cells[0].blocks = vec![para("A가 고친 칸")];
        a.body[1] = Arc::new(Block::Table(ta));
        let mut tb = t.clone();
        tb.rows.insert(0, tb.rows[0].clone());
        b.body[1] = Arc::new(Block::Table(tb));
        let st0 = state_of(&base).unwrap();
        let oa = diff_docs(&st0, &base, &a, &mut Counter(1_000)).unwrap();
        let ob = diff_docs(&st0, &base, &b, &mut Counter(2_000)).unwrap();
        let (oa2, ob2) = transform_seq(&oa, &ob, true);
        let (mut sa, mut da) = (st0.clone(), a.clone());
        let (mut sb, mut db) = (st0.clone(), b.clone());
        // 사이트 A는 자기 op가 이미 적용된 상태라 상태도 같이 올려 둔다.
        for op in &oa {
            sa.apply(op).unwrap();
        }
        for op in &ob {
            sb.apply(op).unwrap();
        }
        apply_ops(&mut sa, &mut da, &ob2).unwrap();
        apply_ops(&mut sb, &mut db, &oa2).unwrap();
        assert_eq!(sa.canon(), sb.canon());
        assert_eq!(da.body, db.body);
        // 결과: 행이 3개이고 A의 칸 글이 살아 있다.
        let Block::Table(t) = &*da.body[1] else { panic!() };
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[2].cells[0].blocks, vec![para("A가 고친 칸")]);
    }

    #[test]
    fn ops_serialize_as_tagged_json() {
        let d = table_doc();
        let st = WordDoc::default();
        let ops = diff_docs(&st, &Document::default(), &d, &mut Counter(0)).unwrap();
        let s = serde_json::to_string(&ops).unwrap();
        let back: Vec<WordOp> = serde_json::from_str(&s).unwrap();
        assert_eq!(ops, back);
    }
}
