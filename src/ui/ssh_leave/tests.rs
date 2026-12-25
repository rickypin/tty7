use crate::core::config::Config;
use crate::core::session::{
    HostId, RemoteRef, RemoteTarget, Session, SessionPane, SessionTab, SshPane, WindowView,
    WindowViews, WorkspaceId, WorkspaceStore,
};
use crate::daemon::protocol::{DaemonMsg, NativeSshSpec, RemoteContext, RemoteKind};
use crate::terminal::LocalPane;
use crate::terminal::view::{quiet_test_pane, quiet_test_ssh_pane, quiet_test_ssh_pane_with};
use crate::ui::app::Tab;
use crate::ui::app::quit_gpui_tests::{Win, launch, left, open_window};
use crate::ui::app::unplaced_pane_gpui_tests::FakeDaemon;
use crate::ui::code_editor::AfterUnsaved;
use crate::ui::i18n::{L10nKey, t};
use crate::ui::machine_mirror::MachineMirrors;
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::tab_sidebar::was_placed_by_hand;
use crate::ui::windows::{ServerAtQuit, WindowRegistry};
use gpui::{Focusable as _, TestAppContext, px, size};
use std::path::Path;
use std::time::{Duration, Instant};
use tty7_core::core::group_key::PinnedGroup;
use tty7_core::core::machine::{self, LayoutDelta, TabId};

type Stream = crate::daemon::transport::Stream;

const SSH: u64 = 4300;
const MORE: u64 = 4301;

const END: &str = "End and Continue";
const CANCEL: &str = "Cancel";

fn box_of_its_own() -> RemoteTarget {
    RemoteTarget::Alias {
        alias: "tty7-test-ssh-leave".into(),
    }
}

/// Windows with a quiet tab each, the ones in `remote` on workspaces of
/// another machine.
fn windows<const N: usize>(cx: &mut TestAppContext, remote: [bool; N]) -> [Win; N] {
    windows_editing(cx, remote, [false; N])
}

/// The same, with an unsaved file in the ones in `editing`: a file of this
/// computer, for want of another one to have it on.
fn windows_editing<const N: usize>(
    cx: &mut TestAppContext,
    remote: [bool; N],
    editing: [bool; N],
) -> [Win; N] {
    let mut wins = remote.map(|_| open_window(cx));
    for (win, _) in wins.iter_mut().zip(editing).filter(|(_, editing)| *editing) {
        win.edit(None);
    }
    let views = wins.iter().zip(remote).map(|(win, remote)| {
        let view = match remote {
            true => WindowView::on_remote(RemoteRef::new(box_of_its_own(), WorkspaceId::new())),
            false => WindowView::default(),
        };
        WindowView {
            id: workspace_of(win),
            open: true,
            ..view
        }
    });
    let views = WindowViews {
        views: views.collect(),
        active: None,
    };
    cx.update(|cx| WorkspaceStore::install_for_test(cx, views));
    for win in &mut wins {
        win.app.update_in(&mut win.vcx, |app, _, cx| {
            let on = app.window_workspace(cx);
            let pane = app.tabs[0].pane.terminals().remove(0);
            pane.update(cx, |pane, _| pane.set_workspace(on));
        });
    }
    wins
}

/// A pane of the window's machine, on which it is connected to `web` itself.
fn ssh_of_the_machine(win: &mut Win, pane: u64) -> (Pane, Stream) {
    let (view, mut stream) = win.app.update_in(&mut win.vcx, |app, window, cx| {
        let (view, stream) = quiet_test_pane(pane, window, cx);
        let on = app.window_workspace(cx);
        view.update(cx, |view, _| view.set_workspace(on));
        (view, stream)
    });
    let far = RemoteContext {
        kind: RemoteKind::NativeSsh,
        argv: Vec::new(),
        target: "web".into(),
    };
    DaemonMsg::RemoteContext(Some(far))
        .encode(&mut stream)
        .unwrap();
    let known = view.clone();
    until(&mut win.vcx, "it is known for one", |cx| {
        known.read_with(cx, |view, _| view.is_ssh_of_its_machine())
    });
    (Pane::leaf(PaneSlot::Ready(view)), stream)
}

fn workspace_of(win: &Win) -> WorkspaceId {
    win.app.read_with(&win.vcx, |app, _| app.workspace)
}

/// An SSH tab on `me@build-box`, as the new-tab menu opens one here.
fn ssh_tab(win: &mut Win, pane: u64) -> Stream {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let (view, stream) = quiet_test_ssh_pane(pane, window, cx);
        app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(view))));
        stream
    })
}

fn ssh_tab_of(win: &mut Win, pane: u64, spec: NativeSshSpec) -> Stream {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let (view, stream) = quiet_test_ssh_pane_with(pane, spec, window, cx);
        app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(view))));
        stream
    })
}

/// Split an SSH pane into the first tab, beside the pane that is there.
fn ssh_split(win: &mut Win, pane: u64) -> Stream {
    let spec = r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#;
    ssh_split_of(win, pane, serde_json::from_str(spec).unwrap())
}

fn ssh_split_of(win: &mut Win, pane: u64, spec: NativeSshSpec) -> Stream {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let (view, stream) = quiet_test_ssh_pane_with(pane, spec, window, cx);
        let there = std::mem::replace(&mut app.tabs[0].pane, Pane::Empty);
        let ssh = Pane::leaf(PaneSlot::Ready(view));
        app.tabs[0].pane = Pane::split_node(gpui::Axis::Horizontal, 0.5, there, ssh);
        stream
    })
}

fn switch_away(win: &mut Win) {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.switch_workspace(None, window, cx)
    });
    win.vcx.run_until_parked();
}

/// The SSH panes a window shows, tab by tab.
fn ssh_shown(win: &Win) -> Vec<Vec<u64>> {
    win.app.read_with(&win.vcx, |app, cx| {
        let shown = app.tabs.iter().map(|tab| {
            let panes = tab.pane.terminals().into_iter();
            panes
                .map(|view| view.read(cx))
                .filter(|view| view.ssh_spec().is_some())
                .map(|view| view.pane_id)
                .collect()
        });
        shown.collect()
    })
}

/// A kill and the list after it take a moment.
fn until(cx: &mut TestAppContext, what: &str, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn is_in_front(win: &mut Win) -> bool {
    win.vcx
        .update(|window, cx| cx.active_window() == Some(window.window_handle()))
}

/// The question that is up: its title and what it says.
fn asked(cx: &mut TestAppContext) -> (String, String) {
    cx.run_until_parked();
    cx.pending_prompt().expect("nothing was asked")
}

fn answer(cx: &mut TestAppContext, with: &str) {
    cx.simulate_prompt_answer(with);
    cx.run_until_parked();
}

#[gpui::test]
fn switching_away_asks_and_ends_the_sessions_nothing_would_show(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);

    switch_away(&mut win);
    assert_eq!(
        workspace_of(&win),
        from,
        "it left without a word, and the session ran on with no tab"
    );
    let (title, body) = asked(cx);
    assert_eq!(title, "End 1 SSH session?");
    assert!(body.starts_with("me@build-box\n"), "{body}");
    answer(cx, CANCEL);
    assert!(!cx.has_pending_prompt());
    assert_eq!(workspace_of(&win), from);
    assert!(daemon.runs(SSH), "Cancel ends nothing");
    assert_eq!(ssh_shown(&win), [vec![], vec![SSH]]);

    switch_away(&mut win);
    answer(cx, END);
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert!(!daemon.runs(SSH), "the session outlived its tab");
    assert!(!cx.has_pending_prompt());
}

/// By their own names, a machine once however many sessions it has.
#[gpui::test]
fn the_question_counts_the_sessions_and_names_their_machines(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH, MORE, MORE + 1]);
    let [mut win] = windows(cx, [true]);
    let mut db: NativeSshSpec = serde_json::from_str(
        r#"{"host":"192.0.2.3","port":2222,"user":"ops","auth_mode":"auto","display_name":"db"}"#,
    )
    .unwrap();
    let _db = ssh_tab_of(&mut win, SSH, db.clone());
    db.display_name = Some("ops@192.0.2.3:2222".into());
    let _by_hand = ssh_tab_of(&mut win, SSH + 100, db);
    let _streams = [ssh_tab(&mut win, MORE), ssh_split(&mut win, MORE + 1)];

    switch_away(&mut win);
    let (title, body) = asked(cx);
    assert_eq!(title, "End 4 SSH sessions?");
    let machines: Vec<&str> = body.split("\n\n").next().unwrap().lines().collect();
    assert_eq!(
        machines,
        [
            "me@build-box ×2",
            "db (ops@192.0.2.3:2222)",
            "ops@192.0.2.3:2222"
        ]
    );
    answer(cx, CANCEL);
}

