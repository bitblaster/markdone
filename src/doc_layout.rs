//! Document viewport: per-line Parley layouts stacked by a prefix-sum height
//! model, plus scroll (see MIGRATION-PLAN.md, Phase 3). Replaces gpui's `ListState`
//! (which gave virtualization + scroll-to-reveal for free) with hand-rolled math.
//!
//! The height model is the top defect surface the plan flags: `tops` has length
//! `n + 1` where `tops[i]` is the top y of line `i` and `tops[n]` is the bottom of
//! the last line. One off-by-one here misplaces everything below it, so the pure
//! prefix-sum + visible-range functions are unit-tested independent of any GPU.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use parley::{Affinity, Cluster, Cursor, PositionedLayoutItem};
use vello::Scene;
use vello::kurbo::{Affine, Rect, Stroke};
use vello::peniko::{Brush, Color, Fill};

use crate::buffer::RenderSnapshot;
use crate::consts::UI_LINE_HEIGHT;
use crate::diff::{DiffState, InlineChange, TableDiff};
use crate::editor::EditorTheme;
use crate::image_cache::{ImageCache, ImagePaint, ImageState, draw_paint};
use crate::inline::{
    GitHubContext, MathSpan, NakedUrl, RawGitHubMatch, StyledRegion, github_refs_to_styled_regions,
    naked_urls_to_styled_regions,
};
#[cfg(feature = "math")]
use crate::math;
#[cfg(feature = "mermaid")]
use crate::mermaid;
#[cfg(feature = "math")]
use crate::render::InlineMathRef;
use crate::render::{
    CalloutHeader, CellRender, ImageRef, InlineCheckboxRef, InlineImageRef, LineRender, TableCtx,
    build_cell_render, build_line_render,
};
use crate::segment_map::SegmentMap;
use crate::table::{
    Align, CellPos, RowKind, TableInfo, TableRow, cell_caret_range, cell_pos_at, cell_span, grid_ok,
};
use crate::text_engine::{
    StyleRun, TextEngine, display_range_selection, peniko_color, peniko_color_alpha,
};
use crate::validation::GitHubValidationCache;

/// A screen-space rectangle (device px), already offset by padding + scroll.
pub type ScreenRect = (f64, f64, f64, f64);

/// A borrowed view of the in-progress IME composition for `DocLayout::build`: the
/// composing `text` and its caret/selection `cursor` (byte offsets *within* `text`,
/// `None` = hidden caret). Spliced into the caret line at render time and drawn
/// underlined; never mutates the buffer.
pub struct PreeditView<'a> {
    pub text: &'a str,
    pub cursor: Option<(usize, usize)>,
}

/// GitHub autolink data threaded into layout so validated refs render as colored,
/// possibly-shortened links. Borrowed from `core::Editor` for the build call.
pub struct GithubRenderData<'a> {
    pub refs_by_line: &'a HashMap<usize, Vec<RawGitHubMatch>>,
    pub urls_by_line: &'a HashMap<usize, Vec<NakedUrl>>,
    pub cache: &'a GitHubValidationCache,
    pub context: Option<&'a GitHubContext>,
}

impl GithubRenderData<'_> {
    /// The extra styled regions (validated refs + naked URLs) for one line.
    fn extra_regions(&self, line: usize) -> Vec<StyledRegion> {
        let mut v = self
            .refs_by_line
            .get(&line)
            .map(|m| github_refs_to_styled_regions(m, self.cache))
            .unwrap_or_default();
        if let Some(urls) = self.urls_by_line.get(&line) {
            v.extend(naked_urls_to_styled_regions(urls, self.cache, self.context));
        }
        v
    }
}

/// Content hash identifying a laid-out line. Two lines with the same key produce
/// byte-identical Parley layouts, so a cache can skip re-shaping.
fn line_key(
    text: &str,
    scale: f32,
    font_size: f32,
    line_height: f32,
    max_advance: f32,
    runs: &[StyleRun],
    content_start: usize,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    scale.to_bits().hash(&mut h);
    font_size.to_bits().hash(&mut h);
    line_height.to_bits().hash(&mut h);
    max_advance.to_bits().hash(&mut h);
    // Same display text can have different content-start columns (real bullet vs a
    // literally-typed "• "), which change the hanging indent — so key on it.
    content_start.hash(&mut h);
    for r in runs {
        r.range.start.hash(&mut h);
        r.range.end.hash(&mut h);
        for c in r.color.components {
            c.to_bits().hash(&mut h);
        }
        (r.bold, r.italic, r.mono, r.underline, r.strikethrough).hash(&mut h);
    }
    h.finish()
}

/// A swept, content-addressed cache shared by the shell across rebuilds: values
/// keyed by a `u64` content hash and reset each frame via `begin`/`sweep`. `begin`
/// marks a new frame; every `get`/`set`/`get_or_build` records its key as used; and
/// `sweep` drops entries not touched that frame, so the cache stays bounded to the
/// current document (avoiding re-shaping unchanged lines every keystroke). `V` is
/// `Rc`-wrapped for the layout/render caches, so a hit is a refcount bump rather than
/// a deep copy of shaped glyphs or a `LineRender`.
pub struct SweptCache<V> {
    map: HashMap<u64, V>,
    used: HashSet<u64>,
}

// Manual `Default` (not derived) so it doesn't require `V: Default` — the maps are
// always default-constructible regardless of the value type.
impl<V> Default for SweptCache<V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            used: HashSet::new(),
        }
    }
}

impl<V: Clone> SweptCache<V> {
    pub fn new() -> Self {
        Self::default()
    }

    fn begin(&mut self) {
        self.used.clear();
    }

    fn get(&mut self, key: u64) -> Option<V> {
        let v = self.map.get(&key).cloned();
        if v.is_some() {
            self.used.insert(key);
        }
        v
    }

    fn get_or_build(&mut self, key: u64, build: impl FnOnce() -> V) -> V {
        self.used.insert(key);
        self.map.entry(key).or_insert_with(build).clone()
    }

    fn set(&mut self, key: u64, value: V) {
        self.used.insert(key);
        self.map.insert(key, value);
    }

    fn sweep(&mut self) {
        let used = &self.used;
        self.map.retain(|k, _| used.contains(k));
    }
}

/// Per-line Parley layout cache: skips re-shaping lines whose content + style is
/// unchanged.
pub type LineCache = SweptCache<Rc<parley::Layout<Brush>>>;

/// Key for the per-line render cache. Within one buffer `version`, line `line_idx`
/// has fixed text + tree context, so its `LineRender` depends only on whether the
/// cursor sits on it (`cursor_key` = the offset when on-line, else a sentinel — an
/// off-line render is cursor-independent). Lines carrying GitHub `extra_regions`
/// bypass the cache (those can change without a version bump, on validation).
/// Half-open range overlap: do `a` and `b` share at least one offset? (The reveal rule of
/// code blocks, mermaid and math blocks.)
fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn render_key(version: u64, line_idx: usize, cursor_key: usize) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    version.hash(&mut h);
    // A dictionary or a personal word changes which words are marked.
    #[cfg(feature = "app")]
    crate::spelling::generation().hash(&mut h);
    line_idx.hash(&mut h);
    cursor_key.hash(&mut h);
    h.finish()
}

/// The cursor's contribution to a line's render: the offset if the cursor is on the
/// line (markers/regions there stay revealed), else a sentinel. Matches the on-line
/// test in `build_line_render`.
fn cursor_key_for(range: &Range<usize>, cursor: usize) -> usize {
    let on = if range.start == range.end {
        cursor == range.start
    } else {
        cursor >= range.start && cursor <= range.end
    };
    if on { cursor } else { usize::MAX }
}

/// Per-line `LineRender` cache: skips the tree-sitter style queries + segment-map
/// build for lines whose render is unchanged — so cursor moves, scroll, and
/// async-validation rebuilds (which don't bump the buffer version) recompute only the
/// handful of lines that changed.
pub type RenderCache = SweptCache<Rc<LineRender>>;

/// Per-line measured *height* cache (device px, the real line only — ghost blocks are
/// added separately). Keyed by the same `render_key` as the render cache, so it holds
/// exact heights for lines materialized on any recent frame; un-materialized (head/tail
/// virtualized) lines read their height from here when present, falling back to the
/// char-count estimate. This is what lets the layout drop to O(visible) without the
/// scroll positions of already-seen regions drifting.
pub type HeightCache = SweptCache<f32>;

/// One shaped, wrapped table cell: its layout (drawing) plus the display↔buffer
/// `SegmentMap` and empty-cell caret landing, both used to hit-test a click inside the
/// cell. `None` for a ragged/missing cell.
struct CellSlot {
    layout: Rc<parley::Layout<Brush>>,
    map: SegmentMap,
    /// The cell's span between its pipes (content + padding): which cell a caret offset
    /// on this row belongs to.
    span: Range<usize>,
    /// Where the caret can be in this cell (see `table::cell_caret_range`).
    caret: Range<usize>,
    /// Display-byte ranges of the cell's inline-code spans, used to paint the translucent
    /// chip behind the code glyphs (mirrors body lines' `code_ranges`).
    code_ranges: Vec<Range<usize>>,
    /// Display-byte ranges of the cell's `==highlighted==` text.
    mark_ranges: Vec<Range<usize>>,
    /// Display-byte ranges of the cell's misspelled words (wavy underline).
    misspelled: Vec<Range<usize>>,
}
type CellLayout = Option<CellSlot>;
type GridLayouts = Vec<Vec<CellLayout>>;
/// One measured table cell (`None` for a missing cell): display text + style runs, the
/// cell's `SegmentMap`, and its empty-cell landing — carried from the column pre-pass to
/// the shaping pass. A full grid of them.
struct MeasuredCell {
    text: String,
    runs: Vec<StyleRun>,
    map: SegmentMap,
    span: Range<usize>,
    caret: Range<usize>,
    code_ranges: Vec<Range<usize>>,
    mark_ranges: Vec<Range<usize>>,
    misspelled: Vec<Range<usize>>,
}
type CellData = Option<MeasuredCell>;
type GridCells = Vec<Vec<CellData>>;

/// The cell holding the caret while it is in a grid table: drawn as raw source (its
/// markers visible) from its content start to `end`, which reaches past the content into
/// the trailing padding when the caret sits there (a space just typed after the text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActiveCell {
    pub pos: CellPos,
    pub end: usize,
}

/// The cell of `table` holding `cursor`, if the cursor's line is one of its rows.
fn active_cell(snapshot: &RenderSnapshot, table: &TableInfo, cursor: usize) -> Option<ActiveCell> {
    let rope = &snapshot.rope;
    let cursor = cursor.min(rope.len_bytes());
    let pos = cell_pos_at(table, rope, cursor)?;
    let cell = table.cell(pos)?;
    let end = if cell.content.start < cell.content.end {
        cell.content.end.max(cursor.min(cell_span(rope, cell).end))
    } else {
        cell.content.end
    };
    Some(ActiveCell { pos, end })
}

/// A grid-rendered table's geometry + shaped cells, cached once per edit and shared
/// (via `Rc`) by every row of the table. `col_x`/`col_w` are device px from the line
/// origin (before `pad_x`); `row_heights[0]` is the header, `row_heights[1 + i]` the
/// i-th body row; `row_layouts` is parallel (one shaped, wrapped cell layout per column,
/// `None` for a ragged/missing cell).
pub struct TableLayout {
    /// Left edge (device px, from the line origin) of each column's cell box.
    col_x: Vec<f32>,
    /// Content width (device px) available to each column's text (inside cell padding).
    col_w: Vec<f32>,
    aligns: Vec<Align>,
    /// Header then body row heights (device px), including vertical cell padding.
    row_heights: Vec<f32>,
    /// Grid height (device px) of the delimiter buffer-line. Zero: the delimiter row is
    /// not drawn in grid mode (the header's background fill already sets it apart), so the
    /// header sits directly above the first body row with no gap.
    delim_height: f32,
    /// Shaped cell layouts, parallel to `row_heights` rows × columns.
    row_layouts: GridLayouts,
    /// The caret's cell (outlined), when the caret is in this table.
    active: Option<CellPos>,
    /// Height (device px) of one text line, for the caret in an empty cell.
    line_h: f32,
    /// Git diff: the columns deleted since HEAD, drawn as ghost columns where they were
    /// (between the real ones, which `col_x` leaves room for).
    ghost_cols: Vec<GhostCol>,
    /// Git diff: the real columns added since HEAD (tinted).
    added_cols: Vec<usize>,
    /// Git diff: the current header line of the table diff this layout was built with
    /// (ghost rows of that table then sit their cells on these columns).
    diff_header: Option<usize>,
}

/// A deleted column of a grid table (git diff), shown in its old place: its box and
/// width (device px, like `col_x`/`col_w`, capped at [`GHOST_COL_MAX_W`]), and the HEAD
/// cell of each current row (`None` for a row added since, or a ragged one).
struct GhostCol {
    x: f32,
    w: f32,
    align: Align,
    /// The HEAD column it was.
    old_col: usize,
    cells: Vec<Option<Rc<parley::Layout<Brush>>>>,
}

impl GhostCol {
    /// Left edge of the glyphs of a `width`-wide layout in this column (as `text_x_for`).
    fn text_x(&self, width: f32, cell_pad_x: f32) -> f32 {
        let extra = (self.w - width).max(0.0);
        let shift = match self.align {
            Align::Left => 0.0,
            Align::Right => extra,
            Align::Center => extra / 2.0,
        };
        self.x + cell_pad_x + shift
    }
}

/// Widest a deleted (ghost) column of the git diff grows (logical px): past it, its text
/// wraps. It also takes at most [`GHOST_COL_MAX_SHARE`] of the table's width, so the
/// current columns keep most of the room.
const GHOST_COL_MAX_W: f32 = 160.0;
const GHOST_COL_MAX_SHARE: f32 = 0.3;

impl TableLayout {
    /// Row index into `row_heights`/`row_layouts` for a header/body kind (`None` for the
    /// delimiter, which has no cells).
    fn row_index(kind: RowKind) -> Option<usize> {
        match kind {
            RowKind::Header => Some(0),
            RowKind::Body(i) => Some(i + 1),
            RowKind::Delimiter => None,
        }
    }

    /// Height (device px) of the line playing `kind` in this table.
    fn height(&self, kind: RowKind) -> f32 {
        match Self::row_index(kind) {
            Some(r) => self.row_heights.get(r).copied().unwrap_or(0.0),
            None => self.delim_height,
        }
    }

    /// Left edge (device px, from the line origin) of the glyphs of cell `col` laid out
    /// as `slot`: past the cell padding, shifted by the column's alignment.
    fn text_x(&self, col: usize, slot: &CellSlot, cell_pad_x: f32) -> f32 {
        self.text_x_for(col, slot.layout.width(), cell_pad_x)
    }

    /// [`Self::text_x`] for any layout `width` wide in column `col`.
    fn text_x_for(&self, col: usize, width: f32, cell_pad_x: f32) -> f32 {
        let align = self.aligns.get(col).copied().unwrap_or(Align::Left);
        let extra = (self.col_w[col] - width).max(0.0);
        let shift = match align {
            Align::Left => 0.0,
            Align::Right => extra,
            Align::Center => extra / 2.0,
        };
        self.col_x[col] + cell_pad_x + shift
    }

    /// The column of the row playing `kind` whose cell holds buffer offset `off` (a pipe
    /// belongs to the cell on its left), with that cell.
    fn cell_holding(&self, kind: RowKind, off: usize) -> Option<(usize, &CellSlot)> {
        let row = self.row_layouts.get(Self::row_index(kind)?)?;
        let present = || {
            row.iter()
                .enumerate()
                .filter_map(|(c, s)| Some((c, s.as_ref()?)))
        };
        present()
            .find(|(_, slot)| off <= slot.span.end)
            .or_else(|| present().next_back())
    }

    /// Map a click at cell-local (`lx`, `ly`) (device px from the row's origin, i.e. past
    /// `pad_x` and the row's top) on the grid row playing `kind` to a buffer offset inside
    /// the clicked cell. Picks the column by `col_x` boundaries (clamping to the grid on
    /// either side), then hit-tests within the cell's own (possibly wrapped) layout →
    /// display offset → buffer offset via its `SegmentMap`; an empty cell lands just inside
    /// its opening pipe. Returns `None` for the (zero-height, caret-free) delimiter row.
    fn hit_test(
        &self,
        kind: RowKind,
        lx: f32,
        ly: f32,
        cell_pad_x: f32,
        cell_pad_y: f32,
    ) -> Option<usize> {
        let row_idx = Self::row_index(kind)?;
        let row = self.row_layouts.get(row_idx)?;
        let cols = self.col_x.len();
        if cols == 0 {
            return None;
        }
        let mut col = self
            .col_x
            .partition_point(|&cx| cx <= lx)
            .saturating_sub(1)
            .min(cols - 1);
        // Ragged row: clamp down to the last cell actually present in this row.
        while col > 0 && row.get(col).map(|c| c.is_none()).unwrap_or(true) {
            col -= 1;
        }
        let slot = row.get(col)?.as_ref()?;
        if slot.caret.is_empty() && slot.layout.width() <= 0.0 {
            return Some(slot.caret.start);
        }
        let local_x = (lx - self.text_x(col, slot, cell_pad_x)).max(0.0);
        let local_y = (ly - cell_pad_y).max(0.0);
        let display_off = Cursor::from_point(&slot.layout, local_x, local_y).index();
        let off = slot.map.display_to_buffer(display_off);
        Some(off.clamp(slot.caret.start, slot.caret.end.max(slot.caret.start)))
    }

    /// The caret rectangle (device px, relative to the row's origin) for buffer offset
    /// `off` on the row playing `kind`.
    fn caret_rect(
        &self,
        kind: RowKind,
        off: usize,
        caret_width: f32,
        cell_pad_x: f32,
        cell_pad_y: f32,
    ) -> Option<ScreenRect> {
        let (col, slot) = self.cell_holding(kind, off)?;
        let x = self.text_x(col, slot, cell_pad_x) as f64;
        let y = cell_pad_y as f64;
        if slot.layout.lines().next().is_none() {
            return Some((x, y, x + caret_width as f64, y + self.line_h as f64));
        }
        let display = slot.map.buffer_to_display(off);
        let cursor = Cursor::from_byte_index(&slot.layout, display, Affinity::Downstream);
        let bb = cursor.geometry(&slot.layout, caret_width);
        let (y0, mut y1) = (bb.y0 + y, bb.y1 + y);
        if y1 - y0 < 1.0 {
            y1 = y0 + self.line_h as f64;
        }
        Some((bb.x0 + x, y0, bb.x1 + x, y1))
    }

    /// Selection rectangles (device px, relative to the row's origin) for the part of
    /// `selection` inside each cell of the row playing `kind`.
    fn selection_rects(
        &self,
        kind: RowKind,
        selection: &Range<usize>,
        cell_pad_x: f32,
        cell_pad_y: f32,
    ) -> Vec<ScreenRect> {
        let mut rects = Vec::new();
        let Some(row) = Self::row_index(kind).and_then(|r| self.row_layouts.get(r)) else {
            return rects;
        };
        for (col, slot) in row.iter().enumerate() {
            let Some(slot) = slot else { continue };
            let s = selection.start.max(slot.caret.start);
            let e = selection.end.min(slot.caret.end);
            if s >= e {
                continue;
            }
            let ds = slot.map.buffer_to_display(s);
            let de = slot.map.buffer_to_display(e);
            if ds >= de {
                continue;
            }
            let x = self.text_x(col, slot, cell_pad_x) as f64;
            let y = cell_pad_y as f64;
            let sel = display_range_selection(&slot.layout, ds..de);
            for (bb, _) in sel.geometry(&slot.layout) {
                rects.push((bb.x0 + x, bb.y0 + y, bb.x1 + x, bb.y1 + y));
            }
        }
        rects
    }
}

/// Per-table grid-layout cache: keyed on `(version, block start, scale, font, width)`,
/// swept each frame like the other caches. `Rc`-wrapped so every row of one table shares
/// one build and a cache hit is a refcount bump.
pub type TableCache = SweptCache<Rc<TableLayout>>;

/// Horizontal / vertical padding (logical px) inside a table cell.
const TABLE_CELL_PAD_X: f32 = 8.0;
const TABLE_CELL_PAD_Y: f32 = 4.0;
/// Cell border width (logical px).
const TABLE_BORDER: f32 = 1.0;
/// A single column may grow to this multiple of its equal share of the width before it
/// is capped (wider content then wraps within the column).
const TABLE_COL_CAP_FACTOR: f32 = 2.5;
/// Whether a table is small enough to grid-render (else it renders as raw pipe text).
fn table_grid_ok(t: &TableInfo) -> bool {
    grid_ok(t)
}

/// Content hash keying a `TableLayout`: same text + width + font ⇒ identical grid. Keyed
/// on the table's own bytes (NOT the buffer version) so an edit elsewhere in the document
/// is a cache hit — only the table you're actually editing rebuilds its grid. This is the
/// difference between O(1) and re-measuring every cell of every table on every keystroke.
fn table_key(
    content_hash: u64,
    block_start: usize,
    scale: f32,
    font_size: f32,
    max_advance: f32,
    active: Option<ActiveCell>,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content_hash.hash(&mut h);
    active.hash(&mut h);
    // A dictionary or a personal word changes which words are marked.
    #[cfg(feature = "app")]
    crate::spelling::generation().hash(&mut h);
    block_start.hash(&mut h);
    scale.to_bits().hash(&mut h);
    font_size.to_bits().hash(&mut h);
    max_advance.to_bits().hash(&mut h);
    h.finish()
}

/// Hash of what a table diff adds to a table's layout: its column mapping and the HEAD
/// table the ghost columns come from.
fn table_diff_hash(d: &DiffState, td: &TableDiff) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    td.columns.hash(&mut h);
    td.new_to_old_row.hash(&mut h);
    td.new_lines.start.hash(&mut h);
    if let Some((ot, _)) = d.old_snapshot.table_row_at_line(td.old_lines.start) {
        table_content_hash(&d.old_snapshot, &ot.block).hash(&mut h);
    }
    h.finish() | 1
}

/// Hash of a table block's source bytes — its layout-affecting content.
fn table_content_hash(snapshot: &RenderSnapshot, block: &Range<usize>) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let rope = &snapshot.rope;
    let end = block.end.min(rope.len_bytes());
    if block.start < end {
        for chunk in rope
            .slice(rope.byte_to_char(block.start)..rope.byte_to_char(end))
            .chunks()
        {
            chunk.hash(&mut h);
        }
    }
    h.finish()
}

