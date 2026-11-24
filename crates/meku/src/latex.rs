//! Native formula rendering and the optional formula maker. No document or
//! global theme changes: each formula is an independently cached SVG image.
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::MekuShell;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Enter as InputEnter, InputEvent, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme, Disableable, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::*;

const CAPACITY: usize = 64;
const MAX_SOURCE: usize = 4096;
const CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Hash, PartialEq, Eq)]
struct Key {
    source: String,
    display: bool,
    color: u32,
}
#[derive(Clone)]
pub(crate) struct FormulaImage {
    pub image: Arc<Image>,
    pub width: f32,
    pub height: f32,
    bytes: usize,
}
#[derive(Clone)]
pub(crate) enum Prepared {
    Pending,
    Ready(FormulaImage),
    Error(String),
}
#[derive(Default)]
pub(crate) struct Cache {
    entries: HashMap<Key, Prepared>,
    recent: VecDeque<Key>,
    active: usize,
    bytes: usize,
    evicted: Vec<Arc<Image>>,
}

impl Cache {
    pub(crate) fn request(
        &mut self,
        source: &str,
        display: bool,
        color: Hsla,
        cx: &mut Context<Self>,
    ) -> Prepared {
        if source.len() > MAX_SOURCE {
            return Prepared::Error("Formula is too long (maximum 4096 bytes)".into());
        }
        let key = Key {
            source: source.trim().to_string(),
            display,
            color: u32::from(Rgba::from(color)),
        };
        if let Some(value) = self.entries.get(&key) {
            let value = value.clone();
            self.recent.retain(|k| k != &key);
            self.recent.push_back(key);
            return value;
        }
        // Only visible formulas request work; two workers and a bounded LRU
        // prevent a large note from creating an unbounded rendering queue.
        if self.active >= 2 {
            return Prepared::Pending;
        }
        self.trim(1);
        self.active += 1;
        self.entries.insert(key.clone(), Prepared::Pending);
        self.recent.push_back(key.clone());
        let work = cx.background_executor().spawn(async move {
            let result = render_formula(&key.source, key.display, key.color);
            (key, result)
        });
        cx.spawn(async move |this, cx| {
            let (key, result) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.active -= 1;
                if let Ok(image) = &result {
                    this.bytes += image.bytes;
                }
                this.entries.insert(
                    key,
                    match result {
                        Ok(image) => Prepared::Ready(image),
                        Err(error) => Prepared::Error(error),
                    },
                );
                this.trim(0);
                cx.notify();
            });
        })
        .detach();
        Prepared::Pending
    }

    fn trim(&mut self, incoming: usize) {
        while self.entries.len() + incoming > CAPACITY || self.bytes > CACHE_BYTES {
            let Some(old) = self.recent.pop_front() else {
                break;
            };
            if matches!(self.entries.get(&old), Some(Prepared::Pending)) {
                self.recent.push_back(old);
                continue;
            }
            if let Some(Prepared::Ready(image)) = self.entries.remove(&old) {
                self.bytes -= image.bytes;
                self.evicted.push(image.image);
            }
        }
    }

    pub(crate) fn evict_images(&mut self, window: &mut Window, cx: &mut App) {
        for image in std::mem::take(&mut self.evicted) {
            if let Some(decoded) = image.clone().get_render_image(window, cx) {
                cx.drop_image(decoded, Some(window));
            }
            image.remove_asset(cx);
        }
    }
}

