//! Session loop dock above the prompt: status, cadence, iteration, and next due.

use crate::features::loops::{self, Phase, Status};
use crate::prelude::*;

pub struct LoopDock(Rc<Inner>);

struct Inner {
    tui: Weak<Tui>,
    session: SessionID,
    root: View,
    label: Text,
    paints: Paints,
}

impl LoopDock {
    pub fn new(tui: &Tui, session: &SessionID) -> Self {
        let app = &tui.app;
        let theme = tui.page();
        let label = Text::new(app, "").wrap(WrapMode::None).truncate(true).grow(1.0).shrink(1.0).min_width(0);
        let body = View::new(app)
            .row()
            .width(Length::Percent(100.0))
            .padding_edge(Edge::Top, 0)
            .padding_edge(Edge::Bottom, 0)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .child(&label);
        let root = View::new(app)
            .column()
            .shrink(0.0)
            .margin_edge(Edge::Bottom, 1)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .visible(false)
            .child(&body);
        let hover = Rc::new(Cell::new(false));
        let paint_body = {
            let (body, hover) = (body.clone(), hover.clone());
            move |theme: &Theme| {
                let raised = &theme.background.raised.base;
                body.bg(if hover.get() { theme.decrease(raised, 1) } else { *raised });
            }
        };
        let paints = Paints::default();
        paints.add(&theme, {
            let (root, paint_body) = (root.clone(), paint_body.clone());
            move |theme| {
                root.border_color(theme.border.base);
                paint_body(theme);
            }
        });
        let live = tui.live_theme();
        root.on_hover(move |_, hovered| {
            hover.set(hovered);
            paint_body(&live.get());
        });
        let inner = Rc::new(Inner { tui: tui.weak(), session: session.clone(), root, label, paints });
        inner.root.mouse_pointer(MousePointer::POINTER).on_click(bind!(inner, |inner, _, _| inner.open()));
        inner.update(tui);
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self, tui: &Tui) {
        self.0.paints.restyle(&tui.page());
        self.0.update(tui);
    }

    pub fn sync(&self, tui: &Tui, changes: &Changes, blocked: bool) {
        let _ = changes;
        self.0.update(tui);
        let visible = tui.loops.record(self.0.session.as_str()).is_some_and(|record| record.status != Status::Stopped);
        self.0.root.visible(visible && !blocked);
    }
}

impl Inner {
    fn open(self: &Rc<Self>) {
        if let Some(tui) = self.tui.upgrade() {
            crate::dialogs::loops::show(&tui, self.session.clone());
        }
    }

    fn update(&self, tui: &Tui) {
        let Some(record) = tui.loops.record(self.session.as_str()) else {
            self.label.set_text("");
            return;
        };
        let theme = tui.page();
        let now = tui.loops.now();
        let cadence = record.cadence_label();
        let iteration = match record.max_iterations {
            Some(max) => format!("iteration {}/{max}", record.iteration),
            None => format!("iteration {}", record.iteration),
        };
        let (state, color) = match record.status {
            Status::Paused => (
                if record.reason.as_deref() == Some("paused after user interrupt") {
                    "paused (user interrupt)".to_owned()
                } else {
                    "paused".to_owned()
                },
                theme.text.feedback.warning.base,
            ),
            Status::Completed => ("completed".to_owned(), theme.text.feedback.success.base),
            Status::Stopped => ("stopped".to_owned(), theme.text.muted),
            Status::Active => match record.phase {
                Phase::AwaitingDelivery => ("working".to_owned(), theme.text.feedback.info.base),
                Phase::AwaitingIdle => ("waiting for turn".to_owned(), theme.text.feedback.info.base),
                Phase::Idle => {
                    let state = if record.due_now {
                        "due now".to_owned()
                    } else if let Some(due) = record.next_due_ms {
                        let left = due.saturating_sub(now);
                        if left > 0 {
                            format!("next in {}", loops::format_countdown(left))
                        } else {
                            "due now".to_owned()
                        }
                    } else if matches!(record.cadence, loops::Cadence::Time { .. }) {
                        "scheduled".to_owned()
                    } else {
                        "waiting".to_owned()
                    };
                    (state, theme.text.feedback.info.base)
                }
            },
        };
        let mut spans = vec![
            Span::styled("↻ loop", Style::new().fg(theme.text.base)),
            Span::styled(format!(" · {cadence} · {iteration} · "), Style::new().fg(theme.text.muted)),
            Span::styled(state, Style::new().fg(color)),
        ];
        if let Some(error) = &record.last_error
            && record.status != Status::Completed
        {
            let short: String = error.chars().take(48).collect();
            let short = if error.chars().count() > 48 { format!("{short}…") } else { short };
            spans.push(Span::styled(format!(" · {short}"), Style::new().fg(theme.text.feedback.error.base)));
        }
        self.label.set_text(spans);
    }
}
