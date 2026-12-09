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

/// 서버가 연결마다 준 id 구간 `[from, from + count)`. 복제하면 같은 구간을 함께 쓴다(문서가 새 part·주석 id를
/// 같은 구간에서 뽑게 하려고: `IdSource`).
#[derive(Default, Debug, Clone)]
pub struct IdPool(std::sync::Arc<std::sync::Mutex<PoolInner>>);

#[derive(Default, Debug)]
struct PoolInner {
    ranges: VecDeque<(u64, u64)>,
    /// 구간이 모자라 id를 못 내준 적이 있다(그 편집의 op는 버려야 한다).
    exhausted: bool,
    /// `take`가 빈손으로 돌아간 적이 있다(그 명령을 새 임대가 올 때까지 들고 있어야 한다).
    starved: bool,
    /// 지금까지 받은 가장 큰 임대(미리 요청할 기준: 이것의 1/4 아래로 남으면 새로 요청).
    biggest_lease: u64,
}

impl IdPool {
    fn lock(&self) -> std::sync::MutexGuard<'_, PoolInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn add_lease(&mut self, from: u64, count: u64) {
        if count > 0 {
            let mut p = self.lock();
            p.ranges.push_back((from, from + count));
            p.biggest_lease = p.biggest_lease.max(count);
        }
    }
    pub fn available(&self) -> u64 {
        self.lock().ranges.iter().map(|(a, b)| b - a).sum()
    }
    /// 남은 id가 지금까지 받은 가장 큰 임대의 1/4 아래다: 바닥나기 전에 새 임대를 요청할 때.
    pub fn is_low(&self) -> bool {
        let big = self.lock().biggest_lease;
        self.available() < (big / 4).max(1)
    }
    /// 빈손으로 돌아간 적이 있는지 알려 주고 지운다.
    pub fn take_starved(&self) -> bool {
        std::mem::take(&mut self.lock().starved)
    }
    pub fn clear_starved(&self) {
        self.lock().starved = false;
    }
    /// 다음 id. 모자라면 `None`(`exhausted`는 건드리지 않는다).
    pub fn take(&self) -> Option<u64> {
        let mut p = self.lock();
        while let Some((a, b)) = p.ranges.front_mut() {
            if *a < *b {
                *a += 1;
                return Some(*a - 1);
            }
            p.ranges.pop_front();
        }
        p.starved = true;
        None
    }
    /// 문서가 새 part·목록·주석 id를 이 구간에서 뽑게 하는 원천.
    pub fn source(&self) -> wordcraft_doc::IdSource {
        let pool = self.clone();
        wordcraft_doc::IdSource::new(move || pool.take())
    }
    fn reset_exhausted(&self) {
        self.lock().exhausted = false;
    }
    fn is_exhausted(&self) -> bool {
        self.lock().exhausted
    }
}

