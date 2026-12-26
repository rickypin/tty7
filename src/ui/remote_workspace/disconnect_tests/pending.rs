//! The panes a window has not got yet: still on their way, waiting to be asked
//! for again, or opened while the machine is disconnected. And the ones that are
//! closed while it is.

use super::*;
use crate::core::actions::{ActivateTab1, ReopenClosedTab};
use crate::core::session::{RemoteRef, SessionPane, SessionTab, WindowView, WindowViews};
use crate::terminal::PaneRoute;
use crate::ui::app::{Asleep, Tab, attach_on_machine, new_terminal};
use crate::ui::fake_machine::STARTED;
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::pending_pane::PendingPane;
use tty7_core::core::cli_agent::CLIAgent;
use tty7_core::core::tab_view::TabView;

/// A pane of the machine the window is still to attach to, next to [`PANES`].
const LATE: u64 = 3;
/// Longer than such a pane goes on asking by itself.
const LONG: Duration = Duration::from_secs(60);

type Slot = gpui::Entity<PendingPane>;

/// A tab around `slot`, which is for `pane`.
fn tab_for(machine: &FakeMachine, pane: Option<u64>, slot: PaneSlot) -> Tab {
    let tab = Tab::new(Pane::leaf(slot));
    if let Some(id) = pane.and_then(|pane| machine.tab_of(pane)) {
        tab.tree_id.set(id);
    }
    tab
}

/// A tab of `win` for `restore`, or for a new shell without one, whose pane is
/// asked for in the background.
fn open_slot(machine: &FakeMachine, win: &mut Win, restore: Option<u64>) -> Slot {
    let app = win.app.clone();
    let slot = win.vcx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let (on, owner) = (app.window_workspace(cx), Some(app.workspace));
            let size = app.font_size;
            let slot = new_terminal(on, owner, size, None, restore, None, window, cx).unwrap();
            app.tabs.push(tab_for(machine, restore, slot.clone()));
            slot
        })
    });
    match slot {
        PaneSlot::Connecting(pending) => pending,
        PaneSlot::Ready(_) => unreachable!("a remote window's panes come up in the background"),
    }
}

/// An open workspace of another machine.
fn view_elsewhere(workspace: WorkspaceId) -> WindowView {
    let elsewhere = RemoteTarget::Wsl {
        distro: "other-box".into(),
    };
    let mut view = WindowView::on_remote(RemoteRef::new(elsewhere, workspace));
    view.open = true;
    view
}

/// The slots of the window whose panes have not come up.
fn slots(rig: &Rig, cx: &mut TestAppContext) -> Vec<Slot> {
    cx.update(|cx| pending_panes_of(cx, rig.here))
}

/// A connected window with all of its panes but [`LATE`].
fn rig_with_a_late_pane(cx: &mut TestAppContext) -> Rig {
    rig_without(&[LATE], cx)
}

/// A connected window that has [`PANES`], and not the `others` of the workspace.
fn rig_without(others: &[u64], cx: &mut TestAppContext) -> Rig {
    let rig = rig(cx);
    for pane in others {
        rig.machine.open(rig.there, *pane);
    }
    rig.dial(cx);
    rig.assert_attached(cx);
    rig
}

/// Nothing goes to the machine from here on, however long it takes.
#[track_caller]
fn assert_left_alone(rig: &Rig, cx: &mut TestAppContext) {
    rig.assert_disconnected(cx);
    let routes = rig.machine.routes();
    for _ in 0..4 {
        cx.executor().advance_clock(LONG / 4);
        cx.run_until_parked();
    }
    rig.assert_disconnected(cx);
    assert_eq!(rig.machine.routes(), routes, "nobody asked for that");
    for slot in slots(rig, cx) {
        assert!(slot.read_with(cx, |slot, _| slot.is_disconnected()));
    }
}

/// The two ways to connect again: by the supervisor, or from the switcher, in
/// another window here.
fn connect_again(rig: &Rig, from_the_switcher: bool, cx: &mut TestAppContext) {
    match from_the_switcher {
        true => {
            let other = open_window(cx);
            rig.connect_from(&other, cx);
        }
        false => rig.dial(cx),
    }
}

/// The window has a client on each of `panes`, has none on another and waits
/// for none, and that is how it stays.
#[track_caller]
fn assert_shows(rig: &Rig, panes: &[u64], cx: &mut TestAppContext) {
    let all_here = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(FRONT_WAVE_POLL);
        cx.update(pump_tick);
        let mut attached = rig.machine.attached();
        attached.sort_unstable();
        let mut shown = cx.update(|cx| {
            let panes = panes_of(cx, rig.here);
            let ids = panes.iter().map(|pane| pane.read(cx).pane_id);
            ids.collect::<Vec<_>>()
        });
        shown.sort_unstable();
        attached == panes && shown == panes
    };
    rig.machine.wait_for(cx, "every pane once", all_here);
    assert!(slots(rig, cx).is_empty());
    cx.executor().advance_clock(LONG / 2);
    rig.machine.wait_for(cx, "every pane still", all_here);
    assert_eq!(rig.status(cx), Some(RemoteStatus::Attached));
}

/// How often the machine was asked for `what` from its `since`th request on.
fn times(rig: &Rig, what: &str, since: usize) -> usize {
    let asked = rig.machine.asked().split_off(since);
    asked.iter().filter(|asked| *asked == what).count()
}

