//! The side area down the right of the window: one of the inspector, the pattern panel and the MIDI
//! map table at a time, chosen by the tabs that head it. Closed, it is a strip of the tabs alone.

use eframe::egui;

use crate::theme;

/// What the side area can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Inspector,
    Pattern,
    MidiMap,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Inspector, Tab::Pattern, Tab::MidiMap];

    fn label(self) -> &'static str {
        match self {
            Tab::Inspector => "Inspector",
            Tab::Pattern => "Pattern",
            Tab::MidiMap => "MIDI map",
        }
    }

    /// The inspector and the MIDI map are of the open instrument; the pattern file is no part of
    /// any document, so its panel is there with or without one.
    fn available(self, session_open: bool) -> bool {
        session_open || self == Tab::Pattern
    }
}

/// Which tab the side area shows, if any.
pub struct Side {
    chosen: Option<Tab>,
}

impl Default for Side {
    fn default() -> Self {
        Side {
            chosen: Some(Tab::Inspector),
        }
    }
}

impl Side {
    /// The tab to draw this frame. A chosen tab that needs an instrument shows nothing without one.
    pub fn shown(&self, session_open: bool) -> Option<Tab> {
        self.chosen.filter(|tab| tab.available(session_open))
    }

    /// Draw the tabs into `ui`, the head of the open side area, and return the one clicked.
    ///
    /// The caller hands it to [`choose`](Self::choose) only after drawing the side area: a text
    /// box there that had focus commits on the frame the click takes focus from it, and a box not
    /// drawn that frame never sees it go.
    pub fn tabs(&self, ui: &mut egui::Ui, session_open: bool) -> Option<Tab> {
        let shown = self.shown(session_open);
        let mut clicked = None;
        ui.horizontal(|ui| {
            for tab in Tab::ALL.into_iter().filter(|t| t.available(session_open)) {
                let font = theme::tab_font(ui);
                // Only a selected button pads its label, so every tab claims that height up front
                // or the row grows by a pixel or two on the tab chosen.
                let height =
                    ui.fonts_mut(|f| f.row_height(&font)) + 2.0 * ui.spacing().button_padding.y;
                let label = egui::RichText::new(tab.label()).font(font);
                let button = egui::Button::selectable(shown == Some(tab), label)
                    .min_size(egui::vec2(0.0, height));
                if ui.add(button).clicked() {
                    clicked = Some(tab);
                }
            }
        });
        clicked
    }

    /// Draw the closed side area: a narrow strip of the tabs, each laid sideways, and return the one
    /// clicked. Same hand-off as [`tabs`](Self::tabs).
    pub fn strip(&self, ui: &mut egui::Ui, session_open: bool) -> Option<Tab> {
        let mut clicked = None;
        let font = theme::tab_font(ui);
        let width = ui.fonts_mut(|f| f.row_height(&font))
            + ui.spacing().button_padding.y * 2.0
            + egui::Frame::side_top_panel(ui.style())
                .total_margin()
                .sum()
                .x;
        // Its own id: the open area's panel remembers its width.
        egui::Panel::right("side_strip")
            .resizable(false)
            .exact_size(width)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    for tab in Tab::ALL.into_iter().filter(|t| t.available(session_open)) {
                        if sideways_tab(ui, tab.label()) {
                            clicked = Some(tab);
                        }
                    }
                });
            });
        clicked
    }

    /// Show `tab`, or close the area when `tab` is the one shown.
    pub fn choose(&mut self, tab: Tab, session_open: bool) {
        self.chosen = (self.shown(session_open) != Some(tab)).then_some(tab);
    }

    /// Bring the inspector forward, as a box picked by hand on the canvas does.
    pub fn inspect(&mut self) {
        self.chosen = Some(Tab::Inspector);
    }
}

/// A button whose label reads upward, so a column of them stays narrow. True when clicked.
fn sideways_tab(ui: &mut egui::Ui, label: &str) -> bool {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme::tab_font(ui),
        egui::Color32::PLACEHOLDER,
    );
    let pad = ui.spacing().button_padding;
    let size = egui::vec2(galley.size().y + 2.0 * pad.y, galley.size().x + 2.0 * pad.x);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let visuals = ui.style().interact(&response);
    ui.painter().rect(
        rect,
        visuals.corner_radius,
        visuals.weak_bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    // The rotation turns the galley about its top-left corner, so it starts at the bottom left.
    let origin = egui::pos2(rect.left() + pad.y, rect.bottom() - pad.x);
    ui.painter().add(
        egui::epaint::TextShape::new(origin, galley, visuals.text_color())
            .with_angle(-std::f32::consts::FRAC_PI_2),
    );
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pick_brings_the_inspector_forward() {
        let mut side = Side {
            chosen: Some(Tab::Pattern),
        };
        side.inspect();
        assert_eq!(side.shown(true), Some(Tab::Inspector));
        side.chosen = None;
        side.inspect();
        assert_eq!(
            side.shown(true),
            Some(Tab::Inspector),
            "a closed area opens"
        );
    }

    #[test]
    fn choosing_the_shown_tab_closes_the_area() {
        let mut side = Side::default();
        side.choose(Tab::Pattern, true);
        assert_eq!(side.shown(true), Some(Tab::Pattern));
        side.choose(Tab::Pattern, true);
        assert_eq!(side.shown(true), None);
        side.choose(Tab::MidiMap, true);
        assert_eq!(side.shown(true), Some(Tab::MidiMap));
    }

    #[test]
    fn a_tab_of_the_instrument_shows_nothing_without_one() {
        let mut side = Side::default();
        assert_eq!(side.shown(false), None);
        assert_eq!(side.shown(true), Some(Tab::Inspector));
        // The inspector is chosen but not shown, so Pattern opens rather than closing anything.
        side.choose(Tab::Pattern, false);
        assert_eq!(side.shown(false), Some(Tab::Pattern));
    }
}
