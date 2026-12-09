//! 본문 밖의 문서 정보(스타일·번호·주석·변경 추적·설정·속성·출처·사용자 속성)를 키별 레지스터로 동기화한다.
//!
//! 키: `sty:<id>`(스타일, `sty:$d`는 문서 기본값), `abs:<id>`·`num:<id>`(번호 정의), `cm:<id>`(주석),
//! `set:<필드>`·`core:<필드>`(설정·문서 속성, 필드마다 따로), `rv:<20자리 번호>`(변경 추적, 번호는 서버가 빌려 준 id),
//! `src:`·`cp:`(위치 번호로 늘어놓는 목록), `ls:<필드>`(문서 마지막 구역: 머리글·바닥글 연결, 쪽 설정 등. 필드마다 따로,
//! 변경 추적 표지는 번호로).
//! 같은 키를 동시에 고치면 서버 순서가 뒤인 쪽이 이긴다(키별 LWW). 목록은 번호가 키라서 한가운데 삽입·삭제가
//! 동시에 일어나면 뒤쪽 항목이 한쪽 값으로 정리된다(수렴은 한다).

use craft_collab_ot::core::Doc;
use craft_collab_ot::reg::RegOp;
use craft_collab_ot::text::TextOp;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use wordcraft_doc::Document;

use crate::ops::part_key;
use crate::revs::Revs;
use crate::state::{WordDoc, WordOp};
use crate::story::StoryError;

/// 이 접두사로 시작하는 레지스터 키는 이 모듈 몫이다.
pub const PREFIXES: [&str; 9] = ["sty:", "abs:", "num:", "cm:", "set:", "core:", "rv:", "src:", LS];
const LS: &str = "ls:";
const CP: &str = "cp:";

pub fn is_section_key(key: &str) -> bool {
    key.starts_with(CP) || PREFIXES.iter().any(|p| key.starts_with(p))
}

fn val<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// 구조체 `T`가 serde로 읽는 필드 이름(`rename_all`을 거친 이름). derive가 `deserialize_struct`에 넘기는 목록을
/// 받아 두고 읽기는 그만둔다.
fn struct_fields<'de, T: serde::Deserialize<'de>>() -> &'static [&'static str] {
    use serde::de::{Error as _, Visitor};
    type E = serde::de::value::Error;
    struct Grab<'a>(&'a mut &'static [&'static str]);
    impl<'de> serde::Deserializer<'de> for Grab<'_> {
        type Error = E;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, E> {
            Err(E::custom("not a struct"))
        }
        fn deserialize_struct<V: Visitor<'de>>(self, _: &'static str, fields: &'static [&'static str], _: V) -> Result<V::Value, E> {
            *self.0 = fields;
            Err(E::custom("names taken"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
        }
    }
    let mut names: &'static [&'static str] = &[];
    let _ = T::deserialize(Grab(&mut names));
    names
}

/// 원격에서 온 구역 필드(`fields`: 필드 이름 -> 값)를 `base`(구역 값) 위에 덮어 읽는다. [`SectionProps`]가 모르는
/// 이름은 버리고(쓰레기 키가 아무리 많아도 필드 수만큼만 본다), 읽히지 않는 필드(형식이 틀린 값)는 그 필드만
/// `base` 값을 둔다. 모두 같은 순서로 같은 규칙을 따르니 같아진다. 끝으로 파일이 담을 수 있는 범위로 맞춘다.
///
/// [`SectionProps`]: wordcraft_doc::section::SectionProps
pub(crate) fn read_section<'a, E>(
    base: Value,
    fields: impl IntoIterator<Item = (&'a str, &'a Value)>,
    read: impl Fn(Value) -> Result<wordcraft_doc::section::SectionProps, E>,
) -> Result<wordcraft_doc::section::SectionProps, E> {
    static NAMES: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();
    let names = NAMES.get_or_init(struct_fields::<wordcraft_doc::section::SectionProps>);
    let known: Vec<(&str, &Value)> = fields.into_iter().filter(|(k, _)| names.contains(k)).collect();
    let mut all = base.clone();
    if let Value::Object(m) = &mut all {
        m.extend(known.iter().map(|(k, x)| (k.to_string(), (*x).clone())));
    }
    let mut last = match read(all) {
        Ok(l) => l,
        Err(_) => {
            let mut v = base;
            for (k, x) in known {
                let mut t = v.clone();
                t[k] = x.clone();
                if read(t.clone()).is_ok() {
                    v = t;
                }
            }
            read(v)?
        }
    };
    last.sanitize();
    Ok(last)
}

