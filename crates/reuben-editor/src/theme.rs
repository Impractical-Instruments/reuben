//! The editor's look, adapted from impracticalinstruments.com: ink on paper, the site's blue wash
//! behind the canvas, yellow for what is selected, rust for what the pointer is over. Two schemes,
//! [`LIGHT`] and [`DARK`], differ in colour only. Every colour the editor draws is decided here;
//! panels read them back through `ui.visuals()`, or [`scheme`] for what `Visuals` does not carry.
//!
//! Type is two faces. Cuomotype (CC0) sets headings and section titles; its weathered glyphs
//! smear below about 14 px, so body text, numbers and the canvas are Courier Prime (OFL). Each
//! face's licence sits beside it in `assets/fonts/`.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    IconData, RichText, Stroke, Style, TextStyle, TextureFilter, TextureId, TextureOptions,
    TextureWrapMode, Theme, Vec2, Visuals,
};

use crate::canvas::PortKind;
use crate::ink;

// Impractical Instruments' own mark, the bulb without the ring text, downscaled from the 2800 px
// master `ImpracticalInstruments-Icon-v2.png`.
const ICON: &[u8] = include_bytes!("../assets/logo/icon-256.png");
/// Twice the largest size [`logo`] is drawn at, for 2x displays.
const MARK: &[u8] = include_bytes!("../assets/logo/mark-128.png");

// The site's paper grain, a seamless 512 px tile; see `assets/paper/PROVENANCE.txt`.
const PAPER: &[u8] = include_bytes!("../assets/paper/paper.png");
/// Texels per side of [`PAPER`].
const PAPER_SIZE: f32 = 512.0;

const DISPLAY: &str = "cuomotype";
const BODY: &str = "courier-prime";

/// Every colour the editor draws.
#[derive(Clone, Copy, Debug)]
pub struct Scheme {
    /// Whether egui's dark defaults sit under this scheme, and the flag [`scheme`] reads back.
    pub dark_mode: bool,
    pub ink: Color32,
    /// Also a selected node's outline and the ring on a port a dragged wire can land on.
    pub strong: Color32,
    pub weak: Color32,
    pub paper: Color32,
    /// Whether [`paint_paper`] lays the paper texture behind the panels. If so, `paper` is not
    /// painted: the texture is.
    pub paper_texture: bool,
    /// The darkest tone behind the panels: what a translucent ground is laid over, worst case.
    pub paper_darkest: Color32,
    /// A sheet laid on the paper: node boxes, menus, text fields.
    pub card: Color32,
    /// The canvas's ground.
    pub wash: Color32,
    pub stripe: Color32,
    pub button: Color32,
    pub hover: Color32,
    pub pressed: Color32,
    /// Held 3:1 against [`Self::wash`] as a 1 px rule.
    pub rule: Color32,
    pub selection: Color32,
    /// Text on [`Self::selection`], and a held key's outline. egui recolours selected text to
    /// this, so it has to read on the yellow.
    pub selected: Color32,
    /// The selection inside a text field, under [`Self::strong`]; see [`field`].
    pub field_selection: Color32,
    pub rust: Color32,
    /// Reads as text at 4.5:1 on every ground.
    pub blue: Color32,
    pub warn: Color32,
    pub error: Color32,
    /// The art's cable cream: the Signal kind, and whatever is lit.
    pub butter: Color32,
    /// The art's red strings and knobs: the Value kind, and knob caps.
    pub coral: Color32,
    pub kinds: KindColors,
    pub pattern: PatternColors,
    pub keys: KeyColors,
    /// A level meter's RMS bar; its peak bar is the same colour, fainter.
    pub meter: Color32,
    /// A level meter's clip lamp, once lit.
    pub clip: Color32,
}

/// The thin kinds' muted inks, one per [`PortKind`] other than Signal and Value, which take
/// [`Scheme::butter`] and [`Scheme::coral`]; read through [`Scheme::kind_style`].
#[derive(Clone, Copy, Debug)]
pub struct KindColors {
    pub int: Color32,
    pub enumeration: Color32,
    pub message: Color32,
    pub harmony: Color32,
    pub vocab: Color32,
    pub text: Color32,
    pub arg: Color32,
    pub unknown: Color32,
}

/// The pattern panel's highlighting: what sounds is ink, when it sounds is colour.
#[derive(Clone, Copy, Debug)]
pub struct PatternColors {
    pub ink: Color32,
    /// Rests and comments.
    pub weak: Color32,
    /// Brackets, separators and addresses.
    pub structure: Color32,
    /// Modifiers and their arguments.
    pub modifier: Color32,
    /// The underline under a span the engine refused.
    pub error: Color32,
    /// Behind the bracket the caret touches and its partner.
    pub matched: Color32,
}

/// The controls panel's keyboard.
#[derive(Clone, Copy, Debug)]
pub struct KeyColors {
    pub white: Color32,
    pub black: Color32,
    pub edge: Color32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// The logo's hard yellow, in both schemes.
const SELECTION: Color32 = rgb(0xFF, 0xF2, 0x00);

// Each scheme's colours that more than one role shares, bound once so the roles cannot drift.
mod light {
    use super::{rgb, Color32};

    pub const INK: Color32 = rgb(0x1E, 0x1C, 0x19);
    pub const STRONG: Color32 = rgb(0x00, 0x00, 0x00);
    pub const WEAK: Color32 = rgb(0x5C, 0x58, 0x50);
    pub const CARD: Color32 = rgb(0xFD, 0xFC, 0xF9);
    // The site's wash, `rgba(117, 155, 174, 0.16)`, flattened onto the paper.
    pub const WASH: Color32 = rgb(0xE3, 0xE7, 0xE5);
    pub const RUST: Color32 = rgb(0xB0, 0x44, 0x20);
    // The site's blue, darkened from `#2076a3`.
    pub const BLUE: Color32 = rgb(0x18, 0x5D, 0x85);
    pub const ERROR: Color32 = rgb(0xB0, 0x10, 0x2E);
}

// The garden art at night: ink-blue panels, the art's slate blue `#769CAF` deepened for the
// canvas, paper-white ink. Every hue keeps its light-scheme hue and only gains lightness.
mod dark {
    use super::{rgb, Color32};

