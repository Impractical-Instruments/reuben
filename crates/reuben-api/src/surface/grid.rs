//! A screen doc's grid: `cols` cells wide and as tall as its lowest control. Each control covers a
//! rectangle of cells, its footprint, from its `at` cell; no two footprints share a cell and none
//! runs past the grid's width.
//!
//! `at` and `span` come straight from a hand-editable doc with no upper bound, so every sum here
//! is checked or saturating: a control near `usize::MAX` is off the grid, never an overflow.

use alloc::vec;
use alloc::vec::Vec;

/// The grid width of a doc that names no `cols`.
pub const DEFAULT_COLS: usize = 4;

/// A rectangle of grid cells: its top-left cell and its size, all in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cells {
    pub col: usize,
    pub row: usize,
    pub w: usize,
    pub h: usize,
}

impl Cells {
    pub fn new(at: [usize; 2], span: [usize; 2]) -> Self {
        let ([col, row], [w, h]) = (at, span);
        Self { col, row, w, h }
    }

    /// Whether the two share a cell.
    pub fn overlaps(&self, other: &Cells) -> bool {
        self.col < other.col.saturating_add(other.w)
            && other.col < self.col.saturating_add(self.w)
            && self.row < other.bottom()
            && other.row < self.bottom()
    }

    /// Whether it covers a cell and lies inside a grid `cols` wide.
    pub fn fits(&self, cols: usize) -> bool {
        self.w > 0 && self.h > 0 && self.col.checked_add(self.w).is_some_and(|end| end <= cols)
    }

    /// The first row below it, or `usize::MAX` for one that reaches the last row.
    pub fn bottom(&self) -> usize {
        self.row.saturating_add(self.h)
    }
}

/// The span `widget` has when its control names none, on a grid `cols` wide.
pub fn default_span(widget: &str, cols: usize) -> [usize; 2] {
    match widget {
        "fader" => [1, 2],
        // As wide as the grid is now, so it fits on any grid and has nothing beside it.
        "keyboard" => [cols, 1],
        _ => [1, 1],
    }
}

/// The span a control covers: its own `span`, else its widget's default.
pub fn footprint(span: Option<[usize; 2]>, widget: &str, cols: usize) -> [usize; 2] {
    span.unwrap_or_else(|| default_span(widget, cols))
}

/// The first cell, scanning row by row from the top-left, where `span` covers nothing in `taken`
/// and stays inside a grid `cols` wide. `None` when no cell can: `span` is empty or wider than the
/// grid. The grid grows downward, so any other span finds one.
pub fn first_free(taken: &[Cells], span: [usize; 2], cols: usize) -> Option<[usize; 2]> {
    if !Cells::new([0, 0], span).fits(cols) {
        return None;
    }
    // The first free row is the top one or the first below some taken rectangle, so only those
    // rows are scanned. A rectangle that would run past the last row has no place.
    let mut rows: Vec<usize> = core::iter::once(0)
        .chain(taken.iter().map(Cells::bottom))
        .filter(|row| row.checked_add(span[1]).is_some())
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows.into_iter()
        .flat_map(|row| (0..=cols - span[0]).map(move |col| [col, row]))
        .find(|&at| {
            let cells = Cells::new(at, span);
            !taken.iter().any(|t| t.overlaps(&cells))
        })
}

/// Why a control has no place on the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Misplaced {
    /// Its span covers no cell.
    Empty,
    /// Its footprint runs past the grid's width.
    OffGrid,
    /// Its footprint shares a cell with the control at this index, placed before it.
    Overlaps(usize),
}

/// One control as the layout takes it: where the doc puts it, if anywhere, and its footprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub at: Option<[usize; 2]>,
    pub span: [usize; 2],
}