fn fields(prefix: &str, v: &impl Serialize, out: &mut BTreeMap<String, Value>) {
    if let Value::Object(m) = val(v) {
        for (k, x) in m {
            out.insert(format!("{prefix}{k}"), x);
        }
    }
}

fn listed<T: Serialize>(prefix: &str, items: &[T], out: &mut BTreeMap<String, Value>) {
    for (i, it) in items.iter().enumerate() {
        out.insert(format!("{prefix}{i:08}"), val(it));
    }
}

/// 문서의 이 영역들을 키 -> 값으로 편다.
fn maps(doc: &Document, revs: &Revs) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    m.insert(
        "sty:$d".into(),
        json!({ "chr": val(&doc.styles.default_chr), "para": val(&doc.styles.default_para), "present": doc.styles.default_para_present, "latent": val(&doc.styles.latent_styles) }),
    );
    for s in &doc.styles.styles {
        m.insert(format!("sty:{}", s.id), val(s));
    }
    for a in &doc.numbering.abstracts {
        m.insert(format!("abs:{}", a.id), val(a));
    }
    for n in &doc.numbering.nums {
        m.insert(format!("num:{}", n.id), val(n));
    }
    for (id, c) in &doc.comments {
        m.insert(format!("cm:{id}"), val(c));
    }
    fields("set:", &doc.settings, &mut m);
    fields("core:", &doc.core, &mut m);
    for (r, id) in doc.revisions.iter().zip(revs.ids()) {
        m.insert(crate::revs::key_of(*id), val(r));
    }
    listed("src:", &doc.sources, &mut m);
    listed(CP, &doc.custom_props, &mut m);
    let mut ls = val(&doc.last_section);
    revs.to_ids(&mut ls);
    fields(LS, &ls, &mut m);
    m
}

/// 편집 전후의 차이. `full`이면 `before`가 비어 있다고 보고 모두 낸다(처음 상태 만들기).
pub fn diff(before: &Document, after: &Document, full: bool, (rb, ra): (&Revs, &Revs), out: &mut Vec<WordOp>) {
    // 바뀐 영역만 펴서 비교한다(편집마다 스타일 전부를 직렬화하지 않는다).
    let same = !full
        && before.styles == after.styles
        && before.numbering == after.numbering
        && before.comments == after.comments
        && before.settings == after.settings
        && before.core == after.core
        && before.revisions == after.revisions
        && before.sources == after.sources
        && before.custom_props == after.custom_props
        && before.last_section == after.last_section;
    if same {
        return;
    }
    let old = if full { BTreeMap::new() } else { maps(before, rb) };
    let new = maps(after, ra);
    for (k, v) in &new {
        if old.get(k) != Some(v) {
            out.push(WordOp::Reg(RegOp::set(k.clone(), v.clone())));
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            out.push(WordOp::Reg(RegOp::del(k.clone())));
        }
    }
}

fn parse<T: DeserializeOwned>(v: Value) -> Result<T, StoryError> {
    serde_json::from_value(v).map_err(|e| StoryError::Bad(e.to_string()))
}

/// 현재 값(`cur`) 위에 상태의 필드 레지스터를 덮어 새 값을 만든다.
fn overlay<T: Serialize + DeserializeOwned>(st: &WordDoc, prefix: &str, cur: &T) -> Result<T, StoryError> {
    let mut m: Map<String, Value> = match val(cur) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, v) in st.reg_map(prefix) {
        m.insert(k, v);
    }
    parse(Value::Object(m))
}

/// 상태의 항목으로 목록을 다시 만든다. 순서는 키 순서다(참가자마다 같아야 하므로 문서의 옛 순서는 따르지 않는다).
fn rebuild<T: DeserializeOwned>(st: &WordDoc, prefix: &str, skip: &str) -> Result<Vec<T>, StoryError> {
    st.reg_map(prefix).into_iter().filter(|(k, _)| k != skip).map(|(_, v)| parse(v)).collect()
}