/// The server there is another process by the time it is connected again. This
/// client can tell only if it knows which one it was connected to before.
fn restart_the_server(rig: &Rig, cx: &mut TestAppContext) {
    cx.update(|cx| {
        let links = cx.default_global::<RemoteLinks>();
        for seen in [&mut links.last_servers, &mut links.instances] {
            let seen = seen.get_mut(&rig.host).filter(|seen| !seen.is_empty());
            if let Some(seen) = seen {
                *seen = "the one before".into();
            }
        }
    });
}

/// How far the late pane had got when the user disconnected.
#[derive(Clone, Copy, Debug)]
enum Late {
    /// It could not be reached and is to be asked for again.
    WaitsForItsRetry,
    /// It could not be, and has stopped asking.
    GaveUp,
    /// The way there is open, and the disconnect comes before the `Attach`.
    HasItsRoute,
    /// It is attached to, and the window has not heard yet.
    IsAttached,
}

impl Late {
    const ALL: [Self; 4] = [
        Self::WaitsForItsRetry,
        Self::GaveUp,
        Self::HasItsRoute,
        Self::IsAttached,
    ];

    fn then_disconnect(self, rig: &mut Rig, cx: &mut TestAppContext) {
        match self {
            Self::WaitsForItsRetry | Self::GaveUp => {
                rig.machine.lose_its_panes();
                let late = open_slot(&rig.machine, &mut rig.win, Some(LATE));
                rig.step_until(cx, |cx| late.read(cx).is_failed());
                if matches!(self, Self::GaveUp) {
                    for _ in 0..12 {
                        cx.executor().advance_clock(LONG / 12);
                        cx.run_until_parked();
                    }
                    assert!(late.read_with(cx, |late, _| late.is_failed()));
                }
                rig.machine.lose_its_panes_after(usize::MAX);
            }
            Self::HasItsRoute => {
                open_slot(&rig.machine, &mut rig.win, Some(LATE));
                rig.end_before_answering("pane_route", cx);
                rig.step_until(cx, |_| {
                    rig.machine.asked().last() == Some(&"pane_route".into())
                });
            }
            Self::IsAttached => {
                open_slot(&rig.machine, &mut rig.win, Some(LATE));
                rig.step_until(cx, |_| rig.machine.attached().contains(&LATE));
            }
        }
        rig.disconnect(cx);
    }
}

#[gpui::test(iterations = 2)]
fn a_disconnect_holds_for_a_pane_that_has_not_come_up(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    for late in Late::ALL {
        let before = rig.machine.asked().len();
        late.then_disconnect(&mut rig, cx);
        assert_left_alone(&rig, cx);
        let attached = matches!(late, Late::IsAttached) as usize;
        let asked = times(&rig, &format!("attach {LATE}"), before);
        assert_eq!(asked, attached, "{late:?}");
        assert!(rig.machine.running().contains(&LATE), "and it runs on");

        // As it was before, for the next one.
        rig.win.app.update(cx, |app, _| app.tabs.truncate(2));
        rig.dial(cx);
        rig.assert_attached(cx);
    }
}

#[gpui::test(iterations = 2)]
fn connecting_again_brings_a_pane_that_had_not_come_up_as_well(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    for (late, from_the_switcher) in Late::ALL.into_iter().zip([false, false, true, true]) {
        late.then_disconnect(&mut rig, cx);
        assert_left_alone(&rig, cx);
        let before = rig.machine.asked().len();
        connect_again(&rig, from_the_switcher, cx);
        assert_shows(&rig, &[1, 2, LATE], cx);
        let asked = times(&rig, &format!("attach {LATE}"), before);
        assert_eq!(asked, 1, "{late:?}, from the switcher: {from_the_switcher}");

        rig.win.app.update(cx, |app, _| app.tabs.truncate(2));
        rig.assert_attached(cx);
    }
}

/// The user has connected again before the attempt from before is back.
#[gpui::test(iterations = 4)]
fn an_attempt_from_before_the_disconnect_does_not_take_the_slot(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    for restore in [Some(LATE), None] {
        let started = rig.machine.running().contains(&STARTED);
        assert!(!started);
        let slot = open_slot(&rig.machine, &mut rig.win, restore);
        let there = restore.unwrap_or(STARTED);
        rig.step_until(cx, |_| rig.machine.attached().contains(&there));
        rig.disconnect(cx);
        cx.update(|cx| {
            RemoteLinks::engagement(cx, rig.host);
            slot.update(cx, |slot, cx| slot.start_over(cx));
        });
        rig.dial(cx);
        let there = restore.unwrap_or(STARTED + 1);
        assert_shows(&rig, &[1, 2, there], cx);
        rig.machine.wait_for(cx, "no shell is left over", |_| {
            let mut left = vec![1, 2, LATE];
            left.extend(restore.is_none().then_some(there));
            rig.machine.running() == left
        });
        rig.win.app.update(cx, |app, _| app.tabs.truncate(2));
        rig.assert_attached(cx);
    }
}