/// On a workspace of this computer the tab is in the layout, and what is over
/// has nothing left to end: its number can be another pane's by now. The number
/// of an SSH pane of the machine's own is another pane's here from the start.
#[gpui::test]
fn only_sessions_that_would_be_lost_are_asked_about(cx: &mut TestAppContext) {
    launch(cx, false);
    const THEIRS: u64 = 7;
    let daemon = FakeDaemon::running(&[SSH, MORE, THEIRS]);
    let [mut here, mut there, mut only_theirs] = windows(cx, [false, true, true]);
    let _recorded = ssh_tab(&mut here, SSH);
    let _over = ssh_tab(&mut there, MORE);
    there.app.update_in(&mut there.vcx, |app, _, cx| {
        let view = app.tabs[1].pane.terminals().remove(0);
        view.update(cx, |view, _| view.terminal.exited = true);
    });

    let (theirs, _attached) = ssh_of_the_machine(&mut only_theirs, THEIRS);
    only_theirs
        .app
        .update_in(&mut only_theirs.vcx, |app, _, _| {
            app.tabs.push(Tab::new(theirs))
        });

    for win in [&mut here, &mut there, &mut only_theirs] {
        let from = workspace_of(win);
        switch_away(win);
        assert!(!cx.has_pending_prompt());
        assert_ne!(workspace_of(win), from);
    }
    assert!([SSH, MORE, THEIRS].iter().all(|pane| daemon.runs(*pane)));
}

/// Going to a tab of another workspace does more than switch, and the rest of
/// it belongs to the workspace that was to be switched to.
#[gpui::test]
fn going_to_a_tab_elsewhere_waits_for_the_answer(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let elsewhere = cx.update(|cx| WorkspaceStore::claim(cx, None));
    let from = workspace_of(&win);
    for with in [CANCEL, END] {
        win.app.update_in(&mut win.vcx, |app, window, cx| {
            app.go_to_tab(elsewhere, TabId::new(), false, window, cx)
        });
        asked(cx);
        assert!(!win.waits_for_a_tab());
        answer(cx, with);
        if with == CANCEL {
            assert_eq!(workspace_of(&win), from);
            assert!(!win.waits_for_a_tab());
        }
    }
    until(cx, "the switch goes on", |_| {
        workspace_of(&win) == elsewhere
    });
    assert!(win.waits_for_a_tab(), "and to the tab from there");
    assert!(!daemon.runs(SSH));
}

/// Another window can have it open by the time of the answer.
#[gpui::test]
fn going_to_a_tab_goes_to_the_window_that_has_it(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win, mut other] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut win, SSH);
    let (from, others) = (workspace_of(&win), workspace_of(&other));
    let elsewhere = cx.update(|cx| WorkspaceStore::claim(cx, None));
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.go_to_tab(elsewhere, TabId::new(), false, window, cx)
    });
    asked(cx);
    cx.update(|cx| WindowRegistry::rebind(cx, others, elsewhere));
    answer(cx, END);
    until(cx, "it goes there", |_| other.waits_for_a_tab());
    assert!(is_in_front(&mut other));
    assert!(!win.waits_for_a_tab());
    assert_eq!(workspace_of(&win), from);
}

/// The name typed into the form is the new workspace's, never this one's, and
/// Cancel leaves the form as it was.
#[gpui::test]
fn the_form_creates_nothing_until_the_answer(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.open_workspace_form(window, cx)
    });
    win.vcx.run_until_parked();
    let _ = win.vcx.update(|window, cx| window.draw(cx));
    win.vcx.simulate_input("deploy");
    win.vcx.simulate_keystrokes("enter");
    asked(cx);
    answer(cx, CANCEL);
    win.app.read_with(&win.vcx, |app, _| {
        assert!(app.switcher.is_some());
        assert_eq!(app.workspace, from);
    });
    win.vcx
        .update(|_, cx| assert_eq!(crate::ui::tree_sync::chosen_name_for(cx, from), None));

    let _ = win.vcx.update(|window, cx| window.draw(cx));
    win.vcx.simulate_keystrokes("enter");
    answer(cx, END);
    until(cx, "the workspace is made", |_| workspace_of(&win) != from);
    let made = workspace_of(&win);
    win.vcx.update(|_, cx| {
        let mut named = |id| crate::ui::tree_sync::chosen_name_for(cx, id);
        assert_eq!(named(from), None);
        assert_eq!(named(made).as_deref(), Some("deploy"));
    });
}

/// A remote workspace is put down as an open one before the window is on it.
#[gpui::test]
fn a_remote_workspace_is_not_claimed_until_the_answer(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    let known = |cx: &mut TestAppContext| cx.update(|cx| WorkspaceStore::all(cx).views.len());
    for new in [true, false] {
        win.app.update_in(&mut win.vcx, |app, window, cx| {
            if new {
                let home = std::path::PathBuf::from("/home/me");
                let name = Some("deploy".into());
                app.enter_new_remote_workspace(box_of_its_own(), home, name, window, cx);
            } else {
                let row = crate::ui::remote_connect::RemoteWorkspaceRow {
                    id: WorkspaceId::new(),
                    name: "theirs".into(),
                    panes: 0,
                    last_active: 0,
                };
                app.open_remote_workspace(box_of_its_own(), row, window, cx);
            }
        });
        asked(cx);
        assert_eq!(known(cx), 1);
        answer(cx, CANCEL);
        assert_eq!(known(cx), 1);
        assert_eq!(workspace_of(&win), from);
    }
}

#[gpui::test]
fn closing_the_window_asks_and_ends_them(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [_other, mut first, mut second] = windows(cx, [true, true, true]);
    let _streams = [ssh_tab(&mut first, SSH), ssh_tab(&mut second, MORE)];

    // Its close button, then the command.
    for (win, pane, button) in [(&mut first, SSH, true), (&mut second, MORE, false)] {
        let window = win.vcx.update(|window, _| window.window_handle());
        for with in [CANCEL, END] {
            if button {
                assert!(!win.vcx.simulate_close(), "it closed without a word");
            } else {
                win.vcx.dispatch_action(crate::core::actions::CloseWindow);
            }
            asked(cx);
            assert!(daemon.runs(pane));
            answer(cx, with);
            if with == CANCEL {
                assert!(cx.update(|cx| cx.windows().contains(&window)));
                assert!(daemon.runs(pane), "Cancel ends nothing");
            }
        }
        until(cx, "the window closes", |cx| {
            cx.update(|cx| !cx.windows().contains(&window))
        });
        assert!(!daemon.runs(pane), "the session outlived its tab");
    }
}

/// One question about both, whose Discard is a yes to both.
#[gpui::test]
fn unsaved_files_and_sessions_are_one_question(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [_other, mut win] = windows_editing(cx, [false, true], [false, true]);
    let _stream = ssh_tab(&mut win, SSH);
    let window = win.vcx.update(|window, _| window.window_handle());

    // With more than one file it names them, after what it ends.
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let two = app.editor_unsaved().repeat(2);
        let agreed = Default::default();
        let then = AfterUnsaved::CloseWindow {
            keep_workspace: false,
        };
        let then = app.and_ending_ssh(super::Leaves::ThisWindow, agreed, then, cx);
        app.editor_guard_unsaved(two, then, window, cx)
    });
    let (_, body) = asked(cx);
    let note = "This also ends 1 SSH session";
    assert!(
        body.starts_with(note) && !body.ends_with("me@build-box"),
        "{body}"
    );
    answer(cx, CANCEL);

    assert!(!win.vcx.simulate_close());
    let (_, body) = asked(cx);
    assert!(
        body.starts_with(note) && body.ends_with("me@build-box"),
        "{body}"
    );
    answer(cx, t(L10nKey::EditorDiscard));
    until(cx, "the window closes", |cx| {
        assert!(!cx.has_pending_prompt(), "asked twice");
        cx.update(|cx| !cx.windows().contains(&window))
    });
    assert!(!daemon.runs(SSH));
}

