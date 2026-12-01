//! Inline diff computation for the git HEAD-vs-working view.
//!
//! To render the diff, we:
//! 1. Snapshot the HEAD version of the file (via RenderSnapshot) as the base
//! 2. Compute line-level hunks between the HEAD base and the current buffer
//! 3. For replacement hunks, compute word-level changes for precise highlighting
//! 4. Store DiffState for rendering ghost (deleted) lines and highlighting additions

use crate::buffer::RenderSnapshot;
use crate::table::{TableInfo, grid_ok};
pub use crate::table_diff::{DiffColumn, TableDiff};
use crate::table_diff::{RowOp, TableSide};
use imara_diff::{Algorithm, Diff, InternedInput};
use std::ops::Range;

/// A word-level change within a line.
#[derive(Debug, Clone)]
pub struct InlineChange {
    /// Byte range within the line (relative to line start).
    pub range: Range<usize>,
}

/// Per-line inline changes, indexed by line offset within hunk.
/// Empty vec means no word-level changes for that line.
type LineInlineChanges = Vec<Vec<InlineChange>>;

/// A single diff hunk representing a contiguous change.
#[derive(Debug, Clone)]
pub struct DiffHunk {
    /// Line range in the old snapshot (deletions).
    pub old_lines: Range<usize>,
    /// Line range in the current buffer (additions).
    pub new_lines: Range<usize>,
    /// Word-level deletions within old lines, indexed by line offset within hunk.
    pub old_inline_changes: LineInlineChanges,
    /// Word-level additions within new lines, indexed by line offset within hunk.
    pub new_inline_changes: LineInlineChanges,
}

/// State for an active diff review session.
#[derive(Clone)]
pub struct DiffState {
    /// Snapshot of the document before the agent edit.
    /// Used for rendering ghost lines with proper markdown styling.
    pub old_snapshot: RenderSnapshot,
    /// The hunks representing changes.
    pub hunks: Vec<DiffHunk>,
    /// Grid tables whose columns changed, diffed cell by cell (see `table_diff`):
    /// the column mapping the renderer needs for added and deleted columns.
    pub tables: Vec<TableDiff>,
}

impl DiffState {
    /// Compute diff state from old snapshot and new text, parsing `new_text` for its
    /// tables (see [`DiffState::compute_with_tables`] when they are at hand).
    pub fn compute(old_snapshot: RenderSnapshot, old_text: &str, new_text: &str) -> Self {
        let mut buffer: crate::buffer::Buffer =
            new_text.parse().expect("Buffer parsing is infallible");
        let snapshot = buffer.render_snapshot();
        Self::compute_with_tables(old_snapshot, old_text, new_text, snapshot.tables())
    }

    /// Compute diff state from old snapshot and new text, whose tables are `new_tables`.
    /// Grid tables that changed are diffed as tables: cells, not lines.
    pub fn compute_with_tables(
        old_snapshot: RenderSnapshot,
        old_text: &str,
        new_text: &str,
        new_tables: &[TableInfo],
    ) -> Self {
        let hunks = compute_line_hunks(old_text, new_text);
        let (hunks, tables) = if hunks.is_empty() {
            (hunks, Vec::new())
        } else {
            refine_tables(hunks, old_text, old_snapshot.tables(), new_text, new_tables)
        };
        Self {
            old_snapshot,
            hunks,
            tables,
        }
    }

    /// Check if there are any hunks (i.e. the buffer differs from the HEAD base). A
    /// table whose only change is an added or deleted column has none, but still differs.
    pub fn has_hunks(&self) -> bool {
        !self.hunks.is_empty() || !self.tables.is_empty()
    }

