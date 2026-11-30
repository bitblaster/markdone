//! Structural diff of a Markdown table against its HEAD version: cells, not lines.
//!
//! A line diff sees every row of a table change as soon as a column is added or removed
//! (each row's text gains or loses a cell), or the table is padded differently. This
//! module aligns the two versions as grids instead:
//!
//! 1. columns are matched by header text and by the values they hold, in order, so an
//!    added or a deleted column shows as just that;
//! 2. body rows are matched on the cells of the columns both versions have (the padding
//!    ignored), so a row whose only change is the new or deleted column is unchanged;
//! 3. matched rows that still differ get a word diff per cell.
//!
//! The result is a [`TableDiff`] (the column mapping, for the renderer) and the table's
//! lines as [`RowOp`]s, which `diff` turns into ordinary hunks.

use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::table::{Align, TableInfo, TableRow};

/// A column of the diff view, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffColumn {
    /// In both versions: old and new column index.
    Kept { old: usize, new: usize },
    /// Only in the current version (its new column index).
    Added(usize),
    /// Only in HEAD (its old column index): shown as a ghost column.
    Deleted(usize),
}

/// A table whose columns changed: how its HEAD and current versions line up.
#[derive(Debug, Clone, PartialEq)]
pub struct TableDiff {
    /// The table's lines in HEAD and in the current text.
    pub old_lines: Range<usize>,
    pub new_lines: Range<usize>,
    /// Every column of either version, in display order (a deleted column where it was).
    pub columns: Vec<DiffColumn>,
    /// For each row of the current table (0 = header), the HEAD row it matches.
    pub new_to_old_row: Vec<Option<usize>>,
}

impl TableDiff {
    /// A column was added or deleted (else the line hunks say it all).
    pub fn has_column_changes(&self) -> bool {
        self.columns
            .iter()
            .any(|c| !matches!(c, DiffColumn::Kept { .. }))
    }

    /// Whether current column `new` is an added one.
    pub fn is_added(&self, new: usize) -> bool {
        self.columns.contains(&DiffColumn::Added(new))
    }

    /// The deleted columns as `(before, old)`: shown just before current column `before`
    /// (the column count for one past the last), holding HEAD column `old`.
    pub fn deleted(&self) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut next_new = 0;
        for c in &self.columns {
            match *c {
                DiffColumn::Kept { new, .. } | DiffColumn::Added(new) => next_new = new + 1,
                DiffColumn::Deleted(old) => out.push((next_new, old)),
            }
        }
        out
    }

    /// The current column HEAD column `old` is kept in, if any.
    pub fn new_col_of(&self, old: usize) -> Option<usize> {
        self.columns.iter().find_map(|c| match *c {
            DiffColumn::Kept { old: o, new } if o == old => Some(new),
            _ => None,
        })
    }
}

/// One line of a table pair, in line order on both sides. Line indices are absolute; the
/// inline ranges are byte ranges relative to the line's start.
#[derive(Debug, Clone, PartialEq)]
pub enum RowOp {
    Equal {
        old: usize,
        new: usize,
    },
    Delete(usize),
    Insert(usize),
    Modify {
        old: usize,
        new: usize,
        old_inline: Vec<Range<usize>>,
        new_inline: Vec<Range<usize>>,
    },
}

/// One version of a table: its text and how to find lines in it.
pub struct TableSide<'a> {
    pub text: &'a str,
    pub table: &'a TableInfo,
    /// Line index of a byte offset.
    pub line_of: &'a dyn Fn(usize) -> usize,
    /// Byte offset where a line starts.
    pub line_start: &'a dyn Fn(usize) -> usize,
}

/// A table row's cells as text.
struct Row<'a> {
    line: usize,
    cells: Vec<&'a str>,
    /// Each cell's content byte range, relative to the line start.
    ranges: Vec<Range<usize>>,
}