/// 같은 항목들인가(순서는 보지 않는다): 순서만 다른 문서를 다시 쓰지 않는다.
fn same_items<T: PartialEq, K: Ord>(a: &[T], b: &[T], key: impl Fn(&T) -> K) -> bool {
    let sorted = |v: &[T]| {
        let mut ix: Vec<usize> = (0..v.len()).collect();
        ix.sort_by_key(|i| key(&v[*i]));
        ix
    };
    a.len() == b.len() && sorted(a).into_iter().zip(sorted(b)).all(|(i, j)| a[i] == b[j])
}

fn by_index<T: DeserializeOwned>(st: &WordDoc, prefix: &str) -> Result<Vec<T>, StoryError> {
    st.reg_map(prefix).into_values().map(parse).collect()
}

/// 부모(거슬러 올라간 어느 주석이든)가 없는 답글들. 답글을 다는 동안 다른 사람이 그 주석을 지우면 답글
/// 레지스터만 남는데, 지우기가 이기므로(Word처럼 스레드째 지운다) 어느 참가자에게나 보이지 않게 한다.
/// 답글은 본문에 표시가 없어(파트만 있다) 본문은 그대로다.
fn orphans(parents: &BTreeMap<u32, Option<u32>>) -> BTreeSet<u32> {
    // 부모가 없는 답글에서 시작해 그 자손을 모은다(한 번씩만 본다).
    let mut kids: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (id, p) in parents {
        if let Some(p) = p {
            kids.entry(*p).or_default().push(*id);
        }
    }
    let mut todo: Vec<u32> = parents.iter().filter(|(_, p)| p.is_some_and(|p| !parents.contains_key(&p))).map(|(id, _)| *id).collect();
    let mut gone = BTreeSet::new();
    while let Some(id) = todo.pop() {
        if gone.insert(id) {
            todo.extend(kids.get(&id).into_iter().flatten());
        }
    }
    gone
}

fn without_orphans(mut comments: BTreeMap<u32, wordcraft_doc::Comment>) -> BTreeMap<u32, wordcraft_doc::Comment> {
    let parents = comments.iter().map(|(id, c)| (*id, c.parent)).collect();
    for id in orphans(&parents) {
        comments.remove(&id);
    }
    comments
}

/// 상태의 주석 id -> 부모 id.
fn comment_parents(st: &WordDoc) -> BTreeMap<u32, Option<u32>> {
    // 값을 복제하지 않고 부모 번호만 읽는다.
    st.reg
        .0
        .range::<str, _>((std::ops::Bound::Included("cm:"), std::ops::Bound::Unbounded))
        .take_while(|(k, _)| k.starts_with("cm:"))
        .filter_map(|(k, v)| Some((k["cm:".len()..].parse().ok()?, v.get("parent").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()))))
        .collect()
}

/// 되돌리기·다시 하기로 다시 보이게 된 답글(`before`에서는 부모가 지워져 숨어 있었다)을 op로 다시 싣는다.
/// 숨은 답글은 상태에만 있고 저장본(snapshot)에는 없어서, 그 뒤에 들어오거나 다시 연 참가자는 모른다.
/// 그래서 답글 글을 새 part(`next_id`)에 통째로 넣고 답글이 그 part를 가리키게 다시 쓴 뒤 옛 part를 지운다.
/// 새 키라서 답글을 이미 가진 참가자와 모르는 참가자가 같은 결과가 된다. id가 모자라면 `None`.
pub fn revived_replies(before: &WordDoc, after: &WordDoc, next_id: &mut dyn FnMut() -> Option<u64>) -> Option<Vec<WordOp>> {
    let hidden = orphans(&comment_parents(before));
    let now = comment_parents(after);
    let still = orphans(&now);
    let mut out = Vec::new();
    for r in hidden.iter().filter(|r| now.contains_key(r) && !still.contains(r)) {
        let Some(mut v) = after.reg.0.get(&format!("cm:{r}")).cloned() else { continue };
        let Some(old) = v.get("part").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { continue };
        let old_key = part_key(old);
        let Some(meta) = after.reg.0.get(&old_key).cloned() else { continue };
        let new = u32::try_from(next_id()?).ok()?;
        let new_key = part_key(new);
        out.push(WordOp::Reg(RegOp::set(new_key.clone(), meta)));
        let text = after.story(&old_key);
        if !text.is_empty() {
            out.push(WordOp::Text(TextOp { key: new_key, delta: text }));
        }
        v["part"] = json!(new);
        out.push(WordOp::Reg(RegOp::set(format!("cm:{r}"), v)));
        out.push(WordOp::Reg(RegOp::del(old_key)));
    }
    Some(out)
}

