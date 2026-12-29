//! Side-by-side line pairing for split diff rendering.

extern crate alloc;

use alloc::vec::Vec;

use tellit_types::DiffLineKind;

use super::conflict::match_conflict_span_at;
use super::expanded::MergedChunk;

/// Single paired row for split (side-by-side) diff presentation referencing lines in [`MergedChunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideBySideRow {
    /// Index into [`MergedChunk::lines`] for the old (base) side, present for context and delete rows.
    pub old_line_idx: Option<usize>,
    /// Index into [`MergedChunk::lines`] for the new (target) side, present for context and add rows.
    pub new_line_idx: Option<usize>,
}

/// Single renderable row in split (side-by-side) diff view, collapsing each parsed
/// [`ConflictBlock`](tellit_types::ConflictBlock) into one atomic entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitRow {
    /// Paired old/new code row referencing indices inside [`MergedChunk::lines`].
    Line(SideBySideRow),
    /// Atomic snapshot conflict block at `file.chunks[chunk_idx].conflicts[conflict_idx]`.
    Conflict {
        /// Index into [`tellit_types::DiffFile::chunks`].
        chunk_idx: usize,
        /// Index into [`tellit_types::DiffChunk::conflicts`].
        conflict_idx: usize,
    },
}

/// Pairs contiguous delete and add runs row-for-row across `chunk`, keeping context lines aligned
/// across both panes and collapsing each parsed conflict span into an atomic [`SplitRow::Conflict`].
#[must_use]
pub fn pair_side_by_side_rows(chunk: &MergedChunk) -> Vec<SplitRow> {
    let total = chunk.lines.len();
    let mut rows = Vec::with_capacity(total);
    let mut i = 0usize;

    while i < total {
        if let Some(span) = match_conflict_span_at(chunk, i) {
            rows.push(SplitRow::Conflict {
                chunk_idx: span.chunk_idx,
                conflict_idx: span.conflict_idx,
            });
            i = span.merged_end_idx;
            continue;
        }
        let Some(line) = chunk.line(i) else {
            i += 1;
            continue;
        };
        match line.kind {
            DiffLineKind::Context => {
                rows.push(SplitRow::Line(SideBySideRow {
                    old_line_idx: Some(i),
                    new_line_idx: Some(i),
                }));
                i += 1;
            }
            DiffLineKind::Delete => {
                let del_start = i;
                while i < total
                    && match_conflict_span_at(chunk, i).is_none()
                    && chunk
                        .line(i)
                        .is_some_and(|l| l.kind == DiffLineKind::Delete)
                {
                    i += 1;
                }
                let del_end = i;

                let add_start = i;
                while i < total
                    && match_conflict_span_at(chunk, i).is_none()
                    && chunk.line(i).is_some_and(|l| l.kind == DiffLineKind::Add)
                {
                    i += 1;
                }
                let add_end = i;

                let del_len = del_end - del_start;
                let add_len = add_end - add_start;
                let max_len = del_len.max(add_len);

                for offset in 0..max_len {
                    let old_line_idx = (offset < del_len).then_some(del_start + offset);
                    let new_line_idx = (offset < add_len).then_some(add_start + offset);
                    rows.push(SplitRow::Line(SideBySideRow {
                        old_line_idx,
                        new_line_idx,
                    }));
                }
            }
            DiffLineKind::Add => {
                rows.push(SplitRow::Line(SideBySideRow {
                    old_line_idx: None,
                    new_line_idx: Some(i),
                }));
                i += 1;
            }
        }
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use alloc::sync::Arc;
    use tellit_types::{DiffChunk, DiffFile, DiffLine, FileStatus};

    use super::super::expanded::ChunkLineRef;

    fn mk(kind: DiffLineKind, old_n: Option<u32>, new_n: Option<u32>) -> DiffLine {
        DiffLine {
            kind,
            content: String::from("code"),
            old_line_number: old_n,
            new_line_number: new_n,
            syntax_spans: Vec::new(),
            word_diff: Vec::new(),
        }
    }

    #[test]
    fn pairs_deletes_and_adds_leaving_trailing_add_on_right_only() {
        let file = Arc::new(DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 2,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 2,
                old_lines: 2,
                new_start: 2,
                new_lines: 3,
                header: String::from("@@ -2,2 +2,3 @@"),
                lines: alloc::vec![
                    mk(DiffLineKind::Delete, Some(2), None),
                    mk(DiffLineKind::Add, None, Some(2)),
                    mk(DiffLineKind::Add, None, Some(3)),
                    mk(DiffLineKind::Context, Some(3), Some(4)),
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunk = MergedChunk {
            file,
            old_start: 1,
            old_lines: 3,
            new_start: 1,
            new_lines: 4,
            header: String::from("@@ -1,3 +1,4 @@"),
            lines: alloc::vec![
                ChunkLineRef::Expanded(Arc::new(mk(DiffLineKind::Context, Some(1), Some(1)))),
                ChunkLineRef::Original(0, 0),
                ChunkLineRef::Original(0, 1),
                ChunkLineRef::Original(0, 2),
                ChunkLineRef::Original(0, 3),
            ],
            original_indices: alloc::vec![0],
            hidden_lines_before: 0,
            before_gap: None,
            hidden_lines_after: Some(0),
            after_gap: None,
        };
        let paired = pair_side_by_side_rows(&chunk);

        assert_eq!(paired.len(), 4);
        let row0 = match paired[0] {
            SplitRow::Line(r) => r,
            SplitRow::Conflict { .. } => panic!("expected regular line row"),
        };
        let row1 = match paired[1] {
            SplitRow::Line(r) => r,
            SplitRow::Conflict { .. } => panic!("expected regular line row"),
        };
        let row2 = match paired[2] {
            SplitRow::Line(r) => r,
            SplitRow::Conflict { .. } => panic!("expected regular line row"),
        };
        let row3 = match paired[3] {
            SplitRow::Line(r) => r,
            SplitRow::Conflict { .. } => panic!("expected regular line row"),
        };
        assert!(chunk.is_line_expanded(row0.old_line_idx.unwrap()));
        assert!(chunk.is_line_expanded(row0.new_line_idx.unwrap()));
        assert!(row1.old_line_idx.is_some() && row1.new_line_idx.is_some());
        assert!(row2.old_line_idx.is_none() && row2.new_line_idx.is_some());
        assert_eq!(
            chunk
                .line(row3.new_line_idx.unwrap())
                .unwrap()
                .new_line_number,
            Some(4)
        );
    }

    #[test]
    fn windowed_pairing_preserves_large_delete_add_alignment() {
        let mut lines = Vec::with_capacity(400);
        for n in 1..=200u32 {
            lines.push(mk(DiffLineKind::Delete, Some(n), None));
        }
        for n in 1..=200u32 {
            lines.push(mk(DiffLineKind::Add, None, Some(n)));
        }
        let line_refs: Vec<ChunkLineRef> = (0..400).map(|i| ChunkLineRef::Original(0, i)).collect();
        let file = Arc::new(DiffFile {
            path: String::from("src/big.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 200,
            deletions: 200,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 200,
                new_start: 1,
                new_lines: 200,
                header: String::from("@@ -1,200 +1,200 @@"),
                lines,
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunk = MergedChunk {
            file,
            old_start: 1,
            old_lines: 200,
            new_start: 1,
            new_lines: 200,
            header: String::from("@@ -1,200 +1,200 @@"),
            lines: line_refs,
            original_indices: alloc::vec![0],
            hidden_lines_before: 0,
            before_gap: None,
            hidden_lines_after: Some(0),
            after_gap: None,
        };

        let all_paired = pair_side_by_side_rows(&chunk);
        assert_eq!(all_paired.len(), 200);
        let windowed = &all_paired[..150];
        assert_eq!(windowed.len(), 150);
        for (i, row) in windowed.iter().enumerate() {
            assert_eq!(
                *row,
                SplitRow::Line(SideBySideRow {
                    old_line_idx: Some(i),
                    new_line_idx: Some(200 + i),
                })
            );
        }
    }

    /// Verifies `pair_side_by_side_rows` flushes pending deletes before an atomic conflict row and
    /// never pairs adjacent regular lines with conflict lines.
    #[test]
    fn flushes_pending_deletes_before_atomic_conflict_and_never_pairs_across_boundary() {
        use tellit_types::{ConflictBlock, ConflictOutcome, FileConflictState};

        let lines = alloc::vec![
            mk(DiffLineKind::Delete, Some(1), None),
            mk(DiffLineKind::Delete, Some(2), None),
            // Conflict span: indices 2..5 (starts with Add / Delete markers)
            mk(DiffLineKind::Add, None, Some(1)),
            mk(DiffLineKind::Add, None, Some(2)),
            mk(DiffLineKind::Add, None, Some(3)),
            // Trailing regular add immediately after conflict
            mk(DiffLineKind::Add, None, Some(4)),
        ];
        let file = Arc::new(DiffFile {
            path: String::from("src/conflict.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 4,
            deletions: 2,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 4,
                header: String::from("@@ -1,2 +1,4 @@"),
                lines,
                conflicts: alloc::vec![ConflictBlock {
                    line_start: 2,
                    line_end: 5,
                    conflict_index: 1,
                    conflict_total: 1,
                    outcome: ConflictOutcome::Unresolved,
                    sections: Vec::new(),
                    resolved: None,
                }],
            }],
            chunks_loaded: true,
            conflict_state: Some(FileConflictState::Unresolved),
        });
        let chunk = MergedChunk {
            file,
            old_start: 1,
            old_lines: 2,
            new_start: 1,
            new_lines: 4,
            header: String::from("@@ -1,2 +1,4 @@"),
            lines: (0..6).map(|li| ChunkLineRef::Original(0, li)).collect(),
            original_indices: alloc::vec![0],
            hidden_lines_before: 0,
            before_gap: None,
            hidden_lines_after: Some(0),
            after_gap: None,
        };

        let paired = pair_side_by_side_rows(&chunk);
        assert_eq!(
            paired,
            alloc::vec![
                SplitRow::Line(SideBySideRow {
                    old_line_idx: Some(0),
                    new_line_idx: None,
                }),
                SplitRow::Line(SideBySideRow {
                    old_line_idx: Some(1),
                    new_line_idx: None,
                }),
                SplitRow::Conflict {
                    chunk_idx: 0,
                    conflict_idx: 0,
                },
                SplitRow::Line(SideBySideRow {
                    old_line_idx: None,
                    new_line_idx: Some(5),
                }),
            ]
        );
    }
}
