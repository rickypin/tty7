//! Disconnect holds, whatever was on its way to the machine when it was asked
//! for, and so does the connect that comes after it.

use gpui::TestAppContext;

use super::*;
use crate::ui::app::quit_gpui_tests::{Win, launch, open_window};
use crate::ui::fake_machine::FakeMachine;

mod moved_on;
mod pending;

/// On screen, and in a tab behind it.
const PANES: [u64; 2] = [1, 2];

/// A window on a workspace of a machine nobody has connected to yet.
struct Rig {
    machine: FakeMachine,
    host: HostId,
    /// The workspace by the id it has on the machine, and by the one it has here.
    there: WorkspaceId,
    here: WorkspaceId,
    win: Win,
}

fn rig(cx: &mut TestAppContext) -> Rig {
    launch(cx, false);
    let machine = FakeMachine::new();
    let there = machine.workspace(&PANES);
    let (win, here) = machine.window_on(cx, there, &PANES);
    Rig {
        machine,
        host: FakeMachine::target().host_id(),
        there,
        here,
        win,
    }
}

fn build_box() -> HostChoice {
    HostChoice {
        target: FakeMachine::target(),
        label: "build box".into(),
        detail: String::new(),
    }
}

impl Rig {
    fn status(&self, cx: &mut TestAppContext) -> Option<RemoteStatus> {
        cx.update(|cx| RemoteLinks::status_of(cx, self.here))
    }

    /// The supervisor sends a dial out, which has not been anywhere yet.
    fn dial(&self, cx: &mut TestAppContext) {
        cx.update(|cx| {
            RemoteLinks::retry_now(cx, self.here);
            pump_tick(cx);
            assert!(self.is_dialling(cx), "a dial is on its way");
        });
    }

    fn is_dialling(&self, cx: &mut gpui::App) -> bool {
        let links = cx.default_global::<RemoteLinks>();
        links.machines.get(&self.host).is_some_and(|l| l.attempting)
    }

    /// Runs one piece of work at a time, to stop right where `done` is.
    fn step_until(&self, cx: &mut TestAppContext, done: impl Fn(&mut gpui::App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cx.update(|cx| done(cx)) {
            assert!(Instant::now() < deadline, "it never gets there");
            cx.background_executor.tick();
        }
    }

    /// Connects from the switcher of `win`, up to where the dial is out.
    fn connect_from(&self, win: &Win, cx: &mut TestAppContext) {
        cx.update(|cx| {
            win.app
                .update(cx, |app, cx| app.connect_to_host(build_box(), cx))
        });
    }

    /// What a disconnect does first of all, at a moment at which this thread
    /// waits for the machine.
    fn end_before_answering(&self, what: &'static str, cx: &mut TestAppContext) {
        let engagement = cx.update(|cx| RemoteLinks::engagement(cx, self.host));
        self.machine
            .before_answering(what, move || engagement.end());
    }

    fn disconnect(&self, cx: &mut TestAppContext) {
        cx.update(|cx| RemoteLinks::disconnect(cx, self.host));
    }

    #[track_caller]
    fn assert_disconnected(&self, cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(pump_tick);
        }
        assert_eq!(self.status(cx), Some(RemoteStatus::Disconnected));
        assert!(cx.update(|cx| remote_connect::HostLinks::get(cx, self.host).is_none()));
        let hung_up = "the connections nobody wants are closed";
        let m = &self.machine;
        m.wait_for(cx, hung_up, |_| m.links() == 0 && m.attached().is_empty());
        for pane in cx.update(|cx| panes_of(cx, self.here)) {
            assert!(pane.read_with(cx, |pane, _| pane.wants_relink()));
        }
    }

    /// Connected, by one link, with its panes, and looked after.
    #[track_caller]
    fn assert_connected(&self, cx: &mut TestAppContext) {
        self.assert_attached(cx);
        self.machine.cut_links();
        self.step_until(cx, |cx| !link_is_live(cx, self.host));
        cx.update(pump_tick);
        let after = self.status(cx);
        assert!(
            matches!(after, Some(RemoteStatus::Reconnecting { .. })),
            "a lost link is noticed: {after:?}"
        );
        self.dial(cx);
        self.assert_attached(cx);
    }

    #[track_caller]
    fn assert_attached(&self, cx: &mut TestAppContext) {
        let us = remote_connect::client_hostname();
        let m = &self.machine;
        m.wait_for(cx, "connected", |cx| {
            // The back wave waits on a clock of its own.
            cx.executor().advance_clock(FRONT_WAVE_POLL);
            cx.update(pump_tick);
            let mut attached = m.attached();
            attached.sort_unstable();
            m.links() == 1 && attached == PANES && m.holder(self.there).as_ref() == Some(&us)
        });
        assert_eq!(self.status(cx), Some(RemoteStatus::Attached));
        assert!(!cx.update(|cx| self.is_dialling(cx)));
    }
}

