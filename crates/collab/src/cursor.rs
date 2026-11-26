//! 캐럿·선택·남의 위치를 원격 편집에 맞춰 옮긴다.
//!
//! 위치(`Pos`)를 편집 전 문서·상태에서 "어느 스토리의 몇 바이트"로 바꾸고(`anchor`), 원격 op들을 지나며 delta의
//! 위치 변환으로 옮긴 뒤(`shift`), 편집 후 문서에서 다시 `Pos`로 푼다(`resolve`). 표 칸은 (표, 행, 열) id로 따라가서
//! 행·열이 끼어들어도 같은 칸을 가리킨다. 대상이 사라지면 `None`(부른 쪽이 가장 가까운 곳으로 보정한다).

use wordcraft_doc::{Block, Blocks, Document, Path, Pos, StoryRef};

use crate::ops::part_key;
use crate::state::{WordDoc, WordOp};
use crate::story::table_ids;
use crate::tables::span_of;

/// 문단 끝 embed의 길이(delta 단위).
const END: usize = craft_collab_ot::text::EMBED_LEN;

#[derive(Clone, Debug)]
pub struct Anchor {
    story: StoryRef,
    /// 칸 안이면 바깥 표부터 (표 id, 행 id, 열 id).
    steps: Vec<(u64, u64, u64)>,
    key: String,
    off: usize,
}

fn root_key(s: StoryRef) -> String {
    match s {
        StoryRef::Body => "body".into(),
        StoryRef::Part(id) => part_key(id),
    }
}

/// 문단 `i`의 delta 시작 위치.
fn start_of(blocks: &Blocks, i: usize) -> usize {
    blocks[..i].iter().map(|b| unit(b)).sum()
}

fn unit(b: &Block) -> usize {
    match b {
        Block::Para(p) => p.text.len() + END,
        Block::Table(_) => END,
    }
}

pub fn anchor(doc: &Document, st: &WordDoc, pos: &Pos) -> Option<Anchor> {
    let mut blocks = doc.story(pos.story)?;
    let mut key = root_key(pos.story);
    let mut steps = Vec::new();
    let p = &pos.path.0;
    let mut i = 0;
    while i + 1 < p.len() {
        let b = *p.get(i)? as usize;
        let Block::Table(t) = &**blocks.get(b)? else { return None };
        let k = blocks[..b].iter().filter(|x| matches!(&***x, Block::Table(_))).count();
        let tid = *table_ids(&st.story(&key)).get(k)?;
        let (r, c) = (*p.get(i + 1)? as usize, *p.get(i + 2)? as usize);
        let row = t.rows.get(r)?;
        let col: usize = row.cells.get(..c)?.iter().map(span_of).sum();
        let rid = *st.seq_ids(&format!("rows:{tid}")).get(r)?;
        let cid = *st.seq_ids(&format!("cols:{tid}")).get(col)?;
        steps.push((tid, rid, cid));
        key = format!("cell:{rid}.{cid}");
        blocks = &row.cells[c].blocks;
        i += 3;
    }
    let b = *p.get(i)? as usize;
    if !matches!(&**blocks.get(b)?, Block::Para(_)) {
        return None;
    }
    Some(Anchor { story: pos.story, steps, key, off: start_of(blocks, b) + pos.off })
}

/// 원격 op들을 차례로 지나며 위치를 옮긴다(캐럿은 같은 자리 삽입의 앞에 남는다).
pub fn shift(a: &mut Anchor, ops: &[WordOp]) {
    for op in ops {
        if let WordOp::Text(t) = op
            && t.key == a.key
        {
            a.off = t.delta.transform_position(a.off, true);
        }
    }
}

pub fn resolve(doc: &Document, st: &WordDoc, a: &Anchor) -> Option<Pos> {
    let mut blocks = doc.story(a.story)?;
    let mut key = root_key(a.story);
    let mut path: Vec<u32> = Vec::new();
    for &(tid, rid, cid) in &a.steps {
        let k = table_ids(&st.story(&key)).iter().position(|x| *x == tid)?;
        let (b, t) = blocks
            .iter()
            .enumerate()
            .filter_map(|(i, x)| if let Block::Table(t) = &**x { Some((i, t)) } else { None })
            .nth(k)?;
        let r = st.seq_ids(&format!("rows:{tid}")).iter().position(|x| *x == rid)?;
        let col = st.seq_ids(&format!("cols:{tid}")).iter().position(|x| *x == cid)?;
        let row = t.rows.get(r)?;
        let mut at = 0;
        let c = row.cells.iter().position(|cell| {
            let hit = col < at + span_of(cell);
            at += span_of(cell);
            hit
        })?;
        path.extend([b as u32, r as u32, c as u32]);
        key = format!("cell:{rid}.{cid}");
        blocks = &row.cells[c].blocks;
    }
    // delta 위치 -> (문단, 문단 안 바이트)
    let mut s = 0;
    let mut prev: Option<(usize, usize)> = None;
    for (i, b) in blocks.iter().enumerate() {
        match &**b {
            Block::Para(p) => {
                if a.off <= s + p.text.len() {
                    path.push(i as u32);
                    return Some(Pos { story: a.story, path: Path(path), off: a.off.saturating_sub(s) });
                }
                prev = Some((i, p.text.len()));
            }
            Block::Table(_) => {
                // 표 자리에 닿으면 앞 문단 끝으로 둔다.
                if a.off < s + END {
                    let (i, off) = prev?;
                    path.push(i as u32);
                    return Some(Pos { story: a.story, path: Path(path), off });
                }
            }
        }
        s += unit(b);
    }
    let (i, off) = prev?;
    path.push(i as u32);
    Some(Pos { story: a.story, path: Path(path), off })
}

/// 편집 전 문서·상태에서 잡은 위치들을 원격 op들(`ops`)을 거쳐 편집 후 문서·상태의 위치로 옮긴다.
/// 풀 수 없는 위치는 그대로 둔다(부른 쪽이 `clamp`한다).
pub fn map_positions(old_doc: &Document, old_st: &WordDoc, new_doc: &Document, new_st: &WordDoc, ops: &[WordOp], positions: &mut [&mut Pos]) {
    for p in positions {
        let Some(mut a) = anchor(old_doc, old_st, p) else { continue };
        shift(&mut a, ops);
        if let Some(q) = resolve(new_doc, new_st, &a) {
            **p = q;
        }
    }
}