    pub const PAPER: Color32 = rgb(0x14, 0x20, 0x29);
    pub const INK: Color32 = rgb(0xEE, 0xEA, 0xE0);
    pub const WEAK: Color32 = rgb(0xB0, 0xBC, 0xC4);
    pub const CARD: Color32 = rgb(0x1C, 0x2E, 0x3B);
    // `#769CAF` held to its hue and darkened until weak text and error text read on it at 4.5:1.
    pub const WASH: Color32 = rgb(0x24, 0x3A, 0x48);
    pub const RUST: Color32 = rgb(0xF0, 0x87, 0x5A);
    pub const BLUE: Color32 = rgb(0x8C, 0xC4, 0xE8);
    pub const ERROR: Color32 = rgb(0xFF, 0x8F, 0x9A);
}

pub static LIGHT: Scheme = Scheme {
    dark_mode: false,
    ink: light::INK,
    strong: light::STRONG,
    weak: light::WEAK,
    paper: rgb(0xF7, 0xF5, 0xEF),
    paper_texture: true,
    paper_darkest: rgb(0xE4, 0xE4, 0xE4),
    card: light::CARD,
    // The site's wash, `rgba(117, 155, 174, 0.16)`, laid over the paper texture; the channels are
    // premultiplied by the 41/255 alpha, which `from_rgba_unmultiplied` cannot do in a static.
    wash: Color32::from_rgba_premultiplied(19, 25, 28, 41),
    stripe: rgb(0xF0, 0xED, 0xE4),
    button: rgb(0xEE, 0xEB, 0xE2),
    hover: rgb(0xE9, 0xE4, 0xD6),
    pressed: rgb(0xDD, 0xD6, 0xC3),
    // The site's band blue, darkened until a 1 px rule holds 3:1 against `wash`.
    rule: rgb(0x56, 0x77, 0x87),
    selection: SELECTION,
    selected: light::STRONG,
    field_selection: SELECTION,
    rust: light::RUST,
    blue: light::BLUE,
    warn: rgb(0x7A, 0x50, 0x00),
    error: light::ERROR,
    butter: rgb(0xFF, 0xF1, 0xB2),
    coral: rgb(0xE0, 0x64, 0x5A),
    // Dark enough to hold 3:1 on the canvas as a resting wire, and no darker than ink would make
    // them, so lightness is spent and hue carries the gaps.
    kinds: KindColors {
        int: rgb(0x0A, 0x6C, 0x6C),
        enumeration: rgb(0x5E, 0x4E, 0x8C),
        message: rgb(0x2E, 0x5C, 0x26),
        harmony: rgb(0x8E, 0x3A, 0x66),
        vocab: rgb(0x64, 0x60, 0x08),
        text: rgb(0x6A, 0x3A, 0x26),
        arg: rgb(0x1E, 0x2C, 0x44),
        unknown: rgb(0x64, 0x60, 0x66),
    },
    pattern: PatternColors {
        ink: light::INK,
        weak: light::WEAK,
        structure: light::BLUE,
        modifier: light::RUST,
        error: light::ERROR,
        matched: light::WASH,
    },
    keys: KeyColors {
        white: light::CARD,
        black: light::INK,
        edge: light::WEAK,
    },
    meter: light::BLUE,
    clip: light::ERROR,
};

pub static DARK: Scheme = Scheme {
    dark_mode: true,
    ink: dark::INK,
    // Pure white, so a selected outline is a step above the ink it surrounds.
    strong: rgb(0xFF, 0xFF, 0xFF),
    weak: dark::WEAK,
    paper: dark::PAPER,
    paper_texture: false,
    paper_darkest: dark::PAPER,
    card: dark::CARD,
    wash: dark::WASH,
    stripe: rgb(0x1A, 0x28, 0x33),
    button: rgb(0x21, 0x34, 0x42),
    hover: rgb(0x28, 0x3F, 0x4E),
    pressed: rgb(0x2E, 0x46, 0x55),
    // Paper-white with the slate's blue in it, so a rule sits under the ink.
    rule: rgb(0xB8, 0xC8, 0xD0),
    selection: SELECTION,
    // Paper-white cannot read on the yellow; the panels' ink-blue can.
    selected: dark::PAPER,
    // The slate blue at mid depth: white text reads on it, and it stands off a field's card.
    field_selection: rgb(0x3D, 0x6A, 0x88),
    rust: dark::RUST,
    blue: dark::BLUE,
    warn: rgb(0xE8, 0xB4, 0x4C),
    error: dark::ERROR,
    butter: rgb(0xFF, 0xF1, 0xB2),
    // Coral lifted a step, so it keeps its weight against the dark canvas.
    coral: rgb(0xE8, 0x70, 0x5F),
    kinds: KindColors {
        int: rgb(0x4C, 0xC7, 0xB8),
        enumeration: rgb(0xB4, 0x9A, 0xF0),
        message: rgb(0x8C, 0xCF, 0x6A),
        harmony: rgb(0xF0, 0x8C, 0xC8),
        vocab: rgb(0xD8, 0xD0, 0x60),
        text: rgb(0xD0, 0xA2, 0x7A),
        // Two greys a lightness alone cannot hold 25 apart while `unknown` keeps 3:1 on the canvas
        // and `arg` stays 15 from the white outline, so `arg` leans warm and `unknown` cool.
        arg: rgb(0xDC, 0xD4, 0xC4),
        unknown: rgb(0x94, 0x94, 0x9C),
    },
    pattern: PatternColors {
        ink: dark::INK,
        weak: dark::WEAK,
        structure: dark::BLUE,
        modifier: dark::RUST,
        error: dark::ERROR,
        matched: dark::WASH,
    },
    // White keys stay paper-white at night; the black keys are cards.
    keys: KeyColors {
        white: rgb(0xE4, 0xE0, 0xD6),
        black: dark::CARD,
        edge: dark::PAPER,
    },
    meter: dark::BLUE,
    clip: dark::ERROR,
};

impl Scheme {
    /// What `c` paints as: a translucent ground laid over [`Self::paper_darkest`].
    pub(crate) fn flatten(&self, c: Color32) -> Color32 {
        // `Color32` is premultiplied, so `c` already carries its own alpha.
        let keep = 1.0 - f32::from(c.a()) / 255.0;
        let mix = |c: u8, base: u8| (f32::from(c) + f32::from(base) * keep).round() as u8;
        let base = self.paper_darkest;
        Color32::from_rgb(
            mix(c.r(), base.r()),
            mix(c.g(), base.g()),
            mix(c.b(), base.b()),
        )
    }