/// The dial reaches the machine only after the user has disconnected from it.
#[gpui::test(iterations = 4)]
fn a_dial_does_not_undo_the_disconnect_it_was_out_for(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let other = rig.machine.taken_by("laptop", rig.there);
    rig.dial(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    assert_eq!(rig.machine.routes(), 1, "the dial did get there");
    assert_eq!(
        rig.machine.holder(rig.there).as_deref(),
        Some("laptop"),
        "and took the workspace from nobody"
    );
    drop(other);

    rig.dial(cx);
    rig.assert_connected(cx);
}

/// It was connected already, and nobody here had heard of it yet.
#[gpui::test(iterations = 4)]
fn what_a_dial_brings_back_after_a_disconnect_is_let_go_of(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.step_until(cx, |_| rig.machine.links() == 1);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);

    rig.dial(cx);
    rig.assert_connected(cx);
}

/// A dial that comes back with nothing has nothing to say about a machine
/// the user has disconnected from.
#[gpui::test]
fn a_dial_that_fails_after_a_disconnect_is_not_reported(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.machine.refuse_the_next("no route to host");
    rig.dial(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    assert_eq!(rig.machine.routes(), 1);
}

/// Both dials are out at once, and end in either order.
#[gpui::test(iterations = 20)]
fn connecting_again_is_not_answered_by_the_dial_before_it(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.disconnect(cx);
    rig.dial(cx);
    rig.assert_connected(cx);
}

/// The old dial found out that it is not wanted there, which parks a machine
/// until the user asks for it; here the user already has.
#[gpui::test(iterations = 20)]
fn connecting_again_is_not_parked_by_the_dial_before_it(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.machine
        .refuse_the_next(crate::daemon::ssh::AUTH_DECLINED);
    rig.dial(cx);
    rig.step_until(cx, |_| rig.machine.routes() == 1);
    rig.disconnect(cx);
    rig.dial(cx);
    rig.assert_connected(cx);
}

/// The connect of one window is over with the disconnect of another, and
/// works again when asked for again.
#[gpui::test(iterations = 4)]
fn a_disconnect_calls_off_the_connect_of_another_window(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let other = open_window(cx);
    rig.connect_from(&other, cx);
    rig.disconnect(cx);
    assert!(other.app.read_with(cx, |app, _| app.connect.is_none()));
    rig.assert_disconnected(cx);

    rig.connect_from(&other, cx);
    rig.disconnect(cx);
    rig.connect_from(&other, cx);
    rig.assert_connected(cx);
}

/// Both are of one window, which shows how its connect went.
#[gpui::test(iterations = 4)]
fn a_connect_is_not_answered_by_the_one_a_disconnect_ended(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let other = open_window(cx);
    rig.machine.refuse_the_next("no route to host");
    rig.connect_from(&other, cx);
    rig.step_until(cx, |_| rig.machine.routes() == 1);
    rig.disconnect(cx);
    rig.connect_from(&other, cx);
    cx.run_until_parked();
    assert!(other.app.read_with(cx, |app, _| app.connect.is_none()));
    rig.assert_connected(cx);
}

/// Nobody had a workspace of the machine in a window when it was disconnected.
#[gpui::test]
fn a_workspace_opened_after_a_disconnect_connects_again(cx: &mut TestAppContext) {
    launch(cx, false);
    let machine = FakeMachine::new();
    let there = machine.workspace(&PANES);
    let host = FakeMachine::target().host_id();
    let asking = open_window(cx);
    cx.update(|cx| WorkspaceStore::install_for_test(cx, Default::default()));
    asking
        .app
        .update(cx, |app, cx| app.connect_to_host(build_box(), cx));
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(link_is_live(cx, host));
        RemoteLinks::disconnect(cx, host);
        assert!(!link_is_live(cx, host));
    });

    let (win, here) = machine.window_on(cx, there, &PANES);
    let rig = Rig {
        machine,
        host,
        there,
        here,
        win,
    };
    cx.update(|cx| RemoteLinks::supervise(cx, here));
    rig.assert_attached(cx);
}

