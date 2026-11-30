//! Edit mode's grid: the panel drawn as it is played, each control under an overlay that takes
//! every click and drag, so no widget sees one and nothing is sent.
//!
//! Dragging a control places it on the cell it is dropped on, and dragging its corner resizes it:
//! each is one place, and while the control is held the panel shows what that place would land,
//! displaced controls ghosted where it would put them. Right-clicking a control opens a popup of
//! its content ([`editing::content`]).

use eframe::egui::{self, Id, Order, PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use reuben_api::surface::{Cells, Placement};

use super::editing::{self, Asked, Cell, Draft, EditList};
use super::model::{self, Arranged, Control, Panel};
use super::view::{self, GRID_CELL};
use super::Setting;
use crate::surface_edit::Action;
use crate::theme;

/// The side of the square at a control's bottom-right corner that resizes it.
const CORNER: f32 = 12.0;

/// How opaque a control a held place would move is drawn where it would move to.
const GHOST_ALPHA: f32 = 0.4;

/// What edit mode's grid is in the middle of: a control held, a popup open.
#[derive(Debug, Default)]
pub struct Arranging {
    held: Option<Held>,
    popup: Option<Popup>,
}

impl Arranging {
    /// The control whose popup is open.
    pub fn popup(&self) -> Option<usize> {
        self.popup.as_ref().map(|popup| popup.index)
    }

    /// What placing the held control where the pointer aims it would land.
    #[cfg(test)]
    pub fn preview(&self) -> Option<&Result<Placement, String>> {
        self.held.as_ref()?.preview.as_ref()
    }

    /// `self` for the list read again, whose controls are `cells`: a held control is let go, its
    /// place previewed against a doc no longer there, and a popup is closed unless its index still
    /// holds the control it was opened on. A control taken out before it shifts the rest up, and
    /// the doc says nothing of which one went, so any list shorter than before closes it too.
    pub fn reread(self, cells: &[Cell]) -> Self {
        let popup = self.popup.filter(|popup| {
            cells.len() >= popup.len
                && (cells.get(popup.index)).is_some_and(|cell| cell.control.bind == popup.bind)
        });
        Self {
            held: None,
            popup: popup.map(|popup| Popup {
                len: cells.len(),
                ..popup
            }),
        }
    }

    /// Close the popup: its control is about to be taken out, or shifted under it.
    pub fn close_popup(&mut self) {
        self.popup = None;
    }
}

/// A control held by the pointer.
#[derive(Debug)]
struct Held {
    index: usize,
    /// Its cells when it was taken hold of.
    from: Cells,
    grab: Grab,
    /// Where it would be placed, and the span it would be given, as the pointer last aimed it.
    target: Option<Target>,
    /// What placing it at `target` lands; `None` while the target is where it already is.
    preview: Option<Result<Placement, String>>,
}

type Target = ([usize; 2], Option<[usize; 2]>);

#[derive(Debug, Clone, Copy)]
enum Grab {
    /// Moved, held this many cells right of and below its top-left cell.
    Move { offset: [usize; 2] },
    /// Resized from its bottom-right corner.
    Resize,
}

impl Held {
    /// Aim it at the grid cell `cell` is, on a grid `cols` wide, previewing the place on `list`
    /// when the target changed.
    fn aim(&mut self, list: &EditList, cell: [usize; 2], cols: usize) {
        let from = self.from;
        let target = match self.grab {
            Grab::Move { offset } => {
                let col = (cell[0].saturating_sub(offset[0])).min(cols.saturating_sub(from.w));
                ([col, cell[1].saturating_sub(offset[1])], None)
            }
            Grab::Resize => {
                let room = cols.saturating_sub(from.col).max(1);
                let w = (cell[0] + 1).saturating_sub(from.col).clamp(1, room);
                let h = (cell[1] + 1).saturating_sub(from.row).max(1);
                ([from.col, from.row], Some([w, h]))
            }
        };
        if self.target == Some(target) {
            return;
        }
        self.target = Some(target);
        self.preview = (!self.stays(target)).then(|| list.preview(self.index, target.0, target.1));
    }

    /// Whether `target` is where the control already is.
    fn stays(&self, (at, span): Target) -> bool {
        let from = self.from;
        at == [from.col, from.row] && span.is_none_or(|span| span == [from.w, from.h])
    }

    /// What letting go of it asks: the place previewed, or why it cannot be made.
    fn dropped(self) -> Option<Asked> {
        let (at, span) = self.target?;
        match self.preview? {
            Ok(_) => Some(Asked::Edit(Action::Place {
                index: self.index,
                at,
                span,
            })),
            Err(why) => Some(Asked::Refuse(Some(self.index), why)),
        }
    }
}

/// A control's open popup.
#[derive(Debug)]
struct Popup {
    index: usize,
    /// The input its control drives, and how many controls the list had, when last read.
    bind: String,
    len: usize,
    at: Pos2,
    /// A field of it had focus at the end of the last frame.
    typing: bool,
}

/// What the overlay of `control` is announced as.
fn overlay_label(control: &Control) -> String {
    format!("{} ({})", control.label, control.bind)
}

/// The grid cell `pos` is over, on a grid whose top-left corner is at `origin`.
fn cell_at(origin: Pos2, pos: Pos2) -> [usize; 2] {
    let cell = ((pos - origin) / GRID_CELL).floor();
    // A negative float saturates to zero.
    [cell.x as usize, cell.y as usize]
}

/// The first grid cell of `clip` on the grid at `grid`, and the cell past its last each way.
fn in_view(grid: Rect, clip: Rect) -> ([usize; 2], [usize; 2]) {
    let shown = grid.intersect(clip);
    if !shown.is_positive() {
        return ([0, 0], [0, 0]);
    }
    let first = ((shown.min - grid.min) / GRID_CELL).floor();
    let end = ((shown.max - grid.min) / GRID_CELL).ceil();
    // A float past `usize::MAX` saturates.
    (
        [first.x as usize, first.y as usize],
        [end.x as usize, end.y as usize],
    )
}

/// What the player set `control`, as the doc lays it out now, to on the played panel.
fn played(panel: &Panel, settings: &[Setting], control: &Control) -> Option<Setting> {
    let at = (panel.controls.iter())
        .position(|played| played.cells == control.cells && played.bind == control.bind)?;
    settings.get(at).copied()
}

/// Draw the grid of `list`'s doc, whose controls are `arranged`, in edit mode: each as `panel`
/// plays it, at what `settings` holds for it, under its overlay. Returns the place a drop asked.
pub fn grid(
    ui: &mut egui::Ui,
    list: &EditList,
    arranged: &[Arranged],
    (panel, settings, low_key): (&Panel, &[Setting], u8),
    state: &mut Arranging,
) -> Option<Asked> {
    let cols = list.surface().grid_cols();
    let landed = (state.held.as_ref())
        .and_then(|held| held.preview.as_ref())
        .and_then(|preview| preview.as_ref().ok());
    let previewed = landed.map(|placement| model::arranged(&placement.doc, list.boundary()));
    let moved: Vec<usize> = (landed.iter())
        .flat_map(|placement| placement.moved.iter().map(|moved| moved.index))
        .collect();
    let shown = previewed.as_deref().unwrap_or(arranged);
    let held_index = state.held.as_ref().map(|held| held.index);

    let lowest = (shown.iter())
        .filter_map(|drawn| drawn.as_ref().ok())
        .map(|(control, _)| control.cells.bottom())
        .max()
        .unwrap_or(0);
    if lowest == 0 {
        ui.weak("This panel has no controls.");
    }
    // A row to spare below the lowest control while one is held, to drop it into.
    let rows = (lowest.saturating_add(usize::from(held_index.is_some()))).max(1);
    let size = Vec2::new(cols as f32 * GRID_CELL.x, rows as f32 * GRID_CELL.y);
    let (grid, _) = ui.allocate_exact_size(size, Sense::hover());
    let scheme = theme::scheme(ui.visuals());
    let faint = Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color);
    // `at` and `cols` have no upper bound, so only the cells in view are outlined.
    let ([first_col, first_row], [end_col, end_row]) = in_view(grid, ui.clip_rect());
    for row in first_row..end_row.min(rows) {
        for col in first_col..end_col.min(cols) {
            let cell = Cells::new([col, row], [1, 1]);
            let rect = view::cell_rect(grid.min, cell);
            ui.painter()
                .rect_stroke(rect, 2.0, faint, StrokeKind::Inside);
        }
    }

    let mut asked = None;
    let mut opened = None;
    for (index, drawn) in shown.iter().enumerate() {
        let Ok((control, _)) = drawn else { continue };
        let committed = arranged.get(index).and_then(|drawn| drawn.as_ref().ok());
        let mut setting = (committed.and_then(|(was, _)| played(panel, settings, was)))
            .unwrap_or_else(|| Setting::at_rest(control));
        let ghost = moved.contains(&index) && held_index != Some(index);
        ui.scope(|ui| {
            // Drawn as it is played, but taking no input: the overlay takes it all.
            ui.visuals_mut().disabled_alpha = if ghost { GHOST_ALPHA } else { 1.0 };
            ui.disable();
            let mut low_key = low_key;
            view::drawn_in(
                ui,
                grid.min,
                index,
                control,
                &mut setting,
                &mut low_key,
                |_| {},
            );
        });

        let rect = view::cell_rect(grid.min, control.cells);
        let overlay = ui.interact(
            rect,
            ui.id().with(("arrange", index)),
            Sense::click_and_drag(),
        );
        overlay.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, overlay_label(control))
        });
        let corner = Rect::from_min_size(rect.max - Vec2::splat(CORNER), Vec2::splat(CORNER));
        let painter = ui.painter();
        let edge = if held_index == Some(index) {
            Stroke::new(2.0, scheme.strong)
        } else if ghost {
            Stroke::new(1.0, scheme.strong.gamma_multiply(GHOST_ALPHA))
        } else {
            Stroke::new(1.0, ui.visuals().widgets.inactive.fg_stroke.color)
        };
        painter.rect_stroke(rect, 3.0, edge, StrokeKind::Inside);
        painter.line_segment([corner.left_bottom(), corner.right_top()], edge);

        if overlay.hovered() || overlay.dragged() {
            let over_corner =
                (ui.input(|i| i.pointer.hover_pos())).is_some_and(|p| corner.contains(p));
            ui.ctx().set_cursor_icon(match (&state.held, over_corner) {
                (
                    Some(Held {
                        grab: Grab::Resize, ..
                    }),
                    _,
                )
                | (None, true) => egui::CursorIcon::ResizeNwSe,
                (Some(_), _) => egui::CursorIcon::Grabbing,
                (None, false) => egui::CursorIcon::Grab,
            });
        }
        if overlay.drag_started_by(PointerButton::Primary) {
            let origin = ui
                .input(|i| i.pointer.press_origin())
                .unwrap_or(rect.center());
            let grab = if corner.contains(origin) {
                Grab::Resize
            } else {
                let [col, row] = cell_at(grid.min, origin);
                Grab::Move {
                    offset: [
                        col.saturating_sub(control.cells.col),
                        row.saturating_sub(control.cells.row),
                    ],
                }
            };
            state.held = Some(Held {
                index,
                from: control.cells,
                grab,
                target: None,
                preview: None,
            });
        }
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if let (Some(held), Some(pointer)) = (&mut state.held, pointer) {
            if held.index == index && overlay.dragged() {
                held.aim(list, cell_at(grid.min, pointer), cols);
            }
        }
        if overlay.drag_stopped() && held_index == Some(index) {
            asked = state.held.take().and_then(Held::dropped);
        }
        if overlay.secondary_clicked() && held_index.is_none() {
            opened = Some((index, pointer.unwrap_or(rect.center())));
        }
    }

    if let Some(Held {
        target: Some((at, span)),
        preview: Some(Err(why)),
        from,
        ..
    }) = &state.held
    {
        let span = span.unwrap_or([from.w, from.h]);
        let rect = view::cell_rect(grid.min, Cells::new(*at, span));
        let refused = ui.visuals().error_fg_color;
        ui.painter()
            .rect_stroke(rect, 3.0, Stroke::new(2.0, refused), StrokeKind::Inside);
        ui.painter().text(
            rect.left_bottom() + Vec2::new(0.0, 2.0),
            egui::Align2::LEFT_TOP,
            why,
            egui::TextStyle::Small.resolve(ui.style()),
            refused,
        );
    }
    if let Some((index, at)) = opened {
        let typing = state.popup.as_ref().is_some_and(|popup| popup.typing);
        if let (false, Some(cell)) = (typing, list.cells.get(index)) {
            state.popup = Some(Popup {
                index,
                bind: cell.control.bind.clone(),
                len: list.cells.len(),
                at,
                typing: false,
            });
        }
    }
    asked
}

