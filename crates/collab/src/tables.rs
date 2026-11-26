//! 표 맵: 문서의 표 <-> 상태(행·칸 목록, 속성 레지스터, 칸 글). 차분 뽑기와 투영.

use std::sync::Arc;

use craft_collab_ot::reg::RegOp;
use craft_collab_ot::seq::SeqOp;
use craft_collab_ot::text::TextOp;
use serde::Serialize;
use serde_json::{Map, Value};
use wordcraft_doc::{Block, Blocks, Cell, Row, Table};

use crate::state::{IdGen, KeyedSeq, WordDoc, WordOp};
use crate::revs::Revs;
use crate::story::{blocks_to_delta, delta_to_blocks, table_ids, StoryError};

const CTL: &str = "$ctl";
/// 표의 그리드 너비 배열 길이(열 수와 다를 때만 쓴다).
const GRID_LEN: &str = "$gl";
/// 행이 덮는 열 수(표의 열 수와 다를 때만 쓴다: 들쭉날쭉한 행).
const COVER: &str = "$w";
const MAX_DEPTH: usize = 16;
/// 정렬에서 LCS를 돌리는 (앞 x 뒤) 상한.
const ALIGN_LIMIT: usize = 1_000_000;

pub struct Ctx<'a> {
    pub st: &'a WordDoc,
    pub ids: &'a mut dyn IdGen,
    pub out: Vec<WordOp>,
    /// 앞·뒤 문서의 변경 추적 위치 <-> 번호.
    pub rb: Revs,
    pub ra: Revs,
}

// ---------- 속성 <-> 레지스터 ----------

/// 기본값과 다른 속성만 이름 -> 값으로.
fn props_map<T: Serialize + Default>(p: &T, revs: &Revs) -> Map<String, Value> {
    let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
    revs.to_ids(&mut v);
    let d = serde_json::to_value(T::default()).unwrap_or(Value::Null);
    let (Value::Object(v), Value::Object(d)) = (v, d) else { return Map::new() };
    v.into_iter().filter(|(k, x)| d.get(k) != Some(x)).collect()
}

fn ctl_value(c: &wordcraft_doc::ControlWrap) -> Option<Value> {
    (!c.is_empty()).then(|| serde_json::to_value(c).unwrap_or(Value::Null))
}

/// 칸이 덮는 열 수.
pub(crate) fn span_of(c: &Cell) -> usize {
    (c.props.span as usize).max(1)
}
fn cover_of(r: &Row) -> usize {
    r.cells.iter().map(span_of).sum()
}
/// 표의 열 수: 그리드 너비 수와 가장 긴 행의 덮는 열 수 중 큰 쪽.
fn ncols(t: &Table) -> usize {
    t.rows.iter().map(cover_of).max().unwrap_or(0).max(t.grid.len())
}

