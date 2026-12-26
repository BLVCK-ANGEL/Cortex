use crate::{FontId, GlyphId, Pixels, PlatformTextSystem, Point, SharedString, Size, point, px};
use collections::{FxHashMap, FxHashSet};
use itertools::Itertools;
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    cell::RefCell,
    hash::{Hash, Hasher},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::LineWrapper;

/// A laid out and styled line of text
#[derive(Default, Debug)]
pub struct LineLayout {
    /// The font size for this line
    pub font_size: Pixels,
    /// The width of the line
    pub width: Pixels,
    /// The ascent of the line
    pub ascent: Pixels,
    /// The descent of the line
    pub descent: Pixels,
    /// The shaped runs that make up this line
    pub runs: Vec<ShapedRun>,
    /// The length of the line in utf-8 bytes
    pub len: usize,
}

/// A run of text that has been shaped .
#[derive(Debug, Clone)]
pub struct ShapedRun {
    /// The font id for this run
    pub font_id: FontId,
    /// The glyphs that make up this run
    pub glyphs: Vec<ShapedGlyph>,
    /// Whether this run was shaped right-to-left (visual glyph order).
    pub rtl: bool,
}

/// A single glyph, ready to paint.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    /// The ID for this glyph, as determined by the text system.
    pub id: GlyphId,

    /// The position of this glyph in its containing line.
    pub position: Point<Pixels>,

    /// The index of this glyph in the original text.
    pub index: usize,

    /// Whether this glyph is an emoji
    pub is_emoji: bool,
}

/// The glyphs of one cluster as shaping left them: where its characters start in the text, the span it covers on
/// screen, and whether it was shaped right to left.
struct Cluster {
    index: usize,
    left: Pixels,
    right: Pixels,
    rtl: bool,
}

impl Cluster {
    /// Where the character at `index` begins: right to left puts that on the right edge.
    fn leading(&self) -> Pixels {
        if self.rtl { self.right } else { self.left }
    }

    /// Where the character ends.
    fn trailing(&self) -> Pixels {
        if self.rtl { self.left } else { self.right }
    }
}

impl LineLayout {
    /// Whether any run on this line was shaped right to left (or already holds visually descending indices).
    fn has_rtl_run(&self) -> bool {
        self.runs.iter().any(|run| {
            run.rtl
                || matches!(
                    (run.glyphs.first(), run.glyphs.last()),
                    (Some(first), Some(last)) if first.index > last.index
                )
        })
    }

    /// The clusters of a line with right-to-left runs, in the order they are drawn.
    fn clusters(&self) -> Vec<Cluster> {
        let directions: Vec<Option<bool>> = self
            .runs
            .iter()
            .map(|run| {
                if run.rtl {
                    Some(true)
                } else {
                    match (run.glyphs.first(), run.glyphs.last()) {
                        (Some(first), Some(last)) if first.index != last.index => {
                            Some(first.index > last.index)
                        }
                        _ => None,
                    }
                }
            })
            .collect();
        let mut clusters: Vec<Cluster> = Vec::new();
        for (run_ix, run) in self.runs.iter().enumerate() {
            let rtl = directions[run_ix]
                .or_else(|| directions[..run_ix].iter().rev().find_map(|d| *d))
                .or_else(|| directions[run_ix..].iter().find_map(|d| *d))
                .unwrap_or(false);
            let run_end = self
                .runs
                .get(run_ix + 1)
                .and_then(|next| next.glyphs.first())
                .map_or(self.width, |glyph| glyph.position.x);
            let first_cluster = clusters.len();
            for glyph in &run.glyphs {
                let previous = clusters[first_cluster..]
                    .last()
                    .map(|cluster| cluster.index);
                if previous == Some(glyph.index) {
                    continue;
                }
                if let Some(cluster) = clusters[first_cluster..].last_mut() {
                    cluster.right = glyph.position.x;
                }
                clusters.push(Cluster {
                    index: glyph.index,
                    left: glyph.position.x,
                    right: run_end,
                    rtl,
                });
            }
        }
        clusters
    }

    /// `x_for_index` of a line with right-to-left runs: the edge where the character at `index` begins, and for an
    /// index past the last character the edge where the last character ends.
    fn x_for_index_bidi(&self, index: usize) -> Pixels {
        let clusters = self.clusters();
        if let Some(cluster) = clusters.iter().find(|cluster| cluster.index == index) {
            return cluster.leading();
        }
        if let Some(cluster) = clusters
            .iter()
            .filter(|cluster| cluster.index > index)
            .min_by_key(|cluster| cluster.index)
        {
            return cluster.leading();
        }
        clusters
            .iter()
            .max_by_key(|cluster| cluster.index)
            .map_or(self.width, Cluster::trailing)
    }

    /// `closest_index_for_x` of a line with right-to-left runs: the character edge nearest to `x`.
    fn closest_index_for_x_bidi(&self, x: Pixels) -> usize {
        let clusters = self.clusters();
        let mut starts: Vec<usize> = clusters.iter().map(|cluster| cluster.index).collect();
        starts.sort_unstable();
        starts.dedup();
        let mut best = (self.len, Pixels::MAX);
        for cluster in &clusters {
            let next = starts
                .iter()
                .copied()
                .find(|start| *start > cluster.index)
                .unwrap_or(self.len);
            for (index, edge) in [
                (cluster.index, cluster.leading()),
                (next, cluster.trailing()),
            ] {
                let distance = (edge - x).abs();
                if distance < best.1 {
                    best = (index, distance);
                }
            }
        }
        best.0
    }

