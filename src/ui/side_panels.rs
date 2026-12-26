//! The tab sidebar and the right panel, each as a view of its own.
//!
//! A pane that prints asks for a frame many times a second, and gpui builds the
//! whole window for each one. The two panels are a large part of a window and
//! show nothing of what a program prints, so a frame that only a pane's output
//! asked for keeps what the last one drew of them ([`AnyView::cached`]).
//!
//! What the panels show is read from all over the app, and not all of it tells
//! anyone when it changes. So they do not go by a list of what they read, but
//! by what asked for the frame:
//!
//! - A pane's output asks for one without its view being notified, see
//!   `TerminalView::paint_output`. Only such a frame keeps the panels.
//! - A change of the app or of a pane draws them again, also in a frame that
//!   output asked for ([`SidePanels::changed`]).
//! - Whatever else asks for a frame draws everything. When it falls together
//!   with output it can be missed, and then the panels are late by one blink of
//!   the cursor: a pane that drew output has everything drawn at the next one.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Bounds, Context, Element, ElementId, Empty, Entity,
    EntityId, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Position, Render,
    Style, StyleRefinement, Styled as _, Subscription, WeakEntity, Window, px,
};

use crate::ui::app::Tty7App;
use crate::ui::pane::PaneSlot;

type Build = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>) -> AnyElement;

pub(crate) struct SidePanel {
    app: WeakEntity<Tty7App>,
    build: Build,
    #[cfg(test)]
    pub(crate) builds: usize,
}

impl Render for SidePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prof = crate::ui::perf::enabled().then(std::time::Instant::now);
        #[cfg(test)]
        {
            self.builds += 1;
        }
        let build = self.build;
        let panel = self.app.update(cx, |app, cx| build(app, window, cx));
        if let Some(start) = prof {
            crate::ui::perf::record("side panel", start.elapsed());
        }
        panel.unwrap_or_else(|_| Empty.into_any_element())
    }
}

pub(crate) struct SidePanels {
    pub(crate) sidebar: Entity<SidePanel>,
    pub(crate) right: Entity<SidePanel>,
    /// Whether the last frame may have been built for a screen reader as well:
    /// true unless a [`ReaderProbe`] in it found that none listens.
    read_aloud: Rc<Cell<bool>>,
    /// The panes whose changes come to [`Self::changed`].
    watched: HashMap<EntityId, Subscription>,
}

impl SidePanels {
    pub(crate) fn new(cx: &mut Context<Tty7App>) -> Self {
        cx.observe_self(|app, cx| app.side_panels.changed(cx))
            .detach();
        let app = cx.weak_entity();
        let mut panel = |build: Build| {
            let app = app.clone();
            cx.new(|_| SidePanel {
                app,
                build,
                #[cfg(test)]
                builds: 0,
            })
        };
        Self {
            sidebar: panel(|app, window, cx| app.tab_sidebar(window, cx).into_any_element()),
            right: panel(|app, window, cx| app.render_right_panel(window, cx)),
            read_aloud: Rc::new(Cell::new(true)),
            watched: HashMap::new(),
        }
    }

    /// Something that the panels show may have changed.
    pub(crate) fn changed(&self, cx: &mut App) {
        for panel in [&self.sidebar, &self.right] {
            panel.update(cx, |_, cx| cx.notify());
        }
    }

    /// Have the changes of `panes`, all that the window has, come here. Whether
    /// that was so already: of one that is new, a change may have been missed.
    pub(crate) fn watch(&mut self, panes: &[PaneSlot], cx: &mut Context<Tty7App>) -> bool {
        let known = panes
            .iter()
            .all(|p| self.watched.contains_key(&p.entity_id()));
        if known && self.watched.len() == panes.len() {
            return true;
        }
        self.watched = panes
            .iter()
            .map(|pane| {
                let id = pane.entity_id();
                let watch = self.watched.remove(&id).unwrap_or_else(|| match pane {
                    PaneSlot::Ready(view) => watch(view, cx),
                    PaneSlot::Connecting(view) => watch(view, cx),
                });
                (id, watch)
            })
            .collect();
        known
    }

    /// Whether the last frame may have been built for a screen reader. Asked
    /// once a frame, before [`Self::reader_probe`] goes into the new one.
    pub(crate) fn take_read_aloud(&self) -> bool {
        self.read_aloud.replace(true)
    }

    pub(crate) fn reader_probe(&self) -> impl IntoElement + use<> {
        ReaderProbe(self.read_aloud.clone())
    }
}

fn watch<V: 'static>(pane: &Entity<V>, cx: &mut Context<Tty7App>) -> Subscription {
    cx.observe(pane, |app, _, cx| app.side_panels.changed(cx))
}

