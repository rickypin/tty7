use gpui::{AnyElement, ElementId, Pixels, Point, ScrollHandle, Size, div, prelude::*, px};
use gpui_component::scroll::{Scrollbar, ScrollbarHandle};
use gpui_component::v_flex;

/// Overlays the shared vertical scrollbar on a scroll area.
///
/// The returned element takes its height from `flex_1`, so it wants a flex
/// column with a height of its own to grow inside — give it one rather than
/// dropping it straight into whatever is around it. Without that the wrapper
/// sizes to its content, the `size_full` scroll area inside grows with it, and
/// the pane stops scrolling because nothing overflows any more.
pub(crate) fn with_vertical_scrollbar<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    scroll_area: impl IntoElement,
    handle: &H,
) -> AnyElement {
    with_inset_vertical_scrollbar(id, scroll_area, handle, px(0.))
}

/// The same bar, held `inset_y` clear of the top and bottom of the area.
///
/// Every list inside a bordered panel wants the bar to run the full height —
/// the border is already the edge. A scroll area that *is* the window has no
/// such edge, and a bar that runs to the last pixel lands on the rounded
/// corner and reads as if it had been clipped.
///
/// The bar shows itself when the content is longer than the bar, so it is told
/// of a content shorter by the same inset. Else it showed on an area that has
/// nothing to scroll, and its thumb did not reach the end of one that has.
pub(crate) fn with_inset_vertical_scrollbar<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    scroll_area: impl IntoElement,
    handle: &H,
    inset_y: Pixels,
) -> AnyElement {
    v_flex()
        .relative()
        .flex_1()
        .min_h_0()
        // Stretching would size this the same, but not *definitely*: a `w_full`
        // inside the scroll area would then have no width to be a percentage
        // of, and would fall back to its content. That is how the settings
        // reading column lost its 640px cap on the Chinese page — one wide row
        // measured wider, and every row followed it.
        .w_full()
        .child(scroll_area)
        .child(
            div()
                .absolute()
                .top(inset_y)
                .left_0()
                .right_0()
                .bottom(inset_y)
                // No `scrollbar_show` override: it falls back to
                // `cx.theme().scrollbar_show`, which `apply_theme` pins to
                // `Scrolling` for every list in the app. Overriding it here
                // would be one list disagreeing with the rest.
                .child(
                    Scrollbar::vertical(&Inset {
                        handle: handle.clone(),
                        by: inset_y * 2.,
                    })
                    .id(id),
                ),
        )
        .into_any_element()
}

/// A scroll handle for a bar that is `by` shorter than the scroll area. The
/// bar asks for the size as it is laid out, when the area has just been.
#[derive(Clone)]
struct Inset<H> {
    handle: H,
    by: Pixels,
}

impl<H: ScrollbarHandle> ScrollbarHandle for Inset<H> {
    fn offset(&self) -> Point<Pixels> {
        self.handle.offset()
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.handle.set_offset(offset)
    }

    fn content_size(&self) -> Size<Pixels> {
        let mut size = self.handle.content_size();
        size.height -= self.by;
        size
    }

    fn start_drag(&self) {
        self.handle.start_drag()
    }

    fn end_drag(&self) {
        self.handle.end_drag()
    }
}

/// The same bar, for a scroll area that already carries its own height —
/// a `max_h` box, say.
///
/// `with_vertical_scrollbar` grows into a flex parent, which is wrong for a box
/// that is already the size it wants to be: taking `flex_1` there would either
/// stretch it past its cap or collapse it. This wrapper only lays the bar over
/// whatever the area measured, so the layout is exactly what it was without it.
pub(crate) fn over_vertical_scroll(
    id: impl Into<ElementId>,
    scroll_area: impl IntoElement,
    handle: &ScrollHandle,
) -> AnyElement {
    div()
        .relative()
        .child(scroll_area)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .child(Scrollbar::vertical(handle).id(id)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{Context, MouseButton, TestAppContext, VisualTestContext, Window, point, size};
    use gpui_component::ActiveTheme as _;
    use gpui_component::scroll::ScrollbarShow;

    use super::*;

    const AREA: f32 = 200.;
    const INSET: f32 = 12.;

    /// An area with a bar over it, that counts the presses the bar leaves to it.
    struct Area {
        content: f32,
        handle: ScrollHandle,
        presses: Rc<Cell<usize>>,
    }

    impl Render for Area {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let presses = self.presses.clone();
            let area = div()
                .id("area")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.handle)
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    presses.set(presses.get() + 1)
                })
                .child(div().h(px(self.content)));
            v_flex().size_full().child(with_inset_vertical_scrollbar(
                "bar",
                area,
                &self.handle,
                px(INSET),
            ))
        }
    }

    /// Presses the end of the bar's track over `content`, and says whether the
    /// bar was there to take it, how far that scrolled, and how far it could.
    fn press_the_end(cx: &mut TestAppContext, content: f32) -> (bool, Pixels, Pixels) {
        cx.update(|cx| {
            gpui_component::init(cx);
            gpui_component::Theme::global_mut(cx).scrollbar_show = ScrollbarShow::Always;
            assert!(cx.theme().scrollbar_show == ScrollbarShow::Always);
        });
        let (handle, presses) = (ScrollHandle::new(), Rc::new(Cell::new(0)));
        let window = cx.add_window(|_, _| Area {
            content,
            handle: handle.clone(),
            presses: presses.clone(),
        });
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_resize(size(px(300.), px(AREA)));
        vcx.run_until_parked();
        let end = point(px(300. - 4.), px(AREA - INSET - 1.));
        vcx.simulate_mouse_down(end, MouseButton::Left, Default::default());
        let scrolled = -handle.offset().y;
        (presses.get() == 0, scrolled, handle.max_offset().y)
    }

    /// Longer than the bar is not longer than the area.
    #[gpui::test]
    fn an_inset_bar_is_there_only_when_the_area_scrolls(cx: &mut TestAppContext) {
        for content in [100., AREA - INSET, AREA] {
            assert_eq!(press_the_end(cx, content), (false, px(0.), px(0.)));
        }
        let more = px(300.);
        assert_eq!(press_the_end(cx, AREA + 300.), (true, more, more));
    }
}
