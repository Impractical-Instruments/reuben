//! The desktop's light/dark preference on Linux, where winit reports none: the XDG Settings
//! portal's `org.freedesktop.appearance` `color-scheme`, read once and then on each change.

use eframe::egui::{self, Theme};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{OwnedValue, Value};
use zbus::MatchRule;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

/// Follow the portal from a thread of its own, re-theming `ctx` on each change. No session bus or
/// no portal leaves the light fallback in place; without a portal the thread waits on the bus for
/// one that starts later.
pub fn follow(ctx: egui::Context) {
    let spawned = std::thread::Builder::new()
        .name("system-theme".into())
        .spawn(move || {
            // Nothing to report: without a session bus there is no desktop preference to follow.
            let _ = watch(&ctx);
        });
    if let Err(e) = spawned {
        eprintln!("warning: the desktop theme will not be followed: {e}");
    }
}

fn watch(ctx: &egui::Context) -> zbus::Result<()> {
    let bus = Connection::session()?;
    // Subscribed before the first read, so a change between the two is not lost.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path(PATH)?
        .interface(SETTINGS)?
        .member("SettingChanged")?
        .arg(0, NAMESPACE)?
        .arg(1, KEY)?
        .build();
    let changes = MessageIterator::for_match_rule(rule, &bus, None)?;
    apply(ctx, read(&bus)?.as_deref().and_then(theme_of));
    for change in changes {
        // A malformed signal is skipped; only a lost connection stops the following.
        let Ok((_, _, value)) = change?.body().deserialize::<(String, String, OwnedValue)>() else {
            continue;
        };
        apply(ctx, theme_of(&value));
    }
    Ok(())
}

/// `ReadOne` where the portal has it, else the `Read` that every portal version answers. `None` is
/// no portal, or no such setting.
fn read(bus: &Connection) -> zbus::Result<Option<OwnedValue>> {
    for method in ["ReadOne", "Read"] {
        match bus.call_method(
            Some(PORTAL),
            PATH,
            Some(SETTINGS),
            method,
            &(NAMESPACE, KEY),
        ) {
            Ok(reply) => return Ok(Some(reply.body().deserialize()?)),
            Err(e @ zbus::Error::MethodError(..)) => match zbus::fdo::Error::from(e) {
                zbus::fdo::Error::UnknownMethod(_) => continue,
                _ => return Ok(None),
            },
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// The theme a `color-scheme` value asks for; `None` is "no preference" or a value this does not
/// know.
fn theme_of(scheme: &Value<'_>) -> Option<Theme> {
    match scheme {
        // `Read` wraps the setting in a second variant.
        Value::Value(inner) => theme_of(inner),
        Value::U32(1) => Some(Theme::Dark),
        Value::U32(2) => Some(Theme::Light),
        _ => None,
    }
}

/// Wear `theme` when the preference is System and winit reports nothing; `None` is light.
fn apply(ctx: &egui::Context, theme: Option<Theme>) {
    ctx.options_mut(|o| o.fallback_theme = theme.unwrap_or(Theme::Light));
    ctx.request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme;

    #[test]
    fn one_is_dark_two_is_light_and_anything_else_is_no_preference() {
        assert_eq!(theme_of(&Value::U32(1)), Some(Theme::Dark));
        assert_eq!(theme_of(&Value::U32(2)), Some(Theme::Light));
        assert_eq!(theme_of(&Value::U32(0)), None);
        assert_eq!(theme_of(&Value::U32(3)), None);
        assert_eq!(theme_of(&Value::Str("dark".into())), None);
    }

    #[test]
    fn the_deprecated_reads_double_wrapped_value_is_unwrapped() {
        let wrapped = Value::Value(Box::new(Value::U32(1)));
        assert_eq!(theme_of(&wrapped), Some(Theme::Dark));
    }

    fn dark_mode(ctx: &egui::Context) -> bool {
        let mut dark = false;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            dark = ui.visuals().dark_mode
        })
        .drop_without_applying_deltas();
        dark
    }

    #[test]
    fn a_dark_desktop_darkens_only_a_system_editor() {
        let ctx = egui::Context::default();
        theme::install(&ctx, egui::ThemePreference::System);
        apply(&ctx, Some(Theme::Dark));
        assert!(dark_mode(&ctx));
        apply(&ctx, None);
        assert!(!dark_mode(&ctx));

        let light = egui::Context::default();
        theme::install(&light, egui::ThemePreference::Light);
        apply(&light, Some(Theme::Dark));
        assert!(!dark_mode(&light));
    }

    #[test]
    fn a_theme_from_winit_outranks_the_portal() {
        let ctx = egui::Context::default();
        theme::install(&ctx, egui::ThemePreference::System);
        apply(&ctx, Some(Theme::Dark));
        let mut dark = true;
        let input = egui::RawInput {
            system_theme: Some(Theme::Light),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| dark = ui.visuals().dark_mode)
            .drop_without_applying_deltas();
        assert!(!dark);
    }
}