/// `panel` at `width`, and with `keep` as the last frame drew it unless it
/// changed since.
pub(crate) fn side_panel(panel: &Entity<SidePanel>, width: f32, keep: bool) -> AnyElement {
    let view = AnyView::from(panel.clone());
    match keep {
        // A kept view is laid out without being built, so its box is said here.
        // It is the one that both panels give their own outermost element.
        true => view.cached(StyleRefinement::default().flex_none().w(px(width)).h_full()),
        false => view,
    }
    .into_any_element()
}

/// Finds out whether frames are built for a screen reader. What a kept view
/// told it is not sent again, so to the reader the panels would be gone from
/// the window. gpui does not say that one listens, but it asks elements for
/// their role only then.
struct ReaderProbe(Rc<Cell<bool>>);

impl IntoElement for ReaderProbe {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for ReaderProbe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some("reader-probe".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<gpui::Role> {
        self.0.set(true);
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        // The role is asked for after this, in the same frame.
        self.0.set(false);
        let style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::*;
    use crate::core::config::{Config, TabBarPosition};
    use crate::daemon::protocol::DaemonMsg;
    use crate::daemon::transport::Stream;
    use crate::terminal::view::TerminalView;
    use crate::ui::app::render_probe;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::pane::Pane;
    use crate::ui::pending_pane::{PendingPane, PendingSpawn};

    /// A window with both panels open on two quiet tabs, and nothing left to
    /// come from opening it. The cursor does not blink, and no timer fires
    /// before a test moves the clock.
    struct Panels {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        streams: Vec<Stream>,
    }

    /// How often the window, the sidebar and the right panel were drawn.
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct Drawn(u64, usize, usize);

    impl Panels {
        fn open(cx: &mut TestAppContext) -> Self {
            let (app, mut vcx, streams) = harness_with_tabs(cx, 2);
            vcx.update(|_, cx| {
                let mut cfg = cx.global::<Config>().clone();
                cfg.tab_bar_position = TabBarPosition::Left;
                cx.set_global(cfg);
            });
            app.update(&mut vcx, |app, cx| {
                app.right_panel_visible = true;
                // The Info tab asks about the pane's processes every so often.
                app.right_panel_tab = crate::core::config::RightPanelTab::Scm;
                cx.notify();
            });
            let mut panels = Self { app, vcx, streams };
            panels.settle();
            // Past what the panes' timers have to say about a new pane.
            panels.later(1100);
            render_probe::arm(10_000);
            // The first frame that may keep the panels draws them, to have them.
            panels.print(0);
            panels
        }

        /// Let what was asked of the machine be answered, and the answer drawn.
        /// No test clock moves the threads that do it.
        fn settle(&mut self) {
            for _ in 0..1000 {
                self.vcx.run_until_parked();
                if crate::ui::host_ops::all_done() {
                    return self.vcx.run_until_parked();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the machine did not answer");
        }

        fn later(&mut self, ms: u64) {
            self.vcx.executor().advance_clock(Duration::from_millis(ms));
            self.vcx.run_until_parked();
        }

        fn pane(&mut self, tab: usize) -> Entity<TerminalView> {
            self.app.read_with(&self.vcx, |app, _| {
                app.tabs[tab].pane.leaves()[0]
                    .terminal()
                    .expect("a quiet tab is connected")
                    .clone()
            })
        }

        /// The pane of `tab` prints, far enough from the last time to be drawn
        /// at once.
        fn print(&mut self, tab: usize) {
            self.later(17);
            self.pane(tab).update(&mut self.vcx, |v, cx| v.woken(cx));
            self.vcx.run_until_parked();
        }

        fn drawn(&mut self) -> Drawn {
            let (sidebar, right) = self.app.read_with(&self.vcx, |app, cx| {
                let panels = &app.side_panels;
                (panels.sidebar.read(cx).builds, panels.right.read(cx).builds)
            });
            Drawn(render_probe::draws(), sidebar, right)
        }

        /// What `act` had drawn.
        fn drawn_by(&mut self, act: impl FnOnce(&mut Self)) -> Drawn {
            let was = self.drawn();
            act(self);
            let now = self.drawn();
            Drawn(now.0 - was.0, now.1 - was.1, now.2 - was.2)
        }
    }

    /// What a program prints is drawn without the panels, and they catch up
    /// once afterwards even if no more comes.
    #[gpui::test]
    fn output_alone_does_not_draw_the_panels(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        let printed = w.drawn_by(|w| (0..5).for_each(|_| w.print(0)));
        assert_eq!(printed, Drawn(5, 0, 0));
        assert_eq!(w.drawn_by(|w| w.later(530)), Drawn(1, 1, 1));
        assert_eq!(w.drawn_by(|w| w.later(530)), Drawn(0, 0, 0));
        assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 0, 0), "still kept");
    }

    /// A pane that is not on screen draws nothing by printing, but the panels
    /// show it as well, so what it says of itself is drawn.
    #[gpui::test]
    fn a_change_of_a_pane_or_the_app_draws_the_panels_with_the_output(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        for tab in [0, 1] {
            let pane = w.pane(tab);
            let changed = w.drawn_by(|w| {
                pane.update(&mut w.vcx, |_, cx| cx.notify());
            });
            assert_eq!(changed, Drawn(1, 1, 1), "tab {tab}, on its own");
            w.print(0);
        }
        let (pane, app) = (w.pane(0), w.app.clone());
        for what in ["another pane", "the app"] {
            w.later(17);
            let other = w.pane(1);
            let together = w.drawn_by(|w| {
                w.vcx.update(|_, cx| {
                    pane.update(cx, |v, cx| v.woken(cx));
                    match what {
                        "the app" => app.update(cx, |_, cx| cx.notify()),
                        _ => other.update(cx, |_, cx| cx.notify()),
                    }
                });
                w.vcx.run_until_parked();
            });
            assert_eq!(together, Drawn(1, 1, 1), "{what}");
            assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 0, 0), "{what}");
        }
    }