    /// The current lines where each change starts, ascending: View → Next / Previous Git
    /// Difference stops there. A change is a run of touching hunks (a deletion's ghost
    /// lines sit before its start line) or a whole column-changed table, so the rows of
    /// one edit are one stop. A deletion at the end of the text starts one past its last
    /// line.
    pub fn change_starts(&self) -> Vec<usize> {
        let mut blocks: Vec<Range<usize>> = self
            .hunks
            .iter()
            .map(|h| h.new_lines.clone())
            .chain(self.tables.iter().map(|t| t.new_lines.clone()))
            .collect();
        blocks.sort_by_key(|r| (r.start, r.end));
        let mut starts = Vec::new();
        let mut end = None;
        for r in blocks {
            match end {
                Some(e) if r.start <= e => end = Some(e.max(r.end)),
                _ => {
                    starts.push(r.start);
                    end = Some(r.end);
                }
            }
        }
        starts
    }

    /// The start line of the change after (`forward`) or before the caret's line `line`,
    /// wrapping around the document; `None` without changes. From inside a change,
    /// going back lands on its own start.
    pub fn change_from(&self, line: usize, forward: bool) -> Option<usize> {
        let starts = self.change_starts();
        let target = if forward {
            starts.iter().find(|&&s| s > line).or(starts.first())
        } else {
            starts.iter().rev().find(|&&s| s < line).or(starts.last())
        };
        target.copied()
    }

    /// The column-changed table at current line `line`, if any.
    pub fn table_at_new_line(&self, line: usize) -> Option<&TableDiff> {
        self.tables.iter().find(|t| t.new_lines.contains(&line))
    }

    /// The column-changed table at HEAD line `line`, if any.
    pub fn table_at_old_line(&self, line: usize) -> Option<&TableDiff> {
        self.tables.iter().find(|t| t.old_lines.contains(&line))
    }

    /// The hunk whose `new_lines` contains `new_line`, via binary search. Hunks are
    /// ascending and non-overlapping in `new_lines`, so the first hunk ending past
    /// `new_line` is the only possible container.
    fn hunk_by_new_line(&self, new_line: usize) -> Option<&DiffHunk> {
        let i = self.hunks.partition_point(|h| h.new_lines.end <= new_line);
        self.hunks
            .get(i)
            .filter(|h| h.new_lines.contains(&new_line))
    }

    /// The hunk whose `old_lines` contains `old_line`, via binary search (same
    /// ascending, non-overlapping invariant on `old_lines`).
    fn hunk_by_old_line(&self, old_line: usize) -> Option<&DiffHunk> {
        let i = self.hunks.partition_point(|h| h.old_lines.end <= old_line);
        self.hunks
            .get(i)
            .filter(|h| h.old_lines.contains(&old_line))
    }

    /// Get the old line range for a hunk if it should render ghost lines before this new line.
    /// Returns the range of old lines to render as ghosts.
    pub fn ghost_lines_before(&self, new_line: usize) -> Option<Range<usize>> {
        // A deletion hunk has an empty `new_lines`, so several hunks can share the
        // same `new_lines.start`; scan just that tied run for one with deletions.
        let start = self.hunks.partition_point(|h| h.new_lines.start < new_line);
        self.hunks[start..]
            .iter()
            .take_while(|h| h.new_lines.start == new_line)
            .find(|h| !h.old_lines.is_empty())
            .map(|h| h.old_lines.clone())
    }

    /// Check if a line in the new buffer is an addition (part of a hunk's new_lines).
    pub fn is_addition(&self, new_line: usize) -> bool {
        self.hunk_by_new_line(new_line).is_some()
    }

    /// Get inline changes for an old line (ghost line) if any.
    /// Returns byte ranges within the line that were deleted.
    pub fn old_inline_changes(&self, old_line: usize) -> Option<&[InlineChange]> {
        let hunk = self.hunk_by_old_line(old_line)?;
        let line_offset = old_line - hunk.old_lines.start;
        hunk.old_inline_changes
            .get(line_offset)
            .filter(|c| !c.is_empty())
            .map(|c| c.as_slice())
    }

    /// Get inline changes for a new line (addition) if any.
    /// Returns byte ranges within the line that were added.
    pub fn new_inline_changes(&self, new_line: usize) -> Option<&[InlineChange]> {
        let hunk = self.hunk_by_new_line(new_line)?;
        let line_offset = new_line - hunk.new_lines.start;
        hunk.new_inline_changes
            .get(line_offset)
            .filter(|c| !c.is_empty())
            .map(|c| c.as_slice())
    }
}

