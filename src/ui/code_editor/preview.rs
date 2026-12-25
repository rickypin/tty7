//! The Markdown preview: a file's rendered view in one of the editor's groups.

use gpui::prelude::*;
use gpui::{App, Entity, ScrollHandle, Window};
use gpui_component::text::{TextView, TextViewState};
use gpui_component::v_flex;

/// From how much text on, in bytes, a preview is drawn as a list: only what is
/// near the screen is laid out, and not the whole document each time anything
/// in the window repaints.
///
/// The list goes back to its top when the text comes to have more paragraphs or
/// fewer. A file that an agent is writing to does that all the time, so one
/// that costs little to lay out is drawn whole and stays where it was.
pub(super) const LIST_FROM: usize = 32 << 10;

/// Nothing stays selected in `doc` once it is off the screen. The view outlives
/// that, and a copy takes along what is selected in any view of the window.
#[derive(IntoElement)]
pub(super) struct MarkdownPreview {
    pub(super) doc: Entity<TextViewState>,
    pub(super) scroll: ScrollHandle,
    pub(super) as_list: bool,
    /// Tells the two groups' elements apart.
    pub(super) slot: usize,
}

struct OnScreen;

impl RenderOnce for MarkdownPreview {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            doc,
            scroll,
            as_list,
            slot,
        } = self;
        let shown = doc.downgrade();
        window.use_keyed_state(("editor-md-shown", doc.entity_id()), cx, |_, cx| {
            cx.on_release(move |_, cx| {
                let _ = shown.update(cx, |doc, cx| doc.clear_selection(cx));
            })
            .detach();
            OnScreen
        });
        let view = TextView::new(&doc)
            // Read-only, but still text: a reader has to be able to pick out a
            // line and copy it.
            .selectable(true)
            .style(crate::ui::theme::markdown_style(cx));
        // Either way it takes its height from what it is in, so it needs a
        // column with a definite height to grow inside — hand it one rather
        // than dropping it straight into the overlay, or the pane sizes to its
        // content and there is nothing left to scroll.
        let column = v_flex().id(("editor-md-preview", slot)).size_full();
        if as_list {
            // `scrollable` is what makes it a list. It carries its own
            // scrollbar, the same one as every other list.
            return column.child(view.scrollable(true).px_4().py_3());
        }
        column.child(crate::ui::scrollbar::with_vertical_scrollbar(
            ("editor-md-preview-scrollbar", slot),
            gpui::div()
                .id(("editor-md-preview-page", slot))
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .px_4()
                .py_3()
                .child(view),
            &scroll,
        ))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, MouseButton, ScrollDelta, ScrollWheelEvent, point, px};
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;

    use super::super::markdown_preview_gpui_tests::open_md;
    use super::super::{BufferId, Tty7App};
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;

    struct Previewed {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        id: BufferId,
        _streams: Vec<crate::daemon::transport::Stream>,
    }

    impl Previewed {
        fn new(cx: &mut TestAppContext, text: String) -> Self {
            let (app, mut vcx, streams) = harness_with_tabs(cx, 1);
            crate::ui::i18n::set_locale("en");
            let id = open_md(&app, &mut vcx, text);
            let mut it = Self {
                app,
                vcx,
                id,
                _streams: streams,
            };
            it.draw();
            it.toggle();
            it
        }

        fn draw(&mut self) {
            self.vcx.run_until_parked();
            self.vcx.update(|window, cx| window.draw(cx).clear());
            self.vcx.run_until_parked();
        }

        /// By the shortcut: a click would take the selection with it.
        fn toggle(&mut self) {
            let app = self.app.clone();
            app.update(&mut self.vcx, |app, cx| app.toggle_document_preview(cx));
            self.draw();
        }

        fn set_text(&mut self, text: String) {
            let (app, id) = (self.app.clone(), self.id);
            app.update_in(&mut self.vcx, |app, window, cx| {
                let input = app.buffer(id).unwrap().input.clone();
                input.update(cx, |input, cx| input.set_value(text, window, cx));
            });
            self.draw();
        }

        fn doc(&self) -> Entity<TextViewState> {
            self.app.read_with(&self.vcx, |app, _| {
                app.buffer(self.id).unwrap().preview_doc.clone().unwrap()
            })
        }

        fn select_all(&mut self) {
            self.doc()
                .update(&mut self.vcx, |doc, cx| doc.select_all(cx));
            self.draw();
        }

        fn drag(&mut self) {
            let size = self.vcx.update(|window, _| window.viewport_size());
            let (from, to) = (
                point(size.width * 0.3, size.height * 0.4),
                point(size.width * 0.7, size.height * 0.6),
            );
            let (left, none) = (MouseButton::Left, Modifiers::none());
            self.vcx.simulate_mouse_down(from, left, none);
            self.vcx.simulate_mouse_move(to, left, none);
            self.vcx.simulate_mouse_up(to, left, none);
            self.draw();
        }

        /// What a copy would take.
        fn selected(&mut self) -> String {
            self.vcx.update(|window, cx| window.selected_text(cx))
        }
    }

    fn paragraphs(count: usize) -> String {
        (0..count)
            .map(|i| format!("{}\n\n", format!("line{i} ").repeat(40)))
            .collect()
    }

    /// An agent adds to the file that is being read.
    #[gpui::test]
    fn a_preview_stays_where_it_was_as_the_text_grows(cx: &mut TestAppContext) {
        let mut it = Previewed::new(cx, paragraphs(80));
        let size = it.vcx.update(|window, _| window.viewport_size());
        it.vcx.simulate_event(ScrollWheelEvent {
            position: point(size.width * 0.7, size.height * 0.5),
            delta: ScrollDelta::Pixels(point(px(0.), px(-500.))),
            ..Default::default()
        });
        it.draw();
        let at = |it: &Previewed| {
            it.app.read_with(&it.vcx, |app, _| {
                app.buffer(it.id).unwrap().preview_scroll.offset().y
            })
        };
        assert_eq!(at(&it), px(-500.));
        it.set_text(paragraphs(81));
        assert_eq!(at(&it), px(-500.));
        it.toggle();
        it.toggle();
        assert_eq!(at(&it), px(-500.), "nor does a look at the source lose it");
    }

    #[gpui::test]
    fn the_preview_has_the_text_of_the_file_and_the_rule_for_its_links(cx: &mut TestAppContext) {
        let mut it = Previewed::new(cx, "one [a](ssh://host/a)\n".into());
        let shown = |it: &mut Previewed| {
            it.select_all();
            it.selected()
        };
        assert_eq!(shown(&mut it), "one a ssh://host/a\n");
        it.set_text("two [b](ssh://host/b)\n".into());
        assert_eq!(shown(&mut it), "two b ssh://host/b\n");
        it.toggle();
        it.set_text("three [c](ssh://host/c)\n".into());
        it.toggle();
        assert_eq!(shown(&mut it), "three c ssh://host/c\n", "edited as source");
    }

    #[gpui::test]
    fn what_is_selected_stays_while_the_other_group_has_the_focus(cx: &mut TestAppContext) {
        let mut it = Previewed::new(cx, paragraphs(40));
        let app = it.app.clone();
        let focus = |it: &mut Previewed, left: bool| {
            app.update_in(&mut it.vcx, |app, window, cx| {
                assert!(app.editor_focus_group(left, window, cx))
            });
            it.draw();
        };
        app.update_in(&mut it.vcx, |app, window, cx| {
            assert!(app.editor_split(window, cx))
        });
        open_md(&app, &mut it.vcx, "# Another\n".into());
        focus(&mut it, true);
        it.select_all();
        assert!(it.selected().contains("line"));
        for left in [false, true] {
            focus(&mut it, left);
            assert!(it.selected().contains("line"), "to the left: {left}");
        }
    }

    /// What has gone off the screen still selected would go into the next copy
    /// made anywhere in the window.
    #[gpui::test]
    fn what_is_off_the_screen_is_not_copied(cx: &mut TestAppContext) {
        let selects: [(&str, fn(&mut Previewed)); 2] =
            [("all", Previewed::select_all), ("a drag", Previewed::drag)];
        let leaves: [(&str, fn(&mut Previewed)); 3] = [
            ("shown as source", Previewed::toggle),
            ("another file", |it| {
                open_md(&it.app, &mut it.vcx, "# Another\n".into());
                it.draw();
            }),
            ("the panel closed", |it| {
                let app = it.app.clone();
                app.update_in(&mut it.vcx, |app, window, cx| {
                    app.toggle_code_panel(window, cx)
                });
                it.draw();
            }),
        ];
        for length in [40, 400] {
            for (select_name, select) in &selects {
                for (leave_name, leave) in &leaves {
                    let what = format!("{length} paragraphs, {select_name}, {leave_name}");
                    let mut it = Previewed::new(cx, paragraphs(length));
                    select(&mut it);
                    assert!(it.selected().contains("line"), "{what}");
                    it.app.update(&mut it.vcx, |_, cx| cx.notify());
                    it.draw();
                    assert!(it.selected().contains("line"), "{what}: still there");
                    leave(&mut it);
                    assert_eq!(it.selected(), "", "{what}");
                }
            }
        }
    }
}