impl<'a> TableSide<'a> {
    fn row(&self, row: &TableRow) -> Row<'a> {
        let line = (self.line_of)(row.line.start);
        let start = (self.line_start)(line);
        let text = self.text;
        Row {
            line,
            cells: row
                .cells
                .iter()
                .map(|c| text.get(c.content.clone()).unwrap_or(""))
                .collect(),
            ranges: row
                .cells
                .iter()
                .map(|c| c.content.start.saturating_sub(start)..c.content.end.saturating_sub(start))
                .collect(),
        }
    }

    /// Header then body rows, if they sit on consecutive lines (header, delimiter,
    /// body) — the shape every table the parser reads has; anything else is left to
    /// the line diff.
    fn rows(&self) -> Option<(Vec<Row<'a>>, usize)> {
        let t = self.table;
        let rows: Vec<Row> = std::iter::once(&t.header)
            .chain(&t.body)
            .map(|r| self.row(r))
            .collect();
        let header = rows[0].line;
        let delim = (self.line_of)(t.delimiter_line.start);
        let consecutive = delim == header + 1
            && rows[1..]
                .iter()
                .enumerate()
                .all(|(i, r)| r.line == header + 2 + i);
        consecutive.then_some((rows, delim))
    }
}

/// Cell `c` of `row` (empty when the row is ragged).
fn cell<'a>(row: &Row<'a>, c: usize) -> &'a str {
    row.cells.get(c).copied().unwrap_or("")
}

/// The table's line range (header to last row).
pub fn table_lines(table: &TableInfo, line_of: &dyn Fn(usize) -> usize) -> Range<usize> {
    let first = line_of(table.header.line.start);
    first..table.last_line(line_of) + 1
}

