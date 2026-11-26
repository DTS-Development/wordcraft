//! word 문서 op: 스토리 글(`TextOp`)과 키 맵(`RegOp`)을 한 enum으로 묶고, 문서 모델 `WordDoc`과
//! 엔진 `Document` 사이를 잇는다(차분 뽑기·원격 적용).
//!
//! 키 규약
//! - 글: `body`, `part:<id>` (부분 스토리: 머리글·각주·댓글·글상자…)
//! - 레지스터: `part:<id>` = `{"kind":…,"body":…}`(부분 스토리의 존재와 속성). 없으면 삭제.

use std::sync::Arc;

use craft_collab_ot::core::{Doc, OtError, Transform};
use craft_collab_ot::reg::{RegDoc, RegOp};
use craft_collab_ot::text::{TextDoc, TextOp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wordcraft_doc::{Block, Document, Part};

use crate::story::{apply_to_blocks, blocks_to_delta, delta_to_blocks, StoryError};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WordOp {
    Text(TextOp),
    Reg(RegOp),
}

impl Transform for WordOp {
    fn transform(&self, other: &Self, a_first: bool) -> Vec<Self> {
        match (self, other) {
            (WordOp::Text(a), WordOp::Text(b)) => a.transform(b, a_first).into_iter().map(WordOp::Text).collect(),
            (WordOp::Reg(a), WordOp::Reg(b)) => a.transform(b, a_first).into_iter().map(WordOp::Reg).collect(),
            _ => vec![self.clone()],
        }
    }
}

/// 변환·수렴 시험용 문서 모델(엔진 Document의 평탄 투영).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WordDoc {
    pub text: TextDoc,
    pub reg: RegDoc,
}

impl Doc for WordDoc {
    type Op = WordOp;
    fn apply(&mut self, op: &WordOp) -> Result<(), OtError> {
        match op {
            WordOp::Text(t) => self.text.apply(t),
            WordOp::Reg(r) => self.reg.apply(r),
        }
    }
    fn canon(&self) -> Value {
        serde_json::json!({ "text": self.text.canon(), "reg": self.reg.canon() })
    }
}

fn part_key(id: u32) -> String {
    format!("part:{id}")
}

fn part_meta(p: &Part) -> Value {
    serde_json::json!({ "kind": p.kind, "body": p.body })
}

/// 엔진 문서를 투영한다(저장본을 받아 연 직후의 확정 상태).
pub fn state_of(doc: &Document) -> WordDoc {
    let mut w = WordDoc::default();
    w.text.0.insert("body".into(), blocks_to_delta(&doc.body));
    for (id, p) in &doc.parts {
        w.text.0.insert(part_key(*id), blocks_to_delta(&p.blocks));
        w.reg.0.insert(part_key(*id), part_meta(p));
    }
    w
}

fn same_blocks(a: &[Arc<Block>], b: &[Arc<Block>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(x, y) || x == y)
}

fn text_op(key: String, before: &[Arc<Block>], after: &[Arc<Block>]) -> Option<WordOp> {
    if same_blocks(before, after) {
        return None;
    }
    let delta = blocks_to_delta(before).diff(&blocks_to_delta(after));
    (!delta.is_empty()).then_some(WordOp::Text(TextOp { key, delta }))
}

/// 편집 한 번 전후의 차이를 op 목록으로 뽑는다. 바뀐 게 없으면 빈 목록.
pub fn diff_docs(before: &Document, after: &Document) -> Vec<WordOp> {
    let mut ops = Vec::new();
    ops.extend(text_op("body".into(), &before.body, &after.body));
    // 부분 스토리: 생기면 레지스터 먼저, 사라지면 글 먼저(적용 순서가 안전하도록)
    for (id, p) in &after.parts {
        match before.parts.get(id) {
            None => {
                ops.push(WordOp::Reg(RegOp::set(part_key(*id), part_meta(p))));
                ops.extend(text_op(part_key(*id), &[], &p.blocks));
            }
            Some(b) => {
                if part_meta(b) != part_meta(p) {
                    ops.push(WordOp::Reg(RegOp::set(part_key(*id), part_meta(p))));
                }
                ops.extend(text_op(part_key(*id), &b.blocks, &p.blocks));
            }
        }
    }
    for (id, b) in &before.parts {
        if !after.parts.contains_key(id) {
            ops.extend(text_op(part_key(*id), &b.blocks, &[]));
            ops.push(WordOp::Reg(RegOp::del(part_key(*id))));
        }
    }
    ops
}