impl IdGen for IdPool {
    fn next_id(&mut self) -> u64 {
        match self.take() {
            Some(n) => n,
            None => {
                self.lock().exhausted = true;
                0
            }
        }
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

    /// 이 동기화를 문서에 연결한다: 새 part·목록·주석 id를 빌린 id 구간에서 뽑게 하고, 방금 연 문서의 변경 추적에
    /// 상태가 정한 번호를 적는다(문서를 연 직후 한 번, 또는 다시 연 문서에).
    pub fn attach(&self, doc: &mut Document) {
        doc.id_source = self.ids.source();
        doc.numbering.id_source = doc.id_source.clone();
        let ids = crate::revs::Revs::of_state(&self.local);
        if ids.ids().len() == doc.revisions.len() {
            for (r, id) in doc.revisions.iter_mut().zip(ids.ids()) {
                r.id = *id;
            }
        }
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
    /// [`Self::next_send`]이되 쌓인 편집을 앞에서부터 `max_ops`개, JSON `max_bytes` 안으로만 낸다(서버 한도로 거절되지
    /// 않게). 한도보다 큰 op 하나는 혼자 나간다. 나머지는 다음 묶음으로 남는다.
    pub fn next_send_capped(&mut self, max_ops: usize, max_bytes: usize) -> Option<Batch<WordOp>> {
        let mut n = 0;
        let mut bytes = 0;
        for op in self.client.buffered().iter().take(max_ops.max(1)) {
            bytes += serde_json::to_vec(op).map_or(0, |v| v.len()) + 1;
            if n > 0 && bytes > max_bytes {
                break;
            }
            n += 1;
        }
        self.client.next_send_upto(n)
    }
    pub fn resend(&self) -> Option<Batch<WordOp>> {
        self.client.resend()
    }
    /// 나가 있는 묶음이 거절됐다(`stale`): 그 편집을 쌓인 편집 앞에 되돌려 지금 rev에서 새 묶음으로 다시 낸다.
    /// 편집은 받은 확정 항목마다 이미 지금 rev 위로 옮겨져 있어 상태·문서는 그대로고, 변환 재료(로그)도 남아
    /// 그 뒤 앞선 base로 오는 남의 항목도 받는다. 나가 있던 게 없으면 `false`.
    pub fn requeue(&mut self) -> bool {
        self.client.requeue()
    }
    pub fn local_state(&self) -> &WordDoc {
        &self.local
    }
    pub fn confirmed_state(&self) -> &WordDoc {
        &self.confirmed
    }

    /// 로컬 편집 한 번(엔진 문서 `before` -> `after`)을 op로 뽑아 쌓는다. 바뀐 게 없으면 아무 일도 없다.
    /// 돌려주는 값: 이 편집을 되돌리는 op 열(편집 직후 상태에 적용한다). 실패하면 로컬 상태는 그대로다.
    pub fn local_edit(&mut self, before: &Document, after: &mut Document) -> Result<Vec<WordOp>, SyncError> {
        Ok(self.local_edit_steps(before, &mut [], after)?.pop().unwrap_or_default())
    }

    /// 명령 하나가 되돌리기 단계를 여럿 쌓았을 때(친 글 뒤 자동 고침 등): `before` -> `mids`의 각 문서 -> `after`를
    /// 구간마다 op로 뽑아 한꺼번에 쌓는다. `mids`는 뒤 단계들이 되돌릴 때 돌아갈 문서(그 단계의 스냅숏)다.
    /// 돌려주는 값: 구간마다 그 구간을 되돌리는 op 열(`mids.len() + 1`개, 각 구간 직후 상태에 적용한다).
    /// 하나라도 실패하면 로컬 상태는 그대로고 아무것도 쌓지 않는다.
    pub fn local_edit_steps(&mut self, before: &Document, mids: &mut [Document], after: &mut Document) -> Result<Vec<Vec<WordOp>>, SyncError> {
        self.ids.reset_exhausted();
        // 새로 생긴 변경 추적은 이 연결이 빌린 id 구간에서 번호를 받는다(문서에 적어 두어 다음 편집이 같은 번호를 쓴다).
        for r in after.revisions.iter_mut().filter(|r| r.id == 0) {
            r.id = self.ids.take().ok_or(SyncError::IdsExhausted)?;
        }
        // 중간 문서의 새 변경 추적은 끝 문서의 같은 변경(종류·글쓴이·날짜)의 번호를 쓴다. 다음 구간이 번호 바뀜을 차이로 보지 않게.
        for m in mids.iter_mut() {
            let ids = crate::ops::revision_ids(after, m, &mut self.ids);
            for (r, id) in m.revisions.iter_mut().zip(ids) {
                r.id = id;
            }
        }
        if self.ids.is_exhausted() {
            return Err(SyncError::IdsExhausted);
        }
        let mut all = Vec::new();
        let mut steps = Vec::with_capacity(mids.len() + 1);
        // 지금까지 적용한 op를 모두 되돌리는 열(최신 것부터). 실패하면 이걸로 로컬 상태를 되돌린다.
        let mut undo: Vec<WordOp> = Vec::new();
        let mut from: &Document = before;
        for to in mids.iter().chain(std::iter::once(&*after)) {
            match self.take_segment(from, to, &mut undo) {
                Ok((ops, inverse)) => {
                    all.extend(ops);
                    steps.push(inverse);
                }
                Err(e) => {
                    for op in &undo {
                        let _ = self.local.apply(op);
                    }
                    return Err(e);
                }
            }
            from = to;
        }
        self.client.local_edit(all);
        Ok(steps)
    }

    /// 한 구간(`from` -> `to`)을 op로 뽑아 로컬 상태에 적용한다. 적용한 op의 되돌림은 `undo` 앞에도 붙인다
    /// (실패해도 그때까지 적용한 것은 `undo`에 있다).
    fn take_segment(&mut self, from: &Document, to: &Document, undo: &mut Vec<WordOp>) -> Result<(Vec<WordOp>, Vec<WordOp>), SyncError> {
        let ops = diff_docs(&self.local, from, to, &mut self.ids).map_err(SyncError::Diverged)?;
        if self.ids.is_exhausted() {
            return Err(SyncError::IdsExhausted);
        }
        let mut inverse = Vec::new();
        for op in &ops {
            let inv = op.invert(&self.local);
            self.local.apply(op).map_err(|e| SyncError::Diverged(e.to_string()))?;
            undo.splice(0..0, inv.iter().cloned());
            inverse.splice(0..0, inv);
        }
        Ok((ops, inverse))
    }

    /// 되돌리기·다시 하기: 이미 op 모양인 편집을 로컬 상태와 문서에 적용하고 보낼 묶음에 쌓는다.
    /// 돌려주는 값: 이 편집을 되돌리는 op 열(다시 하기 쪽으로 쌓는다).
    pub fn apply_local(&mut self, ops: &[WordOp], doc: &mut Document) -> Result<Vec<WordOp>, SyncError> {
        let mut inverse = Vec::new();
        let mut local = self.local.clone();
        let ids = &self.ids;
        let mut ops = crate::sections::fresh_comment_parts(&self.local, ops.to_vec(), &mut || ids.take()).ok_or(SyncError::IdsExhausted)?;
        for op in &ops {
            inverse.splice(0..0, op.invert(&local));
            local.apply(op).map_err(|e| SyncError::Diverged(e.to_string()))?;
        }
        // 지운 주석이 돌아오면서 다시 보이는 답글은 그 답글을 모르는 참가자(저장본으로 연 사람)도 받도록 함께 보낸다.
        // 답글은 부모 주석 레지스터가 다시 생길 때만 다시 보이므로, 주석을 쓰는 op가 없으면 볼 것이 없다.
        let revives = ops.iter().any(|op| matches!(op, WordOp::Reg(r) if r.key.starts_with("cm:") && r.value.is_some()));
        let carried = if revives {
            crate::sections::revived_replies(&self.local, &local, &mut || ids.take()).ok_or(SyncError::IdsExhausted)?
        } else {
            Vec::new()
        };
        for op in &carried {
            inverse.splice(0..0, op.invert(&local));
            local.apply(op).map_err(|e| SyncError::Diverged(e.to_string()))?;
        }
        ops.extend(carried);
        sync_document(&local, doc).map_err(|e| SyncError::Diverged(e.to_string()))?;
        self.local = local;
        self.client.local_edit(ops);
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
        self.reset_with(new_doc, rev, table, None).map(|(lost, _)| lost)
    }

    /// [`Self::reset`]에 저장본 meta의 `hidden`(보이지 않는 state, [`crate::hidden`])을 함께 덮는다. 미확정 편집은
    /// 덮은 뒤에 다시 얹는다. 둘째 값: `hidden`을 덮지 못했으면 그 까닭(그때는 `hidden` 없이 이어 간다).
    pub fn reset_with(&mut self, new_doc: &mut Document, rev: u64, table: Option<&[u64]>, hidden: Option<&serde_json::Value>) -> Result<(usize, Option<String>), SyncError> {
        let old_confirmed = std::mem::take(&mut self.confirmed);
        let pending = self.client.reset(rev);
        // id 표가 있으면 새 문서의 표·행·열이 지금 쓰는 id를 그대로 갖는다: 모든 미확정 편집을 다시 얹을 수 있다.
        let mut st = match table {
            Some(t) => state_with_ids(new_doc, t),
            None => state_of(new_doc),
        }
        .map_err(SyncError::Diverged)?;
        // 저장본이 담지 못한 state(patch)를 먼저 덮고 새 문서도 그 state로 맞춘다. 미확정 편집은 덮은 뒤의 문서를
        // 기준으로 변환해야 제자리에 들어간다(저장본만 기준으로 하면, 파일이 뺐다가 patch가 되살린 글에 대한 내
        // 편집이 그 사이에서 사라지거나 어긋난다).
        let refused = match hidden.map(|h| lay_hidden(&st, h, new_doc)) {
            Some(Ok((next, _, projected))) => {
                st = next;
                *new_doc = projected;
                None
            }
            Some(Err(e)) => Some(e),
            None => None,
        };
        let mut old_doc = Document::default();
        sync_document(&old_confirmed, &mut old_doc).map_err(|e| SyncError::Diverged(e.to_string()))?;
        let theirs = diff_docs(&old_confirmed, &old_doc, new_doc, &mut crate::state::Counter(1 << 45)).map_err(SyncError::Diverged)?;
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
        Ok((lost, refused))
    }

    /// 방금 연(미확정 편집이 없는) 동기화에 저장본 meta의 `hidden`을 덮고([`crate::hidden::overlay`]) `doc`을 덮은
    /// state에 맞춘다. 덮지 못하면 state도 `doc`도 그대로다.
    pub fn add_hidden(&mut self, doc: &mut Document, hidden: &serde_json::Value) -> Result<usize, String> {
        if self.has_pending() {
            return Err("미확정 편집이 있다".into());
        }
        let (st, n, next) = lay_hidden(&self.confirmed, hidden, doc)?;
        *doc = next;
        self.confirmed = st.clone();
        self.local = st;
        Ok(n)
    }
}

/// `st` 사본에 `hidden`을 덮고, 덮은 state가 문서로 만들어지는지 `doc` 사본에 투영해 본다(투영은 대상 문서의 값도
/// 읽으니 실제 문서에). 덮은 state, 덮은 키 수, 투영한 문서를 돌려준다. 안 되면 까닭만 돌려준다.
fn lay_hidden(st: &WordDoc, hidden: &serde_json::Value, doc: &Document) -> Result<(WordDoc, usize, Document), String> {
    let mut next = st.clone();
    let n = crate::hidden::overlay(&mut next, hidden)?;
    let mut projected = doc.clone();
    sync_document(&next, &mut projected).map_err(|e| format!("hidden을 덮은 state가 문서가 되지 않는다: {e}"))?;
    Ok((next, n, projected))
}

/// 내 되돌리기(또는 다시 하기) 목록을 남의 변경에 맞춘다. `stack`은 오래된 것부터 최신까지 각 단계의 되돌림 op이고,
/// 최신 단계는 현재 상태에, 그 아래 단계는 윗 단계를 되돌린 뒤의 상태에 적용되는 모양이다.
/// 남의 op(`remote`, 현재 상태에 적용되는 모양)를 최신 단계부터 차례로 통과시킨다.
pub fn rebase_stack<'a>(stack: impl DoubleEndedIterator<Item = &'a mut Vec<WordOp>>, remote: &[WordOp]) {
    let mut r = remote.to_vec();
    for inv in stack.rev() {
        r = rebase_step(inv, &r);
    }
}

/// One step of [`rebase_stack`] (from the top of the stack down): `inv` moves over `r`, the remote
/// ops as they apply to the document this step's inverse starts from. Returns them as they apply
/// to the document it ends at, the one the step began on (for the next step down).
pub fn rebase_step(inv: &mut Vec<WordOp>, r: &[WordOp]) -> Vec<WordOp> {
    let (inv2, r2) = transform_seq(inv, r, false);
    *inv = inv2;
    r2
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

    /// 본문 단락들에서 변경 추적 `idx`를 가리키는 표지를 뗀다.
    fn clear_marks(blocks: &mut [Arc<Block>], idx: u32) {
        for b in blocks.iter_mut() {
            if let Block::Para(p) = Arc::make_mut(b) {
                for r in p.runs.iter_mut() {
                    if r.props.ins == Some(idx) {
                        r.props.ins = None;
                    }
                    if r.props.del == Some(idx) {
                        r.props.del = None;
                    }
                }
            }
        }
    }

    /// 문서를 무작위로 한 번 고친다(본문 글·표 칸 글·행 삽입/삭제·단락 추가/삭제).
    fn random_edit(r: &mut Rng, doc: &mut Document) {
        match r.below(22) {
            20 => {
                // 새 주석: 주석 본문 part와 주석 id를 모두 이 연결이 빌린 id에서 받는다(동시에 만들어도 안 겹친다).
                let part = doc.add_part(wordcraft_doc::PartKind::Comment, vec![para("주석")]);
                let id = doc.id_source.pick(doc.comments.keys().next_back().copied(), doc.comments.keys().copied(), 0).unwrap();
                doc.comments.insert(id, wordcraft_doc::Comment { author: format!("저자{}", r.below(3)), part, ..Default::default() });
            }
            21 => {
                // 마지막 주석(과 본문 part)을 지운다.
                if let Some((&id, c)) = doc.comments.iter().next_back() {
                    let part = c.part;
                    doc.comments.remove(&id);
                    doc.parts.remove(&part);
                }
            }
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
                    // 마지막 변경 추적을 지운다: 글이 그것을 가리키던 표지도 뗀다.
                    if let Some(last) = doc.revisions.len().checked_sub(1) {
                        doc.revisions.pop();
                        clear_marks(&mut doc.body, last as u32);
                    }
                } else {
                    // 새 추적 삽입: 본문 어느 단락의 첫 구간이 그것을 가리킨다.
                    doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Insert, "x", format!("d{}", r.below(3))));
                    let idx = (doc.revisions.len() - 1) as u32;
                    let paras: Vec<usize> = (0..doc.body.len()).filter(|i| matches!(&*doc.body[*i], Block::Para(_))).collect();
                    if !paras.is_empty() {
                        let i = paras[r.below(paras.len())];
                        if let Block::Para(p) = Arc::make_mut(&mut doc.body[i])
                            && let Some(run) = p.runs.first_mut()
                        {
                            run.props.ins = Some(idx);
                        }
                    }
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
                let mut doc = init.clone();
                sync.attach(&mut doc);
                Site { sync, doc }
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
                    let site = &mut ss[c];
                    site.sync.local_edit(&before, &mut site.doc).unwrap();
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
            // 변경 추적 표지는 위치라서 편집기마다 다를 수 있다: 번호로 바꿔 견준다.
            let by_ids = |d: &Document| crate::story::blocks_to_delta(&d.body, &mut |k, _| k as u64, &crate::revs::Revs::of_doc(d));
            assert_eq!(by_ids(&s.doc), by_ids(&ss[0].doc), "seed {seed} site {i} 본문이 다름");
            assert_rect(&s.doc, &format!("seed {seed} site {i}"));
            // 상태를 투영하면 문서와 같다(불변식).
            let mut proj = s.doc.clone();
            sync_document(s.sync.local_state(), &mut proj).unwrap();
            assert_eq!(proj.body, s.doc.body, "seed {seed} site {i} 투영 != 문서");
            assert_eq!(proj.parts, s.doc.parts, "seed {seed} site {i} part 투영");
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
            let by_rid = |d: &Document| {
                let mut v = d.revisions.clone();
                v.sort_by_key(|r| r.id);
                v
            };
            assert_eq!(by_rid(&s.doc), by_rid(&ss[0].doc), "seed {seed} site {i} 변경 추적이 다름");
            assert!(s.doc.revisions.iter().all(|r| r.id != 0), "seed {seed} site {i} 번호 없는 변경 추적");
            assert_eq!(s.doc.parts.keys().collect::<Vec<_>>(), ss[0].doc.parts.keys().collect::<Vec<_>>(), "seed {seed} site {i} part가 다름");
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
            let mut doc = init.clone();
            sync.attach(&mut doc);
            Site { sync, doc }
        };
        (mk(1), mk(2))
    }

    #[test]
    fn concurrent_column_inserts_at_the_same_place_make_two_columns() {
        let (mut a, mut b) = pair();
        let (ba, bb) = (a.doc.clone(), b.doc.clone());
        insert_col(&mut a.doc, 1, 40.0);
        insert_col(&mut b.doc, 1, 60.0);
        a.sync.local_edit(&ba, &mut a.doc).unwrap();
        b.sync.local_edit(&bb, &mut b.doc).unwrap();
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
        a.sync.local_edit(&ba, &mut a.doc).unwrap();
        b.sync.local_edit(&bb, &mut b.doc).unwrap();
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
        a.sync.local_edit(&ba, &mut a.doc).unwrap();
        b.sync.local_edit(&bb, &mut b.doc).unwrap();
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
        ua.steps.push(a.sync.local_edit(&before, &mut a.doc).unwrap());
        let before = b.doc.clone();
        let end = text_of(&b.doc, 2).len();
        type_at(&mut b.doc, 2, end, ":B");
        b.sync.local_edit(&before, &mut b.doc).unwrap();
        // B가 같은 단락 앞에도 쓴다(A의 되돌림 자리가 밀려야 한다).
        let before = b.doc.clone();
        type_at(&mut b.doc, 0, 0, "b>");
        b.sync.local_edit(&before, &mut b.doc).unwrap();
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

    fn set_text(d: &mut Document, para_i: usize, s: &str) {
        let Block::Para(p) = &*d.body[para_i] else { panic!() };
        let mut p = p.clone();
        p.delete(0, p.text.len()).unwrap();
        p.insert_text(0, s, &CharProps::default()).unwrap();
        d.body[para_i] = Arc::new(Block::Para(p));
    }

    /// 한 명령이 되돌리기 단계 둘을 쌓았다(친 글 뒤 자동 고침): 단계마다 제 되돌림 op를 받는다.
    #[test]
    fn one_command_with_two_undo_steps_gets_an_inverse_for_each() {
        let (mut a, mut b) = pair();
        let before = a.doc.clone();
        type_at(&mut a.doc, 0, 0, "teh ");
        let mid = a.doc.clone();
        set_text(&mut a.doc, 0, "the 첫 단락");
        let mut mids = [mid];
        let invs = a.sync.local_edit_steps(&before, &mut mids, &mut a.doc).unwrap();
        assert_eq!(invs.len(), 2);
        // 나중 단계(자동 고침)만 되돌리면 친 글이 남고, 앞 단계까지 되돌리면 치기 전으로 간다.
        a.sync.apply_local(&invs[1], &mut a.doc).unwrap();
        assert_eq!(text_of(&a.doc, 0), "teh 첫 단락");
        a.sync.apply_local(&invs[0], &mut a.doc).unwrap();
        assert_eq!(text_of(&a.doc, 0), "첫 단락");
        let sent = a.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 1, base: sent.base, own: false, ops: sent.ops }, &mut b.doc).unwrap();
        assert_eq!(a.doc.body, b.doc.body);
    }

    /// 중간 문서에 새로 생긴 변경 추적은 끝 문서의 같은 변경과 같은 번호를 받는다(다음 단계가 번호 바뀜을 차이로 보지 않는다).
    #[test]
    fn a_tracked_change_keeps_its_number_across_the_steps_of_one_command() {
        let (mut a, _) = pair();
        let before = a.doc.clone();
        type_at(&mut a.doc, 0, 0, "x");
        a.doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Insert, "A", "d1"));
        let mid = a.doc.clone();
        type_at(&mut a.doc, 0, 1, "y");
        let mut mids = [mid];
        let invs = a.sync.local_edit_steps(&before, &mut mids, &mut a.doc).unwrap();
        assert_ne!(a.doc.revisions[0].id, 0);
        assert_eq!(mids[0].revisions[0].id, a.doc.revisions[0].id);
        assert!(!invs[1].iter().any(|op| matches!(op, WordOp::Reg(r) if r.key.starts_with("rv:"))), "두 번째 단계는 변경 추적을 건드리지 않는다: {:?}", invs[1]);
    }

    /// 구간 하나가 중간에 실패한 편집은 앞 구간에서 적용한 op까지 로컬 상태에서 되돌리고 보낼 묶음에도 쌓지 않는다.
    #[test]
    fn an_edit_that_fails_halfway_leaves_the_state_as_it_was() {
        let (mut a, _) = pair();
        let before = a.doc.clone();
        type_at(&mut a.doc, 0, 0, "앞");
        let mid = a.doc.clone();
        // 다음 구간은 표 첫 칸의 글을 고친다.
        let Block::Table(t) = Arc::make_mut(&mut a.doc.body[1]) else { panic!() };
        let Block::Para(p) = Arc::make_mut(&mut t.rows[0].cells[0].blocks[0]) else { panic!() };
        p.insert_text(0, ">", &CharProps::default()).unwrap();
        // 상태의 행 목록을 하나 줄여 표가 상태와 어긋나게 한다: 본문 글 구간은 맞고 칸 구간에서 실패한다.
        let rows = a.sync.local.seqs.keys().find(|k| k.starts_with("rows:")).cloned().unwrap();
        a.sync.local.seqs.get_mut(&rows).unwrap().0.pop();
        let broken = a.sync.local.clone();
        let r = a.sync.local_edit_steps(&before, &mut [mid], &mut a.doc);
        assert!(matches!(r, Err(SyncError::Diverged(_))), "{r:?}");
        assert_eq!(a.sync.local, broken, "앞 구간에서 적용한 본문 op도 되돌려진다");
        assert!(!a.sync.has_pending(), "보낼 묶음에 쌓이지 않는다");
    }

    /// 쌓인 편집은 op 수·JSON 크기 한도 안에서 앞에서부터 잘라 낸다. 한도보다 큰 op 하나는 혼자 나간다.
    #[test]
    fn bundles_are_cut_to_the_op_and_byte_limits() {
        let (mut a, mut b) = pair();
        for i in 0..5 {
            let before = a.doc.clone();
            type_at(&mut a.doc, 0, 0, &"x".repeat(1 + i * 100));
            a.sync.local_edit(&before, &mut a.doc).unwrap();
        }
        let mut rev = 0;
        let mut sizes = vec![];
        while let Some(x) = a.sync.next_send_capped(2, 250) {
            sizes.push(x.ops.len());
            rev += 1;
            let e = Entry { rev, base: x.base, own: false, ops: x.ops };
            a.sync.receive(&Entry { own: true, ..e.clone() }, &mut a.doc).unwrap();
            b.sync.receive(&e, &mut b.doc).unwrap();
        }
        // 1·101자 op는 함께(두 개 한도), 201·301·401자는 250바이트를 넘어 하나씩.
        assert_eq!(sizes, vec![2, 1, 1, 1]);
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
        a.sync.local_edit(&before, &mut a.doc).unwrap();
        // B의 글이 확정되어 저장본(rev 1)에 들어갔다.
        let before = b.doc.clone();
        type_at(&mut b.doc, 0, 0, "B:");
        b.sync.local_edit(&before, &mut b.doc).unwrap();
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

    /// 변경 추적은 번호(서버가 빌려 준 id)로 이어진다: 저장본을 다시 열어도(번호는 저장되지 않는다) 내 미확정 추적
    /// 변경이 남의 확정된 추적 변경과 섞이지 않고 각자 제 글을 가리킨다.
    #[test]
    fn reset_keeps_tracked_changes_apart() {
        fn tag(d: &mut Document, para_at: usize, rev: u32, del: bool) {
            if let Block::Para(p) = Arc::make_mut(&mut d.body[para_at])
                && let Some(run) = p.runs.first_mut()
            {
                if del {
                    run.props.del = Some(rev);
                } else {
                    run.props.ins = Some(rev);
                }
            }
        }
        let (mut a, mut b) = pair();
        let before = b.doc.clone();
        b.doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Insert, "B", "d1"));
        tag(&mut b.doc, 0, 0, false);
        b.sync.local_edit(&before, &mut b.doc).unwrap();
        let bb = b.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 1, base: bb.base, own: true, ops: bb.ops }, &mut b.doc).unwrap();
        // A는 같은 때 자기 추적 삭제를 만들었다(아직 서버에 없음).
        let before = a.doc.clone();
        a.doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Delete, "A", "d2"));
        tag(&mut a.doc, 2, 0, true);
        a.sync.local_edit(&before, &mut a.doc).unwrap();
        assert!(a.doc.revisions[0].id != 0 && a.doc.revisions[0].id != b.doc.revisions[0].id, "각자 빌린 구간에서 번호를 받는다");
        let mut snap = start_doc();
        sync_document(b.sync.confirmed_state(), &mut snap).unwrap();
        let table = crate::ops::id_table(b.sync.confirmed_state(), &snap).unwrap();
        let mut reopened = snap.clone();
        reopened.revisions.iter_mut().for_each(|r| r.id = 0);
        let lost = a.sync.reset(&mut reopened, 1, Some(&table)).unwrap();
        assert_eq!(lost, 0);
        let author = |d: &Document, para_at: usize, del: bool| {
            let Block::Para(p) = &*d.body[para_at] else { panic!() };
            let r = p.runs[0].props.clone();
            d.revisions[(if del { r.del } else { r.ins }).expect("표지가 남아 있다") as usize].author.clone()
        };
        assert_eq!(reopened.revisions.len(), 2);
        assert_eq!(author(&reopened, 0, false), "B");
        assert_eq!(author(&reopened, 2, true), "A");
        // 이어 나가는 묶음이 B 쪽에도 같은 모양으로 닿는다.
        let ba = a.sync.next_send().unwrap();
        b.sync.receive(&Entry { rev: 2, base: ba.base, own: false, ops: ba.ops }, &mut b.doc).unwrap();
        assert_eq!(b.doc.revisions.len(), 2);
        assert_eq!(author(&b.doc, 2, true), "A");
        assert_eq!(author(&b.doc, 0, false), "B");
    }

    /// 두 사람이 동시에 새 추적 변경과 주석을 만들어도 저장한 docx의 `w:id`가 문서 안에서 겹치지 않는다.
    #[test]
    fn docx_ids_stay_unique_after_concurrent_tracked_changes() {
        use std::io::Read;
        let (mut a, mut b) = pair();
        for (site, who, para_at) in [(&mut a, "A", 0usize), (&mut b, "B", 2usize)] {
            let before = site.doc.clone();
            site.doc.revisions.push(wordcraft_doc::Revision::new(wordcraft_doc::RevisionKind::Insert, who, "2026-01-01T00:00:00Z"));
            if let Block::Para(p) = Arc::make_mut(&mut site.doc.body[para_at])
                && let Some(run) = p.runs.first_mut()
            {
                run.props.ins = Some((site.doc.revisions.len() - 1) as u32);
            }
            let part = site.doc.add_part(wordcraft_doc::PartKind::Comment, vec![para("주석")]);
            let id = site.doc.id_source.pick(site.doc.comments.keys().next_back().copied(), site.doc.comments.keys().copied(), 0).unwrap();
            site.doc.comments.insert(id, wordcraft_doc::Comment { author: who.into(), part, ..Default::default() });
            site.sync.local_edit(&before, &mut site.doc).unwrap();
        }
        let (ea, eb) = (a.sync.next_send().unwrap(), b.sync.next_send().unwrap());
        a.sync.receive(&Entry { rev: 1, base: ea.base, own: true, ops: ea.ops.clone() }, &mut a.doc).unwrap();
        b.sync.receive(&Entry { rev: 1, base: ea.base, own: false, ops: ea.ops }, &mut b.doc).unwrap();
        a.sync.receive(&Entry { rev: 2, base: eb.base, own: false, ops: eb.ops.clone() }, &mut a.doc).unwrap();
        b.sync.receive(&Entry { rev: 2, base: eb.base, own: true, ops: eb.ops }, &mut b.doc).unwrap();
        for site in [&a, &b] {
            assert_eq!(site.doc.revisions.len(), 2);
            assert_eq!(site.doc.comments.len(), 2, "동시에 만든 주석이 둘 다 남는다");
            let bytes = wordcraft_docx::write(&site.doc).unwrap();
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
            let mut xml = String::new();
            zip.by_name("word/document.xml").unwrap().read_to_string(&mut xml).unwrap();
            // 변경 추적·책갈피·주석 범위가 쓰는 w:id를 모두 모은다.
            let mut ids = Vec::new();
            for tag in ["<w:ins ", "<w:del ", "<w:moveFrom ", "<w:moveTo ", "<w:bookmarkStart ", "<w:commentRangeStart "] {
                for piece in xml.split(tag).skip(1) {
                    let head = &piece[..piece.find('>').unwrap_or(piece.len())];
                    if let Some(i) = head.find("w:id=\"") {
                        let v = &head[i + 6..];
                        ids.push((tag.trim(), v[..v.find('"').unwrap_or(v.len())].to_string()));
                    }
                }
            }
            assert!(ids.iter().filter(|(t, _)| *t == "<w:ins").count() >= 2, "추적 삽입이 둘 다 저장된다: {ids:?}");
            let mut seen = std::collections::BTreeSet::new();
            for (tag, id) in &ids {
                if tag.starts_with("<w:ins") || tag.starts_with("<w:del") || tag.starts_with("<w:move") {
                    assert!(seen.insert(id.clone()), "w:id {id}가 겹친다: {ids:?}");
                }
            }
        }
    }

    /// 빌린 id가 바닥난 두 편집기가 동시에 part·주석을 만들려 해도 겹치는 id를 만들지 않는다(만들 수 없을 뿐).
    /// 새 임대가 오면 다시 만들 수 있고, 두 사람의 id는 겹치지 않는다.
    #[test]
    fn exhausted_leases_never_make_colliding_ids() {
        let (mut a, mut b) = pair();
        // 둘 다 임대를 다 썼다.
        while a.sync.ids.take().is_some() {}
        while b.sync.ids.take().is_some() {}
        for s in [&mut a, &mut b] {
            assert!(s.doc.try_add_part(wordcraft_doc::PartKind::Comment, vec![para("x")]).is_err());
            assert!(s.doc.id_source.pick(None, std::iter::empty(), 0).is_none());
        }
        // 서버가 서로 다른 구간을 새로 준다(u32 안).
        a.sync.ids.add_lease(10, 5);
        b.sync.ids.add_lease(15, 5);
        let ia = a.doc.try_add_part(wordcraft_doc::PartKind::Comment, vec![para("a")]).unwrap();
        let ib = b.doc.try_add_part(wordcraft_doc::PartKind::Comment, vec![para("b")]).unwrap();
        assert_ne!(ia, ib);
        // u32에 안 들어가는 구간은 건너뛰고, 쓸 수 있는 것이 없으면 None이다.
        a.sync.ids.add_lease(u64::from(u32::MAX) + 1, 3);
        let mut got = Vec::new();
        while let Some(i) = a.doc.id_source.pick(None, std::iter::empty(), 0) {
            got.push(i);
        }
        assert_eq!(got.len(), 4, "남은 임대 4개만 나오고 폴백은 없다: {got:?}");
    }

    /// 미확정 편집이 있는 채로 저장한 확정본(rev)으로 늦게 들어온 사람은, 그 뒤 확정된 내 편집을 한 번만 받는다.
    #[test]
    fn a_late_joiner_does_not_get_my_unconfirmed_edit_twice() {
        let (mut a, _b) = pair();
        // 보냈지만 아직 확정 안 된 편집 + 아직 안 보낸 편집.
        let before = a.doc.clone();
        type_at(&mut a.doc, 0, 0, "보냄:");
        a.sync.local_edit(&before, &mut a.doc).unwrap();
        let sent = a.sync.next_send().unwrap();
        let before = a.doc.clone();
        type_at(&mut a.doc, 2, 0, "안보냄:");
        a.sync.local_edit(&before, &mut a.doc).unwrap();
        // 저장본: 확정 상태에서 만든다(호스트가 하는 그대로).
        let mut snap = a.doc.clone();
        sync_document(a.sync.confirmed_state(), &mut snap).unwrap();
        assert!(!text_of(&snap, 0).contains("보냄"), "저장본에 미확정 편집이 없다");
        let table = crate::ops::id_table(a.sync.confirmed_state(), &snap).unwrap();
        let rev = a.sync.rev();
        // 늦게 들어온 사람.
        let mut c = WordSync::open_with_ids(&snap, rev, 0, &table).unwrap();
        c.ids.add_lease(3_000_000, 1_000_000);
        let mut c_site = Site { sync: c, doc: snap.clone() };
        c_site.sync.attach(&mut c_site.doc);
        // 서버가 보낸 편집을 확정하고 나머지도 보낸다.
        a.sync.receive(&Entry { rev: rev + 1, base: sent.base, own: true, ops: sent.ops.clone() }, &mut a.doc).unwrap();
        c_site.sync.receive(&Entry { rev: rev + 1, base: sent.base, own: false, ops: sent.ops }, &mut c_site.doc).unwrap();
        let rest = a.sync.next_send().unwrap();
        a.sync.receive(&Entry { rev: rev + 2, base: rest.base, own: true, ops: rest.ops.clone() }, &mut a.doc).unwrap();
        c_site.sync.receive(&Entry { rev: rev + 2, base: rest.base, own: false, ops: rest.ops }, &mut c_site.doc).unwrap();
        assert_eq!(text_of(&c_site.doc, 0), text_of(&a.doc, 0));
        assert_eq!(c_site.doc.body, a.doc.body, "같은 문서: 한 번씩만 들어갔다");
        assert_eq!(text_of(&a.doc, 0).matches("보냄:").count(), 1);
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
        b.sync.local_edit(&bb, &mut b.doc).unwrap();
        let _ = ba;
        let eb = b.sync.next_send().unwrap();
        a.sync.receive_with(&Entry { rev: 1, base: eb.base, own: false, ops: eb.ops }, &mut a.doc, &mut [&mut caret, &mut in_cell]).unwrap();
        assert_eq!(caret.off, 5, "앞에 들어온 2바이트만큼 밀린다");
        assert_eq!(in_cell.path.0, vec![1, 1, 2, 0], "열이 끼어도 같은 칸");
        assert_eq!(in_cell.off, 3);
        let Block::Table(t) = &*a.doc.body[1] else { panic!() };
        assert_eq!(t.rows[1].cells.len(), 3);
    }

    /// 큰 문서(약 300쪽)에서 원격 변경 한 번을 받는 데 걸리는 시간(`cargo test -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn remote_change_time_on_a_big_document() {
        let init = Document {
            body: (0..12_000).map(|i| para(&format!("문단 {i} 번째 줄입니다. 가나다라마바사 아자차카타파하 The quick brown fox jumps over the lazy dog."))).collect(),
            ..Default::default()
        };
        let mk = |i: u64| {
            let mut sync = WordSync::open(&init, 0, 0).unwrap();
            sync.ids.add_lease(i * 1_000_000, 1_000_000);
            let mut doc = init.clone();
            sync.attach(&mut doc);
            Site { sync, doc }
        };
        let (mut a, mut b) = (mk(1), mk(2));
        let mut caret = Pos::body(9_000, 5);
        let (mut best, mut best_full) = (std::time::Duration::MAX, std::time::Duration::MAX);
        let n = 30;
        for k in 0..n {
            let before = b.doc.clone();
            type_at(&mut b.doc, 100 + k, 0, "x");
            b.sync.local_edit(&before, &mut b.doc).unwrap();
            let eb = b.sync.next_send().unwrap();
            b.sync.receive(&Entry { rev: k as u64 + 1, base: eb.base, own: true, ops: eb.ops.clone() }, &mut b.doc).unwrap();
            let t = std::time::Instant::now();
            a.sync.receive_with(&Entry { rev: k as u64 + 1, base: eb.base, own: false, ops: eb.ops }, &mut a.doc, &mut [&mut caret]).unwrap();
            best = best.min(t.elapsed());
            // 바꾸기 전 방식(문서 전체 다시 투영)의 비용.
            let mut whole = a.doc.clone();
            let t = std::time::Instant::now();
            sync_document(a.sync.local_state(), &mut whole).unwrap();
            best_full = best_full.min(t.elapsed());
        }
        eprintln!("원격 변경 1회(최소) 증분 {best:?} / 전체 투영만 {best_full:?} (문단 12000개)");
        assert_eq!(a.doc.body, b.doc.body);
    }
}
