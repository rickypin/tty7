//! Stopping and deleting a workspace of another machine: what the user is told
//! about its shells is what becomes of them.

use gpui::TestAppContext;

use super::end_workspace_gpui_tests::{has_window, is_open, press, window_id, workspace_of};
use super::*;
use crate::core::session::{WindowView, WindowViews};
use crate::ui::app::quit_gpui_tests::{Win, launch, open_window};
use crate::ui::fake_machine::FakeMachine;
use crate::ui::machine_mirror::MachineMirrors;
use crate::ui::remote_workspace::{PUMP_TICK, RemoteLinks, RemoteStatus};

const PANES: [u64; 2] = [1, 2];
const BOTH_WAYS: [Way; 2] = [
    ("Stop", confirm_and_stop as Ask),
    ("Delete", confirm_and_delete as Ask),
];
type Way = (&'static str, Ask);
type Ask = fn(&mut App, &mut Window, WorkspaceId);

/// A window on a workspace of a machine that is connected, and another one to
/// end that workspace from.
struct Rig {
    machine: FakeMachine,
    /// The workspace by the id it has on the machine, and by the one it has here.
    there: WorkspaceId,
    here: WorkspaceId,
    win: Win,
    window: gpui::WindowId,
    asking: Win,
}

fn rig(cx: &mut TestAppContext) -> Rig {
    launch(cx, false);
    let machine = FakeMachine::new();
    let there = machine.workspace(&PANES);
    let (mut win, here) = machine.window_on(cx, there, &PANES);
    let window = window_id(&mut win);
    let asking = open_window(cx);
    let rig = Rig {
        machine,
        there,
        here,
        win,
        window,
        asking,
    };
    rig.connect(cx);
    rig
}

/// Connects to the machine as the switcher of `win` does.
fn connect_from(win: &mut Win, cx: &mut TestAppContext) {
    cx.update(|cx| {
        win.app.update(cx, |app, cx| {
            let choice = crate::ui::remote_connect::HostChoice {
                target: FakeMachine::target(),
                label: "build box".into(),
                detail: String::new(),
            };
            app.connect_to_host(choice, cx)
        })
    });
    cx.run_until_parked();
}

impl Rig {
    fn connect(&self, cx: &mut TestAppContext) {
        cx.update(|cx| RemoteLinks::retry_now(cx, self.here));
        self.machine.wait_for(cx, "connected", |cx| {
            cx.executor().advance_clock(PUMP_TICK);
            let mut attached = self.machine.attached();
            attached.sort_unstable();
            attached == PANES
                && cx.update(|cx| {
                    let known = pane_count_query(cx, self.here);
                    RemoteLinks::status_of(cx, self.here) == Some(RemoteStatus::Attached)
                        && known.is_some_and(|q| q.claimed.len() == PANES.len())
                })
        });
    }

    fn go_away(&self, cx: &mut TestAppContext) {
        self.machine.set_away(true);
        self.machine.wait_for(cx, "the link is lost", |cx| {
            cx.executor().advance_clock(PUMP_TICK);
            cx.update(|cx| RemoteLinks::status_of(cx, self.here)) != Some(RemoteStatus::Attached)
        });
    }

    /// Asks for the end of the workspace, and gives what the question says.
    fn ask(&mut self, cx: &mut TestAppContext, ask: Ask) -> Option<String> {
        press(&mut self.asking, self.here, ask);
        cx.pending_prompt().map(|(_, detail)| detail)
    }

    fn answer(&self, cx: &mut TestAppContext, answer: &str) {
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
    }

    fn wait_until_gone(&self, cx: &mut TestAppContext) {
        self.machine.wait_for(cx, "it is gone there", |_| {
            !self.machine.has(self.there) && self.machine.running().is_empty()
        });
    }

    /// Whether it is on the list, and stays there.
    fn is_listed(&self, cx: &mut TestAppContext) -> bool {
        for _ in 0..4 {
            cx.run_until_parked();
            cx.executor().advance_clock(PUMP_TICK);
        }
        cx.update(|cx| WorkspaceStore::all(cx).get(self.here).is_some())
    }

    /// How often the user was told that something did not work.
    fn told(&self, cx: &mut TestAppContext) -> usize {
        use gpui_component::WindowExt as _;
        cx.run_until_parked();
        let mut told = 0;
        for window in cx.windows() {
            let _ = cx.update_window(window, |_, window, cx| {
                told += window.notifications(cx).len();
            });
        }
        told
    }

    /// Nothing has happened, and the user knows.
    #[track_caller]
    fn assert_kept(&self, cx: &mut TestAppContext) {
        assert_eq!(self.told(cx), 1, "nobody said that it did not work");
        assert!(is_open(cx, self.here));
        assert!(has_window(cx, self.window));
        assert_eq!(self.machine.running(), PANES);
        assert!(self.machine.has(self.there));
    }

    /// It is gone from here, and as it was on its machine.
    #[track_caller]
    fn assert_let_go_of(&self, cx: &mut TestAppContext) {
        assert!(!self.is_listed(cx));
        assert!(!has_window(cx, self.window));
        assert_eq!(self.told(cx), 0);
        assert_eq!(self.machine.running(), PANES);
        assert!(self.machine.has(self.there));
    }
}

#[gpui::test]
fn a_stop_that_cannot_reach_the_shells_is_not_offered(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    rig.go_away(cx);
    assert_eq!(rig.ask(cx, confirm_and_stop), None);
    rig.assert_kept(cx);
}

#[gpui::test]
fn a_delete_that_cannot_reach_the_shells_says_they_keep_running(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    rig.go_away(cx);
    let said = rig.ask(cx, confirm_and_delete).expect("a question");
    assert!(said.contains("keep running"), "{said}");
    assert!(is_open(cx, rig.here), "it waits for the answer");
    rig.answer(cx, "Delete");
    rig.assert_let_go_of(cx);

    // As the question says, connecting to the machine lists it again.
    rig.machine.set_away(false);
    connect_from(&mut rig.asking, cx);
    cx.update(|cx| {
        let views = &WorkspaceStore::all(cx).views;
        let listed = views.iter().filter_map(|view| view.host.as_ref());
        let listed: Vec<_> = listed.map(|host| host.workspace).collect();
        assert_eq!(listed, [rig.there]);
    });
}

/// The user disconnected, and neither asking nor ending connects again.
#[gpui::test]
fn ending_a_workspace_does_not_connect_to_its_machine(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    cx.update(|cx| RemoteLinks::disconnect(cx, FakeMachine::target().host_id()));
    let routes = rig.machine.routes();
    assert_eq!(rig.ask(cx, confirm_and_stop), None);
    rig.assert_kept(cx);
    let said = rig.ask(cx, confirm_and_delete).expect("a question");
    assert!(said.contains("keep running"), "{said}");
    rig.answer(cx, "Delete");
    assert!(!rig.is_listed(cx));
    assert_eq!(rig.machine.routes(), routes);
    assert_eq!(rig.machine.running(), PANES);
}

fn a_link_lost_before_the_answer(cx: &mut TestAppContext, (verb, ask): Way) {
    let mut rig = rig(cx);
    let said = rig.ask(cx, ask).expect("a question");
    assert!(said.contains("2 running shells will be ended"), "{said}");
    rig.go_away(cx);
    rig.answer(cx, verb);
    rig.assert_kept(cx);

    // Back again, it can be asked for again.
    rig.machine.set_away(false);
    rig.connect(cx);
    assert!(rig.ask(cx, ask).is_some());
    rig.answer(cx, verb);
    rig.machine
        .wait_for(cx, "the shells end", |_| rig.machine.running().is_empty());
}

#[gpui::test]
fn a_stop_whose_link_was_lost_before_the_answer_keeps_it_all(cx: &mut TestAppContext) {
    a_link_lost_before_the_answer(cx, BOTH_WAYS[0]);
}

#[gpui::test]
fn a_delete_whose_link_was_lost_before_the_answer_keeps_it_all(cx: &mut TestAppContext) {
    a_link_lost_before_the_answer(cx, BOTH_WAYS[1]);
}

/// Asked about while it could not be reached, the shells do keep running.
#[gpui::test]
fn a_link_that_is_back_before_the_answer_ends_no_shell(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    rig.go_away(cx);
    let said = rig.ask(cx, confirm_and_delete).expect("a question");
    assert!(said.contains("keep running"), "{said}");
    rig.machine.set_away(false);
    rig.connect(cx);
    rig.answer(cx, "Delete");
    rig.assert_let_go_of(cx);
}

#[gpui::test]
fn a_stop_ends_the_shells_and_keeps_the_workspace(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_stop).is_some());
    rig.answer(cx, "Stop");
    rig.machine
        .wait_for(cx, "the shells end", |_| rig.machine.running().is_empty());
    assert!(!has_window(cx, rig.window));
    assert!(rig.is_listed(cx));
    assert!(rig.machine.has(rig.there));
    assert_eq!(rig.told(cx), 0);
}