/// Draw the open popup, if any, over everything: the content of its control of `list`, its fields
/// holding `drafts`. `refused` is why the last edit was not made, and the control it was of.
///
/// It stays open while a field has focus. A click away from it closes it only when none had focus
/// as the click came; Escape always closes it, and so does removing any control.
pub fn popup(
    ctx: &egui::Context,
    list: &EditList,
    drafts: &mut [Draft],
    state: &mut Arranging,
    refused: Option<&(Option<usize>, String)>,
) -> Option<Asked> {
    let popup = state.popup.as_mut()?;
    let (Some(cell), Some(draft)) = (list.cells.get(popup.index), drafts.get_mut(popup.index))
    else {
        state.popup = None;
        return None;
    };
    let index = popup.index;
    let refused = (refused.filter(|(row, _)| *row == Some(index))).map(|(_, why)| why.as_str());
    let shown = egui::Area::new(Id::new("control_popup"))
        .order(Order::Foreground)
        .fixed_pos(popup.at)
        .constrain(true)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style())
                .show(ui, |ui| editing::content(ui, cell, draft, index, refused))
                .inner
        });
    let (asked, typing) = shown.inner;
    let was_typing = std::mem::replace(&mut popup.typing, typing);
    let rect = shown.response.rect;
    let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    let away = ctx.input(|i| {
        i.pointer.any_pressed() && (i.pointer.press_origin()).is_some_and(|at| !rect.contains(at))
    });
    let removed = matches!(asked, Some(Asked::Edit(Action::Remove(_))));
    if escape || (away && !was_typing) || removed {
        // What was typed and not committed is dropped, not kept for the next time it opens.
        *draft = Draft::of(&cell.control);
        state.popup = None;
    }
    asked
}