/// It is known to nobody but the window that asked for it, which goes on with
/// it, and types what it was opened to run.
#[gpui::test(iterations = 4)]
fn a_shell_started_as_the_user_disconnects_is_kept_for_its_slot(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    let slot = open_slot(&rig.machine, &mut rig.win, None);
    cx.update(|cx| {
        crate::ui::agent_launch::run_when_ready(&PaneSlot::Connecting(slot), "htop".into(), cx)
    });
    rig.step_until(cx, |_| rig.machine.running().contains(&STARTED));
    rig.disconnect(cx);
    assert_left_alone(&rig, cx);
    assert!(rig.machine.running().contains(&STARTED));

    rig.dial(cx);
    assert_shows(&rig, &[1, 2, STARTED], cx);
    assert_eq!(rig.machine.running(), [1, 2, LATE, STARTED]);
    rig.machine.wait_for(cx, "it is typed", |_| {
        rig.machine.typed_into(STARTED) == "htop\r"
    });
}

/// Refused, an attach that is not for an SSH pane has a new shell started in its
/// place, over a connection of its own.
#[gpui::test]
fn no_shell_is_started_after_a_disconnect(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    open_slot(&rig.machine, &mut rig.win, None);
    rig.end_before_answering("pane_route", cx);
    rig.step_until(cx, |_| {
        rig.machine.asked().last() == Some(&"pane_route".into())
    });
    rig.disconnect(cx);
    assert_left_alone(&rig, cx);
    assert_eq!(times(&rig, "spawn", 0), 0);

    let gone = LATE + 1;
    rig.dial(cx);
    assert_shows(&rig, &[1, 2, STARTED], cx);
    let routes = rig.machine.routes();
    rig.machine.refuse_attaches_to(gone);
    open_slot(&rig.machine, &mut rig.win, Some(gone));
    rig.end_before_answering("refuse", cx);
    rig.step_until(cx, |_| rig.machine.asked().last() == Some(&"refuse".into()));
    rig.disconnect(cx);
    assert_left_alone(&rig, cx);
    assert_eq!(rig.machine.routes(), routes + 1);
    assert_eq!(rig.machine.running(), [1, 2, LATE, STARTED]);
}

fn layout_of(pane: u64) -> SessionPane {
    SessionPane::Leaf {
        cwd: None,
        pane_id: Some(pane),
        shell: None,
        ssh: None,
        agent: None,
        agent_session_id: None,
        agent_launch_argv: None,
    }
}

/// All the ways to a pane, while the machine is disconnected: a new tab, a
/// split, a tab reopened, one woken, and an SSH pane of the machine's own.
#[gpui::test(iterations = 2)]
fn what_is_opened_after_a_disconnect_waits_for_the_connection(cx: &mut TestAppContext) {
    let [reopened, woken, ssh] = [LATE, LATE + 1, LATE + 2];
    let mut rig = rig_without(&[reopened, woken, ssh], cx);
    rig.machine.connects(ssh, "web.example.com");
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    let routes = rig.machine.routes();

    let (app, there) = (rig.win.app.clone(), &rig.machine);
    rig.win.vcx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.new_tab(window, cx);
            app.activate(0, window, cx);
            app.split(gpui::Axis::Horizontal, window, cx);
            app.closed.push(SessionTab {
                name: None,
                pane: layout_of(reopened),
                group: None,
                last_auto: None,
                tree_id: there.tab_of(reopened),
                hibernated: false,
                asleep_view: None,
            });
            let mut asleep = Tab::new(Pane::Empty);
            asleep.tree_id.set(there.tab_of(woken).unwrap());
            asleep.asleep = Some(Asleep {
                layout: layout_of(woken),
                view: TabView {
                    id: asleep.tree_id.get(),
                    name: None,
                    title: String::new(),
                    osc_title: None,
                    cwd: None,
                    agent: None,
                    status: None,
                    live: false,
                    panes: 1,
                },
                home: None,
            });
            app.tabs.push(asleep);
            assert!(app.wake_tab(app.tabs.len() - 1, window, cx));
            let machine = app.window_workspace(cx).unwrap();
            let slot = attach_on_machine(machine, app.workspace, ssh, 14., window, cx);
            app.tabs.push(tab_for(there, Some(ssh), slot));
        })
    });
    rig.win.vcx.dispatch_action(ReopenClosedTab);
    assert_eq!(slots(&rig, cx).len(), 5, "each has its place");
    assert_left_alone(&rig, cx);
    assert_eq!(rig.machine.routes(), routes);

    rig.dial(cx);
    let all = [1, 2, reopened, woken, ssh, STARTED, STARTED + 1];
    assert_shows(&rig, &all, cx);
    assert_eq!(rig.machine.running(), all);
}

/// Nobody had a workspace of the machine in a window when it was disconnected,
/// and one is opened, which asks for its panes as soon as it has its layout.
#[gpui::test(iterations = 2)]
fn a_layout_put_up_after_a_disconnect_has_its_panes(cx: &mut TestAppContext) {
    launch(cx, false);
    let machine = FakeMachine::new();
    let there = machine.workspace(&PANES);
    let host = FakeMachine::target().host_id();
    cx.update(|cx| {
        RemoteLinks::engagement(cx, host);
        RemoteLinks::disconnect(cx, host);
    });
    let (win, here) = machine.window_on(cx, there, &[]);
    let mut rig = Rig {
        machine,
        host,
        there,
        here,
        win,
    };
    // One that is there before the connection is.
    open_slot(&rig.machine, &mut rig.win, Some(1));
    assert!(slots(&rig, cx)[0].read_with(cx, |slot, _| slot.is_disconnected()));
    rig.win.app.update(cx, |app, _| app.tabs.clear());
    cx.update(|cx| {
        RemoteLinks::supervise(cx, here);
        crate::ui::tree_sync::hydrate_window_from_tree(cx, here);
    });
    assert_shows(&rig, &PANES, cx);
}