    /// The index for the character at the given x coordinate
    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        if x >= self.width {
            None
        } else if self.has_rtl_run() {
            self.clusters()
                .iter()
                .find(|cluster| cluster.left <= x && x < cluster.right)
                .map(|cluster| cluster.index)
                .or(Some(0))
        } else {
            for run in self.runs.iter().rev() {
                for glyph in run.glyphs.iter().rev() {
                    if glyph.position.x <= x {
                        return Some(glyph.index);
                    }
                }
            }
            Some(0)
        }
    }

    /// closest_index_for_x returns the character boundary closest to the given x coordinate
    /// (e.g. to handle aligning up/down arrow keys)
    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        if self.has_rtl_run() {
            return self.closest_index_for_x_bidi(x);
        }
        let mut prev_index = 0;
        let mut prev_x = px(0.);

        for run in self.runs.iter() {
            for glyph in run.glyphs.iter() {
                if glyph.position.x >= x {
                    if glyph.position.x - x < x - prev_x {
                        return glyph.index;
                    } else {
                        return prev_index;
                    }
                }
                prev_index = glyph.index;
                prev_x = glyph.position.x;
            }
        }

        if self.len == 1 {
            if x > self.width / 2. {
                return 1;
            } else {
                return 0;
            }
        }

        self.len
    }

    /// The x position of the character at the given index
    pub fn x_for_index(&self, index: usize) -> Pixels {
        if self.has_rtl_run() {
            return self.x_for_index_bidi(index);
        }
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return glyph.position.x;
                }
            }
        }
        self.width
    }

    /// The corresponding Font at the given index
    pub fn font_id_for_index(&self, index: usize) -> Option<FontId> {
        if self.has_rtl_run() {
            let mut best: Option<(usize, FontId)> = None;
            for run in &self.runs {
                for glyph in &run.glyphs {
                    if glyph.index == index {
                        return Some(run.font_id);
                    }
                    if glyph.index > index
                        && best.is_none_or(|(best_ix, _)| glyph.index < best_ix)
                    {
                        best = Some((glyph.index, run.font_id));
                    }
                }
            }
            return best.map(|(_, font_id)| font_id);
        }
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return Some(run.font_id);
                }
            }
        }
        None
    }

    /// Split this layout at a byte index, returning `(prefix, suffix)`.
    ///
    /// - `prefix` contains glyphs for bytes `[0, byte_index)` with original positions.
    ///   Its width equals the x-advance up to the split point.
    /// - `suffix` contains glyphs for bytes `[byte_index, len)` with positions
    ///   shifted left so the first glyph starts at x=0, and byte indices rebased to 0.
    /// - `font_size`, `ascent`, and `descent` are copied to both halves.
    pub fn split_at(&self, byte_index: usize) -> (LineLayout, LineLayout) {
        if self.has_rtl_run() {
            let clusters = self.clusters();
            let left_width = clusters
                .iter()
                .filter(|cluster| cluster.index < byte_index)
                .fold(px(0.), |acc, cluster| acc + (cluster.right - cluster.left));
            let left_min_x = self
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter())
                .filter(|g| g.index < byte_index)
                .map(|g| g.position.x)
                .min()
                .unwrap_or(px(0.));
            let right_min_x = self
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter())
                .filter(|g| g.index >= byte_index)
                .map(|g| g.position.x)
                .min()
                .unwrap_or(px(0.));
            let mut left_runs = Vec::new();
            let mut right_runs = Vec::new();
            for run in &self.runs {
                let left_glyphs: Vec<ShapedGlyph> = run
                    .glyphs
                    .iter()
                    .filter(|g| g.index < byte_index)
                    .map(|g| ShapedGlyph {
                        id: g.id,
                        position: point(g.position.x - left_min_x, g.position.y),
                        index: g.index,
                        is_emoji: g.is_emoji,
                    })
                    .collect();
                if !left_glyphs.is_empty() {
                    left_runs.push(ShapedRun {
                        font_id: run.font_id,
                        glyphs: left_glyphs,
                        rtl: run.rtl,
                    });
                }
                let right_glyphs: Vec<ShapedGlyph> = run
                    .glyphs
                    .iter()
                    .filter(|g| g.index >= byte_index)
                    .map(|g| ShapedGlyph {
                        id: g.id,
                        position: point(g.position.x - right_min_x, g.position.y),
                        index: g.index - byte_index,
                        is_emoji: g.is_emoji,
                    })
                    .collect();
                if !right_glyphs.is_empty() {
                    right_runs.push(ShapedRun {
                        font_id: run.font_id,
                        glyphs: right_glyphs,
                        rtl: run.rtl,
                    });
                }
            }
            let left = LineLayout {
                font_size: self.font_size,
                width: left_width,
                ascent: self.ascent,
                descent: self.descent,
                runs: left_runs,
                len: byte_index,
            };
            let right = LineLayout {
                font_size: self.font_size,
                width: self.width - left_width,
                ascent: self.ascent,
                descent: self.descent,
                runs: right_runs,
                len: self.len - byte_index,
            };
            return (left, right);
        }

        let x_offset = self.x_for_index(byte_index);

        // Partition glyph runs. A single run may contribute glyphs to both halves.
        let mut left_runs = Vec::new();
        let mut right_runs = Vec::new();

        for run in &self.runs {
            let split_pos = run.glyphs.partition_point(|g| g.index < byte_index);

            if split_pos > 0 {
                left_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: run.glyphs[..split_pos].to_vec(),
                    rtl: run.rtl,
                });
            }

            if split_pos < run.glyphs.len() {
                let right_glyphs = run.glyphs[split_pos..]
                    .iter()
                    .map(|g| ShapedGlyph {
                        id: g.id,
                        position: point(g.position.x - x_offset, g.position.y),
                        index: g.index - byte_index,
                        is_emoji: g.is_emoji,
                    })
                    .collect();
                right_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: right_glyphs,
                    rtl: run.rtl,
                });
            }
        }

        let left = LineLayout {
            font_size: self.font_size,
            width: x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: left_runs,
            len: byte_index,
        };

        let right = LineLayout {
            font_size: self.font_size,
            width: self.width - x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: right_runs,
            len: self.len - byte_index,
        };

        (left, right)
    }

    fn compute_wrap_boundaries(
        &self,
        text: &str,
        wrap_width: Pixels,
        max_lines: Option<usize>,
        scratch: &mut WrapScratch,
    ) -> SmallVec<[WrapBoundary; 1]> {
        let mut boundaries = SmallVec::new();
        let mut current_segment: Option<Range<usize>> = None;
        let mut last_candidate_ix = None;
        let mut last_candidate_x = px(0.);
        let mut last_boundary = WrapBoundary {
            run_ix: 0,
            glyph_ix: 0,
        };
        let mut last_boundary_x = px(0.);
        // Shaping can combine characters across a line break opportunity, so we ignore those
        // break opportunities that would separate them.
        let WrapScratch {
            glyph_indices,
            break_indices,
        } = scratch;
        glyph_indices.clear();
        glyph_indices.extend(
            self.runs
                .iter()
                .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index)),
        );
        break_indices.clear();
        break_indices
            .extend(LineWrapper::break_indices(text).filter(|index| glyph_indices.contains(index)));
        let mut glyphs = self
            .runs
            .iter()
            .enumerate()
            .flat_map(move |(run_ix, run)| {
                run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| {
                    (
                        WrapBoundary { run_ix, glyph_ix },
                        glyph.index,
                        glyph.position.x,
                    )
                })
            })
            .dedup_by(|(_, previous_index, ..), (_, index, ..)| previous_index == index)
            .peekable();

        while let Some((boundary, index, x)) = glyphs.next() {
            let byte = text.as_bytes()[index];
            if byte == b'\n' {
                continue;
            }

            if byte != b' '
                && current_segment
                    .as_ref()
                    .is_none_or(|segment| !segment.contains(&index))
            {
                // Detect transitions between line-break segments rather than matching glyph
                // indices directly, to accommodate RTL text. Workaround for the lack of complete
                // UAX #9 support.
                let segment = break_indices.partition_point(|break_index| *break_index <= index);
                if current_segment.is_some() {
                    last_candidate_ix = Some(boundary);
                    last_candidate_x = x;
                }
                let start = segment
                    .checked_sub(1)
                    .and_then(|previous| break_indices.get(previous))
                    .copied()
                    .unwrap_or(0);
                let end = break_indices.get(segment).copied().unwrap_or(text.len());
                current_segment = Some(start..end);
            }

            let next_x = glyphs.peek().map_or(self.width, |(_, _, x)| *x);
            let width = next_x - last_boundary_x;

            // CSS `white-space: normal`: collapsible spaces at a soft wrap opportunity hang past the
            // line box, so a space after the last word that fits never decides a break. Only the next
            // non-space run can overflow. Leading spaces (no content yet) keep counting.
            let hangs = matches!(byte, b' ' | b'\t') && current_segment.is_some();

            if width > wrap_width && boundary > last_boundary && !hangs {
                // When used line_clamp, we should limit the number of lines.
                if let Some(max_lines) = max_lines
                    && boundaries.len() >= max_lines.saturating_sub(1)
                {
                    break;
                }

                if let Some(last_candidate_ix) = last_candidate_ix.take() {
                    last_boundary = last_candidate_ix;
                    last_boundary_x = last_candidate_x;
                } else {
                    last_boundary = boundary;
                    last_boundary_x = x;
                }
                boundaries.push(last_boundary);
            }
        }

        boundaries
    }
}