#[gpui::test]
fn a_delete_ends_the_shells_and_the_workspace(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let host = cx.update(|cx| WorkspaceStore::host_of(cx, rig.here));
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    rig.answer(cx, "Delete");
    rig.wait_until_gone(cx);
    assert!(!has_window(cx, rig.window));
    assert!(!rig.is_listed(cx));
    assert_eq!(rig.told(cx), 0);
    cx.update(|cx| {
        let known = MachineMirrors::machine(cx, host).expect("it was connected");
        assert!(known.workspaces.iter().all(|w| w.id != rig.there));
    });
}

/// A shell that cannot be ended still has a workspace that leads to it.
#[gpui::test]
fn a_delete_gets_to_all_the_shells_before_it_removes_the_workspace(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    let before = rig.machine.asked().len();
    rig.answer(cx, "Delete");
    rig.wait_until_gone(cx);
    let mut asked = rig.machine.asked().split_off(before);
    asked.retain(|a| ["pane_route", "workspace_remove"].contains(&a.as_str()));
    assert_eq!(asked, ["pane_route", "pane_route", "workspace_remove"]);
}

/// Another client opens a shell after the others have been looked up.
#[gpui::test]
fn a_delete_ends_a_shell_that_came_up_meanwhile(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    rig.machine
        .open_before_answering("pane_route", rig.there, 3);
    rig.answer(cx, "Delete");
    rig.wait_until_gone(cx);
    assert!(!rig.is_listed(cx));
    assert_eq!(rig.told(cx), 0);
}