/// 원격(또는 확정) op를 엔진 문서에 적용한다. 없어진 부분 스토리에 온 글 op는 무시한다
/// (동시에 지워졌다는 뜻).
pub fn apply_op(doc: &mut Document, op: &WordOp) -> Result<(), StoryError> {
    match op {
        WordOp::Text(t) => {
            if t.key == "body" {
                doc.body = apply_to_blocks(&doc.body, &t.delta)?;
                return Ok(());
            }
            let id = parse_part(&t.key)?;
            if let Some(p) = doc.parts.get_mut(&id) {
                p.blocks = apply_to_blocks(&p.blocks, &t.delta)?;
            }
            Ok(())
        }
        WordOp::Reg(r) => {
            let id = parse_part(&r.key)?;
            match &r.value {
                None => {
                    doc.parts.remove(&id);
                }
                Some(v) => {
                    let kind = serde_json::from_value(v.get("kind").cloned().unwrap_or(Value::Null))
                        .map_err(|e| StoryError::Bad(e.to_string()))?;
                    let body = serde_json::from_value(v.get("body").cloned().unwrap_or(Value::Null))
                        .map_err(|e| StoryError::Bad(e.to_string()))?;
                    let p = doc.parts.entry(id).or_default();
                    p.kind = kind;
                    p.body = body;
                }
            }
            Ok(())
        }
    }
}

fn parse_part(key: &str) -> Result<u32, StoryError> {
    key.strip_prefix("part:")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| StoryError::Bad(format!("모르는 키 {key}")))
}

/// 저장본에서 연 투영과 문서가 맞는지(왕복 검사용).
pub fn matches_state(doc: &Document, w: &WordDoc) -> bool {
    let rebuilt = delta_to_blocks(w.text.0.get("body").unwrap_or(&Default::default()));
    matches!(rebuilt, Ok(b) if b == doc.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wordcraft_doc::props::CharProps;
    use wordcraft_doc::Paragraph;

    fn fixture() -> Document {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../ui-egui/tests/fixtures");
        let bytes = std::fs::read(format!("{dir}/note-jump/note-jump.docx")).unwrap();
        wordcraft_docx::read_with_password(&bytes, None).unwrap()
    }

    fn edit_body(doc: &mut Document, i: usize, text: &str) {
        let mut p = Paragraph::with_text(text, CharProps::default());
        if let Some(Block::Para(old)) = doc.body.get(i).map(|b| &**b) {
            p.props = old.props.clone();
        }
        doc.body[i] = Arc::new(Block::Para(p));
    }

    #[test]
    fn diff_then_apply_reproduces_documents() {
        let a = fixture();
        let mut b = a.clone();
        edit_body(&mut b, 0, "고친 첫 단락 😀");
        b.body.push(Arc::new(Block::Para(Paragraph::with_text("끝에 추가", CharProps::default()))));
        // 부분 스토리 하나는 지우고 하나는 새로 만든다.
        let first = *a.parts.keys().next().unwrap();
        let removed = b.parts.remove(&first).unwrap();
        b.parts.insert(9000, removed);
        let ops = diff_docs(&a, &b);
        assert!(!ops.is_empty());
        let mut c = a.clone();
        for op in &ops {
            apply_op(&mut c, op).unwrap();
        }
        assert_eq!(c.body, b.body);
        assert_eq!(c.parts, b.parts);
        assert!(diff_docs(&b, &b).is_empty());
    }

    #[test]
    fn two_sites_converge_on_different_paragraphs() {
        let base = fixture();
        assert!(base.body.len() >= 2, "시험 문서에 단락이 2개 이상 있어야 한다");
        let (mut a, mut b) = (base.clone(), base.clone());
        edit_body(&mut a, 0, "A가 고침");
        edit_body(&mut b, 1, "B가 고침");
        let (oa, ob) = (diff_docs(&base, &a), diff_docs(&base, &b));
        // 서버 순서: a가 먼저. a쪽은 b의 변환본을, b쪽은 a를 적용한 뒤 b를 변환본으로.
        let (oa2, ob2) = craft_collab_ot::core::transform_seq(&oa, &ob, true);
        for op in &ob2 {
            apply_op(&mut a, op).unwrap();
        }
        for op in &oa2 {
            apply_op(&mut b, op).unwrap();
        }
        assert_eq!(a.body, b.body);
    }

    #[test]
    fn projection_matches_document() {
        let d = fixture();
        assert!(matches_state(&d, &state_of(&d)));
    }

    #[test]
    fn ops_serialize_as_tagged_json() {
        let ops = diff_docs(&Document::default(), &fixture());
        let s = serde_json::to_string(&ops).unwrap();
        let back: Vec<WordOp> = serde_json::from_str(&s).unwrap();
        assert_eq!(ops, back);
    }
}