/// A line of text that has been wrapped to fit a given width
#[derive(Default, Debug)]
pub struct WrappedLineLayout {
    /// The line layout, pre-wrapping.
    pub unwrapped_layout: Arc<LineLayout>,

    /// The boundaries at which the line was wrapped
    pub wrap_boundaries: SmallVec<[WrapBoundary; 1]>,

    /// The width of the line, if it was wrapped
    pub wrap_width: Option<Pixels>,
}

/// A boundary at which a line was wrapped
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WrapBoundary {
    /// The index in the run just before the line was wrapped
    pub run_ix: usize,
    /// The index of the glyph just before the line was wrapped
    pub glyph_ix: usize,
}

impl WrappedLineLayout {
    /// The length of the underlying text, in utf8 bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.unwrapped_layout.len
    }

    /// The width of this line, in pixels, whether or not it was wrapped.
    pub fn width(&self) -> Pixels {
        self.wrap_width
            .unwrap_or(Pixels::MAX)
            .min(self.unwrapped_layout.width)
    }

    /// The size of the whole wrapped text, for the given line_height.
    /// can span multiple lines if there are multiple wrap boundaries.
    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        Size {
            width: self.width(),
            height: line_height * (self.wrap_boundaries.len() + 1),
        }
    }

    /// The ascent of a line in this layout
    pub fn ascent(&self) -> Pixels {
        self.unwrapped_layout.ascent
    }

    /// The descent of a line in this layout
    pub fn descent(&self) -> Pixels {
        self.unwrapped_layout.descent
    }

    /// The wrap boundaries in this layout
    pub fn wrap_boundaries(&self) -> &[WrapBoundary] {
        &self.wrap_boundaries
    }

    /// The font size of this layout
    pub fn font_size(&self) -> Pixels {
        self.unwrapped_layout.font_size
    }

    /// The runs in this layout, sans wrapping
    pub fn runs(&self) -> &[ShapedRun] {
        &self.unwrapped_layout.runs
    }

    /// The index corresponding to a given position in this layout for the given line height.
    ///
    /// See also [`Self::closest_index_for_position`].
    pub fn index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, false)
    }

    /// The closest index to a given position in this layout for the given line height.
    ///
    /// Closest means the character boundary closest to the given position.
    ///
    /// See also [`LineLayout::closest_index_for_x`].
    pub fn closest_index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, true)
    }

    fn _index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
        closest: bool,
    ) -> Result<usize, usize> {
        let wrapped_line_ix = (position.y / line_height) as usize;

        let wrapped_line_start_index;
        let wrapped_line_start_x;
        if wrapped_line_ix > 0 {
            let Some(line_start_boundary) = self.wrap_boundaries.get(wrapped_line_ix - 1) else {
                return Err(0);
            };
            let run = &self.unwrapped_layout.runs[line_start_boundary.run_ix];
            let glyph = &run.glyphs[line_start_boundary.glyph_ix];
            wrapped_line_start_index = glyph.index;
            wrapped_line_start_x = glyph.position.x;
        } else {
            wrapped_line_start_index = 0;
            wrapped_line_start_x = Pixels::ZERO;
        };

        let wrapped_line_end_index;
        let wrapped_line_end_x;
        if wrapped_line_ix < self.wrap_boundaries.len() {
            let next_wrap_boundary_ix = wrapped_line_ix;
            let next_wrap_boundary = self.wrap_boundaries[next_wrap_boundary_ix];
            let run = &self.unwrapped_layout.runs[next_wrap_boundary.run_ix];
            let glyph = &run.glyphs[next_wrap_boundary.glyph_ix];
            wrapped_line_end_index = glyph.index;
            wrapped_line_end_x = glyph.position.x;
        } else {
            wrapped_line_end_index = self.unwrapped_layout.len;
            wrapped_line_end_x = self.unwrapped_layout.width;
        };

        let mut position_in_unwrapped_line = position;
        position_in_unwrapped_line.x += wrapped_line_start_x;
        if position_in_unwrapped_line.x < wrapped_line_start_x {
            Err(wrapped_line_start_index)
        } else if position_in_unwrapped_line.x >= wrapped_line_end_x {
            Err(wrapped_line_end_index)
        } else {
            if closest {
                Ok(self
                    .unwrapped_layout
                    .closest_index_for_x(position_in_unwrapped_line.x))
            } else {
                // The shaper can place a trailing zero-width wrap boundary glyph slightly past
                // the line's width, so the row can extend past where `index_for_x` has glyphs.
                self.unwrapped_layout
                    .index_for_x(position_in_unwrapped_line.x)
                    .ok_or(wrapped_line_end_index)
            }
        }
    }

    /// Returns the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize, line_height: Pixels) -> Option<Point<Pixels>> {
        let mut line_start_ix = 0;
        let line_end_indices = self
            .wrap_boundaries
            .iter()
            .map(|wrap_boundary| {
                let run = &self.unwrapped_layout.runs[wrap_boundary.run_ix];
                let glyph = &run.glyphs[wrap_boundary.glyph_ix];
                glyph.index
            })
            .chain([self.len()])
            .enumerate();
        for (ix, line_end_ix) in line_end_indices {
            let line_y = ix as f32 * line_height;
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix;
                continue;
            } else {
                let line_start_x = self.unwrapped_layout.x_for_index(line_start_ix);
                let x = self.unwrapped_layout.x_for_index(index) - line_start_x;
                return Some(point(x, line_y));
            }
        }

        None
    }
}