/// The same, and it cannot be ended.
#[gpui::test]
fn a_shell_that_came_up_meanwhile_and_stays_is_reported(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    rig.machine
        .open_before_answering("workspace_remove", rig.there, 3);
    rig.machine.lose_its_panes_after(PANES.len());
    rig.answer(cx, "Delete");
    assert_eq!(rig.told(cx), 1);
    assert!(rig.is_listed(cx));
    assert!(!rig.machine.has(rig.there));
    assert!(rig.machine.running().contains(&3));
}

fn shells_that_cannot_be_ended(cx: &mut TestAppContext, (verb, ask): Way) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, ask).is_some());
    rig.machine.lose_its_panes();
    rig.answer(cx, verb);
    assert_eq!(rig.told(cx), 1);
    assert!(rig.is_listed(cx));
    assert_eq!(rig.machine.running(), PANES);
    assert!(rig.machine.has(rig.there), "its shells have a workspace");
}

#[gpui::test]
fn a_stop_that_fails_is_reported(cx: &mut TestAppContext) {
    shells_that_cannot_be_ended(cx, BOTH_WAYS[0]);
}

#[gpui::test]
fn a_delete_that_fails_is_reported_and_keeps_the_workspace(cx: &mut TestAppContext) {
    shells_that_cannot_be_ended(cx, BOTH_WAYS[1]);
}

#[gpui::test]
fn a_delete_the_machine_refuses_is_reported_and_keeps_the_workspace(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    rig.machine.lose_its_disk();
    rig.answer(cx, "Delete");
    assert_eq!(rig.told(cx), 1);
    assert!(rig.machine.has(rig.there));
    assert!(rig.is_listed(cx));
}

/// Another client was faster, and there is nothing left to delete.
#[gpui::test]
fn a_delete_of_what_is_gone_already_is_done(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    assert!(rig.ask(cx, confirm_and_delete).is_some());
    rig.machine.delete(rig.there);
    rig.answer(cx, "Delete");
    assert!(!rig.is_listed(cx));
    assert_eq!(rig.told(cx), 0);
}

/// Connected from a window of this computer, a machine has its workspaces
/// listed, and nobody here has seen what is in them.
fn listed_only(cx: &mut TestAppContext) -> Rig {
    launch(cx, false);
    let machine = FakeMachine::new();
    let there = machine.workspace(&PANES);
    let (mut win, mut asking) = (open_window(cx), open_window(cx));
    let window = window_id(&mut win);
    cx.update(|cx| WorkspaceStore::install_for_test(cx, Default::default()));
    connect_from(&mut asking, cx);
    let here = cx.update(|cx| WorkspaceStore::all(cx).views[0].id);
    cx.update(|cx| assert!(pane_count_query(cx, here).is_none()));
    Rig {
        machine,
        there,
        here,
        win,
        window,
        asking,
    }
}

#[gpui::test]
fn a_workspace_that_was_never_open_here_is_deleted_there(cx: &mut TestAppContext) {
    let mut rig = listed_only(cx);
    let said = rig.ask(cx, confirm_and_delete).expect("a question");
    assert!(said.contains("2 running shells will be ended"), "{said}");
    rig.answer(cx, "Delete");
    rig.wait_until_gone(cx);
    assert!(!rig.is_listed(cx));
    assert_eq!(rig.told(cx), 0);
}