#[cfg(test)]
mod tests {
    use reuben_api::surface::SurfaceControl;

    use super::*;

    fn cells(binds: &[&str]) -> Vec<Cell> {
        (binds.iter())
            .map(|bind| Cell {
                control: SurfaceControl {
                    bind: bind.to_string(),
                    ..Default::default()
                },
                resolved: Err(String::new()),
            })
            .collect()
    }

    fn open_on(index: usize, list: &[Cell]) -> Arranging {
        Arranging {
            held: None,
            popup: Some(Popup {
                index,
                bind: list[index].control.bind.clone(),
                len: list.len(),
                at: Pos2::ZERO,
                typing: true,
            }),
        }
    }

    #[test]
    fn a_popup_stays_open_only_while_its_index_holds_the_control_it_was_opened_on() {
        let list = cells(&["gain", "mode", "notes"]);
        let kept = open_on(1, &list).reread(&list);
        assert_eq!(kept.popup(), Some(1), "an edit that shifts nothing");
        let appended = open_on(1, &list).reread(&cells(&["gain", "mode", "notes", "gain"]));
        assert_eq!(appended.popup(), Some(1));

        let shifted = open_on(1, &list).reread(&cells(&["mode", "notes"]));
        assert_eq!(shifted.popup(), None, "`notes` shifted up under it");
        let same_bind =
            open_on(1, &cells(&["gain", "gain", "gain"])).reread(&cells(&["gain", "gain"]));
        assert_eq!(
            same_bind.popup(),
            None,
            "the same input, but another control"
        );
        let past_the_end = open_on(2, &list).reread(&cells(&["gain", "mode"]));
        assert_eq!(past_the_end.popup(), None);
    }

    #[test]
    fn only_the_cells_in_view_are_outlined() {
        let grid = Rect::from_min_size(Pos2::ZERO, GRID_CELL * Vec2::new(100_000.0, 1_000_000.0));
        let clip = Rect::from_min_size(
            Pos2::new(GRID_CELL.x * 2.5, GRID_CELL.y * 10.0),
            GRID_CELL * 2.0,
        );
        assert_eq!(in_view(grid, clip), ([2, 10], [5, 12]));
        let away = Rect::from_min_size(Pos2::new(-500.0, -500.0), Vec2::splat(100.0));
        assert_eq!(in_view(grid, away), ([0, 0], [0, 0]));
    }
}