/// Measure a table's column widths (a per-cell pre-pass), then re-lay each cell wrapped
/// to its column to get row heights, returning the full `TableLayout`. Columns are capped
/// at a multiple of their equal share and, if the total still overflows `max_advance`,
/// scaled down proportionally so the grid always fits the content width.
fn build_table_layout(
    engine: &mut TextEngine,
    snapshot: &RenderSnapshot,
    theme: &EditorTheme,
    table: &TableInfo,
    line_styles: &[Vec<StyledRegion>],
    params: &LayoutParams,
    max_advance: f32,
    active: Option<ActiveCell>,
    ghost: Option<(&DiffState, &TableDiff)>,
) -> TableLayout {
    let LayoutParams {
        scale,
        base_font_size,
        line_height,
        fg,
        ..
    } = *params;
    let ncols = table.ncols.max(1);
    let cell_pad_x = TABLE_CELL_PAD_X * scale;
    let cell_pad_y = TABLE_CELL_PAD_Y * scale;
    let border = TABLE_BORDER * scale;
    let n_lines = snapshot.line_count();

    // Build every cell's (text, runs) once — header cells get a bold base run under
    // their content colors. Cells absent (ragged rows) stay `None`.
    let rows: Vec<&TableRow> = std::iter::once(&table.header)
        .chain(table.body.iter())
        .collect();
    let mut grid: GridCells = Vec::with_capacity(rows.len());
    let mut natural = vec![0f32; ncols];
    let mut header_w = vec![0f32; ncols];
    for (r, row) in rows.iter().enumerate() {
        let line_idx = snapshot
            .rope
            .byte_to_line(row.line.start)
            .min(n_lines.saturating_sub(1));
        let empty: Vec<StyledRegion> = Vec::new();
        let styles = line_styles.get(line_idx).unwrap_or(&empty);
        let is_header = r == 0;
        let mut rowdata = Vec::with_capacity(ncols);
        // Ragged rows have fewer cells than `ncols`, so index rather than iterate cells.
        #[allow(clippy::needless_range_loop)]
        for c in 0..ncols {
            match row.cells.get(c) {
                Some(cell) => {
                    // The caret's cell shows its source, up to the caret if it sits past
                    // the text (in the trailing padding).
                    let (range, reveal) = match active {
                        Some(a) if a.pos == (CellPos { row: r, col: c }) => {
                            (cell.content.start..a.end, true)
                        }
                        _ => (cell.content.clone(), false),
                    };
                    let CellRender {
                        text,
                        mut runs,
                        map,
                        code_ranges,
                        mark_ranges,
                        misspelled,
                    } = build_cell_render(snapshot, theme, range, styles, reveal);
                    if is_header {
                        bold_header_cell(&text, &mut runs, fg);
                    }
                    let w = engine
                        .build_line(&text, scale, base_font_size, line_height, fg, None, &runs)
                        .width();
                    natural[c] = natural[c].max(w);
                    if is_header {
                        header_w[c] = w;
                    }
                    rowdata.push(Some(MeasuredCell {
                        text,
                        runs,
                        map,
                        span: cell_span(&snapshot.rope, cell),
                        caret: cell_caret_range(&snapshot.rope, cell),
                        code_ranges,
                        mark_ranges,
                        misspelled,
                    }));
                }
                None => rowdata.push(None),
            }
        }
        grid.push(rowdata);
    }

    // Git diff: the deleted columns' HEAD cells for each current row, measured.
    let ghost_src = ghost
        .map(|(d, td)| measure_ghost_columns(engine, d, td, theme, params, rows.len()))
        .unwrap_or_default();
    let all_cols = (ncols + ghost_src.len()) as f32;
    let overhead = all_cols * 2.0 * cell_pad_x + (all_cols + 1.0) * border;
    let avail = (max_advance - overhead).max(1.0);
    let ghost_w: Vec<f32> = ghost_src
        .iter()
        .map(|g| {
            g.natural
                .min(GHOST_COL_MAX_W * scale)
                .min(avail * GHOST_COL_MAX_SHARE)
                .max(1.0)
        })
        .collect();
    let col_w = fit_columns(
        &natural,
        &header_w,
        (avail - ghost_w.iter().sum::<f32>()).max(1.0),
    );

    // Column x-origins (prefix sum of box widths + border), the ghost columns in their
    // old places between the real ones.
    let mut col_x = Vec::with_capacity(ncols);
    let mut ghost_x = vec![0f32; ghost_src.len()];
    let mut x = border;
    for c in 0..=ncols {
        for (g, src) in ghost_src.iter().enumerate() {
            if src.before == c {
                ghost_x[g] = x;
                x += ghost_w[g] + 2.0 * cell_pad_x + border;
            }
        }
        if let Some(&w) = col_w.get(c) {
            col_x.push(x);
            x += w + 2.0 * cell_pad_x + border;
        }
    }
    let mut ghost_cols: Vec<GhostCol> = ghost_src
        .iter()
        .enumerate()
        .map(|(g, src)| GhostCol {
            x: ghost_x[g],
            w: ghost_w[g],
            align: src.align,
            old_col: src.old_col,
            cells: Vec::with_capacity(rows.len()),
        })
        .collect();

    // Re-lay each cell wrapped to its column width, tracking the tallest cell per row.
    let mut row_layouts: GridLayouts = Vec::with_capacity(rows.len());
    let mut row_heights = Vec::with_capacity(rows.len());
    for (r, rowdata) in grid.into_iter().enumerate() {
        let mut layouts = Vec::with_capacity(ncols);
        let mut max_h = 0f32;
        for (g, src) in ghost_src.iter().enumerate() {
            let cell = src
                .cells
                .get(r)
                .and_then(|c| c.as_ref())
                .map(|(text, runs)| {
                    Rc::new(engine.build_line(
                        text,
                        scale,
                        base_font_size,
                        line_height,
                        fg,
                        Some(ghost_w[g]),
                        runs,
                    ))
                });
            if let Some(l) = &cell {
                max_h = max_h.max(l.height());
            }
            ghost_cols[g].cells.push(cell);
        }
        for (c, cell) in rowdata.into_iter().enumerate() {
            match cell {
                Some(MeasuredCell {
                    text,
                    runs,
                    map,
                    span,
                    caret,
                    code_ranges,
                    mark_ranges,
                    misspelled,
                }) => {
                    let layout = Rc::new(engine.build_line(
                        &text,
                        scale,
                        base_font_size,
                        line_height,
                        fg,
                        Some(col_w[c].max(1.0)),
                        &runs,
                    ));
                    max_h = max_h.max(layout.height());
                    layouts.push(Some(CellSlot {
                        layout,
                        map,
                        span,
                        caret,
                        code_ranges,
                        mark_ranges,
                        misspelled,
                    }));
                }
                None => layouts.push(None),
            }
        }
        // An empty row still gets one line's height so the grid never collapses to 0.
        if max_h <= 0.0 {
            max_h = base_font_size * line_height * scale;
        }
        row_heights.push(max_h + 2.0 * cell_pad_y);
        row_layouts.push(layouts);
    }

    TableLayout {
        col_x,
        col_w,
        aligns: table.aligns.clone(),
        row_heights,
        delim_height: 0.0,
        row_layouts,
        active: active.map(|a| a.pos),
        line_h: base_font_size * line_height * scale,
        ghost_cols,
        added_cols: ghost.map_or_else(Vec::new, |(_, td)| {
            (0..ncols).filter(|&c| td.is_added(c)).collect()
        }),
        diff_header: ghost.map(|(_, td)| td.new_lines.start),
    }
}

/// A deleted column's HEAD cells, measured (see [`measure_ghost_columns`]).
struct GhostColumnSource {
    /// Shown just before this current column.
    before: usize,
    old_col: usize,
    align: Align,
    /// Widest cell (device px, unwrapped).
    natural: f32,
    /// Display text and runs of the HEAD cell of each current row.
    cells: Vec<Option<(String, Vec<StyleRun>)>>,
}

/// The deleted columns of table diff `td`, each with the HEAD cell of every one of the
/// current table's `nrows` rows (header first): the cell of the HEAD row that row
/// matches, styled as in HEAD (the header bold).
fn measure_ghost_columns(
    engine: &mut TextEngine,
    d: &DiffState,
    td: &TableDiff,
    theme: &EditorTheme,
    params: &LayoutParams,
    nrows: usize,
) -> Vec<GhostColumnSource> {
    let LayoutParams {
        scale,
        base_font_size,
        line_height,
        fg,
        ..
    } = *params;
    let old = &d.old_snapshot;
    let Some((ot, _)) = old.table_row_at_line(td.old_lines.start) else {
        return Vec::new();
    };
    let deleted = td.deleted();
    let mut out = Vec::with_capacity(deleted.len());
    for (before, old_col) in deleted {
        let mut natural = 0f32;
        let mut cells = Vec::with_capacity(nrows);
        for r in 0..nrows {
            let old_row = td.new_to_old_row.get(r).copied().flatten();
            let row = old_row.and_then(|or| {
                if or == 0 {
                    Some(&ot.header)
                } else {
                    ot.body.get(or - 1)
                }
            });
            let Some(cell) = row.and_then(|row| row.cells.get(old_col)) else {
                cells.push(None);
                continue;
            };
            let line = old.rope.byte_to_line(cell.content.start);
            let styles = old.tree_styles_for_line(line);
            let CellRender { text, mut runs, .. } =
                build_cell_render(old, theme, cell.content.clone(), &styles, false);
            if old_row == Some(0) {
                bold_header_cell(&text, &mut runs, fg);
            }
            let w = engine
                .build_line(&text, scale, base_font_size, line_height, fg, None, &runs)
                .width();
            natural = natural.max(w);
            cells.push(Some((text, runs)));
        }
        out.push(GhostColumnSource {
            before,
            old_col,
            align: ot.aligns.get(old_col).copied().unwrap_or(Align::Left),
            natural,
            cells,
        });
    }
    out
}

/// Content widths (device px) of a grid table's columns, from each column's natural width
/// (its widest cell) and its header's width, to fit `avail`. Each column is capped at a
/// multiple of the equal share. When the set overflows, the columns shrink in proportion
/// to how far they exceed their header, so a header that fits stays on one line (a short
/// column such as "Choice" next to long ones isn't squeezed to "Choi|ce"); only when even
/// the headers don't fit does every column shrink in proportion.
fn fit_columns(natural: &[f32], header: &[f32], avail: f32) -> Vec<f32> {
    let cap = (avail / natural.len().max(1) as f32) * TABLE_COL_CAP_FACTOR;
    let mut w: Vec<f32> = natural.iter().map(|&x| x.min(cap).max(1.0)).collect();
    let sum: f32 = w.iter().sum();
    if sum <= avail {
        return w;
    }
    // A hair over the header's width, so rounding can't wrap its last letter.
    let floor: Vec<f32> = w
        .iter()
        .zip(header)
        .map(|(&x, &h)| (h + 1.0).min(x))
        .collect();
    let floor_sum: f32 = floor.iter().sum();
    if floor_sum < avail {
        // `sum > avail > floor_sum`, so the shrinkable part is positive.
        let s = (avail - floor_sum) / (sum - floor_sum);
        for (x, f) in w.iter_mut().zip(&floor) {
            *x = f + (*x - f) * s;
        }
    } else {
        let s = avail / sum;
        for x in &mut w {
            *x *= s;
        }
    }
    w
}

/// Estimated row heights (device px) of a grid table, without shaping: header first, then
/// the body rows. Mirrors [`build_table_layout`] — natural column widths, the per-column
/// cap, the proportional shrink to fit, each cell wrapped in its column, the tallest cell
/// per row plus padding — with each text's width taken as `chars × k` (the calibrated
/// average advance; the editor font is monospaced, so this is close). Off-screen table
/// lines then count close to their real height, instead of the one-row text estimate a
/// many-column table of long cells is far taller than.
fn estimate_table_rows(
    snapshot: &RenderSnapshot,
    table: &TableInfo,
    k: f32,
    min_row: f32,
    scale: f32,
    max_advance: f32,
) -> Vec<f32> {
    let ncols = table.ncols.max(1);
    let cell_pad_x = TABLE_CELL_PAD_X * scale;
    let cell_pad_y = TABLE_CELL_PAD_Y * scale;
    let border = TABLE_BORDER * scale;
    let width_of = |cell: &crate::table::TableCell| {
        let text = snapshot.rope.byte_slice(cell.content.clone());
        text.len_chars() as f32 * k
    };
    let rows: Vec<&TableRow> = std::iter::once(&table.header)
        .chain(table.body.iter())
        .collect();
    let mut natural = vec![0f32; ncols];
    for row in &rows {
        for (c, cell) in row.cells.iter().enumerate().take(ncols) {
            natural[c] = natural[c].max(width_of(cell));
        }
    }
    let mut header_w = vec![0f32; ncols];
    for (c, cell) in table.header.cells.iter().enumerate().take(ncols) {
        header_w[c] = width_of(cell);
    }
    let overhead = ncols as f32 * 2.0 * cell_pad_x + (ncols as f32 + 1.0) * border;
    let avail = (max_advance - overhead).max(1.0);
    let col_w = fit_columns(&natural, &header_w, avail);
    rows.iter()
        .map(|row| {
            let lines = row
                .cells
                .iter()
                .enumerate()
                .take(ncols)
                .map(|(c, cell)| wrapped_rows(width_of(cell), col_w[c], k))
                .fold(1.0f32, f32::max);
            lines * min_row + 2.0 * cell_pad_y
        })
        .collect()
}

/// Estimated visual rows of a text `text_w` px wide wrapped at `width`, without shaping.
/// Wrapping breaks between words, so each row but the last ends short of `width` by about
/// half a word: the usable width is shrunk by [`WRAP_SLACK_CHARS`] average advances `k`.
fn wrapped_rows(text_w: f32, width: f32, k: f32) -> f32 {
    if text_w <= width {
        return 1.0;
    }
    let usable = (width - WRAP_SLACK_CHARS * k).max(width * 0.5);
    (text_w / usable).ceil()
}

/// Average wasted width at the end of a word-wrapped row, in characters (see
/// [`wrapped_rows`]).
const WRAP_SLACK_CHARS: f32 = 1.5;

/// Inline boxes (and their draws) for a line's task checkboxes: a square of about the
/// text's cap height plus a bit, in device px. Parley sits an inline box on the baseline;
/// the draw drops it slightly so it straddles the baseline the way a checkbox beside text
/// does.
fn resolve_inline_checkboxes(
    checkboxes: &[InlineCheckboxRef],
    font_size: f32,
    scale: f32,
) -> (Vec<(usize, f32, f32)>, Vec<InlineImageDraw>) {
    let side = (font_size * scale * 0.85).round().max(8.0);
    let drop = (side * 0.15).round();
    checkboxes
        .iter()
        .map(|c| {
            (
                (c.display_offset, side, side),
                InlineImageDraw {
                    brush: None,
                    baseline_offset: drop,
                    checkbox: (!c.ghost).then_some(c.checked),
                    spacer: c.ghost,
                },
            )
        })
        .unzip()
}

/// Vertical padding (logical px) above and below an image block.
const IMG_VPAD: f32 = 8.0;
/// Block height (logical px) reserved for a loading/failed image placeholder.
const IMG_PLACEHOLDER_H: f32 = 120.0;
/// Placeholder box size (logical px) reserved inline for an image that hasn't loaded
/// yet (or failed) — small, since the real size is unknown until decode.
const INLINE_IMG_PLACEHOLDER_W: f32 = 80.0;
const INLINE_IMG_PLACEHOLDER_H: f32 = 20.0;

/// A standalone image to paint on a line: `alt` text plus a load-state-specific payload.
/// A fenced code block drawn as a box behind lines `first..=last`, with its language as a
/// label at the top right (`None` while the raw fences are shown, or with no info string).
struct CodeBox {
    first: usize,
    last: usize,
    lang: Option<String>,
}

struct ImageBlock {
    alt: String,
    kind: ImageBlockKind,
}

enum ImageBlockKind {
    /// `dest_*` are device px on screen; `nat_*` are the paint's native size (bitmap
    /// pixels, or a vector's logical units — see `LoadedImage::native_size`); the draw
    /// transform scales `dest/nat`.
    Loaded {
        paint: ImagePaint,
        nat_w: f32,
        nat_h: f32,
        dest_w: f32,
        dest_h: f32,
    },
    Loading,
    /// Failed render/load; `reason` is a short error (mermaid/LaTeX syntax) shown in the box.
    Failed {
        reason: Option<Arc<str>>,
    },
}

/// Draw data for one inline image, indexed by its Parley inline-box `id`. The box's
/// on-line position + size come from the laid-out `PositionedInlineBox`; this carries
/// only what's needed to paint there — the brush + intrinsic pixel size for a loaded
/// image, or `None` for a loading/failed/absent placeholder rect.
struct InlineImageDraw {
    /// `(paint, nat_w, nat_h)` for a loaded image; `None` paints a placeholder box.
    brush: Option<(ImagePaint, f32, f32)>,
    /// Device-px to shift the drawn image DOWN from its laid-out box position. Parley
    /// bottom-aligns an inline box to the text baseline; math has content below the
    /// baseline (descenders), so its image is shifted down by its descent to sit the
    /// math baseline on the text baseline. `0.0` for ordinary images.
    baseline_offset: f32,
    /// A task checkbox to paint in the box instead of an image: `Some(checked)`.
    checkbox: Option<bool>,
    /// The box only takes up room: nothing is painted in it.
    spacer: bool,
}

/// Inline git-diff decorations for one real line (added-line bg + word ranges).
#[derive(Default)]
struct LineDiff {
    is_addition: bool,
    /// Display byte ranges of word-level additions within the line.
    inline: Vec<Range<usize>>,
    /// Grid table row: the word-level additions per column, as display byte ranges
    /// within each cell's layout (the line's own text is hidden, so `inline` is unused).
    cells: Vec<Vec<Range<usize>>>,
}

/// A deleted (ghost) line, rendered from the HEAD snapshot above the buffer line
/// it was removed before. Inert: not in the hit-test/cursor index.
struct Ghost {
    height: f32,
    body: GhostBody,
}

enum GhostBody {
    /// The line's text, with the display byte ranges of its word-level deletions.
    Text {
        layout: Box<parley::Layout<Brush>>,
        inline: Vec<Range<usize>>,
    },
    /// A deleted row of a grid table, drawn as cells instead of raw pipe text.
    Row(GhostRow),
}

/// A deleted table row: its cells laid out on a grid table's columns, so it lines up
/// with the rows around it.
struct GhostRow {
    /// Whose columns the cells sit in (`col_x`, `col_w`, `aligns`): the current table,
    /// or the HEAD one when the column count changed.
    grid: Rc<TableLayout>,
    header: bool,
    /// One cell per column of `grid` (`None` for a ragged/missing cell).
    cells: Vec<Option<GhostCell>>,
    /// One cell per ghost (deleted) column of `grid`.
    ghost_cells: Vec<Option<GhostCell>>,
}

struct GhostCell {
    layout: parley::Layout<Brush>,
    /// Display byte ranges of word-level deletions within the cell.
    inline: Vec<Range<usize>>,
}

/// The four translucent inline-diff colors, baked from the theme at build time.
struct DiffColors {
    added_bg: Color,
    added_inline: Color,
    deleted_bg: Color,
    deleted_inline: Color,
}

/// Stable per-frame layout constants: padding and font in logical px, plus the doc's
/// horizontal region (`content_x0`/`content_w`), `scale`, and the theme foreground baked
/// to a `Color`. Bundled so `DocLayout::build` isn't a wall of `f32`s; all are fixed for a
/// given surface and theme. Viewport state (`measure_to_y`) is deliberately kept a
/// separate arg.
pub struct LayoutParams {
    /// Left edge (device px) of the document region within the surface. `0.0` unless a
    /// panel (e.g. the outline) claims a strip; the body centers within
    /// `[content_x0, content_x0 + content_w]` and every glyph/caret/hit-test inherits it.
    pub content_x0: f32,
    /// Width (device px) of the document region — the surface width minus any panel inset.
    pub content_w: f32,
    pub scale: f32,
    pub pad_x: f32,
    pub pad_top: f32,
    pub pad_bottom: f32,
    pub base_font_size: f32,
    pub line_height: f32,
    pub fg: Color,
    /// Maximum body width (logical px), centered in the region; `None` = the full width.
    pub max_content_width: Option<f32>,
}

/// Build the ghost (deleted) lines that render above buffer line `new_line`,
/// laying out each from the HEAD snapshot. `usize::MAX` cursor keeps every marker
/// hidden in ghosts (the cursor is never "on" a ghost line).
/// Max ghost (deleted) lines shaped per block. A huge deletion only *shapes* the lines
/// nearest the real line (the ones that can be on screen); the rest contribute estimated
/// height only — bounds per-frame shaping regardless of deletion size.
const GHOST_SHAPE_CAP: usize = 300;

/// Cheap estimate (no shaping) of a deletion hunk's block height above `new_line`:
/// deleted-line count × body row height. Used for off-screen (virtualized) lines.
fn estimate_ghost_height(diff: Option<&DiffState>, new_line: usize, min_row: f32) -> f32 {
    diff.and_then(|d| d.ghost_lines_before(new_line))
        .map(|r| r.len() as f32 * min_row)
        .unwrap_or(0.0)
}

/// Whether the block spanning buffer bytes `block` (a mermaid/math block shown rendered)
/// has a git change in its source: one of its lines added or modified, or deleted lines
/// hanging above one of them. Its ghosts and added-line tints aren't drawn while it is
/// rendered, so the change bar is all that shows it.
#[cfg_attr(not(any(feature = "mermaid", feature = "math")), allow(dead_code))]
fn block_has_changes(
    diff: Option<&DiffState>,
    snapshot: &RenderSnapshot,
    block: &Range<usize>,
) -> bool {
    let Some(d) = diff else {
        return false;
    };
    if block.is_empty() {
        return false;
    }
    let first = snapshot.rope.byte_to_line(block.start);
    let last = snapshot.rope.byte_to_line(block.end - 1);
    (first..=last).any(|l| d.is_addition(l) || d.ghost_lines_before(l).is_some())
}

/// Build the ghost (deleted) lines that render above buffer line `new_line`. Returns the
/// shaped ghosts (bottom-aligned to the real line by the draw pass) and the block's TOTAL
/// height — shaped rows plus the estimated height of any lines beyond `GHOST_SHAPE_CAP`.
///
/// A deleted row of a grid table is laid out as cells on `grid`'s columns — the grid
/// table the hunk sits in (or ends just after) in the buffer — so it lines up with the
/// rows around it; see [`build_ghost_table_row`].
#[allow(clippy::too_many_arguments)]
fn build_ghosts_before(
    engine: &mut TextEngine,
    diff: Option<&DiffState>,
    new_line: usize,
    theme: &EditorTheme,
    params: &LayoutParams,
    max_advance: f32,
    min_row: f32,
    grid: Option<&Rc<TableLayout>>,
    table_cache: &mut TableCache,
) -> (Vec<Ghost>, f32) {
    let LayoutParams {
        scale,
        base_font_size,
        line_height,
        fg,
        ..
    } = *params;
    let Some(d) = diff else {
        return (Vec::new(), 0.0);
    };
    let Some(old_range) = d.ghost_lines_before(new_line) else {
        return (Vec::new(), 0.0);
    };
    let old = &d.old_snapshot;
    // Shape only the last GHOST_SHAPE_CAP lines (nearest the real line, most likely on
    // screen); estimate the height of the earlier ones.
    let count = old_range.len();
    let shape_from = old_range.start + count.saturating_sub(GHOST_SHAPE_CAP);
    let mut block_height = (shape_from - old_range.start) as f32 * min_row;
    let mut out = Vec::new();
    for old_line in shape_from..old_range.end {
        if old_line >= old.line_count() {
            break;
        }
        if let Some(ghost) = build_ghost_table_row(
            engine,
            d,
            old_line,
            theme,
            params,
            max_advance,
            grid,
            table_cache,
        ) {
            block_height += ghost.height;
            out.push(ghost);
            continue;
        }
        // Only the few visible ghost lines need styling, so compute per line instead
        // of bucketing the entire HEAD snapshot on every rebuild.
        let styles = old.tree_styles_for_line(old_line);
        let lr = build_line_render(
            old,
            old_line,
            theme,
            base_font_size,
            usize::MAX,
            &styles,
            &[],
            None,
            &[],
            &[],
            None,
        );
        let layout = engine.build_line_hanging(
            &lr.text,
            scale,
            lr.font_size,
            line_height,
            fg,
            Some(max_advance),
            &lr.runs,
            lr.content_start,
            &[],
        );
        let line_start = old.line_markers(old_line).range.start;
        let inline = d
            .old_inline_changes(old_line)
            .map(|changes| map_changes_to_display(&lr.map, line_start, changes))
            .unwrap_or_default();
        block_height += layout.height();
        out.push(Ghost {
            height: layout.height(),
            body: GhostBody::Text {
                layout: Box::new(layout),
                inline,
            },
        });
    }
    (out, block_height)
}

/// A deleted line that was a header or body row of a grid table in HEAD, laid out as a
/// table row: each cell shaped (styled as in the table, the header bold) and wrapped to
/// its column of `grid`, the word-level deletions mapped into each cell. When `grid` is
/// missing or has a different column count (a column was added or removed), the HEAD
/// table's own columns are used instead. `None` for any other line — including the
/// delimiter row, which has no height in the grid: its raw text stays visible so an
/// alignment change still shows.
#[allow(clippy::too_many_arguments)]
fn build_ghost_table_row(
    engine: &mut TextEngine,
    d: &DiffState,
    old_line: usize,
    theme: &EditorTheme,
    params: &LayoutParams,
    max_advance: f32,
    grid: Option<&Rc<TableLayout>>,
    table_cache: &mut TableCache,
) -> Option<Ghost> {
    let LayoutParams {
        scale,
        base_font_size,
        line_height,
        fg,
        ..
    } = *params;
    let old = &d.old_snapshot;
    let (table, kind) = old
        .table_row_at_line(old_line)
        .filter(|(t, _)| table_grid_ok(t))?;
    let row = match kind {
        RowKind::Header => &table.header,
        RowKind::Body(r) => table.body.get(r)?,
        RowKind::Delimiter => return None,
    };
    let ncols = table.ncols.max(1);
    // A table whose columns changed (git diff): its old rows sit on the current grid
    // built for that diff, each cell in the column it is kept in or in its ghost column.
    let td = d.table_at_old_line(old_line);
    let fits = |g: &&Rc<TableLayout>| match td {
        Some(td) => g.diff_header == Some(td.new_lines.start),
        None => g.col_x.len() == ncols && g.ghost_cols.is_empty(),
    };
    let grid = match grid.filter(fits) {
        Some(g) => g.clone(),
        None => {
            let key = table_key(
                table_content_hash(old, &table.block),
                table.block.start,
                scale,
                base_font_size,
                max_advance,
                None,
            );
            table_cache.get_or_build(key, || {
                // Styles only for the table's own lines: the rest of HEAD isn't needed.
                let mut styles = vec![Vec::new(); old.line_count()];
                for r in std::iter::once(&table.header).chain(&table.body) {
                    let l = old.rope.byte_to_line(r.line.start);
                    if let Some(s) = styles.get_mut(l) {
                        *s = old.tree_styles_for_line(l);
                    }
                }
                Rc::new(build_table_layout(
                    engine,
                    old,
                    theme,
                    table,
                    &styles,
                    params,
                    max_advance,
                    None,
                    None,
                ))
            })
        }
    };
    let header = matches!(kind, RowKind::Header);
    let styles = old.tree_styles_for_line(old_line);
    let line_start = old.line_byte_range(old_line).start;
    let changes = d.old_inline_changes(old_line).unwrap_or(&[]);
    let mut max_h = 0f32;
    // HEAD cell `old_col` of the row, laid out `width` wide.
    let mut cell_of = |old_col: Option<usize>, width: f32| {
        let cell = row.cells.get(old_col?)?;
        let CellRender {
            text,
            mut runs,
            map,
            ..
        } = build_cell_render(old, theme, cell.content.clone(), &styles, false);
        if header {
            bold_header_cell(&text, &mut runs, fg);
        }
        let layout = engine.build_line(
            &text,
            scale,
            base_font_size,
            line_height,
            fg,
            Some(width.max(1.0)),
            &runs,
        );
        max_h = max_h.max(layout.height());
        let inline = cell_changes_to_display(&map, &cell.content, line_start, changes);
        Some(GhostCell { layout, inline })
    };
    // The HEAD column shown in current column `c` (none in an added one).
    let old_col = |c: usize| match td.filter(|_| grid.diff_header.is_some()) {
        Some(td) => td.columns.iter().find_map(|col| match *col {
            crate::diff::DiffColumn::Kept { old, new } if new == c => Some(old),
            _ => None,
        }),
        None => Some(c),
    };
    let cells: Vec<Option<GhostCell>> = grid
        .col_w
        .iter()
        .enumerate()
        .map(|(c, &w)| cell_of(old_col(c), w))
        .collect();
    let ghost_cells: Vec<Option<GhostCell>> = grid
        .ghost_cols
        .iter()
        .map(|g| cell_of(Some(g.old_col), g.w))
        .collect();
    if max_h <= 0.0 {
        max_h = base_font_size * line_height * scale;
    }
    Some(Ghost {
        height: max_h + 2.0 * TABLE_CELL_PAD_Y * scale,
        body: GhostBody::Row(GhostRow {
            grid,
            header,
            cells,
            ghost_cells,
        }),
    })
}

