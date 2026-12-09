//! 스토리 <-> Delta 왕복.
//!
//! 평탄 모델(오프셋은 UTF-8 바이트, embed는 3바이트 = U+FFFC와 같은 길이):
//! - 단락 글: 글 삽입. 글자 서식은 속성(CharProps JSON의 최상위 키).
//! - 인라인 개체(U+FFFC): `{"obj": InlineObject}` embed + 글자 서식 속성.
//! - 단락 끝: `{"p": 1}` embed. 단락 서식은 그 embed의 속성(ParaProps 키 + `$mark` + `$section`).
//!   수동 줄바꿈 `\n`이 단락 글 안에 있으므로 단락 끝은 글자가 아니라 embed로 둔다.
//! - 표: `{"table": <표 id>}` embed. 표의 내용(행·열·칸 속성·칸 글)은 `tables.rs`의 표 맵에 있다.

use std::sync::Arc;

use craft_collab_ot::text::{Attrs, Delta, Insert, Op};
use serde_json::{Map, Value};
use wordcraft_doc::props::{CharProps, ParaProps};
use wordcraft_doc::para::OBJ;
use crate::revs::Revs;
use wordcraft_doc::{Block, Blocks, InlineObject, Paragraph, Run, Table};

#[derive(Debug, PartialEq)]
pub enum StoryError {
    /// 이해할 수 없는 embed나 속성.
    Bad(String),
}

impl std::fmt::Display for StoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoryError::Bad(m) => write!(f, "{m}"),
        }
    }
}

const K_MARK: &str = "$mark";
const K_SECTION: &str = "$section";

fn obj_attrs(v: Value) -> Option<Attrs> {
    match v {
        Value::Object(m) if !m.is_empty() => Some(m.into_iter().collect()),
        _ => None,
    }
}

fn char_attrs(p: &CharProps, revs: &Revs) -> Option<Attrs> {
    let mut a = obj_attrs(serde_json::to_value(p).unwrap_or(Value::Null))?;
    revs.attrs_to_ids(&mut a);
    Some(a)
}

fn para_attrs(p: &Paragraph, revs: &Revs) -> Option<Attrs> {
    let mut a = obj_attrs(serde_json::to_value(&p.props).unwrap_or(Value::Null)).unwrap_or_default();
    if !p.mark.is_empty() {
        a.insert(K_MARK.into(), serde_json::to_value(&p.mark).unwrap_or(Value::Null));
    }
    if let Some(s) = &p.section {
        a.insert(K_SECTION.into(), serde_json::to_value(s).unwrap_or(Value::Null));
    }
    revs.attrs_to_ids(&mut a);
    (!a.is_empty()).then_some(a)
}

/// 스토리(블록 목록)를 Delta로. 표는 `table_id(k, 표)`가 정한 id의 embed가 된다(k = 이 스토리의 k번째 표).
pub fn blocks_to_delta(blocks: &[Arc<Block>], table_id: &mut dyn FnMut(usize, &Table) -> u64, revs: &Revs) -> Delta {
    let mut d = Delta::new();
    let mut k = 0usize;
    for b in blocks {
        match &**b {
            Block::Para(p) => push_para(&mut d, p, revs),
            Block::Table(t) => {
                let id = table_id(k, t);
                k += 1;
                d = d.insert_embed(serde_json::json!({ "table": id }), None);
            }
        }
    }
    d
}

/// 이 스토리 delta의 표 id를 나타나는 순서대로.
pub fn table_ids(d: &Delta) -> Vec<u64> {
    // 같은 표 id가 두 번 나오면(두 사람이 같은 표를 동시에 옮겼다) 첫 것만 보인다. 투영과 같은 규칙.
    let mut seen = std::collections::BTreeSet::new();
    d.ops()
        .iter()
        .filter_map(|op| match op {
            Op::Insert { ins: Insert::Embed(v), .. } => v.get("table").and_then(Value::as_u64),
            _ => None,
        })
        .filter(|id| seen.insert(*id))
        .collect()
}

fn push_para(d: &mut Delta, p: &Paragraph, revs: &Revs) {
    let mut start = 0usize;
    let mut objs = p.objects.iter();
    for r in &p.runs {
        let attrs = char_attrs(&r.props, revs);
        let seg = p.text.get(start..start + r.len).unwrap_or("");
        let mut rest = seg;
        while !rest.is_empty() {
            match rest.find(OBJ) {
                Some(0) => {
                    let o = objs.next().map(|o| serde_json::to_value(o).unwrap_or(Value::Null));
                    d.push(Op::Insert {
                        ins: Insert::Embed(serde_json::json!({ "obj": o.unwrap_or(Value::Null) })),
                        attrs: attrs.clone(),
                    });
                    rest = &rest[OBJ.len_utf8()..];
                }
                Some(i) => {
                    d.push(Op::Insert { ins: Insert::Text(rest[..i].to_string()), attrs: attrs.clone() });
                    rest = &rest[i..];
                }
                None => {
                    d.push(Op::Insert { ins: Insert::Text(rest.to_string()), attrs: attrs.clone() });
                    rest = "";
                }
            }
        }
        start += r.len;
    }
    d.push(Op::Insert { ins: Insert::Embed(serde_json::json!({ "p": 1 })), attrs: para_attrs(p, revs) });
}

fn from_attrs<T: serde::de::DeserializeOwned + Default>(a: Option<&Attrs>, revs: &Revs) -> Result<T, StoryError> {
    let Some(a) = a else { return Ok(T::default()) };
    let mut a = a.clone();
    revs.attrs_to_index(&mut a);
    let m: Map<String, Value> = a.into_iter().collect();
    serde_json::from_value(Value::Object(m)).map_err(|e| StoryError::Bad(e.to_string()))
}

