//! 동시 편집용 문서 변환. 한 스토리(본문·머리글·각주·칸·글상자)를 평탄한 서식 텍스트 Delta로
//! 바꾸고 되돌린다. 변환 규칙 자체는 `craft-collab-ot`가 맡는다.
pub mod cursor;
pub mod hidden;
pub mod ops;
pub mod part_ids;
pub mod revs;
pub mod sections;
pub mod state;
pub mod story;
pub mod sync;
pub mod tables;

pub use ops::{apply_ops, diff_docs, id_table, max_id, state_of, state_with_ids, sync_document};
pub use state::{Counter, IdGen, KeyedSeq, WordDoc, WordOp};
pub use story::StoryError;
pub use sync::{rebase_stack, rebase_step, IdPool, SyncError, WordSync};

/// 서버가 확정한 변경 한 건(호스트가 편집기에 넘기는 모양).
pub type Entry = craft_collab_ot::client::Entry<WordOp>;
