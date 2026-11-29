//! The side area down the right of the window: one of the inspector, the pattern panel and the MIDI
//! map table at a time, chosen by the tabs in the top bar.

use eframe::egui;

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

    /// Draw the tabs into `ui`, a row of the top bar, and return the one clicked.
    ///
    /// The caller hands it to [`choose`](Self::choose) only after drawing the side area: a text
    /// box there that had focus commits on the frame the click takes focus from it, and a box not
    /// drawn that frame never sees it go.
    pub fn tabs(&self, ui: &mut egui::Ui, session_open: bool) -> Option<Tab> {
        let shown = self.shown(session_open);
        let mut clicked = None;
        for tab in Tab::ALL.into_iter().filter(|t| t.available(session_open)) {
            if ui
                .selectable_label(shown == Some(tab), tab.label())
                .clicked()
            {
                clicked = Some(tab);
            }
        }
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
