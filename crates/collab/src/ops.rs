//! 엔진 `Document`와 동시 편집 상태(`WordDoc`) 사이의 다리: 처음 상태 만들기, 편집 한 번의 차분 뽑기,
//! 확정·원격 op 적용.
//!
//! 불변식: 상태(`WordDoc`)의 투영 == 엔진 문서. 로컬 편집은 `diff_docs`로 op를 뽑아 상태에도 적용하고,
//! 원격 op는 `apply_ops`가 상태에 적용한 뒤 바뀐 스토리를 문서에 다시 투영한다.

use craft_collab_ot::core::Doc;
use craft_collab_ot::reg::RegOp;
use wordcraft_doc::{Blocks, Document, Part};

use crate::sections;
use crate::state::{Counter, IdGen, WordDoc, WordOp};
use crate::story::{table_ids, StoryError};
use crate::tables::{diff_story, project_story, Ctx};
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
    let mut ctx = Ctx { st, ids, out: Vec::new() };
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
    sections::diff(before, after, full, &mut ctx.out);
    Ok(ctx.out)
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
    for op in ops {
        st.apply(op).map_err(|e| StoryError::Bad(e.to_string()))?;
    }
    sync_stories(st, doc)?;
    // 본문 밖 정보는 그 키가 바뀐 때만 다시 투영한다.
    if ops.iter().any(|op| matches!(op, WordOp::Reg(r) if sections::is_section_key(&r.key))) {
        sections::project(st, doc)?;
    }
    Ok(())
}

/// 상태 -> 문서 전체.
pub fn sync_document(st: &WordDoc, doc: &mut Document) -> Result<(), StoryError> {
    sync_stories(st, doc)?;
    sections::project(st, doc)
}

/// 상태 -> 문서의 스토리들. 부분 스토리는 상태의 `part:<id>` 레지스터가 있는 것만 존재한다.
fn sync_stories(st: &WordDoc, doc: &mut Document) -> Result<(), StoryError> {
    let body = project_story(st, "body")?;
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
        let blocks = project_story(st, &key)?;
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
    let fresh = state_of(doc)?;
    let mut map = std::collections::BTreeMap::new();
    pair_story(live, &fresh, "body", "body", &mut map);
    for id in doc.parts.keys() {
        let key = part_key(*id);
        pair_story(live, &fresh, &key, &key, &mut map);
    }
    let max = map.keys().next_back().copied().unwrap_or(0).max(fresh_max(&fresh));
    // 짝이 없는 id(상태에 없는 것)는 겹치지 않는 값으로 채운다.
    Ok((1..=max).map(|k| map.get(&k).copied().unwrap_or((1 << 40) + k)).collect())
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
        assert_eq!(out.body, doc.body);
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
