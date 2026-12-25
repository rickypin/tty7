//! tty7-kut.44. A connect that comes back once its window has gone on to
//! something else is still the connect to that machine.

use super::*;
use crate::ui::switcher::PendingCreate;

fn other_box() -> HostChoice {
    HostChoice {
        target: RemoteTarget::Wsl {
            distro: "other-box".into(),
        },
        label: "other box".into(),
        detail: String::new(),
    }
}

/// The user clicks Connect at another machine, or goes to another workspace.
const GOES_ON_TO: [fn() -> Option<ConnectFlow>; 2] = [
    || {
        Some(ConnectFlow::Connecting {
            choice: other_box(),
        })
    },
    || None,
];

/// Another window than that of `rig` asks to connect to the machine, and goes on.
fn connect_and_go_on(rig: &Rig, to: fn() -> Option<ConnectFlow>, cx: &mut TestAppContext) -> Win {
    let win = open_window(cx);
    rig.connect_from(&win, cx);
    win.app.update(cx, |app, _| app.connect = to());
    win
}

#[track_caller]
fn assert_still_at(win: &Win, to: fn() -> Option<ConnectFlow>, cx: &mut TestAppContext) {
    let at = |flow: Option<&ConnectFlow>| match flow {
        Some(ConnectFlow::Connecting { choice }) => Some(choice.target.clone()),
        Some(ConnectFlow::Failed { choice, error }) => panic!("{}: {error}", choice.label),
        None => None,
    };
    let now = win.app.read_with(cx, |app, _| at(app.connect.as_ref()));
    assert_eq!(now, at(to().as_ref()));
}

/// The workspaces of `target` this client knows of.
fn known_on(target: &RemoteTarget, cx: &mut TestAppContext) -> Vec<WorkspaceId> {
    cx.update(|cx| {
        let views = &WorkspaceStore::all(cx).views;
        let on = views.iter().filter_map(|view| view.host.as_ref());
        on.filter(|on| &on.target == target)
            .map(|on| on.workspace)
            .collect()
    })
}

#[gpui::test]
fn the_machine_is_connected_and_its_list_is_its_own(cx: &mut TestAppContext) {
    for to in GOES_ON_TO {
        let rig = rig(cx);
        let second = rig.machine.workspace(&[]);
        let elsewhere = WorkspaceId::new();
        let listing = [(elsewhere, "elsewhere".to_string(), 1)];
        cx.update(|cx| WorkspaceStore::sync_remote(cx, &other_box().target, &listing));

        // Its panes are to be asked for again once it is connected.
        rig.disconnect(cx);
        let win = connect_and_go_on(&rig, to, cx);
        cx.run_until_parked();

        assert_still_at(&win, to, cx);
        assert_eq!(known_on(&other_box().target, cx), [elsewhere]);
        assert_eq!(
            known_on(&FakeMachine::target(), cx),
            [rig.there, second],
            "both are in the list"
        );
        win.app.read_with(cx, |app, _| {
            let on: Vec<_> = app.host_snapshots.values().map(|s| &s.target).collect();
            assert_eq!(on, [&FakeMachine::target()]);
        });
        rig.assert_connected(cx);
    }
}

#[gpui::test]
fn the_create_that_waited_for_it_runs(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let win = connect_and_go_on(&rig, GOES_ON_TO[0], cx);
    win.app.update(cx, |app, _| {
        app.pending_create = Some(PendingCreate {
            target: FakeMachine::target(),
            name: Some("deploy".into()),
        })
    });
    cx.run_until_parked();
    let on = cx.update(|cx| {
        let workspace = win.app.read(cx).workspace;
        WorkspaceStore::remote_ref(cx, workspace).expect("it is on a machine")
    });
    assert_eq!(on.target, FakeMachine::target());
    let m = &rig.machine;
    m.wait_for(cx, "it is there by its name", |_| {
        m.name(on.workspace).as_deref() == Some("deploy")
    });
}