/// 지운 주석을 다시 만드는 편집(undo·redo)이, 레지스터는 없이 글만 남은 part(누가 동시에 지워서 다시 넣은
/// 글이 남음)를 다시 쓰면 그 op는 남은 글을 기준으로 한 delta가 된다. 저장본으로 들어온 참가자는 그 글을
/// 모르므로 받지 못하고 갈라진다. 그런 part는 새 번호로 옮겨, 빈 part에 내용 전체를 넣는 op로 바꾼다. 남은
/// 글은 아무도 보지 않는 채로 그대로 둔다.
pub fn fresh_comment_parts(before: &WordDoc, ops: Vec<WordOp>, next_id: &mut dyn FnMut() -> Option<u64>) -> Option<Vec<WordOp>> {
    let parts: BTreeSet<u32> = ops
        .iter()
        .filter_map(|op| match op {
            WordOp::Reg(r) if r.key.starts_with("cm:") => r.value.as_ref()?.get("part")?.as_u64().and_then(|p| u32::try_from(p).ok()),
            _ => None,
        })
        .filter(|p| {
            let key = part_key(*p);
            !before.reg.0.contains_key(&key)
                && !before.story(&key).is_empty()
                && ops.iter().any(|op| matches!(op, WordOp::Reg(r) if r.key == key && r.value.is_some()))
        })
        .collect();
    if parts.is_empty() {
        return Some(ops);
    }
    let mut after = before.clone();
    // 적용되지 않는 op는 그대로 돌려줘 호출한 쪽이 갈라짐으로 알린다.
    if ops.iter().any(|op| after.apply(op).is_err()) {
        return Some(ops);
    }
    let mut ops = ops;
    for p in parts {
        let (old_key, new) = (part_key(p), u32::try_from(next_id()?).ok()?);
        let new_key = part_key(new);
        let text = after.story(&old_key);
        let mut out = Vec::with_capacity(ops.len() + 1);
        for op in ops {
            match op {
                WordOp::Text(t) if t.key == old_key => {}
                WordOp::Reg(mut r) if r.key == old_key => {
                    r.key = new_key.clone();
                    let set = r.value.is_some();
                    out.push(WordOp::Reg(r));
                    if set && !text.is_empty() {
                        out.push(WordOp::Text(TextOp { key: new_key.clone(), delta: text.clone() }));
                    }
                }
                WordOp::Reg(mut r) if r.key.starts_with("cm:") && r.value.as_ref().and_then(|v| v.get("part")).and_then(Value::as_u64) == Some(u64::from(p)) => {
                    if let Some(v) = r.value.as_mut() {
                        v["part"] = json!(new);
                    }
                    out.push(WordOp::Reg(r));
                }
                op => out.push(op),
            }
        }
        ops = out;
    }
    Some(ops)
}

