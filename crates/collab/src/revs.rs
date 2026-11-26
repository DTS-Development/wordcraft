//! 변경 추적 번호 바꿔치기. 문서 안에서 글·서식이 변경 추적을 가리키는 값은 `Document::revisions`의 위치(index)인데,
//! 위치는 편집기마다 다를 수 있다(동시에 새 추적 변경이 생기면 같은 위치에 다른 변경이 놓인다).
//! 그래서 상태(스토리 Delta의 속성, 표 속성)에는 변경마다 붙은 번호(`Revision::id`, 서버가 빌려 준 id)를 적고,
//! 문서로 투영할 때 상태의 `rv:` 키 순서(번호 오름차순)로 위치를 다시 매긴다.

use serde_json::Value;
use std::collections::BTreeMap;
use wordcraft_doc::Document;

use crate::state::WordDoc;

/// 변경 추적을 가리키는 속성 이름: 글의 삽입·삭제 표지와 서식 변경 기록의 `rev`.
const KEYS: [&str; 3] = ["ins", "del", "rev"];

/// 위치 <-> 번호 대응.
#[derive(Default, Debug, Clone)]
pub struct Revs {
    ids: Vec<u64>,
    index: BTreeMap<u64, u32>,
}

/// `rv:` 키의 번호(고정 너비 십진수라서 문자열 순서가 숫자 순서다).
pub fn key_of(id: u64) -> String {
    format!("rv:{id:020}")
}

impl Revs {
    /// 번호 목록(위치 순서)으로.
    pub fn from_ids(ids: Vec<u64>) -> Self {
        let index = ids.iter().enumerate().filter(|(_, id)| **id != 0).map(|(i, id)| (*id, i as u32)).collect();
        Revs { ids, index }
    }

    /// 문서의 변경 추적(번호가 아직 없는 것은 0).
    pub fn of_doc(doc: &Document) -> Self {
        Revs::from_ids(doc.revisions.iter().map(|r| r.id).collect())
    }

    /// 상태의 `rv:` 키들이 만드는 투영 순서(번호 오름차순).
    pub fn of_state(st: &WordDoc) -> Self {
        Revs::from_ids(st.reg_map("rv:").keys().filter_map(|k| k.parse().ok()).collect())
    }

    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// 문서 쪽 값(위치)을 상태 쪽 값(번호)으로. 없는 위치는 그대로 둔다.
    pub fn to_ids(&self, v: &mut Value) {
        walk(v, &|n, _| Some(self.ids.get(n as usize).copied().filter(|id| *id != 0).unwrap_or(n)));
    }

    /// 상태 쪽 값(번호)을 문서 쪽 값(위치)으로. 모르는 번호(지워졌거나 아직 안 온 것)를 가리키는 표지는 뗀다.
    pub fn to_index(&self, v: &mut Value) {
        walk(v, &|n, key| match self.index.get(&n) {
            Some(i) => Some(u64::from(*i)),
            None if key == "rev" => Some(0),
            None => None,
        });
    }

    pub fn attrs_to_ids(&self, a: &mut craft_collab_ot::text::Attrs) {
        self.attrs(a, true);
    }
    pub fn attrs_to_index(&self, a: &mut craft_collab_ot::text::Attrs) {
        self.attrs(a, false);
    }
    fn attrs(&self, a: &mut craft_collab_ot::text::Attrs, ids: bool) {
        let mut v = Value::Object(std::mem::take(a).into_iter().collect());
        if ids {
            self.to_ids(&mut v);
        } else {
            self.to_index(&mut v);
        }
        if let Value::Object(m) = v {
            *a = m.into_iter().collect();
        }
    }
}

/// 객체 필드 중 [`KEYS`] 이름의 숫자 값을 `f`로 바꾼다(`None`이면 그 필드를 뗀다). 안쪽 객체·배열도 훑는다.
fn walk(v: &mut Value, f: &dyn Fn(u64, &str) -> Option<u64>) {
    match v {
        Value::Object(m) => {
            let keys: Vec<String> = m.keys().cloned().collect();
            for k in keys {
                let Some(x) = m.get_mut(&k) else { continue };
                if KEYS.contains(&k.as_str()) && x.is_u64() {
                    match f(x.as_u64().unwrap_or(0), &k) {
                        Some(n) => *x = Value::from(n),
                        None => {
                            m.remove(&k);
                        }
                    }
                } else {
                    walk(x, f);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| walk(x, f)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn positions_and_ids_convert_both_ways() {
        let r = Revs::from_ids(vec![500, 70, 900]);
        let mut v = json!({ "ins": 2, "bold": true, "fmtChange": { "rev": 0, "old": { "del": 1 } } });
        r.to_ids(&mut v);
        assert_eq!(v, json!({ "ins": 900, "bold": true, "fmtChange": { "rev": 500, "old": { "del": 70 } } }));
        // 번호 순서로 다시 매기면 위치가 바뀐다.
        let sorted = Revs::from_ids(vec![70, 500, 900]);
        sorted.to_index(&mut v);
        assert_eq!(v, json!({ "ins": 2, "bold": true, "fmtChange": { "rev": 1, "old": { "del": 0 } } }));
        // 모르는 번호는 표지를 뗀다.
        let mut u = json!({ "ins": 12345 });
        sorted.to_index(&mut u);
        assert_eq!(u, json!({}));
    }
}