fn table_map(t: &Table, revs: &Revs) -> Map<String, Value> {
    let mut m = props_map(&t.props, revs);
    if !t.grid.is_empty() && t.grid.len() != ncols(t) {
        m.insert(GRID_LEN.into(), Value::from(t.grid.len()));
    }
    if let Some(c) = ctl_value(&t.controls) {
        m.insert(CTL.into(), c);
    }
    m
}
fn row_map(r: &Row, ncols: usize, revs: &Revs) -> Map<String, Value> {
    let mut m = props_map(&r.props, revs);
    if cover_of(r) != ncols {
        m.insert(COVER.into(), Value::from(cover_of(r)));
    }
    if let Some(c) = ctl_value(&r.controls) {
        m.insert(CTL.into(), c);
    }
    m
}
fn cell_map(c: &Cell, revs: &Revs) -> Map<String, Value> {
    let mut m = props_map(&c.props, revs);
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

fn from_map<T: serde::de::DeserializeOwned + Default>(m: Map<String, Value>, revs: &Revs) -> Result<T, StoryError> {
    if m.is_empty() {
        return Ok(T::default());
    }
    let mut v = Value::Object(m);
    revs.to_index(&mut v);
    serde_json::from_value(v).map_err(|e| StoryError::Bad(e.to_string()))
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

/// 표의 닮은 정도: 완전히 같으면 크게, 아니면 앞·뒤에서 같은 행 수와 크기가 같은지.
fn table_score(b: &Table, a: &Table) -> usize {
    if b == a {
        return 1_000_000;
    }
    let (n, m) = (b.rows.len(), a.rows.len());
    let mut pre = 0;
    while pre < n && pre < m && b.rows[pre] == a.rows[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < n - pre && suf < m - pre && b.rows[n - 1 - suf] == a.rows[m - 1 - suf] {
        suf += 1;
    }
    // 열을 넣거나 지우면 모든 행이 달라지니, 같은 행에서 글이 같은 칸 수도 센다.
    let same_cells: usize = b
        .rows
        .iter()
        .zip(&a.rows)
        .map(|(rb, ra)| ra.cells.iter().filter(|c| rb.cells.iter().any(|d| d.blocks == c.blocks)).count())
        .sum();
    2 * (pre + suf) + same_cells + usize::from(n == m && ncols(b) == ncols(a))
}

/// 뒤 문서의 표마다 앞 문서에서 같은 표를 찾는다(없으면 새 표). 같은 Arc가 먼저, 나머지는 닮은 정도가 큰
/// 쌍부터 짝짓고 점수가 같으면 위치가 가까운 쪽. 표가 옮겨지거나 새 표가 들어오며 다른 표가 고쳐져도 짝이 어긋나지 않는다.
fn pair_tables(b: &[(&Arc<Block>, &Table)], a: &[(&Arc<Block>, &Table)]) -> Vec<Option<usize>> {
    let mut pair: Vec<Option<usize>> = a.iter().map(|(x, _)| b.iter().position(|(y, _)| Arc::ptr_eq(x, y))).collect();
    let mut used: Vec<bool> = (0..b.len()).map(|i| pair.contains(&Some(i))).collect();
    let free_a: Vec<usize> = (0..a.len()).filter(|k| pair[*k].is_none()).collect();
    let free_b: Vec<usize> = (0..b.len()).filter(|i| !used[*i]).collect();
    if free_a.is_empty() || free_b.is_empty() {
        return pair;
    }
    if free_a.len() * free_b.len() > 4096 {
        // 너무 많으면 차례대로.
        for (k, i) in free_a.iter().zip(&free_b) {
            pair[*k] = Some(*i);
        }
        return pair;
    }
    let mut cand: Vec<(usize, usize, usize, usize)> = Vec::new();
    for &k in &free_a {
        for &i in &free_b {
            let s = table_score(b[i].1, a[k].1);
            if s > 0 {
                cand.push((s, k.abs_diff(i), k, i));
            }
        }
    }
    cand.sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    for (_, _, k, i) in cand {
        if pair[k].is_none() && !used[i] {
            pair[k] = Some(i);
            used[i] = true;
        }
    }
    // 닮은 점이 하나도 없이 남은 표는 개수가 같을 때만 차례대로 고쳐진 표로 본다(새 표와 지운 표로 보면 동시 편집이 사라진다).
    let left_a: Vec<usize> = free_a.iter().copied().filter(|k| pair[*k].is_none()).collect();
    let left_b: Vec<usize> = free_b.iter().copied().filter(|i| !used[*i]).collect();
    if left_a.len() == left_b.len() {
        for (k, i) in left_a.iter().zip(&left_b) {
            pair[*k] = Some(*i);
        }
    }
    pair
}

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
    let pair = pair_tables(&b_tables, &a_tables);
    let tids: Vec<u64> = pair.iter().map(|p| p.map_or_else(|| ctx.ids.next_id(), |j| before_tids[j])).collect();
    let after_delta = blocks_to_delta(after, &mut |k, _| tids[k], &ctx.ra);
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

/// 칸 하나의 키: 행 id와 열 id. 칸 글·속성이 이 키 아래 있다.
fn cell_key(rid: u64, col: u64) -> String {
    format!("{rid}.{col}")
}

/// 그 행에서 열 `i`에서 시작하는 칸(덮인 열이나 행 밖이면 None)을 열 순서대로 편 목록.
fn starts(r: &Row, n: usize) -> Vec<Option<&Cell>> {
    let mut v = vec![None; n];
    let mut c = 0;
    for cell in &r.cells {
        if c < n {
            v[c] = Some(cell);
        }
        c += span_of(cell);
    }
    v
}

/// 열을 맞출 때 쓰는 지문: 짝지은 행마다 그 열에서 시작하는 칸의 (글, 걸침). 너비 같은 속성은 뺀다
/// (열을 넣으면 다른 열의 너비가 바뀔 수 있다).
#[derive(PartialEq)]
struct ColFp<'a>(Vec<Option<(&'a Blocks, usize)>>);

fn col_fp<'a>(rows: &[Vec<Option<&'a Cell>>], i: usize) -> ColFp<'a> {
    ColFp(rows.iter().map(|r| r[i].map(|c| (&c.blocks, span_of(c)))).collect())
}