/// Align `old` (HEAD) with `new` (current). `None` when a table isn't laid out as
/// consecutive rows (the line diff then handles it).
pub fn align(
    old: &TableSide,
    new: &TableSide,
    word_diff: impl Fn(&str, &str) -> (Vec<Range<usize>>, Vec<Range<usize>>),
) -> Option<(TableDiff, Vec<RowOp>)> {
    let (old_rows, old_delim) = old.rows()?;
    let (new_rows, new_delim) = new.rows()?;
    let ncols = |rows: &[Row], t: &TableInfo| {
        rows.iter()
            .map(|r| r.cells.len())
            .max()
            .unwrap_or(0)
            .max(t.ncols)
    };
    let columns = match_columns(
        &old_rows,
        &new_rows,
        ncols(&old_rows, old.table),
        ncols(&new_rows, new.table),
    );
    let kept: Vec<(usize, usize)> = columns
        .iter()
        .filter_map(|c| match *c {
            DiffColumn::Kept { old, new } => Some((old, new)),
            _ => None,
        })
        .collect();
    let key = |row: &Row<'_>, old_side: bool| {
        kept.iter()
            .map(|&(o, n)| cell(row, if old_side { o } else { n }).trim())
            .collect::<Vec<_>>()
            .join("\u{1f}")
    };
    // A matched pair: equal on the shared columns, or modified with the words per cell.
    let pair = |o: &Row, n: &Row| -> RowOp {
        if key(o, true) == key(n, false) {
            return RowOp::Equal {
                old: o.line,
                new: n.line,
            };
        }
        let mut old_inline = Vec::new();
        let mut new_inline = Vec::new();
        for &(oc, nc) in &kept {
            let (Some(or), Some(nr)) = (o.ranges.get(oc), n.ranges.get(nc)) else {
                // A cell missing on one side (ragged row): the other is all new / gone.
                if let Some(nr) = n.ranges.get(nc).filter(|r| !r.is_empty()) {
                    new_inline.push(nr.clone());
                }
                if let Some(or) = o.ranges.get(oc).filter(|r| !r.is_empty()) {
                    old_inline.push(or.clone());
                }
                continue;
            };
            let (dels, adds) = word_diff(cell(o, oc), cell(n, nc));
            old_inline.extend(
                dels.into_iter()
                    .map(|r| r.start + or.start..r.end + or.start),
            );
            new_inline.extend(
                adds.into_iter()
                    .map(|r| r.start + nr.start..r.end + nr.start),
            );
        }
        RowOp::Modify {
            old: o.line,
            new: n.line,
            old_inline,
            new_inline,
        }
    };

    let mut ops = Vec::with_capacity(old_rows.len().max(new_rows.len()) + 1);
    let mut new_to_old_row = vec![None; new_rows.len()];
    new_to_old_row[0] = Some(0);
    ops.push(pair(&old_rows[0], &new_rows[0]));
    // The delimiter row: an alignment change on a kept column is the only change worth
    // showing (its padding and an added column's dashes are not).
    let align_of = |t: &TableInfo, c: usize| t.aligns.get(c).copied().unwrap_or(Align::Left);
    let aligns_same = kept
        .iter()
        .all(|&(o, n)| align_of(old.table, o) == align_of(new.table, n));
    ops.push(if aligns_same {
        RowOp::Equal {
            old: old_delim,
            new: new_delim,
        }
    } else {
        RowOp::Modify {
            old: old_delim,
            new: new_delim,
            old_inline: Vec::new(),
            new_inline: Vec::new(),
        }
    });

    // Body rows: a line diff of the rows' shared-column keys.
    let old_body = &old_rows[1..];
    let new_body = &new_rows[1..];
    let join = |rows: &[Row], old_side: bool| {
        let mut s: String = rows
            .iter()
            .map(|r| key(r, old_side))
            .collect::<Vec<_>>()
            .join("\n");
        s.push('\n');
        s
    };
    let (old_keys, new_keys) = (join(old_body, true), join(new_body, false));
    let input = InternedInput::new(old_keys.as_str(), new_keys.as_str());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let (mut o, mut n) = (0usize, 0usize);
    let mut equal_until = |o: &mut usize, n: &mut usize, to_o: usize, ops: &mut Vec<RowOp>| {
        while *o < to_o {
            ops.push(RowOp::Equal {
                old: old_body[*o].line,
                new: new_body[*n].line,
            });
            new_to_old_row[*n + 1] = Some(*o + 1);
            *o += 1;
            *n += 1;
        }
    };
    let hunks: Vec<_> = diff.hunks().collect();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for h in &hunks {
        let (bs, be) = (h.before.start as usize, h.before.end as usize);
        let (as_, ae) = (h.after.start as usize, h.after.end as usize);
        equal_until(&mut o, &mut n, bs, &mut ops);
        // Pair the replaced rows by likeness (shared cells), not position: "3 | 4" edited
        // to "3 | 5" next to a deleted "1 | 2" stays one row.
        let row_sim = |i: usize, j: usize| {
            if kept.is_empty() {
                return 0.0;
            }
            let (or, nr) = (&old_body[bs + i], &new_body[as_ + j]);
            let same = kept
                .iter()
                .filter(|&&(oc, nc)| {
                    let v = cell(or, oc).trim();
                    !v.is_empty() && v == cell(nr, nc).trim()
                })
                .count();
            same as f32 / kept.len() as f32
        };
        for step in ordered_match(be - bs, ae - as_, row_sim) {
            match step {
                Step::Pair(i, j) => {
                    ops.push(pair(&old_body[bs + i], &new_body[as_ + j]));
                    pairs.push((as_ + j, bs + i));
                }
                Step::Old(i) => ops.push(RowOp::Delete(old_body[bs + i].line)),
                Step::New(j) => ops.push(RowOp::Insert(new_body[as_ + j].line)),
            }
        }
        o = be;
        n = ae;
    }
    let end = old_body.len();
    equal_until(&mut o, &mut n, end, &mut ops);
    for (nr, or) in pairs {
        new_to_old_row[nr + 1] = Some(or + 1);
    }

    let line_of_table = |side: &TableSide| table_lines(side.table, side.line_of);
    Some((
        TableDiff {
            old_lines: line_of_table(old),
            new_lines: line_of_table(new),
            columns,
            new_to_old_row,
        },
        ops,
    ))
}

/// How alike HEAD column `o` and current column `n` are: 1 for the same (non-empty)
/// header, plus the share of values they have in common.
fn column_similarity(old: &[Row], new: &[Row], o: usize, n: usize) -> f32 {
    let get = |rows: &[Row], r: usize, c: usize| cell(&rows[r], c).trim().to_string();
    let header = get(old, 0, o);
    let mut sim = if !header.is_empty() && header == get(new, 0, n) {
        1.0
    } else {
        0.0
    };
    let values = |rows: &[Row], c: usize| -> Vec<String> {
        let mut v: Vec<String> = (1..rows.len())
            .map(|r| get(rows, r, c))
            .filter(|s| !s.is_empty())
            .collect();
        v.sort();
        v
    };
    let (a, b) = (values(old, o), values(new, n));
    if !a.is_empty() && !b.is_empty() {
        // Multiset intersection of two sorted lists.
        let (mut i, mut j, mut common) = (0, 0, 0usize);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    common += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        sim += common as f32 / a.len().max(b.len()) as f32;
    }
    sim
}

