//! 동시 편집용 문서 변환. 한 스토리(본문·머리글·각주·칸·글상자)를 평탄한 서식 텍스트 Delta로
//! 바꾸고 되돌린다. 변환 규칙 자체는 `craft-collab-ot`가 맡는다.
pub mod ops;
pub mod state;
pub mod story;
pub mod sync;
pub mod tables;

pub use ops::{apply_ops, diff_docs, state_of, sync_document};
pub use state::{Counter, IdGen, KeyedSeq, WordDoc, WordOp};
pub use story::StoryError;
pub use sync::{IdPool, SyncError, WordSync};