fn diff_table(ctx: &mut Ctx, tid: u64, bt: &Table, at: &Table) -> Result<(), String> {
    if bt == at {
        return Ok(());
    }
    diff_map(&format!("t:{tid}:"), &table_map(bt, &ctx.rb), &table_map(at, &ctx.ra), &mut ctx.out);
    let (nb, na) = (ncols(bt), ncols(at));
    let rows_key = format!("rows:{tid}");
    let cols_key = format!("cols:{tid}");
    let b_rows = ctx.st.seq_ids(&rows_key);
    let b_cols = ctx.st.seq_ids(&cols_key);
    if b_rows.len() != bt.rows.len() || b_cols.len() != nb {
        return Err(format!("표 {tid}의 행·열 수가 상태와 다르다(행 {}/{}, 열 {}/{nb}) grid {:?}", b_rows.len(), bt.rows.len(), b_cols.len(), bt.grid));
    }
    let matched_rows = align(&bt.rows, &at.rows);
    let a_rows = seq_ops(&rows_key, &b_rows, &matched_rows, ctx.ids, &mut ctx.out);
    // 열 짝짓기: 짝지은 행들에서 같은 열끼리.
    let pairs: Vec<(&Row, &Row)> = matched_rows.iter().enumerate().filter_map(|(j, m)| m.map(|b| (&bt.rows[b], &at.rows[j]))).collect();
    let b_starts: Vec<Vec<Option<&Cell>>> = pairs.iter().map(|(b, _)| starts(b, nb)).collect();
    let a_starts: Vec<Vec<Option<&Cell>>> = pairs.iter().map(|(_, a)| starts(a, na)).collect();
    let b_fp: Vec<ColFp> = (0..nb).map(|i| col_fp(&b_starts, i)).collect();
    let a_fp: Vec<ColFp> = (0..na).map(|i| col_fp(&a_starts, i)).collect();
    let matched_cols = align(&b_fp, &a_fp);
    let a_cols = seq_ops(&cols_key, &b_cols, &matched_cols, ctx.ids, &mut ctx.out);
    // 열 너비(열마다 따로).
    for (j, m) in matched_cols.iter().enumerate() {
        let before = m.and_then(|i| ctx.st.reg.0.get(&width_key(b_cols[i])).cloned());
        let after = at.grid.get(j).map(|w| Value::from(*w));
        set_width(ctx, a_cols[j], before, after);
    }
    for (j, m) in matched_rows.iter().enumerate() {
        let rid = a_rows[j];
        let ar = &at.rows[j];
        let br = m.map(|b| &bt.rows[b]);
        let before_map = match br {
            Some(b) => row_map(b, nb, &ctx.rb),
            None => Map::new(),
        };
        diff_map(&format!("r:{rid}:"), &before_map, &row_map(ar, na, &ctx.ra), &mut ctx.out);
        let before_starts = br.map(|b| starts(b, nb));
        for (c, cell) in starts(ar, na).into_iter().enumerate() {
            let Some(cell) = cell else { continue };
            let key = cell_key(rid, a_cols[c]);
            let visible_before = match (&before_starts, matched_cols[c]) {
                (Some(bs), Some(i)) => bs[i],
                _ => None,
            };
            match visible_before {
                Some(bc) => diff_cell(ctx, &key, bc, cell)?,
                None => diff_cell_state(ctx, &key, cell)?,
            }
        }
    }
    Ok(())
}

fn width_key(col: u64) -> String {
    format!("gw:{col}")
}

fn set_width(ctx: &mut Ctx, col: u64, before: Option<Value>, after: Option<Value>) {
    if before == after {
        return;
    }
    let key = width_key(col);
    ctx.out.push(WordOp::Reg(match after {
        Some(v) => RegOp::set(key, v),
        None => RegOp::del(key),
    }));
}

/// 앞 칸이 문서에 보이는 칸과 같다고 믿고 차분을 뽑는다.
fn diff_cell(ctx: &mut Ctx, key: &str, bc: &Cell, ac: &Cell) -> Result<(), String> {
    if bc == ac {
        return Ok(());
    }
    diff_map(&format!("c:{key}:"), &cell_map(bc, &ctx.rb), &cell_map(ac, &ctx.ra), &mut ctx.out);
    diff_story(ctx, &format!("cell:{key}"), &bc.blocks, &ac.blocks)
}

/// 앞 칸이 문서에 보이지 않았다(새 칸이거나, 걸침에 덮여 있던 칸): 상태에 남은 값을 앞으로 삼는다.
fn diff_cell_state(ctx: &mut Ctx, key: &str, ac: &Cell) -> Result<(), String> {
    let prefix = format!("c:{key}:");
    let before = ctx.st.reg_map(&prefix);
    diff_map(&prefix, &before, &cell_map(ac, &ctx.ra), &mut ctx.out);
    let story = format!("cell:{key}");
    let blocks = project_story(ctx.st, &story).map_err(|e| e.to_string())?;
    diff_story(ctx, &story, &blocks, &ac.blocks)
}