    /// The canvas's ground as it paints, worst case: what a faded wire or port is mixed toward.
    pub fn ground(&self) -> Color32 {
        self.flatten(self.wash)
    }
}

/// `c` laid over the opaque `ground` at `alpha`, as one opaque colour: how a faded wire or port is
/// painted, so the layers of an outlined wire never show through one another.
pub fn over(c: Color32, alpha: f32, ground: Color32) -> Color32 {
    let mix = |a: u8, b: u8| (f32::from(a) * alpha + f32::from(b) * (1.0 - alpha)).round() as u8;
    Color32::from_rgb(
        mix(c.r(), ground.r()),
        mix(c.g(), ground.g()),
        mix(c.b(), ground.b()),
    )
}

/// The scheme `visuals` is drawn in.
pub fn scheme(visuals: &Visuals) -> &'static Scheme {
    if visuals.dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

/// Make the editor look like this module says, on every frame from the next one.
pub fn install(ctx: &egui::Context, preference: egui::ThemePreference) {
    ctx.set_fonts(fonts());
    ctx.set_style_of(Theme::Light, style(&LIGHT));
    ctx.set_style_of(Theme::Dark, style(&DARK));
    // egui falls back to dark when the OS reports no theme; the light scheme is the familiar one.
    ctx.options_mut(|o| o.fallback_theme = Theme::Light);
    ctx.set_theme(preference);
    if let Some(paper) = decode(PAPER) {
        let image = ColorImage::from_rgba_unmultiplied(
            [paper.width as usize, paper.height as usize],
            &paper.rgba,
        );
        let options = TextureOptions {
            wrap_mode: TextureWrapMode::Repeat,
            ..TextureOptions::LINEAR
        };
        let texture = ctx.load_texture("paper", image, options);
        ctx.data_mut(|d| {
            d.insert_temp(paper_id(), texture.id());
            d.insert_temp(egui::Id::new("theme-paper-handle"), texture);
        });
    }
    if let Some(mark) = decode(MARK) {
        let image = ColorImage::from_rgba_unmultiplied(
            [mark.width as usize, mark.height as usize],
            &mark.rgba,
        );
        // Drawn well below its own size in the top bar, where without mipmaps it aliases.
        let options = TextureOptions {
            mipmap_mode: Some(TextureFilter::Linear),
            ..TextureOptions::LINEAR
        };
        let texture = ctx.load_texture("logo", image, options);
        // The handle keeps the texture alive; frames read only its id, since cloning a handle
        // takes the texture manager's lock.
        ctx.data_mut(|d| {
            d.insert_temp(logo_id(), texture.id());
            d.insert_temp(egui::Id::new("theme-logo-handle"), texture);
        });
    }
}

fn paper_id() -> egui::Id {
    egui::Id::new("theme-paper")
}

/// Tile the paper texture across the screen, behind every panel, when the active scheme has one.
/// Paints nothing on a context [`install`] has not set up.
pub fn paint_paper(ctx: &egui::Context) {
    if !scheme(&ctx.global_style().visuals).paper_texture {
        return;
    }
    let Some(texture) = ctx.data(|d| d.get_temp::<TextureId>(paper_id())) else {
        return;
    };
    let screen = ctx.content_rect();
    // One texel per point, so the grain keeps its size at any window size.
    let uv_max = egui::pos2(screen.width() / PAPER_SIZE, screen.height() / PAPER_SIZE);
    let mut mesh = egui::Mesh::with_texture(texture);
    mesh.add_rect_with_uv(
        screen,
        egui::Rect::from_min_max(egui::Pos2::ZERO, uv_max),
        Color32::WHITE,
    );
    ctx.layer_painter(egui::LayerId::background())
        .add(egui::Shape::mesh(mesh));
}

/// Run `add`, which draws a text field or a `DragValue`, in a field's own selection colours.
///
/// egui draws both a focused field's border and any text on a selection in the selection stroke.
/// In the dark scheme no one colour reads on the yellow and on a dark field, so inside a field the
/// selection is [`Scheme::field_selection`] under [`Scheme::strong`]. Every editable field the
/// editor draws goes through here, or its focus border vanishes in the dark scheme.
pub fn field<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let s = scheme(ui.visuals());
    let outside = ui.visuals().selection;
    let v = ui.visuals_mut();
    v.selection.bg_fill = s.field_selection;
    v.selection.stroke.color = s.strong;
    let drawn = add(ui);
    ui.visuals_mut().selection = outside;
    drawn
}

/// The window and taskbar icon.
pub fn icon() -> Option<IconData> {
    decode(ICON)
}

fn decode(png: &[u8]) -> Option<IconData> {
    eframe::icon_data::from_png_bytes(png).ok()
}

fn logo_id() -> egui::Id {
    egui::Id::new("theme-logo")
}

/// The logo, `size` points square. Draws nothing on a context [`install`] has not set up.
pub fn logo(ui: &mut egui::Ui, size: f32) {
    let texture = ui.ctx().data(|d| d.get_temp::<TextureId>(logo_id()));
    if let Some(texture) = texture {
        let s = scheme(ui.visuals());
        let pad = size * 0.12;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(size + 2.0 * pad), egui::Sense::hover());
        // The mark is black ink art; on a dark panel it sits on a light disc.
        if s.dark_mode {
            ui.painter()
                .circle_filled(rect.center(), rect.width() / 2.0, s.ink);
        }
        egui::Image::new((texture, Vec2::splat(size))).paint_at(ui, rect.shrink(pad));
    }
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        DISPLAY.into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/fonts/Cuomotype.otf"
        ))),
    );
    fonts.font_data.insert(
        BODY.into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/fonts/CourierPrime-Regular.ttf"
        ))),
    );
    // egui's own faces stay behind each as fallbacks, for the arrows and symbols the two
    // typewriter faces do not draw.
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, BODY.into());
    }
    let mut display = vec![DISPLAY.to_owned()];
    display.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(DISPLAY.into()), display);
    fonts
}

const SECTION_SIZE: f32 = 16.0;

/// The face a side-area tab is set in: the section-title face and size, or the button face where
/// the display family is not installed.
pub fn tab_font(ui: &egui::Ui) -> FontId {
    let font = display(SECTION_SIZE);
    if ui.fonts(|f| f.families().contains(&font.family)) {
        font
    } else {
        TextStyle::Button.resolve(ui.style())
    }
}

fn display(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(DISPLAY.into()))
}

fn style(s: &Scheme) -> Style {
    let mut style = Style {
        visuals: visuals(s),
        ..Style::default()
    };
    style.text_styles = [
        (TextStyle::Small, FontId::proportional(10.0)),
        (TextStyle::Body, FontId::proportional(13.0)),
        (TextStyle::Button, FontId::proportional(13.0)),
        (TextStyle::Monospace, FontId::monospace(13.0)),
        (TextStyle::Heading, display(22.0)),
    ]
    .into();
    style
}