/// What a slot says and offers is what the strip over the window does.
#[gpui::test]
fn a_disconnected_slot_says_what_the_strip_says(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    Late::WaitsForItsRetry.then_disconnect(&mut rig, cx);
    let slot = slots(&rig, cx).remove(0);
    let app = rig.win.app.clone();
    let strip = |cx: &mut TestAppContext| {
        app.read_with(cx, |app, cx| {
            let status = app.remote_status(cx).unwrap();
            let said = status.strip_message(&app.remote_machine_label(cx));
            let offers = app.remote_strip_action(&status, cx).map(|(label, _)| label);
            said.map(|said| (said, offers))
        })
    };
    let draw = |rig: &mut Rig| {
        rig.win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.activate(2, window, cx));
            let _ = window.draw(cx);
        })
    };
    let said = slot.read_with(cx, |slot, cx| slot.offline(cx));
    let connect = crate::ui::i18n::t(L10nKey::RemoteActionConnect);
    assert_eq!(said.as_ref().and_then(|(_, offers)| *offers), Some(connect));
    assert_eq!(said, strip(cx));
    draw(&mut rig);

    // Asked to connect, and it cannot.
    rig.machine.set_away(true);
    cx.update(|cx| slot.update(cx, |slot, cx| slot.connect(cx)));
    rig.step_until(cx, |cx| {
        pump_tick(cx);
        let links = cx.default_global::<RemoteLinks>();
        let link = links.machines.get(&rig.host);
        link.is_some_and(|link| link.last_error.is_some())
    });
    let said = slot.read_with(cx, |slot, cx| slot.offline(cx));
    assert!(
        said.as_ref().unwrap().0.contains("no route to host"),
        "{said:?}"
    );
    assert_eq!(said, strip(cx));
    draw(&mut rig);

    rig.machine.set_away(false);
    cx.update(|cx| slot.update(cx, |slot, cx| slot.connect(cx)));
    assert_shows(&rig, &[1, 2, LATE], cx);
}

/// The machine does not run the pane, and that is still so once the user has
/// disconnected from it.
#[gpui::test]
fn a_pane_the_machine_does_not_run_is_not_asked_for_again(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.machine.lose_its_panes();
    let late = open_slot(&rig.machine, &mut rig.win, Some(LATE));
    late.update(cx, |late, cx| late.not_running(cx));
    rig.machine.lose_its_panes_after(usize::MAX);
    rig.disconnect(cx);
    assert!(!late.read_with(cx, |late, _| late.is_disconnected()));
}

/// The slot starts counting again: what it had tried before the disconnect says
/// nothing about the connection after it.
#[gpui::test]
fn a_slot_goes_on_asking_after_it_was_connected_again(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    Late::GaveUp.then_disconnect(&mut rig, cx);
    let slot = slots(&rig, cx).remove(0);
    rig.dial(cx);
    rig.step_until(cx, |cx| link_is_live(cx, rig.host));
    rig.machine.lose_its_panes();
    rig.step_until(cx, |cx| {
        pump_tick(cx);
        slot.read(cx).is_failed()
    });
    rig.machine.lose_its_panes_after(usize::MAX);
    assert_shows(&rig, &[1, 2, LATE], cx);
}

/// Nor does a try that was due before it come on top of those after it.
#[gpui::test]
fn a_slot_does_not_make_a_try_that_was_due_before_the_disconnect(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.machine.lose_its_panes();
    let late = open_slot(&rig.machine, &mut rig.win, Some(LATE));
    let tries_after = |seconds: u32, cx: &mut TestAppContext| {
        for _ in 0..seconds * 4 {
            cx.run_until_parked();
            cx.executor().advance_clock(PUMP_TICK);
        }
        cx.run_until_parked();
        assert!(late.read_with(cx, |late, _| late.is_failed()));
        late.read_with(cx, |late, _| late.last_attempt())
    };
    // At 0, 2 and 6 seconds, and the next one would be at 14.
    assert_eq!(tries_after(7, cx), 3);
    rig.disconnect(cx);
    rig.dial(cx);
    rig.step_until(cx, |cx| {
        pump_tick(cx);
        late.read(cx).last_attempt() == 4
    });
    assert_eq!(tries_after(10, cx), 3 + 3, "it waits as long as at first");
}

/// The window is about to be rebuilt from it, where the server there was
/// restarted meanwhile, and asks for its panes itself.
#[gpui::test]
fn a_slot_waits_for_a_layout_that_is_on_its_way(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    Late::WaitsForItsRetry.then_disconnect(&mut rig, cx);
    let slot = slots(&rig, cx).remove(0);
    let pump = |cx: &mut TestAppContext| {
        cx.update(|cx| start_disconnected_panes_over(cx, rig.here));
        slot.read_with(cx, |slot, _| slot.is_disconnected())
    };
    cx.update(|cx| {
        RemoteLinks::engagement(cx, rig.host);
        crate::ui::tree_sync::mark_pulling_for_test(cx, rig.here);
    });
    assert!(pump(cx));
    cx.update(|cx| crate::ui::tree_sync::forget(cx, rig.here));
    assert!(!pump(cx));
}