/// Bold a whole header cell under its content's own runs (which still win their spans).
fn bold_header_cell(text: &str, runs: &mut Vec<StyleRun>, fg: Color) {
    if !text.is_empty() {
        let mut base = StyleRun::new(0..text.len(), fg);
        base.bold = true;
        runs.insert(0, base);
    }
}

/// The part of a line's word-level changes that falls in one table cell, as non-empty
/// display ranges of the cell. `changes` are relative to `line_start`; `content` is the
/// cell's buffer range and `map` its segment map. A change running across a pipe is
/// clipped to the cell.
fn cell_changes_to_display(
    map: &SegmentMap,
    content: &Range<usize>,
    line_start: usize,
    changes: &[InlineChange],
) -> Vec<Range<usize>> {
    changes
        .iter()
        .filter_map(|ch| {
            let s = (line_start + ch.range.start).max(content.start);
            let e = (line_start + ch.range.end).min(content.end);
            let dr = (s < e).then(|| map.buffer_range_to_display(s..e))?;
            (!dr.is_empty()).then_some(dr)
        })
        .collect()
}

/// Map line-relative inline-change byte ranges through a line's segment map into
/// non-empty display ranges. `base` is the line's buffer start byte.
fn map_changes_to_display(
    map: &SegmentMap,
    base: usize,
    changes: &[InlineChange],
) -> Vec<Range<usize>> {
    changes
        .iter()
        .filter_map(|c| {
            let dr = map.buffer_range_to_display(base + c.range.start..base + c.range.end);
            (!dr.is_empty()).then_some(dr)
        })
        .collect()
}

/// Build the image block for a standalone image and its device-px block height (used
/// as the line height). Fits to `content_w`, preserving aspect: an image at least as
/// wide as the body fills the full content width; a narrower one keeps its intrinsic
/// size (never upscaled). Height follows from the aspect — no cap, so wide/landscape
/// images aren't shrunk below the body width. Loading/failed states get a placeholder.
fn build_image_block(
    images: &ImageCache,
    img: &ImageRef,
    content_w: f32,
    scale: f32,
    vpad: f32,
) -> (ImageBlock, f32) {
    match images.get(&img.url) {
        Some(ImageState::Loaded(loaded)) => {
            // Intrinsic (logical display) size in device px (×scale). For SVG this is
            // the vector's logical size, decoupled from the supersampled raster dims.
            let iw = loaded.display_w * scale;
            let ih = loaded.display_h * scale;
            let dw = iw.min(content_w);
            let dh = if iw > 0.0 { ih * dw / iw } else { 0.0 };
            let (nat_w, nat_h) = loaded.native_size();
            let block = ImageBlock {
                alt: img.alt.clone(),
                kind: ImageBlockKind::Loaded {
                    paint: loaded.paint.clone(),
                    nat_w,
                    nat_h,
                    dest_w: dw,
                    dest_h: dh,
                },
            };
            (block, dh + 2.0 * vpad)
        }
        Some(ImageState::Failed(reason)) => (
            ImageBlock {
                alt: img.alt.clone(),
                kind: ImageBlockKind::Failed { reason },
            },
            IMG_PLACEHOLDER_H * scale,
        ),
        // Pixels evicted to save memory: a placeholder at the image's exact fitted size,
        // so the line keeps its height (no scroll jump) until the reload lands.
        Some(ImageState::Evicted {
            display_w,
            display_h,
        }) => {
            let iw = display_w * scale;
            let ih = display_h * scale;
            let dw = iw.min(content_w);
            let dh = if iw > 0.0 { ih * dw / iw } else { 0.0 };
            (
                ImageBlock {
                    alt: img.alt.clone(),
                    kind: ImageBlockKind::Loading,
                },
                dh + 2.0 * vpad,
            )
        }
        // Loading, or not yet spawned: a pending placeholder box.
        Some(ImageState::Loading) | None => (
            ImageBlock {
                alt: img.alt.clone(),
                kind: ImageBlockKind::Loading,
            },
            IMG_PLACEHOLDER_H * scale,
        ),
    }
}

/// Resolve a line's inline images to `(inline_boxes, draws)`: for each, the box size to
/// reserve in the layout (natural device size, shrunk to fit `max_advance`) and its draw
/// spec. Loading/failed/absent images get a small fixed placeholder box. Every referenced
/// URL is collected into `image_urls` (deduped) so the load pass fetches it.
fn resolve_inline_images(
    inline_images: &[InlineImageRef],
    images: &ImageCache,
    image_urls: &mut Vec<String>,
    max_advance: f32,
    scale: f32,
) -> (Vec<(usize, f32, f32)>, Vec<InlineImageDraw>) {
    let mut inline_boxes: Vec<(usize, f32, f32)> = Vec::new();
    let draws: Vec<InlineImageDraw> = inline_images
        .iter()
        .map(|ii| {
            if !image_urls.iter().any(|u| u == &ii.url) {
                image_urls.push(ii.url.clone());
            }
            let (w, h, draw) = match images.get(&ii.url) {
                Some(ImageState::Loaded(loaded)) => {
                    let mut w = loaded.display_w * scale;
                    let mut h = loaded.display_h * scale;
                    if w > max_advance && w > 0.0 {
                        h *= max_advance / w;
                        w = max_advance;
                    }
                    let (nat_w, nat_h) = loaded.native_size();
                    let brush = Some((loaded.paint.clone(), nat_w, nat_h));
                    (
                        w,
                        h,
                        InlineImageDraw {
                            brush,
                            baseline_offset: 0.0,
                            checkbox: None,
                            spacer: false,
                        },
                    )
                }
                // Evicted: reserve the loaded size so the line doesn't reflow.
                Some(ImageState::Evicted {
                    display_w,
                    display_h,
                }) => {
                    let mut w = display_w * scale;
                    let mut h = display_h * scale;
                    if w > max_advance && w > 0.0 {
                        h *= max_advance / w;
                        w = max_advance;
                    }
                    (
                        w,
                        h,
                        InlineImageDraw {
                            brush: None,
                            baseline_offset: 0.0,
                            checkbox: None,
                            spacer: false,
                        },
                    )
                }
                _ => (
                    INLINE_IMG_PLACEHOLDER_W * scale,
                    INLINE_IMG_PLACEHOLDER_H * scale,
                    InlineImageDraw {
                        brush: None,
                        baseline_offset: 0.0,
                        checkbox: None,
                        spacer: false,
                    },
                ),
            };
            inline_boxes.push((ii.display_offset, w, h));
            draw
        })
        .collect();
    (inline_boxes, draws)
}

/// Resolve a line's inline `$…$` math spans to `(inline_boxes, draws)`, mirroring
/// [`resolve_inline_images`]. Each span's `(latex, size, color)` becomes a [`math::MathJob`]
/// keyed into the shared image cache; a loaded render supplies the box size + a
/// `baseline_offset` (its descent below the math baseline, so it sits on the text baseline),
/// and loading/failed spans get a placeholder box. Jobs are collected into `math_sources`
/// (deduped) for the shell to render off-thread.
#[cfg(feature = "math")]
fn resolve_inline_math(
    inline_math: &[InlineMathRef],
    images: &ImageCache,
    math_sources: &mut Vec<(String, math::MathJob)>,
    font_px: f32,
    fg: (f32, f32, f32),
    max_advance: f32,
    scale: f32,
) -> (Vec<(usize, f32, f32)>, Vec<InlineImageDraw>) {
    let mut inline_boxes: Vec<(usize, f32, f32)> = Vec::new();
    let draws: Vec<InlineImageDraw> = inline_math
        .iter()
        .map(|im| {
            let job = math::MathJob {
                latex: im.latex.clone(),
                display: false,
                font_px,
                scale,
                fg,
            };
            let key = math::key_for(&job);
            if !math_sources.iter().any(|(k, _)| k == &key) {
                math_sources.push((key.clone(), job));
            }
            let (w, h, draw) = match images.get(&key) {
                Some(ImageState::Loaded(loaded)) => {
                    let mut w = loaded.display_w * scale;
                    let mut h = loaded.display_h * scale;
                    // Descent (px below the math baseline) → shift the image down so the
                    // math baseline lands on the text baseline Parley aligns the box to.
                    let mut descent =
                        (loaded.display_h - loaded.baseline.unwrap_or(loaded.display_h)) * scale;
                    if w > max_advance && w > 0.0 {
                        let s = max_advance / w;
                        w = max_advance;
                        h *= s;
                        // The whole box (descent included) shrinks by `s`, else the baseline
                        // shift over-shoots for math clamped to the wrap width.
                        descent *= s;
                    }
                    let (nat_w, nat_h) = loaded.native_size();
                    let brush = Some((loaded.paint.clone(), nat_w, nat_h));
                    (
                        w,
                        h,
                        InlineImageDraw {
                            brush,
                            baseline_offset: descent,
                            checkbox: None,
                            spacer: false,
                        },
                    )
                }
                _ => (
                    INLINE_IMG_PLACEHOLDER_W * scale,
                    INLINE_IMG_PLACEHOLDER_H * scale,
                    InlineImageDraw {
                        brush: None,
                        baseline_offset: 0.0,
                        checkbox: None,
                        spacer: false,
                    },
                ),
            };
            inline_boxes.push((im.display_offset, w, h));
            draw
        })
        .collect();
    (inline_boxes, draws)
}

/// Splice an in-progress IME `preedit` string into a line's display `text` at display
/// byte `caret_disp`, returning the new text plus the shifted style runs with an added
/// underline run over the composition span. Runs starting at/after the caret shift right
/// by `preedit.len()` (the caret sits between clusters, so a straddling run is rare and
/// the same shift keeps it aligned). Pure (no layout) so it's unit-testable headlessly.
fn splice_preedit(
    text: &str,
    runs: &[StyleRun],
    caret_disp: usize,
    preedit: &str,
    fg: Color,
) -> (String, Vec<StyleRun>) {
    let spliced_text = format!("{}{}{}", &text[..caret_disp], preedit, &text[caret_disp..]);
    let shift = preedit.len();
    let mut spliced_runs: Vec<StyleRun> = runs
        .iter()
        .map(|r| {
            let mut r = r.clone();
            if r.range.start >= caret_disp {
                r.range = r.range.start + shift..r.range.end + shift;
            }
            r
        })
        .collect();
    // Underline the composition; keep it mono so metrics match the body (stable caret math).
    let mut under = StyleRun::new(caret_disp..caret_disp + shift, fg);
    under.underline = true;
    under.mono = true;
    spliced_runs.push(under);
    (spliced_text, spliced_runs)
}

/// Prefix-sum tops for `heights`: `out[0] = pad_top`, `out[i+1] = out[i] +
/// heights[i]`. Length is `heights.len() + 1`.
fn compute_tops(heights: &[f32], pad_top: f32) -> Vec<f32> {
    let mut tops = Vec::with_capacity(heights.len() + 1);
    let mut y = pad_top;
    tops.push(y);
    for &h in heights {
        y += h;
        tops.push(y);
    }
    tops
}

/// Extra device px measured past the viewport bottom so gentle wheel-scrolling stays
/// on materialized lines before a rebuild extends the range.
const MEASURE_OVERSCAN_PX: f32 = 800.0;
/// Extra lines materialized past the cursor line (so scroll-to-cursor lands on a real
/// layout even when the cursor briefly outruns the scroll position).
const MEASURE_OVERSCAN_LINES: usize = 30;

/// The 11 parallel per-line output vectors accumulated by `DocLayout::build`, kept in
/// one struct so a placeholder row (hidden line or image-block anchor) is a single
/// `push_placeholder` call instead of 11 hand-aligned pushes — the "add a field, forget
/// a vector" hazard. Destructured into `DocLayout`'s fields at construction.
struct Bands {
    heights: Vec<f32>,
    layouts: Vec<Rc<parley::Layout<Brush>>>,
    renders: Vec<Rc<LineRender>>,
    line_ranges: Vec<Range<usize>>,
    line_diffs: Vec<LineDiff>,
    ghosts: Vec<Vec<Ghost>>,
    ghost_height: Vec<f32>,
    quote_bars: Vec<Vec<f32>>,
    image_blocks: Vec<Option<ImageBlock>>,
    inline_draws: Vec<Vec<InlineImageDraw>>,
    table_lines: Vec<Option<(Rc<TableLayout>, RowKind)>>,
    empty_layout: Rc<parley::Layout<Brush>>,
    empty_render: Rc<LineRender>,
}

impl Bands {
    fn new(
        n: usize,
        empty_layout: Rc<parley::Layout<Brush>>,
        empty_render: Rc<LineRender>,
    ) -> Self {
        Bands {
            heights: Vec::with_capacity(n),
            layouts: Vec::with_capacity(n),
            renders: Vec::with_capacity(n),
            line_ranges: Vec::with_capacity(n),
            line_diffs: Vec::with_capacity(n),
            ghosts: Vec::with_capacity(n),
            ghost_height: Vec::with_capacity(n),
            quote_bars: Vec::with_capacity(n),
            image_blocks: Vec::with_capacity(n),
            inline_draws: Vec::with_capacity(n),
            table_lines: Vec::with_capacity(n),
            empty_layout,
            empty_render,
        }
    }

    /// A non-materialized row: a hidden line (`height` 0, `image_block` None) or an
    /// image-block anchor (its block height + `Some(block)`). Everything else empty.
    fn push_placeholder(
        &mut self,
        height: f32,
        range: Range<usize>,
        image_block: Option<ImageBlock>,
    ) {
        self.heights.push(height);
        self.layouts.push(self.empty_layout.clone());
        self.renders.push(self.empty_render.clone());
        self.line_ranges.push(range);
        self.line_diffs.push(LineDiff::default());
        self.ghosts.push(Vec::new());
        self.ghost_height.push(0.0);
        self.quote_bars.push(Vec::new());
        self.image_blocks.push(image_block);
        self.inline_draws.push(Vec::new());
        self.table_lines.push(None);
    }
}

pub struct DocLayout {
    layouts: Vec<Rc<parley::Layout<Brush>>>,
    /// Per-line render results (shared with the RenderCache via `Rc`), parallel to
    /// `layouts`. Their `.map` is the display↔buffer map for cursor/click math.
    renders: Vec<Rc<LineRender>>,
    /// Per-line buffer byte ranges (incl. trailing newline), parallel to `layouts`.
    line_ranges: Vec<Range<usize>>,
    /// Per-line inline git-diff decorations, parallel to `layouts`.
    line_diffs: Vec<LineDiff>,
    /// Ghost (deleted) lines rendered *above* each real line, parallel to `layouts`.
    ghosts: Vec<Vec<Ghost>>,
    /// Per-line standalone-image block, parallel to `layouts`. `Some` overrides the
    /// line's height with the image (or placeholder) block and is painted by
    /// `draw_images`; `None` for ordinary lines.
    image_blocks: Vec<Option<ImageBlock>>,
    /// Per-line inline-image draw data, parallel to `layouts`. Each inner vec is indexed
    /// by the Parley inline-box `id` (= its order on the line). Empty for lines without
    /// inline images.
    inline_draws: Vec<Vec<InlineImageDraw>>,
    /// Distinct image URLs across the materialized lines, for the shell to kick off
    /// loads (diffed against the shared cache).
    image_urls: Vec<String>,
    /// `(cache key, source)` of each materialized mermaid diagram, for the shell to
    /// kick off off-thread rendering (mirrors `image_urls`).
    #[cfg(feature = "mermaid")]
    mermaid_sources: Vec<(String, mermaid::MermaidJob)>,
    /// `(cache key, job)` of each materialized math render (block + inline), for the shell
    /// to kick off off-thread rendering.
    #[cfg(feature = "math")]
    math_sources: Vec<(String, math::MathJob)>,
    /// Vertical padding (device px) above/below an image block, and the placeholder
    /// box colors — baked from `scale`/theme at build so the draw pass is self-contained.
    img_vpad: f32,
    img_label_size: f32,
    image_border: Color,
    image_bg: Color,
    /// Background chip painted behind inline `code` spans.
    code_bg: Color,
    /// The marker-pen background of `==highlighted==` text.
    mark_bg: Color,
    /// Fenced code blocks drawn as boxes (see `draw_code_blocks`), and their baked chrome
    /// (device px + theme colors).
    code_boxes: Vec<CodeBox>,
    code_box_bg: Color,
    /// Task checkbox colors: the filled box, its check mark, an empty box's border.
    checkbox_on: Color,
    checkbox_mark: Color,
    checkbox_border: Color,
    /// The wavy underline of misspelled words: its color and stroke width (device px).
    misspelled_color: Color,
    misspelled_width: f32,
    /// The caret's buffer offset when the layout was built: the misspelled word it sits
    /// right after (being typed) in a table cell isn't underlined.
    caret: usize,
    code_box_pad: f32,
    code_label_size: f32,
    code_label_color: Color,
    /// Per-line grid-table row, parallel to `layouts`. `Some((layout, kind))` means the
    /// line renders as a table row (its text layout is empty); `None` otherwise.
    table_lines: Vec<Option<(Rc<TableLayout>, RowKind)>>,
    /// Baked table chrome (device px + theme colors) for the grid draw path.
    table_cell_pad_x: f32,
    table_cell_pad_y: f32,
    table_border: f32,
    table_border_color: Color,
    table_bg: Color,
    table_header_bg: Color,
    /// Outline of the caret's cell.
    table_active_border: Color,
    /// Per-line x-offsets (from the line origin) of each blockquote gutter rule, parallel
    /// to `layouts`. Empty for non-quote lines. Painted as continuous vertical rects.
    quote_bars: Vec<Vec<f32>>,
    /// Total ghost-block height above each real line, parallel to `layouts`.
    ghost_height: Vec<f32>,
    /// Deleted (ghost) rows at the very end of the document — a deletion hunk anchored
    /// past the last line, which has no host line to hang above. Drawn below the last
    /// real line; without this, trailing deletions (esp. with no final newline) vanish.
    trailing_ghosts: Vec<Ghost>,
    trailing_ghost_height: f32,
    /// Anchor lines (ascending) of the rendered mermaid/math blocks with a git change in
    /// their source: the change bar runs the full height of the rendered block.
    changed_blocks: Vec<usize>,
    /// Top y of each line's *ghost block*; the real line begins at
    /// `tops[i] + ghost_height[i]`. Length `layouts.len() + 1`. Device px.
    tops: Vec<f32>,
    /// The materialized (fully laid-out) band is `[measured_start, measured_count)`.
    /// Lines outside it are height-estimated placeholders. `measured_start` is 0 and
    /// `measured_count` is `line_count()` when the whole document was laid out.
    measured_start: usize,
    measured_count: usize,
    /// `(line, display byte offset)` of the IME composition caret within the spliced
    /// caret line, when a preedit is active. Drives the drawn caret + candidate popup.
    preedit_caret: Option<(usize, usize)>,
    diff_colors: DiffColors,
    /// Width (device px) and color of the painted blockquote gutter rules.
    quote_bar_width: f32,
    quote_bar_color: Color,
    pub scroll_y: f32,
    /// Right edge of the document region in device px (`content_x0 + content_w`, the
    /// surface width unless a panel claims a strip). Full-width diff row backgrounds fill
    /// to here so they stop at the panel edge, not the window edge.
    width: f32,
    pad_top: f32,
    pad_bottom: f32,
    pad_x: f32,
}