fn render_formula(source: &str, display: bool, color: u32) -> Result<FormulaImage, String> {
    if source.trim().is_empty() {
        return Err("Write a formula to see its preview".into());
    }
    if source.len() > MAX_SOURCE {
        return Err("Formula is too long".into());
    }
    static FONT: OnceLock<Result<latex_rust::MathFont, String>> = OnceLock::new();
    let font = FONT
        .get_or_init(|| latex_rust::MathFont::stix_two_math().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(Clone::clone)?;
    let options = latex_rust::SvgOptions {
        font_size_pt: latex_rust::Dim::from_i64(16),
        display,
        color: latex_rust::Color::rgb((color >> 24) as u8, (color >> 16) as u8, (color >> 8) as u8),
    };
    let svg = latex_rust::latex_to_svg(source, font, &options).map_err(|e| e.to_string())?;
    let dims = svg
        .split("viewBox=\"0 0 ")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("Missing formula size")?;
    let mut dims = dims.split_whitespace();
    let width: f32 = dims
        .next()
        .ok_or("Missing width")?
        .parse()
        .map_err(|_| "Invalid width")?;
    let height: f32 = dims
        .next()
        .ok_or("Missing height")?
        .parse()
        .map_err(|_| "Invalid height")?;
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.
        || height <= 0.
        || width > 4096.
        || height > 2048.
        || width * height > 131_072.
        || svg.len() > 262_144
    {
        return Err("Formula is too large to preview".into());
    }
    Ok(FormulaImage {
        // Include the SVG plus a conservative estimate of decoded pixels.
        bytes: svg.len() + (width * height * 8.) as usize,
        image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
        width,
        height,
    })
}

pub(crate) fn picture(image: &FormulaImage, font: Pixels, available: Pixels) -> AnyElement {
    let scale = (f32::from(font) / 16.).min(f32::from(available).max(1.) / image.width);
    img(image.image.clone())
        .w(px(image.width * scale))
        .h(px(image.height * scale))
        .object_fit(ObjectFit::Contain)
        .into_any_element()
}

pub(crate) struct Maker {
    rel: PathBuf,
    version: u64,
    target: Range<usize>,
    pub input: Entity<TextareaState>,
    display: bool,
    _subscription: Subscription,
}

pub(crate) const TEMPLATES: &[(&str, &str)] = &[
    ("Fraction", r"\frac{a}{b}"),
    ("Power", "x^{2}"),
    ("Root", r"\sqrt{x}"),
    ("Sum", r"\sum_{i=1}^{n} i"),
    ("Integral", r"\int_{a}^{b} f(x)\,dx"),
    ("Matrix", r"\begin{pmatrix}a & b \\ c & d\end{pmatrix}"),
    ("Greek", r"\alpha + \beta = \gamma"),
    ("Quadratic", r"x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}"),
];

impl MekuShell {
    pub(crate) fn ensure_latex_maker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((rel, target)) = self.latex_request.take() else {
            return;
        };
        let Some(buffer) = self.buffers.get(&rel) else {
            return;
        };
        let version = buffer.read(cx).version;
        let text = buffer.read(cx).text_string();
        let Some(selected) = text.get(target.clone()) else {
            self.notice = Some("The note changed. Reopen the formula maker and try again.".into());
            cx.notify();
            return;
        };
        let existing = meku_markdown::math::formulas(selected)
            .into_iter()
            .find(|m| m.source == (0..selected.len()));
        let display = existing.as_ref().is_none_or(|m| m.display);
        let seed = existing.map_or(selected, |m| &selected[m.body]);
        // Slash commands are insertion requests rather than formula content.
        let seed = if seed.starts_with('/') { "" } else { seed };
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(r"e.g. \frac{a}{b} + \sqrt{x}")
                .auto_grow(3, 6)
        });
        input.update(cx, |input, cx| input.set_value(seed, window, cx));
        let subscription = cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify());
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.latex_maker = Some(Maker {
            rel,
            version,
            target,
            input,
            display,
            _subscription: subscription,
        });
    }

    pub(crate) fn close_latex_maker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.latex_maker.take().is_none() {
            return false;
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
        true
    }

    fn on_latex_enter(&mut self, action: &InputEnter, window: &mut Window, cx: &mut Context<Self>) {
        if action.secondary {
            cx.stop_propagation();
            self.insert_latex(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn insert_latex(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(maker) = &self.latex_maker else {
            return;
        };
        let Some(buffer) = self.buffers.get(&maker.rel).cloned() else {
            return;
        };
        if buffer.read(cx).version != maker.version {
            self.notice = Some("The note changed. Close the formula maker and try again.".into());
            cx.notify();
            return;
        }
        let source = maker.input.read(cx).value();
        let source = source.trim();
        if source.is_empty() || source.len() > MAX_SOURCE {
            return;
        }
        let prepared = self.latex_cache.update(cx, |cache, cx| {
            cache.request(source, maker.display, cx.theme().foreground, cx)
        });
        if !matches!(prepared, Prepared::Ready(_)) {
            return;
        }
        let rel = maker.rel.clone();
        let text = buffer.read(cx).text_string();
        let snippet = snippet(&text, maker.target.clone(), source, maker.display);
        buffer.update(cx, |b, _| {
            b.insert_snippet(maker.target.clone(), &snippet, 0)
        });
        self.doc_note_edit(&rel);
        self.slash = None;
        self.slash_dismissed = None;
        self.close_latex_maker(window, cx);
        self.touch_caret();
    }

    pub(crate) fn render_latex_maker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.ensure_latex_maker(window, cx);
        let maker = self.latex_maker.as_ref()?;
        let input = maker.input.clone();
        let display = maker.display;
        let source = input.read(cx).value();
        let stale = self
            .buffers
            .get(&maker.rel)
            .is_none_or(|b| b.read(cx).version != maker.version);
        let prepared = if stale {
            Prepared::Error("The note changed while this dialog was open. Cancel and reopen the maker to use the current note.".into())
        } else {
            self.latex_cache.update(cx, |cache, cx| {
                cache.request(&source, display, cx.theme().foreground, cx)
            })
        };
        let valid = matches!(prepared, Prepared::Ready(_));
        let preview = match prepared {
            Prepared::Ready(image) => div()
                .child(picture(
                    &image,
                    px(24.),
                    (window.viewport_size().width - px(112.)).min(px(480.)),
                ))
                .into_any_element(),
            Prepared::Pending => div()
                .text_color(cx.theme().muted_foreground)
                .child("Preparing preview…")
                .into_any_element(),
            Prepared::Error(error) => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(error)
                .into_any_element(),
        };
        let shell = cx.entity();
        let mut templates = h_flex().flex_wrap().gap_1();
        for (i, &(label, formula)) in TEMPLATES.iter().enumerate() {
            let input = input.clone();
            let shell = shell.clone();
            templates = templates.child(
                Button::new(("latex-template", i))
                    .label(label)
                    .small()
                    .on_click(move |_, window, cx| {
                        input.update(cx, |input, cx| input.insert(formula, window, cx));
                        window.focus(&input.read(cx).focus_handle(cx), cx);
                        shell.update(cx, |_, cx| cx.notify());
                    }),
            );
        }
        let mut modes = h_flex().gap_2();
        for (label, block) in [("Block equation", true), ("Inline", false)] {
            let shell = shell.clone();
            modes = modes.child(
                Button::new(if block { "latex-block" } else { "latex-inline" })
                    .label(label)
                    .selected(display == block)
                    .on_click(move |_, _, cx| {
                        shell.update(cx, |shell, cx| {
                            if let Some(m) = &mut shell.latex_maker {
                                m.display = block;
                            }
                            cx.notify();
                        });
                    }),
            );
        }
        let cancel = shell.clone();
        let insert = shell.clone();
        let controls = h_flex()
            .gap_2()
            .justify_end()
            .child(
                Button::new("latex-cancel")
                    .label("Cancel")
                    .ghost()
                    .on_click(move |_, window, cx| {
                        cancel.update(cx, |s, cx| {
                            s.close_latex_maker(window, cx);
                        });
                    }),
            )
            .child(
                Button::new("latex-insert")
                    .label("Insert equation")
                    .primary()
                    .disabled(!valid)
                    .on_click(move |_, window, cx| {
                        insert.update(cx, |s, cx| s.insert_latex(window, cx));
                    }),
            );
        let card = v_flex()
            .id("latex-maker")
            .test_support()
            .capture_action(cx.listener(Self::on_latex_enter))
            .w(px(560.))
            .max_w(window.viewport_size().width - px(32.))
            .max_h(window.viewport_size().height - px(32.))
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(div().font_weight(FontWeight::SEMIBOLD).child("LaTeX maker"))
            .child(div().text_sm().text_color(cx.theme().muted_foreground)
                .child("Build a formula with templates, or write LaTeX below. No dollar signs needed."))
            .child(modes)
            .child(templates)
            .child(div().id("latex-source").test_support().child(Textarea::new(&input)))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Preview"))
            .child(div().id("latex-preview").test_support().min_h(px(80.)).p_3()
                .flex().items_center().justify_center().overflow_hidden().rounded_md()
                .bg(cx.theme().muted).child(preview))
            .child(div().text_xs().text_color(cx.theme().muted_foreground)
                .child("Ctrl/Cmd+Enter to insert · Esc to cancel. You can also type $…$ or $$…$$ directly in a note."))
            .child(controls);
        Some(
            div()
                .id("latex-maker-overlay")
                .test_support()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().absolute().inset_0().bg(crate::theme::scrim(cx)))
                .child(card)
                .into_any_element(),
        )
    }
}

