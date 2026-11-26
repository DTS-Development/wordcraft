//! 표 맵: 문서의 표 <-> 상태(행·칸 목록, 속성 레지스터, 칸 글). 차분 뽑기와 투영.

use std::sync::Arc;

use craft_collab_ot::reg::RegOp;
use craft_collab_ot::seq::SeqOp;
use craft_collab_ot::text::TextOp;
use serde::Serialize;
use serde_json::{Map, Value};
use wordcraft_doc::{Block, Blocks, Cell, Row, Table};

use crate::state::{IdGen, KeyedSeq, WordDoc, WordOp};
use crate::story::{blocks_to_delta, delta_to_blocks, table_ids, StoryError};

const GRID: &str = "$grid";
const CTL: &str = "$ctl";
const MAX_DEPTH: usize = 16;
/// 정렬에서 LCS를 돌리는 (앞 x 뒤) 상한.
const ALIGN_LIMIT: usize = 1_000_000;

pub struct Ctx<'a> {
    pub st: &'a WordDoc,
    pub ids: &'a mut dyn IdGen,
    pub out: Vec<WordOp>,
}

// ---------- 속성 <-> 레지스터 ----------

/// 기본값과 다른 속성만 이름 -> 값으로.
fn props_map<T: Serialize + Default>(p: &T) -> Map<String, Value> {
    let v = serde_json::to_value(p).unwrap_or(Value::Null);
    let d = serde_json::to_value(T::default()).unwrap_or(Value::Null);
    let (Value::Object(v), Value::Object(d)) = (v, d) else { return Map::new() };
    v.into_iter().filter(|(k, x)| d.get(k) != Some(x)).collect()
}

fn ctl_value(c: &wordcraft_doc::ControlWrap) -> Option<Value> {
    (!c.is_empty()).then(|| serde_json::to_value(c).unwrap_or(Value::Null))
}

fn table_map(t: &Table) -> Map<String, Value> {
    let mut m = props_map(&t.props);
    if !t.grid.is_empty() {
        m.insert(GRID.into(), serde_json::to_value(&t.grid).unwrap_or(Value::Null));
    }
    if let Some(c) = ctl_value(&t.controls) {
        m.insert(CTL.into(), c);
    }
    m
}
fn row_map(r: &Row) -> Map<String, Value> {
    let mut m = props_map(&r.props);
    if let Some(c) = ctl_value(&r.controls) {
        m.insert(CTL.into(), c);
    }
    m
}
fn cell_map(c: &Cell) -> Map<String, Value> {
    let mut m = props_map(&c.props);
    if let Some(x) = ctl_value(&c.controls) {
        m.insert(CTL.into(), x);
    }
    m
}

/// 속성 맵 두 개의 차이를 레지스터 op로.
fn diff_map(prefix: &str, before: &Map<String, Value>, after: &Map<String, Value>, out: &mut Vec<WordOp>) {
    for (k, v) in after {
        if before.get(k) != Some(v) {
            out.push(WordOp::Reg(RegOp::set(format!("{prefix}{k}"), v.clone())));
        }
    }
    for k in before.keys() {
        if !after.contains_key(k) {
            out.push(WordOp::Reg(RegOp::del(format!("{prefix}{k}"))));
        }
    }
}

fn from_map<T: serde::de::DeserializeOwned + Default>(m: Map<String, Value>) -> Result<T, StoryError> {
    if m.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_value(Value::Object(m)).map_err(|e| StoryError::Bad(e.to_string()))
}

fn take_ctl(m: &mut Map<String, Value>) -> Result<wordcraft_doc::ControlWrap, StoryError> {
    match m.remove(CTL) {
        Some(v) => serde_json::from_value(v).map_err(|e| StoryError::Bad(e.to_string())),
        None => Ok(Default::default()),
    }
}

// ---------- 정렬 ----------

