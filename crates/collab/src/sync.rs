//! 편집기 쪽 동시 편집 상태기계: 공용 `SyncClient`에 word 상태(확정·로컬 투영)와 id 구간을 붙인다.
//!
//! 호스트(craft-bridge)와의 순서
//! - 열기: `WordSync::open(문서, rev, last_seq)`; welcome마다 `welcome_floor`.
//! - 편집 한 번 뒤: `local_edit(편집 전, 편집 후)` -> `next_send()`로 나갈 묶음을 꺼낸다.
//! - 확정 항목 도착: `receive(항목, &mut 문서)`가 원격 변경을 문서에 적용한다(undo·dirty는 부르는 쪽이 만들지 않는다).
//! - reset: 새 저장본으로 `reset(새 문서, rev)`.

use std::collections::VecDeque;

use craft_collab_ot::client::{Batch, ClientError, Entry, Received, SyncClient};
use craft_collab_ot::core::{transform_seq, Doc, Invert};
use craft_collab_ot::text::TextOp;
use wordcraft_doc::{Document, Pos};

use crate::ops::{apply_ops, diff_docs, state_of, state_with_ids, sync_document};
use crate::state::{IdGen, WordDoc, WordOp};

/// 서버가 연결마다 준 id 구간 `[from, from + count)`.
#[derive(Default, Debug)]
pub struct IdPool {
    ranges: VecDeque<(u64, u64)>,
    /// 구간이 모자라 id를 못 내준 적이 있다(그 편집의 op는 버려야 한다).
    exhausted: bool,
}

impl IdPool {
    pub fn add_lease(&mut self, from: u64, count: u64) {
        if count > 0 {
            self.ranges.push_back((from, from + count));
        }
    }
    pub fn available(&self) -> u64 {
        self.ranges.iter().map(|(a, b)| b - a).sum()
    }
}

impl IdGen for IdPool {
    fn next_id(&mut self) -> u64 {
        while let Some((a, b)) = self.ranges.front_mut() {
            if *a < *b {
                *a += 1;
                return *a - 1;
            }
            self.ranges.pop_front();
        }
        self.exhausted = true;
        0
    }
}

#[derive(Debug)]
pub enum SyncError {
    Client(ClientError),
    /// 상태와 문서가 어긋났다. 문서를 다시 열어야 한다.
    Diverged(String),
    /// id 구간이 모자라 이 편집을 보내지 못했다. 구간을 더 받은 뒤 다시 시도한다.
    IdsExhausted,
}
impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Client(e) => write!(f, "{e}"),
            SyncError::Diverged(m) => write!(f, "상태가 문서와 어긋남: {m}"),
            SyncError::IdsExhausted => write!(f, "id 구간이 모자람"),
        }
    }
}
impl std::error::Error for SyncError {}
impl From<ClientError> for SyncError {
    fn from(e: ClientError) -> Self {
        SyncError::Client(e)
    }
}

pub struct WordSync {
    client: SyncClient<WordOp>,
    /// 서버가 확정한 모델.
    confirmed: WordDoc,
    /// 확정 + 내 미확정 편집(엔진 문서의 투영).
    local: WordDoc,
    pub ids: IdPool,
}

impl WordSync {
    /// 저장본(`rev`)으로 연 문서에서 시작한다. `last_seq`는 welcome.lastSeq.
    pub fn open(doc: &Document, rev: u64, last_seq: u64) -> Result<Self, String> {
        let st = state_of(doc)?;
        Ok(WordSync { client: SyncClient::new(rev, last_seq), confirmed: st.clone(), local: st, ids: IdPool::default() })
    }

    /// [`Self::open`] with the ids of a snapshot's id table ([`crate::id_table`]).
    pub fn open_with_ids(doc: &Document, rev: u64, last_seq: u64, ids: &[u64]) -> Result<Self, String> {
        let st = state_with_ids(doc, ids)?;
        Ok(WordSync { client: SyncClient::new(rev, last_seq), confirmed: st.clone(), local: st, ids: IdPool::default() })
    }

    pub fn rev(&self) -> u64 {
        self.client.rev()
    }
    pub fn safe_rev(&self) -> u64 {
        self.client.safe_rev()
    }
    pub fn has_pending(&self) -> bool {
        self.client.has_pending()
    }
    pub fn welcome_floor(&mut self, floor: u64) {
        self.client.welcome_floor(floor);
    }
    pub fn set_floor(&mut self, floor: u64) {
        self.client.set_floor(floor);
    }
    pub fn next_send(&mut self) -> Option<Batch<WordOp>> {
        self.client.next_send()
    }
    pub fn resend(&self) -> Option<Batch<WordOp>> {
        self.client.resend()
    }
    pub fn local_state(&self) -> &WordDoc {
        &self.local
    }
    pub fn confirmed_state(&self) -> &WordDoc {
        &self.confirmed
    }