    /// The daemon says where the shell is without waking the window for it. The
    /// output that comes with it does, and the panels must not wait longer.
    #[gpui::test]
    fn what_the_daemon_says_of_a_pane_is_drawn_with_the_next_output(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        let there = std::env::temp_dir();
        let pane = w.pane(0);
        DaemonMsg::Cwd(there.clone())
            .encode(&mut w.streams[0])
            .unwrap();
        let heard = (0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(5));
            pane.read_with(&w.vcx, |v, _| v.news_of(&there))
        });
        assert!(heard, "the pane did not hear where the shell is");
        assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 1, 1));
        // The pane has questions of its own about where it is now.
        w.settle();
        w.print(0);
        assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 0, 0), "said once");
    }

    /// Nobody told the panels of these, so they are drawn as part of the window.
    #[gpui::test]
    fn a_frame_that_output_did_not_ask_for_draws_everything(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        let root = w.vcx.update(|window, _| {
            let root = window.root::<gpui_component::Root>();
            root.flatten().expect("the root is ours").entity_id()
        });
        let unknown = w.drawn_by(|w| {
            w.vcx.update(|_, cx| cx.notify(root));
            w.vcx.run_until_parked();
        });
        assert_eq!(unknown, Drawn(1, 1, 1));
    }

    #[gpui::test]
    fn a_screen_reader_is_told_of_the_panels_in_every_frame(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        let heard = w
            .app
            .read_with(&w.vcx, |app, _| app.side_panels.read_aloud.clone());
        assert_eq!(ReaderProbe(heard.clone()).a11y_role(), None);
        assert!(heard.get(), "gpui asks for the role only when one listens");
        assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 1, 1));
        assert!(!heard.get(), "asked anew in each frame");
    }

    /// A pane that is still connecting is in the panels like any other, and so
    /// is one that came to the window after it opened.
    #[gpui::test]
    fn a_change_of_a_connecting_pane_draws_the_panels(cx: &mut TestAppContext) {
        let mut w = Panels::open(cx);
        let pending = w.app.update(&mut w.vcx, |app, cx| {
            let spawn = PendingSpawn {
                workspace: None,
                working_directory: None,
                restore_pane: None,
                attach_only: false,
                ssh: None,
                shell: None,
                agent: None,
                agent_session_id: None,
                agent_launch_argv: None,
                run_on_land: None,
                owner: None,
                font_size: 14.,
            };
            let pending = cx.new(|cx| PendingPane::new("test", spawn, cx));
            let slot = PaneSlot::Connecting(pending.clone());
            app.tabs.push(crate::ui::app::Tab::new(Pane::leaf(slot)));
            cx.notify();
            pending
        });
        w.settle();
        w.later(1100);
        w.print(0);
        assert_eq!(w.drawn_by(|w| w.print(0)), Drawn(1, 0, 0));
        let pane = w.pane(0);
        w.later(17);
        let together = w.drawn_by(|w| {
            w.vcx.update(|_, cx| {
                pane.update(cx, |v, cx| v.woken(cx));
                pending.update(cx, |_, cx| cx.notify());
            });
            w.vcx.run_until_parked();
        });
        assert_eq!(together, Drawn(1, 1, 1));
    }
}