/// Quitting takes every window along, so all are named at once, and nothing
/// ends for a quit that is called off.
#[gpui::test]
fn a_quit_that_leaves_the_server_asks_once_for_every_window(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _streams = [ssh_tab(&mut one, SSH), ssh_tab(&mut two, MORE)];
    for with in [CANCEL, END] {
        cx.update(|cx| crate::ui::windows::quit(cx, ServerAtQuit::Leave));
        assert!(!left(cx), "it quit without a word");
        assert_eq!(asked(cx).0, "End 2 SSH sessions?");
        assert!(daemon.runs(SSH) && daemon.runs(MORE));
        answer(cx, with);
        assert!(with == END || (!left(cx) && daemon.runs(SSH) && daemon.runs(MORE)));
    }
    until(cx, "the app quits", |cx| {
        assert!(!cx.has_pending_prompt(), "asked again");
        left(cx)
    });
    assert!(!daemon.runs(SSH) && !daemon.runs(MORE));
}

/// The first question about files covers the sessions of every window, so they
/// are not one more question at the end.
#[gpui::test]
fn a_quit_with_files_in_every_window_asks_about_nothing_else(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [mut one, mut two] = windows_editing(cx, [true, true], [true, true]);
    let _streams = [ssh_tab(&mut one, SSH), ssh_tab(&mut two, MORE)];
    cx.update(|cx| crate::ui::windows::quit(cx, ServerAtQuit::Leave));
    for _ in 0..2 {
        assert!(asked(cx).1.contains("also ends 2 SSH sessions"));
        assert!(daemon.runs(SSH) && daemon.runs(MORE));
        answer(cx, t(L10nKey::EditorDiscard));
    }
    until(cx, "the app quits", |cx| {
        assert!(!cx.has_pending_prompt(), "asked again");
        left(cx)
    });
    assert!(!daemon.runs(SSH) && !daemon.runs(MORE));
}

#[gpui::test]
fn a_file_in_another_window_does_not_have_the_sessions_asked_about_again(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut one, _two] = windows_editing(cx, [true, true], [false, true]);
    let _stream = ssh_tab(&mut one, SSH);
    let first = workspace_of(&one);
    cx.update(|cx| crate::ui::windows::quit_through(cx, first, ServerAtQuit::Leave));
    assert!(asked(cx).1.contains("also ends 1 SSH session"));
    answer(cx, t(L10nKey::EditorDiscard));
    until(cx, "the app quits", |cx| {
        assert!(!cx.has_pending_prompt(), "asked again");
        left(cx)
    });
    assert!(!daemon.runs(SSH));
}

#[gpui::test]
fn a_quit_that_stops_the_server_names_them_in_its_question(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    cx.update(|cx| crate::ui::windows::quit(cx, ServerAtQuit::Stop));
    let (title, body) = asked(cx);
    assert_eq!(title, t(L10nKey::QuitStopServerTitle));
    assert!(body.starts_with(t(L10nKey::QuitStopServerBody)));
    assert!(body.ends_with("me@build-box"), "{body}");
    answer(cx, CANCEL);
}

/// Another machine's shells end with its workspace; these are not among them.
/// The only window goes on with a fresh workspace instead of closing.
#[gpui::test]
fn ending_the_workspace_ends_them_with_the_one_question(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let doomed = workspace_of(&win);
    for with in [CANCEL, "Delete"] {
        win.vcx
            .update(|window, cx| crate::ui::windows::confirm_and_delete(cx, window, doomed));
        let (_, body) = asked(cx);
        assert!(
            body.contains("also ends 1 SSH session") && body.ends_with("me@build-box"),
            "{body}"
        );
        assert!(daemon.runs(SSH));
        answer(cx, with);
        assert!(!cx.has_pending_prompt(), "asked twice");
    }
    until(cx, "the workspace is deleted", |_| {
        workspace_of(&win) != doomed
    });
    assert!(!daemon.runs(SSH), "the session outlived its tab");
}

/// With no shell on the machine a stop has nothing to confirm but them.
#[gpui::test]
fn a_stop_from_another_window_asks_in_theirs(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    // The last one opened is in front.
    let [mut there, _here] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut there, SSH);
    let doomed = workspace_of(&there);
    let stop = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            crate::ui::windows::end_workspace(cx, doomed, crate::ui::windows::stop_workspace)
        });
        assert_eq!(asked(cx).0, "End 1 SSH session?");
    };
    let is_open =
        |cx: &mut TestAppContext| cx.update(|cx| WindowRegistry::window_for(cx, doomed).is_some());
    stop(cx);
    assert!(is_in_front(&mut there), "it comes forward to ask");
    answer(cx, CANCEL);
    assert!(is_open(cx) && daemon.runs(SSH));
    stop(cx);
    answer(cx, END);
    until(cx, "the window closes", |cx| !is_open(cx));
    assert!(!daemon.runs(SSH));
}

/// The files of a window that a stop closes are asked about in it, and that
/// question is about the sessions too.
#[gpui::test]
fn a_stop_with_an_unsaved_file_asks_about_both_at_once(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [_here, mut there] = windows_editing(cx, [false, true], [false, true]);
    let _stream = ssh_tab(&mut there, SSH);
    let doomed = workspace_of(&there);
    cx.update(|cx| {
        crate::ui::windows::end_workspace(cx, doomed, crate::ui::windows::stop_workspace)
    });
    assert!(asked(cx).1.contains("also ends 1 SSH session"));
    assert!(daemon.runs(SSH));
    answer(cx, t(L10nKey::EditorDiscard));
    until(cx, "the window closes", |cx| {
        assert!(!cx.has_pending_prompt(), "asked twice");
        cx.update(|cx| WindowRegistry::window_for(cx, doomed).is_none())
    });
    assert!(!daemon.runs(SSH));
}

/// A prompt raised over another one answers it with nothing.
#[gpui::test]
fn a_question_that_is_up_goes_first(cx: &mut TestAppContext) {
    launch(cx, true);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    let mut other = win.vcx.update(|window, cx| {
        let answers = crate::ui::confirm_answers("Delete", "Cancel");
        window.prompt(gpui::PromptLevel::Warning, "Delete it?", None, &answers, cx)
    });
    win.vcx.run_until_parked();
    switch_away(&mut win);
    assert_eq!(other.try_recv(), Ok(None), "still waiting for its answer");
    win.vcx.simulate_keystrokes("enter");
    assert_eq!(other.try_recv(), Ok(Some(0)), "and gets the one given");
    assert_eq!(workspace_of(&win), from);

    // Its own, once answered, is not in its way.
    switch_away(&mut win);
    win.vcx.simulate_keystrokes("enter");
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
}

/// Asked for again while the sessions are being ended, it happens once.
#[gpui::test]
fn a_switch_under_way_is_not_made_twice(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab_of(&mut win, SSH, a_host_that_is_not_asked_about(cx));
    let from = workspace_of(&win);
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.switch_workspace(None, window, cx);
        app.switch_workspace(None, window, cx);
    });
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert!(!daemon.runs(SSH));
    let known = cx.update(|cx| WorkspaceStore::all(cx).views.len());
    assert_eq!(known, 2, "the one left, and a single fresh one");
}

/// The answer is about the sessions it was given for.
#[gpui::test]
fn a_session_started_while_it_asks_is_asked_about_too(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [mut win] = windows(cx, [true]);
    let _first = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    switch_away(&mut win);
    let _second = ssh_tab(&mut win, MORE);
    answer(cx, END);
    assert_eq!(asked(cx).0, "End 2 SSH sessions?");
    assert!(daemon.runs(SSH) && daemon.runs(MORE), "and neither ended");
    answer(cx, END);
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert!(!daemon.runs(SSH) && !daemon.runs(MORE));
}