/// A window on another machine goes on asking for its pane, and an SSH pane
/// this computer connected is ended when it is closed.
#[gpui::test]
fn a_disconnect_is_of_one_machine(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    let mut other = open_window(cx);
    let view = view_elsewhere(rig.there);
    let there = view.id;
    cx.update(|cx| {
        let mut views = WorkspaceStore::all(cx).views.clone();
        views.push(view);
        let active = None;
        WorkspaceStore::install_for_test(cx, WindowViews { views, active });
        let was = other.app.read(cx).workspace;
        crate::ui::windows::WindowRegistry::rebind(cx, was, there);
        other.app.update(cx, |app, _| app.workspace = there);
    });
    rig.machine.lose_its_panes();
    let theirs = open_slot(&rig.machine, &mut other, Some(LATE));
    let ours = open_slot(&rig.machine, &mut rig.win, Some(LATE));
    rig.step_until(cx, |cx| {
        theirs.read(cx).is_failed() && ours.read(cx).is_failed()
    });
    rig.machine.lose_its_panes_after(usize::MAX);
    rig.disconnect(cx);
    assert!(theirs.read_with(cx, |theirs, _| theirs.is_failed()));
    cx.executor().advance_clock(LONG);
    rig.machine
        .wait_for(cx, "the other window has its pane", |cx| {
            let slot = other.app.read_with(cx, |app, _| app.tabs[1].pane.leaves());
            rig.machine.attached() == [LATE] && matches!(slot[0], PaneSlot::Ready(_))
        });
    assert!(ours.read_with(cx, |ours, _| ours.is_disconnected()));

    let here = 77;
    rig.machine.run_locally(here);
    let on = (rig.host, rig.here);
    cx.update(|cx| RemoteLinks::end_panes(cx, on, PaneRoute::Local, vec![here]));
    rig.machine.wait_for(cx, "it is ended", |_| {
        !rig.machine.running().contains(&here)
    });
}

fn close_the_tab(rig: &mut Rig, at: usize) {
    let app = rig.win.app.clone();
    rig.win
        .vcx
        .update(|window, cx| app.update(cx, |app, cx| app.close_tab(at, window, cx)));
}

/// What a close ends there would be ended over a connection of its own. It is
/// ended with the next one, as the tab is taken out of the layout then.
#[gpui::test(iterations = 2)]
fn a_pane_closed_after_a_disconnect_is_ended_once_connected(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    Late::WaitsForItsRetry.then_disconnect(&mut rig, cx);
    for (closed, left, from_the_switcher) in [(LATE, &[1, 2][..], false), (2, &[1], true)] {
        rig.disconnect(cx);
        rig.assert_disconnected(cx);
        let running = rig.machine.running();
        assert!(running.contains(&closed));
        close_the_tab(&mut rig, left.len());
        assert_left_alone(&rig, cx);
        assert_eq!(rig.machine.running(), running);

        connect_again(&rig, from_the_switcher, cx);
        assert_shows(&rig, left, cx);
        rig.machine
            .wait_for(cx, "it is ended", |_| rig.machine.running() == left);
    }
}

/// The user has opened the tab again before that. Its pane can even be up
/// before the machine counts as connected.
#[gpui::test(iterations = 2)]
fn a_pane_closed_and_reopened_after_a_disconnect_runs_on(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    for connecting in [false, true] {
        rig.disconnect(cx);
        rig.assert_disconnected(cx);
        close_the_tab(&mut rig, 1);
        if connecting {
            cx.update(|cx| RemoteLinks::engagement(cx, rig.host));
        }
        rig.win.vcx.dispatch_action(ReopenClosedTab);
        match connecting {
            true => rig
                .machine
                .wait_for(cx, "it is up", |_| rig.machine.attached() == [2]),
            false => assert_left_alone(&rig, cx),
        }

        rig.dial(cx);
        assert_shows(&rig, &PANES, cx);
        assert!(rig.machine.running().contains(&2));
    }
}

/// It is attached to twice then, and the first attach is back only now.
#[gpui::test(iterations = 2)]
fn a_pane_reopened_after_a_disconnect_outlives_the_attempt_from_before(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    open_slot(&rig.machine, &mut rig.win, Some(LATE));
    rig.step_until(cx, |_| rig.machine.attached().contains(&LATE));
    rig.disconnect(cx);
    close_the_tab(&mut rig, 2);
    rig.win
        .vcx
        .update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
    assert_eq!(slots(&rig, cx).len(), 1, "it is open again");
    rig.dial(cx);
    assert_shows(&rig, &[1, 2, LATE], cx);
    assert!(rig.machine.running().contains(&LATE));
}

/// Its window is closed instead, before the close of the tab got there. The
/// machine is connected again, for another one.
#[gpui::test]
fn a_pane_whose_window_is_closed_after_a_disconnect_outlives_it_too(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    open_slot(&rig.machine, &mut rig.win, Some(LATE));
    rig.step_until(cx, |_| rig.machine.attached().contains(&LATE));
    rig.disconnect(cx);
    close_the_tab(&mut rig, 2);
    cx.update(|cx| RemoteLinks::engagement(cx, rig.host));
    rig.win.vcx.update(|window, _| window.remove_window());
    rig.machine
        .wait_for(cx, "it is let go of", |_| rig.machine.attached().is_empty());
    assert!(rig.machine.running().contains(&LATE));
}