pub(crate) struct LineLayoutCache {
    state: RefCell<LineLayoutCacheState>,
    wrap_scratch: RefCell<WrapScratch>,
    platform_text_system: Arc<dyn PlatformTextSystem>,
    /// Advances when [`TextSystem::add_fonts`] successfully changes the font database.
    font_generation: Arc<AtomicUsize>,
    /// Records the generation represented by both frame caches.
    cached_font_generation: AtomicUsize,
}

#[derive(Default)]
struct WrapScratch {
    glyph_indices: FxHashSet<usize>,
    break_indices: Vec<usize>,
}

#[derive(Default)]
struct LineLayoutCacheState {
    previous_frame: FrameCache,
    current_frame: FrameCache,
}

#[derive(Default)]
struct FrameCache {
    lines: FxHashMap<Arc<CacheKey>, Arc<LineLayout>>,
    wrapped_lines: FxHashMap<Arc<CacheKey>, Arc<WrappedLineLayout>>,
    used_lines: Vec<Arc<CacheKey>>,
    used_wrapped_lines: Vec<Arc<CacheKey>>,
}

impl FrameCache {
    fn trim(&mut self) {
        if self.lines.capacity() > 256 && self.lines.capacity() > self.lines.len().saturating_mul(4)
        {
            self.lines.shrink_to_fit();
        }
        if self.wrapped_lines.capacity() > 256
            && self.wrapped_lines.capacity() > self.wrapped_lines.len().saturating_mul(4)
        {
            self.wrapped_lines.shrink_to_fit();
        }
        if self.used_lines.capacity() > 256
            && self.used_lines.capacity() > self.used_lines.len().saturating_mul(4)
        {
            self.used_lines.shrink_to_fit();
        }
        if self.used_wrapped_lines.capacity() > 256
            && self.used_wrapped_lines.capacity() > self.used_wrapped_lines.len().saturating_mul(4)
        {
            self.used_wrapped_lines.shrink_to_fit();
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct LineLayoutIndex {
    font_generation: usize,
    lines_index: usize,
    wrapped_lines_index: usize,
}

impl LineLayoutCache {
    pub fn new(
        platform_text_system: Arc<dyn PlatformTextSystem>,
        font_generation: Arc<AtomicUsize>,
    ) -> Self {
        let cached_font_generation = font_generation.load(Ordering::Acquire);
        Self {
            state: RefCell::default(),
            wrap_scratch: RefCell::default(),
            platform_text_system,
            font_generation,
            cached_font_generation: AtomicUsize::new(cached_font_generation),
        }
    }

    pub fn layout_index(&self) -> LineLayoutIndex {
        let font_generation = self.clear_if_font_generation_changed();
        let state = self.state.borrow();
        let frame = &state.current_frame;
        LineLayoutIndex {
            font_generation,
            lines_index: frame.used_lines.len(),
            wrapped_lines_index: frame.used_wrapped_lines.len(),
        }
    }

    pub fn reuse_layouts(&self, range: Range<LineLayoutIndex>) {
        let font_generation = self.clear_if_font_generation_changed();
        if range.start.font_generation != font_generation
            || range.end.font_generation != font_generation
        {
            return;
        }
        let mut state = self.state.borrow_mut();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *state;

        for key in &previous_frame.used_lines[range.start.lines_index..range.end.lines_index] {
            if let Some((key, line)) = previous_frame.lines.remove_entry(key) {
                current_frame.lines.insert(key, line);
            }
            current_frame.used_lines.push(key.clone());
        }

        for key in &previous_frame.used_wrapped_lines
            [range.start.wrapped_lines_index..range.end.wrapped_lines_index]
        {
            if let Some((key, line)) = previous_frame.wrapped_lines.remove_entry(key) {
                current_frame.wrapped_lines.insert(key, line);
            }
            current_frame.used_wrapped_lines.push(key.clone());
        }
    }

    pub fn truncate_layouts(&self, index: LineLayoutIndex) {
        let font_generation = self.clear_if_font_generation_changed();
        if index.font_generation != font_generation {
            return;
        }
        let mut state = self.state.borrow_mut();
        let current_frame = &mut state.current_frame;
        current_frame.used_lines.truncate(index.lines_index);
        current_frame
            .used_wrapped_lines
            .truncate(index.wrapped_lines_index);
    }

    pub fn finish_frame(&self) {
        let _font_generation = self.clear_if_font_generation_changed();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *self.state.borrow_mut();
        std::mem::swap(previous_frame, current_frame);
        current_frame.lines.clear();
        current_frame.wrapped_lines.clear();
        current_frame.used_lines.clear();
        current_frame.used_wrapped_lines.clear();
    }

    /// Shrinks oversized capacity in both frame caches and wrap scratch without dropping any live
    /// cached layout in `previous_frame` or `current_frame`.
    pub fn trim(&self) {
        if let Ok(mut state) = self.state.try_borrow_mut() {
            state.previous_frame.trim();
            state.current_frame.trim();
        }
        if let Ok(mut scratch) = self.wrap_scratch.try_borrow_mut() {
            scratch.glyph_indices.clear();
            if scratch.glyph_indices.capacity() > 256 {
                scratch.glyph_indices.shrink_to_fit();
            }
            scratch.break_indices.clear();
            if scratch.break_indices.capacity() > 256 {
                scratch.break_indices.shrink_to_fit();
            }
        }
    }

    pub fn layout_wrapped_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        letter_spacing: Pixels,
        runs: &[FontRun],
        wrap_width: Option<Pixels>,
        max_lines: Option<usize>,
    ) -> Arc<WrappedLineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            letter_spacing,
            runs,
            wrap_width,
            force_width: None,
        } as &dyn AsCacheKeyRef;

        let state = self.state.borrow();
        if let Some(layout) = state.current_frame.wrapped_lines.get(key) {
            return layout.clone();
        }
        drop(state);

        let mut state = self.state.borrow_mut();
        let previous_frame_entry = state.previous_frame.wrapped_lines.remove_entry(key);
        if let Some((key, layout)) = previous_frame_entry {
            state
                .current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            state.current_frame.used_wrapped_lines.push(key);
            layout
        } else {
            drop(state);
            let text = SharedString::from(text);
            let unwrapped_layout = self.layout_line::<&SharedString>(
                &text,
                font_size,
                letter_spacing,
                runs,
                None,
            );
            let wrap_boundaries = if let Some(wrap_width) = wrap_width {
                unwrapped_layout.compute_wrap_boundaries(
                    text.as_ref(),
                    wrap_width,
                    max_lines,
                    &mut self.wrap_scratch.borrow_mut(),
                )
            } else {
                SmallVec::new()
            };
            let layout = Arc::new(WrappedLineLayout {
                unwrapped_layout,
                wrap_boundaries,
                wrap_width,
            });
            let key = Arc::new(CacheKey {
                text,
                font_size,
                letter_spacing,
                runs: SmallVec::from(runs),
                wrap_width,
                force_width: None,
            });

            let mut state = self.state.borrow_mut();
            state
                .current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            state.current_frame.used_wrapped_lines.push(key);

            layout
        }
    }

