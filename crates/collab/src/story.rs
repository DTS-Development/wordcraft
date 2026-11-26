//! 스토리 <-> Delta 왕복.
//!
//! 평탄 모델(오프셋은 UTF-8 바이트, embed는 3바이트 = U+FFFC와 같은 길이):
//! - 단락 글: 글 삽입. 글자 서식은 속성(CharProps JSON의 최상위 키).
//! - 인라인 개체(U+FFFC): `{"obj": InlineObject}` embed + 글자 서식 속성.
//! - 단락 끝: `{"p": 1}` embed. 단락 서식은 그 embed의 속성(ParaProps 키 + `$mark` + `$section`).
//!   수동 줄바꿈 `\n`이 단락 글 안에 있으므로 단락 끝은 글자가 아니라 embed로 둔다.
//! - 표: 지금은 `{"table": Table}` 통째 embed(임시. 표 맵으로 바꿀 예정).

use std::sync::Arc;

use craft_collab_ot::text::{Attrs, Delta, Insert, Op};
use serde_json::{Map, Value};
use wordcraft_doc::props::{CharProps, ParaProps};
use wordcraft_doc::para::OBJ;
use wordcraft_doc::{Block, Blocks, InlineObject, Paragraph, Run, Table};

#[derive(Debug, PartialEq)]
pub enum StoryError {
    /// 단락 끝 embed 없이 끝났다.
    Unterminated,
    /// 이해할 수 없는 embed나 속성.
    Bad(String),
}

impl std::fmt::Display for StoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoryError::Unterminated => write!(f, "단락 끝이 없는 글"),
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

fn char_attrs(p: &CharProps) -> Option<Attrs> {
    obj_attrs(serde_json::to_value(p).unwrap_or(Value::Null))
}

fn para_attrs(p: &Paragraph) -> Option<Attrs> {
    let mut a = obj_attrs(serde_json::to_value(&p.props).unwrap_or(Value::Null)).unwrap_or_default();
    if !p.mark.is_empty() {
        a.insert(K_MARK.into(), serde_json::to_value(&p.mark).unwrap_or(Value::Null));
    }
    if let Some(s) = &p.section {
        a.insert(K_SECTION.into(), serde_json::to_value(s).unwrap_or(Value::Null));
    }
    (!a.is_empty()).then_some(a)
}

/// 스토리(블록 목록)를 Delta로.
pub fn blocks_to_delta(blocks: &[Arc<Block>]) -> Delta {
    let mut d = Delta::new();
    for b in blocks {
        match &**b {
            Block::Para(p) => push_para(&mut d, p),
            Block::Table(t) => {
                let v = serde_json::to_value(t).unwrap_or(Value::Null);
                d = d.insert_embed(serde_json::json!({ "table": v }), None);
            }
        }
    }
    d
}