    /// 로컬 편집 한 번(엔진 문서 `before` -> `after`)을 op로 뽑아 쌓는다. 바뀐 게 없으면 아무 일도 없다.
    /// 돌려주는 값: 이 편집을 되돌리는 op 열(편집 직후 상태에 적용한다).
    pub fn local_edit(&mut self, before: &Document, after: &Document) -> Result<Vec<WordOp>, SyncError> {
        self.ids.exhausted = false;
        let ops = diff_docs(&self.local, before, after, &mut self.ids).map_err(SyncError::Diverged)?;
        if self.ids.exhausted {
            return Err(SyncError::IdsExhausted);
        }
        let mut inverse = Vec::new();
        for op in &ops {
            inverse.splice(0..0, op.invert(&self.local));
            self.local.apply(op).map_err(|e| SyncError::Diverged(e.to_string()))?;
        }
        self.client.local_edit(ops);
        Ok(inverse)
    }

    /// 되돌리기·다시 하기: 이미 op 모양인 편집을 로컬 상태와 문서에 적용하고 보낼 묶음에 쌓는다.
    /// 돌려주는 값: 이 편집을 되돌리는 op 열(다시 하기 쪽으로 쌓는다).
    pub fn apply_local(&mut self, ops: &[WordOp], doc: &mut Document) -> Result<Vec<WordOp>, SyncError> {
        let mut inverse = Vec::new();
        let mut local = self.local.clone();
        for op in ops {
            inverse.splice(0..0, op.invert(&local));
            local.apply(op).map_err(|e| SyncError::Diverged(e.to_string()))?;
        }
        sync_document(&local, doc).map_err(|e| SyncError::Diverged(e.to_string()))?;
        self.local = local;
        self.client.local_edit(ops.to_vec());
        Ok(inverse)
    }

    /// 서버가 확정한 항목을 받아 원격 변경을 `doc`에 적용한다.
    /// 돌려주는 값: 로컬 상태에 새로 적용된 원격 op들(문서가 바뀐 것; 비면 바뀐 게 없다). 되돌리기 목록이 이걸로 변환된다.
    pub fn receive(&mut self, e: &Entry<WordOp>, doc: &mut Document) -> Result<Vec<WordOp>, SyncError> {
        self.receive_with(e, doc, &mut [])
    }

    /// [`Self::receive`]와 같되 `positions`(캐럿·선택·남의 위치)를 원격 편집에 맞춰 옮긴다.
    pub fn receive_with(&mut self, e: &Entry<WordOp>, doc: &mut Document, positions: &mut [&mut Pos]) -> Result<Vec<WordOp>, SyncError> {
        let Received { old, confirmed, local, .. } = self.client.receive(e)?;
        if old {
            return Ok(Vec::new());
        }
        for op in &confirmed {
            self.confirmed.apply(op).map_err(|x| SyncError::Diverged(x.to_string()))?;
        }
        if local.is_empty() {
            return Ok(Vec::new());
        }
        // 위치는 적용 전 문서·상태에서 잡아 두고, 적용한 뒤 새 문서에서 푼다.
        let mut anchors: Vec<_> = positions.iter().map(|p| crate::cursor::anchor(doc, &self.local, p)).collect();
        apply_ops(&mut self.local, doc, &local).map_err(|x| SyncError::Diverged(x.to_string()))?;
        for (p, a) in positions.iter_mut().zip(anchors.iter_mut()) {
            let Some(a) = a else { continue };
            crate::cursor::shift(a, &local);
            if let Some(q) = crate::cursor::resolve(doc, &self.local, a) {
                **p = q;
            }
        }
        Ok(local)
    }