/// It gives the numbers its layout does not have to new panes, whoever wants
/// one. The supervisor puts the window up again as the layout is: with the tab
/// that was closed, and without one that was opened.
#[gpui::test(iterations = 2)]
fn a_restarted_server_is_asked_to_end_no_pane_of_the_one_before(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    open_slot(&rig.machine, &mut rig.win, Some(LATE));
    for (from_the_switcher, then) in [(false, &[1, 2, LATE][..]), (true, &[1, 2])] {
        assert_shows(&rig, &[1, 2, LATE], cx);
        if from_the_switcher {
            // As if it had come up since the last round of the supervisor.
            cx.update(|cx| cx.default_global::<RemoteLinks>().last_servers.clear());
        }
        rig.disconnect(cx);
        rig.assert_disconnected(cx);
        close_the_tab(&mut rig, 2);
        if !from_the_switcher {
            open_slot(&rig.machine, &mut rig.win, None);
        }
        restart_the_server(&rig, cx);
        connect_again(&rig, from_the_switcher, cx);
        assert_shows(&rig, then, cx);
        assert_eq!(rig.machine.running(), [1, 2, LATE]);
        rig.machine.wait_for(cx, "the layout is the window's", |_| {
            rig.machine.tab_of(LATE).is_some() == then.contains(&LATE)
        });
    }
}

/// Nor is it asked for a shell the one before had started for a slot.
#[gpui::test(iterations = 2)]
fn a_shell_kept_for_its_slot_is_started_anew_on_a_restarted_server(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    let slot = open_slot(&rig.machine, &mut rig.win, None);
    cx.update(|cx| {
        crate::ui::agent_launch::run_when_ready(&PaneSlot::Connecting(slot), "htop".into(), cx)
    });
    rig.step_until(cx, |_| rig.machine.running().contains(&STARTED));
    rig.disconnect(cx);
    assert_left_alone(&rig, cx);
    restart_the_server(&rig, cx);
    connect_again(&rig, true, cx);
    assert_shows(&rig, &[1, 2, STARTED + 1], cx);
    rig.machine.wait_for(cx, "it is typed", |_| {
        rig.machine.typed_into(STARTED + 1) == "htop\r"
    });
    assert_eq!(rig.machine.typed_into(STARTED), "");
}

/// The user changes the port of the machine before they connect to it again.
/// That is the way to a pane that had not come up as well, and to one to be
/// ended.
#[gpui::test(iterations = 2)]
fn what_waits_for_the_connection_goes_the_way_it_does(cx: &mut TestAppContext) {
    use crate::core::config::Config;
    let mut rig = rig(cx);
    rig.machine.open(rig.there, LATE);
    let mut profile = crate::core::ssh_profile::SshProfile::new("build box");
    profile.host = "build-box.example.com".into();
    profile.auth = crate::core::ssh_profile::AuthMode::Agent;
    let target = RemoteTarget::Profile { id: profile.id };
    rig.host = target.host_id();
    let mut view = WindowView::on_remote(RemoteRef::new(target, rig.there));
    (view.id, view.open) = (rig.here, true);
    cx.update(|cx| {
        cx.global_mut::<Config>().ssh_profiles = vec![profile];
        let (views, active) = (vec![view], None);
        WorkspaceStore::install_for_test(cx, WindowViews { views, active });
        let route = pane_workspace_for(cx, rig.here);
        for pane in panes_of(cx, rig.here) {
            pane.update(cx, |pane, _| pane.set_workspace(route.clone()));
        }
    });
    rig.dial(cx);
    rig.assert_attached(cx);
    Late::WaitsForItsRetry.then_disconnect(&mut rig, cx);
    rig.assert_disconnected(cx);
    close_the_tab(&mut rig, 1);
    let before = rig.machine.dialled_ports();
    assert!(before.iter().all(|port| *port == 22), "{before:?}");

    cx.update(|cx| cx.global_mut::<Config>().ssh_profiles[0].port = 2222);
    rig.dial(cx);
    assert_shows(&rig, &[1, LATE], cx);
    rig.machine
        .wait_for(cx, "it is ended", |_| rig.machine.running() == [1, LATE]);
    let since = rig.machine.dialled_ports().split_off(before.len());
    assert!(since.iter().all(|port| *port == 2222), "{since:?}");
}

/// An SSH tab of this computer's own is still up, whose pane goes by the same
/// number here.
#[gpui::test]
fn a_pane_here_does_not_keep_the_one_there_by_its_number(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    close_the_tab(&mut rig, 1);
    let app = rig.win.app.clone();
    let _quiet = rig.win.vcx.update(|window, cx| {
        let (here, quiet) = crate::terminal::view::quiet_test_pane(2, window, cx);
        let tab = Tab::new(Pane::leaf(PaneSlot::Ready(here)));
        app.update(cx, |app, _| app.tabs.push(tab));
        quiet
    });

    rig.dial(cx);
    rig.machine.wait_for(cx, "it is ended", |cx| {
        cx.update(pump_tick);
        rig.machine.running() == [1, LATE]
    });
}