/// Below this similarity two columns are not matched by content (they may still pair up
/// by position, see [`match_columns`]).
const MATCH_THRESHOLD: f32 = 0.5;

/// Largest `old × new` block [`ordered_match`] scores pair by pair.
const MAX_MATCH_CELLS: usize = 40_000;

/// One step of an [`ordered_match`], in order on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Old item `.0` and new item `.1` are the same item.
    Pair(usize, usize),
    /// Old item only (deleted).
    Old(usize),
    /// New item only (added).
    New(usize),
}

/// Match `a` old items with `b` new ones, keeping their order: the most similar
/// order-preserving pairing (pairs at least [`MATCH_THRESHOLD`] alike), then, between two
/// matched items (or the ends), the unmatched ones paired by position when both sides
/// have as many (an item that changed beyond recognition is still the same item, edited).
/// The rest are deleted (old ones first) or added.
fn ordered_match(a: usize, b: usize, sim: impl Fn(usize, usize) -> f32) -> Vec<Step> {
    // A huge replaced block (a whole long table rewritten): pair by position, as the line
    // diff does, rather than fill an `a × b` table on every keystroke.
    if a.saturating_mul(b) > MAX_MATCH_CELLS {
        let paired = a.min(b);
        let mut out: Vec<Step> = (0..paired).map(|i| Step::Pair(i, i)).collect();
        out.extend((paired..a).map(Step::Old));
        out.extend((paired..b).map(Step::New));
        return out;
    }
    let mut s = vec![vec![0f32; b]; a];
    for (i, row) in s.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = sim(i, j);
        }
    }
    // Weighted LCS.
    let mut dp = vec![vec![0f32; b + 1]; a + 1];
    for i in 1..=a {
        for j in 1..=b {
            let mut best = dp[i - 1][j].max(dp[i][j - 1]);
            let v = s[i - 1][j - 1];
            if v >= MATCH_THRESHOLD {
                best = best.max(dp[i - 1][j - 1] + v);
            }
            dp[i][j] = best;
        }
    }
    let mut anchors = Vec::new();
    let (mut i, mut j) = (a, b);
    while i > 0 && j > 0 {
        let v = s[i - 1][j - 1];
        if v >= MATCH_THRESHOLD && dp[i][j] == dp[i - 1][j - 1] + v {
            anchors.push((i - 1, j - 1));
            i -= 1;
            j -= 1;
        } else if dp[i][j] == dp[i - 1][j] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    anchors.reverse();

    let mut out = Vec::with_capacity(a.max(b));
    let gap = |out: &mut Vec<Step>, o: Range<usize>, n: Range<usize>| {
        if o.len() == n.len() {
            out.extend(o.zip(n).map(|(i, j)| Step::Pair(i, j)));
        } else {
            out.extend(o.map(Step::Old));
            out.extend(n.map(Step::New));
        }
    };
    let (mut o, mut n) = (0, 0);
    for (ao, an) in anchors {
        gap(&mut out, o..ao, n..an);
        out.push(Step::Pair(ao, an));
        o = ao + 1;
        n = an + 1;
    }
    gap(&mut out, o..a, n..b);
    out
}