    /// 새 저장본(`rev`)으로 다시 열었다. 버려진 미확정 편집 중 글 op는 새 문서 위에 다시 얹는다
    /// (옛 확정본 -> 새 저장본의 변경에 대해 변환). 표·키 맵 편집은 id가 달라져 얹지 못하고 개수를 돌려준다.
    pub fn reset(&mut self, new_doc: &mut Document, rev: u64, table: Option<&[u64]>) -> Result<usize, SyncError> {
        let old_confirmed = std::mem::take(&mut self.confirmed);
        let pending = self.client.reset(rev);
        let mut old_doc = Document::default();
        sync_document(&old_confirmed, &mut old_doc).map_err(|e| SyncError::Diverged(e.to_string()))?;
        let theirs = diff_docs(&old_confirmed, &old_doc, new_doc, &mut crate::state::Counter(1 << 45)).map_err(SyncError::Diverged)?;
        // id 표가 있으면 새 문서의 표·행·열이 지금 쓰는 id를 그대로 갖는다: 모든 미확정 편집을 다시 얹을 수 있다.
        let st = match table {
            Some(t) => state_with_ids(new_doc, t),
            None => state_of(new_doc),
        }
        .map_err(SyncError::Diverged)?;
        self.confirmed = st.clone();
        self.local = st;
        let text = |ops: &[WordOp]| -> Vec<WordOp> {
            ops.iter().filter(|o| table.is_some() || matches!(o, WordOp::Text(t) if is_story(&t.key))).cloned().collect()
        };
        let (mine, _) = transform_seq(&text(&pending), &text(&theirs), false);
        let mut lost = pending.len() - text(&pending).len();
        let mut applied = Vec::new();
        for op in mine {
            let ok = match &op {
                WordOp::Text(TextOp { key, .. }) => table.is_some() || self.local.text.0.contains_key(key),
                _ => table.is_some(),
            };
            if ok && self.local.apply(&op).is_ok() {
                applied.push(op);
            } else {
                lost += 1;
            }
        }
        sync_document(&self.local, new_doc).map_err(|e| SyncError::Diverged(e.to_string()))?;
        self.client.local_edit(applied);
        Ok(lost)
    }
}

/// 내 되돌리기(또는 다시 하기) 목록을 남의 변경에 맞춘다. `stack`은 오래된 것부터 최신까지 각 단계의 되돌림 op이고,
/// 최신 단계는 현재 상태에, 그 아래 단계는 윗 단계를 되돌린 뒤의 상태에 적용되는 모양이다.
/// 남의 op(`remote`, 현재 상태에 적용되는 모양)를 최신 단계부터 차례로 통과시킨다.
pub fn rebase_stack<'a>(stack: impl DoubleEndedIterator<Item = &'a mut Vec<WordOp>>, remote: &[WordOp]) {
    let mut r = remote.to_vec();
    for inv in stack.rev() {
        let (inv2, r2) = transform_seq(inv, &r, false);
        *inv = inv2;
        r = r2;
    }
}