#[gpui::test]
fn a_workspace_that_was_never_open_here_is_stopped_there(cx: &mut TestAppContext) {
    let mut rig = listed_only(cx);
    let said = rig.ask(cx, confirm_and_stop).expect("a question");
    assert!(said.contains("2 running shells will be ended"), "{said}");
    rig.answer(cx, "Stop");
    rig.machine
        .wait_for(cx, "the shells end", |_| rig.machine.running().is_empty());
    assert!(rig.is_listed(cx));
    assert!(rig.machine.has(rig.there));
    assert_eq!(rig.told(cx), 0);
}

/// The machine is connected, and does not say what is in the workspace.
fn a_workspace_that_cannot_be_looked_into(cx: &mut TestAppContext, ask: Ask) {
    let mut rig = listed_only(cx);
    rig.machine.cut_before_answering("workspace_tree");
    assert_eq!(rig.ask(cx, ask), None);
    assert_eq!(rig.told(cx), 1);
    assert!(rig.is_listed(cx));
    assert!(rig.machine.has(rig.there));
    assert_eq!(rig.machine.running(), PANES);
}

#[gpui::test]
fn a_stop_that_cannot_look_into_the_workspace_is_reported(cx: &mut TestAppContext) {
    a_workspace_that_cannot_be_looked_into(cx, confirm_and_stop);
}

#[gpui::test]
fn a_delete_that_cannot_look_into_the_workspace_is_reported(cx: &mut TestAppContext) {
    a_workspace_that_cannot_be_looked_into(cx, confirm_and_delete);
}

/// Connected, a machine is not said to be out of reach because its shells
/// cannot be counted, and a delete is not one from the list here alone.
fn shells_that_cannot_be_counted(cx: &mut TestAppContext, (verb, ask): Way) {
    let mut rig = rig(cx);
    rig.machine.lose_its_panes();
    let said = rig.ask(cx, ask).expect("a question");
    assert!(said.contains("could not be listed"), "{said}");
    assert!(said.contains("will be ended"), "{said}");
    rig.answer(cx, verb);
    assert_eq!(rig.told(cx), 1);
    assert!(rig.is_listed(cx));
    assert!(rig.machine.has(rig.there));
}

#[gpui::test]
fn a_stop_that_cannot_count_the_shells_still_tries(cx: &mut TestAppContext) {
    shells_that_cannot_be_counted(cx, BOTH_WAYS[0]);
}

#[gpui::test]
fn a_delete_that_cannot_count_the_shells_still_tries(cx: &mut TestAppContext) {
    shells_that_cannot_be_counted(cx, BOTH_WAYS[1]);
}

/// On this computer it is asked about and ended whatever is known of it, and
/// it is not spoken of as on a machine to connect to.
fn a_workspace_here_without_its_layout(cx: &mut TestAppContext, (verb, ask): Way) {
    launch(cx, false);
    let (mut win, mut asking) = (open_window(cx), open_window(cx));
    let window = window_id(&mut win);
    let here = workspace_of(&win);
    cx.update(|cx| {
        let view = WindowView {
            id: here,
            open: true,
            ..WindowView::default()
        };
        let views = WindowViews {
            views: vec![view],
            active: None,
        };
        WorkspaceStore::install_for_test(cx, views);
        assert!(pane_count_query(cx, here).is_none());
    });
    press(&mut asking, here, ask);
    let (_, said) = cx.pending_prompt().expect("a question");
    assert!(!said.contains("machine"), "{said}");
    cx.simulate_prompt_answer(verb);
    assert!(!has_window(cx, window));
    let kept = cx.update(|cx| WorkspaceStore::all(cx).get(here).is_some());
    assert_eq!(kept, verb == "Stop");
}

#[gpui::test]
fn a_workspace_here_is_stopped_without_its_layout(cx: &mut TestAppContext) {
    a_workspace_here_without_its_layout(cx, BOTH_WAYS[0]);
}

#[gpui::test]
fn a_workspace_here_is_deleted_without_its_layout(cx: &mut TestAppContext) {
    a_workspace_here_without_its_layout(cx, BOTH_WAYS[1]);
}

/// Its window goes in either case, and its files with it.
#[gpui::test]
fn a_file_nobody_saved_is_asked_about_first(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    rig.win.edit(None);
    rig.go_away(cx);
    let said = rig.ask(cx, confirm_and_delete).expect("a question");
    assert!(said.contains("keep running"), "{said}");
    rig.answer(cx, "Delete");
    assert!(is_open(cx, rig.here), "the file went with its window");
    rig.answer(cx, t(L10nKey::EditorDiscard));
    rig.assert_let_go_of(cx);
}
