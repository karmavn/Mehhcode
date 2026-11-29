mod matcher;
mod parser;
mod tool;

pub(crate) use matcher::apply_update_chunks;
pub use parser::{
    extract_patch_input, extract_patch_paths, parse_patch, ChunkLineOp, PatchHunk, PatchPathOp,
    UpdateChunk,
};
pub use tool::ApplyPatchTool;