fn new_table(ctx: &mut Ctx, tid: u64, t: &Table) -> Result<(), String> {
    diff_map(&format!("t:{tid}:"), &Map::new(), &table_map(t, &ctx.ra), &mut ctx.out);
    let n = ncols(t);
    let cols_key = format!("cols:{tid}");
    let cols = seq_ops(&cols_key, &[], &vec![None; n], ctx.ids, &mut ctx.out);
    for (j, c) in cols.iter().enumerate() {
        set_width(ctx, *c, None, t.grid.get(j).map(|w| Value::from(*w)));
    }
    let rows_key = format!("rows:{tid}");
    let rids = seq_ops(&rows_key, &[], &vec![None; t.rows.len()], ctx.ids, &mut ctx.out);
    for (rid, r) in rids.iter().zip(&t.rows) {
        diff_map(&format!("r:{rid}:"), &Map::new(), &row_map(r, n, &ctx.ra), &mut ctx.out);
        for (c, cell) in starts(r, n).into_iter().enumerate() {
            if let Some(cell) = cell {
                diff_cell_state(ctx, &cell_key(*rid, cols[c]), cell)?;
            }
        }
    }
    Ok(())
}

// ---------- 투영(상태 -> 문서) ----------

pub fn project_story(st: &WordDoc, key: &str) -> Result<Blocks, StoryError> {
    project_story_with(st, key, &Revs::of_state(st))
}

/// [`project_story`]에 상태의 변경 추적 대응(`Revs::of_state`)을 미리 구해 넘긴다(여러 스토리를 이어 투영할 때).
pub fn project_story_with(st: &WordDoc, key: &str, revs: &Revs) -> Result<Blocks, StoryError> {
    project_story_at(st, key, 0, revs)
}

fn project_story_at(st: &WordDoc, key: &str, depth: usize, revs: &Revs) -> Result<Blocks, StoryError> {
    if depth > MAX_DEPTH {
        return Err(StoryError::Bad("표가 너무 깊이 중첩됐다".into()));
    }
    delta_to_blocks(&st.story(key), &mut |tid| project_table(st, tid, depth + 1, revs), revs)
}

/// 상태에 없는 표(동시에 지워졌거나 아직 안 온 것)는 1x1 빈 표로 대신한다.
fn project_table(st: &WordDoc, tid: u64, depth: usize, revs: &Revs) -> Result<Table, StoryError> {
    let rows_key = format!("rows:{tid}");
    if !st.seqs.contains_key(&rows_key) && st.reg_map(&format!("t:{tid}:")).is_empty() {
        return Ok(Table::new(1, 1, 72.0));
    }
    let mut m = st.reg_map(&format!("t:{tid}:"));
    let cols = st.seq_ids(&format!("cols:{tid}"));
    // 열 너비: 하나라도 있으면 그리드가 있다.
    let widths: Vec<Option<f32>> = cols.iter().map(|c| st.reg.0.get(&width_key(*c)).and_then(|v| v.as_f64()).map(|w| w as f32)).collect();
    let grid_len = m.remove(GRID_LEN).and_then(|v| v.as_u64()).map_or(cols.len(), |n| n as usize);
    let grid: Vec<f32> = if widths.iter().any(Option::is_some) { widths.iter().take(grid_len).map(|w| w.unwrap_or(0.0)).collect() } else { Vec::new() };
    let controls = take_ctl(&mut m)?;
    let mut rows = Vec::new();
    for rid in st.seq_ids(&rows_key) {
        let mut rm = st.reg_map(&format!("r:{rid}:"));
        let cover = rm.remove(COVER).and_then(|v| v.as_u64()).map_or(cols.len(), |n| (n as usize).min(cols.len()));
        let rcontrols = take_ctl(&mut rm)?;
        let mut cells = Vec::new();
        let mut c = 0;
        while c < cover {
            let mut cell = project_cell(st, &cell_key(rid, cols[c]), depth, revs)?;
            // 동시에 열이 지워져 걸침이 표 밖으로 나가면 남은 열까지만 덮는다.
            if c + span_of(&cell) > cover {
                cell.props.span = (cover - c) as u32;
            }
            c += span_of(&cell);
            cells.push(cell);
        }
        rows.push(Row { props: from_map(rm, revs)?, cells, controls: rcontrols });
    }
    Ok(Table { props: from_map(m, revs)?, grid, rows, controls })
}

/// 칸 하나. 상태에 아무것도 없는 칸(동시에 행과 열이 따로 생겼다)은 빈 칸이다.
fn project_cell(st: &WordDoc, key: &str, depth: usize, revs: &Revs) -> Result<Cell, StoryError> {
    let mut cm = st.reg_map(&format!("c:{key}:"));
    let story = format!("cell:{key}");
    if cm.is_empty() && st.story(&story).is_empty() {
        return Ok(Cell::empty());
    }
    let controls = take_ctl(&mut cm)?;
    Ok(Cell { props: from_map(cm, revs)?, blocks: project_story_at(st, &story, depth, revs)?, controls })
}