/// A connect ended elsewhere takes along what it left waiting in this window,
/// a create the server over there was too old for among it.
#[gpui::test]
fn a_disconnect_calls_off_the_creates_of_another_window(cx: &mut TestAppContext) {
    use crate::ui::switcher::PendingCreate;
    let rig = rig(cx);
    let other = open_window(cx);
    let on = |target| Some(PendingCreate { target, name: None });
    let elsewhere = RemoteTarget::Wsl {
        distro: "other-box".into(),
    };
    for (pending, parked) in [
        (FakeMachine::target(), elsewhere.clone()),
        (elsewhere.clone(), FakeMachine::target()),
    ] {
        other.app.update(cx, |app, _| {
            app.connect = Some(ConnectFlow::Failed {
                choice: build_box(),
                error: "too old".into(),
            });
            app.pending_create = on(pending);
            app.parked_create = on(parked);
        });
        rig.disconnect(cx);
        other.app.read_with(cx, |app, _| {
            assert!(app.connect.is_none());
            let creates = [&app.pending_create, &app.parked_create];
            let left: Vec<_> = creates.into_iter().flatten().map(|c| &c.target).collect();
            assert_eq!(left, [&elsewhere], "only the other machine's");
        });
    }
}

/// A link that is up has the workspace asked for over it, for a window that has
/// just opened it, which takes it from whoever has it.
fn attach_from_the_pump(
    cx: &mut TestAppContext,
) -> (Rig, tty7_core::daemon::control::ControlClient) {
    let rig = rig(cx);
    let other = rig.machine.taken_by("laptop", rig.there);
    let win = open_window(cx);
    rig.connect_from(&win, cx);
    cx.run_until_parked();
    cx.update(|cx| {
        pump_tick(cx);
        let links = cx.default_global::<RemoteLinks>();
        assert!(links.attaching.contains(&rig.here), "it is asked for");
    });
    (rig, other)
}