/// Every control's place, in doc order, as a reader lays the doc out. `None` in `items` is a
/// control already skipped for another reason: it takes no cells, and its answer is `None`.
///
/// Controls with an `at` go down first, in doc order: one that runs off the grid, or overlaps one
/// placed before it, is misplaced. Then each control with no `at` takes the first free cell its
/// footprint fits, in doc order, after every placed one.
pub fn lay_out(items: &[Option<Item>], cols: usize) -> Vec<Option<Result<Cells, Misplaced>>> {
    let mut laid: Vec<Option<Result<Cells, Misplaced>>> = Vec::with_capacity(items.len());
    let mut taken: Vec<(usize, Cells)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let found = item.map(|item| {
            let at = item.at?;
            let cells = Cells::new(at, item.span);
            Some(match misplaced(&cells, cols, &taken) {
                Some(why) => Err(why),
                None => {
                    taken.push((index, cells));
                    Ok(cells)
                }
            })
        });
        laid.push(found.flatten());
    }
    for (index, item) in items.iter().enumerate() {
        let Some(Item { at: None, span }) = *item else {
            continue;
        };
        let cells: Vec<Cells> = taken.iter().map(|(_, cells)| *cells).collect();
        laid[index] = Some(match first_free(&cells, span, cols) {
            Some(at) => {
                let cells = Cells::new(at, span);
                taken.push((index, cells));
                Ok(cells)
            }
            None if span.contains(&0) => Err(Misplaced::Empty),
            None => Err(Misplaced::OffGrid),
        });
    }
    laid
}

/// Why `cells` cannot go on a grid `cols` wide that already holds `taken`, each with its index.
pub fn misplaced(cells: &Cells, cols: usize, taken: &[(usize, Cells)]) -> Option<Misplaced> {
    if cells.w == 0 || cells.h == 0 {
        return Some(Misplaced::Empty);
    }
    if !cells.fits(cols) {
        return Some(Misplaced::OffGrid);
    }
    taken
        .iter()
        .find(|(_, other)| other.overlaps(cells))
        .map(|(index, _)| Misplaced::Overlaps(*index))
}

/// Why a control cannot be placed where a caller asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplaceable {
    /// The index names no control.
    NoControl,
    /// The span covers no cell.
    Empty,
    /// The footprint runs past the grid's width.
    OffGrid,
}