/// Normalize text for diffing: ensure consistent trailing newline.
/// This prevents spurious diffs on the last line when one text has a trailing
/// newline and the other doesn't.
fn normalize_for_diff(text: &str) -> std::borrow::Cow<'_, str> {
    if text.ends_with('\n') {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(format!("{text}\n"))
    }
}

/// Compute line-level hunks between old and new text, with word-level detail for replacements.
fn compute_line_hunks(old_text: &str, new_text: &str) -> Vec<DiffHunk> {
    // Normalize trailing newlines to avoid spurious diffs on the last line.
    // imara-diff includes newlines as part of each line, so "line3" vs "line3\n"
    // would otherwise show as a change.
    let old_normalized = normalize_for_diff(old_text);
    let new_normalized = normalize_for_diff(new_text);

    let old_lines: Vec<&str> = old_normalized.lines().collect();
    let new_lines: Vec<&str> = new_normalized.lines().collect();

    let input = InternedInput::new(&*old_normalized, &*new_normalized);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    diff.hunks()
        .map(|hunk| {
            let old_range = hunk.before.start as usize..hunk.before.end as usize;
            let new_range = hunk.after.start as usize..hunk.after.end as usize;

            // Compute word-level changes for replacement hunks
            let (old_inline, new_inline) = if !old_range.is_empty() && !new_range.is_empty() {
                compute_word_changes(&old_lines[old_range.clone()], &new_lines[new_range.clone()])
            } else {
                (vec![], vec![])
            };

            DiffHunk {
                old_lines: old_range,
                new_lines: new_range,
                old_inline_changes: old_inline,
                new_inline_changes: new_inline,
            }
        })
        .collect()
}

/// Compute word-level changes between old and new line sets by pairing old line `i` with
/// new line `i` and diffing each pair independently (like GitHub). Cost is bounded per
/// line, so there is no whole-hunk size cap, and words are never misattributed across
/// lines. Extra lines on either side (unequal counts) are wholly added/deleted and need
/// no intra-line emphasis — the row tint already covers them.
fn compute_word_changes(
    old_lines: &[&str],
    new_lines: &[&str],
) -> (LineInlineChanges, LineInlineChanges) {
    let mut old_changes: LineInlineChanges = vec![Vec::new(); old_lines.len()];
    let mut new_changes: LineInlineChanges = vec![Vec::new(); new_lines.len()];
    for i in 0..old_lines.len().min(new_lines.len()) {
        let (dels, adds) = word_diff_line(old_lines[i], new_lines[i]);
        old_changes[i] = dels;
        new_changes[i] = adds;
    }
    (old_changes, new_changes)
}

/// [`word_diff_line`] as plain byte ranges.
pub(crate) fn word_diff_ranges(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (dels, adds) = word_diff_line(old, new);
    let ranges = |v: Vec<InlineChange>| v.into_iter().map(|c| c.range).collect();
    (ranges(dels), ranges(adds))
}

/// Word-diff two single lines, returning the line-relative changed ranges on each side.
fn word_diff_line(old: &str, new: &str) -> (Vec<InlineChange>, Vec<InlineChange>) {
    if old == new {
        return (Vec::new(), Vec::new());
    }
    let old_tokens = tokenize_with_positions(old);
    let new_tokens = tokenize_with_positions(new);
    let old_words: Vec<&str> = old_tokens.iter().map(|(s, _)| *s).collect();
    let new_words: Vec<&str> = new_tokens.iter().map(|(s, _)| *s).collect();
    // Diff treating each token as a "line". Tokens never contain a newline (single-line
    // input), so joining by '\n' for the interner is safe.
    let old_joined = old_words.join("\n");
    let new_joined = new_words.join("\n");
    let input = InternedInput::new(old_joined.as_str(), new_joined.as_str());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut dels = Vec::new();
    let mut adds = Vec::new();
    for hunk in diff.hunks() {
        for idx in hunk.before.start as usize..hunk.before.end as usize {
            if let Some((_, r)) = old_tokens.get(idx) {
                dels.push(InlineChange { range: r.clone() });
            }
        }
        for idx in hunk.after.start as usize..hunk.after.end as usize {
            if let Some((_, r)) = new_tokens.get(idx) {
                adds.push(InlineChange { range: r.clone() });
            }
        }
    }
    (dels, adds)
}