    pub fn layout_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        letter_spacing: Pixels,
        runs: &[FontRun],
        force_width: Option<Pixels>,
    ) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            letter_spacing,
            runs,
            wrap_width: None,
            force_width,
        } as &dyn AsCacheKeyRef;

        let state = self.state.borrow();
        if let Some(layout) = state.current_frame.lines.get(key) {
            return layout.clone();
        }
        drop(state);

        let mut state = self.state.borrow_mut();
        let LineLayoutCacheState {
            previous_frame,
            current_frame,
        } = &mut *state;
        if let Some((key, layout)) = previous_frame.lines.remove_entry(key) {
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        } else {
            let text = SharedString::from(text);
            let mut layout = self
                .platform_text_system
                .layout_line(&text, font_size, runs);

            if let Some(force_width) = force_width {
                apply_force_width_to_layout(&mut layout, force_width);
            } else if letter_spacing != px(0.) {
                apply_letter_spacing_to_layout(&mut layout, letter_spacing);
            }

            let key = Arc::new(CacheKey {
                text,
                font_size,
                letter_spacing,
                runs: SmallVec::from(runs),
                wrap_width: None,
                force_width,
            });
            let layout = Arc::new(layout);
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        }
    }

    fn clear_if_font_generation_changed(&self) -> usize {
        let font_generation = self.font_generation.load(Ordering::Acquire);
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        let mut state = self.state.borrow_mut();
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        *state = LineLayoutCacheState::default();
        self.cached_font_generation
            .store(font_generation, Ordering::Release);
        font_generation
    }
}

