//! One small question in the window's own dialog: a few text fields, and what is done with their texts.

use std::rc::Rc;

use gpui::*;
use rf_ui::dialog::{Colors, Dialog, Form};
use rf_ui::input::{Input, InputState};
use rf_ui::scrollbar::ScrollbarMode;
use rf_ui::tokens::{radius, space, typography as ty};
use rf_ui::v_flex;

use crate::downloads::Downloads;
use crate::look::Palette;

/// What stands below the fields. It keeps its own state (a cell) and asks the window to draw again after a click.
pub type Extra = Rc<dyn Fn(Palette) -> Div>;
type Done = Rc<dyn Fn(Vec<String>, &mut App) -> std::result::Result<(), &'static str>>;

pub struct Field {
    pub label: &'static str,
    pub text: String,
    pub secret: bool,
}

impl Field {
    pub fn new(label: &'static str, text: impl Into<String>) -> Self {
        Self { label, text: text.into(), secret: false }
    }
}

pub struct Question {
    pub title: &'static str,
    pub ok: &'static str,
    pub hint: &'static str,
    pub fields: Vec<Field>,
    pub extra: Option<Extra>,
}

struct Ask {
    hint: &'static str,
    fields: Vec<(&'static str, Entity<InputState>)>,
    extra: Option<Extra>,
    palette: Palette,
    done: Done,
}

impl Focusable for Ask {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.fields[0].1.focus_handle(cx) }
}

impl Form for Ask {
    fn field_row(&self, window: &Window, cx: &App) -> Option<usize> {
        self.fields.iter().position(|(_, f)| f.focus_handle(cx).is_focused(window)).map(|i| i + 1)
    }

    fn body(&self, window: &Window, cx: &mut Context<Dialog<Self>>) -> (Div, Colors) {
        let p = self.palette;
        let mut body = v_flex().gap(space::SM)
            .child(ty::CAPTION.apply(div()).flex_none().text_color(p.secondary).child(self.hint));
        for (label, input) in &self.fields {
            let focused = input.focus_handle(cx).is_focused(window);
            body = body.child(v_flex().flex_none().gap(space::XXS)
                .child(ty::CAPTION.apply(div()).child(*label))
                .child(Input::new(input, |_, _, _, _| {}).appearance(false)
                    .rounded(radius::SMALL).bg(p.content).h(rems(2.)).border(px(2.))
                    .border_color(if focused { p.accent } else { p.border })));
        }
        (body.children(self.extra.as_ref().map(|e| e(p).flex_none())), Colors {
            card: p.card, text: p.text, border: p.border, danger: p.danger,
            normal: [p.card, p.card.blend(p.hover), p.card.blend(p.pressed)],
            accent: [p.accent, p.accent.opacity(0.9), p.accent.opacity(0.8)], accent_text: p.accent_text,
        })
    }

    fn submit(&self, cx: &mut App) -> std::result::Result<(), &'static str> {
        let texts = self.fields.iter().map(|(_, f)| f.read(cx).value().trim().to_owned()).collect();
        (self.done)(texts, cx)
    }
}

impl Downloads {
    pub fn ask(&mut self, question: Question, window: &mut Window, cx: &mut Context<Self>,
        done: impl Fn(&mut Self, Vec<String>, &mut Context<Self>) -> std::result::Result<(), &'static str> + 'static) {
        if self.busy || self.dialog.is_some() { return; }
        if self.more.take().is_some() { self.focus.focus(window, cx); }
        let Question { title, ok, hint, fields, extra } = question;
        let fields: Vec<_> = fields.into_iter().map(|f| (f.label, cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(f.label).masked(f.secret);
            input.set_context_menu_enabled(false);
            input.set_value(f.text, window, cx);
            input.select_all(window, cx);
            input
        }))).collect();
        let owner = cx.weak_entity();
        let to = owner.clone();
        let form = Ask { hint, fields, extra, palette: self.look.palette, done: Rc::new(move |texts, cx|
            to.update(cx, |v, cx| done(v, texts, cx)).unwrap_or(Err("The window closed."))) };
        self.dialog = Some(Dialog::open(form, title, "Cancel", ok, ScrollbarMode::Hover, window, cx, move |cx| {
            let _ = owner.update(cx, |v, cx| { v.dialog = None; cx.notify(); });
        }));
        cx.notify();
    }
}