fn push_para(d: &mut Delta, p: &Paragraph) {
    let mut start = 0usize;
    let mut objs = p.objects.iter();
    for r in &p.runs {
        let attrs = char_attrs(&r.props);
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
    d.push(Op::Insert { ins: Insert::Embed(serde_json::json!({ "p": 1 })), attrs: para_attrs(p) });
}

fn from_attrs<T: serde::de::DeserializeOwned + Default>(a: Option<&Attrs>) -> Result<T, StoryError> {
    let Some(a) = a else { return Ok(T::default()) };
    let m: Map<String, Value> = a.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    serde_json::from_value(Value::Object(m)).map_err(|e| StoryError::Bad(e.to_string()))
}

/// Delta(삽입만 있는 문서)를 블록 목록으로.
pub fn delta_to_blocks(d: &Delta) -> Result<Blocks, StoryError> {
    let mut out: Blocks = Vec::new();
    let mut cur = Paragraph::new();
    let mut dirty = false;
    for op in d.ops() {
        let Op::Insert { ins, attrs } = op else {
            return Err(StoryError::Bad("문서 delta에 삽입이 아닌 op".into()));
        };
        match ins {
            Insert::Text(s) => {
                let props: CharProps = from_attrs(attrs.as_ref())?;
                add_run(&mut cur, s, props);
                dirty = true;
            }
            Insert::Embed(v) => {
                if let Some(o) = v.get("obj") {
                    let obj: InlineObject =
                        serde_json::from_value(o.clone()).map_err(|e| StoryError::Bad(e.to_string()))?;
                    let props: CharProps = from_attrs(attrs.as_ref())?;
                    cur.objects.push(obj);
                    add_run(&mut cur, &OBJ.to_string(), props);
                    dirty = true;
                } else if v.get("p").is_some() {
                    let mut a = attrs.clone().unwrap_or_default();
                    let mark = a.remove(K_MARK);
                    let section = a.remove(K_SECTION);
                    cur.props = from_attrs::<ParaProps>((!a.is_empty()).then_some(&a))?;
                    if let Some(m) = mark {
                        cur.mark = serde_json::from_value(m).map_err(|e| StoryError::Bad(e.to_string()))?;
                    }
                    if let Some(s) = section {
                        cur.section =
                            Some(serde_json::from_value(s).map_err(|e| StoryError::Bad(e.to_string()))?);
                    }
                    out.push(Arc::new(Block::Para(std::mem::replace(&mut cur, Paragraph::new()))));
                    dirty = false;
                } else if let Some(t) = v.get("table") {
                    if dirty {
                        return Err(StoryError::Bad("단락 중간의 표".into()));
                    }
                    let t: Table =
                        serde_json::from_value(t.clone()).map_err(|e| StoryError::Bad(e.to_string()))?;
                    out.push(Arc::new(Block::Table(t)));
                } else {
                    return Err(StoryError::Bad("모르는 embed".into()));
                }
            }
        }
    }
    if dirty {
        return Err(StoryError::Unterminated);
    }
    Ok(out)
}

/// 두 스토리의 차이(로컬 편집 한 번을 op로 뽑는다).
pub fn diff_blocks(before: &[Arc<Block>], after: &[Arc<Block>]) -> Delta {
    blocks_to_delta(before).diff(&blocks_to_delta(after))
}

/// 원격 변경을 스토리에 적용한다. 길이·글자 경계가 맞지 않는 변경은 적용하지 않고 오류로 돌려준다.
pub fn apply_to_blocks(blocks: &[Arc<Block>], change: &Delta) -> Result<Blocks, StoryError> {
    let doc = blocks_to_delta(blocks);
    doc.check_on(change).map_err(StoryError::Bad)?;
    delta_to_blocks(&doc.compose(change))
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

    fn blocks_eq(a: &Blocks, b: &Blocks) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert_eq!(x, y);
        }
    }

    #[test]
    fn simple_paragraphs_round_trip() {
        let mut p = Paragraph::with_text("안녕 é😀\n줄바꿈", CharProps::default());
        p.props.align = Some(wordcraft_doc::props::Align::Center);
        let blocks: Blocks = vec![Arc::new(Block::Para(p)), Arc::new(Block::Para(Paragraph::new()))];
        let d = blocks_to_delta(&blocks);
        blocks_eq(&delta_to_blocks(&d).unwrap(), &blocks);
    }

    #[test]
    fn real_files_round_trip() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../ui-egui/tests/fixtures");
        let mut n = 0;
        for sub in ["tag-jump/order.docx", "tag-jump/jump.docx", "note-jump/note-jump.docx"] {
            let bytes = std::fs::read(format!("{dir}/{sub}")).unwrap();
            let doc = wordcraft_docx::read_with_password(&bytes, None).unwrap();
            blocks_eq(&delta_to_blocks(&blocks_to_delta(&doc.body)).unwrap(), &doc.body);
            for part in doc.parts.values() {
                let b = &part.blocks;
                blocks_eq(&delta_to_blocks(&blocks_to_delta(b)).unwrap(), b);
                n += 1;
            }
        }
        assert!(n > 0, "부분 스토리가 하나도 없는 시험은 의미가 약하다");
    }

    #[test]
    fn diff_then_apply_reproduces_the_edit() {
        let mk = |t: &str| -> Blocks { vec![Arc::new(Block::Para(Paragraph::with_text(t, CharProps::default())))] };
        let (a, b) = (mk("안녕 hello"), mk("안녕, 세계 hello!"));
        let d = diff_blocks(&a, &b);
        blocks_eq(&apply_to_blocks(&a, &d).unwrap(), &b);
        // 글자 경계 안쪽을 가리키는 원격 변경은 거절한다.
        let bad = Delta::new().retain(1, None).delete(1);
        assert!(apply_to_blocks(&a, &bad).is_err());
    }

    #[test]
    fn unterminated_text_is_an_error() {
        let d = Delta::new().insert("abc", None);
        assert_eq!(delta_to_blocks(&d), Err(StoryError::Unterminated));
    }
}