/// 앞/뒤 목록을 맞춘다. 결과[j] = 뒤 목록 j번 원소와 짝인 앞 목록 위치(없으면 새 원소).
/// 같은 원소(==)는 LCS로 짝짓고, 그 사이 빈틈은 차례대로 "고쳐진 원소"로 짝짓는다. 짝은 항상 순서를 지킨다.
pub fn align<T: PartialEq>(before: &[T], after: &[T]) -> Vec<Option<usize>> {
    let (n, m) = (before.len(), after.len());
    let mut pre = 0;
    while pre < n && pre < m && before[pre] == after[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < n - pre && suf < m - pre && before[n - 1 - suf] == after[m - 1 - suf] {
        suf += 1;
    }
    let mut anchors: Vec<(usize, usize)> = (0..pre).map(|i| (i, i)).collect();
    let (bm, am) = (&before[pre..n - suf], &after[pre..m - suf]);
    if !bm.is_empty() && !am.is_empty() && bm.len().saturating_mul(am.len()) <= ALIGN_LIMIT {
        let (bn, an) = (bm.len(), am.len());
        let at = |i: usize, j: usize| i * (an + 1) + j;
        let mut l = vec![0u32; (bn + 1) * (an + 1)];
        for i in (0..bn).rev() {
            for j in (0..an).rev() {
                l[at(i, j)] = if bm[i] == am[j] { l[at(i + 1, j + 1)] + 1 } else { l[at(i + 1, j)].max(l[at(i, j + 1)]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < bn && j < an {
            if bm[i] == am[j] {
                anchors.push((pre + i, pre + j));
                i += 1;
                j += 1;
            } else if l[at(i + 1, j)] >= l[at(i, j + 1)] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    anchors.extend((0..suf).map(|k| (n - suf + k, m - suf + k)));
    let mut out = vec![None; m];
    let (mut pb, mut pa) = (0usize, 0usize);
    let fill = |b_end: usize, a_end: usize, pb: usize, pa: usize, out: &mut Vec<Option<usize>>| {
        for k in 0..(b_end - pb).min(a_end - pa) {
            out[pa + k] = Some(pb + k);
        }
    };
    for &(b, a) in &anchors {
        fill(b, a, pb, pa, &mut out);
        out[a] = Some(b);
        pb = b + 1;
        pa = a + 1;
    }
    fill(n, m, pb, pa, &mut out);
    out
}

/// 정렬 결과를 목록 op로: 사라진 것은 뒤에서부터 지우고, 새 것은 최종 위치에 넣는다.
/// 돌려주는 값은 뒤 목록 각 원소의 id.
fn seq_ops(
    key: &str,
    before_ids: &[u64],
    matched: &[Option<usize>],
    ids: &mut dyn IdGen,
    out: &mut Vec<WordOp>,
) -> Vec<u64> {
    let kept: std::collections::BTreeSet<usize> = matched.iter().flatten().copied().collect();
    for i in (0..before_ids.len()).rev() {
        if !kept.contains(&i) {
            out.push(WordOp::Seq(KeyedSeq { key: key.into(), op: SeqOp::Del { i, id: before_ids[i] } }));
        }
    }
    let mut after_ids = Vec::with_capacity(matched.len());
    for (j, m) in matched.iter().enumerate() {
        match m {
            Some(b) => after_ids.push(before_ids[*b]),
            None => {
                let id = ids.next_id();
                out.push(WordOp::Seq(KeyedSeq { key: key.into(), op: SeqOp::Ins { i: j, id, v: Value::Null } }));
                after_ids.push(id);
            }
        }
    }
    after_ids
}

// ---------- 차분 ----------

/// 한 스토리(본문·부분·칸)의 변경을 `ctx.out`에 쌓는다. 앞 상태의 글·표 id는 `ctx.st`에서 읽는다.
pub fn diff_story(ctx: &mut Ctx, key: &str, before: &[Arc<Block>], after: &[Arc<Block>]) -> Result<(), String> {
    if before.len() == after.len() && before.iter().zip(after).all(|(a, b)| Arc::ptr_eq(a, b)) {
        return Ok(());
    }
    let before_delta = ctx.st.story(key);
    let before_tids = table_ids(&before_delta);
    let b_tables: Vec<(&Arc<Block>, &Table)> = before
        .iter()
        .filter_map(|b| if let Block::Table(t) = &**b { Some((b, t)) } else { None })
        .collect();
    if b_tables.len() != before_tids.len() {
        return Err(format!("스토리 {key}의 표 수가 상태와 다르다({} != {})", b_tables.len(), before_tids.len()));
    }
    let a_tables: Vec<(&Arc<Block>, &Table)> = after
        .iter()
        .filter_map(|b| if let Block::Table(t) = &**b { Some((b, t)) } else { None })
        .collect();
    // 같은 Arc는 같은 표, 남은 것은 차례대로 "고쳐진 표"로 짝짓는다.
    let mut pair: Vec<Option<usize>> = a_tables
        .iter()
        .map(|(a, _)| b_tables.iter().position(|(b, _)| Arc::ptr_eq(a, b)))
        .collect();
    let used: std::collections::BTreeSet<usize> = pair.iter().flatten().copied().collect();
    let mut free = (0..b_tables.len()).filter(|i| !used.contains(i));
    for p in pair.iter_mut().filter(|p| p.is_none()) {
        *p = free.next();
    }
    let tids: Vec<u64> = pair.iter().map(|p| p.map_or_else(|| ctx.ids.next_id(), |j| before_tids[j])).collect();
    let after_delta = blocks_to_delta(after, &mut |k, _| tids[k]);
    let d = before_delta.diff(&after_delta);
    if !d.is_empty() {
        ctx.out.push(WordOp::Text(TextOp { key: key.into(), delta: d }));
    }
    for (k, (_, at)) in a_tables.iter().enumerate() {
        match pair[k] {
            Some(j) => diff_table(ctx, tids[k], b_tables[j].1, at)?,
            None => new_table(ctx, tids[k], at)?,
        }
    }
    Ok(())
}

fn diff_table(ctx: &mut Ctx, tid: u64, bt: &Table, at: &Table) -> Result<(), String> {
    if bt == at {
        return Ok(());
    }
    diff_map(&format!("t:{tid}:"), &table_map(bt), &table_map(at), &mut ctx.out);
    let rows_key = format!("rows:{tid}");
    let b_ids = ctx.st.seq_ids(&rows_key);
    if b_ids.len() != bt.rows.len() {
        return Err(format!("표 {tid}의 행 수가 상태와 다르다"));
    }
    let matched = align(&bt.rows, &at.rows);
    let a_ids = seq_ops(&rows_key, &b_ids, &matched, ctx.ids, &mut ctx.out);
    for (j, m) in matched.iter().enumerate() {
        match m {
            Some(b) => diff_row(ctx, a_ids[j], &bt.rows[*b], &at.rows[j])?,
            None => new_row(ctx, a_ids[j], &at.rows[j])?,
        }
    }
    Ok(())
}

fn diff_row(ctx: &mut Ctx, rid: u64, br: &Row, ar: &Row) -> Result<(), String> {
    if br == ar {
        return Ok(());
    }
    diff_map(&format!("r:{rid}:"), &row_map(br), &row_map(ar), &mut ctx.out);
    let cells_key = format!("cells:{rid}");
    let b_ids = ctx.st.seq_ids(&cells_key);
    if b_ids.len() != br.cells.len() {
        return Err(format!("행 {rid}의 칸 수가 상태와 다르다"));
    }
    let matched = align(&br.cells, &ar.cells);
    let a_ids = seq_ops(&cells_key, &b_ids, &matched, ctx.ids, &mut ctx.out);
    for (j, m) in matched.iter().enumerate() {
        match m {
            Some(b) => diff_cell(ctx, a_ids[j], &br.cells[*b], &ar.cells[j])?,
            None => new_cell(ctx, a_ids[j], &ar.cells[j])?,
        }
    }
    Ok(())
}

fn diff_cell(ctx: &mut Ctx, cid: u64, bc: &Cell, ac: &Cell) -> Result<(), String> {
    if bc == ac {
        return Ok(());
    }
    diff_map(&format!("c:{cid}:"), &cell_map(bc), &cell_map(ac), &mut ctx.out);
    diff_story(ctx, &format!("cell:{cid}"), &bc.blocks, &ac.blocks)
}

fn new_table(ctx: &mut Ctx, tid: u64, t: &Table) -> Result<(), String> {
    diff_map(&format!("t:{tid}:"), &Map::new(), &table_map(t), &mut ctx.out);
    let rows_key = format!("rows:{tid}");
    let matched = vec![None; t.rows.len()];
    let ids = seq_ops(&rows_key, &[], &matched, ctx.ids, &mut ctx.out);
    for (rid, r) in ids.iter().zip(&t.rows) {
        new_row(ctx, *rid, r)?;
    }
    Ok(())
}

fn new_row(ctx: &mut Ctx, rid: u64, r: &Row) -> Result<(), String> {
    diff_map(&format!("r:{rid}:"), &Map::new(), &row_map(r), &mut ctx.out);
    let cells_key = format!("cells:{rid}");
    let matched = vec![None; r.cells.len()];
    let ids = seq_ops(&cells_key, &[], &matched, ctx.ids, &mut ctx.out);
    for (cid, c) in ids.iter().zip(&r.cells) {
        new_cell(ctx, *cid, c)?;
    }
    Ok(())
}

fn new_cell(ctx: &mut Ctx, cid: u64, c: &Cell) -> Result<(), String> {
    diff_map(&format!("c:{cid}:"), &Map::new(), &cell_map(c), &mut ctx.out);
    diff_story(ctx, &format!("cell:{cid}"), &[], &c.blocks)
}

// ---------- 투영(상태 -> 문서) ----------

pub fn project_story(st: &WordDoc, key: &str) -> Result<Blocks, StoryError> {
    project_story_at(st, key, 0)
}

fn project_story_at(st: &WordDoc, key: &str, depth: usize) -> Result<Blocks, StoryError> {
    if depth > MAX_DEPTH {
        return Err(StoryError::Bad("표가 너무 깊이 중첩됐다".into()));
    }
    delta_to_blocks(&st.story(key), &mut |tid| project_table(st, tid, depth + 1))
}

/// 상태에 없는 표(동시에 지워졌거나 아직 안 온 것)는 1x1 빈 표로 대신한다.
fn project_table(st: &WordDoc, tid: u64, depth: usize) -> Result<Table, StoryError> {
    let rows_key = format!("rows:{tid}");
    if !st.seqs.contains_key(&rows_key) && st.reg_map(&format!("t:{tid}:")).is_empty() {
        return Ok(Table::new(1, 1, 72.0));
    }
    let mut m = st.reg_map(&format!("t:{tid}:"));
    let grid: Vec<f32> = match m.remove(GRID) {
        Some(v) => serde_json::from_value(v).map_err(|e| StoryError::Bad(e.to_string()))?,
        None => Vec::new(),
    };
    let controls = take_ctl(&mut m)?;
    let mut rows = Vec::new();
    for rid in st.seq_ids(&rows_key) {
        let mut rm = st.reg_map(&format!("r:{rid}:"));
        let rcontrols = take_ctl(&mut rm)?;
        let mut cells = Vec::new();
        for cid in st.seq_ids(&format!("cells:{rid}")) {
            let mut cm = st.reg_map(&format!("c:{cid}:"));
            let ccontrols = take_ctl(&mut cm)?;
            cells.push(Cell {
                props: from_map(cm)?,
                blocks: project_story_at(st, &format!("cell:{cid}"), depth)?,
                controls: ccontrols,
            });
        }
        rows.push(Row { props: from_map(rm)?, cells, controls: rcontrols });
    }
    Ok(Table { props: from_map(m)?, grid, rows, controls })
}