/// The layout there still has the tab, which comes back with the workspace, be
/// it that a window on another machine is left or none at all.
#[gpui::test]
fn a_pane_closed_after_a_disconnect_runs_on_if_the_workspace_is_left(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    close_the_tab(&mut rig, 1);
    let on = (rig.host, rig.here);
    for others in [vec![view_elsewhere(rig.there)], Vec::new()] {
        for open in [false, true] {
            cx.update(|cx| {
                let mut views = WorkspaceStore::all(cx).views.clone();
                views.truncate(1);
                views[0].open = open;
                views.extend(others.clone());
                let active = None;
                WorkspaceStore::install_for_test(cx, WindowViews { views, active });
                pump_tick(cx);
            });
        }
        assert!(cx.update(|cx| cx.default_global::<RemoteLinks>().ends_due.is_empty()));
        let route = cx.update(|cx| pane_route_for(cx, rig.here));
        cx.update(|cx| RemoteLinks::end_panes(cx, on, route, vec![2]));
    }
}

/// Nobody knows of a shell that was started for the tab but the attempt.
#[gpui::test]
fn a_shell_whose_tab_is_closed_after_a_disconnect_is_ended_once_connected(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    open_slot(&rig.machine, &mut rig.win, None);
    rig.step_until(cx, |_| rig.machine.running().contains(&STARTED));
    rig.disconnect(cx);
    close_the_tab(&mut rig, 2);
    assert_left_alone(&rig, cx);
    assert!(rig.machine.running().contains(&STARTED));

    rig.dial(cx);
    assert_shows(&rig, &PANES, cx);
    rig.machine
        .wait_for(cx, "it is ended", |_| rig.machine.running() == [1, 2, LATE]);
}

/// The machine was to keep the tab for a reopen, and the close was still to be
/// sent when the user disconnected.
#[gpui::test]
fn a_close_the_machine_did_not_get_ends_no_pane_after_a_disconnect(cx: &mut TestAppContext) {
    use crate::ui::tree_sync::{Retiring, forget, prime_for_test, retire_tab};
    let rig = rig_with_a_late_pane(cx);
    let tab = tty7_core::core::machine::Tab::leaf(LATE);
    let retiring = Retiring {
        tab: tab.id,
        on: (rig.host, rig.here),
        panes: vec![LATE],
        route: cx.update(|cx| pane_route_for(cx, rig.here)),
        coming: Vec::new(),
    };
    cx.update(|cx| {
        prime_for_test(cx, rig.here, vec![tab.clone()]);
        crate::ui::tree_sync::intend_close(cx, rig.here, tab.id);
        retire_tab(cx, rig.here, retiring);
        let app = rig.win.app.clone();
        app.update(cx, |app, cx| crate::ui::tree_sync::sync_window(app, cx));
        assert!(!crate::ui::tree_sync::queued_for_test(cx, rig.here).is_empty());
    });
    rig.disconnect(cx);
    cx.update(|cx| forget(cx, rig.here));
    assert_left_alone(&rig, cx);
    assert!(rig.machine.running().contains(&LATE));

    rig.dial(cx);
    rig.machine.wait_for(cx, "it is ended", |cx| {
        cx.update(pump_tick);
        !rig.machine.running().contains(&LATE)
    });
}

/// Reopens in `win` a tab whose pane, over by now, had an agent in `ran_in`.
fn reopen_with_an_agent(win: &mut Win, ran_in: Option<PathBuf>) {
    let SessionPane::Leaf { pane_id, .. } = layout_of(LATE) else {
        unreachable!()
    };
    let app = win.app.clone();
    win.vcx.update(|window, cx| {
        window.clear_notifications(cx);
        app.update(cx, |app, _| {
            app.closed.push(SessionTab {
                name: None,
                pane: SessionPane::Leaf {
                    cwd: ran_in,
                    pane_id,
                    shell: None,
                    ssh: None,
                    agent: Some(CLIAgent::Claude),
                    agent_session_id: Some("sid".into()),
                    agent_launch_argv: None,
                },
                group: None,
                last_auto: None,
                tree_id: None,
                hibernated: false,
                asleep_view: None,
            })
        })
    });
    // Only that: what comes of it takes its time.
    win.vcx
        .update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
}

/// Everything typed so far into `shell`, which is in `win`.
fn typed_by_now(
    machine: &FakeMachine,
    win: &mut Win,
    shell: u64,
    cx: &mut TestAppContext,
) -> String {
    let app = win.app.clone();
    win.vcx.update(|_, cx| {
        let app = app.read(cx);
        let mut leaves = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let view = leaves.find_map(|leaf| match leaf {
            PaneSlot::Ready(view) => Some(view).filter(|view| view.read(cx).pane_id == shell),
            PaneSlot::Connecting(_) => None,
        });
        let view = view.expect("the shell is there");
        // What went before it is there when this is.
        view.read(cx).run_command_line("true");
    });
    let mut typed = String::new();
    machine.wait_for(cx, "typed", |_| {
        typed = machine.typed_into(shell);
        typed.ends_with("true\r")
    });
    typed.truncate(typed.len() - "true\r".len());
    typed
}