// Every cluster is moved by the spacing of the clusters drawn left of it, and the line ends after the spacing of its
// last one. Glyphs of one cluster share a text index, so a mark stays on its base. The clusters are ordered by where
// they are drawn, which is the text's order only in lines without right-to-left text.
fn apply_letter_spacing_to_layout(layout: &mut LineLayout, letter_spacing: Pixels) {
    let mut clusters = Vec::<(usize, Pixels)>::new();
    for glyph in layout.runs.iter().flat_map(|run| &run.glyphs) {
        match clusters.last_mut() {
            Some((index, x)) if *index == glyph.index => *x = (*x).min(glyph.position.x),
            _ => clusters.push((glyph.index, glyph.position.x)),
        }
    }
    clusters.sort_by_key(|(index, _)| *index);
    clusters.dedup_by(|next, kept| {
        let same = next.0 == kept.0;
        if same {
            kept.1 = kept.1.min(next.1);
        }
        same
    });
    clusters.sort_by(|a, b| a.1.0.total_cmp(&b.1.0));
    layout.width += clusters.len() * letter_spacing;

    let mut shifts = clusters
        .into_iter()
        .enumerate()
        .map(|(rank, (index, _))| (index, rank * letter_spacing))
        .collect::<Vec<_>>();
    shifts.sort_by_key(|(index, _)| *index);
    for glyph in layout.runs.iter_mut().flat_map(|run| &mut run.glyphs) {
        if let Ok(found) = shifts.binary_search_by_key(&glyph.index, |(index, _)| *index) {
            glyph.position.x += shifts[found].1;
        }
    }
}

// Combining marks (e.g. Thai vowel signs, Arabic diacritics) are shaped by
// HarfBuzz at the same x position as their base character. The force-width
// loop must not advance the cell counter for these zero-advance glyphs,
// otherwise they get displaced into the next cell. We detect them by checking
// whether shaped x has advanced by at least half a cell beyond the last base.
fn apply_force_width_to_layout(layout: &mut LineLayout, force_width: Pixels) {
    let mut glyph_pos: usize = 0;
    // NEG_INFINITY ensures the first glyph is always classified as a base.
    let mut last_base_shaped_x = px(f32::NEG_INFINITY);
    let mut last_base_actual_x = px(0.);

    for run in layout.runs.iter_mut() {
        for glyph in run.glyphs.iter_mut() {
            let shaped_x = glyph.position.x;

            if shaped_x > last_base_shaped_x + force_width * 0.5 {
                let forced_x = glyph_pos * force_width;
                if (shaped_x - forced_x).abs() > px(1.) {
                    glyph.position.x = forced_x;
                }
                last_base_shaped_x = shaped_x;
                last_base_actual_x = glyph.position.x;
                glyph_pos += 1;
            } else {
                glyph.position.x = last_base_actual_x + (shaped_x - last_base_shaped_x);
            }
        }
    }
}

/// A run of text with a single font.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[expect(missing_docs)]
pub struct FontRun {
    pub len: usize,
    pub font_id: FontId,
}

trait AsCacheKeyRef {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_>;
}

#[derive(Clone, Debug, Eq)]
struct CacheKey {
    text: SharedString,
    font_size: Pixels,
    letter_spacing: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct CacheKeyRef<'a> {
    text: &'a str,
    font_size: Pixels,
    letter_spacing: Pixels,
    runs: &'a [FontRun],
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

impl PartialEq for dyn AsCacheKeyRef + '_ {
    fn eq(&self, other: &dyn AsCacheKeyRef) -> bool {
        self.as_cache_key_ref() == other.as_cache_key_ref()
    }
}

impl Eq for dyn AsCacheKeyRef + '_ {}

impl Hash for dyn AsCacheKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state)
    }
}

impl AsCacheKeyRef for CacheKey {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        CacheKeyRef {
            text: &self.text,
            font_size: self.font_size,
            letter_spacing: self.letter_spacing,
            runs: self.runs.as_slice(),
            wrap_width: self.wrap_width,
            force_width: self.force_width,
        }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_cache_key_ref().eq(&other.as_cache_key_ref())
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state);
    }
}

impl<'a> Borrow<dyn AsCacheKeyRef + 'a> for Arc<CacheKey> {
    fn borrow(&self) -> &(dyn AsCacheKeyRef + 'a) {
        self.as_ref() as &dyn AsCacheKeyRef
    }
}