pub(crate) fn visuals(s: &Scheme) -> Visuals {
    let mut v = if s.dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    v.override_text_color = None;
    v.weak_text_color = Some(s.weak);
    v.hyperlink_color = s.blue;
    v.faint_bg_color = s.stripe;
    // The canvas's ground; text fields keep a sheet of their own.
    v.extreme_bg_color = s.wash;
    v.text_edit_bg_color = Some(s.card);
    v.code_bg_color = s.stripe;
    v.warn_fg_color = s.warn;
    v.error_fg_color = s.error;
    v.window_fill = s.card;
    v.window_stroke = Stroke::new(1.0, s.rule);
    // The texture behind a textured scheme's panels shows through.
    v.panel_fill = if s.paper_texture {
        Color32::TRANSPARENT
    } else {
        s.paper
    };
    v.selection.bg_fill = s.selection;
    // The colour a selected label's text takes, and the outline of a held key. Ink rather than a
    // hue, so it never reads as a port kind.
    v.selection.stroke = Stroke::new(2.0, s.selected);
    v.text_cursor.stroke = Stroke::new(2.0, s.blue);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = s.paper;
    w.noninteractive.weak_bg_fill = s.paper;
    w.noninteractive.bg_stroke = Stroke::new(1.0, s.rule);
    w.noninteractive.fg_stroke = Stroke::new(1.0, s.ink);
    w.inactive.bg_fill = s.button;
    w.inactive.weak_bg_fill = s.button;
    w.inactive.bg_stroke = Stroke::new(1.0, s.rule);
    w.inactive.fg_stroke = Stroke::new(1.0, s.ink);
    w.hovered.bg_fill = s.hover;
    w.hovered.weak_bg_fill = s.hover;
    w.hovered.bg_stroke = Stroke::new(1.0, s.rust);
    w.hovered.fg_stroke = Stroke::new(1.5, s.strong);
    w.active.bg_fill = s.pressed;
    w.active.weak_bg_fill = s.pressed;
    w.active.bg_stroke = Stroke::new(1.0, s.rust);
    w.active.fg_stroke = Stroke::new(2.0, s.strong);
    w.open.bg_fill = s.hover;
    w.open.weak_bg_fill = s.hover;
    w.open.bg_stroke = Stroke::new(1.0, s.rule);
    w.open.fg_stroke = Stroke::new(1.0, s.strong);
    for widget in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        widget.corner_radius = CornerRadius::same(1);
    }
    v
}

/// How much of its colour a wire keeps while nothing is selected.
pub const RESTING_WIRE: f32 = 0.8;

/// How a thin kind's wire is drawn, so colour is never the only cue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    Solid,
    Dashed,
    Dotted,
    Striped,
    Double,
}

/// How a port of one kind, and the wires it sends or takes, is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KindStyle {
    /// The port's fill and the wire's colour; inside the ink outline when `outlined`.
    pub color: Color32,
    /// A multiple of the base wire width.
    pub width: f32,
    /// Drawn as a tube: `color` inside a [`Scheme::strong`] ink outline, and the outline carries
    /// its 3:1.
    pub outlined: bool,
    pub pattern: Pattern,
}

impl Scheme {
    /// A port's style, and the style of the wires it sends or takes. Width, outline and pattern
    /// are the same in every scheme; only the colour is the scheme's.
    pub fn kind_style(&self, kind: PortKind) -> KindStyle {
        let k = &self.kinds;
        // Thin kinds that share a pattern are different hue families.
        let (color, width, outlined, pattern) = match kind {
            PortKind::Signal => (self.butter, 2.6, true, Pattern::Solid),
            PortKind::Value => (self.coral, 1.6, true, Pattern::Solid),
            PortKind::Int => (k.int, 1.0, false, Pattern::Dashed),
            PortKind::Enum => (k.enumeration, 1.0, false, Pattern::Double),
            PortKind::Message => (k.message, 1.0, false, Pattern::Dotted),
            PortKind::Harmony => (k.harmony, 1.0, false, Pattern::Striped),
            PortKind::Vocab => (k.vocab, 1.0, false, Pattern::Dashed),
            PortKind::Text => (k.text, 1.0, false, Pattern::Double),
            PortKind::Arg => (k.arg, 1.0, false, Pattern::Striped),
            PortKind::Unknown => (k.unknown, 1.0, false, Pattern::Dotted),
        };
        KindStyle {
            color,
            width,
            outlined,
            pattern,
        }
    }
}

/// A panel's section title, set in capitals in the display face, as the site sets its labels.
/// On a context [`install`] has not set up, egui would panic on the unbound display family, so the
/// title falls back to the body face.
pub fn section(ui: &mut egui::Ui, title: &str) -> egui::Response {
    let font = display(SECTION_SIZE);
    let bound = ui.fonts(|f| f.families().contains(&font.family));
    let text = RichText::new(title.to_uppercase()).color(ui.visuals().strong_text_color());
    ui.label(if bound {
        text.font(font)
    } else {
        text.strong()
    })
}

/// One of a list of things to open, such as an instrument on the start screen: an inked card the
/// full width of `ui`, its label a size up from body text so a column of them reads as choices
/// rather than as text. A label too long for the width is cut short. A disabled card is faded and
/// takes no click, but still hovers, so a tooltip on it shows.
pub fn choice(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        let size = Vec2::new(ui.available_width(), 36.0);
        let sense = if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
        if ui.is_rect_visible(rect) {
            let scheme = scheme(ui.visuals());
            let painter = ui.painter();
            let pen = ink::Pen {
                detail: ink::Detail::Full,
                zoom: 1.0,
            };
            let seed = ink::seed(&[&format!("{:?}", response.id)]);
            // The card's ink strays past its rect: the hatch on the right, the wobble and heavy
            // edge on every side. Insetting it keeps all of it inside the allocation.
            let card = egui::Rect::from_min_max(
                rect.min + Vec2::splat(5.0),
                egui::pos2(rect.right() - 9.0, rect.bottom() - 5.0),
            );
            let hot = enabled && (response.hovered() || response.has_focus());
            let heavy = if hot { 2.0 } else { 1.25 };
            ink::card_at(
                painter,
                card,
                seed,
                3.0,
                scheme.card,
                Stroke::new(heavy, scheme.strong),
                pen,
            );
            if response.has_focus() {
                painter.rect_stroke(
                    rect.shrink(0.75),
                    3.0,
                    Stroke::new(1.5, scheme.strong),
                    egui::StrokeKind::Inside,
                );
            }
            let pad = 14.0;
            let mut job = egui::text::LayoutJob::simple_singleline(
                label.to_owned(),
                FontId::proportional(16.0),
                ui.visuals().strong_text_color(),
            );
            job.wrap =
                egui::text::TextWrapping::truncate_at_width(card.width() - 2.0 * (pad - 5.0));
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let at = egui::pos2(rect.left() + pad, rect.center().y - galley.size().y / 2.0);
            let underline = hot.then(|| {
                let y = at.y + galley.size().y;
                (egui::pos2(at.x, y), egui::pos2(at.x + galley.size().x, y))
            });
            let painter = ui.painter();
            painter.galley(at, galley, Color32::PLACEHOLDER);
            if let Some((from, to)) = underline {
                painter.line_segment([from, to], Stroke::new(2.0, scheme.coral));
            }
        }
        response
    })
    .inner
}