pub(crate) fn snippet(text: &str, target: Range<usize>, source: &str, display: bool) -> String {
    if !display {
        let space = if text.get(target.clone()).is_some_and(|s| s.starts_with('$'))
            || text[target.end..].starts_with(char::is_whitespace)
        {
            ""
        } else {
            " "
        };
        return format!("${source}${space}");
    }
    let prefix = if target.start > 0 && !text[..target.start].ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let suffix = if text[target.end..].starts_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{prefix}$$\n{source}\n$${suffix}")
}

#[cfg(test)]
mod tests {
    use super::{TEMPLATES, render_formula, snippet};
    #[test]
    fn templates_render_to_self_contained_svg() {
        for &(label, source) in TEMPLATES {
            let image =
                render_formula(source, true, 0x123456ff).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert!(image.width > 0. && image.height > 0.);
        }
        assert!(render_formula(r"\notarealcommand{", true, 0).is_err());
        assert!(render_formula(&"x".repeat(4097), true, 0).is_err());
    }
    #[test]
    fn insertion_keeps_neighbouring_text_outside_math() {
        assert_eq!(
            snippet("before /latex after", 7..13, "x", true),
            "\n$$\nx\n$$\n"
        );
        assert_eq!(snippet("/latex\nnext", 0..6, "x", true), "$$\nx\n$$");
        assert_eq!(snippet("/latex", 0..6, "x", false), "$x$ ");
    }
    #[test]
    fn cache_reclaims_formula_images_by_count_and_bytes() {
        use super::{CACHE_BYTES, CAPACITY, Cache, Key, Prepared};
        let image = render_formula("x", true, 0x123456ff).unwrap();
        let mut cache = Cache::default();
        for n in 0..100 {
            let key = Key {
                source: n.to_string(),
                display: true,
                color: 0,
            };
            let mut value = image.clone();
            value.bytes = CACHE_BYTES / 8;
            cache.bytes += value.bytes;
            cache.entries.insert(key.clone(), Prepared::Ready(value));
            cache.recent.push_back(key);
            cache.trim(0);
            assert!(cache.entries.len() <= CAPACITY);
            assert!(cache.bytes <= CACHE_BYTES);
        }
        assert_eq!(cache.entries.len(), 8);
        assert_eq!(cache.evicted.len(), 92);
    }
}