/// Match HEAD's `oc` columns with the current `nc` (see [`ordered_match`]): an added or
/// deleted column shows as such, a renamed one stays the same column.
fn match_columns(old: &[Row], new: &[Row], oc: usize, nc: usize) -> Vec<DiffColumn> {
    ordered_match(oc, nc, |i, j| column_similarity(old, new, i, j))
        .into_iter()
        .map(|step| match step {
            Step::Pair(old, new) => DiffColumn::Kept { old, new },
            Step::Old(old) => DiffColumn::Deleted(old),
            Step::New(new) => DiffColumn::Added(new),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Buffer;

    /// Align the first table of `old` with the first of `new`.
    fn run(old: &str, new: &str) -> (TableDiff, Vec<RowOp>) {
        let mut ob: Buffer = old.parse().unwrap();
        let mut nb: Buffer = new.parse().unwrap();
        let os = ob.render_snapshot();
        let ns = nb.render_snapshot();
        let ot = &os.tables()[0];
        let nt = &ns.tables()[0];
        let starts = |s: &str| -> Vec<usize> {
            std::iter::once(0)
                .chain(s.match_indices('\n').map(|(i, _)| i + 1))
                .collect()
        };
        let (o_starts, n_starts) = (starts(old), starts(new));
        let o_line_of = |b: usize| o_starts.partition_point(|&s| s <= b) - 1;
        let n_line_of = |b: usize| n_starts.partition_point(|&s| s <= b) - 1;
        let o_start = |l: usize| o_starts[l];
        let n_start = |l: usize| n_starts[l];
        let o_side = TableSide {
            text: old,
            table: ot,
            line_of: &o_line_of,
            line_start: &o_start,
        };
        let n_side = TableSide {
            text: new,
            table: nt,
            line_of: &n_line_of,
            line_start: &n_start,
        };
        align(&o_side, &n_side, crate::diff::word_diff_ranges).unwrap()
    }

    fn no_changes(ops: &[RowOp]) -> bool {
        ops.iter().all(|op| matches!(op, RowOp::Equal { .. }))
    }

    #[test]
    fn an_added_column_leaves_the_rows_unchanged() {
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let new = "| A | New | B |\n|---|---|---|\n| 1 | x | 2 |\n| 3 | y | 4 |\n";
        let (td, ops) = run(old, new);
        assert_eq!(
            td.columns,
            vec![
                DiffColumn::Kept { old: 0, new: 0 },
                DiffColumn::Added(1),
                DiffColumn::Kept { old: 1, new: 2 },
            ]
        );
        assert!(no_changes(&ops), "{ops:?}");
        assert_eq!(td.new_to_old_row, vec![Some(0), Some(1), Some(2)]);
    }

    #[test]
    fn a_deleted_column_is_placed_where_it_was() {
        let old = "| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n";
        let new = "| A | C |\n|---|---|\n| 1 | 3 |\n";
        let (td, ops) = run(old, new);
        assert_eq!(td.deleted(), vec![(1, 1)]);
        assert!(td.has_column_changes());
        assert!(no_changes(&ops));
        assert_eq!(td.new_col_of(2), Some(1));
    }

    #[test]
    fn column_and_row_changes_together() {
        let old = "| Name | Age |\n|---|---|\n| Ann | 30 |\n| Bob | 41 |\n";
        let new = "| Name | City | Age |\n|---|---|---|\n| Ann | Rome | 31 |\n| Bob | Oslo | 41 |\n| Cy | Pisa | 7 |\n";
        let (td, ops) = run(old, new);
        assert!(td.is_added(1));
        // Header, delimiter, Bob equal; Ann modified (only her age); Cy inserted.
        assert!(matches!(ops[0], RowOp::Equal { .. }));
        assert!(matches!(ops[1], RowOp::Equal { .. }));
        let RowOp::Modify {
            old_inline,
            new_inline,
            ..
        } = &ops[2]
        else {
            panic!("{:?}", ops[2]);
        };
        let new_line = "| Ann | Rome | 31 |";
        assert_eq!(
            new_inline
                .iter()
                .map(|r| &new_line[r.clone()])
                .collect::<Vec<_>>(),
            vec!["31"]
        );
        assert_eq!(old_inline.len(), 1);
        assert!(matches!(ops[3], RowOp::Equal { .. }));
        assert!(matches!(ops[4], RowOp::Insert(4)));
        assert_eq!(td.new_to_old_row, vec![Some(0), Some(1), Some(2), None]);
    }

    #[test]
    fn padding_alone_is_no_change() {
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let new = "| A   | B    |\n|-----|------|\n| 1   | 2    |\n";
        let (td, ops) = run(old, new);
        assert!(!td.has_column_changes());
        assert!(no_changes(&ops));
    }

    #[test]
    fn a_renamed_column_with_new_values_is_the_same_column() {
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let new = "| A | Z |\n|---|---|\n| 1 | 9 |\n";
        let (td, _) = run(old, new);
        assert!(!td.has_column_changes(), "{:?}", td.columns);
    }

    #[test]
    fn an_alignment_change_shows_on_the_delimiter() {
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let new = "| A | B |\n|---|--:|\n| 1 | 2 |\n";
        let (_, ops) = run(old, new);
        assert!(matches!(ops[1], RowOp::Modify { .. }));
    }
}