/// Whether a face of the family `text_style` resolves to has a glyph for every char of `text`. Not
/// egui's `has_glyphs`, which calls a char missing when the face holding its replacement glyph
/// (NotoEmoji) is the one that draws it.
#[cfg(test)]
pub fn draws(text_style: &egui::TextStyle, text: &str) -> bool {
    use skrifa::{FontRef, MetadataProvider};

    let fonts = fonts();
    let family = &style(&LIGHT).text_styles[text_style].family;
    let faces: Vec<_> = (fonts.families[family].iter())
        .map(|name| &fonts.font_data[name])
        .filter_map(|data| FontRef::from_index(&data.font, data.index).ok())
        .collect();
    text.chars()
        .all(|c| faces.iter().any(|face| face.charmap().map(c).is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_is_set_in_the_display_face_at_the_section_size() {
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::Light);
        let mut font = None;
        // The fonts take effect on the frame after they are set.
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput::default(), |ui| font = Some(tab_font(ui)))
                .drop_without_applying_deltas();
        }
        assert_eq!(font, Some(display(SECTION_SIZE)));
    }

    const SCHEMES: [(&str, &Scheme); 2] = [("light", &LIGHT), ("dark", &DARK)];

    const KINDS: [PortKind; 10] = [
        PortKind::Signal,
        PortKind::Value,
        PortKind::Int,
        PortKind::Enum,
        PortKind::Message,
        PortKind::Harmony,
        PortKind::Vocab,
        PortKind::Text,
        PortKind::Arg,
        PortKind::Unknown,
    ];

    fn linear(channel: u8) -> f64 {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    /// WCAG 2.x relative luminance.
    fn luminance(c: Color32) -> f64 {
        0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// CIELAB under D65, for a perceptual distance between two colours.
    fn lab(c: Color32) -> [f64; 3] {
        let (r, g, b) = (linear(c.r()), linear(c.g()), linear(c.b()));
        let x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
        let f = |t: f64| {
            if t > 0.008856 {
                t.cbrt()
            } else {
                7.787 * t + 16.0 / 116.0
            }
        };
        [
            116.0 * f(y) - 16.0,
            500.0 * (f(x) - f(y)),
            200.0 * (f(y) - f(z)),
        ]
    }

    fn delta_e(a: Color32, b: Color32) -> f64 {
        let (a, b) = (lab(a), lab(b));
        a.iter()
            .zip(b)
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f64>()
            .sqrt()
    }

    type Named = (&'static str, Color32);

    /// Every colour enabled text is drawn in, against every ground text is drawn on. Not every
    /// pair occurs on screen; checking them all means no new placement can fall below the line.
    /// Disabled widgets fade their text to `disabled_alpha`, which WCAG exempts. The selection
    /// ground is checked on its own: egui recolours any text it draws on it to the selection
    /// stroke, the one colour that has to read on the yellow.
    fn text_and_grounds(s: &Scheme, v: &Visuals) -> (Vec<Named>, Vec<Named>) {
        let w = &v.widgets;
        let text = vec![
            ("text", v.text_color()),
            ("strong", v.strong_text_color()),
            ("weak", v.weak_text_color()),
            ("warn", v.warn_fg_color),
            ("error", v.error_fg_color),
            ("hyperlink", v.hyperlink_color),
            ("button", w.inactive.fg_stroke.color),
            ("hovered", w.hovered.fg_stroke.color),
            ("pressed", w.active.fg_stroke.color),
            ("open", w.open.fg_stroke.color),
        ];
        let grounds = vec![
            ("panel", flat(s, v.panel_fill)),
            ("window / node", v.window_fill),
            ("canvas", flat(s, v.extreme_bg_color)),
            ("text field", v.text_edit_bg_color()),
            ("stripe", v.faint_bg_color),
            ("code", v.code_bg_color),
            ("label", w.noninteractive.bg_fill),
            ("button / pipe", w.inactive.bg_fill),
            ("button weak", w.inactive.weak_bg_fill),
            ("hovered", w.hovered.bg_fill),
            ("pressed", w.active.bg_fill),
            ("open", w.open.bg_fill),
        ];
        (text, grounds)
    }

    #[test]
    fn all_text_meets_wcag_aa_against_every_ground() {
        for (name, s) in SCHEMES {
            let v = visuals(s);
            let (text, grounds) = text_and_grounds(s, &v);
            let mut failures = Vec::new();
            for (fg_name, fg) in &text {
                for (bg_name, bg) in &grounds {
                    let ratio = contrast(*fg, *bg);
                    if ratio < 4.5 {
                        failures.push(format!("{fg_name} on {bg_name}: {ratio:.2}"));
                    }
                }
            }
            assert!(failures.is_empty(), "{name}: below 4.5:1: {failures:#?}");
            let selected = contrast(v.selection.stroke.color, v.selection.bg_fill);
            assert!(selected >= 4.5, "{name}: selected text: {selected:.2}");
            let in_field = contrast(s.strong, s.field_selection);
            assert!(
                in_field >= 4.5,
                "{name}: selected text in a field: {in_field:.2}"
            );
        }
    }

    /// The pattern panel's text sits in a text field; a matched bracket sits on its own ground.
    #[test]
    fn pattern_text_meets_wcag_aa_in_its_field() {
        for (name, s) in SCHEMES {
            let field = visuals(s).text_edit_bg_color();
            let p = s.pattern;
            for (role, fg, ground) in [
                ("ink", p.ink, field),
                ("weak", p.weak, field),
                ("structure", p.structure, field),
                ("modifier", p.modifier, field),
                ("matched bracket", p.structure, p.matched),
            ] {
                let ratio = contrast(fg, ground);
                assert!(ratio >= 4.5, "{name}: pattern {role}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn a_rule_holds_three_to_one_against_the_canvas() {
        for (name, s) in SCHEMES {
            let ratio = contrast(s.rule, flat(s, s.wash));
            assert!(ratio >= 3.0, "{name}: {ratio:.2}");
        }
    }

    /// `strong` as an outline: a selected node, the ring on a port a dragged wire can land on, and
    /// a focused field's border.
    #[test]
    fn the_strong_outline_stands_out_from_every_ground_it_rings() {
        for (name, s) in SCHEMES {
            let v = visuals(s);
            for (ground_name, ground) in [
                ("canvas", flat(s, v.extreme_bg_color)),
                ("node", v.window_fill),
                ("boundary box", v.widgets.inactive.bg_fill),
                ("text field", v.text_edit_bg_color()),
                ("panel", flat(s, v.panel_fill)),
            ] {
                let ratio = contrast(s.strong, ground);
                assert!(ratio >= 3.0, "{name}: on {ground_name}: {ratio:.2}");
            }
        }
    }

    /// The colours of the rect strokes a frame paints.
    fn rect_strokes(shapes: &[egui::epaint::ClippedShape]) -> Vec<Color32> {
        fn visit(shape: &egui::Shape, out: &mut Vec<Color32>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(rect.stroke.color),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| visit(s, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        shapes.iter().for_each(|c| visit(&c.shape, &mut out));
        out
    }

    #[test]
    fn a_focused_field_is_bordered_in_strong_in_the_dark() {
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::Dark);
        let mut text = String::from("cutoff");
        let mut frame = |inside_field: bool| {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut edit = |ui: &mut egui::Ui| ui.text_edit_singleline(&mut text);
                let response = if inside_field {
                    field(ui, edit)
                } else {
                    edit(ui)
                };
                response.request_focus();
            });
            let strokes = rect_strokes(&output.shapes);
            output.drop_without_applying_deltas();
            strokes
        };
        frame(true);
        assert!(frame(true).contains(&DARK.strong));
        // Unwrapped, egui borders it in the selection stroke, the dark ink of the field itself.
        let bare = frame(false);
        assert!(!bare.contains(&DARK.strong) && bare.contains(&DARK.selected));
    }

    #[test]
    fn a_field_leaves_the_selection_as_it_found_it() {
        egui::Context::default()
            .run_ui(egui::RawInput::default(), |ui| {
                let before = ui.visuals().selection;
                field(ui, |ui| ui.label("inside"));
                assert_eq!(ui.visuals().selection, before);
            })
            .drop_without_applying_deltas();
    }

    #[test]
    fn with_no_theme_from_the_system_the_editor_starts_light() {
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::System);
        let mut light = false;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            light = std::ptr::eq(scheme(ui.visuals()), &LIGHT);
        })
        .drop_without_applying_deltas();
        assert!(light);
    }

    #[test]
    fn the_dark_visuals_are_dark() {
        assert!(visuals(&DARK).dark_mode && !visuals(&LIGHT).dark_mode);
    }

    #[test]
    fn the_scheme_follows_the_active_theme() {
        for (preference, expected) in [
            (egui::ThemePreference::Dark, &DARK),
            (egui::ThemePreference::Light, &LIGHT),
        ] {
            let ctx = egui::Context::default();
            install(&ctx, preference);
            let mut followed = false;
            ctx.run_ui(egui::RawInput::default(), |ui| {
                followed = std::ptr::eq(scheme(ui.visuals()), expected);
            })
            .drop_without_applying_deltas();
            assert!(followed, "{preference:?}");
        }
    }

    #[test]
    fn the_keyboard_keys_meet_wcag_non_text_contrast() {
        for (name, s) in SCHEMES {
            let held = visuals(s).selection;
            let k = s.keys;
            assert!(contrast(k.black, k.white) >= 3.0, "{name}");
            assert!(contrast(k.edge, k.white) >= 3.0, "{name}");
            assert!(contrast(held.bg_fill, k.black) >= 3.0, "{name}");
            // A held white key is told from its neighbours by its outline.
            assert!(contrast(held.stroke.color, k.white) >= 3.0, "{name}");
        }
    }

    fn flat(s: &Scheme, c: Color32) -> Color32 {
        s.flatten(c)
    }

    /// WCAG's 3:1 for graphical objects: a port against the canvas and the node box it sits on,
    /// and a wire at rest against the canvas. An outlined kind is carried by its ink outline, so
    /// the outline is what is measured, faded toward the canvas at rest as it is painted.
    #[test]
    fn every_port_kind_stands_out_from_the_canvas_and_its_box() {
        for (scheme_name, s) in SCHEMES {
            let v = visuals(s);
            let canvas = flat(s, v.extreme_bg_color);
            for kind in KINDS {
                let style = s.kind_style(kind);
                let (c, resting) = if style.outlined {
                    (s.strong, over(s.strong, RESTING_WIRE, canvas))
                } else {
                    (style.color, over(style.color, RESTING_WIRE, canvas))
                };
                for (name, fg, ground) in [
                    ("port on canvas", c, canvas),
                    ("port on node", c, v.window_fill),
                    ("resting wire", resting, canvas),
                ] {
                    let ratio = contrast(fg, ground);
                    assert!(ratio >= 3.0, "{scheme_name}: {kind:?} {name}: {ratio:.2}");
                }
            }
        }
    }

    /// 2.3 in CIELAB is a just-noticeable difference; 25 between full colours and 20 between
    /// resting wires is a different colour at a glance on a thin line. Wires dimmed behind a
    /// selection are meant to recede, and are not held to this.
    #[test]
    fn port_kinds_are_distinguishable_from_one_another() {
        for (name, s) in SCHEMES {
            let canvas = flat(s, visuals(s).extreme_bg_color);
            for (i, a) in KINDS.iter().enumerate() {
                for b in &KINDS[i + 1..] {
                    let (ca, cb) = (s.kind_style(*a).color, s.kind_style(*b).color);
                    let d = delta_e(ca, cb);
                    assert!(d >= 25.0, "{name}: {a:?} and {b:?} are {d:.1} apart");
                    let d = delta_e(
                        over(ca, RESTING_WIRE, canvas),
                        over(cb, RESTING_WIRE, canvas),
                    );
                    assert!(
                        d >= 20.0,
                        "{name}: resting {a:?} and {b:?} wires are {d:.1} apart"
                    );
                }
            }
        }
    }

    /// A node's outline says selected, error or warning; none of them may pass for a port kind.
    #[test]
    fn status_outlines_are_not_mistaken_for_port_kinds() {
        for (scheme_name, s) in SCHEMES {
            let v = visuals(s);
            for (name, status) in [
                ("selected outline", s.strong),
                ("selected text", v.selection.stroke.color),
                ("error", v.error_fg_color),
                ("warning", v.warn_fg_color),
            ] {
                for kind in KINDS {
                    let d = delta_e(status, s.kind_style(kind).color);
                    assert!(
                        d >= 15.0,
                        "{scheme_name}: {name} and {kind:?} are {d:.1} apart"
                    );
                }
            }
        }
    }

    #[test]
    fn signal_and_value_stand_out_by_width() {
        for (name, s) in SCHEMES {
            let thin = KINDS
                .iter()
                .map(|k| s.kind_style(*k))
                .filter(|style| !style.outlined)
                .map(|style| style.width)
                .fold(0.0, f32::max);
            for kind in [PortKind::Signal, PortKind::Value] {
                let style = s.kind_style(kind);
                assert!(style.outlined, "{name}: {kind:?}");
                assert!(
                    style.width >= 1.5 * thin,
                    "{name}: {kind:?} is {} wide against {thin}",
                    style.width
                );
            }
        }
    }

    #[test]
    fn the_selected_halo_is_not_butter() {
        for (name, s) in SCHEMES {
            let d = delta_e(s.selection, s.kind_style(PortKind::Signal).color);
            assert!(d >= 15.0, "{name}: {d:.1}");
        }
    }

    /// CIELAB hue angle, and chroma, of `c`.
    fn hue(c: Color32) -> (f64, f64) {
        let [_, a, b] = lab(c);
        (b.atan2(a).to_degrees().rem_euclid(360.0), a.hypot(b))
    }

    /// Two thin kinds drawn in one pattern must be different hue families, so neither cue is
    /// carrying the other alone. A near-grey counts as a family of its own.
    #[test]
    fn no_two_thin_kinds_share_both_hue_family_and_pattern() {
        const GREY: f64 = 10.0;
        const FAMILY: f64 = 45.0;
        for (name, s) in SCHEMES {
            let thin: Vec<_> = KINDS
                .iter()
                .map(|k| (*k, s.kind_style(*k)))
                .filter(|(_, style)| !style.outlined)
                .collect();
            for (i, (a, sa)) in thin.iter().enumerate() {
                assert_ne!(sa.pattern, Pattern::Solid, "{name}: {a:?}");
                for (b, sb) in &thin[i + 1..] {
                    if sa.pattern != sb.pattern {
                        continue;
                    }
                    let ((ha, ca), (hb, cb)) = (hue(sa.color), hue(sb.color));
                    if (ca < GREY) != (cb < GREY) {
                        continue;
                    }
                    let apart = (ha - hb).abs().min(360.0 - (ha - hb).abs());
                    assert!(
                        ca >= GREY && apart >= FAMILY,
                        "{name}: {a:?} and {b:?} share {:?} and are {apart:.0} degrees apart",
                        sa.pattern
                    );
                }
            }
        }
    }

    #[test]
    fn body_text_is_courier_prime_and_headings_cuomotype() {
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::Light);
        // Fonts take effect at the start of a frame; nothing here paints.
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .drop_without_applying_deltas();
        let width = |font: FontId, c: char| ctx.fonts_mut(|f| f.glyph_width(&font, c));
        // Courier Prime is monospaced at 0.6 em; egui's proportional 'i' is far narrower.
        assert!((width(FontId::proportional(100.0), 'i') - 60.0).abs() < 0.5);
        // Cuomotype is proportional, with an 'i' of 0.34 em.
        assert!((width(display(100.0), 'i') - 34.0).abs() < 0.5);
        // The canvas sizes its boxes on the monospace advance; Courier Prime's is 0.6 em.
        assert!((width(FontId::monospace(100.0), 'W') - 60.0).abs() < 0.5);
    }

    #[test]
    fn paper_darkest_is_no_lighter_than_the_texture() {
        let paper = decode(PAPER).expect("the embedded paper is a PNG");
        assert_eq!((paper.width, paper.height), (512, 512));
        let (pixels, _) = paper.rgba.as_chunks::<4>();
        let darkest = pixels
            .iter()
            .map(|p| luminance(Color32::from_rgb(p[0], p[1], p[2])))
            .fold(f64::MAX, f64::min);
        assert!(luminance(LIGHT.paper_darkest) <= darkest);
    }

    #[test]
    fn the_light_panels_paint_the_paper() {
        for (preference, painted) in [
            (egui::ThemePreference::Light, true),
            (egui::ThemePreference::Dark, false),
        ] {
            let ctx = egui::Context::default();
            install(&ctx, preference);
            let output = ctx.run_ui(egui::RawInput::default(), |ui| paint_paper(ui.ctx()));
            let textured = (output.shapes.iter())
                .filter(|c| matches!(&c.shape, egui::Shape::Mesh(m) if m.texture_id != TextureId::default()))
                .count();
            output.drop_without_applying_deltas();
            assert_eq!(textured, usize::from(painted));
        }
    }

    #[test]
    fn the_logo_decodes_and_draws() {
        let icon = icon().expect("the embedded icon is a PNG");
        assert_eq!((icon.width, icon.height), (256, 256));
        let mark = decode(MARK).expect("the embedded mark is a PNG");
        assert_eq!((mark.width, mark.height), (128, 128));
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::Light);
        let mut drawn = None;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let before = ui.min_rect().height();
            logo(ui, 32.0);
            drawn = Some(ui.min_rect().height() - before);
        })
        .drop_without_applying_deltas();
        assert!(drawn.unwrap() >= 32.0);
    }

    #[test]
    fn the_logo_sits_on_a_disc_in_the_dark_only() {
        for (preference, expected) in [
            (egui::ThemePreference::Light, 0),
            (egui::ThemePreference::Dark, 1),
        ] {
            let ctx = egui::Context::default();
            install(&ctx, preference);
            let output = ctx.run_ui(egui::RawInput::default(), |ui| logo(ui, 32.0));
            let discs = output
                .shapes
                .iter()
                .filter(|c| matches!(c.shape, egui::Shape::Circle(_)))
                .count();
            output.drop_without_applying_deltas();
            assert_eq!(discs, expected, "{preference:?}");
        }
    }

    #[test]
    fn a_system_theme_from_the_os_picks_the_scheme() {
        let ctx = egui::Context::default();
        install(&ctx, egui::ThemePreference::System);
        for (os, expected) in [(egui::Theme::Dark, &DARK), (egui::Theme::Light, &LIGHT)] {
            let input = egui::RawInput {
                system_theme: Some(os),
                ..Default::default()
            };
            let mut followed = false;
            ctx.run_ui(input, |ui| {
                followed = std::ptr::eq(scheme(ui.visuals()), expected);
            })
            .drop_without_applying_deltas();
            assert!(followed, "{os:?}");
        }
    }

    #[test]
    fn a_choice_fills_the_width_and_stands_taller_than_a_plain_button() {
        egui::Context::default()
            .run_ui(egui::RawInput::default(), |ui| {
                let width = ui.available_width();
                let plain = ui.button("plain").rect;
                let short = choice(ui, true, "a choice").rect;
                assert_eq!(short.width(), width);
                assert!(short.height() > plain.height(), "{short:?} {plain:?}");
                let long = choice(ui, true, &"a name far too long for the width ".repeat(20)).rect;
                assert_eq!(long.width(), width, "a long label is cut short");
            })
            .drop_without_applying_deltas();
    }

    struct Frame {
        clicked: bool,
        enabled: bool,
        rect: egui::Rect,
        shapes: Vec<egui::epaint::ClippedShape>,
        tooltip: bool,
        disabled_tooltip: bool,
    }

    /// One `choice` run through a frame per entry of `frames`, each fed those events, in a fresh
    /// context under `visuals`. Returns what each frame showed.
    fn run_choice(
        visuals: Visuals,
        enabled: bool,
        label: &str,
        frames: Vec<Vec<egui::Event>>,
    ) -> Vec<Frame> {
        let ctx = egui::Context::default();
        ctx.set_visuals(visuals);
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = if enabled { 1e9 } else { 0.0 });
        let mut out = Vec::new();
        for (i, events) in frames.into_iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(300.0, 200.0),
                )),
                time: Some(i as f64 * 0.1),
                events,
                ..Default::default()
            };
            let mut frame = None;
            let mut tooltip = false;
            let mut disabled_tooltip = false;
            let output = ctx.run_ui(input, |ui| {
                let response = choice(ui, enabled, label)
                    .on_hover_ui(|ui| {
                        tooltip = true;
                        ui.label("about");
                    })
                    .on_disabled_hover_ui(|ui| {
                        disabled_tooltip = true;
                        ui.label("why not");
                    });
                frame = Some((response.clicked(), response.enabled(), response.rect));
            });
            let shapes = output.shapes.clone();
            output.drop_without_applying_deltas();
            let (clicked, enabled, rect) = frame.unwrap();
            out.push(Frame {
                clicked,
                enabled,
                rect,
                shapes,
                tooltip,
                disabled_tooltip,
            });
        }
        out
    }

    fn click_at(pos: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![
            vec![egui::Event::PointerMoved(pos)],
            vec![egui::Event::PointerMoved(pos)],
            vec![button(true)],
            vec![button(false)],
            vec![],
        ]
    }

    fn key(key: egui::Key) -> Vec<egui::Event> {
        [true, false]
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
            .to_vec()
    }

    type Both = (&'static str, fn() -> Visuals, &'static Scheme);

    const BOTH: [Both; 2] = [
        ("light", Visuals::light, &LIGHT),
        ("dark", Visuals::dark, &DARK),
    ];

    fn card_fills(frame: &Frame, scheme: &Scheme) -> Vec<Color32> {
        frame
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Path(p) if p.fill.a() > 0 => Some(p.fill),
                _ => None,
            })
            .filter(|f| {
                let (got, want) = (
                    f.to_srgba_unmultiplied(),
                    scheme.card.to_srgba_unmultiplied(),
                );
                (0..3).all(|i| got[i].abs_diff(want[i]) <= 2)
            })
            .collect()
    }

    #[test]
    fn a_disabled_choice_does_not_click() {
        for (name, visuals, _) in BOTH {
            let frames = run_choice(visuals(), false, "entry", click_at(egui::pos2(100.0, 20.0)));
            assert!(frames.iter().all(|f| !f.enabled), "{name}");
            assert!(frames.iter().all(|f| !f.clicked), "{name}");
            let frames = run_choice(visuals(), true, "entry", click_at(egui::pos2(100.0, 20.0)));
            assert!(frames.iter().any(|f| f.clicked), "{name}: enabled control");
        }
    }

    #[test]
    fn a_disabled_choice_reads_faded_and_still_shows_its_tooltip() {
        for (name, visuals, scheme) in BOTH {
            let hover = vec![vec![egui::Event::PointerMoved(egui::pos2(100.0, 20.0))]; 6];
            let on = run_choice(visuals(), true, "entry", vec![vec![]]);
            let off = run_choice(visuals(), false, "entry", hover);
            let on_fills = card_fills(&on[0], scheme);
            let off_fills = card_fills(off.last().unwrap(), scheme);
            assert!(on_fills.iter().all(|f| f.a() == 255), "{name}");
            assert!(
                !off_fills.is_empty() && off_fills.iter().all(|f| f.a() < 255),
                "{name}: disabled card not faded: {off_fills:?}"
            );
            assert!(off.iter().any(|f| f.disabled_tooltip), "{name}: no tooltip");
            assert!(
                off.iter().all(|f| !f.tooltip),
                "{name}: enabled tooltip on a disabled card"
            );
        }
    }

    #[test]
    fn a_focused_choice_is_ringed_in_strong_and_enter_activates_it() {
        for (name, visuals, scheme) in BOTH {
            let tab = key(egui::Key::Tab);
            let enter = key(egui::Key::Enter);
            let frames = run_choice(
                visuals(),
                true,
                "entry",
                vec![vec![], tab, vec![], enter, vec![]],
            );
            let ring = frames[2].shapes.iter().any(|c| {
                matches!(&c.shape, egui::Shape::Rect(r)
                    if r.stroke.color == scheme.strong && r.stroke.width >= 1.5
                        && frames[2].rect.contains_rect(r.rect))
            });
            assert!(ring, "{name}: no focus ring");
            assert!(
                frames.iter().any(|f| f.clicked),
                "{name}: Enter did not activate"
            );
        }
    }

    #[test]
    fn space_activates_a_focused_choice() {
        let frames = run_choice(
            Visuals::light(),
            true,
            "entry",
            vec![
                vec![],
                key(egui::Key::Tab),
                vec![],
                key(egui::Key::Space),
                vec![],
            ],
        );
        assert!(frames.iter().any(|f| f.clicked));
    }

    #[test]
    fn a_choices_ink_stays_inside_its_allocation_hovered_and_focused() {
        let pos = egui::pos2(100.0, 20.0);
        for (name, visuals, _) in BOTH {
            for (state, frames) in [
                ("rest", vec![vec![], vec![]]),
                ("hovered", vec![vec![egui::Event::PointerMoved(pos)]; 3]),
                ("focused", vec![vec![], key(egui::Key::Tab), vec![]]),
            ] {
                let frames = run_choice(visuals(), true, "entry", frames);
                let f = frames.last().unwrap();
                let mut inked = 0;
                for c in &f.shapes {
                    if matches!(c.shape, egui::Shape::Text(_)) {
                        continue;
                    }
                    inked += 1;
                    let b = c.shape.visual_bounding_rect();
                    assert!(
                        f.rect.contains_rect(b.expand(-0.01)),
                        "{name} {state}: {b:?} outside {:?}",
                        f.rect
                    );
                }
                assert!(inked > 0, "{name} {state}");
            }
        }
    }

    #[test]
    fn a_long_label_stays_inside_its_card() {
        let frames = run_choice(
            Visuals::light(),
            true,
            &"a name far too long for the width ".repeat(20),
            vec![vec![], vec![]],
        );
        let f = &frames[1];
        for c in &f.shapes {
            if let egui::Shape::Text(t) = &c.shape {
                assert!(
                    f.rect.contains_rect(t.visual_bounding_rect()),
                    "{:?} outside {:?}",
                    t.visual_bounding_rect(),
                    f.rect
                );
            }
        }
        assert!(f
            .shapes
            .iter()
            .any(|c| matches!(c.shape, egui::Shape::Text(_))));
    }

    #[test]
    fn a_section_title_draws_without_the_theme_installed() {
        egui::Context::default()
            .run_ui(egui::RawInput::default(), |ui| {
                section(ui, "Files");
            })
            .drop_without_applying_deltas();
    }
}