/// The number of a session that is over can be a different pane's.
#[gpui::test]
fn a_session_that_ended_while_it_asked_is_left_alone(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let mut stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    switch_away(&mut win);
    DaemonMsg::Exited { code: Some(0) }
        .encode(&mut stream)
        .unwrap();
    until(cx, "the end is noticed", |_| {
        win.app.read_with(&win.vcx, |app, cx| {
            app.tabs[1].pane.terminals()[0].read(cx).terminal.exited
        })
    });
    answer(cx, END);
    assert_ne!(workspace_of(&win), from, "nothing is left to wait for");
    assert!(daemon.runs(SSH));
}

fn a_host_that_is_not_asked_about(cx: &mut TestAppContext) -> NativeSshSpec {
    let mut host = tty7_core::core::ssh_profile::SshProfile::new("quiet");
    host.warn_on_close = Some(false);
    let mut spec: NativeSshSpec =
        serde_json::from_str(r#"{"host":"quiet","port":22,"user":"me","auth_mode":"auto"}"#)
            .unwrap();
    spec.profile_id = Some(host.id.to_string());
    cx.update(|cx| cx.global_mut::<Config>().ssh_profiles = vec![host]);
    spec
}

/// Off for a host means not to be asked, not to be left running.
#[gpui::test]
fn a_host_set_not_to_ask_is_ended_without_a_question(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);

    let _one = ssh_tab_of(&mut one, SSH, spec.clone());
    let from = workspace_of(&one);
    switch_away(&mut one);
    until(cx, "the switch goes on", |cx| {
        assert!(!cx.has_pending_prompt());
        workspace_of(&one) != from
    });
    assert!(!daemon.runs(SSH), "it ran on with no tab");

    // Beside one that asks, it is named along with it.
    let _two = [ssh_tab(&mut two, MORE), ssh_tab_of(&mut two, SSH, spec)];
    switch_away(&mut two);
    assert_eq!(asked(cx).0, "End 2 SSH sessions?");
    answer(cx, CANCEL);
}

#[gpui::test]
fn a_session_the_server_still_has_is_told_about(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    daemon.never_ends(SSH);
    let [mut win] = windows(cx, [true]);
    let _streams = [ssh_tab(&mut win, SSH), ssh_tab(&mut win, MORE)];
    let from = workspace_of(&win);
    // The second time only the one that is left is asked about.
    for (question, with) in [
        ("End 2 SSH sessions?", CANCEL),
        ("End 1 SSH session?", "Continue Anyway"),
    ] {
        switch_away(&mut win);
        assert_eq!(asked(cx).0, question);
        answer(cx, END);
        until(cx, "it is told", |cx| cx.has_pending_prompt());
        let (title, body) = asked(cx);
        assert_eq!(title, "1 SSH session may still be running");
        assert!(body.starts_with("me@build-box\n"), "{body}");
        assert_eq!(workspace_of(&win), from);
        assert!(daemon.runs(SSH) && !daemon.runs(MORE));
        answer(cx, with);
        assert_eq!(workspace_of(&win) == from, with == CANCEL);
    }
}

/// No answer is not a yes.
#[gpui::test]
fn a_server_that_does_not_say_is_told_about(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.leave_lists_unanswered();
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    switch_away(&mut win);
    answer(cx, END);
    until(cx, "it is told", |cx| cx.has_pending_prompt());
    assert_eq!(asked(cx).0, "1 SSH session may still be running");
    assert_eq!(workspace_of(&win), from);
}

/// Its machine's account of a workspace leaves the SSH panes out, and a window
/// that is rebuilt from it was not told to let go of them.
#[gpui::test]
fn a_rebuild_keeps_the_ssh_panes(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[]);
    let [mut win] = windows(cx, [true]);
    let _streams = [ssh_split(&mut win, SSH), ssh_tab(&mut win, MORE)];
    let workspace = workspace_of(&win);
    let told = |tabs: &[Option<TabId>]| Session {
        tabs: tabs.iter().map(|id| tab_on_the_machine(*id)).collect(),
        ..Session::default()
    };
    let rebuild = |win: &mut Win, session: Session, front: usize| {
        win.app.update_in(&mut win.vcx, |app, window, cx| {
            app.active = front;
            let shown = app.tabs[front].tree_id.get();
            app.adopt_workspace(workspace, session, window, cx);
            app.tabs[app.active].tree_id.get() == shown
        })
    };
    let first = win
        .app
        .read_with(&win.vcx, |app, _| app.tabs[0].tree_id.get());

    // A tab that is rebuilt gets its split back.
    assert!(rebuild(&mut win, told(&[Some(first)]), 1), "still in front");
    assert_eq!(ssh_shown(&win), [vec![SSH], vec![MORE]]);
    // One that is gone leaves it behind, in a tab of its own.
    let other = Some(TabId::new());
    rebuild(&mut win, told(&[other]), 0);
    assert_eq!(ssh_shown(&win), [vec![SSH], vec![MORE], vec![]]);
    // Going back in before the tab in front puts neither in front of it.
    assert!(rebuild(&mut win, told(&[other]), 2), "still in front");
    assert_eq!(ssh_shown(&win), [vec![SSH], vec![MORE], vec![]]);
    rebuild(&mut win, told(&[]), 0);
    assert_eq!(ssh_shown(&win), [vec![SSH], vec![MORE]]);
}

fn tab_on_the_machine(id: Option<TabId>) -> SessionTab {
    SessionTab {
        tree_id: id,
        ..serde_json::from_str(r#"{"pane":{"Leaf":{"pane_id":1}}}"#).unwrap()
    }
}

/// The machine's account does not say who put a tab in its group. A window
/// built anew from it goes on knowing which were put there by hand.
#[gpui::test]
fn a_rebuild_remembers_a_tab_put_in_its_group_by_hand(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[]);
    let [mut win] = windows(cx, [true]);
    let here = workspace_of(&win);
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let pinned = PinnedGroup::folder(Path::new("/a"));
        let group = pinned.id;
        app.edit_groups(cx, |groups| groups.pinned.push(pinned));
        app.set_tab_group(0, Some(group), cx);
        let by_hand = app.tabs[0].tree_id.get();
        let told = |id| SessionTab {
            group: Some(group),
            ..tab_on_the_machine(Some(id))
        };
        // Its own workspace again, and back to it from another.
        for by_way_of in [None, Some(WorkspaceId::new())] {
            if let Some(other) = by_way_of {
                app.adopt_workspace(other, Session::default(), window, cx);
            }
            let session = Session {
                tabs: vec![told(by_hand), told(TabId::new())],
                ..Session::default()
            };
            app.adopt_workspace(here, session, window, cx);
            let placed = [0, 1].map(|i: usize| was_placed_by_hand(&app.tabs[i], group, cx));
            assert_eq!(placed, [true, false]);
        }
        app.set_tab_group(0, None, cx);
        assert!(!was_placed_by_hand(&app.tabs[0], group, cx), "taken out");
    });
}