/// The shell in place of a pane that is over starts in the home directory when
/// the pane's own is gone. An agent has no business there, and would ask whether
/// it may read all of it. So in a window on a machine and in one on this computer.
#[gpui::test]
fn an_agent_is_not_resumed_when_its_directory_is_gone(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.machine.refuse_attaches_to(LATE);
    let dir = tempfile::tempdir().unwrap();
    let (there, gone) = (dir.path().to_path_buf(), dir.path().join("gone"));
    let mut here = open_window(cx);
    let mut shell = STARTED;
    for win in [&mut rig.win, &mut here] {
        for (ran_in, resumed) in [
            (Some(there.clone()), true),
            (Some(gone.clone()), false),
            (None, true),
        ] {
            reopen_with_an_agent(win, ran_in.clone());
            rig.machine.wait_for(cx, "the shell is there", |cx| {
                let app = win
                    .app
                    .read_with(cx, |app, _| app.tabs[app.active].pane.leaves());
                rig.machine.attached().contains(&shell) && matches!(app[..], [PaneSlot::Ready(_)])
            });
            let typed = typed_by_now(&rig.machine, win, shell, cx);
            let told = win.vcx.update(|window, cx| window.notifications(cx).len());
            let as_wanted = match resumed {
                true => typed.starts_with("claude --resume sid") && told == 0,
                false => typed.is_empty() && told == 1,
            };
            assert!(as_wanted, "{ran_in:?}: typed {typed:?}, {told} notices");
            shell += 1;
        }
    }

    // Nobody knows whether it is gone.
    rig.machine.cut_before_answering("stat");
    reopen_with_an_agent(&mut rig.win, Some(gone));
    rig.machine.wait_for(cx, "typed all the same", |_| {
        rig.machine.typed_into(shell) == "claude --resume sid\r"
    });
}

/// No shell is started before it is known, so none is left without its agent if
/// they disconnect before that.
#[gpui::test]
fn an_agent_is_resumed_after_a_disconnect_while_its_directory_is_looked_for(
    cx: &mut TestAppContext,
) {
    let mut rig = rig_with_a_late_pane(cx);
    rig.machine.refuse_attaches_to(LATE);
    let dir = tempfile::tempdir().unwrap();
    let before = rig.machine.asked().len();
    rig.end_before_answering("stat", cx);
    reopen_with_an_agent(&mut rig.win, Some(dir.path().into()));
    rig.step_until(cx, |_| times(&rig, "stat", before) == 1);
    assert_eq!(times(&rig, "spawn", before), 0);
    // They are at another tab: a window with a slot in front keeps the link up.
    rig.win
        .vcx
        .update(|window, cx| window.dispatch_action(Box::new(ActivateTab1), cx));
    rig.disconnect(cx);
    assert_left_alone(&rig, cx);
    assert_eq!(rig.machine.typed_into(STARTED), "");

    rig.dial(cx);
    assert_shows(&rig, &[1, 2, STARTED], cx);
    rig.machine.wait_for(cx, "it is typed", |_| {
        rig.machine.typed_into(STARTED) == "claude --resume sid\r"
    });
}

/// The user disconnects once the shell is up, which waits for its slot then. So
/// does one that takes its place because the server was restarted.
#[gpui::test]
fn an_agent_is_not_resumed_in_a_shell_that_waited_for_its_slot(cx: &mut TestAppContext) {
    let gone = tempfile::tempdir().unwrap().path().join("gone");
    let mut rig = rig_with_a_late_pane(cx);
    rig.machine.refuse_attaches_to(LATE);
    let mut left = PANES.to_vec();
    for (started, restarted, shell) in [(STARTED, false, STARTED), (STARTED + 1, true, STARTED + 2)]
    {
        reopen_with_an_agent(&mut rig.win, Some(gone.clone()));
        rig.step_until(cx, |_| rig.machine.running().contains(&started));
        rig.win
            .vcx
            .update(|window, cx| window.dispatch_action(Box::new(ActivateTab1), cx));
        rig.disconnect(cx);
        assert_left_alone(&rig, cx);
        if restarted {
            restart_the_server(&rig, cx);
        }
        connect_again(&rig, true, cx);
        left.push(shell);
        assert_shows(&rig, &left, cx);
        let typed = typed_by_now(&rig.machine, &mut rig.win, shell, cx);
        assert_eq!(typed, "", "restarted: {restarted}");
    }
}

/// The user has turned that off, and has their shell without the wait.
#[gpui::test]
fn no_directory_is_looked_for_if_agents_are_not_resumed(cx: &mut TestAppContext) {
    let mut rig = rig_with_a_late_pane(cx);
    cx.update(|cx| {
        cx.global_mut::<crate::core::config::Config>()
            .restore_agent_sessions = false
    });
    rig.machine.refuse_attaches_to(LATE);
    let before = rig.machine.asked().len();
    reopen_with_an_agent(&mut rig.win, Some("/gone".into()));
    assert_shows(&rig, &[1, 2, STARTED], cx);
    // The window looks at the pane's directory once it has the pane.
    let asked = rig.machine.asked().split_off(before);
    let until_it_starts: Vec<_> = asked.iter().take_while(|asked| *asked != "spawn").collect();
    assert_eq!(
        until_it_starts,
        ["pane_route", "refuse", "pane_route"],
        "{asked:?}"
    );
    assert_eq!(typed_by_now(&rig.machine, &mut rig.win, STARTED, cx), "");
}