/// The disconnect comes before it is sent, or before the answer is in.
#[gpui::test]
fn a_disconnect_ends_the_attach_that_was_out(cx: &mut TestAppContext) {
    let (rig, _other) = attach_from_the_pump(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    assert_eq!(rig.machine.holder(rig.there).as_deref(), Some("laptop"));
    assert!(!rig.machine.asked().contains(&"workspace_attach".into()));
}

#[gpui::test]
fn the_answer_to_an_attach_comes_to_nothing_after_a_disconnect(cx: &mut TestAppContext) {
    let (rig, _other) = attach_from_the_pump(cx);
    rig.step_until(cx, |_| {
        rig.machine.asked().contains(&"workspace_attach".into())
    });
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
}

/// A workspace that was held before is looked at first, and the user
/// disconnects while the machine says who has it.
#[gpui::test]
fn a_disconnect_ends_the_attach_that_waits_for_the_holder(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.assert_attached(cx);
    rig.machine.cut_links();
    rig.step_until(cx, |cx| !link_is_live(cx, rig.host));
    let before = rig.machine.asked().len();
    rig.dial(cx);
    rig.end_before_answering("workspace_tree", cx);
    cx.run_until_parked();
    let asked = rig.machine.asked().split_off(before);
    assert!(asked.contains(&"workspace_tree".into()), "{asked:?}");
    assert!(!asked.contains(&"workspace_attach".into()), "{asked:?}");
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
}

/// An attach takes the pane from whoever has it, who may be this client again,
/// connected anew while the way there was still being dialled.
#[track_caller]
fn assert_no_pane_was_taken(rig: &Rig, cx: &mut TestAppContext) {
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    let asked = rig.machine.asked();
    assert!(asked.contains(&"pane_route".into()), "{asked:?}");
    assert!(!asked.iter().any(|a| a.starts_with("attach")), "{asked:?}");
}

#[gpui::test]
fn a_relink_that_gets_through_after_a_disconnect_takes_no_pane(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.step_until(cx, |cx| !rig.is_dialling(cx));
    rig.end_before_answering("pane_route", cx);
    cx.run_until_parked();
    assert_no_pane_was_taken(&rig, cx);
}

#[gpui::test]
fn a_single_panes_relink_that_gets_through_after_a_disconnect_takes_no_pane(
    cx: &mut TestAppContext,
) {
    let rig = rig(cx);
    let win = open_window(cx);
    rig.disconnect(cx);
    rig.connect_from(&win, cx);
    cx.run_until_parked();
    rig.end_before_answering("pane_route", cx);
    rig.step_until(cx, |cx| {
        pump_tick(cx);
        rig.machine.asked().contains(&"pane_route".into())
    });
    cx.run_until_parked();
    assert_no_pane_was_taken(&rig, cx);
}

/// The panes follow the link, over streams of their own.
#[gpui::test(iterations = 8)]
fn a_disconnect_ends_the_relinks_that_were_out(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.step_until(cx, |cx| !rig.is_dialling(cx));
    rig.disconnect(cx);
    rig.assert_disconnected(cx);

    // The pane on screen is back, and the one behind it waits for its turn.
    rig.dial(cx);
    rig.step_until(cx, |_| !rig.machine.attached().is_empty());
    let routes = rig.machine.routes();
    rig.disconnect(cx);
    cx.run_until_parked();
    cx.executor().advance_clock(FRONT_WAVE_HEAD_START);
    rig.assert_disconnected(cx);
    assert_eq!(rig.machine.routes(), routes, "its turn has passed");

    rig.dial(cx);
    rig.assert_connected(cx);
}

/// The same for panes asked back one by one, the link being up already.
#[gpui::test]
fn a_disconnect_ends_the_relinks_of_single_panes(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let win = open_window(cx);
    let relink = |cx: &mut TestAppContext| {
        rig.disconnect(cx);
        rig.connect_from(&win, cx);
        cx.run_until_parked();
        rig.step_until(cx, |cx| {
            pump_tick(cx);
            let links = cx.default_global::<RemoteLinks>();
            links
                .pane_retries
                .get(&rig.here)
                .is_some_and(|r| r.inflight)
        });
    };
    relink(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);

    // One is back, and nobody here had heard of it yet.
    relink(cx);
    rig.step_until(cx, |_| !rig.machine.attached().is_empty());
    rig.disconnect(cx);
    rig.assert_disconnected(cx);

    rig.connect_from(&win, cx);
    rig.assert_connected(cx);
}

/// Connected again by the switcher, not by the supervisor, the window has its
/// panes back all the same.
#[gpui::test]
fn connecting_again_from_the_switcher_brings_the_panes_back(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let win = open_window(cx);
    rig.dial(cx);
    rig.assert_attached(cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);

    rig.connect_from(&win, cx);
    rig.assert_connected(cx);
}

/// An SSH pane of the machine's own is one of its panes: it goes with them, and
/// it is asked of the machine again with them.
#[gpui::test]
fn an_ssh_pane_of_the_machines_goes_and_comes_back_with_its_shells(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let [_, ssh] = PANES;
    rig.machine.connects(ssh, "web.example.com");
    rig.dial(cx);
    rig.assert_attached(cx);
    let is_ssh = |cx: &mut TestAppContext| {
        let pane = cx.update(|cx| panes_of(cx, rig.here)).remove(1);
        pane.read_with(cx, |pane, _| pane.is_ssh_of_its_machine())
    };
    rig.machine.wait_for(cx, "it is known for one", is_ssh);

    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    let win = open_window(cx);
    rig.connect_from(&win, cx);
    rig.assert_connected(cx);
    assert!(is_ssh(cx));
}

/// A server that is replaced takes the link with it, which is mended once the
/// new one is up, unless the user has disconnected meanwhile.
#[gpui::test]
fn a_restarted_server_is_not_connected_to_after_a_disconnect(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let app = rig.win.app.clone();
    for replace in [false, true] {
        rig.dial(cx);
        rig.assert_attached(cx);
        let routes = rig.machine.routes();
        rig.win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let (target, label) = (FakeMachine::target(), "build box".to_string());
                match replace {
                    true => app.replace_remote_server(target, label, false, window, cx),
                    false => app.restart_remote_server(target, label, window, cx),
                }
            })
        });
        rig.disconnect(cx);
        rig.assert_disconnected(cx);
        assert_eq!(
            rig.machine.routes(),
            routes + 1,
            "the restart was asked for"
        );
    }

    // Asked of a machine that is not connected, it connects to it.
    rig.win.vcx.update(|window, cx| {
        let (target, label) = (FakeMachine::target(), "build box".to_string());
        app.update(cx, |app, cx| {
            app.restart_remote_server(target, label, window, cx)
        })
    });
    rig.assert_attached(cx);
}

/// The restart can be through only after the user has disconnected and connected
/// again, and that link is not its to replace.
#[gpui::test(iterations = 20)]
fn a_restart_leaves_the_link_of_a_later_connect_alone(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let app = rig.win.app.clone();
    let other = open_window(cx);
    for replace in [false, true] {
        rig.dial(cx);
        rig.assert_attached(cx);
        let routes = rig.machine.routes();
        rig.win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let (target, label) = (FakeMachine::target(), "build box".to_string());
                match replace {
                    true => app.replace_remote_server(target, label, false, window, cx),
                    false => app.restart_remote_server(target, label, window, cx),
                }
            })
        });
        rig.disconnect(cx);
        rig.connect_from(&other, cx);
        rig.step_until(cx, |cx| link_is_live(cx, rig.host));
        let link = cx.update(|cx| {
            let link = remote_connect::HostLinks::get(cx, rig.host);
            Arc::downgrade(&link.expect("connected again"))
        });
        cx.run_until_parked();
        assert_eq!(rig.machine.routes(), routes + 2, "both went there");
        rig.assert_attached(cx);
        assert!(link.upgrade().is_some(), "connected by another link");
        rig.disconnect(cx);
        rig.assert_disconnected(cx);
    }
}