fn is_story(key: &str) -> bool {
    key == "body" || key.starts_with("part:")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use wordcraft_doc::props::CharProps;
    use wordcraft_doc::{Block, Cell, Paragraph, Table};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    const WORDS: [&str; 5] = ["가", "b", "é", "😀", "xy"];

    fn para(t: &str) -> Arc<Block> {
        Arc::new(Block::Para(Paragraph::with_text(t, CharProps::default())))
    }

    fn start_doc() -> Document {
        let mut d = Document::default();
        let mut t = Table::new(2, 2, 200.0);
        for row in t.rows.iter_mut() {
            for cell in row.cells.iter_mut() {
                cell.blocks = vec![para("칸")];
            }
        }
        d.body = vec![para("첫 단락"), Arc::new(Block::Table(t)), para("끝 단락")];
        d
    }

    /// 문단 하나의 글을 무작위로 고친다.
    fn edit_para(r: &mut Rng, blocks: &mut Vec<Arc<Block>>) {
        let paras: Vec<usize> = (0..blocks.len()).filter(|i| matches!(&*blocks[*i], Block::Para(_))).collect();
        if paras.is_empty() {
            blocks.push(para("새"));
            return;
        }
        let i = paras[r.below(paras.len())];
        let Block::Para(p) = &*blocks[i] else { return };
        let mut p = p.clone();
        let bounds: Vec<usize> = p.text.char_indices().map(|(i, _)| i).chain([p.text.len()]).collect();
        let off = bounds[r.below(bounds.len())];
        if r.below(3) == 0 && off < p.text.len() {
            let end = bounds.iter().copied().find(|b| *b > off).unwrap_or(p.text.len());
            let _ = p.delete(off, end);
        } else {
            let _ = p.insert_text(off, WORDS[r.below(WORDS.len())], &CharProps::default());
        }
        blocks[i] = Arc::new(Block::Para(p));
    }

    /// 문서를 무작위로 한 번 고친다(본문 글·표 칸 글·행 삽입/삭제·단락 추가/삭제).
    fn random_edit(r: &mut Rng, doc: &mut Document) {
        match r.below(20) {
            14 => {
                let n = doc.styles.styles.len();
                if n > 0 {
                    let i = r.below(n);
                    doc.styles.styles[i].name = format!("이름{}", r.below(4));
                }
            }
            15 => doc.settings.track_changes = !doc.settings.track_changes,
            16 => {
                let id = 100 + r.below(5) as u32;
                if doc.comments.remove(&id).is_none() {
                    doc.comments.insert(id, wordcraft_doc::Comment { author: format!("저자{}", r.below(3)), part: id, ..Default::default() });
                }
            }
            17 => {
                if r.below(3) == 0 {
                    doc.revisions.pop();
                } else {
                    doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Insert, "x", format!("d{}", r.below(3))));
                }
            }
            18 => doc.core.title = format!("제목{}", r.below(4)),
            19 => {
                let n = doc.styles.styles.len();
                if r.below(2) == 0 || n < 2 {
                    let mut st = doc.styles.styles[0].clone();
                    st.id = format!("S{}", r.below(6));
                    st.name = format!("새{}", r.below(3));
                    if let Some(old) = doc.styles.styles.iter_mut().find(|x| x.id == st.id) {
                        *old = st;
                    } else {
                        doc.styles.styles.push(st);
                    }
                } else {
                    doc.styles.styles.pop();
                }
            }
            0..=2 => edit_para(r, &mut doc.body),
            3..=4 => {
                let tabs: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Table(_))).collect();
                if let Some(&ti) = tabs.get(r.below(tabs.len().max(1))) {
                    let Block::Table(t) = &*doc.body[ti] else { return };
                    let mut t = t.clone();
                    if !t.rows.is_empty() {
                        let ri = r.below(t.rows.len());
                        if !t.rows[ri].cells.is_empty() {
                            let ci = r.below(t.rows[ri].cells.len());
                            edit_para(r, &mut t.rows[ri].cells[ci].blocks);
                        }
                    }
                    doc.body[ti] = Arc::new(Block::Table(t));
                }
            }
            5 => {
                let tabs: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Table(_))).collect();
                if let Some(&ti) = tabs.get(r.below(tabs.len().max(1))) {
                    let Block::Table(t) = &*doc.body[ti] else { return };
                    let mut t = t.clone();
                    if r.below(2) == 0 || t.rows.len() <= 1 {
                        let at = r.below(t.rows.len() + 1);
                        let mut row = t.rows.first().cloned().unwrap_or_else(|| Table::new(1, t.grid.len().max(1), 100.0).rows[0].clone());
                        for c in row.cells.iter_mut() {
                            let span = c.props.span;
                            *c = Cell::with_text("새 행");
                            c.props.span = span.max(1);
                        }
                        t.rows.insert(at, row);
                    } else {
                        let at = r.below(t.rows.len());
                        t.rows.remove(at);
                    }
                    doc.body[ti] = Arc::new(Block::Table(t));
                }
            }
            8 | 9 => with_table(r, doc, |r, t| {
                let n = t.grid.len();
                if n == 0 {
                    return;
                }
                if r.below(2) == 0 || n <= 1 {
                    // 열 삽입(모든 행의 같은 열 자리에 칸, 그리드 너비도). 걸친 칸 안이면 그 칸이 넓어진다.
                    let at = r.below(n + 1);
                    for row in t.rows.iter_mut() {
                        let mut start = 0;
                        let mut idx = row.cells.len();
                        for (k, c) in row.cells.iter_mut().enumerate() {
                            let sp = (c.props.span as usize).max(1);
                            if start >= at {
                                idx = k;
                                break;
                            }
                            if at < start + sp {
                                c.props.span = sp as u32 + 1;
                                idx = usize::MAX;
                                break;
                            }
                            start += sp;
                        }
                        if idx != usize::MAX {
                            let mut c = Cell::with_text("새 열");
                            c.props.span = 1;
                            row.cells.insert(idx, c);
                        }
                    }
                    t.grid.insert(at, 40.0 + r.below(50) as f32);
                } else {
                    let at = r.below(n);
                    for row in t.rows.iter_mut() {
                        let mut start = 0;
                        for k in 0..row.cells.len() {
                            let sp = (row.cells[k].props.span as usize).max(1);
                            if at < start + sp {
                                if sp > 1 {
                                    row.cells[k].props.span = sp as u32 - 1;
                                } else {
                                    row.cells.remove(k);
                                }
                                break;
                            }
                            start += sp;
                        }
                    }
                    t.grid.remove(at);
                }
            }),
            10 => {
                // 새 표 삽입과 다른 표 수정이 한 번에.
                edit_para_in_first_table(r, doc);
                let at = r.below(doc.body.len() + 1);
                doc.body.insert(at, Arc::new(Block::Table(Table::new(1 + r.below(2), 1 + r.below(3), 150.0))));
            }
            11 => {
                // 표 옮기기.
                let tabs: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Table(_))).collect();
                if let Some(&ti) = tabs.get(r.below(tabs.len().max(1))) {
                    let b = doc.body.remove(ti);
                    let at = r.below(doc.body.len() + 1);
                    doc.body.insert(at, b);
                }
            }
            12 => with_table(r, doc, |r, t| {
                // 가로 병합: 한 행의 칸 둘을 하나로.
                if t.rows.is_empty() {
                    return;
                }
                let ri = r.below(t.rows.len());
                let row = &mut t.rows[ri];
                if row.cells.len() >= 2 {
                    let ci = r.below(row.cells.len() - 1);
                    let span = row.cells[ci].props.span.max(1) + row.cells[ci + 1].props.span.max(1);
                    row.cells.remove(ci + 1);
                    row.cells[ci].props.span = span;
                }
            }),
            13 => with_table(r, doc, |r, t| {
                // 열 너비·칸 속성.
                if !t.grid.is_empty() {
                    let i = r.below(t.grid.len());
                    t.grid[i] = 30.0 + r.below(100) as f32;
                }
            }),
            6 => {
                let at = r.below(doc.body.len() + 1);
                doc.body.insert(at, para(WORDS[r.below(WORDS.len())]));
            }
            _ => {
                let paras: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Para(_))).collect();
                if paras.len() > 1 {
                    doc.body.remove(paras[r.below(paras.len())]);
                }
            }
        }
    }

    /// 본문의 표 하나를 골라 고친다.
    fn with_table(r: &mut Rng, doc: &mut Document, f: impl FnOnce(&mut Rng, &mut Table)) {
        let tabs: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Table(_))).collect();
        if let Some(&ti) = tabs.get(r.below(tabs.len().max(1))) {
            let Block::Table(t) = &*doc.body[ti] else { return };
            let mut t = t.clone();
            f(r, &mut t);
            doc.body[ti] = Arc::new(Block::Table(t));
        }
    }

    fn edit_para_in_first_table(r: &mut Rng, doc: &mut Document) {
        with_table(r, doc, |r, t| {
            if let Some(row) = t.rows.first_mut()
                && let Some(cell) = row.cells.first_mut()
            {
                edit_para(r, &mut cell.blocks);
            }
        });
    }

    /// 모든 표가 직사각형이다: 행마다 덮는 열 수가 같고 그리드 너비 수와 맞는다.
    fn assert_rect(doc: &Document, ctx: &str) {
        for b in &doc.body {
            if let Block::Table(t) = &**b {
                let covers: Vec<usize> = t.rows.iter().map(|r| r.cells.iter().map(|c| (c.props.span as usize).max(1)).sum()).collect();
                assert!(covers.windows(2).all(|w| w[0] == w[1]), "{ctx}: 행마다 열 수가 다름 {covers:?} grid {:?} spans {:?}", t.grid, t.rows.iter().map(|r| r.cells.iter().map(|c| c.props.span).collect::<Vec<_>>()).collect::<Vec<_>>());
                if let Some(c) = covers.first() {
                    assert!(t.grid.is_empty() || t.grid.len() == *c, "{ctx}: 그리드 {:?} != 열 {c} spans {:?}", t.grid, t.rows.iter().map(|r| r.cells.iter().map(|c| c.props.span).collect::<Vec<_>>()).collect::<Vec<_>>());
                }
            }
        }
    }

    struct Site {
        sync: WordSync,
        doc: Document,
    }

    fn run(seed: u64, sites: usize, steps: usize) {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let init = start_doc();
        let mut ss: Vec<Site> = (0..sites)
            .map(|i| {
                let mut sync = WordSync::open(&init, 0, 0).unwrap();
                sync.ids.add_lease((i as u64 + 1) * 1_000_000, 1_000_000);
                Site { sync, doc: init.clone() }
            })
            .collect();
        let mut log: u64 = 0;
        let mut up: Vec<VecDeque<(u64, Vec<WordOp>, u64)>> = vec![VecDeque::new(); sites];
        let mut down: Vec<VecDeque<(u64, u64, usize, Vec<WordOp>)>> = vec![VecDeque::new(); sites];
        let mut budget = steps;
        loop {
            let mut evs = vec![];
            for c in 0..sites {
                if budget > 0 {
                    evs.push((0, c));
                }
                if !up[c].is_empty() {
                    evs.push((1, c));
                }
                if !down[c].is_empty() {
                    evs.push((2, c));
                }
            }
            if evs.is_empty() {
                break;
            }
            let (k, c) = evs[r.below(evs.len())];
            match k {
                0 => {
                    budget -= 1;
                    let before = ss[c].doc.clone();
                    random_edit(&mut r, &mut ss[c].doc);
                    assert_rect(&ss[c].doc, &format!("seed {seed} 생성기 site {c}"));
                    let after = ss[c].doc.clone();
                    ss[c].sync.local_edit(&before, &after).unwrap();
                }
                1 => {
                    let (base, ops, _) = up[c].pop_front().unwrap();
                    log += 1;
                    for q in down.iter_mut() {
                        q.push_back((log, base, c, ops.clone()));
                    }
                }
                _ => {
                    let (rev, base, from, ops) = down[c].pop_front().unwrap();
                    let own = from == c;
                    let site = &mut ss[c];
                    site.sync.receive(&Entry { rev, base, own, ops }, &mut site.doc).unwrap();
                    assert_rect(&site.doc, &format!("seed {seed} 받은 뒤 site {c}"));
                }
            }
            for i in 0..sites {
                if let Some(b) = ss[i].sync.next_send() {
                    up[i].push_back((b.base, b.ops, b.seq));
                }
            }
        }
        let first = ss[0].sync.confirmed_state().canon();
        for (i, s) in ss.iter().enumerate() {
            assert!(!s.sync.has_pending(), "seed {seed} site {i} 미확정이 남음");
            assert_eq!(s.sync.confirmed_state().canon(), first, "seed {seed} site {i} 확정 상태가 다름");
            assert_eq!(s.sync.local_state().canon(), first, "seed {seed} site {i} 로컬 != 확정");
            assert_eq!(s.doc.body, ss[0].doc.body, "seed {seed} site {i} 본문이 다름");
            assert_rect(&s.doc, &format!("seed {seed} site {i}"));
            // 상태를 투영하면 문서와 같다(불변식).
            let mut proj = Document::default();
            sync_document(s.sync.local_state(), &mut proj).unwrap();
            assert_eq!(proj.body, s.doc.body, "seed {seed} site {i} 투영 != 문서");
            assert_eq!(proj.comments, s.doc.comments, "seed {seed} site {i} 주석 투영");
            assert_eq!(proj.revisions, s.doc.revisions, "seed {seed} site {i} 변경 추적 투영");
            assert_eq!(proj.settings, s.doc.settings, "seed {seed} site {i} 설정 투영");
            assert_eq!(proj.core, s.doc.core, "seed {seed} site {i} 속성 투영");
            assert_eq!(proj.styles.styles.len(), s.doc.styles.styles.len(), "seed {seed} site {i} 스타일 투영");
            let by_id = |d: &Document| {
                let mut v = d.styles.styles.clone();
                v.sort_by(|a, b| a.id.cmp(&b.id));
                v
            };
            assert_eq!(by_id(&s.doc), by_id(&ss[0].doc), "seed {seed} site {i} 스타일이 다름");
            assert_eq!(s.doc.comments, ss[0].doc.comments, "seed {seed} site {i} 주석이 다름");
            assert_eq!(s.doc.revisions, ss[0].doc.revisions, "seed {seed} site {i} 변경 추적이 다름");
            assert_eq!(s.doc.settings, ss[0].doc.settings, "seed {seed} site {i} 설정이 다름");
        }
    }

    #[test]
    fn two_to_four_sites_converge_with_real_documents() {
        for seed in 0..300 {
            for sites in 2..=4 {
                run(seed, sites, 30);
            }
        }
    }

    fn table_of(d: &Document) -> &Table {
        d.body.iter().find_map(|b| if let Block::Table(t) = &**b { Some(t) } else { None }).unwrap()
    }

    fn insert_col(d: &mut Document, at: usize, w: f32) {
        with_table(&mut Rng(1), d, |_, t| {
            for row in t.rows.iter_mut() {
                row.cells.insert(at, Cell::with_text("열"));
            }
            t.grid.insert(at, w);
        });
    }

    fn delete_col(d: &mut Document, at: usize) {
        with_table(&mut Rng(1), d, |_, t| {
            for row in t.rows.iter_mut() {
                row.cells.remove(at);
            }
            t.grid.remove(at);
        });
    }

    /// 두 사람이 서버를 거쳐 서로의 op를 받는다(둘 다 보낸 뒤).
    fn exchange(a: &mut Site, b: &mut Site) {
        let (ba, bb) = (a.sync.next_send().unwrap(), b.sync.next_send().unwrap());
        let ea = Entry { rev: 1, base: ba.base, own: false, ops: ba.ops.clone() };
        let eb = Entry { rev: 2, base: bb.base, own: false, ops: bb.ops.clone() };
        a.sync.receive(&Entry { own: true, ..ea.clone() }, &mut a.doc).unwrap();
        a.sync.receive(&eb, &mut a.doc).unwrap();
        b.sync.receive(&ea, &mut b.doc).unwrap();
        b.sync.receive(&Entry { own: true, ..eb.clone() }, &mut b.doc).unwrap();
    }

    fn pair() -> (Site, Site) {
        let init = start_doc();
        let mk = |i: u64| {
            let mut sync = WordSync::open(&init, 0, 0).unwrap();
            sync.ids.add_lease(i * 1_000_000, 1_000_000);
            Site { sync, doc: init.clone() }
        };
        (mk(1), mk(2))
    }

    #[test]
    fn concurrent_column_inserts_at_the_same_place_make_two_columns() {
        let (mut a, mut b) = pair();
        let (ba, bb) = (a.doc.clone(), b.doc.clone());
        insert_col(&mut a.doc, 1, 40.0);
        insert_col(&mut b.doc, 1, 60.0);
        a.sync.local_edit(&ba, &a.doc).unwrap();
        b.sync.local_edit(&bb, &b.doc).unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.doc.body, b.doc.body);
        let t = table_of(&a.doc);
        assert_eq!(t.grid.len(), 4);
        assert!(t.rows.iter().all(|r| r.cells.len() == 4));
        assert_rect(&a.doc, "열 삽입");
    }

    #[test]
    fn column_delete_and_insert_at_once_stay_rectangular() {
        let (mut a, mut b) = pair();
        let (ba, bb) = (a.doc.clone(), b.doc.clone());
        delete_col(&mut a.doc, 0);
        insert_col(&mut b.doc, 1, 60.0);
        a.sync.local_edit(&ba, &a.doc).unwrap();
        b.sync.local_edit(&bb, &b.doc).unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.doc.body, b.doc.body);
        let t = table_of(&a.doc);
        assert_eq!(t.grid.len(), 2);
        assert!(t.rows.iter().all(|r| r.cells.len() == 2));
    }

    #[test]
    fn new_table_and_edit_of_another_pair_by_identity() {
        let (mut a, mut b) = pair();
        let (ba, bb) = (a.doc.clone(), b.doc.clone());
        // A: 앞에 새 표를 넣으면서 기존 표의 칸 글을 고친다.
        with_table(&mut Rng(1), &mut a.doc, |_, t| t.rows[0].cells[0].blocks = vec![para("고침")]);
        a.doc.body.insert(0, Arc::new(Block::Table(Table::new(1, 1, 50.0))));
        // B: 기존 표의 다른 칸을 고친다.
        with_table(&mut Rng(1), &mut b.doc, |_, t| t.rows[1].cells[1].blocks = vec![para("저쪽")]);
        a.sync.local_edit(&ba, &a.doc).unwrap();
        b.sync.local_edit(&bb, &b.doc).unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.doc.body, b.doc.body);
        let tables: Vec<&Table> = a.doc.body.iter().filter_map(|x| if let Block::Table(t) = &**x { Some(t) } else { None }).collect();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[1].rows[0].cells[0].blocks, vec![para("고침")]);
        assert_eq!(tables[1].rows[1].cells[1].blocks, vec![para("저쪽")]);
    }

    /// 되돌리기 목록이 있는 사이트(시험용): 편집마다 되돌림 op를 쌓고 남의 변경이 오면 맞춘다.
    struct Undoer {
        steps: Vec<Vec<WordOp>>,
    }

    fn type_at(d: &mut Document, para_i: usize, off: usize, s: &str) {
        let Block::Para(p) = &*d.body[para_i] else { panic!() };
        let mut p = p.clone();
        p.insert_text(off, s, &CharProps::default()).unwrap();
        d.body[para_i] = Arc::new(Block::Para(p));
    }

    fn text_of(d: &Document, i: usize) -> String {
        let Block::Para(p) = &*d.body[i] else { panic!() };
        p.text.clone()
    }

    #[test]
    fn undo_reverts_only_my_own_edits() {
        let (mut a, mut b) = pair();
        let mut ua = Undoer { steps: Vec::new() };
        // A는 첫 단락 앞에, B는 끝 단락 뒤에 쓴다.
        let before = a.doc.clone();
        type_at(&mut a.doc, 0, 0, "A:");
        ua.steps.push(a.sync.local_edit(&before, &a.doc).unwrap());
        let before = b.doc.clone();
        let end = text_of(&b.doc, 2).len();
        type_at(&mut b.doc, 2, end, ":B");
        b.sync.local_edit(&before, &b.doc).unwrap();
        // B가 같은 단락 앞에도 쓴다(A의 되돌림 자리가 밀려야 한다).
        let before = b.doc.clone();
        type_at(&mut b.doc, 0, 0, "b>");
        b.sync.local_edit(&before, &b.doc).unwrap();
        // 서버 순서: A, B(끝), B(앞). 둘 다 모두 받는다.
        let (ba, bb1) = (a.sync.next_send().unwrap(), b.sync.next_send().unwrap());
        let ea = Entry { rev: 1, base: ba.base, own: false, ops: ba.ops.clone() };
        let eb = Entry { rev: 2, base: bb1.base, own: false, ops: bb1.ops.clone() };
        a.sync.receive(&Entry { own: true, ..ea.clone() }, &mut a.doc).unwrap();
        let remote = a.sync.receive(&eb, &mut a.doc).unwrap();
        rebase_stack(ua.steps.iter_mut(), &remote);
        b.sync.receive(&ea, &mut b.doc).unwrap();
        b.sync.receive(&Entry { own: true, ..eb.clone() }, &mut b.doc).unwrap();
        assert_eq!(a.doc.body, b.doc.body);
        assert_eq!(text_of(&a.doc, 0), "A:b>첫 단락");
        // A가 되돌리면 "A:"만 사라지고 B의 글은 남는다.
        let inv = ua.steps.pop().unwrap();
        a.sync.apply_local(&inv, &mut a.doc).unwrap();
        assert_eq!(text_of(&a.doc, 0), "b>첫 단락");
        assert!(text_of(&a.doc, 2).ends_with(":B"));
        // 그 되돌림이 B에게도 같은 결과로 간다.
        let bu = a.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 3, base: bu.base, own: false, ops: bu.ops }, &mut b.doc).unwrap();
        assert_eq!(a.doc.body, b.doc.body);
    }

    /// 오래 끊겼다가 새 저장본으로 다시 열 때: id 표가 있으면 표·열 편집까지 모두 다시 얹힌다.
    #[test]
    fn reset_keeps_table_edits_when_ids_survive_the_snapshot() {
        let (mut a, mut b) = pair();
        // A는 열을 넣고 칸 글을 고쳤지만 서버에 닿지 않았다.
        let before = a.doc.clone();
        insert_col(&mut a.doc, 1, 40.0);
        with_table(&mut Rng(1), &mut a.doc, |_, t| t.rows[1].cells[0].blocks = vec![para("내 칸")]);
        a.sync.local_edit(&before, &a.doc).unwrap();
        // B의 글이 확정되어 저장본(rev 1)에 들어갔다.
        let before = b.doc.clone();
        type_at(&mut b.doc, 0, 0, "B:");
        b.sync.local_edit(&before, &b.doc).unwrap();
        let bb = b.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 1, base: bb.base, own: true, ops: bb.ops }, &mut b.doc).unwrap();
        let mut snap = start_doc();
        sync_document(b.sync.confirmed_state(), &mut snap).unwrap();
        let table = crate::ops::id_table(b.sync.confirmed_state(), &snap).unwrap();
        // 저장본을 다시 열면 새 문서다(id 정보는 문서에 없다).
        let mut reopened = snap.clone();
        let lost = a.sync.reset(&mut reopened, 1, Some(&table)).unwrap();
        assert_eq!(lost, 0);
        assert_eq!(text_of(&reopened, 0), "B:첫 단락");
        let t = table_of(&reopened);
        assert_eq!(t.grid.len(), 3);
        assert!(t.rows.iter().all(|r| r.cells.len() == 3));
        assert_eq!(t.rows[1].cells[0].blocks, vec![para("내 칸")]);
        // 이어 나가는 묶음이 서버 상태(B 쪽)에도 같은 결과를 낸다.
        let ba = a.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 2, base: ba.base, own: false, ops: ba.ops }, &mut b.doc).unwrap();
        assert_eq!(b.doc.body, reopened.body);
    }

    /// 남의 편집이 와도 내 캐럿은 같은 글자 곁에 남는다(앞에 글이 들어오면 밀리고, 칸의 캐럿은 열이 끼어도 같은 칸).
    #[test]
    fn caret_follows_remote_edits_even_inside_cells() {
        let (mut a, mut b) = pair();
        let mut caret = Pos::body(0, 3);
        let mut in_cell = Pos { story: wordcraft_doc::StoryRef::Body, path: wordcraft_doc::Path(vec![1, 1, 1, 0]), off: 3 };
        let (ba, bb) = (a.doc.clone(), b.doc.clone());
        // B: 첫 단락 앞에 글을 쓰고 표 맨 앞에 열을 넣는다.
        type_at(&mut b.doc, 0, 0, "XX");
        insert_col(&mut b.doc, 0, 30.0);
        b.sync.local_edit(&bb, &b.doc).unwrap();
        let _ = ba;
        let eb = b.sync.next_send().unwrap();
        a.sync.receive_with(&Entry { rev: 1, base: eb.base, own: false, ops: eb.ops }, &mut a.doc, &mut [&mut caret, &mut in_cell]).unwrap();
        assert_eq!(caret.off, 5, "앞에 들어온 2바이트만큼 밀린다");
        assert_eq!(in_cell.path.0, vec![1, 1, 2, 0], "열이 끼어도 같은 칸");
        assert_eq!(in_cell.off, 3);
        let Block::Table(t) = &*a.doc.body[1] else { panic!() };
        assert_eq!(t.rows[1].cells.len(), 3);
    }
}