/// The machine can have SSH tabs of its own. They are in its account, and come
/// from there alone, through the machine; what was split into one here is put
/// back beside it.
#[gpui::test]
fn a_rebuild_does_not_double_the_machines_own_ssh_tabs(cx: &mut TestAppContext) {
    const THEIRS: u64 = 7;
    const ASLEEP: u64 = 8;
    launch(cx, false);
    let daemon = FakeDaemon::running(&[THEIRS]);
    let [mut win] = windows(cx, [true]);
    let workspace = workspace_of(&win);
    // One there is a way to.
    let machine = RemoteTarget::LocalStdio {
        program: "tty7-server".into(),
        args: Vec::new(),
    };
    let view = WindowView {
        id: workspace,
        open: true,
        ..WindowView::on_remote(RemoteRef::new(machine, WorkspaceId::new()))
    };
    let views = WindowViews {
        views: vec![view],
        active: None,
    };
    cx.update(|cx| WorkspaceStore::install_for_test(cx, views));
    let (theirs, _attached) = ssh_of_the_machine(&mut win, THEIRS);
    win.app
        .update_in(&mut win.vcx, |app, _, _| app.tabs[0].pane = theirs);
    let _streams = [ssh_split(&mut win, SSH), ssh_tab(&mut win, MORE)];
    let theirs = |id: TabId, pane: u64| {
        let mut tab = tab_on_the_machine(Some(id));
        let SessionPane::Leaf { pane_id, ssh, .. } = &mut tab.pane else {
            unreachable!()
        };
        (*pane_id, *ssh) = (Some(pane), Some(SshPane::Theirs));
        tab
    };
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let before: Vec<_> = app.tabs.iter().map(|t| t.tree_id.get()).collect();
        let mut asleep = theirs(TabId::new(), ASLEEP);
        asleep.hibernated = true;
        let session = Session {
            tabs: vec![theirs(before[0], THEIRS), asleep],
            ..Session::default()
        };
        app.adopt_workspace(workspace, session, window, cx);
        let ids: Vec<_> = app.tabs.iter().map(|t| t.tree_id.get()).collect();
        assert_eq!((ids.len(), ids[0], ids[1]), (3, before[0], before[1]));
        assert!(app.tabs[2].is_asleep());
    });
    until(cx, "the machine's is up again", |_| {
        win.app.read_with(&win.vcx, |app, _| {
            app.tabs[0].pane.terminals().len() == app.tabs[0].pane.leaves().len()
        })
    });
    let shown = win.app.read_with(&win.vcx, |app, cx| {
        let tabs = app.tabs.iter().map(|tab| tab.pane.terminals());
        tabs.map(|panes| panes.iter().map(|v| v.read(cx).pane_id).collect())
            .collect::<Vec<Vec<_>>>()
    });
    assert_eq!(shown, [vec![THEIRS, SSH], vec![MORE], vec![]]);
    assert_eq!(ssh_shown(&win), [vec![SSH], vec![MORE], vec![]]);
    assert_eq!(daemon.attached(), [THEIRS], "asked of the machine");
    assert_eq!(daemon.dialled(), [""; 0], "and connected to by nobody here");
}

/// Typing goes on where it was.
#[gpui::test]
fn a_rebuild_leaves_the_split_in_front_and_focused(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_split(&mut win, SSH);
    let workspace = workspace_of(&win);
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let ssh = app.tabs[0].pane.terminals().remove(1);
        app.remember_focused_leaf(ssh.entity_id());
        app.focus_active(window, cx);
        let before = tab_on_the_machine(Some(TabId::new()));
        let same = tab_on_the_machine(Some(app.tabs[0].tree_id.get()));
        let session = Session {
            tabs: vec![before, same],
            ..Session::default()
        };
        app.adopt_workspace(workspace, session, window, cx);
        assert_eq!(app.active, 1, "in front");
        assert!(ssh.focus_handle(cx).is_focused(window));
    });
}

/// Another client can close a tab on the machine that has an SSH pane of this
/// computer split into it here.
#[gpui::test]
fn a_tab_closed_elsewhere_leaves_its_ssh_pane(cx: &mut TestAppContext) {
    launch(cx, false);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_split(&mut win, SSH);
    // Beside one of the machine's own, which was closed with the tab.
    let (theirs, _attached) = ssh_of_the_machine(&mut win, MORE);
    let kept = win.app.update_in(&mut win.vcx, |app, window, cx| {
        let there = std::mem::replace(&mut app.tabs[0].pane, Pane::Empty);
        app.tabs[0].pane = Pane::split_node(gpui::Axis::Horizontal, 0.5, there, theirs);
        let tab = app.tabs[0].tree_id.get();
        assert!(app.apply_layout_delta(&LayoutDelta::TabClosed { tab }, window, cx));
        app.tabs[0].tree_id.get() != tab
    });
    assert!(kept, "it is not that tab any more");
    let panes = win
        .app
        .read_with(&win.vcx, |app, _| app.tabs[0].pane.leaves().len());
    assert_eq!((ssh_shown(&win), panes), (vec![vec![SSH]], 1));
}

/// A server that is not there has none of its panes left either.
#[test]
fn panes_of_a_server_that_is_gone_have_ended() {
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let [ssh, more] = [SSH, MORE].map(LocalPane::for_test);
    let end = crate::terminal::RemoteTerminal::end_local_panes;
    assert_eq!(end(&[ssh.clone(), more]), [ssh.clone()]);
    drop(daemon);
    crate::daemon::transport::remove_stale_endpoint();
    assert!(end(&[ssh]).is_empty());
}

/// However many there are, and whatever the server does not answer.
#[gpui::test]
fn ending_many_sessions_takes_no_longer_than_ending_one(cx: &mut TestAppContext) {
    const MANY: usize = 12;
    launch(cx, false);
    let numbers: [u64; MANY] = std::array::from_fn(|i| SSH + i as u64);
    let daemon = FakeDaemon::running(&numbers);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let streams = numbers.map(|pane| ssh_tab_of(&mut win, pane, spec.clone()));
    cx.run_until_parked();
    let panes = win.app.read_with(&win.vcx, |app, cx| {
        let shown = app.tabs.iter().flat_map(|tab| tab.pane.terminals());
        let shown = shown.map(|view| view.read(cx));
        let ssh = shown.filter(|view| view.ssh_spec().is_some());
        ssh.map(|view| view.local_pane()).collect::<Vec<_>>()
    });
    assert_eq!(panes.len(), MANY);
    lose_links(&win, streams);

    let end = crate::terminal::RemoteTerminal::end_local_panes;
    daemon.keep_its_name();
    let asked = || (daemon.times_asked_its_name(), daemon.lists());
    let (names, lists) = asked();
    let started = Instant::now();
    assert_eq!(end(&panes), panes, "none that it can be sure of");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(6), "{took:?}");
    // Once before anything is sent, and once for each look at what is left.
    let (names, lists) = (asked().0 - names, asked().1 - lists);
    assert!(names <= lists + 1, "asked {names} times for {lists} lists");
    assert!(numbers.iter().all(|pane| daemon.runs(*pane)));
}

/// Kills nothing until the test lets background work run: for a host that is
/// not asked about, the sessions are being ended once this returns.
fn starts_leaving(win: &mut Win) {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.switch_workspace(None, window, cx)
    });
}

fn starts_to_quit(win: &mut Win) {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.ask_to_quit(ServerAtQuit::Leave, window, cx)
    });
}

/// The other windows go on working while one asks. A file edited in them by
/// the time of the answer is asked about before anything is ended.
#[gpui::test]
fn a_file_edited_while_a_quit_asks_goes_before_the_sessions(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let [mut one, mut two] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut one, SSH);
    let first = workspace_of(&one);
    cx.update(|cx| crate::ui::windows::quit_through(cx, first, ServerAtQuit::Leave));
    assert_eq!(asked(cx).0, "End 1 SSH session?");
    two.edit(None);
    answer(cx, END);
    assert!(
        daemon.runs(SSH),
        "it ended for a quit still to be asked about"
    );
    let (title, body) = asked(cx);
    assert!(title.contains("unsaved changes"), "{title}");
    assert!(body.contains("also ends 1 SSH session"), "{body}");
    answer(cx, CANCEL);
    assert!(!left(cx) && daemon.runs(SSH), "Cancel ends nothing");
}

/// Going on without knowing that a session ended is for the one time it was
/// said, and here that came to nothing: the workspace is in another window.
#[gpui::test]
fn going_on_anyway_is_for_that_time_only(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let [mut win, other] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    let elsewhere = cx.update(|cx| WorkspaceStore::claim(cx, None));
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.reveal_workspace(elsewhere, window, cx)
    });
    answer(cx, END);
    until(cx, "it is told", |cx| cx.has_pending_prompt());
    let others = workspace_of(&other);
    cx.update(|cx| WindowRegistry::rebind(cx, others, elsewhere));
    answer(cx, "Continue Anyway");
    assert_eq!(workspace_of(&win), from, "the other window has it");

    switch_away(&mut win);
    assert_eq!(asked(cx).0, "End 1 SSH session?", "forgotten about");
    answer(cx, CANCEL);
}