/// 상태 -> 문서(이 영역들만). 바뀌지 않은 영역은 그대로 둔다.
pub fn project(st: &WordDoc, doc: &mut Document) -> Result<(), StoryError> {
    let d = st.reg.0.get("sty:$d").cloned();
    if let Some(d) = d {
        doc.styles.default_chr = parse(d.get("chr").cloned().unwrap_or(Value::Null))?;
        doc.styles.default_para = parse(d.get("para").cloned().unwrap_or(Value::Null))?;
        doc.styles.default_para_present = d.get("present").and_then(Value::as_bool).unwrap_or(false);
        doc.styles.latent_styles = parse(d.get("latent").cloned().unwrap_or(Value::Null))?;
    }
    let styles: Vec<wordcraft_doc::styles::Style> = rebuild(st, "sty:", "$d")?;
    if !same_items(&styles, &doc.styles.styles, |s| s.id.clone()) {
        doc.styles.styles = styles;
    }
    let abstracts: Vec<wordcraft_doc::numbering::AbstractNum> = rebuild(st, "abs:", "")?;
    if !same_items(&abstracts, &doc.numbering.abstracts, |a| a.id) {
        doc.numbering.abstracts = abstracts;
    }
    let nums: Vec<wordcraft_doc::numbering::Num> = rebuild(st, "num:", "")?;
    if !same_items(&nums, &doc.numbering.nums, |n| n.id) {
        doc.numbering.nums = nums;
    }
    let comments: BTreeMap<u32, _> = st
        .reg_map("cm:")
        .into_iter()
        .filter_map(|(k, v)| k.parse().ok().map(|id| (id, v)))
        .map(|(id, v)| parse(v).map(|c| (id, c)))
        .collect::<Result<_, _>>()?;
    let comments = without_orphans(comments);
    if comments != doc.comments {
        doc.comments = comments;
    }
    let settings = overlay(st, "set:", &doc.settings)?;
    if settings != doc.settings {
        doc.settings = settings;
    }
    let core = overlay(st, "core:", &doc.core)?;
    if core != doc.core {
        doc.core = core;
    }
    // 변경 추적: 문서가 이미 가진 것은 제자리에 두고(글이 위치로 가리키므로) 새 번호는 번호 순으로 뒤에 붙인다.
    let mut want: BTreeMap<u64, wordcraft_doc::Revision> = BTreeMap::new();
    for (k, v) in st.reg_map("rv:") {
        let Ok(id) = k.parse::<u64>() else { continue };
        let mut r: wordcraft_doc::Revision = parse(v)?;
        r.id = id;
        want.insert(id, r);
    }
    let mut revisions: Vec<wordcraft_doc::Revision> = doc.revisions.iter().filter_map(|r| want.remove(&r.id)).collect();
    revisions.extend(want.into_values());
    if revisions != doc.revisions {
        doc.revisions = revisions;
    }
    let sources = by_index(st, "src:")?;
    if sources != doc.sources {
        doc.sources = sources;
    }
    let props = by_index(st, CP)?;
    if props != doc.custom_props {
        doc.custom_props = props;
    }
    // 마지막 구역: 상태에 필드가 있으면 덮는다(0.15 방의 상태에는 없을 수 있다: 그때는 문서 값 그대로).
    // 변경 추적 표지는 번호로 실려 있어, 위에서 정한 변경 추적 위치로 바꾼다.
    let ls: Vec<(&str, &Value)> =
        st.reg.0.range::<str, _>((std::ops::Bound::Included(LS), std::ops::Bound::Unbounded)).take_while(|(k, _)| k.starts_with(LS)).map(|(k, x)| (&k[LS.len()..], x)).collect();
    if !ls.is_empty() {
        let revs = crate::revs::Revs::of_doc(doc);
        let mut v = val(&doc.last_section);
        revs.to_ids(&mut v);
        // 합친 값 전체를 파일이 담을 수 있는 범위로 맞춘다(docx에서 읽은 값은 이미 범위 안이라 그대로다. 범위 밖
        // 값을 가진 다른 형식의 문서는 여기서 바뀌고, 모두 같은 값이 된다).
        let last = read_section(v, ls, |mut v| {
            revs.to_index(&mut v);
            parse::<wordcraft_doc::section::SectionProps>(v)
        })?;
        if last != doc.last_section {
            doc.last_section = last;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names serde reads for a section, renamed and with the fields left out when default.
    #[test]
    fn the_section_field_names_are_all_there() {
        let names = struct_fields::<wordcraft_doc::section::SectionProps>();
        for n in ["pageW", "marginTop", "headers", "columns", "pageNumSet", "formProt", "textDirection", "fmtChange", "footnotePr", "endnotePr", "docGrid"] {
            assert!(names.contains(&n), "{n} in {names:?}");
        }
        let full = val(&wordcraft_doc::section::SectionProps::default());
        assert!(full.as_object().unwrap().keys().all(|k| names.contains(&k.as_str())));
    }
}
