//! Kitty graphics `U+10EEEE` Unicode placeholder decoding, rectangular run
//! merging, and aspect-ratio-preserving image layout.

use alacritty_terminal::index::Point as AlacPoint;
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, Rgb};
use gpui::{Bounds, Pixels, point, px, size};
use tty7_core::core::kitty_graphics::{PLACEHOLDER_CHAR, placeholder_diacritic_index};

use super::{CellGeom, PaintColors, RenderCell, resolve, to_hsla};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DecodedPlaceholder {
    image_id: u32,
    placement_id: u32,
    screen_row: isize,
    screen_col: usize,
    img_row: u16,
    img_col: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlaceholderRun {
    pub(super) image_id: u32,
    pub(super) placement_id: u32,
    screen_row: isize,
    screen_col: usize,
    span_cols: usize,
    span_rows: usize,
    img_row: u16,
    img_col: u16,
}

/// Accumulates `U+10EEEE` placeholder cells in row-major order across the
/// fractional-scroll top sliver and main viewport, blanking each placeholder
/// cell on the character grid. Zero allocations on frames without placeholders.
#[derive(Default)]
pub(super) struct PlaceholderCollector {
    prev: Option<DecodedPlaceholder>,
    cells: Vec<DecodedPlaceholder>,
}

impl PlaceholderCollector {
    pub(super) fn reset_continuation(&mut self) {
        self.prev = None;
    }

    /// If `cell` is a `U+10EEEE` placeholder, decode it (updating continuation
    /// state and recording valid entries) and return its blanked [`RenderCell`].
    /// Otherwise resets continuation state and returns `None`.
    pub(super) fn try_cell(
        &mut self,
        cell: &Cell,
        point: AlacPoint,
        screen_pos: (isize, usize),
        palette: &[Rgb; 256],
        colors: &PaintColors,
        selection: Option<&SelectionRange>,
    ) -> Option<RenderCell> {
        if cell.c != PLACEHOLDER_CHAR {
            self.prev = None;
            return None;
        }
        let decoded = decode_placeholder_cell(cell, screen_pos.0, screen_pos.1, self.prev);
        self.prev = decoded;
        if let Some(ph) = decoded {
            self.cells.push(ph);
        }
        Some(blank_placeholder_cell(
            cell, point, palette, colors, selection,
        ))
    }

    pub(super) fn finish(self) -> Vec<PlaceholderRun> {
        merge_placeholder_cells(&self.cells)
    }
}

/// Decode a raw ANSI color into the 24-bit integer Kitty Unicode placeholders
/// encode in `fg` (image id low 24 bits) and `underline_color` (placement id).
/// Default/special colors (`Foreground`, `Background`, etc.) return `None`.
fn ansi_color_to_kitty_id(color: AnsiColor) -> Option<u32> {
    match color {
        AnsiColor::Spec(Rgb { r, g, b }) => {
            Some(((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
        }
        AnsiColor::Indexed(i) => Some(i as u32),
        AnsiColor::Named(named) => {
            let idx = named as usize;
            (idx < 16).then_some(idx as u32)
        }
    }
}

/// Decode a `U+10EEEE` Kitty Unicode placeholder cell from raw terminal cell
/// attributes (before theme color resolution), honoring Kitty's same-row
/// continuation rule when diacritics are omitted.
fn decode_placeholder_cell(
    cell: &Cell,
    screen_row: isize,
    screen_col: usize,
    prev: Option<DecodedPlaceholder>,
) -> Option<DecodedPlaceholder> {
    if cell.c != PLACEHOLDER_CHAR {
        return None;
    }
    let low_id = ansi_color_to_kitty_id(cell.fg)?;
    let placement_id = cell
        .underline_color()
        .and_then(ansi_color_to_kitty_id)
        .unwrap_or(0);

    let mut d_row: Option<u16> = None;
    let mut d_col: Option<u16> = None;
    let mut d_msb: Option<u16> = None;
    if let Some(zw) = cell.zerowidth() {
        let mut idx = 0u8;
        for &ch in zw {
            if let Some(val) = placeholder_diacritic_index(ch) {
                match idx {
                    0 => d_row = Some(val),
                    1 => d_col = Some(val),
                    _ => {
                        d_msb = Some(val);
                        break;
                    }
                }
                idx += 1;
            }
        }
    }

    let cont = prev.filter(|p| {
        p.screen_row == screen_row
            && p.screen_col + 1 == screen_col
            && (p.image_id & 0x00FF_FFFF) == low_id
            && p.placement_id == placement_id
    });
    let continues_prev = cont.is_some_and(|p| {
        (d_row.is_none() || d_row == Some(p.img_row))
            && (d_col.is_none() || p.img_col.checked_add(1) == d_col)
    });
    let img_row = d_row.or_else(|| cont.map(|p| p.img_row)).unwrap_or(0);
    let img_col = match d_col {
        Some(c) => c,
        None => match cont {
            Some(p) if d_row.is_none() || d_row == Some(p.img_row) => p.img_col.saturating_add(1),
            _ => 0,
        },
    };
    let msb = match d_msb {
        Some(v) if v <= 255 => u32::from(v),
        Some(_) => 0,
        None if continues_prev => cont.map_or(0, |p| p.image_id >> 24),
        None => 0,
    };
    let image_id = low_id | (msb << 24);
    if image_id == 0 {
        return None;
    }
    Some(DecodedPlaceholder {
        image_id,
        placement_id,
        screen_row,
        screen_col,
        img_row,
        img_col,
    })
}

/// Blank `RenderCell` for a `U+10EEEE` placeholder cell: suppresses the PUA
/// glyph, combining marks, and underline metadata while preserving cell
/// background and selection highlights.
fn blank_placeholder_cell(
    cell: &Cell,
    point: AlacPoint,
    palette: &[Rgb; 256],
    colors: &PaintColors,
    selection: Option<&SelectionRange>,
) -> RenderCell {
    let (bgc, bg_default) = resolve(cell.bg, palette, colors.fg_rgb, colors.bg_rgb);
    let selected = selection.is_some_and(|s| s.contains(point));
    RenderCell {
        c: ' ',
        bg: to_hsla(bgc),
        draw_bg: !bg_default,
        selected,
        ..RenderCell::default()
    }
}

/// Merge row-major placeholder cells into contiguous rectangular runs via a
/// 2-pass horizontal then vertical merge (linear in the number of runs by
/// tracking only the previous row's active runs), minimizing `paint_image`
/// calls and preserving exact clipping around partial scrolls or occlusions.
fn merge_placeholder_cells(cells: &[DecodedPlaceholder]) -> Vec<PlaceholderRun> {
    if cells.is_empty() {
        return Vec::new();
    }
    let mut h_runs: Vec<PlaceholderRun> = Vec::new();
    for cell in cells {
        if let Some(last) = h_runs.last_mut()
            && last.image_id == cell.image_id
            && last.placement_id == cell.placement_id
            && last.screen_row == cell.screen_row
            && last.screen_col + last.span_cols == cell.screen_col
            && last.img_row == cell.img_row
            && last.img_col as usize + last.span_cols == cell.img_col as usize
        {
            last.span_cols += 1;
        } else {
            h_runs.push(PlaceholderRun {
                image_id: cell.image_id,
                placement_id: cell.placement_id,
                screen_row: cell.screen_row,
                screen_col: cell.screen_col,
                span_cols: 1,
                span_rows: 1,
                img_row: cell.img_row,
                img_col: cell.img_col,
            });
        }
    }

    let mut merged: Vec<PlaceholderRun> = Vec::with_capacity(h_runs.len());
    let mut curr_row: Option<isize> = None;
    let mut prev_row_runs: Vec<usize> = Vec::new();
    let mut curr_row_runs: Vec<usize> = Vec::new();
    let mut prev_cursor = 0usize;

    for run in h_runs {
        if curr_row != Some(run.screen_row) {
            if curr_row.is_some_and(|r| r + 1 == run.screen_row) {
                std::mem::swap(&mut prev_row_runs, &mut curr_row_runs);
                curr_row_runs.clear();
            } else {
                prev_row_runs.clear();
                curr_row_runs.clear();
            }
            curr_row = Some(run.screen_row);
            prev_cursor = 0;
        }

        // Advance past previous-row runs strictly to the left of `run.screen_col`.
        while prev_cursor < prev_row_runs.len()
            && merged[prev_row_runs[prev_cursor]].screen_col < run.screen_col
        {
            prev_cursor += 1;
        }

        let matched = prev_row_runs.get(prev_cursor).copied().filter(|&idx| {
            let r = &merged[idx];
            r.image_id == run.image_id
                && r.placement_id == run.placement_id
                && r.screen_col == run.screen_col
                && r.span_cols == run.span_cols
                && r.screen_row + r.span_rows as isize == run.screen_row
                && r.img_col == run.img_col
                && r.img_row as usize + r.span_rows == run.img_row as usize
        });

        if let Some(idx) = matched {
            merged[idx].span_rows += 1;
            curr_row_runs.push(idx);
            prev_cursor += 1;
        } else {
            let idx = merged.len();
            merged.push(run);
            curr_row_runs.push(idx);
        }
    }
    merged
}

/// Compute the full aspect-ratio-preserving image destination bounds and the
/// run's clipped viewport bounds for a merged [`PlaceholderRun`].
///
/// `U=1` placeholders are the one path that letterboxes: the image is fitted
/// uniformly inside the placement's cell box and centered. That matches
/// kitty's `grman_put_cell_image` and ghostty's unicode-placeholder layout;
/// direct (`U=0`) placements stretch instead — see `direct_image_layout`.
pub(super) fn placeholder_image_layout(
    run: &PlaceholderRun,
    pixel_size: (u32, u32),
    vp_span: (u32, u32),
    geom: &CellGeom,
    device_cell: (f32, f32),
    viewport_bounds: Bounds<Pixels>,
) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
    let (width_px, height_px) = pixel_size;
    if width_px == 0 || height_px == 0 {
        return None;
    }
    let cell_w = geom.cell_width.as_f32();
    let line_h = geom.line_height.as_f32();
    if cell_w <= 0. || line_h <= 0. {
        return None;
    }
    let (vp_cols, vp_rows) = vp_span;
    let (round_w, round_h) = device_cell;
    let img_w = width_px as f32;
    let img_h = height_px as f32;
    let (total_cols, total_rows) = match (vp_cols > 0, vp_rows > 0) {
        (true, true) => (vp_cols as f32, vp_rows as f32),
        (true, false) => {
            let c = vp_cols as f32;
            let r = ((c * round_w) * (img_h / img_w) / round_h).ceil().max(1.);
            (c, r)
        }
        (false, true) => {
            let r = vp_rows as f32;
            let c = ((r * round_h) * (img_w / img_h) / round_w).ceil().max(1.);
            (c, r)
        }
        (false, false) => (img_w / round_w, img_h / round_h),
    };
    let box_w = cell_w * total_cols;
    let box_h = line_h * total_rows;
    let fit = (box_w / img_w).min(box_h / img_h);
    let draw_w = img_w * fit;
    let draw_h = img_h * fit;
    let pad_x = (box_w - draw_w) * 0.5;
    let pad_y = (box_h - draw_h) * 0.5;

    let full_x =
        geom.origin.x.as_f32() + cell_w * (run.screen_col as f32 - run.img_col as f32) + pad_x;
    let full_y =
        geom.origin.y.as_f32() + line_h * (run.screen_row as f32 - run.img_row as f32) + pad_y;
    let image_bounds = Bounds {
        origin: point(px(full_x), px(full_y)),
        size: size(px(draw_w), px(draw_h)),
    };
    let run_bounds = Bounds {
        origin: point(
            px(geom.origin.x.as_f32() + cell_w * run.screen_col as f32),
            px(geom.origin.y.as_f32() + line_h * run.screen_row as f32),
        ),
        size: size(
            px(cell_w * run.span_cols as f32),
            px(line_h * run.span_rows as f32),
        ),
    };
    let clip_bounds = run_bounds.intersect(&viewport_bounds);
    if clip_bounds.is_empty() {
        return None;
    }
    Some((image_bounds, clip_bounds))
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::index::{Column as AlacColumn, Line as AlacLine};
    use alacritty_terminal::term::cell::Flags;
    use alacritty_terminal::vte::ansi::NamedColor;
    use tty7_core::core::kitty_graphics::PLACEHOLDER_DIACRITICS;

    use super::super::{UnderlineKind, tests::test_colors};
    use super::*;

    fn mk_cell(fg: AnsiColor, ul: Option<AnsiColor>, marks: &[char]) -> Cell {
        let mut c = Cell {
            c: PLACEHOLDER_CHAR,
            fg,
            ..Cell::default()
        };
        c.set_underline_color(ul);
        for &m in marks {
            c.push_zerowidth(m);
        }
        c
    }

    #[test]
    fn placeholder_cell_decoding_covers_colors_diacritics_and_continuation() {
        let d = PLACEHOLDER_DIACRITICS;

        // 24-bit RGB fg + RGB underline color + 2 diacritics (row=2, col=5).
        let rgb_fg = AnsiColor::Spec(Rgb {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        });
        let rgb_ul = Some(AnsiColor::Spec(Rgb {
            r: 0x00,
            g: 0x01,
            b: 0x02,
        }));
        let d1 =
            decode_placeholder_cell(&mk_cell(rgb_fg, rgb_ul, &[d[2], d[5]]), 4, 10, None).unwrap();
        assert_eq!(
            (d1.image_id, d1.placement_id, d1.img_row, d1.img_col),
            (0x12_3456, 0x00_0102, 2, 5)
        );

        // 0-diacritic continuation cell immediately to the right inherits row and col+1.
        let d2 = decode_placeholder_cell(&mk_cell(rgb_fg, rgb_ul, &[]), 4, 11, Some(d1)).unwrap();
        assert_eq!(
            (d2.image_id, d2.placement_id, d2.img_row, d2.img_col),
            (0x12_3456, 0x00_0102, 2, 6)
        );

        // 3rd diacritic carries the MSB byte (bits 24..31), plus indexed/named colors.
        let idx_fg = AnsiColor::Indexed(7);
        let named_ul = Some(AnsiColor::Named(NamedColor::BrightRed));
        let d3 = decode_placeholder_cell(
            &mk_cell(idx_fg, named_ul, &[d[0], d[1], d[0x0A]]),
            1,
            0,
            None,
        )
        .unwrap();
        assert_eq!(
            (d3.image_id, d3.placement_id, d3.img_row, d3.img_col),
            (0x0A00_0007, 9, 0, 1)
        );

        // Continuation right after 3-diacritic cell inherits MSB too.
        let c_cont = mk_cell(idx_fg, named_ul, &[]);
        let d4 = decode_placeholder_cell(&c_cont, 1, 1, Some(d3)).unwrap();
        assert_eq!((d4.image_id, d4.img_row, d4.img_col), (0x0A00_0007, 0, 2));

        // Non-continuation / MSB-reset edge cases relative to `d4` at (1, 1):
        let cases: &[(&[char], isize, usize, (u32, u16, u16))] = &[
            // 1-diacritic row change: starts new row at col 0, must NOT inherit MSB.
            (&[d[3]], 1, 2, (7, 3, 0)),
            // 2-diacritic non-contiguous col jump: must NOT inherit MSB.
            (&[d[0], d[9]], 1, 2, (7, 0, 9)),
            // 3rd diacritic > 255: MSB = 0, must NOT inherit `cont` MSB.
            (&[d[0], d[3], d[260]], 1, 2, (7, 0, 3)),
            // Column gap or row wrap: must NOT continue from previous placeholder.
            (&[], 1, 3, (7, 0, 0)),
            (&[], 2, 0, (7, 0, 0)),
        ];
        for &(marks, row, col, expected) in cases {
            let decoded =
                decode_placeholder_cell(&mk_cell(idx_fg, named_ul, marks), row, col, Some(d4))
                    .unwrap();
            assert_eq!(
                (decoded.image_id, decoded.img_row, decoded.img_col),
                expected
            );
        }

        // Non-Kitty diacritics in `zerowidth` are skipped cleanly.
        let d_non_kitty = decode_placeholder_cell(
            &mk_cell(idx_fg, None, &['\u{0301}', d[4], '\u{0308}', d[6]]),
            0,
            0,
            None,
        )
        .unwrap();
        assert_eq!((d_non_kitty.img_row, d_non_kitty.img_col), (4, 6));

        // Default foreground (even with a 3rd diacritic) returns None.
        assert_eq!(
            decode_placeholder_cell(
                &mk_cell(
                    AnsiColor::Named(NamedColor::Foreground),
                    None,
                    &[d[0], d[0], d[1]],
                ),
                0,
                0,
                None,
            ),
            None
        );
    }

    #[test]
    fn placeholder_rect_merging_handles_full_scrolled_sliver_and_occluded_grids() {
        let mk = |sr: isize, sc: usize, ir: u16, ic: u16| DecodedPlaceholder {
            image_id: 42,
            placement_id: 1,
            screen_row: sr,
            screen_col: sc,
            img_row: ir,
            img_col: ic,
        };

        // (1) Full 4x3 rectangle merges to a single run.
        let full: Vec<_> = (0..3)
            .flat_map(|r| (0..4).map(move |c| mk((r + 2) as isize, c + 5, r as u16, c as u16)))
            .collect();
        assert_eq!(
            merge_placeholder_cells(&full),
            vec![PlaceholderRun {
                image_id: 42,
                placement_id: 1,
                screen_row: 2,
                screen_col: 5,
                span_cols: 4,
                span_rows: 3,
                img_row: 0,
                img_col: 0,
            }]
        );

        // (2) Partially scrolled off top + sliver row (`screen_row = -1`) merges cleanly with row 0.
        let scrolled: Vec<_> = (-1..2isize)
            .flat_map(|r| (0..4).map(move |c| mk(r, c, (r + 2) as u16, c as u16)))
            .collect();
        assert_eq!(
            merge_placeholder_cells(&scrolled),
            vec![PlaceholderRun {
                image_id: 42,
                placement_id: 1,
                screen_row: -1,
                screen_col: 0,
                span_cols: 4,
                span_rows: 3,
                img_row: 1,
                img_col: 0,
            }]
        );

        // (3) Center 2x1 popup occluding a 6x3 image splits into 4 clean rects:
        // top strip, left & right strips on middle row, bottom strip.
        let occluded: Vec<_> = (0..3)
            .flat_map(|r| {
                (0..6)
                    .filter(move |&c| !(r == 1 && (2..4).contains(&c)))
                    .map(move |c| mk(r as isize, c, r as u16, c as u16))
            })
            .collect();
        let rects: Vec<_> = merge_placeholder_cells(&occluded)
            .into_iter()
            .map(|r| (r.screen_row, r.screen_col, r.span_cols, r.span_rows))
            .collect();
        assert_eq!(
            rects,
            [(0, 0, 6, 1), (1, 0, 2, 1), (1, 4, 2, 1), (2, 0, 6, 1)]
        );
    }

    #[test]
    fn placeholder_cell_renders_blank_without_tofu_or_underline() {
        let mut cell = mk_cell(
            AnsiColor::Spec(Rgb { r: 0, g: 0, b: 42 }),
            Some(AnsiColor::Spec(Rgb { r: 0, g: 0, b: 1 })),
            &[PLACEHOLDER_DIACRITICS[0], PLACEHOLDER_DIACRITICS[0]],
        );
        cell.flags = Flags::UNDERLINE | Flags::STRIKEOUT;

        let palette = [Rgb { r: 0, g: 0, b: 0 }; 256];
        let colors = test_colors();
        let rc = blank_placeholder_cell(
            &cell,
            AlacPoint::new(AlacLine(0), AlacColumn(0)),
            &palette,
            &colors,
            None,
        );
        assert_eq!(rc.c, ' ');
        assert!(rc.marks.is_none());
        assert_eq!(rc.underline, UnderlineKind::None);
        assert_eq!(rc.underline_color, None);
        assert!(!rc.strikeout);
        assert!(!rc.draw_bg);
    }

    #[test]
    fn placeholder_image_layout_preserves_aspect_ratio_and_offsets_scrolled_runs() {
        let geom = CellGeom {
            origin: point(px(10.), px(20.)),
            cell_width: px(10.),
            line_height: px(20.),
            cols: 40,
            rows: 20,
        };
        let viewport = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(400.), px(400.)),
        };
        // Image is 200x100 (2:1 aspect), placed in a 10x5 cell box = 100x100 logical px.
        // Aspect-ratio fit inside 100x100 gives draw_w=100, draw_h=50, vertically centered (+25px).
        // Run starts at screen_row=0 showing img_row=2..5 (scrolled up by 2 rows = -40px).
        let run = PlaceholderRun {
            image_id: 7,
            placement_id: 1,
            screen_row: 0,
            screen_col: 3,
            span_cols: 10,
            span_rows: 3,
            img_row: 2,
            img_col: 0,
        };
        let (img_bounds, clip_bounds) =
            placeholder_image_layout(&run, (200, 100), (10, 5), &geom, (10., 20.), viewport)
                .unwrap();
        assert_eq!(
            (img_bounds.origin, img_bounds.size),
            (point(px(40.), px(5.)), size(px(100.), px(50.)))
        );
        assert_eq!(
            (clip_bounds.origin, clip_bounds.size),
            (point(px(40.), px(20.)), size(px(100.), px(60.)))
        );

        let full_run = PlaceholderRun {
            screen_row: 0,
            screen_col: 0,
            span_cols: 10,
            span_rows: 3,
            img_row: 0,
            img_col: 0,
            ..run
        };
        // (pixel_size, vp_span, device_cell) -> (expected_origin, expected_size):
        let span_cases = [
            // cols-only (`r=0`): 10 cols * 10px = 100px wide -> 50px tall -> ceil(50/20) = 3 rows, pad_y = 5px.
            (
                (200, 100),
                (10, 0),
                (10., 20.),
                point(px(10.), px(25.)),
                size(px(100.), px(50.)),
            ),
            // rows-only (`c=0`): 2 rows * 20px = 40px tall -> 80px wide -> ceil(80/10) = 8 cols.
            (
                (200, 100),
                (0, 2),
                (10., 20.),
                point(px(10.), px(20.)),
                size(px(80.), px(40.)),
            ),
            // 0/0 tiny `< 1 cell` image (4x4 px) at HiDPI scale=2.0 (round_w=20, round_h=40):
            // renders at 1:1 device pixels (2x2 logical px), NOT upscaled to fill a cell.
            (
                (4, 4),
                (0, 0),
                (20., 40.),
                point(px(10.), px(20.)),
                size(px(2.), px(2.)),
            ),
        ];
        for (px_size, vp_span, dev_cell, exp_origin, exp_size) in span_cases {
            let (b, _) =
                placeholder_image_layout(&full_run, px_size, vp_span, &geom, dev_cell, viewport)
                    .unwrap();
            assert_eq!((b.origin, b.size), (exp_origin, exp_size));
        }

        // Sliver run (`screen_row = -1`, `geom.origin.y = 30` with `frac = 0.5`):
        // clips cleanly at `viewport.origin.y = 20`.
        let sliver_geom = CellGeom {
            origin: point(px(10.), px(30.)),
            ..geom
        };
        let sliver_run = PlaceholderRun {
            screen_row: -1,
            screen_col: 0,
            span_cols: 4,
            span_rows: 2,
            img_row: 0,
            img_col: 0,
            ..run
        };
        let (_, sliver_clip) = placeholder_image_layout(
            &sliver_run,
            (40, 40),
            (4, 2),
            &sliver_geom,
            (10., 20.),
            viewport,
        )
        .unwrap();
        assert_eq!(
            (sliver_clip.origin, sliver_clip.size),
            (point(px(10.), px(20.)), size(px(40.), px(30.)))
        );

        // Run fully outside viewport returns None.
        let off_run = PlaceholderRun {
            screen_row: 25,
            screen_col: 0,
            span_cols: 4,
            span_rows: 2,
            img_row: 0,
            img_col: 0,
            ..run
        };
        assert_eq!(
            placeholder_image_layout(&off_run, (40, 40), (4, 2), &geom, (10., 20.), viewport),
            None
        );
    }
}