/// The same for a quit that is then called off over a file; one that is not
/// has been told, and does not ask again.
#[gpui::test]
fn going_on_anyway_holds_to_the_end_of_that_quit(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let [mut one, mut two] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut one, SSH);
    let first = workspace_of(&one);
    let anyway = |cx: &mut TestAppContext| {
        until(cx, "it is told", |cx| cx.has_pending_prompt());
        assert_eq!(asked(cx).0, "1 SSH session may still be running");
        answer(cx, "Continue Anyway");
    };
    cx.update(|cx| crate::ui::windows::quit_through(cx, first, ServerAtQuit::Leave));
    answer(cx, END);
    until(cx, "it is told", |cx| cx.has_pending_prompt());
    two.edit(None);
    anyway(cx);
    let (title, body) = asked(cx);
    assert!(title.contains("unsaved changes"), "{title}");
    assert!(!body.contains("SSH"), "{body}");
    answer(cx, CANCEL);
    assert!(!left(cx));

    cx.update(|cx| crate::ui::windows::quit_through(cx, first, ServerAtQuit::Leave));
    assert!(asked(cx).1.contains("also ends 1 SSH session"));
    answer(cx, t(L10nKey::EditorDiscard));
    until(cx, "it is told", |cx| cx.has_pending_prompt());
    two.edit(None);
    anyway(cx);
    answer(cx, t(L10nKey::EditorDiscard));
    assert!(left(cx), "asked again");
}

/// A quit ends the sessions of every window, so none of them can be left for
/// something else meanwhile, with sessions in it or without.
#[gpui::test]
fn no_window_is_left_while_a_quit_ends_the_sessions(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _stream = ssh_tab_of(&mut two, SSH, spec);
    let from = workspace_of(&two);
    starts_to_quit(&mut one);
    starts_leaving(&mut two);
    assert!(!one.vcx.simulate_close(), "the quit would go with it");
    until(cx, "the app quits", |cx| left(cx));
    assert_eq!(workspace_of(&two), from);
    assert_eq!(daemon.times_ended(SSH), 1);
}

/// Its end can be noticed before the server says so.
#[gpui::test]
fn a_switch_under_way_is_the_only_one_once_the_session_is_over(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab_of(&mut win, SSH, a_host_that_is_not_asked_about(cx));
    let from = workspace_of(&win);
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.switch_workspace(None, window, cx);
        let view = app.tabs[1].pane.terminals().remove(0);
        view.update(cx, |view, _| view.terminal.exited = true);
        app.switch_workspace(None, window, cx);
    });
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    let known = cx.update(|cx| WorkspaceStore::all(cx).views.len());
    assert_eq!(known, 2, "the one left, and a single fresh one");
}

/// What the end of the sessions comes to can be a question of its own.
#[gpui::test]
fn a_close_asks_about_no_files_while_sessions_are_being_ended(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows_editing(cx, [true], [true]);
    let _stream = ssh_tab_of(&mut win, SSH, spec);
    let from = workspace_of(&win);
    starts_leaving(&mut win);
    assert!(!win.vcx.simulate_close());
    assert!(!cx.has_pending_prompt());
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert!(!win.vcx.simulate_close());
    assert!(asked(cx).0.contains("unsaved changes"));
    answer(cx, CANCEL);
}

/// Closed by force, by the system for one, with the quit it was asked for in
/// still to come.
#[gpui::test]
fn a_quit_goes_on_without_the_window_it_began_in(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    daemon.never_ends(MORE);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _streams = [
        ssh_tab_of(&mut two, SSH, spec.clone()),
        ssh_tab_of(&mut two, MORE, spec),
    ];
    starts_to_quit(&mut one);
    one.vcx.update(|window, _| window.remove_window());
    until(cx, "the other one tells", |cx| cx.has_pending_prompt());
    assert_eq!(asked(cx).0, "1 SSH session may still be running");
    assert!(!left(cx) && !daemon.runs(SSH));
    answer(cx, "Continue Anyway");
    assert!(left(cx));
}

/// Also when that window is telling which sessions may be left.
#[gpui::test]
fn a_quit_goes_on_without_the_window_that_was_telling(cx: &mut TestAppContext) {
    launch(cx, false);
    cx.update(crate::ui::prompt::install);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _stream = ssh_tab_of(&mut two, SSH, spec);
    let tells = |win: &mut Win| {
        win.vcx
            .update(|window, cx| crate::ui::prompt::is_open_in(window, cx))
    };
    starts_to_quit(&mut one);
    until(cx, "it tells", |_| tells(&mut one));
    assert!(!tells(&mut two));
    one.vcx.update(|window, _| window.remove_window());
    until(cx, "the other one tells", |_| tells(&mut two));
    assert!(!left(cx));
    two.vcx.simulate_keystrokes("enter");
    until(cx, "the app quits", |cx| left(cx));
}

/// What was asked for in no window's name is not lost to one that is busy.
#[gpui::test]
fn a_quit_waits_for_the_sessions_another_window_is_ending(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _stream = ssh_tab_of(&mut two, SSH, spec);
    let from = workspace_of(&two);
    starts_leaving(&mut two);
    starts_to_quit(&mut one);
    until(cx, "the app quits", |cx| left(cx));
    assert_ne!(workspace_of(&two), from);
    assert_eq!(daemon.times_ended(SSH), 1);
}

/// And neither to a window that then stays.
#[gpui::test]
fn a_quit_that_waited_comes_after_the_answer(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut one, mut two] = windows(cx, [true, true]);
    let _stream = ssh_tab_of(&mut two, SSH, spec);
    let from = workspace_of(&two);
    starts_leaving(&mut two);
    starts_to_quit(&mut one);
    for with in [CANCEL, "Continue Anyway"] {
        until(cx, "it is told", |cx| cx.has_pending_prompt());
        assert_eq!(asked(cx).0, "1 SSH session may still be running");
        assert!(!left(cx) && workspace_of(&two) == from);
        answer(cx, with);
    }
    assert!(left(cx));
}

/// The same for a workspace that is stopped while its window is being left.
#[gpui::test]
fn a_stop_waits_for_the_sessions_its_window_is_ending(cx: &mut TestAppContext) {
    #[derive(Default)]
    struct Stopped(Vec<WorkspaceId>);
    impl gpui::Global for Stopped {}

    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win, _other] = windows(cx, [true, false]);
    let _stream = ssh_tab_of(&mut win, SSH, spec);
    let from = workspace_of(&win);
    starts_leaving(&mut win);
    cx.update(|cx| {
        crate::ui::windows::end_workspace(cx, from, |cx, workspace| {
            cx.default_global::<Stopped>().0.push(workspace)
        })
    });
    let stopped = |cx: &mut TestAppContext| cx.update(|cx| cx.default_global::<Stopped>().0.len());
    assert_eq!(stopped(cx), 0, "with its sessions still there");
    until(cx, "it is stopped", |cx| stopped(cx) > 0);
    assert_ne!(workspace_of(&win), from);
    assert_eq!((stopped(cx), daemon.times_ended(SSH)), (1, 1));
}

/// Something else can be asked by the time that the server has not said.
#[gpui::test]
fn that_a_session_may_be_left_is_told_after_what_is_being_asked(cx: &mut TestAppContext) {
    launch(cx, true);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.never_ends(SSH);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_tab_of(&mut win, SSH, spec);
    let from = workspace_of(&win);
    starts_leaving(&mut win);
    let mut other = win.vcx.update(|window, cx| {
        let answers = crate::ui::confirm_answers("Delete", "Cancel");
        window.prompt(gpui::PromptLevel::Warning, "Delete it?", None, &answers, cx)
    });
    win.vcx.run_until_parked();
    assert_eq!(other.try_recv(), Ok(None), "still waiting for its answer");
    win.vcx.simulate_keystrokes("enter");
    assert_eq!(other.try_recv(), Ok(Some(0)), "and gets the one given");
    // It is still being left.
    switch_away(&mut win);
    let is_told = |win: &mut Win| {
        win.vcx
            .update(|window, cx| crate::ui::prompt::is_open_in(window, cx))
    };
    until(cx, "it is told", |cx| {
        cx.executor().advance_clock(Duration::from_millis(100));
        is_told(&mut win)
    });
    win.vcx.simulate_keystrokes("enter");
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!is_told(&mut win), "told twice");
    let known = cx.update(|cx| WorkspaceStore::all(cx).views.len());
    assert_eq!(known, 2, "the one left, and a single fresh one");
}