/// Every control's cells once the one at `index` is placed at `at`, covering `span`, on a grid
/// `cols` wide. `cells` is each control's place as [`lay_out`] resolves it; `None` is a control the
/// layout skips, which neither moves nor is in the way.
///
/// The placed control lands first. Every control it covers moves straight down, just far enough to
/// clear it, and one that lands on another pushes that one down in turn. The displaced settle in
/// the order of their cells before the place, top to bottom and then left to right, so list order
/// decides nothing. Columns are kept, the grid grows at the bottom, and nothing moves up into the
/// holes left behind.
pub fn reflow(
    cells: &[Option<Cells>],
    cols: usize,
    index: usize,
    at: [usize; 2],
    span: [usize; 2],
) -> Result<Vec<Option<Cells>>, Unplaceable> {
    if index >= cells.len() {
        return Err(Unplaceable::NoControl);
    }
    if span.contains(&0) {
        return Err(Unplaceable::Empty);
    }
    let placed = Cells::new(at, span);
    if !placed.fits(cols) {
        return Err(Unplaceable::OffGrid);
    }
    let mut order: Vec<(usize, Cells)> = (cells.iter().enumerate())
        .filter(|(other, _)| *other != index)
        .filter_map(|(other, cells)| Some((other, (*cells)?)))
        .collect();
    order.sort_unstable_by_key(|(other, cells)| (cells.row, cells.col, *other));
    let mut laid = cells.to_vec();
    laid[index] = Some(placed);
    let mut settled = vec![placed];
    // A control settled before this one and sharing a column with it was above it before the
    // place, since nothing overlapped and nothing moves up, so clearing what is settled pushes it
    // down past what pushed it and never lifts it over a control it was below. Each pass lands it
    // strictly lower, and none overlaps at the last row, so the loop ends.
    for (other, mut cells) in order {
        while let Some(clear) = (settled.iter())
            .filter(|done| done.overlaps(&cells))
            .map(Cells::bottom)
            .max()
        {
            cells.row = clear;
        }
        settled.push(cells);
        laid[other] = Some(cells);
    }
    Ok(laid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn each_widget_has_its_default_span() {
        assert_eq!(default_span("fader", 4), [1, 2]);
        assert_eq!(default_span("keyboard", 4), [4, 1]);
        assert_eq!(default_span("keyboard", 7), [7, 1]);
        for widget in [
            "radial",
            "param-toggle",
            "note-toggle",
            "chord-button",
            "xy-pad",
            "grid",
            "visualizer",
            "selector",
        ] {
            assert_eq!(default_span(widget, 4), [1, 1], "{widget}");
        }
    }

    #[test]
    fn a_footprint_is_the_span_when_set_else_the_widgets_default() {
        assert_eq!(footprint(Some([2, 3]), "fader", 4), [2, 3]);
        assert_eq!(footprint(None, "fader", 4), [1, 2]);
        assert_eq!(footprint(None, "keyboard", 6), [6, 1]);
        assert_eq!(footprint(Some([2, 1]), "keyboard", 6), [2, 1]);
    }

    #[test]
    fn cells_overlap_only_when_they_share_a_cell() {
        let a = Cells::new([0, 0], [2, 2]);
        assert!(a.overlaps(&Cells::new([1, 1], [1, 1])));
        assert!(a.overlaps(&Cells::new([1, 0], [3, 1])));
        assert!(!a.overlaps(&Cells::new([2, 0], [1, 2])), "beside it");
        assert!(!a.overlaps(&Cells::new([0, 2], [4, 1])), "below it");
        assert!(!a.overlaps(&Cells::new([0, 0], [0, 1])), "an empty span");
    }

    #[test]
    fn cells_fit_inside_the_grid_width_and_cover_a_cell() {
        assert!(Cells::new([0, 0], [4, 1]).fits(4));
        assert!(Cells::new([3, 9], [1, 2]).fits(4));
        assert!(!Cells::new([3, 0], [2, 1]).fits(4));
        assert!(!Cells::new([4, 0], [1, 1]).fits(4));
        assert!(!Cells::new([0, 0], [0, 1]).fits(4));
        assert!(!Cells::new([0, 0], [1, 0]).fits(4));
    }

    #[test]
    fn first_free_scans_row_by_row_for_a_cell_its_span_fits() {
        assert_eq!(first_free(&[], [1, 1], 4), Some([0, 0]));
        let taken = [Cells::new([0, 0], [1, 2]), Cells::new([1, 0], [1, 1])];
        assert_eq!(first_free(&taken, [1, 1], 4), Some([2, 0]));
        assert_eq!(first_free(&taken, [2, 1], 4), Some([2, 0]));
        assert_eq!(first_free(&taken, [3, 1], 4), Some([1, 1]));
        assert_eq!(first_free(&taken, [4, 1], 4), Some([0, 2]));
        assert_eq!(first_free(&taken, [5, 1], 4), None, "wider than the grid");
        assert_eq!(first_free(&taken, [0, 1], 4), None, "an empty span");
    }

    #[test]
    fn a_default_keyboard_takes_the_first_wholly_empty_row() {
        let taken = [
            Cells::new([0, 0], [1, 1]),
            Cells::new([3, 1], [1, 2]),
            Cells::new([1, 4], [1, 1]),
        ];
        let span = default_span("keyboard", 4);
        assert_eq!(first_free(&taken, span, 4), Some([0, 3]));
    }

    fn placed(at: [usize; 2], span: [usize; 2]) -> Option<Item> {
        Some(Item { at: Some(at), span })
    }

    fn unplaced(span: [usize; 2]) -> Option<Item> {
        Some(Item { at: None, span })
    }

    #[test]
    fn a_later_control_overlapping_an_earlier_one_is_misplaced() {
        let laid = lay_out(
            &[
                placed([0, 0], [2, 2]),
                placed([1, 1], [1, 1]),
                placed([2, 0], [1, 1]),
            ],
            4,
        );
        assert_eq!(
            laid,
            vec![
                Some(Ok(Cells::new([0, 0], [2, 2]))),
                Some(Err(Misplaced::Overlaps(0))),
                Some(Ok(Cells::new([2, 0], [1, 1]))),
            ]
        );
    }

    #[test]
    fn a_control_off_the_grid_or_spanning_nothing_is_misplaced_and_takes_no_cells() {
        let laid = lay_out(
            &[
                placed([3, 0], [2, 1]),
                placed([0, 0], [0, 1]),
                placed([3, 0], [1, 1]),
            ],
            4,
        );
        assert_eq!(
            laid,
            vec![
                Some(Err(Misplaced::OffGrid)),
                Some(Err(Misplaced::Empty)),
                Some(Ok(Cells::new([3, 0], [1, 1]))),
            ]
        );
    }

    #[test]
    fn a_control_with_no_at_goes_in_the_first_free_cell_after_every_placed_one() {
        let laid = lay_out(
            &[
                unplaced([1, 1]),
                None,
                placed([0, 0], [1, 1]),
                placed([1, 0], [1, 2]),
                unplaced([4, 1]),
                unplaced([1, 1]),
            ],
            4,
        );
        assert_eq!(
            laid,
            vec![
                Some(Ok(Cells::new([2, 0], [1, 1]))),
                None,
                Some(Ok(Cells::new([0, 0], [1, 1]))),
                Some(Ok(Cells::new([1, 0], [1, 2]))),
                Some(Ok(Cells::new([0, 2], [4, 1]))),
                Some(Ok(Cells::new([3, 0], [1, 1]))),
            ]
        );
    }

    #[test]
    fn cells_at_or_spanning_the_largest_index_neither_overflow_nor_fit() {
        let far = Cells::new([usize::MAX, 0], [1, 1]);
        let tall = Cells::new([0, 1], [1, usize::MAX]);
        let wide = Cells::new([1, 0], [usize::MAX, 1]);
        for cells in [far, tall, wide] {
            assert!(!cells.fits(4) || cells == tall, "{cells:?}");
            assert_eq!(cells.bottom(), cells.row.saturating_add(cells.h));
        }
        assert!(tall.fits(4), "a tall span stays inside the grid's width");
        assert!(tall.overlaps(&Cells::new([0, 5], [1, 1])));
        assert!(!far.overlaps(&Cells::new([0, 0], [4, 1])));
        assert!(wide.overlaps(&Cells::new([3, 0], [1, 1])));
        assert_eq!(first_free(&[tall], [1, 1], 4), Some([0, 0]));
        assert_eq!(first_free(&[tall], [4, 1], 4), Some([0, 0]));
        assert_eq!(
            first_free(&[Cells::new([0, 0], [4, usize::MAX])], [1, 1], 4),
            None
        );
    }

    #[test]
    fn a_control_at_or_spanning_the_largest_index_is_misplaced_and_nothing_panics() {
        let laid = lay_out(
            &[
                placed([usize::MAX, 0], [1, 1]),
                placed([0, 0], [usize::MAX, 1]),
                placed([0, usize::MAX], [1, usize::MAX]),
                unplaced([1, 1]),
            ],
            4,
        );
        assert_eq!(
            laid,
            vec![
                Some(Err(Misplaced::OffGrid)),
                Some(Err(Misplaced::OffGrid)),
                Some(Ok(Cells::new([0, usize::MAX], [1, usize::MAX]))),
                Some(Ok(Cells::new([0, 0], [1, 1]))),
            ]
        );
    }

    #[test]
    fn a_control_with_no_at_wider_than_the_grid_is_misplaced() {
        let laid = lay_out(&[unplaced([5, 1]), unplaced([0, 1])], 4);
        let found: Vec<_> = laid.into_iter().flatten().collect();
        assert_eq!(found, [Err(Misplaced::OffGrid), Err(Misplaced::Empty)]);
    }

    fn at(col: usize, row: usize, w: usize, h: usize) -> Option<Cells> {
        Some(Cells::new([col, row], [w, h]))
    }

    #[test]
    fn a_control_placed_on_free_cells_moves_and_nothing_else_does() {
        let cells = [at(0, 0, 1, 2), at(1, 0, 1, 1), at(2, 0, 1, 1)];
        let placed = reflow(&cells, 4, 1, [3, 1], [1, 1]).unwrap();
        assert_eq!(placed, [at(0, 0, 1, 2), at(3, 1, 1, 1), at(2, 0, 1, 1)]);
    }

    #[test]
    fn what_the_placed_control_lands_on_moves_straight_down_just_clear_of_it() {
        let cells = [
            at(0, 0, 1, 1),
            at(1, 0, 1, 1),
            at(2, 0, 2, 1),
            at(3, 3, 1, 1),
        ];
        let placed = reflow(&cells, 4, 0, [1, 0], [2, 2]).unwrap();
        assert_eq!(
            placed,
            [
                at(1, 0, 2, 2),
                at(1, 2, 1, 1),
                at(2, 2, 2, 1),
                at(3, 3, 1, 1)
            ],
            "each moves down in its own columns; one in no way stays put"
        );
    }

    #[test]
    fn a_reflow_cascades_down_a_column() {
        let cells = [
            at(0, 0, 1, 1),
            at(1, 0, 1, 2),
            at(1, 2, 1, 1),
            at(0, 3, 2, 1),
            at(2, 3, 1, 1),
        ];
        let placed = reflow(&cells, 4, 0, [1, 0], [1, 1]).unwrap();
        assert_eq!(
            placed,
            [
                at(1, 0, 1, 1),
                at(1, 1, 1, 2),
                at(1, 3, 1, 1),
                at(0, 4, 2, 1),
                at(2, 3, 1, 1),
            ]
        );
    }

    #[test]
    fn a_reflow_pulls_nothing_up_into_the_holes_it_leaves() {
        let cells = [at(0, 0, 1, 1), at(0, 1, 1, 1), at(0, 3, 1, 1)];
        let placed = reflow(&cells, 4, 0, [2, 5], [1, 1]).unwrap();
        assert_eq!(
            placed,
            [at(2, 5, 1, 1), at(0, 1, 1, 1), at(0, 3, 1, 1)],
            "row 0 stays empty and row 2 stays a hole"
        );
    }

    #[test]
    fn a_reflow_grows_the_grid_at_the_bottom_and_keeps_every_column() {
        let cells = [
            at(0, 0, 4, 1),
            at(0, 1, 1, 1),
            at(3, 1, 1, 1),
            at(1, 9, 1, 1),
        ];
        let placed = reflow(&cells, 4, 3, [0, 1], [4, 1]).unwrap();
        assert_eq!(placed[0], at(0, 0, 4, 1));
        assert_eq!(placed[1], at(0, 2, 1, 1));
        assert_eq!(placed[2], at(3, 2, 1, 1));
        assert_eq!(placed[3], at(0, 1, 4, 1));
    }

    #[test]
    fn displaced_controls_settle_top_to_bottom_then_left_to_right() {
        // Listed lowest first: list order must not decide who settles first.
        let cells = [at(0, 2, 2, 1), at(1, 0, 1, 1), at(3, 5, 1, 1)];
        let placed = reflow(&cells, 4, 2, [0, 0], [2, 3]).unwrap();
        assert_eq!(
            placed,
            [at(0, 4, 2, 1), at(1, 3, 1, 1), at(0, 0, 2, 3)],
            "the one from row 0 settles first, and the one from row 2 then clears it"
        );
    }

    #[test]
    fn a_skipped_control_is_neither_moved_nor_in_the_way_and_can_itself_be_placed() {
        let cells = [None, at(0, 0, 1, 1), None];
        let placed = reflow(&cells, 4, 2, [1, 0], [1, 1]).unwrap();
        assert_eq!(placed, [None, at(0, 0, 1, 1), at(1, 0, 1, 1)]);
        let placed = reflow(&cells, 4, 1, [0, 3], [1, 1]).unwrap();
        assert_eq!(placed, [None, at(0, 3, 1, 1), None]);
    }

    #[test]
    fn a_reflow_of_the_same_controls_is_the_same_every_time() {
        let cells: Vec<Option<Cells>> = (0..12).map(|i| at(i % 4, i / 4, 1, 1)).collect();
        let first = reflow(&cells, 4, 5, [0, 0], [3, 2]);
        for _ in 0..8 {
            assert_eq!(reflow(&cells, 4, 5, [0, 0], [3, 2]), first);
        }
        let placed = first.unwrap();
        for (i, a) in placed.iter().enumerate() {
            for b in &placed[i + 1..] {
                assert!(!a.unwrap().overlaps(&b.unwrap()), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn a_place_off_the_grid_or_covering_nothing_or_of_no_control_is_unplaceable() {
        let cells = [at(0, 0, 1, 1)];
        assert_eq!(
            reflow(&cells, 4, 1, [0, 0], [1, 1]),
            Err(Unplaceable::NoControl)
        );
        assert_eq!(
            reflow(&cells, 4, 0, [3, 0], [2, 1]),
            Err(Unplaceable::OffGrid)
        );
        assert_eq!(
            reflow(&cells, 4, 0, [4, 0], [1, 1]),
            Err(Unplaceable::OffGrid)
        );
        assert_eq!(
            reflow(&cells, 4, 0, [usize::MAX, 0], [1, 1]),
            Err(Unplaceable::OffGrid)
        );
        assert_eq!(
            reflow(&cells, 4, 0, [0, 0], [0, 1]),
            Err(Unplaceable::Empty)
        );
        assert_eq!(
            reflow(&cells, 4, 0, [0, 0], [1, 0]),
            Err(Unplaceable::Empty)
        );
    }

    #[test]
    fn a_reflow_pushed_to_the_last_row_neither_overflows_nor_loops() {
        let cells = [at(0, 0, 1, 1), at(0, usize::MAX - 1, 1, 1)];
        let placed = reflow(&cells, 4, 0, [0, usize::MAX - 1], [1, 1]).unwrap();
        assert_eq!(placed[1], at(0, usize::MAX, 1, 1));
    }
}