/// Delta(삽입만 있는 문서)를 블록 목록으로.
/// `table(id)`는 표 맵에서 그 id의 표를 만들어 준다.
pub fn delta_to_blocks(d: &Delta, table: &mut dyn FnMut(u64) -> Result<Table, StoryError>, revs: &Revs) -> Result<Blocks, StoryError> {
    let mut out: Blocks = Vec::new();
    let mut cur = Paragraph::new();
    let mut dirty = false;
    let mut seen = std::collections::BTreeSet::new();
    for op in d.ops() {
        let Op::Insert { ins, attrs } = op else {
            return Err(StoryError::Bad("문서 delta에 삽입이 아닌 op".into()));
        };
        match ins {
            Insert::Text(s) => {
                let props: CharProps = from_attrs(attrs.as_ref(), revs)?;
                add_run(&mut cur, s, props);
                dirty = true;
            }
            Insert::Embed(v) => {
                if let Some(o) = v.get("obj") {
                    let obj: InlineObject =
                        serde_json::from_value(o.clone()).map_err(|e| StoryError::Bad(e.to_string()))?;
                    let props: CharProps = from_attrs(attrs.as_ref(), revs)?;
                    cur.objects.push(obj);
                    add_run(&mut cur, &OBJ.to_string(), props);
                    dirty = true;
                } else if v.get("p").is_some() {
                    let mut a = attrs.clone().unwrap_or_default();
                    let mark = a.remove(K_MARK);
                    let section = a.remove(K_SECTION);
                    cur.props = from_attrs::<ParaProps>((!a.is_empty()).then_some(&a), revs)?;
                    if let Some(mut m) = mark {
                        revs.to_index(&mut m);
                        cur.mark = serde_json::from_value(m).map_err(|e| StoryError::Bad(e.to_string()))?;
                    }
                    if let Some(s) = section {
                        // 마지막 구역 `ls:`와 같은 규칙: 모르는 필드는 버리고, 읽히지 않는 필드는 기본값을 두고, 파일이
                        // 담을 수 있는 범위로 맞춘다(형식이 틀린 값 하나로 모두가 갈라지지 않게).
                        let o = s.as_object().ok_or_else(|| StoryError::Bad("section is not an object".into()))?;
                        let base = serde_json::to_value(wordcraft_doc::section::SectionProps::default()).map_err(|e| StoryError::Bad(e.to_string()))?;
                        let section = crate::sections::read_section(base, o.iter().map(|(k, v)| (k.as_str(), v)), |mut v| {
                            revs.to_index(&mut v);
                            serde_json::from_value(v).map_err(|e| StoryError::Bad(e.to_string()))
                        })?;
                        cur.section = Some(Box::new(section));
                    }
                    out.push(Arc::new(Block::Para(std::mem::replace(&mut cur, Paragraph::new()))));
                    dirty = false;
                } else if let Some(t) = v.get("table") {
                    if t.as_u64().is_some_and(|id| !seen.insert(id)) {
                        continue;
                    }
                    // 동시 편집으로 단락 끝이 지워져 글이 표 바로 앞에 남았다: 그 글을 단락으로 닫는다.
                    if dirty {
                        out.push(Arc::new(Block::Para(std::mem::replace(&mut cur, Paragraph::new()))));
                        dirty = false;
                    }
                    let id = t.as_u64().ok_or_else(|| StoryError::Bad("표 id가 숫자가 아니다".into()))?;
                    out.push(Arc::new(Block::Table(table(id)?)));
                } else {
                    return Err(StoryError::Bad("모르는 embed".into()));
                }
            }
        }
    }
    // 스토리 끝에 단락 끝 없이 남은 글도 같은 이유로 단락으로 닫는다.
    if dirty {
        out.push(Arc::new(Block::Para(cur)));
    }
    Ok(out)
}

fn add_run(p: &mut Paragraph, s: &str, props: CharProps) {
    p.text.push_str(s);
    match p.runs.last_mut() {
        Some(r) if r.props == props => r.len += s.len(),
        _ => p.runs.push(Run { len: s.len(), props }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_tables(_: u64) -> Result<Table, StoryError> {
        Err(StoryError::Bad("표 없음".into()))
    }
    fn to_delta(b: &Blocks) -> Delta {
        blocks_to_delta(b, &mut |k, _| k as u64, &Revs::default())
    }

    #[test]
    fn simple_paragraphs_round_trip() {
        let mut p = Paragraph::with_text("안녕 é😀\n줄바꿈", CharProps::default());
        p.props.align = Some(wordcraft_doc::props::Align::Center);
        let blocks: Blocks = vec![Arc::new(Block::Para(p)), Arc::new(Block::Para(Paragraph::new()))];
        assert_eq!(delta_to_blocks(&to_delta(&blocks), &mut no_tables, &Revs::default()).unwrap(), blocks);
    }

    #[test]
    fn text_without_terminator_becomes_a_paragraph() {
        // 동시 편집이 단락 끝을 지워도 투영은 항상 된다(글은 끝이나 표 앞에서 단락으로 닫힌다).
        let d = Delta::new().insert("abc", None);
        let b = delta_to_blocks(&d, &mut no_tables, &Revs::default()).unwrap();
        assert_eq!(b.len(), 1);
        assert!(matches!(&*b[0], Block::Para(p) if p.text == "abc"));
    }

    #[test]
    fn table_ids_in_order() {
        let t = Arc::new(Block::Table(Table::new(1, 1, 100.0)));
        let d = to_delta(&vec![t.clone(), Arc::new(Block::Para(Paragraph::new())), t]);
        assert_eq!(table_ids(&d), vec![0, 1]);
    }
}