/// Two windows on one workspace are more than the app can tell apart.
#[gpui::test]
fn a_workspace_opened_elsewhere_while_it_asks_is_shown_there(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[SSH]);
    let [mut win, mut other] = windows(cx, [true, false]);
    let _stream = ssh_tab(&mut win, SSH);
    let from = workspace_of(&win);
    let theirs = WorkspaceId::new();
    let open = |win: &mut Win| {
        win.app.update_in(&mut win.vcx, |app, window, cx| {
            let row = crate::ui::remote_connect::RemoteWorkspaceRow {
                id: theirs,
                name: "theirs".into(),
                panes: 0,
                last_active: 0,
            };
            app.open_remote_workspace(box_of_its_own(), row, window, cx);
        });
        win.vcx.run_until_parked();
    };
    open(&mut win);
    asked(cx);
    open(&mut other);
    let shown = workspace_of(&other);
    assert!(is_in_front(&mut win), "it asks");
    answer(cx, END);
    until(cx, "the session ends", |_| {
        win.app
            .read_with(&win.vcx, |app, cx| app.ssh_only_here(cx).is_empty())
    });
    assert_eq!(workspace_of(&win), from);
    assert!(is_in_front(&mut other));
    let windows = cx.update(WindowRegistry::open_windows);
    assert_eq!(windows.iter().filter(|(ws, _)| *ws == shown).count(), 1);
}

/// `tty7 tab new --pane` takes a pane of this computer into a workspace of
/// this computer, and leaves the window it is in as it was.
#[gpui::test]
fn a_session_a_workspace_here_has_taken_in_is_not_lost(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [mut win] = windows(cx, [true]);
    let _streams = [ssh_tab(&mut win, SSH), ssh_tab(&mut win, MORE)];
    let from = workspace_of(&win);
    cx.update(|cx| {
        let taker = machine::Workspace {
            tabs: vec![machine::Tab::leaf(SSH)],
            ..machine::Workspace::default()
        };
        let here = machine::Machine {
            workspaces: vec![taker],
            ..machine::Machine::default()
        };
        MachineMirrors::install(cx, HostId::LOCAL, here);
    });
    switch_away(&mut win);
    assert_eq!(asked(cx).0, "End 1 SSH session?");
    answer(cx, END);
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert!(daemon.runs(SSH) && !daemon.runs(MORE));
}