impl AsCacheKeyRef for CacheKeyRef<'_> {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GlyphId;

    fn glyph_at(x: f32, index: usize) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(0),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        }
    }

    fn make_layout(glyphs: Vec<ShapedGlyph>) -> LineLayout {
        LineLayout {
            font_size: px(16.),
            width: px(100.),
            ascent: px(12.),
            descent: px(4.),
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
                rtl: false,
            }],
            len: 0,
        }
    }

    fn glyph_x_positions(layout: &LineLayout) -> Vec<f32> {
        layout.runs[0]
            .glyphs
            .iter()
            .map(|g| f32::from(g.position.x))
            .collect()
    }

    #[test]
    fn letter_spacing_moves_clusters_by_where_they_are_drawn() {
        // A base with its mark (index 1), then two letters of a right-to-left word drawn in the text's reverse order.
        let mut layout = make_layout(vec![
            glyph_at(0., 0),
            glyph_at(10., 1),
            glyph_at(12., 1),
            glyph_at(30., 4),
            glyph_at(20., 5),
        ]);
        apply_letter_spacing_to_layout(&mut layout, px(-1.));
        let drawn = layout.runs[0]
            .glyphs
            .iter()
            .map(|glyph| glyph.position.x)
            .collect::<Vec<_>>();
        assert_eq!(drawn, [px(0.), px(9.), px(11.), px(27.), px(18.)]);
        assert_eq!(layout.width, px(96.));
    }

    #[test]
    fn test_wrap_preserves_shaped_clusters() {
        let mut layout = make_layout(vec![
            glyph_at(0., 0),
            glyph_at(5., 0),
            glyph_at(10., 3),
            glyph_at(15., 3),
        ]);
        layout.width = px(20.);
        layout.len = "你好".len();
        assert_eq!(
            layout
                .compute_wrap_boundaries("你好", px(15.), None, &mut WrapScratch::default())
                .as_slice(),
            &[WrapBoundary {
                run_ix: 0,
                glyph_ix: 2
            }],
        );

        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(10., 0)]);
        layout.width = px(20.);
        layout.len = 1;
        assert!(
            layout
                .compute_wrap_boundaries("a", px(10.), None, &mut WrapScratch::default())
                .is_empty()
        );
    }

    /// One 10px glyph per byte, so a wrap width of `10 * n` holds `n` characters.
    fn wrap_ascii(text: &str, wrap_width: f32) -> Vec<usize> {
        let mut layout = make_layout(
            (0..text.len())
                .map(|index| glyph_at(index as f32 * 10., index))
                .collect(),
        );
        layout.width = px(text.len() as f32 * 10.);
        layout.len = text.len();
        layout
            .compute_wrap_boundaries(text, px(wrap_width), None, &mut WrapScratch::default())
            .iter()
            .map(|boundary| boundary.glyph_ix)
            .collect()
    }

    #[test]
    fn test_wrap_trailing_space_hangs() {
        // "aa bbb" fills 60px exactly; the space after it overflows but hangs, so the line stays whole.
        assert_eq!(wrap_ascii("aa bbb cc", 60.), [7]);
        assert_eq!(wrap_ascii("aa bbb  cc", 60.), [8]);
        assert_eq!(wrap_ascii("aa bbb	cc", 60.), [7]);
        // Spaces that end the text never open a line of their own.
        assert_eq!(wrap_ascii("aaaa  ", 40.), Vec::<usize>::new());
        assert_eq!(wrap_ascii("aaaa    ", 40.), Vec::<usize>::new());
    }

    #[test]
    fn test_wrap_overflow_by_one_glyph_still_wraps() {
        // "bbbb" ends at 70px, one glyph past 60px, so it moves down whole.
        assert_eq!(wrap_ascii("aa bbbb cc", 60.), [3, 8]);
        // A single word wider than the line breaks inside the word.
        assert_eq!(wrap_ascii("aaaaaaa", 60.), [6]);
    }

    #[test]
    fn test_wrap_leading_spaces_still_count() {
        assert_eq!(wrap_ascii("      a", 40.), [4]);
    }

    #[test]
    fn test_wrap_right_to_left_text() {
        for (text, indices, expected_boundaries) in [
            ("אבג דהו", vec![11, 9, 7, 6, 4, 2, 0], vec![4]),
            ("a אבג b", vec![0, 1, 6, 4, 2, 8, 9], vec![2, 6]),
        ] {
            let mut layout = make_layout(
                indices
                    .iter()
                    .enumerate()
                    .map(|(position, index)| glyph_at(position as f32 * 10., *index))
                    .collect(),
            );
            layout.width = px(indices.len() as f32 * 10.);
            layout.len = text.len();
            assert_eq!(
                layout.compute_wrap_boundaries(text, px(40.), None, &mut WrapScratch::default()),
                expected_boundaries
                    .into_iter()
                    .map(|glyph_ix| WrapBoundary {
                        run_ix: 0,
                        glyph_ix
                    })
                    .collect::<SmallVec<[WrapBoundary; 1]>>(),
                "{text:?}",
            );
        }
    }

    #[test]
    fn test_wrap_ignores_breaks_inside_shaped_clusters() {
        let text = "x a-bcde";
        let mut layout = make_layout(
            [0, 1, 2, 5, 6, 7]
                .into_iter()
                .map(|index| glyph_at(index as f32 * 10., index))
                .collect(),
        );
        layout.width = px(80.);
        layout.len = text.len();
        assert_eq!(
            layout
                .compute_wrap_boundaries(text, px(60.), None, &mut WrapScratch::default())
                .as_slice(),
            &[WrapBoundary {
                run_ix: 0,
                glyph_ix: 2
            }],
        );
    }

    #[test]
    fn test_force_width_latin_unchanged() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(8., 1), glyph_at(16., 2)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_marks_not_advanced() {
        let cell_width = px(8.);
        // Simulates Thai "กี" — base consonant at x=0, combining vowel also at x=0
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // ี (combining mark, same x)
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0.]);
    }

    #[test]
    fn test_force_width_base_after_combining_mark() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(0., 3), glyph_at(8., 6)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 8.]);
    }

    #[test]
    fn test_force_width_multiple_combining_marks() {
        let cell_width = px(8.);
        // Simulates "ก้" — base + vowel + tone mark (two combining marks stacked)
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // vowel (combining)
            glyph_at(0., 6), // tone mark (combining)
            glyph_at(8., 9), // next base
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 0., 8.]);
    }

    #[test]
    fn test_force_width_corrects_drifted_base_positions() {
        let cell_width = px(8.);
        // Font metrics don't perfectly match cell grid — glyphs drift >1px from cell boundary
        let mut layout = make_layout(vec![
            glyph_at(0.5, 0),  // within 1px tolerance, kept as-is
            glyph_at(10.2, 1), // >1px off from 8.0, corrected
            glyph_at(19.8, 2), // >1px off from 16.0, corrected
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_mark_after_within_tolerance_base() {
        let cell_width = px(8.);
        // Base glyph is within 1px of grid so it keeps its shaped position.
        // The combining mark must align to the base's actual position, not the grid slot.
        let mut layout = make_layout(vec![glyph_at(0.5, 0), glyph_at(0.5, 3)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 0.5]);
    }

    #[test]
    fn test_line_layout_cache_trim_shrinks_slack_and_preserves_live_entries() {
        let cache = LineLayoutCache::new(
            Arc::new(crate::NoopTextSystem::new()),
            Arc::new(AtomicUsize::new(0)),
        );

        // Inflate both `previous_frame` and `current_frame` past 256 capacity.
        for i in 0..400usize {
            let text = format!("line-{i:04}");
            let r = [FontRun {
                len: text.len(),
                font_id: FontId(0),
            }];
            cache.layout_wrapped_line(text, px(14.), px(0.), &r, Some(px(100.)), None);
        }
        cache.finish_frame();
        // Inflate the swapped-in `current_frame` too, then finish again with kept entries in each map.
        for i in 400..800usize {
            let text = format!("line-{i:04}");
            let r = [FontRun {
                len: text.len(),
                font_id: FontId(0),
            }];
            cache.layout_wrapped_line(text, px(14.), px(0.), &r, Some(px(100.)), None);
        }
        cache.finish_frame();

        let prev_run = [FontRun {
            len: 9,
            font_id: FontId(0),
        }];
        let kept_prev_wrapped =
            cache.layout_wrapped_line("line-0400", px(14.), px(0.), &prev_run, Some(px(100.)), None);
        let kept_prev_line = cache.layout_line("line-0401", px(14.), px(0.), &prev_run, None);
        cache.finish_frame();
        let curr_run = [FontRun {
            len: 4,
            font_id: FontId(0),
        }];
        let kept_curr = cache.layout_line("curr", px(14.), px(0.), &curr_run, None);

        // Inflate wrap scratch as well.
        {
            let mut scratch = cache.wrap_scratch.borrow_mut();
            scratch.glyph_indices.extend(0..600usize);
            scratch.break_indices.extend(0..600usize);
        }

        let (
            prev_lines_cap_before,
            prev_wrapped_cap_before,
            prev_used_cap_before,
            prev_used_wrapped_cap_before,
            curr_lines_cap_before,
            scratch_cap_before,
        ) = {
            let state = cache.state.borrow();
            let scratch = cache.wrap_scratch.borrow();
            (
                state.previous_frame.lines.capacity(),
                state.previous_frame.wrapped_lines.capacity(),
                state.previous_frame.used_lines.capacity(),
                state.previous_frame.used_wrapped_lines.capacity(),
                state.current_frame.lines.capacity(),
                scratch.break_indices.capacity(),
            )
        };
        assert!(prev_lines_cap_before > 256);
        assert!(prev_wrapped_cap_before > 256);
        assert!(prev_used_cap_before > 256);
        assert!(prev_used_wrapped_cap_before > 256);
        assert!(curr_lines_cap_before > 256);
        assert!(scratch_cap_before > 256);

        cache.trim();

        {
            let state = cache.state.borrow();
            let scratch = cache.wrap_scratch.borrow();
            assert!(state.previous_frame.lines.capacity() < prev_lines_cap_before);
            assert!(state.previous_frame.wrapped_lines.capacity() < prev_wrapped_cap_before);
            assert!(state.previous_frame.used_lines.capacity() < prev_used_cap_before);
            assert!(
                state.previous_frame.used_wrapped_lines.capacity() < prev_used_wrapped_cap_before
            );
            assert_eq!(state.previous_frame.lines.len(), 1);
            assert_eq!(state.previous_frame.wrapped_lines.len(), 1);
            assert!(state.current_frame.lines.capacity() < curr_lines_cap_before);
            assert_eq!(state.current_frame.lines.len(), 1);
            assert_eq!(scratch.glyph_indices.capacity(), 0);
            assert_eq!(scratch.break_indices.capacity(), 0);
        }

        // Every live entry in `previous_frame` and `current_frame` is reused by pointer identity.
        let reused_prev_wrapped =
            cache.layout_wrapped_line("line-0400", px(14.), px(0.), &prev_run, Some(px(100.)), None);
        let reused_prev_line = cache.layout_line("line-0401", px(14.), px(0.), &prev_run, None);
        let reused_curr = cache.layout_line("curr", px(14.), px(0.), &curr_run, None);
        assert!(Arc::ptr_eq(&kept_prev_wrapped, &reused_prev_wrapped));
        assert!(Arc::ptr_eq(&kept_prev_line, &reused_prev_line));
        assert!(Arc::ptr_eq(&kept_curr, &reused_curr));
    }
}