impl DocLayout {
    /// Lay out every line of `snapshot` at the current width. `pad_*`/`font_size`
    /// are logical px; `scale` converts to device px (matching the layouts).
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        engine: &mut TextEngine,
        cache: &mut LineCache,
        render_cache: &mut RenderCache,
        height_cache: &mut HeightCache,
        table_cache: &mut TableCache,
        version: u64,
        snapshot: &RenderSnapshot,
        theme: &EditorTheme,
        diff: Option<&DiffState>,
        github: Option<&GithubRenderData>,
        images: &ImageCache,
        cursor_offset: usize,
        params: &LayoutParams,
        // In-progress IME composition to splice into the caret line (render-only; no
        // buffer mutation). `None` outside composition and on the headless snapshot path.
        preedit: Option<&PreeditView>,
        // Materialize (fully lay out) a band of lines around the scroll anchor: from
        // `anchor_line - overscan` downward until the materialized height covers
        // `viewport_h` + overscan on both sides. Lines above and below the band are
        // cheaply height-*estimated* (head/tail virtualization) — O(visible) regardless
        // of scroll depth. `anchor_line = 0` + `viewport_h = f32::INFINITY` lays out the
        // whole document (the headless/first-open path).
        anchor_line: usize,
        viewport_h: f32,
        // Sorted, disjoint line ranges to collapse to zero height (heading folds). Hidden
        // lines are skipped: never materialized, `heights[i] = 0`, so the prefix-sum `tops`
        // ties across them and the whole virtualization stack excludes them for free.
        folds: &[Range<usize>],
        // The current selection (collapsed = an empty range at the caret). A mermaid fold
        // reveals its raw source whenever the selection OVERLAPS it, so a highlight dragged
        // through the diagram shows (and copies) the source, and reveal doesn't flip-flop as
        // the drag head enters/leaves.
        selection: &Range<usize>,
        // Inline `$…$` math spans per line (empty when the `math` feature is off).
        math_spans: &HashMap<usize, Vec<MathSpan>>,
    ) -> Self {
        let LayoutParams {
            content_x0,
            content_w,
            scale,
            pad_x,
            pad_top,
            pad_bottom,
            base_font_size,
            line_height,
            fg,
            max_content_width,
        } = *params;
        // Cap the body width for readability and center it *within the content region*
        // `[content_x0, content_x0 + content_w]`: the left margin is the base padding,
        // widened to a centering inset once the region exceeds MAX_CONTENT_WIDTH plus that
        // padding. `left` is the draw origin and both margins for `max_advance`; because
        // caret/hit-test/draw all read `self.pad_x = left`, shrinking/shifting the region
        // moves them for free.
        let inset = max_content_width.map_or(0.0, |w| (content_w - w * scale).max(0.0) / 2.0);
        let left = content_x0 + inset.max(pad_x * scale);
        let max_advance = (content_w - 2.0 * (left - content_x0)).max(1.0);
        // Right edge of the doc region (stored as `self.width`), captured before the local
        // `content_w` below is rebound to the image content width (= max_advance).
        let content_right = content_x0 + content_w;
        let n = snapshot.line_count();
        cache.begin();
        render_cache.begin();
        height_cache.begin();
        table_cache.begin();
        // Off-screen height estimate: average glyph advance (device px/char) from one
        // unwrapped sample line, and the body row height. Predicts soft-wrap row count
        // from a line's byte length without laying it out (see writ-virtualization-plan).
        let cal_text = "the quick brown fox jumps over the lazy dog and then runs along";
        let cal = engine.build_line(cal_text, scale, base_font_size, line_height, fg, None, &[]);
        let k = (cal.width() / cal_text.chars().count().max(1) as f32).max(0.1);
        let min_row = base_font_size * line_height * scale;
        let cursor_line = snapshot
            .rope
            .byte_to_line(cursor_offset.min(snapshot.rope.len_bytes()));
        // Line-based table membership (start of the cursor's line), matching
        // `build_line_render`'s reveal predicate so cache keys agree at row edges.
        let cursor_line_start = snapshot.line_byte_range(cursor_line).start;
        // Shared placeholders for estimated (un-laid-out) lines. They're never drawn or
        // cursor-queried (only visible lines are, and those are always materialized), so
        // an empty layout / identity render is safe; `Rc::clone` keeps it O(1).
        let empty_layout: Rc<parley::Layout<Brush>> = Rc::new(parley::Layout::new());
        let empty_render: Rc<LineRender> = Rc::new(LineRender {
            text: String::new(),
            font_size: base_font_size,
            runs: Vec::new(),
            map: SegmentMap::identity("", 0).1,
            content_start: 0,
            quote_bar_bytes: Vec::new(),
            is_hr: false,
            image: None,
            code_ranges: Vec::new(),
            mark_ranges: Vec::new(),
            inline_images: Vec::new(),
            inline_math: Vec::new(),
            inline_checkboxes: Vec::new(),
            misspelled: Vec::new(),
            table: None,
        });
        // The materialized band: [measure_from_line, measured_count). Lines before
        // `measure_from_line` (head) and from `measured_count` on (tail) are estimated.
        // A fixed line count of overscan is always laid out above the anchor (for smooth
        // up-scroll); coverage below is measured in pixels from the anchor.
        let measure_from_line = anchor_line.saturating_sub(MEASURE_OVERSCAN_LINES);
        // Materialize downward from the anchor until this much height is covered — the
        // viewport plus one overscan band — so the viewport can never reach a placeholder.
        // Coverage is counted from the anchor's *bottom*: the viewport top lies somewhere
        // inside the anchor line, and that line can be far taller than the viewport (a
        // diagram), so counting its full height would declare the band complete while
        // the lines just below it are on screen — an un-drawn gap that rebuilding at the
        // same anchor never fills. From the bottom, viewport + overscan always suffices.
        let band_span = viewport_h + MEASURE_OVERSCAN_PX;
        let mut band_y = 0.0f32; // height materialized below `anchor_line`
        let mut past_band = false; // true once the band is tall enough; tail is estimated
        let mut measured_start = n; // first materialized line (n = none materialized yet)
        let mut measured_count = n; // first estimated tail line (n = materialized to end)
        let mut fold_idx = 0usize; // moving cursor into the sorted `folds` ranges
        // Estimated row heights per off-band grid table (keyed by block start), computed
        // once per build on its first estimated line.
        let mut table_estimates: HashMap<usize, Vec<f32>> = HashMap::new();
        let mut preedit_caret: Option<(usize, usize)> = None;
        // Bucket inline styles per line once (O(n + styles)) instead of the O(n²)
        // per-line `styles_in_range` scan — the dominant per-keystroke cost on large
        // docs. (Ghost lines style themselves lazily; see `build_ghosts_before`.)
        let line_styles = snapshot.inline_styles_by_line();
        // Scan mermaid fences once, not per line (a per-line info-string check allocates).
        #[cfg(feature = "mermaid")]
        let mermaid_blocks = snapshot.mermaid_blocks();
        // Fenced code blocks render as boxes. A block the caret is outside of (and no
        // selection overlaps — the same reveal rule as mermaid/math) hides its fence lines
        // (zero height) and shows its language as a label instead; with the caret inside,
        // the raw fences come back for editing. A block with no content line keeps its
        // fences (else it would vanish entirely), and a mermaid block drawn as a diagram
        // is left to the diagram path.
        let mut collapsed_fences: HashSet<usize> = HashSet::new();
        let mut code_boxes: Vec<CodeBox> = Vec::new();
        for fb in snapshot.fenced_blocks() {
            let revealed =
                ranges_overlap(&fb.block, selection) || fb.block.contains(&cursor_line_start);
            #[cfg(feature = "mermaid")]
            if !revealed && mermaid_blocks.iter().any(|m| m.block == fb.block) {
                continue;
            }
            let first = fb.open_line + 1;
            let last = fb.close_line.map_or(fb.last_line, |c| c.saturating_sub(1));
            if revealed || first > last {
                code_boxes.push(CodeBox {
                    first: fb.open_line,
                    last: fb.last_line,
                    lang: None,
                });
            } else {
                collapsed_fences.insert(fb.open_line);
                collapsed_fences.extend(fb.close_line);
                code_boxes.push(CodeBox {
                    first,
                    last,
                    lang: fb.lang,
                });
            }
        }
        let mut bands = Bands::new(n, empty_layout.clone(), empty_render.clone());
        let mut image_urls: Vec<String> = Vec::new();
        let mut changed_blocks: Vec<usize> = Vec::new();
        #[cfg(feature = "mermaid")]
        let mut mermaid_sources: Vec<(String, mermaid::MermaidJob)> = Vec::new();
        #[cfg(feature = "math")]
        let mut math_sources: Vec<(String, math::MathJob)> = Vec::new();
        // Scan display-math blocks once (openers can be off-screen).
        #[cfg(feature = "math")]
        let math_blocks = snapshot.math_blocks();
        // Glyph color for math = theme foreground (rgb), so it's legible on the dark theme.
        #[cfg(feature = "math")]
        let math_fg = {
            let c = fg.components;
            (c[0], c[1], c[2])
        };
        // Content width available to an image (device px), same basis as `max_advance`.
        let content_w = max_advance;
        let img_vpad = IMG_VPAD * scale;
        // Each line's total height = its ghost block above + the real line.
        // Cursor component of a line's render key. A grid table row renders the same
        // wherever the caret is (the caret's cell is drawn by the shared `TableLayout`,
        // keyed on it separately), so its key ignores the caret.
        let cursor_component = |i: usize, range: &Range<usize>| -> usize {
            if snapshot
                .table_row_at_line(i)
                .is_some_and(|(t, _)| table_grid_ok(t))
            {
                usize::MAX
            } else {
                cursor_key_for(range, cursor_offset)
            }
        };
        // `i` indexes several parallel per-line inputs (styles, markers, diff).
        #[allow(clippy::needless_range_loop)]
        for i in 0..n {
            // Folded line: zero height, no materialization, no band accounting. Placed
            // before the estimate/band logic so a fold never perturbs the measured band.
            while fold_idx < folds.len() && folds[fold_idx].end <= i {
                fold_idx += 1;
            }
            if fold_idx < folds.len() && folds[fold_idx].start <= i {
                bands.push_placeholder(0.0, snapshot.line_byte_range(i), None);
                continue;
            }
            // Mermaid fence (diagram mode = caret outside the fence). Its non-anchor lines
            // collapse to zero height like a fold; the anchor line draws the diagram
            // (handled in the materialize path below). Inside the fence the caret reveals
            // the raw code — `mermaid` is `None` then and the line renders normally.
            #[cfg(feature = "mermaid")]
            let mermaid = {
                let ls = snapshot.line_byte_range(i).start;
                mermaid_blocks
                    .iter()
                    .find(|m| m.block.contains(&ls))
                    .filter(|m| {
                        let selected = ranges_overlap(&m.block, selection);
                        !selected && !m.block.contains(&cursor_line_start)
                    })
            };
            #[cfg(feature = "mermaid")]
            if let Some(m) = &mermaid
                && i != m.anchor_line
            {
                bands.push_placeholder(0.0, snapshot.line_byte_range(i), None);
                continue;
            }
            // Display-math block ($$…$$): same as mermaid — rendered mode when the caret
            // isn't inside and no selection overlaps; non-anchor lines collapse to zero
            // height, the anchor draws the image below.
            #[cfg(feature = "math")]
            let math_block = {
                let ls = snapshot.line_byte_range(i).start;
                math_blocks
                    .iter()
                    .find(|m| m.block.contains(&ls))
                    .filter(|m| {
                        let selected = ranges_overlap(&m.block, selection);
                        !selected && !m.block.contains(&cursor_line_start)
                    })
            };
            #[cfg(feature = "math")]
            if let Some(m) = &math_block
                && i != m.anchor_line
            {
                bands.push_placeholder(0.0, snapshot.line_byte_range(i), None);
                continue;
            }
            // Hidden fence line of a code block shown as a box: zero height, like a fold.
            if collapsed_fences.contains(&i) {
                bands.push_placeholder(0.0, snapshot.line_byte_range(i), None);
                continue;
            }
            // Estimate the head (above the band) and the tail (once the band has covered
            // the viewport + overscan); materialize only the band in between.
            if i >= measure_from_line && !past_band && measured_start == n {
                measured_start = i;
            }
            let estimate = i < measure_from_line || past_band;
            // Mermaid anchor: draw the diagram (or placeholder) in place of the fence
            // text. Unlike text, a diagram line costs no shaping — just a cache lookup — so
            // it is resolved even outside the band: every diagram's source is collected
            // (all of them render once, at open, off-thread) and an off-screen diagram
            // counts with its real height instead of a one-row text estimate, so the
            // document extent (and the scrollbar thumb) doesn't shrink while scrolling.
            // Band coverage counts it only inside the band. Non-anchor fence lines were
            // already zero-heighted above.
            #[cfg(feature = "mermaid")]
            if let Some(m) = &mermaid {
                let source = snapshot
                    .rope
                    .slice(
                        snapshot.rope.byte_to_char(m.content.start)
                            ..snapshot.rope.byte_to_char(m.content.end),
                    )
                    .to_string();
                // Mermaid's light theme on a light editor theme, its dark one otherwise.
                let job = mermaid::MermaidJob {
                    source,
                    light: theme.is_light(),
                };
                let key = mermaid::key_for(&job);
                if !mermaid_sources.iter().any(|(k, _)| k == &key) {
                    mermaid_sources.push((key.clone(), job));
                }
                let img = ImageRef {
                    url: key,
                    alt: "mermaid diagram".to_string(),
                };
                let (block, block_h) = build_image_block(images, &img, content_w, scale, img_vpad);
                if block_has_changes(diff, snapshot, &m.block) {
                    changed_blocks.push(i);
                }
                let range = snapshot.line_byte_range(i);
                height_cache.set(render_key(version, i, cursor_component(i, &range)), block_h);
                if !estimate && i > anchor_line {
                    band_y += block_h;
                    if band_y >= band_span {
                        past_band = true;
                        measured_count = i + 1;
                    }
                }
                bands.push_placeholder(block_h, range, Some(block));
                continue;
            }
            if estimate {
                let range = snapshot.line_byte_range(i);
                // Prefer an exact height measured on a recent frame; fall back to the
                // char-count soft-wrap estimate for never-seen lines.
                let rkey = render_key(version, i, cursor_component(i, &range));
                let h = height_cache.get(rkey).unwrap_or_else(|| {
                    // A grid table row: estimate it as a grid row, not as one long text line.
                    if let Some((t, kind)) = snapshot
                        .table_row_at_line(i)
                        .filter(|(t, _)| table_grid_ok(t))
                    {
                        let rows = table_estimates.entry(t.block.start).or_insert_with(|| {
                            estimate_table_rows(snapshot, t, k, min_row, scale, max_advance)
                        });
                        return match kind {
                            RowKind::Header => rows[0],
                            RowKind::Body(r) => rows.get(r + 1).copied().unwrap_or(min_row),
                            RowKind::Delimiter => 0.0,
                        };
                    }
                    let byte_len = range.len().saturating_sub(1) as f32; // minus trailing '\n'
                    wrapped_rows(byte_len * k, max_advance, k) * min_row
                });
                // A deletion hunk anchored at this (off-screen) line still consumes height:
                // estimate it (deleted-line count × row height) so the scroll extent stays
                // stable instead of jumping when the line scrolls into the materialized band.
                let gh = estimate_ghost_height(diff, i, min_row);
                bands.heights.push(gh + h);
                bands.layouts.push(empty_layout.clone());
                bands.renders.push(empty_render.clone());
                bands.line_ranges.push(range);
                bands.line_diffs.push(LineDiff::default());
                bands.ghosts.push(Vec::new());
                bands.ghost_height.push(gh);
                bands.quote_bars.push(Vec::new());
                bands.image_blocks.push(None);
                bands.inline_draws.push(Vec::new());
                bands.table_lines.push(None);
                continue;
            }
            // Display-math anchor (materialized): render the math and draw it centered in
            // place of the raw `$$…$$`; collect the job for the off-thread renderer.
            #[cfg(feature = "math")]
            if let Some(m) = &math_block {
                let latex = snapshot
                    .rope
                    .slice(
                        snapshot.rope.byte_to_char(m.content.start)
                            ..snapshot.rope.byte_to_char(m.content.end),
                    )
                    .to_string();
                let job = math::MathJob {
                    latex,
                    display: true,
                    font_px: base_font_size * 1.1,
                    scale,
                    fg: math_fg,
                };
                let key = math::key_for(&job);
                if !math_sources.iter().any(|(k, _)| k == &key) {
                    math_sources.push((key.clone(), job));
                }
                let img = ImageRef {
                    url: key,
                    alt: "math".to_string(),
                };
                let (block, block_h) = build_image_block(images, &img, content_w, scale, img_vpad);
                if block_has_changes(diff, snapshot, &m.block) {
                    changed_blocks.push(i);
                }
                let range = snapshot.line_byte_range(i);
                height_cache.set(render_key(version, i, cursor_component(i, &range)), block_h);
                if i > anchor_line {
                    band_y += block_h;
                    if band_y >= band_span {
                        past_band = true;
                        measured_count = i + 1;
                    }
                }
                bands.push_placeholder(block_h, range, Some(block));
                continue;
            }
            // Line byte range + render key, computed once and shared by the render cache,
            // the height cache, and the diff mapping below. (`line_markers(i).range` is
            // byte-identical but far pricier — it runs full marker extraction per line.)
            let range = snapshot.line_byte_range(i);
            let rkey = render_key(version, i, cursor_component(i, &range));
            // Table membership (under the size cap). `TableCtx` carries the block range so
            // `build_line_render` can decide grid vs. reveal; the `&TableInfo` is re-fetched
            // below (only when grid mode engaged) to build the shared `TableLayout`.
            let table_ctx = snapshot
                .table_row_at_line(i)
                .filter(|(t, _)| table_grid_ok(t))
                .map(|(t, kind)| TableCtx {
                    block: t.block.clone(),
                    kind,
                });

            // Callout header styling for this line (icon + title in the accent color),
            // when line `i` is a `[!type]` header. `build_line_render` reveals raw syntax
            // while the caret is on the line.
            let callout_ctx = snapshot.callout_header_at_line(i).map(|c| CalloutHeader {
                display: format!("{} {}", c.kind.icon(), c.title),
                color: peniko_color(c.kind.color(theme)),
            });

            let extra = github.map(|g| g.extra_regions(i)).unwrap_or_default();
            // Byte ranges on this line to LaTeX-highlight: the content of a revealed inline
            // `$…$` span (caret inside it) or a revealed `$$…$$` block line (caret in the
            // block / a selection overlapping it — the same predicate that stops the block
            // from collapsing to an image). Empty when the `math` feature is off.
            #[cfg(feature = "math")]
            let latex_ranges: Vec<Range<usize>> = {
                let mut lr = Vec::new();
                if let Some(spans) = math_spans.get(&i) {
                    for s in spans {
                        if cursor_offset >= s.full_range.start && cursor_offset <= s.full_range.end
                        {
                            let a = s.content_range.start.max(range.start);
                            let b = s.content_range.end.min(range.end);
                            if a < b {
                                lr.push(a..b);
                            }
                        }
                    }
                }
                for m in &math_blocks {
                    let revealed = (ranges_overlap(&m.block, selection))
                        || m.block.contains(&cursor_line_start);
                    if revealed {
                        let a = m.content.start.max(range.start);
                        let b = m.content.end.min(range.end);
                        if a < b {
                            lr.push(a..b);
                        }
                    }
                }
                lr
            };
            #[cfg(not(feature = "math"))]
            let latex_ranges: Vec<Range<usize>> = Vec::new();
            // Reuse the cached render when nothing about this line changed. Lines with
            // GitHub extra regions bypass the cache (validation can change them without
            // a version bump); all others key on (version, line, cursor-on-line).
            let lr = if extra.is_empty() {
                let tc = table_ctx.clone();
                let cc = callout_ctx.clone();
                render_cache.get_or_build(rkey, || {
                    Rc::new(build_line_render(
                        snapshot,
                        i,
                        theme,
                        base_font_size,
                        cursor_offset,
                        &line_styles[i],
                        &[],
                        tc,
                        math_spans.get(&i).map_or(&[][..], |v| v.as_slice()),
                        &latex_ranges,
                        cc,
                    ))
                })
            } else {
                Rc::new(build_line_render(
                    snapshot,
                    i,
                    theme,
                    base_font_size,
                    cursor_offset,
                    &line_styles[i],
                    &extra,
                    table_ctx.clone(),
                    math_spans.get(&i).map_or(&[][..], |v| v.as_slice()),
                    &latex_ranges,
                    callout_ctx,
                ))
            };
            #[cfg_attr(not(feature = "math"), allow(unused_mut))]
            let (mut inline_boxes, mut line_inline_draws) = resolve_inline_images(
                &lr.inline_images,
                images,
                &mut image_urls,
                max_advance,
                scale,
            );
            // Inline `$…$` math shares the inline-box id space with images (id = index into
            // the combined slice), so its boxes/draws are appended after the image ones.
            #[cfg(feature = "math")]
            if !lr.inline_math.is_empty() {
                let (math_boxes, math_draws) = resolve_inline_math(
                    &lr.inline_math,
                    images,
                    &mut math_sources,
                    lr.font_size,
                    math_fg,
                    max_advance,
                    scale,
                );
                inline_boxes.extend(math_boxes);
                line_inline_draws.extend(math_draws);
            }
            // Task checkboxes share the same id space, appended last.
            if !lr.inline_checkboxes.is_empty() {
                let (boxes, draws) =
                    resolve_inline_checkboxes(&lr.inline_checkboxes, lr.font_size, scale);
                inline_boxes.extend(boxes);
                line_inline_draws.extend(draws);
            }
            let key = line_key(
                &lr.text,
                scale,
                lr.font_size,
                line_height,
                max_advance,
                &lr.runs,
                lr.content_start,
            );
            // Lines with inline images bypass the layout cache: the box sizes change when
            // an image loads (without any change to the cache key), so build fresh. They
            // are rare, so the cost is negligible.
            let layout = if inline_boxes.is_empty() {
                cache.get_or_build(key, || {
                    Rc::new(engine.build_line_hanging(
                        &lr.text,
                        scale,
                        lr.font_size,
                        line_height,
                        fg,
                        Some(max_advance),
                        &lr.runs,
                        lr.content_start,
                        &[],
                    ))
                })
            } else {
                Rc::new(engine.build_line_hanging(
                    &lr.text,
                    scale,
                    lr.font_size,
                    line_height,
                    fg,
                    Some(max_advance),
                    &lr.runs,
                    lr.content_start,
                    &inline_boxes,
                ))
            };
            // IME composition: on the caret's line, splice the preedit into a *fresh*
            // layout (unique per keystroke, so it bypasses the line cache). The original
            // `lr` (map/text) is kept for hit-testing; only the drawn layout changes.
            let layout = match preedit {
                Some(pv) if i == cursor_line && lr.table.is_none() => {
                    let caret_disp = lr.map.buffer_to_display(cursor_offset);
                    let (sp_text, sp_runs) =
                        splice_preedit(&lr.text, &lr.runs, caret_disp, pv.text, fg);
                    let caret_off = caret_disp + pv.cursor.map(|(s, _)| s).unwrap_or(pv.text.len());
                    preedit_caret = Some((i, caret_off));
                    Rc::new(engine.build_line_hanging(
                        &sp_text,
                        scale,
                        lr.font_size,
                        line_height,
                        fg,
                        Some(max_advance),
                        &sp_runs,
                        lr.content_start,
                        &[],
                    ))
                }
                _ => layout,
            };
            // Inline diff: map added word ranges (line-relative buffer bytes) through
            // this line's segment map into display ranges.
            let line_diff = match diff {
                Some(d) if d.is_addition(i) => {
                    let inline = d
                        .new_inline_changes(i)
                        .map(|changes| map_changes_to_display(&lr.map, range.start, changes))
                        .unwrap_or_default();
                    LineDiff {
                        is_addition: true,
                        inline,
                        cells: Vec::new(),
                    }
                }
                _ => LineDiff::default(),
            };
            // Measure each blockquote gutter's x (on the first, un-hung row) so the draw
            // path can paint a continuous rule there. Only quote lines pay this.
            let bars: Vec<f32> = lr
                .quote_bar_bytes
                .iter()
                .filter_map(|&b| {
                    Cluster::from_byte_index(&layout, b).and_then(|c| c.visual_offset())
                })
                .collect();
            // Grid table row: build (or reuse) the shared `TableLayout` and take the row's
            // height from it; the line's own text layout is empty (hidden).
            let table_line: Option<(Rc<TableLayout>, RowKind)> = if lr.table.is_some() {
                snapshot
                    .table_row_at_line(i)
                    .filter(|(t, _)| table_grid_ok(t))
                    .map(|(t, kind)| {
                        // The caret's cell, when the caret is on one of this table's rows.
                        let active = t
                            .block
                            .contains(&cursor_line_start)
                            .then(|| active_cell(snapshot, t, cursor_offset))
                            .flatten();
                        // Git diff: the table's added and deleted columns, if any.
                        let header_line = snapshot.rope.byte_to_line(t.header.line.start);
                        let ghost = diff.and_then(|d| {
                            d.table_at_new_line(i)
                                .filter(|td| td.new_lines.start == header_line)
                                .map(|td| (d, td))
                        });
                        if ghost.is_some() {
                            // Every row changed (a column came or went): the bar spans them.
                            changed_blocks.push(i);
                        }
                        let tkey = table_key(
                            table_content_hash(snapshot, &t.block)
                                ^ ghost.map_or(0, |(d, td)| table_diff_hash(d, td)),
                            t.block.start,
                            scale,
                            base_font_size,
                            max_advance,
                            active,
                        );
                        let tl = table_cache.get_or_build(tkey, || {
                            Rc::new(build_table_layout(
                                engine,
                                snapshot,
                                theme,
                                t,
                                &line_styles,
                                params,
                                max_advance,
                                active,
                                ghost,
                            ))
                        });
                        (tl, kind)
                    })
            } else {
                None
            };
            // Standalone image: the block (image or placeholder) sets the line height in
            // place of the (empty) text layout, and the URL is collected for loading.
            // Grid table row: the added words per cell (the row's own text is hidden).
            let mut line_diff = line_diff;
            if line_diff.is_addition
                && let Some((tl, kind)) = &table_line
                && let Some(changes) = diff.and_then(|d| d.new_inline_changes(i))
                && let Some(((t, _), r)) = snapshot
                    .table_row_at_line(i)
                    .zip(TableLayout::row_index(*kind))
                && let Some(slots) = tl.row_layouts.get(r)
            {
                let row = if r == 0 {
                    Some(&t.header)
                } else {
                    t.body.get(r - 1)
                };
                line_diff.cells = slots
                    .iter()
                    .zip(row.map_or(&[][..], |row| row.cells.as_slice()))
                    .map(|(slot, cell)| match slot {
                        Some(slot) => {
                            cell_changes_to_display(&slot.map, &cell.content, range.start, changes)
                        }
                        None => Vec::new(),
                    })
                    .collect();
            }
            // Ghost (deleted) lines rendered before this line, from the HEAD snapshot.
            // `gh` is the full block height (shaped rows + estimated overflow beyond the cap).
            // Deleted table rows take their columns from this line's table, or from the
            // line above's when the hunk ends just after a table.
            let ghost_grid = table_line
                .as_ref()
                .or_else(|| bands.table_lines.last().and_then(|t| t.as_ref()))
                .map(|(tl, _)| tl);
            let (line_ghosts, gh) = build_ghosts_before(
                engine,
                diff,
                i,
                theme,
                params,
                max_advance,
                min_row,
                ghost_grid,
                table_cache,
            );
            let (image_block, line_h) = if let Some((tl, kind)) = &table_line {
                (None, tl.height(*kind))
            } else {
                match &lr.image {
                    Some(img) => {
                        if !image_urls.iter().any(|u| u == &img.url) {
                            image_urls.push(img.url.clone());
                        }
                        let (block, block_h) =
                            build_image_block(images, img, content_w, scale, img_vpad);
                        (Some(block), block_h)
                    }
                    None => (None, layout.height()),
                }
            };
            // Cache the exact real-line height (ghost excluded) so a later frame that
            // only estimates this line reuses it instead of the char-count guess. Same
            // `rkey` as the render cache / estimate-branch lookup.
            height_cache.set(rkey, line_h);
            let total_h = gh + line_h;
            // Count coverage only below the anchor (lines above are fixed-count overscan;
            // see `band_span` for why the anchor itself doesn't count); stop once the
            // viewport + overscan below is covered.
            if i > anchor_line {
                band_y += total_h;
                if band_y >= band_span {
                    past_band = true;
                    measured_count = i + 1;
                }
            }
            bands.heights.push(total_h);
            bands.layouts.push(layout);
            bands.renders.push(lr);
            bands.quote_bars.push(bars);
            bands.line_ranges.push(range);
            bands.line_diffs.push(line_diff);
            bands.ghosts.push(line_ghosts);
            bands.ghost_height.push(gh);
            bands.image_blocks.push(image_block);
            bands.inline_draws.push(line_inline_draws);
            bands.table_lines.push(table_line);
        }
        // Trailing deletions: a hunk anchored at `n` (past the last line) has no host line
        // to hang above; build it here and draw it below the last real line.
        let (trailing_ghosts, trailing_ghost_height) = build_ghosts_before(
            engine,
            diff,
            n,
            theme,
            params,
            max_advance,
            min_row,
            bands
                .table_lines
                .last()
                .and_then(|t| t.as_ref())
                .map(|(tl, _)| tl),
            table_cache,
        );
        // Sweep after the trailing ghosts, which may use a HEAD table's grid.
        cache.sweep();
        render_cache.sweep();
        height_cache.sweep();
        table_cache.sweep();
        // Row tint ~0.15 and word tint ~0.40 alpha, matching GitHub's dark-mode diff
        // line/word background strengths (the row was previously a near-invisible 0.05).
        let diff_colors = DiffColors {
            added_bg: peniko_color_alpha(theme.green, 0.15),
            added_inline: peniko_color_alpha(theme.green, 0.40),
            deleted_bg: peniko_color_alpha(theme.red, 0.15),
            deleted_inline: peniko_color_alpha(theme.red, 0.40),
        };
        let Bands {
            heights,
            layouts,
            renders,
            line_ranges,
            line_diffs,
            ghosts,
            ghost_height,
            quote_bars,
            image_blocks,
            inline_draws,
            table_lines,
            ..
        } = bands;
        Self {
            layouts,
            renders,
            line_ranges,
            line_diffs,
            ghosts,
            ghost_height,
            trailing_ghosts,
            trailing_ghost_height,
            changed_blocks,
            quote_bars,
            image_blocks,
            inline_draws,
            image_urls,
            #[cfg(feature = "mermaid")]
            mermaid_sources,
            #[cfg(feature = "math")]
            math_sources,
            img_vpad,
            img_label_size: 14.0 * scale,
            image_border: peniko_color(theme.comment),
            image_bg: peniko_color_alpha(theme.comment, 0.08),
            // No background chip: green + monospace already reads as inline code, and a
            // translucent fill only muddies the diff line tint and selection it composites with.
            code_bg: Color::TRANSPARENT,
            // A marker pen: the themes' yellows are dark on light backgrounds (to read
            // as text), so light themes get a classic highlighter yellow.
            mark_bg: if theme.is_light() {
                Color::from_rgba8(0xFF, 0xD8, 0x3D, 0x8C)
            } else {
                peniko_color_alpha(theme.yellow, 0.3)
            },
            code_boxes,
            // The image-placeholder tint: a faint panel that reads as "not prose".
            code_box_bg: peniko_color_alpha(theme.comment, 0.08),
            checkbox_on: peniko_color(theme.cyan),
            checkbox_mark: peniko_color(theme.background),
            checkbox_border: peniko_color(theme.comment),
            misspelled_color: peniko_color(theme.red),
            misspelled_width: scale.max(1.0),
            caret: cursor_offset,
            code_box_pad: 6.0 * scale,
            code_label_size: 12.0 * scale,
            code_label_color: peniko_color(theme.comment),
            table_lines,
            table_cell_pad_x: TABLE_CELL_PAD_X * scale,
            table_cell_pad_y: TABLE_CELL_PAD_Y * scale,
            table_border: TABLE_BORDER * scale,
            // Subtle grid chrome, in the status-bar surface/selection tone.
            table_border_color: peniko_color(theme.selection),
            table_bg: peniko_color_alpha(theme.comment, 0.05),
            table_header_bg: peniko_color(theme.surface),
            table_active_border: peniko_color(theme.cyan),
            diff_colors,
            // A thin rule (~1/6 of a mono cell), floored so it stays visible when small.
            quote_bar_width: (k * 0.16).max(1.5),
            quote_bar_color: peniko_color(theme.comment),
            tops: compute_tops(&heights, pad_top * scale),
            measured_start: measured_start.min(measured_count),
            measured_count,
            preedit_caret,
            scroll_y: 0.0,
            width: content_right,
            pad_top: pad_top * scale,
            pad_bottom: pad_bottom * scale,
            pad_x: left,
        }
    }

    /// The display↔buffer map for a line (Phase 4 cursor/click math).
    pub fn line_map(&self, line: usize) -> Option<&SegmentMap> {
        self.renders.get(line).map(|r| &r.map)
    }

    /// Buffer line index containing `buffer_off` (clamped to the last line).
    /// The buffer range of the misspelled (underlined) word at buffer offset `off`.
    pub fn misspelled_at(&self, off: usize) -> Option<Range<usize>> {
        let i = self.line_of(off);
        if let Some(Some((tl, kind))) = self.table_lines.get(i) {
            let (_, slot) = tl.cell_holding(*kind, off)?;
            return slot
                .misspelled
                .iter()
                .map(|r| slot.map.display_to_buffer(r.start)..slot.map.display_to_buffer(r.end))
                .find(|r| r.start <= off && off <= r.end);
        }
        let render = self.renders.get(i)?;
        render
            .misspelled
            .iter()
            .map(|r| render.map.display_to_buffer(r.start)..render.map.display_to_buffer(r.end))
            .find(|r| r.start <= off && off <= r.end)
    }

    pub fn line_of(&self, buffer_off: usize) -> usize {
        let n = self.line_ranges.len();
        if n == 0 {
            return 0;
        }
        self.line_ranges
            .partition_point(|r| r.start <= buffer_off)
            .saturating_sub(1)
            .min(n - 1)
    }

    /// Screen-space top y (device px) of line `i`'s real text, or `None` if out of
    /// range. Used to place fold chevrons in the gutter beside heading lines.
    pub fn line_top_screen(&self, line: usize) -> Option<f32> {
        (line < self.layouts.len()).then(|| self.real_top(line) - self.scroll_y)
    }

    /// Screen y (device px) of the top of line `line`'s block: above its text, the
    /// deleted (ghost) lines the git diff draws before it (else the same as
    /// [`DocLayout::line_top_screen`]).
    pub fn line_block_top_screen(&self, line: usize) -> Option<f32> {
        (line < self.layouts.len()).then(|| self.tops[line] - self.scroll_y)
    }

    /// Height (device px) of line `i`'s laid-out text block, for vertically centering
    /// gutter affordances against it. Zero for estimated/hidden lines.
    pub fn line_text_height(&self, line: usize) -> f32 {
        if let Some(Some((tl, kind))) = self.table_lines.get(line) {
            return tl.height(*kind);
        }
        self.layouts.get(line).map(|l| l.height()).unwrap_or(0.0)
    }

    /// Left draw origin (device px) of the document body — the gutter ends here.
    pub fn body_left(&self) -> f32 {
        self.pad_x
    }

    /// Top y (device px, before scroll) of the *real* text of line `i` — i.e. below
    /// any ghost (deleted) rows stacked above it.
    fn real_top(&self, line: usize) -> f32 {
        self.tops[line] + self.ghost_height[line]
    }

    /// The materialized band `[measured_start, measured_count)`, for diagnostics (the
    /// shell's scroll trace).
    #[cfg(feature = "app")]
    pub(crate) fn measured_band(&self) -> (usize, usize) {
        (self.measured_start, self.measured_count)
    }

    /// True if `line` takes no vertical space of its own (ghost rows above it excluded):
    /// folded away, or a non-anchor line of a rendered mermaid / display-math block. Such
    /// lines share their `tops` with the next visible line, so per-line decorations
    /// (line numbers) must skip them or they all stack at the same y.
    pub fn line_is_collapsed(&self, line: usize) -> bool {
        line + 1 < self.tops.len() && self.tops[line + 1] - self.real_top(line) <= 0.0
    }

    /// True if `line` currently renders as a standalone image block (its markdown text
    /// is hidden). Used before a click so the caret can be re-placed once the click
    /// reveals the raw text (whose short row no longer sits under the click's y).
    pub fn is_image_line(&self, line: usize) -> bool {
        self.renders.get(line).is_some_and(|r| r.image.is_some())
    }

    /// Buffer offset for horizontal position `x` (device px) within `line`, at its first
    /// row. Unlike `hit_test`, the caller names the line, so a click on a tall image
    /// block can be re-mapped onto the short text row it reveals, at the same `x`.
    pub fn offset_in_line_at_x(&self, line: usize, x: f32) -> Option<usize> {
        let layout = self.layouts.get(line)?;
        let lx = (x - self.pad_x).max(0.0);
        if let Some(Some((tl, kind))) = self.table_lines.get(line) {
            return tl.hit_test(*kind, lx, 0.0, self.table_cell_pad_x, self.table_cell_pad_y);
        }
        let display_off = Cursor::from_point(layout, lx, 0.0).index();
        Some(self.renders[line].map.display_to_buffer(display_off))
    }

    /// Screen-space caret rectangle at a *display* byte offset within `line`'s layout.
    /// Shared by the buffer caret and the IME preedit caret (which live in different
    /// coordinate spaces: the latter indexes the spliced layout directly).
    fn caret_rect_at(
        &self,
        line: usize,
        display_off: usize,
        caret_width: f32,
    ) -> Option<ScreenRect> {
        let layout = self.layouts.get(line)?;
        let cursor = Cursor::from_byte_index(layout, display_off, Affinity::Downstream);
        let bb = cursor.geometry(layout, caret_width);
        let dx = self.pad_x as f64;
        let dy = (self.real_top(line) - self.scroll_y) as f64;
        Some((bb.x0 + dx, bb.y0 + dy, bb.x1 + dx, bb.y1 + dy))
    }

    /// Screen-space caret rectangle for a buffer offset, or None if empty doc.
    /// `caret_width` is in device px.
    pub fn caret_rect(&self, buffer_off: usize, caret_width: f32) -> Option<ScreenRect> {
        let line = self.line_of(buffer_off);
        if let Some(Some((tl, kind))) = self.table_lines.get(line) {
            let (x0, y0, x1, y1) = tl.caret_rect(
                *kind,
                buffer_off,
                caret_width,
                self.table_cell_pad_x,
                self.table_cell_pad_y,
            )?;
            let dx = self.pad_x as f64;
            let dy = (self.real_top(line) - self.scroll_y) as f64;
            return Some((x0 + dx, y0 + dy, x1 + dx, y1 + dy));
        }
        let display_off = self.renders.get(line)?.map.buffer_to_display(buffer_off);
        self.caret_rect_at(line, display_off, caret_width)
    }

    /// Home / End on a wrapped line: the buffer offset where the visual row holding
    /// `buffer_off` starts (`end` false) or ends (`end` true). `None` when that boundary
    /// is the source line's own (first row for Home, last row for End, a line that does
    /// not wrap, a table row, an image block): the caller then moves by source line.
    ///
    /// A row's end is placed before its trailing whitespace (where the wrap happened):
    /// the offset right after it is the next row's start, where the caret would show.
    /// A row broken inside a word stops before its last character, for the same reason.
    pub fn visual_row_boundary(&self, buffer_off: usize, end: bool) -> Option<usize> {
        let line = self.line_of(buffer_off);
        if matches!(self.table_lines.get(line), Some(Some(_)))
            || self.image_blocks.get(line)?.is_some()
        {
            return None;
        }
        let layout = self.layouts.get(line)?;
        if layout.len() < 2 {
            return None;
        }
        let render = self.renders.get(line)?;
        let display_off = render.map.buffer_to_display(buffer_off);
        let rows: Vec<Range<usize>> = layout.lines().map(|l| l.text_range()).collect();
        let i = rows
            .iter()
            .position(|r| display_off < r.end)
            .unwrap_or(rows.len() - 1);
        let row = &rows[i];
        if !end {
            return (i > 0).then(|| render.map.display_to_buffer(row.start));
        }
        if i + 1 == rows.len() {
            return None;
        }
        let trimmed = render.text.get(row.clone())?.trim_end();
        let mut stop = row.start + trimmed.len();
        if stop == row.end {
            stop = row.start + trimmed.char_indices().last().map_or(0, |(at, _)| at);
        }
        Some(render.map.display_to_buffer(stop))
    }

    /// Screen-space caret rectangle *inside* an active IME composition (the spliced
    /// layout), or None when no preedit is active. Positions the drawn caret + the OS
    /// candidate popup at the composition point.
    pub fn preedit_caret_rect(&self, caret_width: f32) -> Option<ScreenRect> {
        let (line, display_off) = self.preedit_caret?;
        self.caret_rect_at(line, display_off, caret_width)
    }

    /// Screen-space fill rectangles covering the buffer selection range. Handles
    /// multi-line and wrapped-line selections (parley yields one rect per visual row).
    pub fn selection_rects(&self, selection: Range<usize>) -> Vec<ScreenRect> {
        if selection.start >= selection.end {
            return Vec::new();
        }
        let first = self.line_of(selection.start);
        let last = self.line_of(selection.end);
        let mut rects = Vec::new();
        for line in first..=last.min(self.layouts.len().saturating_sub(1)) {
            let range = &self.line_ranges[line];
            let s = selection.start.max(range.start);
            let e = selection.end.min(range.end);
            if s >= e {
                continue;
            }
            let dx = self.pad_x as f64;
            let dy = (self.real_top(line) - self.scroll_y) as f64;
            if let Some((tl, kind)) = &self.table_lines[line] {
                for (x0, y0, x1, y1) in tl.selection_rects(
                    *kind,
                    &selection,
                    self.table_cell_pad_x,
                    self.table_cell_pad_y,
                ) {
                    rects.push((x0 + dx, y0 + dy, x1 + dx, y1 + dy));
                }
                continue;
            }
            let map = &self.renders[line].map;
            let ds = map.buffer_to_display(s);
            let de = map.buffer_to_display(e);
            if ds >= de {
                continue;
            }
            let layout = &self.layouts[line];
            let sel = display_range_selection(layout, ds..de);
            for (bb, _) in sel.geometry(layout) {
                rects.push((bb.x0 + dx, bb.y0 + dy, bb.x1 + dx, bb.y1 + dy));
            }
        }
        rects
    }

    /// Map a screen point (device px) to a buffer offset via Parley hit-testing.
    /// Points landing in a ghost (deleted) block are inert — they map to the start
    /// of the real line the ghosts precede.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<usize> {
        let n = self.layouts.len();
        if n == 0 {
            return None;
        }
        let cy = y + self.scroll_y;
        let line = self.tops[..n]
            .partition_point(|&t| t <= cy)
            .saturating_sub(1)
            .min(n - 1);
        let real_top = self.real_top(line);
        if cy < real_top {
            // In the ghost block above the real line: inert.
            return Some(self.line_ranges[line].start);
        }
        let layout = &self.layouts[line];
        let lx = (x - self.pad_x).max(0.0);
        let ly = (cy - real_top).max(0.0);
        // Grid table row: its own text layout is empty (hidden), so hit-test the clicked
        // cell within the shared TableLayout instead of collapsing to the line start.
        if let Some((tl, kind)) = &self.table_lines[line]
            && let Some(off) =
                tl.hit_test(*kind, lx, ly, self.table_cell_pad_x, self.table_cell_pad_y)
        {
            return Some(off);
        }
        // Image block (standalone image or a mermaid diagram): the text layout is empty,
        // so land the caret at the line's start — for a mermaid fence that reveals the
        // raw source. (The shared empty render's map is anchored at offset 0, so it can't
        // be trusted here.)
        if self.image_blocks[line].is_some() {
            return Some(self.line_ranges[line].start);
        }
        let display_off = Cursor::from_point(layout, lx, ly).index();
        Some(self.renders[line].map.display_to_buffer(display_off))
    }

    /// Scroll the minimum amount so the line containing `buffer_off` is visible.
    /// Reveals the ghost block above too (so a hunk's deletions come into view).
    pub fn scroll_to(&mut self, buffer_off: usize, viewport_h: f32) {
        let line = self.line_of(buffer_off);
        let top = self.tops[line];
        let bottom = self.tops[line + 1];
        if top < self.scroll_y {
            self.scroll_y = top;
        } else if bottom > self.scroll_y + viewport_h {
            self.scroll_y = bottom - viewport_h;
        }
        self.clamp_scroll(viewport_h);
    }

    /// Pin `line`'s top to the viewport top (clamped to the document end). Reads better
    /// than `scroll_to`'s minimal scroll for outline navigation, where the user expects
    /// the clicked heading to jump to the top.
    pub fn scroll_line_to_top(&mut self, line: usize, viewport_h: f32) {
        let idx = line.min(self.tops.len().saturating_sub(1));
        self.scroll_y = self.tops[idx];
        self.clamp_scroll(viewport_h);
    }

    pub fn line_count(&self) -> usize {
        self.layouts.len()
    }

    /// True if the viewport now reaches into height-estimated (un-laid-out) lines above
    /// or below the materialized band — i.e. a scroll outran the band and the shell
    /// should rebuild around the new anchor before this frame draws blanks.
    pub fn needs_remeasure(&self, viewport_h: f32) -> bool {
        let (first, last) = self.visible_range(viewport_h);
        (self.measured_start > 0 && first < self.measured_start)
            || (self.measured_count < self.layouts.len() && last > self.measured_count)
    }

    /// The scroll anchor: the topmost line touching the viewport, and how far its top is
    /// scrolled above the viewport top (device px). Re-pinning to this across a rebuild
    /// keeps visible content from shifting when off-screen height estimates change — the
    /// heart of the anchor-forward virtualization.
    pub fn scroll_anchor(&self) -> (usize, f32) {
        let n = self.layouts.len();
        if n == 0 {
            return (0, 0.0);
        }
        let line = self.tops[1..]
            .partition_point(|&b| b <= self.scroll_y)
            .min(n - 1);
        (line, self.scroll_y - self.tops[line])
    }

    /// The `scroll_y` that pins `line`'s top `offset` px above the viewport top — the
    /// inverse of `scroll_anchor`, used to re-pin after a rebuild.
    pub fn anchor_scroll_y(&self, line: usize, offset: f32) -> f32 {
        let line = line.min(self.tops.len().saturating_sub(1));
        self.tops[line] + offset
    }

    /// Total document height in device px (last line bottom + bottom padding).
    pub fn content_height(&self) -> f32 {
        self.tops.last().copied().unwrap_or(self.pad_top)
            + self.trailing_ghost_height
            + self.pad_bottom
    }

    /// Largest valid scroll offset so the document bottom aligns to the viewport.
    pub fn max_scroll(&self, viewport_h: f32) -> f32 {
        (self.content_height() - viewport_h).max(0.0)
    }

    pub fn scroll_by(&mut self, dy: f32, viewport_h: f32) {
        self.scroll_y = (self.scroll_y + dy).clamp(0.0, self.max_scroll(viewport_h));
    }

    pub fn clamp_scroll(&mut self, viewport_h: f32) {
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll(viewport_h));
    }

    /// Half-open range of lines intersecting `[scroll_y, scroll_y + viewport_h)`.
    pub fn visible_range(&self, viewport_h: f32) -> (usize, usize) {
        let n = self.layouts.len();
        if n == 0 {
            return (0, 0);
        }
        let top = self.scroll_y;
        let bottom = self.scroll_y + viewport_h;
        // First line whose *bottom* (tops[i+1]) is past the viewport top.
        let first = self.tops[1..].partition_point(|&b| b <= top).min(n);
        // First line whose *top* (tops[i]) is at/after the viewport bottom.
        let last = self.tops[..n].partition_point(|&t| t < bottom).min(n);
        (first, last.max(first))
    }

    /// Fill the display-byte rects of `ranges` within `layout`, offset by `(origin_x,
    /// origin_y)` — the top-left where the layout's glyphs are painted.
    fn fill_display_ranges(
        &self,
        scene: &mut Scene,
        layout: &parley::Layout<Brush>,
        ranges: &[Range<usize>],
        origin_x: f64,
        origin_y: f64,
        color: Color,
    ) {
        for r in ranges {
            let sel = display_range_selection(layout, r.clone());
            for (bb, _) in sel.geometry(layout) {
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    color,
                    None,
                    &Rect::new(
                        bb.x0 + origin_x,
                        bb.y0 + origin_y,
                        bb.x1 + origin_x,
                        bb.y1 + origin_y,
                    ),
                );
            }
        }
    }

    /// Fill the word-change rects of `ranges` within `layout`, offset to `top_y`. Body
    /// lines are drawn at `self.pad_x`, so that is the x origin.
    fn fill_word_ranges(
        &self,
        scene: &mut Scene,
        layout: &parley::Layout<Brush>,
        ranges: &[Range<usize>],
        top_y: f64,
        color: Color,
    ) {
        // A transparent fill paints nothing — skip the geometry. Lets the inline-code
        // "chip" be disabled by a transparent `code_bg` with no wasted per-frame draw
        // (diff tints are always opaque, so they're unaffected).
        if color == Color::TRANSPARENT {
            return;
        }
        self.fill_display_ranges(scene, layout, ranges, self.pad_x as f64, top_y, color);
    }

    /// Underline the display `ranges` of `layout` (drawn at `top_y`) with a wavy line,
    /// just under the text's baseline: the misspelled words.
    fn draw_misspelled<'a>(
        &self,
        scene: &mut Scene,
        layout: &parley::Layout<Brush>,
        ranges: impl IntoIterator<Item = &'a Range<usize>>,
        left_x: f32,
        top_y: f32,
    ) {
        let w = self.misspelled_width as f64;
        let amplitude = 1.25 * w;
        let step = 3.0 * w;
        let stroke = Stroke::new(w);
        let lines: Vec<_> = layout.lines().collect();
        for r in ranges {
            let sel = display_range_selection(layout, r.clone());
            for (bb, line) in sel.geometry(layout) {
                let Some(metrics) = lines.get(line).map(|l| l.metrics()) else {
                    continue;
                };
                let y = top_y as f64 + (metrics.baseline + metrics.descent * 0.6) as f64;
                let (x0, x1) = (left_x as f64 + bb.x0, left_x as f64 + bb.x1);
                if x1 - x0 < step {
                    continue;
                }
                let mut path = vello::kurbo::BezPath::new();
                path.move_to((x0, y));
                let mut x = x0;
                let mut up = true;
                while x + step <= x1 {
                    let dy = if up { -amplitude } else { amplitude };
                    path.quad_to((x + step / 2.0, y + dy * 2.0), (x + step, y));
                    x += step;
                    up = !up;
                }
                scene.stroke(
                    &stroke,
                    Affine::IDENTITY,
                    self.misspelled_color,
                    None,
                    &path,
                );
            }
        }
    }

    /// Paint line `i`'s inline images at their laid-out inline-box positions. `gy` is
    /// the real line's top (device px, scroll-applied). A box's `id` indexes
    /// `inline_draws[i]`: a loaded image is drawn scaled to the box; otherwise a faint
    /// bordered placeholder rect fills the reserved space.
    fn draw_inline_images(&self, scene: &mut Scene, i: usize, gy: f32) {
        let draws = &self.inline_draws[i];
        if draws.is_empty() {
            return;
        }
        for line in self.layouts[i].lines() {
            for item in line.items() {
                let PositionedLayoutItem::InlineBox(pib) = item else {
                    continue;
                };
                let Some(draw) = draws.get(pib.id as usize) else {
                    continue;
                };
                if draw.spacer {
                    continue;
                }
                let x = self.pad_x as f64 + pib.x as f64;
                let y = gy as f64 + pib.y as f64 + draw.baseline_offset as f64;
                if let Some(checked) = draw.checkbox {
                    self.paint_checkbox(scene, x, y, pib.width as f64, checked);
                    continue;
                }
                match &draw.brush {
                    Some((paint, nat_w, nat_h)) => {
                        draw_paint(
                            scene,
                            paint,
                            (*nat_w, *nat_h),
                            (x, y),
                            (pib.width, pib.height),
                        );
                    }
                    None => {
                        let rect = Rect::new(x, y, x + pib.width as f64, y + pib.height as f64)
                            .to_rounded_rect(3.0);
                        scene.fill(Fill::NonZero, Affine::IDENTITY, self.image_bg, None, &rect);
                        scene.stroke(
                            &Stroke::new(1.0),
                            Affine::IDENTITY,
                            self.image_border,
                            None,
                            &rect,
                        );
                    }
                }
            }
        }
    }

    /// The line of the drawn task checkbox under the screen point `(x, y)` (device px), if
    /// any — a click there toggles the task. (Off the cursor line the `[ ]` text is
    /// hidden, so the click can't be told from its buffer offset.)
    pub fn checkbox_line_at(&self, x: f32, y: f32) -> Option<usize> {
        let n = self.layouts.len();
        if n == 0 {
            return None;
        }
        let cy = y + self.scroll_y;
        let line = self.tops[..n]
            .partition_point(|&t| t <= cy)
            .saturating_sub(1)
            .min(n - 1);
        let draws = &self.inline_draws[line];
        if draws.is_empty() {
            return None;
        }
        let (lx, ly) = (x - self.pad_x, cy - self.real_top(line));
        for row in self.layouts[line].lines() {
            for item in row.items() {
                let PositionedLayoutItem::InlineBox(pib) = item else {
                    continue;
                };
                let Some(draw) = draws.get(pib.id as usize) else {
                    continue;
                };
                let top = pib.y + draw.baseline_offset;
                if draw.checkbox.is_some()
                    && (pib.x..=pib.x + pib.width).contains(&lx)
                    && (top..=top + pib.height).contains(&ly)
                {
                    return Some(line);
                }
            }
        }
        None
    }

    /// Paint a task checkbox of `side` device px at `(x, y)`: a filled rounded square with
    /// a check mark when `checked`, an outlined one otherwise.
    fn paint_checkbox(&self, scene: &mut Scene, x: f64, y: f64, side: f64, checked: bool) {
        let radius = side * 0.22;
        if checked {
            let rect = Rect::new(x, y, x + side, y + side).to_rounded_rect(radius);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                self.checkbox_on,
                None,
                &rect,
            );
            let mut mark = vello::kurbo::BezPath::new();
            mark.move_to((x + side * 0.24, y + side * 0.52));
            mark.line_to((x + side * 0.43, y + side * 0.71));
            mark.line_to((x + side * 0.77, y + side * 0.31));
            let stroke = Stroke::new(side * 0.14)
                .with_caps(vello::kurbo::Cap::Round)
                .with_join(vello::kurbo::Join::Round);
            scene.stroke(&stroke, Affine::IDENTITY, self.checkbox_mark, None, &mark);
        } else {
            let width = (side * 0.09).max(1.0);
            let inset = width / 2.0;
            let rect = Rect::new(x + inset, y + inset, x + side - inset, y + side - inset)
                .to_rounded_rect(radius - inset);
            scene.stroke(
                &Stroke::new(width),
                Affine::IDENTITY,
                self.checkbox_border,
                None,
                &rect,
            );
        }
    }

    /// Paint visible lines: ghost (deleted) rows above each line, then real glyphs.
    pub fn draw(&self, engine: &TextEngine, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        for i in first..last {
            // Shaped ghost rows sit directly above the real line (bottom-aligned); for a
            // capped huge deletion the estimated overflow is the empty gap above them.
            let real_top = self.real_top(i) - self.scroll_y;
            let shaped_h: f32 = self.ghosts[i].iter().map(|g| g.height).sum();
            let mut gy = real_top - shaped_h;
            for ghost in &self.ghosts[i] {
                self.draw_ghost(engine, scene, ghost, gy, viewport_h);
                gy += ghost.height;
            }
            // Highlighter background, then the chips behind inline code, under the real
            // line's glyphs.
            let marks = &self.renders[i].mark_ranges;
            if !marks.is_empty() {
                self.fill_word_ranges(
                    scene,
                    &self.layouts[i],
                    marks,
                    real_top as f64,
                    self.mark_bg,
                );
            }
            let code = &self.renders[i].code_ranges;
            if !code.is_empty() {
                self.fill_word_ranges(scene, &self.layouts[i], code, real_top as f64, self.code_bg);
            }
            // Inline images: paint each at its laid-out box position (a loaded image, or a
            // faint bordered placeholder). Parley left a gap in the glyphs where the box is.
            self.draw_inline_images(scene, i, real_top);
            // The real line, below its ghost block.
            engine.draw_line(scene, &self.layouts[i], (self.pad_x, real_top));
            let misspelled = &self.renders[i].misspelled;
            if !misspelled.is_empty() {
                self.draw_misspelled(scene, &self.layouts[i], misspelled, self.pad_x, real_top);
            }
        }
        // Trailing deletions below the last real line (a hunk anchored past the end).
        let mut gy = self.tops[self.layouts.len()] - self.scroll_y;
        for ghost in &self.trailing_ghosts {
            self.draw_ghost(engine, scene, ghost, gy, viewport_h);
            gy += ghost.height;
        }
    }

    /// Paint one ghost (deleted) row at `gy` — red row band, word-level deletion tint,
    /// then the text — skipping it entirely when it falls outside the viewport.
    fn draw_ghost(
        &self,
        engine: &TextEngine,
        scene: &mut Scene,
        ghost: &Ghost,
        gy: f32,
        viewport_h: f32,
    ) {
        if gy + ghost.height < 0.0 || gy > viewport_h {
            return; // off-screen — cull
        }
        let top = gy as f64;
        let bottom = (gy + ghost.height) as f64;
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            self.diff_colors.deleted_bg,
            None,
            &Rect::new(
                self.pad_x as f64,
                top,
                (self.width - self.pad_x) as f64,
                bottom,
            ),
        );
        match &ghost.body {
            GhostBody::Text { layout, inline } => {
                self.fill_word_ranges(scene, layout, inline, top, self.diff_colors.deleted_inline);
                engine.draw_line(scene, layout, (self.pad_x, gy));
            }
            GhostBody::Row(row) => self.draw_ghost_row(engine, scene, row, top, bottom),
        }
    }

    /// Paint a deleted table row between `top` and `bottom` (over its red row band): the
    /// cell boxes as `draw_tables` paints them, the word-level deletion tint, the text.
    fn draw_ghost_row(
        &self,
        engine: &TextEngine,
        scene: &mut Scene,
        row: &GhostRow,
        top: f64,
        bottom: f64,
    ) {
        let grid = &row.grid;
        let pad_x = self.pad_x;
        let cell_pad_x = self.table_cell_pad_x;
        let bg = if row.header {
            self.table_header_bg
        } else {
            self.table_bg
        };
        for c in 0..grid.col_x.len() {
            let cx = (pad_x + grid.col_x[c]) as f64;
            let box_w = (grid.col_w[c] + 2.0 * cell_pad_x) as f64;
            let rect = Rect::new(cx, top, cx + box_w, bottom);
            scene.fill(Fill::NonZero, Affine::IDENTITY, bg, None, &rect);
            // The header's fill is opaque and would hide the row's red band.
            if row.header {
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    self.diff_colors.deleted_bg,
                    None,
                    &rect,
                );
            }
            scene.stroke(
                &Stroke::new(self.table_border as f64),
                Affine::IDENTITY,
                self.table_border_color,
                None,
                &rect,
            );
        }
        // The deleted columns' boxes: the row is deleted already, so one red band.
        for g in &grid.ghost_cols {
            let cx = (pad_x + g.x) as f64;
            let rect = Rect::new(cx, top, cx + (g.w + 2.0 * cell_pad_x) as f64, bottom);
            self.fill_ghost_cell(scene, &rect, row.header, false);
        }
        let gy = top as f32 + self.table_cell_pad_y;
        let cells = row.cells.iter().enumerate().filter_map(|(c, cell)| {
            let cell = cell.as_ref()?;
            Some((
                pad_x + grid.text_x_for(c, cell.layout.width(), cell_pad_x),
                cell,
            ))
        });
        let ghost_cells = grid
            .ghost_cols
            .iter()
            .zip(&row.ghost_cells)
            .filter_map(|(g, cell)| {
                let cell = cell.as_ref()?;
                Some((pad_x + g.text_x(cell.layout.width(), cell_pad_x), cell))
            });
        for (gx, cell) in cells.chain(ghost_cells) {
            self.fill_display_ranges(
                scene,
                &cell.layout,
                &cell.inline,
                gx as f64,
                gy as f64,
                self.diff_colors.deleted_inline,
            );
            engine.draw_line(scene, &cell.layout, (gx, gy));
        }
    }

    /// Paint a ghost (deleted) column's cell box `rect`: the table's fill (the header's
    /// when `header`), the red tint when `tint` (a ghost row's own red band is already
    /// under its body cells; the header's opaque fill hides it, so a header is always
    /// tinted) and the border.
    fn fill_ghost_cell(&self, scene: &mut Scene, rect: &Rect, header: bool, tint: bool) {
        let bg = if header {
            self.table_header_bg
        } else {
            self.table_bg
        };
        scene.fill(Fill::NonZero, Affine::IDENTITY, bg, None, rect);
        if tint || header {
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                self.diff_colors.deleted_bg,
                None,
                rect,
            );
        }
        scene.stroke(
            &Stroke::new(self.table_border as f64),
            Affine::IDENTITY,
            self.table_border_color,
            None,
            rect,
        );
    }

    /// Paint blockquote gutter rules: one continuous vertical rect per nesting level,
    /// spanning each quote line's full height (so it covers wrapped rows) and tiling
    /// with adjacent quote lines (so multi-line quotes read as one unbroken bar). Call
    /// BEFORE `draw`. `quote_bars[i]` holds each level's x-offset from the line origin.
    pub fn draw_blockquote_gutters(&self, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        for i in first..last {
            let bars = &self.quote_bars[i];
            if bars.is_empty() {
                continue;
            }
            let top = (self.real_top(i) - self.scroll_y) as f64;
            let bottom = (self.tops[i + 1] - self.scroll_y) as f64;
            for &bx in bars {
                let x = (self.pad_x + bx) as f64;
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    self.quote_bar_color,
                    None,
                    &Rect::new(x, top, x + self.quote_bar_width as f64, bottom),
                );
            }
        }
    }

    /// Paint thematic breaks (`---`) as a horizontal rule across the content width,
    /// centered in the line (whose `---` text is hidden). Call BEFORE `draw`.
    pub fn draw_horizontal_rules(&self, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        for i in first..last {
            if !self.renders[i].is_hr {
                continue;
            }
            let mid = (self.real_top(i) + self.tops[i + 1]) / 2.0 - self.scroll_y;
            let h = self.quote_bar_width as f64;
            let x0 = self.pad_x as f64;
            let x1 = (self.width - self.pad_x) as f64;
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                self.quote_bar_color,
                None,
                &Rect::new(x0, mid as f64 - h / 2.0, x1, mid as f64 + h / 2.0),
            );
        }
    }

    /// Paint grid-table rows' cells: background + border rects, and an accent outline
    /// around the caret's cell. The header row's distinct background fill separates it
    /// from the body, so no delimiter rule is drawn (the delimiter line has zero grid
    /// height). Call BEFORE the selection; the cell text follows with `draw_table_text`.
    pub fn draw_tables(&self, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        let pad_x = self.pad_x as f64;
        let cell_pad_x = self.table_cell_pad_x;
        let border = self.table_border as f64;
        let mut outline: Option<Rect> = None;
        for i in first..last {
            let Some((tl, kind)) = &self.table_lines[i] else {
                continue;
            };
            let Some(row_idx) = TableLayout::row_index(*kind) else {
                continue;
            };
            let top = (self.real_top(i) - self.scroll_y) as f64;
            let bottom = (self.tops[i + 1] - self.scroll_y) as f64;
            let header = matches!(kind, RowKind::Header);
            let bg = if header {
                self.table_header_bg
            } else {
                self.table_bg
            };
            let diff = &self.line_diffs[i];
            for c in 0..tl.col_x.len() {
                let cx = pad_x + tl.col_x[c] as f64;
                let box_w = (tl.col_w[c] + 2.0 * cell_pad_x) as f64;
                let rect = Rect::new(cx, top, cx + box_w, bottom);
                scene.fill(Fill::NonZero, Affine::IDENTITY, bg, None, &rect);
                // The header's fill is opaque and would hide the added-row tint under it.
                // An added column is tinted on every row the row tint doesn't cover.
                let added_col = tl.added_cols.contains(&c);
                if (header && diff.is_addition) || (added_col && !diff.is_addition) {
                    scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        self.diff_colors.added_bg,
                        None,
                        &rect,
                    );
                }
                scene.stroke(
                    &Stroke::new(border),
                    Affine::IDENTITY,
                    self.table_border_color,
                    None,
                    &rect,
                );
                if tl.active
                    == Some(CellPos {
                        row: row_idx,
                        col: c,
                    })
                {
                    outline = Some(rect);
                }
            }
            for g in &tl.ghost_cols {
                let cx = pad_x + g.x as f64;
                let rect = Rect::new(cx, top, cx + (g.w + 2.0 * cell_pad_x) as f64, bottom);
                self.fill_ghost_cell(scene, &rect, header, true);
            }
            // Added words in the cells (the row's own text is hidden), over the cell fills.
            if diff.is_addition
                && let Some(slots) = tl.row_layouts.get(row_idx)
            {
                let gy = top + self.table_cell_pad_y as f64;
                for (c, (slot, ranges)) in slots.iter().zip(&diff.cells).enumerate() {
                    let Some(slot) = slot else { continue };
                    let gx = self.pad_x + tl.text_x(c, slot, cell_pad_x);
                    self.fill_display_ranges(
                        scene,
                        &slot.layout,
                        ranges,
                        gx as f64,
                        gy,
                        self.diff_colors.added_inline,
                    );
                }
            }
        }
        // Last, so no neighbouring cell's border paints over it.
        if let Some(rect) = outline {
            scene.stroke(
                &Stroke::new(border * 2.0),
                Affine::IDENTITY,
                self.table_active_border,
                None,
                &rect,
            );
        }
    }

    /// Paint grid-table cells' text (and the chips behind their inline code), over the
    /// cell backgrounds and the selection. Cell layouts are held in the shared
    /// `TableLayout`, so this is pure drawing — no shaping.
    pub fn draw_table_text(&self, engine: &TextEngine, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        let pad_x = self.pad_x;
        let cell_pad_x = self.table_cell_pad_x;
        let cell_pad_y = self.table_cell_pad_y;
        for i in first..last {
            let Some((tl, kind)) = &self.table_lines[i] else {
                continue;
            };
            let Some(row) = TableLayout::row_index(*kind).and_then(|r| tl.row_layouts.get(r))
            else {
                continue;
            };
            let top = self.real_top(i) - self.scroll_y;
            for (c, slot) in row.iter().enumerate() {
                let Some(slot) = slot else { continue };
                let gx = pad_x + tl.text_x(c, slot, cell_pad_x);
                let gy = top + cell_pad_y;
                // Highlighter background and the chip behind inline code, over the cell bg
                // but under the glyphs.
                if !slot.mark_ranges.is_empty() {
                    self.fill_display_ranges(
                        scene,
                        &slot.layout,
                        &slot.mark_ranges,
                        gx as f64,
                        gy as f64,
                        self.mark_bg,
                    );
                }
                if !slot.code_ranges.is_empty() {
                    self.fill_display_ranges(
                        scene,
                        &slot.layout,
                        &slot.code_ranges,
                        gx as f64,
                        gy as f64,
                        self.code_bg,
                    );
                }
                engine.draw_line(scene, &slot.layout, (gx, gy));
                // The word just typed (the caret right after it) isn't marked yet, as on
                // body lines.
                let marked = slot
                    .misspelled
                    .iter()
                    .filter(|r| slot.map.display_to_buffer(r.end) != self.caret);
                self.draw_misspelled(scene, &slot.layout, marked, gx, gy);
            }
            // Git diff: the deleted columns' HEAD text.
            let r = TableLayout::row_index(*kind).unwrap_or(0);
            for g in &tl.ghost_cols {
                if let Some(Some(layout)) = g.cells.get(r) {
                    let gx = pad_x + g.text_x(layout.width(), cell_pad_x);
                    engine.draw_line(scene, layout, (gx, top + cell_pad_y));
                }
            }
        }
    }

    /// Distinct standalone-image URLs across the materialized lines. The shell diffs
    /// these against the shared cache to spawn loads.
    pub fn image_urls(&self) -> &[String] {
        &self.image_urls
    }

    /// `(cache key, source)` of each materialized mermaid diagram, for the shell to
    /// kick off off-thread rendering (mirrors `image_urls`).
    #[cfg(feature = "mermaid")]
    pub fn mermaid_sources(&self) -> &[(String, mermaid::MermaidJob)] {
        &self.mermaid_sources
    }

    /// `(cache key, job)` of each materialized math render, for the shell to kick off
    /// off-thread rendering (mirrors `mermaid_sources`).
    #[cfg(feature = "math")]
    pub fn math_sources(&self) -> &[(String, math::MathJob)] {
        &self.math_sources
    }

    /// Paint standalone-image blocks: a loaded image at its fitted device rect, or a
    /// bordered placeholder box with an alt/status label (pending/broken). Left-aligned
    /// at `pad_x`, inset by `img_vpad`. Call BEFORE `draw` (glyphs, if any, sit on top).
    pub fn draw_images(&self, engine: &mut TextEngine, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        for i in first..last {
            let Some(block) = &self.image_blocks[i] else {
                continue;
            };
            let x = self.pad_x as f64;
            let top = (self.real_top(i) - self.scroll_y + self.img_vpad) as f64;
            match &block.kind {
                ImageBlockKind::Loaded {
                    paint,
                    nat_w,
                    nat_h,
                    dest_w,
                    dest_h,
                } => {
                    draw_paint(scene, paint, (*nat_w, *nat_h), (x, top), (*dest_w, *dest_h));
                }
                ImageBlockKind::Loading | ImageBlockKind::Failed { .. } => {
                    let line_bottom = (self.tops[i + 1] - self.scroll_y) as f64;
                    let x1 = (self.width - self.pad_x) as f64;
                    let bottom = line_bottom - self.img_vpad as f64;
                    let rect = Rect::new(x, top, x1, bottom.max(top)).to_rounded_rect(4.0);
                    scene.fill(Fill::NonZero, Affine::IDENTITY, self.image_bg, None, &rect);
                    scene.stroke(
                        &Stroke::new(1.0),
                        Affine::IDENTITY,
                        self.image_border,
                        None,
                        &rect,
                    );
                    let reason = match &block.kind {
                        ImageBlockKind::Failed { reason } => Some(reason),
                        _ => None,
                    };
                    // Failed: `⚠ <alt>: <error>` when the renderer gave a reason (mermaid/LaTeX
                    // syntax error), so the author sees what to fix; else a generic message.
                    let label = match reason {
                        Some(Some(msg)) if !block.alt.is_empty() => {
                            format!("⚠ {}: {msg}", block.alt)
                        }
                        Some(Some(msg)) => format!("⚠ {msg}"),
                        Some(None) if block.alt.is_empty() => "broken image".to_string(),
                        Some(None) => format!("⚠ {}", block.alt),
                        None if block.alt.is_empty() => "loading image…".to_string(),
                        None => block.alt.clone(),
                    };
                    let pad = self.img_label_size * 0.5;
                    let layout = engine.build_line(
                        &label,
                        1.0,
                        self.img_label_size,
                        UI_LINE_HEIGHT,
                        self.image_border,
                        Some(((x1 - x) as f32 - 2.0 * pad).max(1.0)),
                        &[],
                    );
                    let ly = top as f32 + ((bottom - top) as f32 - layout.height()) * 0.5;
                    engine.draw_line(scene, &layout, (x as f32 + pad, ly.max(top as f32)));
                }
            }
        }
    }

    /// Paint inline-diff backgrounds for added lines (faint full-row bg + stronger
    /// word-change bg). Call BEFORE `draw` so glyphs sit on top.
    /// Paint fenced code blocks as rounded panels behind their lines, the language as a
    /// small label in the top-right corner. Call first: diff tints, selection and glyphs
    /// all go on top.
    pub fn draw_code_blocks(&self, engine: &mut TextEngine, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        let pad = self.code_box_pad as f64;
        let x0 = self.pad_x as f64 - pad;
        let x1 = (self.width - self.pad_x) as f64 + pad;
        for cb in &self.code_boxes {
            if cb.last < first || cb.first >= last || cb.last + 1 >= self.tops.len() {
                continue;
            }
            let y0 = (self.real_top(cb.first) - self.scroll_y) as f64 - pad;
            let y1 = (self.tops[cb.last + 1] - self.scroll_y) as f64 + pad;
            let rect = Rect::new(x0, y0, x1, y1).to_rounded_rect(pad);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                self.code_box_bg,
                None,
                &rect,
            );
            if let Some(lang) = &cb.lang {
                let layout = engine.build_line(
                    lang,
                    1.0,
                    self.code_label_size,
                    UI_LINE_HEIGHT,
                    self.code_label_color,
                    None,
                    &[],
                );
                let x = x1 as f32 - pad as f32 - layout.width();
                engine.draw_line(scene, &layout, (x, y0 as f32 + pad as f32 * 0.5));
            }
        }
    }

    /// Paint the git change bar: a vertical rule in `[x0, x1]` (device px) beside every
    /// changed stretch of the document — deleted (ghost) rows, added/modified lines, and
    /// rendered mermaid/math blocks with a change in their source (full block height).
    /// Adjacent changed rows merge into one bar, so a modified line's old and new versions
    /// share it; lines with no height (folded, collapsed into a rendered block) neither
    /// extend nor break a bar.
    pub fn draw_diff_bars(
        &self,
        scene: &mut Scene,
        viewport_h: f32,
        x0: f32,
        x1: f32,
        color: Color,
    ) {
        for (y0, y1) in self.diff_bar_spans(viewport_h) {
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &Rect::new(
                    x0 as f64,
                    (y0 - self.scroll_y) as f64,
                    x1 as f64,
                    (y1 - self.scroll_y) as f64,
                ),
            );
        }
    }

    /// The vertical extents `(top, bottom)` (device px, before scroll) of the change bars
    /// over the visible lines; see [`Self::draw_diff_bars`].
    fn diff_bar_spans(&self, viewport_h: f32) -> Vec<(f32, f32)> {
        let (first, last) = self.visible_range(viewport_h);
        let n = self.layouts.len();
        // `(top, bottom, changed)` stretches in document order.
        let mut stretches = Vec::with_capacity(2 * (last - first) + 1);
        for i in first..last {
            let real = self.real_top(i);
            stretches.push((self.tops[i], real, true)); // the ghost block (may be empty)
            let changed =
                self.line_diffs[i].is_addition || self.changed_blocks.binary_search(&i).is_ok();
            stretches.push((real, self.tops[i + 1], changed));
        }
        if last == n {
            let top = self.tops[n];
            stretches.push((top, top + self.trailing_ghost_height, true));
        }
        let mut spans = Vec::new();
        let mut bar: Option<(f32, f32)> = None;
        for (top, bottom, changed) in stretches {
            if bottom <= top {
                continue;
            }
            if changed {
                bar = Some(match bar {
                    Some((b0, _)) => (b0, bottom),
                    None => (top, bottom),
                });
            } else if let Some(b) = bar.take() {
                spans.push(b);
            }
        }
        spans.extend(bar);
        spans
    }

    pub fn draw_added_backgrounds(&self, scene: &mut Scene, viewport_h: f32) {
        let (first, last) = self.visible_range(viewport_h);
        for i in first..last {
            let d = &self.line_diffs[i];
            if !d.is_addition {
                continue;
            }
            let top = (self.real_top(i) - self.scroll_y) as f64;
            let bottom = (self.tops[i + 1] - self.scroll_y) as f64;
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                self.diff_colors.added_bg,
                None,
                &Rect::new(
                    self.pad_x as f64,
                    top,
                    (self.width - self.pad_x) as f64,
                    bottom,
                ),
            );
            // Grid row: its added words sit in the cells (the line's own text is hidden)
            // and are painted by `draw_tables`, over the cell fills.
            if self.table_lines[i].is_some() {
                continue;
            }
            self.fill_word_ranges(
                scene,
                &self.layouts[i],
                &d.inline,
                top,
                self.diff_colors.added_inline,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{FONT_SIZE, LINE_HEIGHT, MAX_CONTENT_WIDTH, OUTLINE_WIDTH, PADDING};
    use crate::text_engine::peniko_color;

    /// Device-px content width shared by the image-sizing tests (scale 1.0).
    const TEST_CONTENT_W: f32 = 800.0;

    /// Frame constants for the headless tests — the same source of truth the shell uses,
    /// so the tests track any change to the real frame rather than duplicating literals.
    fn test_params(theme: &EditorTheme, device_width: f32) -> LayoutParams {
        LayoutParams {
            content_x0: 0.0,
            content_w: device_width,
            scale: 1.0,
            pad_x: PADDING,
            pad_top: PADDING,
            pad_bottom: PADDING * 2.0,
            base_font_size: FONT_SIZE,
            line_height: LINE_HEIGHT,
            fg: peniko_color(theme.foreground),
            max_content_width: Some(MAX_CONTENT_WIDTH),
        }
    }

    /// Encode a solid RGBA image of the given size to PNG, decode it into the cache
    /// under `url`, and return that URL's `ImageRef`.
    fn cache_image(cache: &ImageCache, url: &str, w: u32, h: u32) -> ImageRef {
        use image::{ImageFormat, RgbaImage};
        use std::io::Cursor;
        let img = RgbaImage::from_pixel(w, h, image::Rgba([1, 2, 3, 255]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        cache.set_loaded(url, crate::image_cache::decode(&buf).unwrap());
        ImageRef {
            url: url.to_string(),
            alt: String::new(),
        }
    }

    /// Any image at least as wide as the body fills the full content width (aspect
    /// preserved), with no height cap — so a tall-but-wide-enough image isn't shrunk
    /// below the body width. A smaller image keeps its intrinsic size (no upscale).
    #[test]
    fn image_block_fills_width_preserving_aspect() {
        let cache = ImageCache::new();
        let content_w = TEST_CONTENT_W;
        let vpad = IMG_VPAD;

        // Wide: 2000x100 → clamps to content width, height scaled to keep aspect.
        let wide = cache_image(&cache, "wide", 2000, 100);
        let (block, _) = build_image_block(&cache, &wide, content_w, 1.0, vpad);
        let ImageBlockKind::Loaded { dest_w, dest_h, .. } = block.kind else {
            panic!("expected loaded");
        };
        assert!(
            (dest_w - content_w).abs() < 0.5,
            "wide image fills content width"
        );
        assert!(
            (dest_h - content_w * 100.0 / 2000.0).abs() < 0.5,
            "aspect preserved"
        );

        // Tall but wide enough: 1000x2000 → still fills the width (no cap), height
        // follows aspect (1600), rather than being shrunk to fit a height limit.
        let big = cache_image(&cache, "big", 1000, 2000);
        let (block, _) = build_image_block(&cache, &big, content_w, 1.0, vpad);
        let ImageBlockKind::Loaded { dest_w, dest_h, .. } = block.kind else {
            panic!("expected loaded");
        };
        assert!(
            (dest_w - content_w).abs() < 0.5,
            "fills width even when tall"
        );
        assert!(
            (dest_h - content_w * 2000.0 / 1000.0).abs() < 0.5,
            "height uncapped"
        );

        // Small: 40x30, under the width → shown at intrinsic size (no upscale).
        let small = cache_image(&cache, "small", 40, 30);
        let (block, block_h) = build_image_block(&cache, &small, content_w, 1.0, vpad);
        let ImageBlockKind::Loaded { dest_w, dest_h, .. } = block.kind else {
            panic!("expected loaded");
        };
        assert_eq!(
            (dest_w, dest_h),
            (40.0, 30.0),
            "small image is not upscaled"
        );
        assert!(
            (block_h - (30.0 + 2.0 * vpad)).abs() < 0.5,
            "block adds vertical padding"
        );
    }

    /// An uncached (still-loading) URL gets a fixed placeholder block height.
    #[test]
    fn image_block_placeholder_height_when_unloaded() {
        let cache = ImageCache::new();
        let img = ImageRef {
            url: "pending.png".to_string(),
            alt: "x".to_string(),
        };
        let (block, block_h) = build_image_block(&cache, &img, TEST_CONTENT_W, 1.0, IMG_VPAD);
        assert!(matches!(block.kind, ImageBlockKind::Loading));
        assert_eq!(block_h, IMG_PLACEHOLDER_H);
    }

    /// The pure IME splice: text is `text[..caret] + preedit + text[caret..]`, runs
    /// before the caret are untouched, runs at/after shift by `preedit.len()`, and
    /// exactly one underline run covers the composition span.
    #[test]
    fn splice_preedit_inserts_underlined_composition() {
        let fg = Color::WHITE;
        let text = "abcdef";
        let before = StyleRun::new(0..2, fg); // entirely before the caret
        let after = StyleRun::new(4..6, fg); // entirely at/after the caret
        let runs = vec![before, after];
        let caret = 3;
        let preedit = "XY"; // len 2
        let (out_text, out_runs) = splice_preedit(text, &runs, caret, preedit, fg);
        assert_eq!(out_text, "abcXYdef");
        assert_eq!(out_runs[0].range, 0..2, "run before caret is unchanged");
        assert_eq!(
            out_runs[1].range,
            6..8,
            "run at/after caret shifts by preedit.len()"
        );
        let unders: Vec<_> = out_runs.iter().filter(|r| r.underline).collect();
        assert_eq!(unders.len(), 1, "exactly one underline run");
        assert_eq!(unders[0].range, 3..5, "underline covers the preedit span");
    }

    #[test]
    fn tops_prefix_sum_has_n_plus_one() {
        let heights = [10.0, 20.0, 5.0];
        let tops = compute_tops(&heights, 4.0);
        assert_eq!(tops.len(), 4); // n + 1
        assert_eq!(tops, vec![4.0, 14.0, 34.0, 39.0]);
    }

    #[test]
    fn tops_empty_doc() {
        let tops = compute_tops(&[], 4.0);
        assert_eq!(tops, vec![4.0]); // just the padding top
    }

    /// Build a DocLayout-like fixture from raw heights to test visibility math
    /// without a GPU/font stack.
    fn fixture(heights: &[f32], pad_top: f32, pad_bottom: f32) -> DocLayout {
        DocLayout {
            layouts: heights
                .iter()
                .map(|_| Rc::new(parley::Layout::new()))
                .collect(),
            renders: heights
                .iter()
                .map(|_| {
                    Rc::new(LineRender {
                        text: String::new(),
                        font_size: 18.0,
                        runs: Vec::new(),
                        map: SegmentMap::identity("", 0).1,
                        content_start: 0,
                        quote_bar_bytes: Vec::new(),
                        is_hr: false,
                        image: None,
                        code_ranges: Vec::new(),
                        mark_ranges: Vec::new(),
                        inline_images: Vec::new(),
                        inline_math: Vec::new(),
                        inline_checkboxes: Vec::new(),
                        misspelled: Vec::new(),
                        table: None,
                    })
                })
                .collect(),
            line_ranges: heights.iter().map(|_| 0..0).collect(),
            line_diffs: heights.iter().map(|_| LineDiff::default()).collect(),
            ghosts: heights.iter().map(|_| Vec::new()).collect(),
            ghost_height: heights.iter().map(|_| 0.0).collect(),
            trailing_ghosts: Vec::new(),
            trailing_ghost_height: 0.0,
            changed_blocks: Vec::new(),
            quote_bars: heights.iter().map(|_| Vec::new()).collect(),
            image_blocks: heights.iter().map(|_| None).collect(),
            inline_draws: heights.iter().map(|_| Vec::new()).collect(),
            image_urls: Vec::new(),
            #[cfg(feature = "mermaid")]
            mermaid_sources: Vec::new(),
            #[cfg(feature = "math")]
            math_sources: Vec::new(),
            img_vpad: 0.0,
            img_label_size: 14.0,
            image_border: Color::TRANSPARENT,
            image_bg: Color::TRANSPARENT,
            code_bg: Color::TRANSPARENT,
            mark_bg: Color::TRANSPARENT,
            code_boxes: Vec::new(),
            code_box_bg: Color::TRANSPARENT,
            checkbox_on: Color::TRANSPARENT,
            checkbox_mark: Color::TRANSPARENT,
            checkbox_border: Color::TRANSPARENT,
            misspelled_color: Color::TRANSPARENT,
            misspelled_width: 1.0,
            caret: 0,
            code_box_pad: 0.0,
            code_label_size: 12.0,
            code_label_color: Color::TRANSPARENT,
            table_lines: heights.iter().map(|_| None).collect(),
            table_cell_pad_x: 0.0,
            table_cell_pad_y: 0.0,
            table_border: 0.0,
            table_border_color: Color::TRANSPARENT,
            table_bg: Color::TRANSPARENT,
            table_header_bg: Color::TRANSPARENT,
            table_active_border: Color::TRANSPARENT,
            quote_bar_width: 2.0,
            quote_bar_color: Color::TRANSPARENT,
            measured_start: 0,
            measured_count: heights.len(),
            preedit_caret: None,
            diff_colors: DiffColors {
                added_bg: Color::TRANSPARENT,
                added_inline: Color::TRANSPARENT,
                deleted_bg: Color::TRANSPARENT,
                deleted_inline: Color::TRANSPARENT,
            },
            tops: compute_tops(heights, pad_top),
            scroll_y: 0.0,
            width: 100.0,
            pad_top,
            pad_bottom,
            pad_x: 0.0,
        }
    }

    #[test]
    fn visible_range_covers_viewport() {
        // 5 lines of height 10, pad_top 0 => tops [0,10,20,30,40,50]
        let doc = fixture(&[10.0; 5], 0.0, 0.0);
        // Viewport [0,25) => lines 0,1,2 (line 2 spans 20..30, intersects).
        assert_eq!(doc.visible_range(25.0), (0, 3));
        // Scrolled to 25, viewport height 20 => [25,45) => lines 2,3,4.
        let mut doc = doc;
        doc.scroll_y = 25.0;
        assert_eq!(doc.visible_range(20.0), (2, 5));
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut doc = fixture(&[10.0; 5], 0.0, 0.0); // content height 50
        doc.scroll_by(1000.0, 20.0);
        assert_eq!(doc.scroll_y, 30.0); // 50 - 20
        doc.scroll_by(-1000.0, 20.0);
        assert_eq!(doc.scroll_y, 0.0);
    }

    #[test]
    fn short_doc_has_no_scroll() {
        let mut doc = fixture(&[10.0; 2], 0.0, 0.0); // content 20 < viewport 100
        doc.scroll_by(50.0, 100.0);
        assert_eq!(doc.scroll_y, 0.0);
        assert_eq!(doc.max_scroll(100.0), 0.0);
    }

    /// The load-bearing Phase 4 path: a real layout, caret geometry, and click
    /// hit-testing must round-trip through Parley + the segment map. Runs headless
    /// (fonts, no GPU).
    #[test]
    fn caret_and_hit_test_roundtrip() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let mut buffer: Buffer = "hello world\nsecond line here\n".parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            0,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        // Several buffer offsets (incl. second line) should map to a caret rect
        // whose center hit-tests back to the same offset.
        for &off in &[0usize, 6, 11, 12, 19, 27] {
            let (x0, y0, x1, y1) = doc.caret_rect(off, 2.0).expect("caret rect");
            let cx = ((x0 + x1) / 2.0) as f32;
            let cy = ((y0 + y1) / 2.0) as f32;
            let got = doc.hit_test(cx, cy).expect("hit test");
            assert_eq!(got, off, "offset {off} round-trip (got {got})");
        }
    }

    /// Folding integration: hidden lines get zero height, so `tops` ties across the
    /// folded run, `content_height` drops by exactly the folded lines' heights, and a
    /// click just below the fold resolves to the first visible line after it. This is
    /// the load-bearing virtualization invariant the plan flags as riskiest.
    #[test]
    fn folded_lines_are_zero_height() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let mut buffer: Buffer = "line0\nline1\nline2\nline3\nline4\n".parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let build = |engine: &mut TextEngine, folds: &[Range<usize>]| {
            DocLayout::build(
                engine,
                &mut LineCache::new(),
                &mut RenderCache::new(),
                &mut HeightCache::new(),
                &mut TableCache::new(),
                0,
                &snapshot,
                &theme,
                None,
                None,
                &ImageCache::new(),
                0,
                &params,
                None,
                0,
                f32::INFINITY,
                folds,
                &(0..0),
                &std::collections::HashMap::new(),
            )
        };
        let full = build(&mut engine, &[]);
        let folded = build(&mut engine, std::slice::from_ref(&(1..3))); // hide lines 1 and 2

        // Lines 1 and 2 collapse: their tops tie, and content height drops by exactly
        // the height those two lines occupied in the unfolded layout.
        assert_eq!(folded.tops[1], folded.tops[2]);
        assert_eq!(folded.tops[2], folded.tops[3]);
        let hidden_h = full.tops[3] - full.tops[1];
        assert!((full.content_height() - folded.content_height() - hidden_h).abs() < 1e-3);

        // A click at the y where line 3 now sits resolves to line 3 (not a hidden line).
        let y3 = folded.line_top_screen(3).expect("line 3 visible") + 1.0;
        let hit = folded.hit_test(folded.pad_x + 1.0, y3).expect("hit");
        assert_eq!(folded.line_of(hit), 3);
    }

    /// The outline-panel inset: shrinking the horizontal content region to
    /// `content_w = W - OUTLINE_WIDTH` narrows the doc's draw origin / body width and
    /// caps `self.width` at the region edge (not the window edge), so full-width diff
    /// backgrounds stop at the panel. Caret geometry still round-trips within the region.
    #[test]
    fn content_region_inset_narrows_layout() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let mut buffer: Buffer = "hello world\nsecond line here\n".parse().unwrap();
        let snapshot = buffer.render_snapshot();

        let window_w = 1100.0f32;
        let scale = 1.0f32;
        let content_w = window_w - OUTLINE_WIDTH * scale; // 860, below MAX_CONTENT_WIDTH
        let params = LayoutParams {
            content_x0: 0.0,
            content_w,
            scale,
            pad_x: PADDING,
            pad_top: PADDING,
            pad_bottom: PADDING * 2.0,
            base_font_size: FONT_SIZE,
            line_height: LINE_HEIGHT,
            fg: peniko_color(theme.foreground),
            max_content_width: Some(MAX_CONTENT_WIDTH),
        };
        let mut build = |params: &LayoutParams| {
            DocLayout::build(
                &mut engine,
                &mut LineCache::new(),
                &mut RenderCache::new(),
                &mut HeightCache::new(),
                &mut TableCache::new(),
                0,
                &snapshot,
                &theme,
                None,
                None,
                &ImageCache::new(),
                0,
                params,
                None,
                0,
                f32::INFINITY,
                &[],
                &(0..0),
                &std::collections::HashMap::new(),
            )
        };
        let doc = build(&params);
        // `self.width` is the region edge, not the window edge — diff backgrounds fill
        // to here so they stop at the panel.
        assert_eq!(doc.width, content_w);
        // Region narrower than MAX_CONTENT_WIDTH → the body just uses base padding.
        assert_eq!(doc.pad_x, PADDING * scale);
        // The drawable body is inset symmetrically inside the region, never past its edge.
        let body_right = doc.width - doc.pad_x;
        assert!(body_right <= content_w);

        // The full-width case (panel closed) keeps the window edge and centers the body.
        let full = LayoutParams {
            content_w: window_w,
            ..params
        };
        let doc_full = build(&full);
        assert_eq!(doc_full.width, window_w);
        assert!(
            doc_full.pad_x > doc.pad_x,
            "wider region → larger centering inset"
        );

        // Caret still round-trips within the narrowed region.
        for &off in &[0usize, 6, 11] {
            let (x0, _, x1, _) = doc.caret_rect(off, 2.0).expect("caret rect");
            assert!(x0 >= doc.pad_x as f64 - 1.0 && x1 <= doc.width as f64);
        }
    }

    #[test]
    fn scroll_line_to_top_pins_and_clamps() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let src = (0..40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut buffer: Buffer = src.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 800.0);
        let viewport_h = 200.0;
        let mut doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            0,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );

        // A mid-document line: its top pins to the viewport top exactly.
        doc.scroll_line_to_top(10, viewport_h);
        assert_eq!(doc.scroll_y, doc.tops[10]);

        // Scrolling to a line near the end clamps to `max_scroll` (can't scroll past
        // the document bottom), so `scroll_y` never exceeds the clamp.
        doc.scroll_line_to_top(39, viewport_h);
        assert_eq!(doc.scroll_y, doc.max_scroll(viewport_h));

        // An out-of-range line index saturates to the last entry rather than panicking.
        doc.scroll_line_to_top(9999, viewport_h);
        assert_eq!(doc.scroll_y, doc.max_scroll(viewport_h));
    }

    /// Home / End on a wrapped line stop at the visual row's edges; the first row's
    /// start and the last row's end are left to the source-line move (`None`).
    #[test]
    fn visual_row_boundary_follows_the_wrapped_rows() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let text = format!("{}end\nshort\n", "word ".repeat(80));
        let mut buf: Buffer = text.parse().unwrap();
        let snapshot = buf.render_snapshot();
        let params = test_params(&theme, 400.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            usize::MAX,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        let rows: Vec<_> = doc.layouts[0].lines().map(|l| l.text_range()).collect();
        assert!(rows.len() >= 3, "the long line wraps: {rows:?}");

        // First row: Home is the line's (None), End stops before the wrapping space.
        assert_eq!(doc.visual_row_boundary(2, false), None);
        let end0 = doc.visual_row_boundary(2, true).unwrap();
        assert_eq!(end0, rows[0].end - 1);
        assert_eq!(&text[end0 - 4..end0 + 1], "word ");
        let caret_row = |off| doc.caret_rect(off, 2.0).unwrap().1;
        assert_eq!(caret_row(end0), caret_row(2), "End stays on the row");

        // A middle row: both edges are its own.
        let mid = rows[1].start + 2;
        assert_eq!(doc.visual_row_boundary(mid, false), Some(rows[1].start));
        assert_eq!(doc.visual_row_boundary(mid, true), Some(rows[1].end - 1));

        // Last row: End is the line's; a short line has no rows of its own.
        let last = rows.last().unwrap().start + 1;
        assert_eq!(doc.visual_row_boundary(last, true), None);
        assert_eq!(
            doc.visual_row_boundary(last, false),
            Some(rows.last().unwrap().start)
        );
        let short = text.find("short").unwrap() + 2;
        assert_eq!(doc.visual_row_boundary(short, false), None);
        assert_eq!(doc.visual_row_boundary(short, true), None);
    }

    /// Ghost (deleted) rows offset the real line below them, and clicks in a ghost
    /// block are inert. Locks the Phase 5b interleave math (the plan's defect surface).
    #[test]
    fn ghost_rows_offset_and_are_inert() {
        use crate::buffer::Buffer;
        use crate::diff::DiffState;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let old_text = "line one\nline two\n";
        let new_text = "line one changed here\nline two\n";
        let mut base: Buffer = old_text.parse().unwrap();
        let diff = DiffState::compute(base.render_snapshot(), old_text, new_text);
        assert!(diff.has_hunks());

        let mut buf: Buffer = new_text.parse().unwrap();
        let snapshot = buf.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            Some(&diff),
            None,
            &ImageCache::new(),
            usize::MAX,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        // Line 0's changed version has a deleted ghost stacked above it.
        assert!(doc.ghost_height[0] > 0.0, "expected a ghost above line 0");
        // The real line begins below its ghost block, and the caret follows.
        assert!(doc.real_top(0) > doc.tops[0]);
        let (_, cy0, _, _) = doc.caret_rect(0, 2.0).unwrap();
        assert!(cy0 as f32 >= doc.real_top(0) - 1.0);
        // A click in the ghost block is inert → maps to the real line start (offset 0).
        let ghost_mid = doc.tops[0] + doc.ghost_height[0] * 0.5;
        assert_eq!(doc.hit_test(50.0, ghost_mid), Some(0));
    }

    /// Build a diff-view layout of `new_text` against HEAD `old_text`, everything laid out.
    fn diff_doc(engine: &mut TextEngine, old_text: &str, new_text: &str) -> DocLayout {
        use crate::buffer::Buffer;
        use crate::diff::DiffState;
        let theme = EditorTheme::dracula();
        let mut base: Buffer = old_text.parse().unwrap();
        let diff = DiffState::compute(base.render_snapshot(), old_text, new_text);
        let mut buf: Buffer = new_text.parse().unwrap();
        let snapshot = buf.render_snapshot();
        let params = test_params(&theme, 1200.0);
        DocLayout::build(
            engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            Some(&diff),
            None,
            &ImageCache::new(),
            usize::MAX,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        )
    }

    /// A deleted row of a grid table is laid out as cells on the current table's columns
    /// (not as raw pipe text), with the deleted words marked in their own cell; the added
    /// row marks its words per cell too.
    #[test]
    fn deleted_table_row_renders_as_cells() {
        let mut engine = TextEngine::new();
        let old = "| Key | Value |\n|-----|-------|\n| one | old text |\n";
        let new = "| Key | Value |\n|-----|-------|\n| one | new text |\n";
        let doc = diff_doc(&mut engine, old, new);
        let (tl, _) = doc.table_lines[2].as_ref().expect("line 2 is a grid row");
        let [ghost] = doc.ghosts[2].as_slice() else {
            panic!("expected one ghost above line 2");
        };
        let GhostBody::Row(row) = &ghost.body else {
            panic!("the deleted table row should render as cells");
        };
        assert!(
            Rc::ptr_eq(&row.grid, tl),
            "uses the current table's columns"
        );
        assert!(!row.header);
        assert_eq!(row.cells.len(), 2);
        let cell = |c: usize| row.cells[c].as_ref().unwrap();
        assert!(cell(0).inline.is_empty(), "unchanged cell has no marks");
        assert!(
            !cell(1).inline.is_empty(),
            "the deleted word is marked in its cell"
        );
        assert!(doc.line_diffs[2].is_addition);
        assert!(doc.line_diffs[2].cells[0].is_empty());
        assert!(!doc.line_diffs[2].cells[1].is_empty());
    }

    /// A changed header row's ghost is a bold header row.
    #[test]
    fn deleted_header_row_renders_bold() {
        let mut engine = TextEngine::new();
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let new = "| A | Bee |\n|---|---|\n| 1 | 2 |\n";
        let doc = diff_doc(&mut engine, old, new);
        let GhostBody::Row(row) = &doc.ghosts[0][0].body else {
            panic!("the deleted header should render as cells");
        };
        assert!(row.header);
    }

    /// An added column is tinted, not a reason to show the whole table twice: no ghost
    /// rows, the column marked, and the change bar along the table.
    #[test]
    fn added_column_is_marked_not_duplicated() {
        let mut engine = TextEngine::new();
        let old = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let new = "| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n";
        let doc = diff_doc(&mut engine, old, new);
        assert!(doc.ghosts.iter().all(|g| g.is_empty()), "no ghost rows");
        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        assert_eq!(tl.added_cols, vec![2]);
        assert!(tl.ghost_cols.is_empty());
        assert!(!doc.diff_bar_spans(f32::INFINITY).is_empty());
    }

    /// A deleted column is drawn as a ghost column where it was, holding each row's HEAD
    /// value, no wider than its cap; the real columns make room for it.
    #[test]
    fn deleted_column_becomes_a_ghost_column() {
        let mut engine = TextEngine::new();
        let long = "a rather long value that would make a wide column on its own";
        let old = format!("| A | Gone | B |\n|---|---|---|\n| 1 | {long} | 2 |\n| 3 | x | 4 |\n");
        let new = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let doc = diff_doc(&mut engine, &old, new);
        assert!(doc.ghosts.iter().all(|g| g.is_empty()), "no ghost rows");
        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        let [g] = tl.ghost_cols.as_slice() else {
            panic!("one ghost column");
        };
        assert_eq!(g.old_col, 1);
        assert!(g.w <= GHOST_COL_MAX_W + 0.5, "capped: {}", g.w);
        assert_eq!(g.cells.len(), 3, "header and two rows");
        assert!(g.cells.iter().all(|c| c.is_some()));
        // Between column A and column B.
        assert!(g.x > tl.col_x[0] + tl.col_w[0]);
        assert!(g.x + g.w < tl.col_x[1]);
    }

    /// A row deleted from a table that also lost a column: its ghost sits on the current
    /// grid, each HEAD cell in its kept column or in the ghost column.
    #[test]
    fn ghost_row_maps_onto_changed_columns() {
        let mut engine = TextEngine::new();
        let old = "| A | Gone | B |\n|---|---|---|\n| 1 | x | 2 |\n| 3 | y | 4 |\n";
        let new = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let doc = diff_doc(&mut engine, old, new);
        let (tl, _) = doc.table_lines[2].as_ref().unwrap();
        let ghost = doc
            .ghosts
            .iter()
            .flatten()
            .chain(doc.trailing_ghosts.iter())
            .find_map(|g| match &g.body {
                GhostBody::Row(row) => Some(row),
                _ => None,
            })
            .expect("the deleted row renders as cells");
        assert!(Rc::ptr_eq(&ghost.grid, tl), "on the current grid");
        assert_eq!(ghost.cells.len(), 2);
        assert!(ghost.cells.iter().all(|c| c.is_some()));
        assert_eq!(ghost.ghost_cells.len(), 1);
        assert!(ghost.ghost_cells[0].is_some(), "\"y\" in the ghost column");
    }

    /// The change bar spans a modified line's ghost and its new version as one bar, a
    /// pure deletion's ghost alone, and nothing over unchanged lines.
    #[test]
    fn diff_bars_group_old_and_new_versions() {
        let mut engine = TextEngine::new();
        let old = "same\nold line\nsame\ngone\nsame\n";
        let new = "same\nnew line\nsame\nsame\n";
        let doc = diff_doc(&mut engine, old, new);
        let spans = doc.diff_bar_spans(f32::INFINITY);
        assert_eq!(spans.len(), 2, "{spans:?}");
        // Line 1: from the top of its ghost to the bottom of the new line.
        assert_eq!(spans[0], (doc.tops[1], doc.tops[2]));
        // The deletion hangs above line 3, which itself is unchanged.
        assert_eq!(spans[1], (doc.tops[3], doc.real_top(3)));
        assert!(doc.ghost_height[3] > 0.0);
    }

    /// Trailing deletions (a hunk anchored past the last line, with no final newline) must
    /// render as trailing ghost rows below the last line — they used to vanish entirely.
    #[test]
    fn trailing_deletions_render_as_ghosts() {
        use crate::buffer::Buffer;
        use crate::diff::DiffState;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let old_text = "keep\ndelete one\ndelete two\n";
        let new_text = "keep"; // no trailing newline; the last two lines were deleted
        let mut base: Buffer = old_text.parse().unwrap();
        let diff = DiffState::compute(base.render_snapshot(), old_text, new_text);
        assert!(diff.has_hunks());

        let mut buf: Buffer = new_text.parse().unwrap();
        let snapshot = buf.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snapshot,
            &theme,
            Some(&diff),
            None,
            &ImageCache::new(),
            usize::MAX,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        assert!(
            !doc.trailing_ghosts.is_empty(),
            "trailing deletion should render ghost rows (was: vanished)"
        );
        assert!(doc.trailing_ghost_height > 0.0);
        // Trailing ghost height is included in the scroll extent.
        assert!(doc.content_height() > doc.tops[doc.line_count()]);
    }

    /// The layout cache reuses unchanged lines: a warm rebuild (cache populated) takes
    /// every line's layout from the cache instead of shaping it again. Also exercises
    /// that a bounded set of entries survives (one per distinct line content). Checked
    /// by identity, not by timing: on a busy CI runner the warm build can come out
    /// slower than the cold one.
    #[test]
    fn line_cache_reuses_unchanged_lines() {
        use crate::buffer::Buffer;
        use std::time::Instant;
        let mut engine = TextEngine::new();
        let mut cache = LineCache::new();
        let theme = EditorTheme::dracula();
        // Distinct lines so each is a unique cache entry (the real scenario).
        let text: String = (0..400)
            .map(|i| format!("Line {i}: the quick brown fox jumps over the lazy dog.\n"))
            .collect();
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1000.0);
        let build = |engine: &mut TextEngine, cache: &mut LineCache| {
            DocLayout::build(
                engine,
                cache,
                &mut RenderCache::new(),
                &mut HeightCache::new(),
                &mut TableCache::new(),
                0,
                &snapshot,
                &theme,
                None,
                None,
                &ImageCache::new(),
                0,
                &params,
                None,
                0,
                f32::INFINITY,
                &[],
                &(0..0),
                &std::collections::HashMap::new(),
            )
        };
        let t0 = Instant::now();
        let cold_doc = build(&mut engine, &mut cache);
        let cold = t0.elapsed();
        let t1 = Instant::now();
        let warm_doc = build(&mut engine, &mut cache);
        let warm = t1.elapsed();
        println!("[cache] cold={cold:?} warm={warm:?}");
        assert_eq!(
            cache.map.len(),
            401,
            "one entry per distinct line (+trailing)"
        );
        assert_eq!(cold_doc.layouts.len(), warm_doc.layouts.len());
        assert!(
            cold_doc
                .layouts
                .iter()
                .zip(&warm_doc.layouts)
                .all(|(a, b)| Rc::ptr_eq(a, b)),
            "the warm rebuild reuses every cached layout"
        );
    }

    /// The render cache must recompute the cursor's line (marker reveal is
    /// cursor-dependent) while reusing others — the "don't serve a stale cursor
    /// line" correctness catch. Two builds share one RenderCache at the same buffer
    /// version but different cursor positions; the heading's `# ` hides/reveals.
    #[test]
    fn render_cache_recomputes_cursor_line() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let mut line_cache = LineCache::new();
        let mut render_cache = RenderCache::new();
        // "# Title\n" then a body line. Heading content "Title" starts at buffer 2.
        let mut buffer: Buffer = "# Title\nbody line two\n".parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let build =
            |engine: &mut TextEngine, lc: &mut LineCache, rc: &mut RenderCache, cursor: usize| {
                DocLayout::build(
                    engine,
                    lc,
                    rc,
                    &mut HeightCache::new(),
                    &mut TableCache::new(),
                    7,
                    &snapshot,
                    &theme,
                    None,
                    None,
                    &ImageCache::new(),
                    cursor,
                    &params,
                    None,
                    0,
                    f32::INFINITY,
                    &[],
                    &(0..0),
                    &std::collections::HashMap::new(),
                )
            };

        // Cursor on the body line (offset 10) → heading `# ` is hidden.
        let doc_off = build(&mut engine, &mut line_cache, &mut render_cache, 10);
        assert_eq!(
            doc_off.line_map(0).unwrap().buffer_to_display(2),
            0,
            "with cursor off the heading, `# ` is hidden so content starts at display 0"
        );

        // Same cache + version, cursor now on the heading (offset 0) → `# ` revealed.
        let doc_on = build(&mut engine, &mut line_cache, &mut render_cache, 0);
        assert_eq!(
            doc_on.line_map(0).unwrap().buffer_to_display(2),
            2,
            "cursor on the heading must recompute it (not serve the stale hidden render)"
        );
    }

    /// Virtualization: with a small `measure_to_y`, a large doc materializes only the
    /// top band, leaves the rest height-estimated, keeps the visible range inside the
    /// materialized set (no blank draws), and still round-trips caret↔hit-test on-screen.
    #[test]
    fn virtualized_build_materializes_only_visible() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let text: String = (0..3000)
            .map(|i| format!("Line {i}: the quick brown fox jumps over the lazy dog.\n"))
            .collect();
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let viewport_h = 600.0f32;
        let params = test_params(&theme, 1000.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            1,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            0,
            &params,
            None,
            0, // anchor at the top
            viewport_h,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        let n = doc.line_count();
        assert!(n >= 3000);
        assert!(
            doc.measured_count < n,
            "should estimate the tail, got measured_count={} of {n}",
            doc.measured_count
        );
        assert!(
            doc.measured_count >= 10,
            "should materialize at least the visible band, got {}",
            doc.measured_count
        );
        // The viewport never reaches into estimated lines at the top.
        assert!(!doc.needs_remeasure(viewport_h));
        let (first, last) = doc.visible_range(viewport_h);
        assert_eq!(first, 0);
        assert!(
            last <= doc.measured_count,
            "visible range {last} must stay within materialized {}",
            doc.measured_count
        );
        // Caret at the top round-trips through a materialized line.
        let (x0, y0, x1, y1) = doc.caret_rect(0, 2.0).expect("caret");
        let got = doc
            .hit_test(((x0 + x1) / 2.0) as f32, ((y0 + y1) / 2.0) as f32)
            .expect("hit");
        assert_eq!(got, 0);
        // Total content height is finite (estimated tail contributes real numbers).
        assert!(doc.content_height().is_finite() && doc.content_height() > 0.0);
    }

    /// Building around a deep anchor virtualizes BOTH the head (lines above) and the
    /// tail — the O(visible) win regardless of scroll depth — while keeping the band
    /// around the anchor fully laid out.
    #[test]
    fn virtualized_build_around_deep_anchor() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let text: String = (0..3000)
            .map(|i| format!("Line {i}: the quick brown fox jumps over the lazy dog.\n"))
            .collect();
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let viewport_h = 600.0f32;
        let params = test_params(&theme, 1000.0);
        let anchor = 1500usize;
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            1,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            0,
            &params,
            None,
            anchor,
            viewport_h,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        let n = doc.line_count();
        // Head virtualized: the band starts near the anchor, not at line 0.
        assert!(
            doc.measured_start > 0 && doc.measured_start <= anchor,
            "head should be virtualized around the anchor, got start={}",
            doc.measured_start
        );
        // Tail virtualized: the band ends past the anchor but well before the end.
        assert!(
            doc.measured_count > anchor && doc.measured_count < n,
            "band should cover the anchor and estimate the tail, got count={} of {n}",
            doc.measured_count
        );
        // Only band lines are laid out; head + tail are empty placeholders (height 0),
        // while the band's lines have real, non-zero layouts.
        assert_eq!(doc.layouts[0].height(), 0.0, "head line placeholder");
        assert_eq!(doc.layouts[n - 1].height(), 0.0, "tail line placeholder");
        assert!(
            doc.layouts[anchor].height() > 0.0,
            "anchor line materialized"
        );
        // The band is far smaller than the document (true O(visible)).
        assert!(
            doc.measured_count - doc.measured_start < 400,
            "materialized band {} should be a small window of {n}",
            doc.measured_count - doc.measured_start
        );
    }

    /// A diagram taller than the viewport, wheel-scrolled the way the shell does it
    /// (`scroll_by`, then rebuild at the scroll anchor and re-pin when `needs_remeasure`):
    /// the scroll must reach the document end, and every line on screen must be laid out
    /// after each rebuild — the band has to cover the viewport from where it *starts*
    /// inside the tall line, not from that line's top (else the text below the diagram
    /// stays an un-drawn, height-estimated gap that no rebuild ever fills).
    #[cfg(feature = "mermaid")]
    #[test]
    fn wheel_scroll_through_tall_diagram_lays_out_what_is_visible() {
        use crate::buffer::Buffer;
        use crate::image_cache::{ImagePaint, LoadedImage};
        use vello::peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat};

        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let source = "flowchart TB\n  A --> B\n";
        let mut text: String = (0..20).map(|i| format!("Before {i}.\n")).collect();
        text.push_str("```mermaid\n");
        text.push_str(source);
        text.push_str("```\n");
        text.extend((0..300).map(|i| format!("After {i}: the quick brown fox.\n")));
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let fence = 20usize;
        let viewport_h = 600.0f32;
        let params = test_params(&theme, 1000.0);

        // The diagram, already rendered: 700×3000 logical, five viewports tall.
        let images = ImageCache::new();
        let pixel = ImageData {
            data: Blob::new(std::sync::Arc::new(vec![0u8; 4])),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 1,
            height: 1,
        };
        images.set_loaded(
            &mermaid::key_for(&mermaid::MermaidJob {
                source: source.to_string(),
                light: theme.is_light(),
            }),
            LoadedImage {
                paint: ImagePaint::Raster(ImageBrush::new(pixel)),
                width: 1,
                height: 1,
                display_w: 700.0,
                display_h: 3000.0,
                baseline: None,
            },
        );

        let mut height_cache = HeightCache::new();
        let mut build = |anchor: usize| {
            DocLayout::build(
                &mut engine,
                &mut LineCache::new(),
                &mut RenderCache::new(),
                &mut height_cache,
                &mut TableCache::new(),
                1,
                &snapshot,
                &theme,
                None,
                None,
                &images,
                0, // caret at the top, outside the fence: diagram mode
                &params,
                None,
                anchor,
                viewport_h,
                &[],
                &(0..0),
                &std::collections::HashMap::new(),
            )
        };
        let mut doc = build(0);
        assert!(
            doc.image_blocks[fence].is_some(),
            "the fence must render as the diagram"
        );
        // The diagram line has height; the source lines and closing fence under it
        // collapse (so the gutter skips their numbers); the text after it doesn't.
        assert!(!doc.line_is_collapsed(fence));
        for line in fence + 1..=fence + 3 {
            assert!(
                doc.line_is_collapsed(line),
                "fence line {line} should collapse"
            );
        }
        assert!(!doc.line_is_collapsed(fence + 4));
        let mut prev = -1.0f32;
        for step in 0..2000 {
            doc.scroll_by(60.0, viewport_h);
            if doc.needs_remeasure(viewport_h) {
                let (line, off) = doc.scroll_anchor();
                doc = build(line);
                doc.scroll_y = doc.anchor_scroll_y(line, off);
                doc.clamp_scroll(viewport_h);
            }
            assert!(
                !doc.needs_remeasure(viewport_h),
                "step {step}: a rebuild at the anchor must lay out the whole viewport \
                 (scroll_y={}, visible={:?}, band={}..{})",
                doc.scroll_y,
                doc.visible_range(viewport_h),
                doc.measured_start,
                doc.measured_count
            );
            if doc.scroll_y <= prev {
                break;
            }
            prev = doc.scroll_y;
        }
        assert!(
            (doc.scroll_y - doc.max_scroll(viewport_h)).abs() < 1.0,
            "wheel scrolling got stuck at {} of {}",
            doc.scroll_y,
            doc.max_scroll(viewport_h)
        );
    }

    /// A drawn task checkbox (an inline box, its `[ ]` text hidden) is found by position,
    /// so a click on it toggles the task.
    #[test]
    fn drawn_checkbox_is_clickable() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let text = "- [ ] task\n\nother\n";
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1000.0);
        let caret = text.find("other").unwrap(); // off the task line: rendered
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            1,
            &snapshot,
            &theme,
            None,
            None,
            &ImageCache::new(),
            caret,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(caret..caret),
            &std::collections::HashMap::new(),
        );
        assert_eq!(doc.inline_draws[0].len(), 1, "one drawn checkbox");
        // The box as laid out, in screen coordinates.
        let pib = doc.layouts[0]
            .lines()
            .flat_map(|row| row.items().collect::<Vec<_>>())
            .find_map(|item| match item {
                PositionedLayoutItem::InlineBox(pib) => Some(pib),
                _ => None,
            })
            .expect("the checkbox's inline box");
        let left = doc.body_left() + pib.x;
        let top = doc.line_top_screen(0).unwrap() + pib.y + doc.inline_draws[0][0].baseline_offset;
        let mid_y = top + pib.height / 2.0;
        // Both halves of the box hit it; the task text after it and the next line don't.
        for dx in [1.0, pib.width - 1.0] {
            assert_eq!(
                doc.checkbox_line_at(left + dx, mid_y),
                Some(0),
                "a click at +{dx} must hit the box"
            );
        }
        assert_eq!(doc.checkbox_line_at(left + pib.width * 3.0, mid_y), None);
        let other_y = doc.line_top_screen(2).unwrap() + 4.0;
        assert_eq!(doc.checkbox_line_at(left + 1.0, other_y), None);
    }

    /// A code block the caret is outside of hides its fences and shows a labelled box;
    /// with the caret inside, the fences are back (and no label). A block with no content
    /// keeps its fences, so it doesn't vanish.
    #[test]
    fn code_block_fences_hide_outside_the_block() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let text = "Intro\n\n```rust\nfn main() {}\n```\n\nAfter\n\n```\n```\n";
        let mut buffer: Buffer = text.parse().unwrap();
        let snapshot = buffer.render_snapshot();
        let params = test_params(&theme, 1000.0);
        let mut build = |cursor: usize| {
            DocLayout::build(
                &mut engine,
                &mut LineCache::new(),
                &mut RenderCache::new(),
                &mut HeightCache::new(),
                &mut TableCache::new(),
                1,
                &snapshot,
                &theme,
                None,
                None,
                &ImageCache::new(),
                cursor,
                &params,
                None,
                0,
                f32::INFINITY,
                &[],
                &(cursor..cursor),
                &std::collections::HashMap::new(),
            )
        };
        // Caret on "Intro": outside both blocks.
        let doc = build(0);
        assert!(doc.line_is_collapsed(2), "opening fence hidden");
        assert!(!doc.line_is_collapsed(3), "code line shown");
        assert!(doc.line_is_collapsed(4), "closing fence hidden");
        let rust = doc.code_boxes.iter().find(|b| b.first == 3).expect("box");
        assert_eq!((rust.last, rust.lang.as_deref()), (3, Some("rust")));
        // The empty block keeps its fences.
        assert!(!doc.line_is_collapsed(8) && !doc.line_is_collapsed(9));
        // Caret on the code line: fences revealed, box spans them, no label.
        let inside = text.find("fn main").unwrap();
        let doc = build(inside);
        assert!(!doc.line_is_collapsed(2) && !doc.line_is_collapsed(4));
        let rust = doc.code_boxes.iter().find(|b| b.first == 2).expect("box");
        assert_eq!((rust.last, rust.lang.as_deref()), (4, None));
    }

    /// Re-pinning to a captured anchor keeps the anchor line's on-screen position fixed
    /// across a rebuild even when off-screen head heights change (the anti-jump core).
    #[test]
    fn anchor_repin_is_stable() {
        // Heights: first 100 lines are "wrong" in doc A (all 10px) vs doc B (all 40px);
        // the anchor line and below are identical. Pinning the anchor must cancel the
        // head delta so the anchor stays put.
        let mut ha = vec![10.0f32; 200];
        let mut hb = vec![40.0f32; 200];
        for i in 100..200 {
            ha[i] = 25.0;
            hb[i] = 25.0;
        }
        let mut a = fixture(&ha, 4.0, 4.0);
        let b = fixture(&hb, 4.0, 4.0);
        // Scroll doc A so line 100 sits 5px below the viewport top.
        a.scroll_y = a.tops[100] + 5.0;
        let (line, off) = a.scroll_anchor();
        assert_eq!(line, 100);
        assert!((off - 5.0).abs() < 1e-3);
        // Re-pin the same anchor in doc B (whose head is 3× taller).
        let repinned = b.anchor_scroll_y(line, off);
        // Line 100's top is 5px above the viewport top in BOTH — its on-screen position
        // (tops[100] - scroll_y) is identical, so the visible content did not jump.
        assert!((b.tops[100] - repinned - (a.tops[100] - a.scroll_y)).abs() < 1e-3);
    }

    /// The column pre-pass: `col_x` strictly increases, the widest cell drives its
    /// column's width, and the whole grid fits inside `max_advance`.
    /// A short column next to long ones keeps its header on one line when the table
    /// overflows, and the result fits; with no room even for the headers, everything
    /// shrinks in proportion.
    #[test]
    fn fit_columns_keeps_headers_whole() {
        let w = fit_columns(&[60.0, 400.0, 400.0], &[50.0, 30.0, 30.0], 300.0);
        assert!(w[0] >= 50.0, "short column keeps its header width: {w:?}");
        assert!((w.iter().sum::<f32>() - 300.0).abs() < 0.01, "fits: {w:?}");
        assert!(w[1] > w[0] && w[2] > w[0]);
        // Fits as is: natural widths.
        assert_eq!(
            fit_columns(&[60.0, 80.0], &[50.0, 30.0], 300.0),
            vec![60.0, 80.0]
        );
        // Headers wider than the page: proportional.
        let w = fit_columns(&[200.0, 200.0], &[200.0, 200.0], 100.0);
        assert_eq!(w, vec![50.0, 50.0]);
    }

    #[test]
    fn table_layout_columns_and_widest_cell() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        // Column 1 has a very long body cell; column 0 is short throughout.
        let mut buf: Buffer =
            "| a | b |\n|---|---|\n| x | a much much much longer cell |\n| y | z |\n"
                .parse()
                .unwrap();
        let snap = buf.render_snapshot();
        let styles = snap.inline_styles_by_line();
        let params = test_params(&theme, 1200.0);
        let max_advance = 1000.0;
        let table = snap.table_containing_offset(0).unwrap();
        let tl = build_table_layout(
            &mut engine,
            &snap,
            &theme,
            table,
            &styles,
            &params,
            max_advance,
            None,
            None,
        );

        assert_eq!(tl.col_x.len(), 2);
        assert!(tl.col_x[1] > tl.col_x[0], "col_x strictly increasing");
        assert!(
            tl.col_w[1] > tl.col_w[0],
            "the long cell's column is wider: {:?}",
            tl.col_w
        );
        // Right edge of the last column's box (col origin + content width + cell padding
        // + trailing border) must fit the content width.
        let cell_pad_x = TABLE_CELL_PAD_X * params.scale;
        let border = TABLE_BORDER * params.scale;
        let total_w =
            tl.col_x.last().unwrap() + tl.col_w.last().unwrap() + 2.0 * cell_pad_x + border;
        assert!(
            total_w <= max_advance + 0.5,
            "grid fits the content width, total_w={total_w}"
        );
        // Header + two body rows → three row heights, all positive.
        assert_eq!(tl.row_heights.len(), 3);
        assert!(tl.row_heights.iter().all(|&h| h > 0.0));
    }

    /// A cell containing inline `` `code` `` carries its display-byte code ranges into the
    /// `CellSlot`, so the draw pass can paint the translucent chip behind the code glyphs.
    #[test]
    fn table_cell_inline_code_reaches_slot() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        let mut buf: Buffer = "| a | b |\n|---|---|\n| plain | `code` |\n"
            .parse()
            .unwrap();
        let snap = buf.render_snapshot();
        let styles = snap.inline_styles_by_line();
        let params = test_params(&theme, 1200.0);
        let table = snap.table_containing_offset(0).unwrap();
        let tl = build_table_layout(
            &mut engine,
            &snap,
            &theme,
            table,
            &styles,
            &params,
            1000.0,
            None,
            None,
        );

        // row_layouts[1] is the single body row; col 1 holds `code`, col 0 is plain.
        let body = &tl.row_layouts[1];
        let code_cell = body[1].as_ref().expect("body code cell present");
        assert!(
            !code_cell.code_ranges.is_empty(),
            "inline-code cell must carry code ranges for the chip"
        );
        let plain_cell = body[0].as_ref().expect("body plain cell present");
        assert!(
            plain_cell.code_ranges.is_empty(),
            "a plain cell has no code ranges"
        );
    }

    /// The size cap: a table exceeding the body-row limit is not grid-rendered
    /// (`table_grid_ok` is false), so it falls through to raw pipe text.
    #[test]
    fn table_size_cap_engages() {
        use crate::buffer::Buffer;
        let mut doc = String::from("| a | b |\n|---|---|\n");
        for i in 0..(crate::table::MAX_GRID_BODY_ROWS + 5) {
            doc.push_str(&format!("| r{i} | v{i} |\n"));
        }
        let mut buf: Buffer = doc.parse().unwrap();
        let snap = buf.render_snapshot();
        let table = snap.table_containing_offset(0).unwrap();
        assert!(table.body.len() > crate::table::MAX_GRID_BODY_ROWS);
        assert!(
            !table_grid_ok(table),
            "oversized table must not grid-render"
        );

        // A small table is fine.
        let mut small: Buffer = "| a | b |\n|---|---|\n| 1 | 2 |\n".parse().unwrap();
        let snap2 = small.render_snapshot();
        assert!(table_grid_ok(snap2.table_containing_offset(0).unwrap()));
    }

    /// End-to-end grid layout: with the cursor off the table, the table's rows become
    /// `table_lines` entries, their text layouts are empty, `content_height`/`tops`
    /// reflect the grid row heights, and `tops` stays monotonic.
    #[test]
    fn doc_layout_grid_rows_off_cursor() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let theme = EditorTheme::dracula();
        // A heading, a paragraph, then a 2-col table (lines 4=header, 5=delim, 6,7=body).
        let mut buf: Buffer = "# Title\n\npara\n\n| a | b |\n|:--|--:|\n| 1 | 2 |\n| 3 | 4 |\n"
            .parse()
            .unwrap();
        let snap = buf.render_snapshot();
        let params = test_params(&theme, 1200.0);
        let doc = DocLayout::build(
            &mut engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            &snap,
            &theme,
            None,
            None,
            &ImageCache::new(),
            0, // cursor at doc start, off the table
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        );
        // Table lines are the header/delimiter/body rows.
        for (line, want) in [
            (4, RowKind::Header),
            (5, RowKind::Delimiter),
            (6, RowKind::Body(0)),
            (7, RowKind::Body(1)),
        ] {
            let entry = doc.table_lines[line]
                .as_ref()
                .unwrap_or_else(|| panic!("line {line} should be a grid row"));
            assert_eq!(entry.1, want, "line {line} row kind");
            assert!(
                doc.renders[line].table.is_some(),
                "line {line} render flags a table row"
            );
            assert!(
                doc.renders[line].text.is_empty(),
                "line {line} text is hidden in grid mode"
            );
        }
        // Non-table lines carry no table entry.
        assert!(doc.table_lines[0].is_none());
        assert!(doc.table_lines[2].is_none());
        // `tops` is monotonic and content height is finite/positive.
        for w in doc.tops.windows(2) {
            assert!(w[1] >= w[0], "tops monotonic");
        }
        // Header row height comes from the grid, not a single text line.
        let header_h = doc.tops[5] - doc.real_top(4);
        assert!(header_h > 0.0);
        assert!(doc.content_height() > 0.0 && doc.content_height().is_finite());
    }

    /// With the caret in a table every row stays a grid row: the caret's cell becomes the
    /// active one (shown as raw source), the caret is drawn inside its box, and a
    /// selection across cells paints in each of them.
    #[test]
    fn doc_layout_grid_stays_with_the_caret_in_a_cell() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let src = "| a | **b** |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let cursor = src.find("**b**").unwrap() + 3;
        let doc = build_grid_doc(&mut engine, &snap, cursor);
        for (line, render) in doc.renders.iter().enumerate().take(4) {
            assert!(render.table.is_some(), "line {line} is a grid row");
            assert!(render.text.is_empty(), "line {line} text hidden");
        }
        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        assert_eq!(tl.active, Some(CellPos { row: 0, col: 1 }));
        let slot = tl.row_layouts[0][1].as_ref().unwrap();
        assert_eq!(slot.map.display_len(), 5, "the caret's cell shows `**b**`");

        let caret = doc.caret_rect(cursor, 2.0).unwrap();
        let x0 = doc.pad_x + tl.col_x[1];
        let x1 = x0 + tl.col_w[1] + 2.0 * doc.table_cell_pad_x;
        assert!(
            caret.0 as f32 > x0 && (caret.0 as f32) < x1,
            "caret {caret:?} inside the cell [{x0}, {x1}]"
        );

        let sel = src.find('1').unwrap()..src.find('2').unwrap() + 1;
        assert_eq!(
            doc.selection_rects(sel).len(),
            2,
            "one rect per selected cell"
        );

        // Off the table, no cell is active.
        let off = build_grid_doc(&mut engine, &snap, src.len());
        let (tl, _) = off.table_lines[0].as_ref().unwrap();
        assert_eq!(tl.active, None);
    }

    /// Table cells are spell checked like prose: a misspelled word in a cell is marked
    /// (and found by `misspelled_at`, for the context menu), one in inline code is not.
    #[cfg(feature = "app")]
    #[test]
    fn grid_cells_are_spell_checked() {
        use crate::buffer::Buffer;
        let dict = spellbook::Dictionary::new("SET UTF-8\n", "3\nhello\nworld\ncell\n").unwrap();
        crate::spelling::install_dictionaries(vec![dict]);
        let mut engine = TextEngine::new();
        let src = "| hello | wrold |\n|---|---|\n| `wrold` | cell |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let doc = build_grid_doc(&mut engine, &snap, src.len());
        crate::spelling::install(None);

        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        let cell = |r: usize, c: usize| tl.row_layouts[r][c].as_ref().unwrap();
        assert!(cell(0, 0).misspelled.is_empty(), "`hello` is right");
        assert_eq!(cell(0, 1).misspelled, vec![0..5], "`wrold` is marked");
        assert!(cell(1, 0).misspelled.is_empty(), "inline code isn't prose");
        assert!(cell(1, 1).misspelled.is_empty());

        let wrold = src.find("wrold").unwrap();
        assert_eq!(doc.misspelled_at(wrold + 2), Some(wrold..wrold + 5));
        assert_eq!(doc.misspelled_at(src.find("hello").unwrap()), None);
    }

    /// A `<br>` in a cell is a line break there, in the caret's cell too: the cell lays
    /// out on two lines, and the caret right after the tag sits on the second.
    #[test]
    fn line_break_in_a_cell_starts_a_new_line() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let src = "| a<br>b | c |\n|---|---|\n| 1 | 2 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();

        let doc = build_grid_doc(&mut engine, &snap, src.len());
        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        let cell = tl.row_layouts[0][0].as_ref().unwrap();
        assert_eq!(cell.layout.lines().count(), 2, "two lines in the cell");
        let one_line = tl.row_layouts[0][1].as_ref().unwrap();
        assert!(
            tl.row_heights[0] > tl.row_heights[1],
            "the header row grows"
        );
        assert_eq!(one_line.layout.lines().count(), 1);

        let br = src.find("<br>").unwrap();
        let doc = build_grid_doc(&mut engine, &snap, br + 4);
        let (tl, _) = doc.table_lines[0].as_ref().unwrap();
        let cell = tl.row_layouts[0][0].as_ref().unwrap();
        assert_eq!(cell.layout.lines().count(), 2, "the caret's cell too");
        let before = doc.caret_rect(br, 2.0).unwrap();
        let after = doc.caret_rect(br + 4, 2.0).unwrap();
        assert!(
            after.1 > before.1,
            "caret after the break on the next line: {before:?} {after:?}"
        );

        // Enter at the end of a cell's text: nothing after the break yet, and the caret
        // still goes down to the new, empty line.
        let src = "| a<br> | c |\n|---|---|\n| 1 | 2 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let br = src.find("<br>").unwrap();
        let doc = build_grid_doc(&mut engine, &snap, br + 4);
        let before = doc.caret_rect(br, 2.0).unwrap();
        let after = doc.caret_rect(br + 4, 2.0).unwrap();
        assert!(
            after.1 > before.1,
            "on the new empty line: {before:?} {after:?}"
        );
    }

    /// Build a whole-document layout with the cursor off the table (grid mode).
    fn build_grid_doc(engine: &mut TextEngine, snap: &RenderSnapshot, cursor: usize) -> DocLayout {
        let theme = EditorTheme::dracula();
        let params = test_params(&theme, 1200.0);
        DocLayout::build(
            engine,
            &mut LineCache::new(),
            &mut RenderCache::new(),
            &mut HeightCache::new(),
            &mut TableCache::new(),
            0,
            snap,
            &theme,
            None,
            None,
            &ImageCache::new(),
            cursor,
            &params,
            None,
            0,
            f32::INFINITY,
            &[],
            &(0..0),
            &std::collections::HashMap::new(),
        )
    }

    /// Clicking a grid table row lands the caret inside the clicked cell (character-level
    /// via the cell's own layout + map), not at the line start / column 0.
    #[test]
    fn hit_test_lands_inside_clicked_table_cell() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        // Leading paragraph so the table isn't at offset 0; cursor 0 keeps it grid mode.
        let src = "para\n\n| aa | bb | cc |\n| --- | --- | --- |\n| 11 | 22 | 33 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let doc = build_grid_doc(&mut engine, &snap, 0);

        let body_line = 4;
        let (tl, kind) = doc.table_lines[body_line]
            .as_ref()
            .expect("body row is a grid row");
        assert_eq!(*kind, RowKind::Body(0));
        let line_start = snap.line_byte_range(body_line).start;
        let table = snap.table_containing_offset(line_start).unwrap();
        let y = doc.real_top(body_line) + 2.0;
        for c in 0..3 {
            let content = table.body[0].cells[c].content.clone();
            let x = doc.pad_x + tl.col_x[c] + doc.table_cell_pad_x + tl.col_w[c] * 0.5;
            let off = doc.hit_test(x, y).expect("hit-test returns an offset");
            assert!(
                off >= content.start && off <= content.end,
                "click on column {c} lands in its cell content {content:?}, got {off}"
            );
            assert_ne!(off, line_start, "click does not collapse to the line start");
        }
    }

    /// Tier-2 character-level: clicking nearer a cell's end yields a larger buffer offset
    /// than clicking nearer its start.
    #[test]
    fn hit_test_table_cell_start_before_end() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let src = "para\n\n| aaaa | bbbb |\n| --- | --- |\n| wxyz | 2222 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let doc = build_grid_doc(&mut engine, &snap, 0);

        let (tl, _) = doc.table_lines[4].as_ref().unwrap();
        let y = doc.real_top(4) + 2.0;
        let base = doc.pad_x + tl.col_x[0] + doc.table_cell_pad_x;
        let near_start = doc.hit_test(base + 1.0, y).unwrap();
        let near_end = doc.hit_test(base + tl.col_w[0] - 1.0, y).unwrap();
        assert!(
            near_end > near_start,
            "click near the cell end ({near_end}) is past click near its start ({near_start})"
        );
    }

    /// Clicks left of / right of the grid clamp to the first / last column.
    #[test]
    fn hit_test_table_clamps_to_edge_columns() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let src = "para\n\n| aa | bb | cc |\n| --- | --- | --- |\n| 11 | 22 | 33 |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let doc = build_grid_doc(&mut engine, &snap, 0);

        let line_start = snap.line_byte_range(4).start;
        let table = snap.table_containing_offset(line_start).unwrap();
        let y = doc.real_top(4) + 2.0;
        let first = table.body[0].cells[0].content.clone();
        let last = table.body[0].cells[2].content.clone();

        let left = doc.hit_test(0.0, y).unwrap();
        assert!(
            left >= first.start && left <= first.end,
            "far-left click clamps to the first cell {first:?}, got {left}"
        );
        let right = doc.hit_test(1199.0, y).unwrap();
        assert!(
            right >= last.start && right <= last.end,
            "far-right click clamps to the last cell {last:?}, got {right}"
        );
    }

    /// Clicking an empty grid cell lands the caret between its pipes (on a space), not on
    /// a pipe.
    #[test]
    fn hit_test_empty_table_cell_lands_off_pipe() {
        use crate::buffer::Buffer;
        let mut engine = TextEngine::new();
        let src = "para\n\n| a | b |\n| --- | --- |\n|  |  |\n";
        let mut buf: Buffer = src.parse().unwrap();
        let snap = buf.render_snapshot();
        let doc = build_grid_doc(&mut engine, &snap, 0);

        let body_line = 4;
        let (tl, _) = doc.table_lines[body_line].as_ref().unwrap();
        let y = doc.real_top(body_line) + 2.0;
        let x = doc.pad_x + tl.col_x[0] + doc.table_cell_pad_x + tl.col_w[0] * 0.5;
        let off = doc.hit_test(x, y).unwrap();
        assert_eq!(
            snap.rope.get_byte(off),
            Some(b' '),
            "empty-cell click lands on a space between the pipes, not on a pipe"
        );
    }
}