/// A card does not scroll, and Return agrees to all of it.
#[gpui::test]
fn the_questions_have_room_in_the_smallest_window(cx: &mut TestAppContext) {
    launch(cx, false);
    let _daemon = FakeDaemon::running(&[]);
    let [mut win] = windows_editing(cx, [true], [true]);
    let _streams: Vec<_> = (0..12)
        .map(|n| {
            let mut spec: NativeSshSpec =
                serde_json::from_str(r#"{"host":"","port":22,"user":"deploy","auth_mode":"auto"}"#)
                    .unwrap();
            spec.host = format!("node-{n}.example.com");
            spec.display_name = Some(format!("node-{n}"));
            ssh_tab_of(&mut win, SSH + n, spec)
        })
        .collect();
    let workspace = workspace_of(&win);
    win.vcx.simulate_resize(size(px(720.), px(520.)));
    win.vcx.run_until_parked();

    for locale in ["en", "zh", "ja", "ru"] {
        crate::ui::i18n::set_locale(locale);
        let fits = |win: &mut Win, cx: &mut TestAppContext| {
            let (title, body) = asked(cx);
            let whole = win
                .vcx
                .update(|window, cx| crate::ui::prompt::shows_whole(&title, &body, window, cx));
            assert!(whole, "{title}\n{body}");
            answer(cx, t(L10nKey::Cancel));
        };
        switch_away(&mut win);
        fits(&mut win, cx);
        win.vcx
            .update(|window, cx| crate::ui::windows::confirm_and_delete(cx, window, workspace));
        fits(&mut win, cx);
        let body = win.app.update(&mut win.vcx, |app, cx| {
            app.noting_every_ssh(t(L10nKey::QuitStopServerBody), cx)
        });
        let whole = win.vcx.update(|window, cx| {
            crate::ui::prompt::shows_whole(t(L10nKey::QuitStopServerTitle), &body, window, cx)
        });
        assert!(whole, "{body}");
    }

    // This one has three answers, on a card of another width.
    win.vcx.update(|_, cx| crate::ui::prompt::install(cx));
    for locale in ["en", "zh", "ja", "ru"] {
        crate::ui::i18n::set_locale(locale);
        win.app.update_in(&mut win.vcx, |app, window, cx| {
            let many = app.editor_unsaved().repeat(12);
            let then = AfterUnsaved::CloseWindow {
                keep_workspace: false,
            };
            let leaves = super::Leaves::ThisWindow;
            let then = app.and_ending_ssh(leaves, Default::default(), then, cx);
            assert!(app.editor_guard_unsaved(many, then, window, cx));
        });
        win.vcx.run_until_parked();
        let answers = win.vcx.debug_bounds("prompt-answer-0").unwrap();
        let detail = win.vcx.debug_bounds("prompt-detail").unwrap();
        assert!(detail.bottom() <= answers.top());
        assert!(answers.bottom() <= px(520.), "{locale}: {answers:?}");
        win.vcx.simulate_keystrokes("escape");
        win.vcx.run_until_parked();
    }
}

/// With the machine of the workspace there, and connected.
#[cfg(unix)]
mod connected {
    use super::*;
    use crate::ui::fake_machine::FakeMachine;
    use crate::ui::remote_workspace::{PUMP_TICK, RemoteLinks, RemoteStatus};
    use crate::ui::windows::{confirm_and_delete, confirm_and_stop};

    const PANES: [u64; 2] = [1, 2];

    struct Rig {
        machine: FakeMachine,
        there: WorkspaceId,
        here: WorkspaceId,
        win: Win,
        /// To end the workspace from.
        other: Win,
        _stream: Stream,
    }

    fn rig(cx: &mut TestAppContext) -> Rig {
        rig_with(cx, |_| ())
    }

    fn rig_with(cx: &mut TestAppContext, set_up: impl FnOnce(&FakeMachine)) -> Rig {
        launch(cx, false);
        let machine = FakeMachine::new();
        let there = machine.workspace(&PANES);
        set_up(&machine);
        let (mut win, here) = machine.window_on(cx, there, &PANES);
        machine.run_locally(SSH);
        let _stream = ssh_tab(&mut win, SSH);
        let other = open_window(cx);
        let mut rig = Rig {
            machine,
            there,
            here,
            win,
            other,
            _stream,
        };
        rig.connect(cx);
        rig
    }

    impl Rig {
        fn status(&self, cx: &mut TestAppContext) -> Option<RemoteStatus> {
            cx.run_until_parked();
            cx.executor().advance_clock(PUMP_TICK);
            cx.update(|cx| RemoteLinks::status_of(cx, self.here))
        }

        /// What **Connect** and **Take Back** in the strip do.
        fn connect(&mut self, cx: &mut TestAppContext) {
            cx.update(|cx| RemoteLinks::retry_now(cx, self.here));
            until(cx, "connected", |cx| {
                self.status(cx) == Some(RemoteStatus::Attached)
                    && PANES.iter().all(|p| self.machine.attached().contains(p))
            });
        }

        fn ask(
            &mut self,
            cx: &mut TestAppContext,
            ask: fn(&mut gpui::App, &mut gpui::Window, WorkspaceId),
        ) -> Option<String> {
            let here = self.here;
            self.other.vcx.update(|window, cx| ask(cx, window, here));
            cx.run_until_parked();
            cx.pending_prompt().map(|(_, detail)| detail)
        }

        fn is_open(&self, cx: &mut TestAppContext) -> bool {
            cx.update(|cx| WindowRegistry::window_for(cx, self.here).is_some())
        }
    }

    /// The one question is about the shells there and the sessions from here.
    #[gpui::test]
    fn a_stop_on_its_machine_ends_them_too(cx: &mut TestAppContext) {
        let mut rig = rig(cx);
        let said = rig.ask(cx, confirm_and_stop).expect("a question");
        assert!(said.contains("2 running shells will be ended"), "{said}");
        assert!(said.contains("also ends 1 SSH session"), "{said}");
        answer(cx, "Stop");
        until(cx, "all of them end", |cx| {
            assert!(!cx.has_pending_prompt(), "asked twice");
            rig.machine.running().is_empty()
        });
        assert!(!rig.is_open(cx));
        assert!(rig.machine.has(rig.there));
    }

    /// The machine's own SSH pane is one of its panes: it is in the machine's
    /// layout, and the next window finds it there.
    #[gpui::test]
    fn leaving_asks_about_none_of_the_machines_own(cx: &mut TestAppContext) {
        let mut rig = rig_with(cx, |machine| machine.connects(PANES[1], "web.example.com"));
        let theirs = |rig: &Rig, cx: &mut TestAppContext| {
            let panes = cx.update(|cx| crate::ui::remote_workspace::panes_of(cx, rig.here));
            let mut theirs = panes
                .iter()
                .map(|pane| pane.read_with(cx, |p, _| p.is_ssh_of_its_machine()));
            theirs.any(|ssh| ssh)
        };
        until(cx, "it is known for one", |cx| theirs(&rig, cx));

        switch_away(&mut rig.win);
        let (title, body) = asked(cx);
        assert_eq!(title, "End 1 SSH session?");
        assert!(body.starts_with("me@build-box\n"), "{body}");
        assert!(!body.contains("web"), "{body}");
        answer(cx, END);
        until(cx, "the switch goes on", |_| {
            workspace_of(&rig.win) != rig.here
        });
        assert_eq!(rig.machine.running(), PANES, "the one from here has ended");
        until(cx, "the window lets go of the others", |_| {
            rig.machine.attached().is_empty()
        });
        assert_eq!(rig.machine.running(), PANES);
    }

    /// A stop that is refused, for want of a connection, ends nothing here
    /// either; a delete is of what is here, and that the sessions are.
    #[gpui::test]
    fn without_its_machine_only_a_delete_ends_them(cx: &mut TestAppContext) {
        let mut rig = rig(cx);
        rig.machine.set_away(true);
        until(cx, "the link is lost", |cx| {
            rig.status(cx) != Some(RemoteStatus::Attached)
        });
        assert_eq!(rig.ask(cx, confirm_and_stop), None);
        assert!(rig.is_open(cx) && rig.machine.running().contains(&SSH));

        let said = rig.ask(cx, confirm_and_delete).expect("a question");
        assert!(said.contains("keep running"), "{said}");
        assert!(said.contains("also ends 1 SSH session"), "{said}");
        answer(cx, "Delete");
        until(cx, "the window closes", |cx| !rig.is_open(cx));
        assert_eq!(rig.machine.running(), PANES);
    }

    /// The window has its tabs from the machine again, as they are there by now.
    #[gpui::test]
    fn taking_the_workspace_back_keeps_them(cx: &mut TestAppContext) {
        let mut rig = rig(cx);
        let taker = rig.machine.taken_by("other", rig.there);
        until(cx, "it is taken", |cx| {
            matches!(rig.status(cx), Some(RemoteStatus::Preempted { .. }))
        });
        rig.machine.open(rig.there, 3);
        drop(taker);
        rig.connect(cx);
        until(cx, "the new tab is there", |_| {
            let tabs = rig.win.app.read_with(&rig.win.vcx, |app, _| app.tabs.len());
            tabs == PANES.len() + 2
        });
        let shown: Vec<_> = ssh_shown(&rig.win).into_iter().flatten().collect();
        assert_eq!(shown, [SSH]);
        assert!(rig.machine.running().contains(&SSH));
    }
}

/// Drops the links of the SSH panes `win` has in its tabs. That is all that is
/// done: what is out in the background is not let on by it.
fn lose_links<const N: usize>(win: &Win, streams: [Stream; N]) {
    let lost: Vec<LocalPane> = win.app.read_with(&win.vcx, |app, cx| {
        let shown = app.tabs.iter().flat_map(|tab| tab.pane.terminals());
        let shown = shown.map(|view| view.read(cx));
        shown
            .filter(|view| view.ssh_spec().is_some())
            .map(|view| view.local_pane())
            .collect()
    });
    assert_eq!(lost.len(), N);
    drop(streams);
    let deadline = Instant::now() + Duration::from_secs(20);
    while lost.iter().any(LocalPane::has_link) {
        assert!(Instant::now() < deadline, "the links are still up");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The ones agreed to ended with their server. The next one counts from the
/// start again, and by the time it is asked has given a number of theirs to a
/// session somebody else is in.
#[gpui::test]
fn a_session_of_a_server_that_came_since_is_not_ended(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let streams = [SSH, MORE].map(|pane| ssh_tab_of(&mut win, pane, spec.clone()));
    let from = workspace_of(&win);
    cx.run_until_parked();

    starts_leaving(&mut win);
    daemon.start_afresh(&[SSH]);
    lose_links(&win, streams);
    until(cx, "the switch goes on", |cx| {
        assert!(!cx.has_pending_prompt(), "they are over");
        workspace_of(&win) != from
    });
    daemon.wait_until_quiet(&win.vcx);
    assert_eq!((daemon.runs(SSH), daemon.times_ended(MORE)), (true, 0));
}

/// The same with one that cannot be told from the server before it.
#[gpui::test]
fn a_session_that_may_be_another_ones_is_told_about(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    daemon.has_no_name();
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let stream = ssh_tab_of(&mut win, SSH, spec);
    let from = workspace_of(&win);
    cx.run_until_parked();

    starts_leaving(&mut win);
    lose_links(&win, [stream]);
    until(cx, "it is told", |cx| cx.has_pending_prompt());
    assert_eq!(asked(cx).0, "1 SSH session may still be running");
    answer(cx, "Continue Anyway");
    assert_ne!(workspace_of(&win), from);
    daemon.wait_until_quiet(&win.vcx);
    assert!(daemon.runs(SSH));
}

/// The window is all that lost its connection.
#[gpui::test]
fn a_session_whose_link_drops_as_it_is_left_is_ended(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let stream = ssh_tab_of(&mut win, SSH, spec);
    let from = workspace_of(&win);
    cx.run_until_parked();

    starts_leaving(&mut win);
    lose_links(&win, [stream]);
    until(cx, "the switch goes on", |_| workspace_of(&win) != from);
    assert_eq!(daemon.times_ended(SSH), 1);
}

/// Closes the SSH tab and the SSH split that `win` has, whose hosts are not
/// asked about.
fn close_both(win: &mut Win, daemon: &FakeDaemon) {
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        app.close_tab(1, window, cx);
        let split = app.tabs[0].pane.terminals().remove(1);
        app.close_pane_after_unsaved(split.entity_id(), window, cx);
    });
    assert_eq!(ssh_shown(win), [[0; 0]]);
    daemon.wait_until_quiet(&win.vcx);
}

/// An SSH pane that is over stays until it is closed. In the window of another
/// machine no layout has its number, which the next server here gives out again.
#[gpui::test]
fn closing_a_pane_leaves_the_one_that_got_its_number_alone(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let spec = a_host_that_is_not_asked_about(cx);
    let [mut win] = windows(cx, [true]);
    let streams = [
        ssh_split(&mut win, SSH),
        ssh_tab_of(&mut win, MORE, spec.clone()),
    ];
    cx.run_until_parked();
    daemon.start_afresh(&[SSH, MORE]);
    lose_links(&win, streams);
    cx.run_until_parked();
    close_both(&mut win, &daemon);
    assert!(daemon.runs(SSH) && daemon.runs(MORE));
}

/// Whether or not it was found out before that which server they are on.
#[gpui::test]
fn closing_a_pane_ends_its_session(cx: &mut TestAppContext) {
    launch(cx, false);
    let spec = a_host_that_is_not_asked_about(cx);
    for has_a_name in [true, false] {
        let daemon = FakeDaemon::running(&[SSH, MORE]);
        if !has_a_name {
            daemon.has_no_name();
        }
        let [mut win] = windows(cx, [true]);
        let _streams = [
            ssh_split_of(&mut win, SSH, spec.clone()),
            ssh_tab_of(&mut win, MORE, spec.clone()),
        ];
        close_both(&mut win, &daemon);
        assert_eq!([SSH, MORE].map(|pane| daemon.times_ended(pane)), [1, 1]);
    }
}