/// Tokenize a line into a gap-free stream of `(token, byte_range)` covering every byte:
/// maximal runs of word chars (alphanumeric + `_`), whitespace runs, and punctuation
/// runs each form a token. Because no bytes are dropped, punctuation- and whitespace-only
/// edits produce a highlighted token (GitHub does this; the old alnum-only tokenizer left
/// them invisible). `-` is punctuation, so hyphenated parts diff separately.
fn tokenize_with_positions(text: &str) -> Vec<(&str, Range<usize>)> {
    #[derive(PartialEq)]
    enum Class {
        Word,
        Space,
        Punct,
    }
    fn classify(c: char) -> Class {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Punct
        }
    }

    let mut tokens = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some(&(start, c)) = iter.peek() {
        let class = classify(c);
        let mut end = start;
        while let Some(&(i, ch)) = iter.peek() {
            if classify(ch) == class {
                end = i + ch.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        tokens.push((&text[start..end], start..end));
    }
    tokens
}

/// Line starts of `text` (byte offsets), to map bytes to lines and back.
struct LineIndex(Vec<usize>);

impl LineIndex {
    fn new(text: &str) -> Self {
        Self(
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
        )
    }

    fn line_of(&self, byte: usize) -> usize {
        self.0.partition_point(|&s| s <= byte).saturating_sub(1)
    }

    fn start(&self, line: usize) -> usize {
        self.0.get(line).copied().unwrap_or(usize::MAX)
    }
}

/// The current line HEAD line `old` became, when it is unchanged.
fn map_old_line(hunks: &[DiffHunk], old: usize) -> Option<usize> {
    let i = hunks.partition_point(|h| h.old_lines.end <= old);
    if hunks.get(i).is_some_and(|h| h.old_lines.contains(&old)) {
        return None;
    }
    let delta = i.checked_sub(1).map_or(0, |p| {
        hunks[p].new_lines.end as isize - hunks[p].old_lines.end as isize
    });
    Some((old as isize + delta) as usize)
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Pair each changed grid table of HEAD with the current table it became: tables linked
/// by unchanged lines or sharing a hunk, the strongest links first, keeping document
/// order. Only pairs a hunk touches are returned, as `(old index, new index)` in order.
fn pair_tables(
    hunks: &[DiffHunk],
    old: &[(usize, Range<usize>)],
    new: &[(usize, Range<usize>)],
    old_headers: &[Vec<String>],
    new_headers: &[Vec<String>],
) -> Vec<(usize, usize)> {
    let mut scores: std::collections::HashMap<(usize, usize), f32> = Default::default();
    for (oi, (_, lines)) in old.iter().enumerate() {
        for line in lines.clone() {
            if let Some(n) = map_old_line(hunks, line)
                && let Some(ni) = new.iter().position(|(_, r)| r.contains(&n))
            {
                *scores.entry((oi, ni)).or_default() += 10.0;
            }
        }
    }
    for h in hunks {
        for (oi, (_, ol)) in old.iter().enumerate() {
            if !overlaps(ol, &h.old_lines) {
                continue;
            }
            for (ni, (_, nl)) in new.iter().enumerate() {
                if overlaps(nl, &h.new_lines) {
                    let shared = old_headers[oi]
                        .iter()
                        .filter(|c| !c.is_empty() && new_headers[ni].contains(c))
                        .count();
                    *scores.entry((oi, ni)).or_default() += 1.0 + shared as f32;
                }
            }
        }
    }
    let touched = |lines: &Range<usize>, old_side: bool| {
        hunks
            .iter()
            .any(|h| overlaps(lines, if old_side { &h.old_lines } else { &h.new_lines }))
    };
    let mut candidates: Vec<((usize, usize), f32)> = scores.into_iter().collect();
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for ((oi, ni), _) in candidates {
        let free = pairs
            .iter()
            .all(|&(a, b)| a != oi && b != ni && (a < oi) == (b < ni));
        if free && (touched(&old[oi].1, true) || touched(&new[ni].1, false)) {
            pairs.push((oi, ni));
        }
    }
    pairs.sort();
    pairs
}

/// Hunks between `old` and `new` lines, offset to start at lines `o_off` / `n_off`.
fn segment_hunks(old: &[&str], new: &[&str], o_off: usize, n_off: usize) -> Vec<DiffHunk> {
    if old.is_empty() && new.is_empty() {
        return Vec::new();
    }
    if old.is_empty() || new.is_empty() {
        return vec![DiffHunk {
            old_lines: o_off..o_off + old.len(),
            new_lines: n_off..n_off + new.len(),
            old_inline_changes: Vec::new(),
            new_inline_changes: Vec::new(),
        }];
    }
    let join = |lines: &[&str]| {
        let mut s = lines.join("\n");
        s.push('\n');
        s
    };
    let mut hunks = compute_line_hunks(&join(old), &join(new));
    for h in &mut hunks {
        h.old_lines = h.old_lines.start + o_off..h.old_lines.end + o_off;
        h.new_lines = h.new_lines.start + n_off..h.new_lines.end + n_off;
    }
    hunks
}

/// A table pair's line ops as hunks. A run of changed lines is one hunk, except that a
/// line with a HEAD version (deleted or modified) after the run's new lines starts a new
/// one, so its ghost shows just above where it was rather than above the whole run.
fn ops_to_hunks(ops: Vec<RowOp>) -> Vec<DiffHunk> {
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut open: Option<DiffHunk> = None;
    let line_changes =
        |v: Vec<Range<usize>>| v.into_iter().map(|range| InlineChange { range }).collect();
    for op in ops {
        let (old, new, old_inline, new_inline) = match op {
            RowOp::Equal { .. } => {
                hunks.extend(open.take());
                continue;
            }
            RowOp::Delete(o) => (Some(o), None, Vec::new(), Vec::new()),
            RowOp::Insert(n) => (None, Some(n), Vec::new(), Vec::new()),
            RowOp::Modify {
                old,
                new,
                old_inline,
                new_inline,
            } => (Some(old), Some(new), old_inline, new_inline),
        };
        if old.is_some() && open.as_ref().is_some_and(|h| !h.new_lines.is_empty()) {
            hunks.extend(open.take());
        }
        let h = open.get_or_insert_with(|| {
            let (o, n) = (old.unwrap_or(usize::MAX), new.unwrap_or(usize::MAX));
            DiffHunk {
                old_lines: o..o,
                new_lines: n..n,
                old_inline_changes: Vec::new(),
                new_inline_changes: Vec::new(),
            }
        });
        if let Some(o) = old {
            if h.old_lines.is_empty() {
                h.old_lines = o..o;
            }
            h.old_lines.end = o + 1;
            h.old_inline_changes.push(line_changes(old_inline));
        }
        if let Some(n) = new {
            if h.new_lines.is_empty() {
                h.new_lines = n..n;
            }
            h.new_lines.end = n + 1;
            h.new_inline_changes.push(line_changes(new_inline));
        }
    }
    hunks.extend(open);
    hunks
}

/// Give every hunk its empty side's position (an op hunk only knows the lines it has)
/// and inline lists as long as its ranges, then merge a pure deletion into the hunk right
/// after it: two hunks starting at the same current line would show one ghost block only.
fn normalize_hunks(mut hunks: Vec<DiffHunk>) -> Vec<DiffHunk> {
    // Positions of empty sides: right after the previous hunk, in step with the lines
    // in between (equal on both sides).
    let (mut o_end, mut n_end) = (0usize, 0usize);
    for h in &mut hunks {
        if h.old_lines.start == usize::MAX {
            let at = o_end + h.new_lines.start.saturating_sub(n_end);
            h.old_lines = at..at;
        }
        if h.new_lines.start == usize::MAX {
            let at = n_end + h.old_lines.start.saturating_sub(o_end);
            h.new_lines = at..at;
        }
        h.old_inline_changes.resize(h.old_lines.len(), Vec::new());
        h.new_inline_changes.resize(h.new_lines.len(), Vec::new());
        o_end = h.old_lines.end;
        n_end = h.new_lines.end;
    }
    let mut out: Vec<DiffHunk> = Vec::with_capacity(hunks.len());
    for h in hunks {
        if let Some(prev) = out.last_mut()
            && prev.new_lines.is_empty()
            && prev.old_lines.end == h.old_lines.start
            && prev.new_lines.end == h.new_lines.start
        {
            prev.old_lines.end = h.old_lines.end;
            prev.old_inline_changes.extend(h.old_inline_changes);
            prev.new_lines = h.new_lines;
            prev.new_inline_changes = h.new_inline_changes;
            continue;
        }
        out.push(h);
    }
    out
}

/// Re-diff the changed grid tables as tables (see `table_diff`): each HEAD table paired
/// with the current one it became is aligned cell by cell, the text between the pairs
/// line by line as before. Returns the hunks and the tables whose columns changed.
fn refine_tables(
    hunks: Vec<DiffHunk>,
    old_text: &str,
    old_tables: &[TableInfo],
    new_text: &str,
    new_tables: &[TableInfo],
) -> (Vec<DiffHunk>, Vec<TableDiff>) {
    let (oi, ni) = (LineIndex::new(old_text), LineIndex::new(new_text));
    let o_line_of = |b: usize| oi.line_of(b);
    let n_line_of = |b: usize| ni.line_of(b);
    let o_start = |l: usize| oi.start(l);
    let n_start = |l: usize| ni.start(l);
    let ranges = |tables: &[TableInfo], line_of: &dyn Fn(usize) -> usize| {
        tables
            .iter()
            .enumerate()
            .filter(|(_, t)| grid_ok(t))
            .map(|(i, t)| (i, crate::table_diff::table_lines(t, line_of)))
            .collect::<Vec<_>>()
    };
    let old_ranges = ranges(old_tables, &o_line_of);
    let new_ranges = ranges(new_tables, &n_line_of);
    if old_ranges.is_empty() || new_ranges.is_empty() {
        return (hunks, Vec::new());
    }
    let headers = |text: &str, tables: &[TableInfo], ranges: &[(usize, Range<usize>)]| {
        ranges
            .iter()
            .map(|&(i, _)| {
                tables[i]
                    .header
                    .cells
                    .iter()
                    .map(|c| text.get(c.content.clone()).unwrap_or("").trim().to_string())
                    .collect()
            })
            .collect::<Vec<Vec<String>>>()
    };
    let pairs = pair_tables(
        &hunks,
        &old_ranges,
        &new_ranges,
        &headers(old_text, old_tables, &old_ranges),
        &headers(new_text, new_tables, &new_ranges),
    );
    if pairs.is_empty() {
        return (hunks, Vec::new());
    }

    let old_norm = normalize_for_diff(old_text);
    let new_norm = normalize_for_diff(new_text);
    let old_lines: Vec<&str> = old_norm.lines().collect();
    let new_lines: Vec<&str> = new_norm.lines().collect();
    let mut out = Vec::new();
    let mut tables = Vec::new();
    let (mut o, mut n) = (0usize, 0usize);
    for (op, np) in pairs {
        let (old_t, old_r) = (&old_tables[old_ranges[op].0], &old_ranges[op].1);
        let (new_t, new_r) = (&new_tables[new_ranges[np].0], &new_ranges[np].1);
        if old_r.start < o
            || new_r.start < n
            || old_r.end > old_lines.len()
            || new_r.end > new_lines.len()
        {
            continue;
        }
        let old_side = TableSide {
            text: old_text,
            table: old_t,
            line_of: &o_line_of,
            line_start: &o_start,
        };
        let new_side = TableSide {
            text: new_text,
            table: new_t,
            line_of: &n_line_of,
            line_start: &n_start,
        };
        let Some((td, ops)) = crate::table_diff::align(&old_side, &new_side, word_diff_ranges)
        else {
            continue;
        };
        out.extend(segment_hunks(
            &old_lines[o..old_r.start],
            &new_lines[n..new_r.start],
            o,
            n,
        ));
        out.extend(ops_to_hunks(ops));
        if td.has_column_changes() {
            tables.push(td);
        }
        o = old_r.end;
        n = new_r.end;
    }
    out.extend(segment_hunks(&old_lines[o..], &new_lines[n..], o, n));
    (normalize_hunks(out), tables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_line_hunks_addition() {
        let old = "line1\nline2\n";
        let new = "line1\ninserted\nline2\n";
        let hunks = compute_line_hunks(old, new);

        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_lines, 1..1); // empty range = pure insertion
        assert_eq!(hunks[0].new_lines, 1..2); // one line inserted
    }

    #[test]
    fn test_compute_line_hunks_deletion() {
        let old = "line1\nline2\nline3\n";
        let new = "line1\nline3\n";
        let hunks = compute_line_hunks(old, new);

        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_lines, 1..2); // one line deleted
        assert_eq!(hunks[0].new_lines, 1..1); // empty range = pure deletion
    }

    #[test]
    fn test_compute_line_hunks_modification() {
        let old = "line1\nold content\nline3\n";
        let new = "line1\nnew content\nline3\n";
        let hunks = compute_line_hunks(old, new);

        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_lines, 1..2); // one line removed
        assert_eq!(hunks[0].new_lines, 1..2); // one line added
    }

    #[test]
    fn test_word_level_changes() {
        let old = "The Histogram algorithm was originally ported from git and has since undergone significant optimization.";
        let new =
            "The Histogram algorithm, originally ported from git, has been extensively optimized.";
        let hunks = compute_line_hunks(&format!("{}\n", old), &format!("{}\n", new));

        assert_eq!(hunks.len(), 1);
        assert!(
            !hunks[0].old_inline_changes.is_empty(),
            "Should have old inline changes"
        );
        assert!(
            !hunks[0].new_inline_changes.is_empty(),
            "Should have new inline changes"
        );
    }

    #[test]
    fn test_identical_lines_no_hunks() {
        let text = "line1\nline2\nline3\n";
        let hunks = compute_line_hunks(text, text);
        assert_eq!(hunks.len(), 0, "Identical text should produce no hunks");
    }

    #[test]
    fn test_trailing_newline_difference() {
        // Text with and without trailing newline - should produce no hunks
        // because we normalize trailing newlines before diffing
        let old = "line1\nline2\nline3";
        let new = "line1\nline2\nline3\n";
        let hunks = compute_line_hunks(old, new);
        assert_eq!(
            hunks.len(),
            0,
            "Trailing newline difference should not produce hunks"
        );
    }

    #[test]
    fn test_trailing_whitespace_difference() {
        // Lines with trailing spaces - this IS a real content change
        let old = "line1\nline2  \nline3\n";
        let new = "line1\nline2\nline3\n";
        let hunks = compute_line_hunks(old, new);
        assert_eq!(hunks.len(), 1, "Trailing whitespace is a real change");
        assert_eq!(hunks[0].old_lines, 1..2);
        assert_eq!(hunks[0].new_lines, 1..2);
    }
    fn diff_of(old: &str, new: &str) -> DiffState {
        let mut base: crate::buffer::Buffer = old.parse().unwrap();
        DiffState::compute(base.render_snapshot(), old, new)
    }

    #[test]
    fn an_added_column_is_no_line_change() {
        let old = "Intro\n\n| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let new = "Intro\n\n| A | C | B |\n|---|---|---|\n| 1 | x | 2 |\n| 3 | y | 4 |\n";
        let d = diff_of(old, new);
        assert!(d.hunks.is_empty(), "{:?}", d.hunks);
        assert!(d.has_hunks(), "the column change still counts");
        let t = d.table_at_new_line(3).expect("table diff");
        assert!(t.is_added(1));
        assert_eq!(t.new_lines, 2..6);
        assert!(d.table_at_old_line(2).is_some());
    }

    #[test]
    fn rows_changed_with_a_column_and_text_around() {
        let old = "Intro\n\n| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nEnd\n";
        let new = "Intro changed\n\n| A | B | C |\n|---|---|---|\n| 1 | 2 | x |\n| 3 | 9 | y |\n| 5 | 6 | z |\n\nEnd\n";
        let d = diff_of(old, new);
        let spans: Vec<_> = d
            .hunks
            .iter()
            .map(|h| (h.old_lines.clone(), h.new_lines.clone()))
            .collect();
        // The intro line; row "3 | 4" modified (its own hunk, ghost right above it); row
        // "5 | 6" inserted after it.
        assert_eq!(spans, vec![(0..1, 0..1), (5..6, 5..7)], "{spans:?}");
        let h = &d.hunks[1];
        let new_line = "| 3 | 9 | y |";
        let marks: Vec<_> = h.new_inline_changes[0]
            .iter()
            .map(|c| &new_line[c.range.clone()])
            .collect();
        assert_eq!(marks, vec!["9"]);
        assert_eq!(d.ghost_lines_before(5), Some(5..6));
        assert!(d.is_addition(6));
        assert!(!d.is_addition(4));
    }

    #[test]
    fn a_deleted_row_before_a_modified_one_keeps_both_ghosts() {
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let new = "| A | B | C |\n|---|---|---|\n| 3 | 5 | y |\n";
        let d = diff_of(old, new);
        assert_eq!(d.ghost_lines_before(2), Some(2..4), "{:?}", d.hunks);
    }

    #[test]
    fn hunks_stay_ordered_and_sized() {
        let old = "a\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nb\nc\n";
        let new = "\n| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n\nc\n";
        let d = diff_of(old, new);
        let mut prev = (0, 0);
        for h in &d.hunks {
            assert!(
                h.old_lines.start >= prev.0 && h.new_lines.start >= prev.1,
                "{:?}",
                d.hunks
            );
            assert_eq!(h.old_inline_changes.len(), h.old_lines.len());
            assert_eq!(h.new_inline_changes.len(), h.new_lines.len());
            prev = (h.old_lines.end, h.new_lines.end);
        }
    }

    #[test]
    fn changes_are_runs_of_touching_hunks() {
        // Line 1 changed and line 2 deleted (one change), line 5 added, the last deleted.
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let new = "a\nB\nd\ne\nnew\nf\n";
        let d = diff_of(old, new);
        assert_eq!(d.change_starts(), vec![1, 4, 6]);
        assert_eq!(d.change_from(0, true), Some(1));
        assert_eq!(d.change_from(1, true), Some(4));
        assert_eq!(d.change_from(5, true), Some(6));
        // Past the last change, forward wraps to the first.
        assert_eq!(d.change_from(6, true), Some(1));
        // Back from inside a change: its own start; from the first change: wraps.
        assert_eq!(d.change_from(2, false), Some(1));
        assert_eq!(d.change_from(4, false), Some(1));
        assert_eq!(d.change_from(1, false), Some(6));
        assert!(diff_of(old, old).change_from(0, true).is_none());
    }

    #[test]
    fn a_column_changed_table_is_one_change() {
        let old = "Intro\n\n| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nEnd\n";
        let new = "Intro\n\n| A | C | B |\n|---|---|---|\n| 1 | x | 2 |\n| 3 | y | 4 |\n\nEnd!\n";
        let d = diff_of(old, new);
        assert_eq!(d.change_starts(), vec![2, 7]);
    }
}
