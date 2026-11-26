//! 동시 편집용 문서 변환. 한 스토리(본문·머리글·각주·셀·글상자)를 평탄한 서식 텍스트 Delta로
//! 바꾸고 되돌린다. 변환 규칙 자체는 `craft-collab-ot`가 맡는다.
pub mod ops;
pub mod story;


pub use story::{apply_to_blocks, blocks_to_delta, diff_blocks, delta_to_blocks, StoryError};
