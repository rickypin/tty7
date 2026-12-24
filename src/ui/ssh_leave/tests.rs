use crate::core::config::Config;
use crate::core::session::{
    RemoteRef, RemoteTarget, Session, SessionTab, WindowView, WindowViews, WorkspaceId,
    WorkspaceStore,
};
use crate::daemon::protocol::{DaemonMsg, NativeSshSpec};
use crate::terminal::view::{quiet_test_ssh_pane, quiet_test_ssh_pane_with};
use crate::ui::app::Tab;
use crate::ui::app::quit_gpui_tests::{Win, launch, left, open_window};
use crate::ui::app::unplaced_pane_gpui_tests::FakeDaemon;
use crate::ui::i18n::{L10nKey, t};
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::windows::{ServerAtQuit, WindowRegistry};
use gpui::TestAppContext;
use std::time::{Duration, Instant};
use tty7_core::core::machine::{LayoutDelta, TabId};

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
    wins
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
    win.app.update_in(&mut win.vcx, |app, window, cx| {
        let (view, stream) = quiet_test_ssh_pane(pane, window, cx);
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
/// has nothing left to end: its number can be another pane's by now.
#[gpui::test]
fn only_sessions_that_would_be_lost_are_asked_about(cx: &mut TestAppContext) {
    launch(cx, false);
    let daemon = FakeDaemon::running(&[SSH, MORE]);
    let [mut here, mut there] = windows(cx, [false, true]);
    let _recorded = ssh_tab(&mut here, SSH);
    let _over = ssh_tab(&mut there, MORE);
    there.app.update_in(&mut there.vcx, |app, _, cx| {
        let view = app.tabs[1].pane.terminals().remove(0);
        view.update(cx, |view, _| view.terminal.exited = true);
    });

    for win in [&mut here, &mut there] {
        let from = workspace_of(win);
        switch_away(win);
        assert!(!cx.has_pending_prompt());
        assert_ne!(workspace_of(win), from);
    }
    assert!(daemon.runs(SSH) && daemon.runs(MORE));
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

    assert!(!win.vcx.simulate_close());
    let (_, body) = asked(cx);
    assert!(
        body.contains("also ends 1 SSH session") && body.ends_with("me@build-box"),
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
    let front = cx.update(|cx| cx.active_window()).map(|w| w.window_id());
    let window = there
        .vcx
        .update(|window, _| window.window_handle().window_id());
    assert_eq!(front, Some(window), "it comes forward to ask");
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
        tabs: tabs
            .iter()
            .map(|id| SessionTab {
                tree_id: *id,
                ..tab_on_the_machine()
            })
            .collect(),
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

fn tab_on_the_machine() -> SessionTab {
    serde_json::from_str(r#"{"pane":{"Leaf":{"pane_id":1}}}"#).unwrap()
}

/// Another client can close a tab on the machine that has an SSH pane of this
/// computer split into it here.
#[gpui::test]
fn a_tab_closed_elsewhere_leaves_its_ssh_pane(cx: &mut TestAppContext) {
    launch(cx, false);
    let [mut win] = windows(cx, [true]);
    let _stream = ssh_split(&mut win, SSH);
    let kept = win.app.update_in(&mut win.vcx, |app, window, cx| {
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
    assert_eq!(
        crate::terminal::RemoteTerminal::end_local_panes(&[SSH, MORE]),
        [SSH]
    );
    drop(daemon);
    crate::daemon::transport::remove_stale_endpoint();
    assert!(crate::terminal::RemoteTerminal::end_local_panes(&[SSH]).is_empty());
}
