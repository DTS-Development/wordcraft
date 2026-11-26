//! 동시 편집 상태 모델: 스토리 글(`TextDoc`) + 레지스터(`RegDoc`) + 목록(`SeqDoc`).
//!
//! 키 규약
//! - 글: `body`, `part:<id>`(부분 스토리), `cell:<칸 id>`(표 칸).
//! - 레지스터: `part:<id>`(부분 스토리의 종류·속성, 없으면 없는 스토리),
//!   `t:<표 id>:<이름>`·`r:<행 id>:<이름>`·`c:<칸 id>:<이름>`(속성 하나당 키 하나 = 속성 단위 LWW,
//!   이름은 JSON 속성 이름, `$ctl`은 콘텐츠 컨트롤 묶음, `$gl`·`$w`는 들쭉날쭉한 표의 그리드 길이·행 덮는 열 수)
//!   열 너비는 `gw:<열 id>`, 칸은 `c:<행 id>.<열 id>:<이름>`.
//! - 목록: `rows:<표 id>`(행 id 순서), `cols:<표 id>`(열 id 순서). 칸은 (행 id, 열 id)로 잡으니 표는 항상 직사각형이고
//!   동시에 열·행을 넣고 지워도 모든 행의 칸 수와 열 너비가 맞는다. 칸 글은 `cell:<행 id>.<열 id>`.

use craft_collab_ot::core::{Doc, Invert, OtError, Transform};
use craft_collab_ot::reg::{RegDoc, RegOp};
use craft_collab_ot::seq::{SeqDoc, SeqOp};
use craft_collab_ot::text::{Delta, TextDoc, TextOp};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// 목록 op와 어느 목록인지(key).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename = "seq")]
pub struct KeyedSeq {
    pub key: String,
    pub op: SeqOp,
}

/// wire는 각 op가 가진 `"t"`(`text`·`reg`·`seq`)로 갈린다.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WordOp {
    Text(TextOp),
    Reg(RegOp),
    Seq(KeyedSeq),
}

impl<'de> Deserialize<'de> for WordOp {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let v = Value::deserialize(d)?;
        fn from<T: serde::de::DeserializeOwned, E: serde::de::Error>(v: Value) -> Result<T, E> {
            serde_json::from_value(v).map_err(E::custom)
        }
        match v.get("t").and_then(Value::as_str) {
            Some("text") => Ok(WordOp::Text(from(v)?)),
            Some("reg") => Ok(WordOp::Reg(from(v)?)),
            Some("seq") => Ok(WordOp::Seq(from(v)?)),
            _ => Err(D::Error::custom("모르는 op 종류")),
        }
    }
}

impl Transform for WordOp {
    fn transform(&self, other: &Self, a_first: bool) -> Vec<Self> {
        match (self, other) {
            (WordOp::Text(a), WordOp::Text(b)) => a.transform(b, a_first).into_iter().map(WordOp::Text).collect(),
            (WordOp::Reg(a), WordOp::Reg(b)) => a.transform(b, a_first).into_iter().map(WordOp::Reg).collect(),
            (WordOp::Seq(a), WordOp::Seq(b)) if a.key == b.key => a
                .op
                .transform(&b.op, a_first)
                .into_iter()
                .map(|op| WordOp::Seq(KeyedSeq { key: a.key.clone(), op }))
                .collect(),
            _ => vec![self.clone()],
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WordDoc {
    pub text: TextDoc,
    pub reg: RegDoc,
    pub seqs: BTreeMap<String, SeqDoc>,
}

impl Doc for WordDoc {
    type Op = WordOp;
    fn apply(&mut self, op: &WordOp) -> Result<(), OtError> {
        match op {
            WordOp::Text(t) => self.text.apply(t),
            WordOp::Reg(r) => self.reg.apply(r),
            WordOp::Seq(s) => self.seqs.entry(s.key.clone()).or_default().apply(&s.op),
        }
    }
    fn canon(&self) -> Value {
        let seqs: Map<String, Value> =
            self.seqs.iter().filter(|(_, s)| !s.0.is_empty()).map(|(k, s)| (k.clone(), s.canon())).collect();
        serde_json::json!({ "text": self.text.canon(), "reg": self.reg.canon(), "seq": seqs })
    }
}

impl WordDoc {
    pub fn story(&self, key: &str) -> Delta {
        self.text.0.get(key).cloned().unwrap_or_default()
    }

    /// `prefix`로 시작하는 레지스터를 이름 -> 값으로 모은다.
    pub fn reg_map(&self, prefix: &str) -> Map<String, Value> {
        self.reg
            .0
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k[prefix.len()..].to_string(), v.clone()))
            .collect()
    }

    pub fn seq_ids(&self, key: &str) -> Vec<u64> {
        self.seqs.get(key).map(|s| s.0.iter().map(|e| e.0).collect()).unwrap_or_default()
    }
}

impl Invert<WordDoc> for WordOp {
    /// 적용 직전의 상태를 받아 효과를 지우는 op 열(적용 순서의 역순으로 적용한다).
    fn invert(&self, before: &WordDoc) -> Vec<WordOp> {
        match self {
            WordOp::Text(t) => t.invert(&before.text).into_iter().map(WordOp::Text).collect(),
            WordOp::Reg(r) => r.invert(&before.reg).into_iter().map(WordOp::Reg).collect(),
            WordOp::Seq(k) => {
                let base = before.seqs.get(&k.key).cloned().unwrap_or_default();
                k.op.invert(&base).into_iter().map(|op| WordOp::Seq(KeyedSeq { key: k.key.clone(), op })).collect()
            }
        }
    }
}

/// 새 표·행·칸 id를 내준다(서버가 연결마다 주는 id 구간에서 꺼낸다).
pub trait IdGen {
    fn next_id(&mut self) -> u64;
}

/// 단순 증가 id(처음 열 때의 결정적 id와 시험용).
pub struct Counter(pub u64);

impl IdGen for Counter {
    fn next_id(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}
