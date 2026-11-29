//! The side area down the right of the window: one of the inspector, the pattern panel and the MIDI
//! map table at a time, chosen by the tabs in the top bar.

use eframe::egui;

use crate::canvas::Item;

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

/// Which tab the side area shows, if any, and the canvas selection it last followed.
pub struct Side {
    chosen: Option<Tab>,
    followed: Option<Item>,
}

impl Default for Side {
    fn default() -> Self {
        Side {
            chosen: Some(Tab::Inspector),
            followed: None,
        }
    }
}

impl Side {
    /// The tab to draw this frame. A chosen tab that needs an instrument shows nothing without one.
    pub fn shown(&self, session_open: bool) -> Option<Tab> {
        self.chosen.filter(|tab| tab.available(session_open))
    }

    /// Draw the tabs into `ui`, a row of the top bar. Clicking the shown tab closes the area.
    pub fn tabs(&mut self, ui: &mut egui::Ui, session_open: bool) {
        let shown = self.shown(session_open);
        for tab in Tab::ALL.into_iter().filter(|t| t.available(session_open)) {
            if ui
                .selectable_label(shown == Some(tab), tab.label())
                .clicked()
            {
                self.chosen = (shown != Some(tab)).then_some(tab);
            }
        }
    }

    /// Bring the inspector forward when the canvas selects something new. Clearing the selection
    /// leaves the area as it is, so a click on empty canvas does not take the pattern panel away.
    pub fn follow(&mut self, selection: Option<&Item>) {
        if selection == self.followed.as_ref() {
            return;
        }
        self.followed = selection.cloned();
        if selection.is_some() {
            self.chosen = Some(Tab::Inspector);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_selection_brings_the_inspector_forward_and_clearing_it_does_not() {
        let mut side = Side {
            chosen: Some(Tab::Pattern),
            followed: None,
        };
        side.follow(None);
        assert_eq!(side.shown(true), Some(Tab::Pattern));
        let node = Item::Node("osc".to_string());
        side.follow(Some(&node));
        assert_eq!(side.shown(true), Some(Tab::Inspector));
        side.chosen = Some(Tab::Pattern);
        side.follow(Some(&node));
        assert_eq!(side.shown(true), Some(Tab::Pattern), "the same selection");
        side.follow(None);
        assert_eq!(side.shown(true), Some(Tab::Pattern));
    }

    #[test]
    fn a_tab_of_the_instrument_shows_nothing_without_one() {
        let side = Side::default();
        assert_eq!(side.shown(false), None);
        assert_eq!(side.shown(true), Some(Tab::Inspector));
    }
}