/// The switcher says so next to that machine, and nothing waits for it.
#[gpui::test]
fn a_failure_is_that_machines_alone(cx: &mut TestAppContext) {
    let on = |target| Some(PendingCreate { target, name: None });
    for to in GOES_ON_TO {
        let rig = rig(cx);
        rig.machine.refuse_the_next("no route to host");
        let win = connect_and_go_on(&rig, to, cx);
        win.app
            .update(cx, |app, _| app.pending_create = on(FakeMachine::target()));
        cx.run_until_parked();

        assert_still_at(&win, to, cx);
        win.app.read_with(cx, |app, _| {
            assert!(app.pending_create.is_none() && app.parked_create.is_none());
            let errors: Vec<_> = app.remote_host_errors.iter().collect();
            let [(machine, (_, error))] = errors[..] else {
                panic!("{errors:?}");
            };
            assert_eq!(*machine, FakeMachine::target().to_string());
            assert!(error.contains("no route to host"), "{error}");
        });

        // What is asked of the other machine goes on waiting for it.
        rig.machine.refuse_the_next("no route to host");
        let win = connect_and_go_on(&rig, to, cx);
        win.app
            .update(cx, |app, _| app.pending_create = on(other_box().target));
        cx.run_until_parked();
        assert!(win.app.read_with(cx, |app, _| app.pending_create.is_some()));
    }
}

/// Asked to connect to it, to the other one, and to it again, with both out at
/// once, which end in either order. One is refused.
#[gpui::test(iterations = 20)]
fn of_two_connects_the_one_that_gets_through_counts(cx: &mut TestAppContext) {
    for to in GOES_ON_TO {
        let rig = rig(cx);
        rig.disconnect(cx);
        rig.machine.refuse_the_next("no route to host");
        let win = connect_and_go_on(&rig, to, cx);
        rig.connect_from(&win, cx);
        win.app.update(cx, |app, _| app.connect = to());
        cx.run_until_parked();

        assert_eq!(rig.machine.routes(), 2);
        assert_still_at(&win, to, cx);
        let errors = win
            .app
            .read_with(cx, |app, _| app.remote_host_errors.clone());
        assert!(errors.is_empty(), "{errors:?}");
        rig.assert_connected(cx);
    }
}

/// The link is there for all windows, also for the one whose own connect failed.
/// Nobody looks after a machine with no workspace open.
#[gpui::test]
fn a_connect_from_another_window_ends_the_complaint(cx: &mut TestAppContext) {
    launch(cx, false);
    let machine = FakeMachine::new();
    let [first, second] = [open_window(cx), open_window(cx)];
    let connect = |win: &Win, cx: &mut TestAppContext| {
        win.app
            .update(cx, |app, cx| app.connect_to_host(build_box(), cx))
    };
    machine.refuse_the_next("no route to host");
    connect(&first, cx);
    first.app.update(cx, |app, _| app.connect = GOES_ON_TO[0]());
    cx.run_until_parked();
    let complains = |cx: &mut TestAppContext| {
        let errors = |app: &Tty7App, _: &gpui::App| app.remote_host_errors.len();
        first.app.read_with(cx, errors) > 0
    };
    assert!(complains(cx));

    connect(&second, cx);
    cx.run_until_parked();
    assert!(cx.update(|cx| link_is_live(cx, FakeMachine::target().host_id())));
    assert!(!complains(cx));
}

/// The supervisor was faster. The machine lets go of what a link holds when the
/// link closes, so that is not replaced by the one that comes second.
#[gpui::test]
fn a_link_that_is_up_stays(cx: &mut TestAppContext) {
    let rig = rig(cx);
    rig.dial(cx);
    rig.assert_attached(cx);
    let link = cx.update(|cx| {
        let link = remote_connect::HostLinks::get(cx, rig.host);
        Arc::downgrade(&link.expect("connected"))
    });
    let routes = rig.machine.routes();
    let win = open_window(cx);
    rig.connect_from(&win, cx);
    cx.run_until_parked();
    assert_eq!(rig.machine.routes(), routes + 1, "it did get there");
    assert!(win.app.read_with(cx, |app, _| app.connect.is_none()));
    assert!(link.upgrade().is_some(), "connected by another link");
    rig.assert_connected(cx);
}

#[gpui::test(iterations = 4)]
fn a_disconnect_ends_it_all_the_same(cx: &mut TestAppContext) {
    let rig = rig(cx);
    let win = connect_and_go_on(&rig, GOES_ON_TO[0], cx);
    rig.disconnect(cx);
    rig.assert_disconnected(cx);
    assert_still_at(&win, GOES_ON_TO[0], cx);
}
