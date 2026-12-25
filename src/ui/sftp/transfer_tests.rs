//! What the panel knows of transfers while it goes from one SSH pane to
//! another, and while the daemon that runs them is restarted or does not
//! answer.
#![cfg(test)]

use crate::core::config::RightPanelTab;
use crate::core::session::{RemoteTarget, WorkspaceId};
use crate::daemon::protocol::{
    ClientMsg, DaemonMsg, RemoteContext, RemoteKind, SftpEntry, SftpEntryKind, SftpJobProgress,
    SftpJobState, SftpOp, SftpOpResult, SftpTransferKind, SftpTransferSpec, SshPhase, WorkspaceOp,
};
use crate::daemon::ssh::sftp::{remote_basename, upload_temp_name};
use crate::daemon::ssh::workspace::job_key;
use crate::daemon::transport;
use crate::terminal::view::quiet_test_ssh_pane;
use crate::terminal::{LocalPane, PaneWorkspace};
use crate::ui::app::last_drawn_gpui_tests::draw_and_close;
use crate::ui::app::{Tab, Tty7App, test_window};
use crate::ui::i18n::{L10nKey, t};
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::sftp::remote_parent;
use gpui::{
    ClipboardEntry, ClipboardItem, Entity, ExternalPaths, TestAppContext, VisualTestContext,
};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How a daemon can fail to cancel.
#[derive(Clone, Copy)]
enum NoCancel {
    Refuses,
    /// It takes the question and closes the link.
    HangsUp,
}

/// A file on the server behind this pane: the folder it is in, and its name.
type FarFile = (u64, String, String);

/// The daemon, and the servers behind the panes.
#[derive(Default)]
struct Far {
    jobs: Vec<SftpJobProgress>,
    last_job: u64,
    files: Vec<FarFile>,
    /// The next listing is answered with the files as they were at this moment.
    taken_before: Option<Vec<FarFile>>,
    no_cancel: Option<NoCancel>,
    /// No transfer can be started.
    no_start: bool,
    /// Nothing is said of the transfers there are.
    no_list: bool,
    /// The transfers that were told to stop, and have not done so yet.
    told_to_stop: Vec<u64>,
    /// What was asked for, in turn.
    asked: Vec<SftpTransferSpec>,
}

impl Far {
    fn start(&mut self, spec: SftpTransferSpec) -> u64 {
        self.last_job += 1;
        self.asked.push(spec.clone());
        let temp = remote_basename(&upload_temp_name(&spec.remote));
        self.put(spec.pane_id, &remote_parent(&spec.remote), &temp);
        self.jobs.push(SftpJobProgress {
            job_id: self.last_job,
            pane_id: spec.pane_id,
            kind: spec.kind,
            state: SftpJobState::Running,
            current: temp,
            bytes_done: 1,
            bytes_total: 10,
            error: None,
            local: spec.local.to_string_lossy().into_owned(),
            remote: spec.remote,
            taken: false,
        });
        self.last_job
    }

    fn put(&mut self, pane_id: u64, folder: &str, name: &str) {
        self.files.push((pane_id, folder.into(), name.into()));
    }

    /// The upload gets its name, and then counts as done.
    fn finish(&mut self, job_id: u64) {
        let job = self.jobs.iter_mut().find(|j| j.job_id == job_id).unwrap();
        let folder = remote_parent(&job.remote);
        let there = (job.pane_id, folder, job.current.clone());
        let file = self.files.iter_mut().find(|file| **file == there).unwrap();
        file.2 = remote_basename(&job.remote);
        job.state = SftpJobState::Done;
    }

    /// The upload ends at a file that is there, and that it was not to replace.
    fn find_taken(&mut self, job_id: u64) {
        let job = self.jobs.iter_mut().find(|j| j.job_id == job_id).unwrap();
        let folder = remote_parent(&job.remote);
        let temp = (job.pane_id, folder, job.current.clone());
        self.files.retain(|file| *file != temp);
        job.state = SftpJobState::Error;
        job.error = Some(format!("{} is already on the server", job.remote));
        job.taken = true;
    }

    /// Those that were told to stop have done so.
    fn stop(&mut self) {
        for job_id in self.told_to_stop.drain(..) {
            let job = self.jobs.iter_mut().find(|j| j.job_id == job_id).unwrap();
            if job.state == SftpJobState::Running {
                job.state = SftpJobState::Cancelled;
            }
        }
    }

    /// Another process in its place knows of no transfer, and counts from 1.
    fn restart(&mut self) {
        self.jobs.clear();
        self.last_job = 0;
    }

    fn jobs_of(&self, pane_id: u64) -> Vec<SftpJobProgress> {
        let of_pane = self.jobs.iter().filter(|j| j.pane_id == pane_id);
        of_pane.cloned().collect()
    }

    fn answer(&mut self, msg: ClientMsg) -> Option<DaemonMsg> {
        Some(match msg {
            ClientMsg::SftpList { pane_id, path } => {
                let files = self.taken_before.take();
                let files = files.as_ref().unwrap_or(&self.files);
                let here = files
                    .iter()
                    .filter(|(pane, folder, _)| *pane == pane_id && *folder == path);
                DaemonMsg::SftpEntries(here.map(|(_, _, name)| entry(name)).collect())
            }
            ClientMsg::SftpOp {
                op: SftpOp::Realpath { .. },
                ..
            } => DaemonMsg::SftpOpResult(SftpOpResult::Link("/srv/app".into())),
            ClientMsg::SftpOp {
                pane_id,
                op: SftpOp::RemoveFile { path },
            } => {
                let gone = (pane_id, remote_parent(&path), remote_basename(&path));
                self.files.retain(|file| *file != gone);
                DaemonMsg::SftpOpResult(SftpOpResult::Done)
            }
            // What a paste makes and looks at.
            ClientMsg::SftpOp { op, .. } => DaemonMsg::SftpOpResult(match op {
                SftpOp::Mkdir { .. } | SftpOp::Chmod { .. } => SftpOpResult::Done,
                SftpOp::Stat { path } => SftpOpResult::Stat(SftpEntry {
                    kind: SftpEntryKind::Dir,
                    permissions: 0o700,
                    ..entry(&path)
                }),
                op => SftpOpResult::Error(format!("not here: {op:?}")),
            }),
            ClientMsg::SftpTransferStart(_) if self.no_start => {
                DaemonMsg::Error("the connection was lost".into())
            }
            ClientMsg::SftpTransferStart(spec) => DaemonMsg::SftpTransferStarted {
                job_id: self.start(spec),
            },
            ClientMsg::SftpTransferList { .. } if self.no_list => {
                DaemonMsg::Error("out of threads".into())
            }
            ClientMsg::OnWorkspace(req) => {
                let pane_id = job_key(req.workspace);
                return self.answer(match req.op {
                    WorkspaceOp::SftpTransferStart { spec } => {
                        ClientMsg::SftpTransferStart(SftpTransferSpec { pane_id, ..spec })
                    }
                    WorkspaceOp::SftpTransferList => ClientMsg::SftpTransferList { pane_id },
                    _ => return None,
                });
            }
            ClientMsg::SftpTransferList { pane_id } => {
                DaemonMsg::SftpTransferProgress(self.jobs_of(pane_id))
            }
            ClientMsg::SftpTransferCancel { job_id } => match self.no_cancel {
                Some(NoCancel::Refuses) => DaemonMsg::Error("out of threads".into()),
                Some(NoCancel::HangsUp) => return None,
                None => {
                    let job = self.jobs.iter().find(|j| j.job_id == job_id);
                    let pane_id = job.map(|job| job.pane_id);
                    self.told_to_stop.extend(pane_id.map(|_| job_id));
                    let jobs = pane_id.map(|pane_id| self.jobs_of(pane_id));
                    DaemonMsg::SftpTransferProgress(jobs.unwrap_or_default())
                }
            },
            _ => return None,
        })
    }
}

fn entry(name: &str) -> SftpEntry {
    SftpEntry {
        name: name.into(),
        kind: SftpEntryKind::File,
        size: 3,
        mtime: 0,
        permissions: 0o644,
        target_is_dir: false,
    }
}

/// A window with an SSH pane in each of two tabs, and the panel open over the
/// first.
struct Transfers {
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    far: Arc<Mutex<Far>>,
    links: Vec<transport::Stream>,
}

impl Transfers {
    fn new(cx: &mut TestAppContext) -> Self {
        crate::ui::i18n::set_locale("en");
        let (app, vcx) = test_window::harness(cx);
        let far = Arc::new(Mutex::new(Far::default()));
        let listener = transport::bind().expect("the scratch endpoint is free");
        std::thread::spawn({
            let far = far.clone();
            move || {
                for mut stream in listener.incoming().flatten() {
                    #[cfg(windows)]
                    let _ = transport::authenticate(&mut stream);
                    if let Ok(msg) = ClientMsg::read(&mut stream) {
                        let reply = far.lock().unwrap().answer(msg);
                        let _ = reply.map(|reply| reply.encode(&mut stream));
                    }
                }
            }
        });
        let mut this = Self {
            app,
            vcx,
            far,
            links: Vec::new(),
        };
        this.ssh_pane(0, 1);
        this.ssh_pane(1, 2);
        this.app.update_in(&mut this.vcx, |app, _, _| {
            app.right_panel_visible = true;
            app.right_panel_tab = RightPanelTab::Files;
            app.sftp_panel.tray_expanded = true;
        });
        this.show(0);
        assert_eq!(this.over(), (Some(1), "/srv/app".into()));
        this
    }

    fn far(&self) -> MutexGuard<'_, Far> {
        self.far.lock().unwrap()
    }

    /// Puts a connected SSH pane of this number into the tab.
    fn ssh_pane(&mut self, tab: usize, number: u64) {
        let view = self.app.update_in(&mut self.vcx, |app, window, cx| {
            let (view, mut link) = quiet_test_ssh_pane(number, window, cx);
            for msg in [
                DaemonMsg::RemoteContext(Some(RemoteContext {
                    kind: RemoteKind::NativeSsh,
                    argv: Vec::new(),
                    target: format!("server-{number}"),
                })),
                DaemonMsg::SshStatus {
                    phase: SshPhase::Connected,
                },
            ] {
                msg.encode(&mut link).unwrap();
            }
            self.links.push(link);
            let pane = Pane::leaf(PaneSlot::Ready(view.clone()));
            match app.tabs.get_mut(tab) {
                Some(tab) => tab.pane = pane,
                None => app.tabs.push(Tab::new(pane)),
            }
            view
        });
        let give_up = Instant::now() + Duration::from_secs(20);
        while !view.read_with(&self.vcx, |view, _| {
            matches!(view.ssh_phase(), Some(SshPhase::Connected))
        }) {
            assert!(Instant::now() < give_up, "the pane never connected");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn settle(&mut self) {
        self.app.update_in(&mut self.vcx, |_, _, cx| cx.notify());
        self.vcx.run_until_parked();
    }

    fn show(&mut self, tab: usize) {
        self.app
            .update_in(&mut self.vcx, |app, _, _| app.active = tab);
        self.settle();
    }

    /// Long enough for the panel to have asked how the transfers are, thrice.
    fn wait(&mut self) {
        for _ in 0..3 {
            self.vcx
                .executor()
                .advance_clock(Duration::from_millis(500));
            self.settle();
        }
    }

    fn over(&mut self) -> (Option<u64>, String) {
        let panel = |app: &Tty7App, _: &gpui::App| {
            let open = app.sftp_panel.open_pane.as_ref();
            (open.map(LocalPane::id), app.sftp_panel.cwd.clone())
        };
        self.app.read_with(&self.vcx, panel)
    }

    fn upload(&mut self, name: &str) -> u64 {
        self.upload_from(PathBuf::from(format!("/here/{name}")))
    }

    fn upload_from(&mut self, path: PathBuf) -> u64 {
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.sftp_upload_paths(vec![path], window, cx)
        });
        self.settle();
        self.far().last_job
    }

    /// The names the panel lists.
    fn names(&mut self) -> BTreeSet<String> {
        self.app.read_with(&self.vcx, |app, _| {
            let entries = app.sftp_panel.entries.iter();
            entries.map(|entry| entry.name.clone()).collect()
        })
    }

    /// The transfers in the tray, whether it is drawn or not.
    fn jobs(&mut self) -> Vec<(u64, SftpJobState)> {
        self.app.read_with(&self.vcx, |app, _| {
            let jobs = app.sftp_panel.jobs.iter();
            jobs.map(|job| (job.job_id, job.state)).collect()
        })
    }

    fn tray_is_up(&mut self) -> bool {
        self.app.update_in(&mut self.vcx, |app, _, cx| {
            app.sftp_transfers_footer(cx).is_some()
        })
    }

    fn tray_is_open(&mut self) -> bool {
        self.app
            .read_with(&self.vcx, |app, _| app.sftp_panel.tray_expanded)
    }

    fn put_the_tray_away(&mut self) {
        self.app
            .update_in(&mut self.vcx, |app, _, cx| app.sftp_dismiss_tray(cx));
        self.settle();
        assert!(!self.tray_is_up());
    }

    /// Whether the line of transfer 1 in the tray offers to replace.
    fn offers_to_replace(&mut self) -> bool {
        self.vcx.debug_bounds("sftp-replace-1").is_some()
    }

    fn click_replace(&mut self) {
        let button = self.vcx.debug_bounds("sftp-replace-1").expect("the button");
        self.vcx.simulate_click(button.center(), Default::default());
        self.settle();
    }

    /// What was asked for since the last time, and whether to replace.
    fn asked(&mut self) -> Vec<(String, bool)> {
        let asked = std::mem::take(&mut self.far().asked);
        let asked = asked.into_iter();
        asked
            .map(|spec| (spec.remote, !spec.keep_existing))
            .collect()
    }

    fn panes_with_dismissed(&mut self) -> usize {
        self.app
            .read_with(&self.vcx, |app, _| app.sftp_panel.dismissed_jobs.len())
    }

    /// Whether the line of this transfer in the tray says so.
    fn says_a_cancel_failed(&mut self, job_id: u64) -> bool {
        let line = match job_id {
            1 => "sftp-cancel-failed-1",
            2 => "sftp-cancel-failed-2",
            _ => unreachable!(),
        };
        self.vcx.debug_bounds(line).is_some()
    }

    fn cancel(&mut self, job_id: u64) {
        self.app
            .update_in(&mut self.vcx, |app, _, cx| app.sftp_cancel_job(job_id, cx));
        self.settle();
    }
}

const TEMP: &str = ".tty7-upload-";

/// The daemon numbers transfers from 1 again, and the pane that takes the place
/// of the old one has another number.
#[gpui::test]
fn a_transfer_after_a_restart_is_not_taken_for_one_put_away_before(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let before = s.upload("old.txt");
    s.far().finish(before);
    s.put_the_tray_away();

    s.far().restart();
    s.ssh_pane(0, 3);
    s.settle();
    assert_eq!(s.over(), (Some(3), "/srv/app".into()));
    assert_eq!(s.upload("new.txt"), before, "the same number");
    assert!(s.tray_is_up());
}

/// The pane can also get the number of the one before. The panel tells the two
/// transfers apart if it had a list in between, with neither of them.
#[gpui::test]
fn nor_if_the_pane_has_its_number_from_before_too(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let before = s.upload("old.txt");
    s.far().finish(before);
    s.put_the_tray_away();

    s.far().restart();
    s.ssh_pane(0, 1);
    s.wait();
    assert_eq!(s.panes_with_dismissed(), 0);
    assert_eq!(s.upload("new.txt"), before, "the same number");
    assert!(s.tray_is_up());
}

/// The history opens the tray also if there is nothing to show in it.
#[gpui::test]
fn an_empty_tray_that_is_put_away_leaves_nothing_behind(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    s.app
        .update_in(&mut s.vcx, |app, _, cx| app.sftp_toggle_history(cx));
    s.settle();
    assert!(s.tray_is_up());
    s.put_the_tray_away();
    assert_eq!(s.panes_with_dismissed(), 0);
}

#[gpui::test]
fn a_transfer_that_was_put_away_stays_away(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    s.upload("one.txt");
    s.put_the_tray_away();
    s.wait();
    assert!(!s.tray_is_up());

    s.show(1);
    s.wait();
    s.show(0);
    s.wait();
    assert_eq!(s.jobs().len(), 1);
    assert!(!s.tray_is_up(), "not brought back by a look elsewhere");

    s.upload("two.txt");
    assert!(s.tray_is_up(), "the next one is another matter");
}

#[gpui::test]
fn an_upload_that_ends_after_a_look_at_another_pane_is_listed_by_its_name(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let upload = s.upload("new.txt");
    s.show(1);
    s.wait();
    s.show(0);
    let listed = s.names();
    assert!(
        listed.len() == 1 && listed.iter().all(|name| name.contains(TEMP)),
        "{listed:?}"
    );

    s.far().finish(upload);
    s.wait();
    assert_eq!(s.jobs(), [(upload, SftpJobState::Done)]);
    assert_eq!(s.names(), ["new.txt".to_string()].into());
    let owed = |app: &Tty7App, _: &gpui::App| app.sftp_panel.uploads_awaiting_listing.len();
    assert_eq!(s.app.read_with(&s.vcx, owed), 0);
}

/// The panel is back over the pane, and its listing was taken just before the
/// upload got its name, but comes in after the word that it is done.
#[gpui::test]
fn a_listing_from_before_the_end_of_an_upload_is_not_the_last(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let upload = s.upload("new.txt");
    s.show(1);
    let far = s.far.clone();
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        app.active = 0;
        app.sftp_close_browser(cx);
        app.sftp_to_the_pane_in_front(window, cx);
        let mut far = far.lock().unwrap();
        far.taken_before = Some(far.files.clone());
        far.finish(upload);
        drop(far);
        app.sftp_poll_jobs(cx);
    });
    s.settle();
    assert!(s.far().taken_before.is_none(), "it was asked for");
    s.wait();
    assert_eq!(s.names(), ["new.txt".to_string()].into());
}

#[gpui::test]
fn the_end_of_an_upload_does_not_call_off_the_way_to_another_folder(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let upload = s.upload("new.txt");
    s.far().put(1, "/srv/other", "there.txt");
    let far = s.far.clone();
    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_navigate("/srv/other".into(), cx);
        far.lock().unwrap().finish(upload);
        app.sftp_poll_jobs(cx);
    });
    s.wait();
    assert_eq!(s.over(), (Some(1), "/srv/other".into()));
    assert_eq!(s.names(), ["there.txt".to_string()].into());

    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_navigate("/srv/app".into(), cx)
    });
    s.settle();
    assert_eq!(s.over(), (Some(1), "/srv/app".into()));
    assert_eq!(s.names(), ["new.txt".to_string()].into());
}

#[gpui::test]
fn a_cancel_that_fails_leaves_the_transfer_and_says_why(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let upload = s.upload("new.txt");
    let running = [(upload, SftpJobState::Running)];
    for (no_cancel, why) in [
        (NoCancel::Refuses, "out of threads"),
        (NoCancel::HangsUp, "no answer"),
    ] {
        s.far().no_cancel = Some(no_cancel);
        s.cancel(upload);
        assert_eq!(s.jobs(), running, "{why}: it goes on");
        s.wait();
        assert_eq!(s.jobs(), running);
        assert!(
            s.says_a_cancel_failed(upload),
            "{why}: still said after the list has come in again"
        );
        let said = s.app.read_with(&s.vcx, |app, _| {
            app.sftp_panel.cancel_failed[&upload].clone()
        });
        match no_cancel {
            NoCancel::Refuses => assert_eq!(said, why),
            NoCancel::HangsUp => assert!(!said.is_empty()),
        }

        s.far().no_cancel = None;
        s.cancel(upload);
        assert_eq!(s.jobs(), running, "told to stop, and still at it");
        assert!(!s.says_a_cancel_failed(upload), "{why}: it was told now");
        s.far().told_to_stop.clear();
    }

    s.cancel(upload);
    s.far().stop();
    s.wait();
    assert_eq!(s.jobs(), [(upload, SftpJobState::Cancelled)]);
}

/// The one that is cancelled is over and forgotten, which the panel does not
/// know yet. The daemon then answers with no transfer at all.
#[gpui::test]
fn a_cancel_of_a_transfer_that_is_gone_leaves_the_others(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let gone = s.upload("one.txt");
    let other = s.upload("two.txt");
    s.far().no_cancel = Some(NoCancel::Refuses);
    s.cancel(gone);
    assert!(s.says_a_cancel_failed(gone));
    s.far().no_cancel = None;
    s.far().jobs.retain(|job| job.job_id == other);
    s.cancel(gone);
    let running = SftpJobState::Running;
    assert_eq!(s.jobs(), [(gone, running), (other, running)], "as it was");
    assert!(!s.says_a_cancel_failed(gone), "this one did not fail");
    s.wait();
    assert_eq!(s.jobs(), [(other, running)]);
}

/// The answer to a cancel tells of the other transfers too.
#[gpui::test]
fn a_failed_cancel_is_forgotten_when_another_one_shows_it_moot(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let one = s.upload("one.txt");
    let other = s.upload("two.txt");
    s.far().no_cancel = Some(NoCancel::Refuses);
    s.cancel(one);
    assert!(s.says_a_cancel_failed(one));

    s.far().finish(one);
    s.far().no_cancel = None;
    s.cancel(other);
    let jobs = [(one, SftpJobState::Done), (other, SftpJobState::Running)];
    assert_eq!(s.jobs(), jobs);
    assert!(!s.says_a_cancel_failed(one));
}

#[gpui::test]
fn nothing_is_said_of_a_failed_cancel_once_the_transfer_is_over(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let one = s.upload("one.txt");
    let other = s.upload("two.txt");
    s.far().no_cancel = Some(NoCancel::Refuses);
    s.cancel(one);
    s.cancel(other);
    assert!(s.says_a_cancel_failed(one) && s.says_a_cancel_failed(other));

    s.far().finish(one);
    s.wait();
    assert!(!s.says_a_cancel_failed(one));
    assert!(s.says_a_cancel_failed(other), "that one goes on");
    let kept = s
        .app
        .read_with(&s.vcx, |app, _| app.sftp_panel.cancel_failed.len());
    assert_eq!(kept, 1, "its number can come back");
    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_close_browser(cx);
        assert!(app.sftp_panel.cancel_failed.is_empty(), "nor is it kept");
    });
}

/// Settings draw the app too. What came back to the panel used to go to the
/// window that drew it last, and nowhere once that one was shut.
#[gpui::test]
fn a_file_is_deleted_though_settings_are_shut_meanwhile(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    s.far().put(1, "/srv/app", "old.txt");
    s.app
        .update_in(&mut s.vcx, |app, _, cx| app.sftp_refresh(cx));
    s.settle();
    assert_eq!(s.names(), ["old.txt".to_string()].into());
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        app.sftp_delete_entry(entry("old.txt"), window, cx);
        app.open_settings_window_then(window, cx, None);
    });
    s.vcx.run_until_parked();
    let opened = s.app.read_with(&s.vcx, |app, _| app.settings_window);
    let (settings, _) = opened.expect("the settings window is open");
    s.vcx.simulate_prompt_answer(t(L10nKey::Delete));
    draw_and_close(&mut VisualTestContext::from_window(settings, &s.vcx));
    s.wait();
    assert_eq!(s.names(), BTreeSet::new());
    assert_eq!(s.far().files, []);
}

/// The listing on screen is from before `late.txt` came to the server.
#[gpui::test]
fn only_what_was_asked_about_is_to_be_replaced(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    s.far().put(1, "/srv/app", "old.txt");
    s.app
        .update_in(&mut s.vcx, |app, _, cx| app.sftp_refresh(cx));
    s.settle();
    s.far().put(1, "/srv/app", "late.txt");
    assert_eq!(s.names(), ["old.txt".to_string()].into());

    let names = ["old.txt", "late.txt", "new.txt"];
    let paths = names.map(|name| PathBuf::from(format!("/here/{name}")));
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        app.sftp_upload_paths(paths.into(), window, cx)
    });
    assert_eq!(s.far().asked, [], "not before the answer");
    s.vcx.simulate_prompt_answer(t(L10nKey::Replace));
    s.settle();
    s.upload("late.txt");
    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_download_entry(entry("old.txt"), cx)
    });
    assert_eq!(
        s.asked(),
        [
            ("/srv/app/old.txt".into(), true),
            ("/srv/app/late.txt".into(), false),
            ("/srv/app/new.txt".into(), false),
            ("/srv/app/late.txt".into(), false),
            ("/srv/app/old.txt".into(), false),
        ]
    );
}

/// There is not room for every name, and the answer is for all of them.
#[gpui::test]
fn the_question_says_how_many_are_to_be_replaced(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let names = ["a", "b", "c", "d", "e"];
    for name in names {
        s.far().put(1, "/srv/app", name);
    }
    s.app
        .update_in(&mut s.vcx, |app, _, cx| app.sftp_refresh(cx));
    s.settle();
    for (count, said) in [(3, "a, b, c"), (5, "a, b, c, … (5)")] {
        let paths = names[..count].iter().map(PathBuf::from).collect();
        s.app.update_in(&mut s.vcx, |app, window, cx| {
            app.sftp_upload_paths(paths, window, cx)
        });
        let (_, body) = s.vcx.pending_prompt().expect("the question");
        assert_eq!(
            body,
            format!("{said} already exist on the server. Uploading overwrites them.")
        );
        s.vcx.simulate_prompt_answer(t(L10nKey::Replace));
        s.settle();
        assert_eq!(s.asked().len(), count);
    }
}

/// The file came to the server after the folder was listed.
#[gpui::test]
fn an_upload_that_found_its_name_taken_offers_to_replace(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    s.far().put(1, "/srv/app", "late.txt");
    let refused = s.upload("late.txt");
    s.app
        .update_in(&mut s.vcx, |app, _, _| app.sftp_panel.tray_expanded = false);
    s.wait();
    assert!(!s.tray_is_open(), "nothing to say yet");
    s.far().find_taken(refused);
    s.wait();
    assert!(s.tray_is_open(), "it says why");
    assert_eq!(s.names(), ["late.txt".to_string()].into());

    s.click_replace();
    assert!(
        !s.vcx.has_pending_prompt(),
        "a file, and the button says it all"
    );
    let asked = std::mem::take(&mut s.far().asked);
    assert_eq!(asked.len(), 2);
    let agreed = SftpTransferSpec {
        keep_existing: false,
        ..asked[0].clone()
    };
    assert_eq!(asked[1], agreed);
    assert!(!s.offers_to_replace(), "answered");
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        app.sftp_replace_taken(refused, window, cx);
        app.sftp_toggle_history(cx);
    });
    s.settle();
    assert_eq!(s.jobs().len(), 2, "both are in the history");
    assert!(!s.offers_to_replace());
    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_toggle_history(cx);
        app.sftp_toggle_tray(cx);
    });
    s.wait();
    assert_eq!(s.far().asked, [], "once is enough");
    assert!(!s.tray_is_open(), "nor does it open again by itself");

    // Dropped once more, it is a name the panel knows of.
    s.upload("late.txt");
    assert_eq!(s.far().asked, []);
    s.vcx.simulate_prompt_answer(t(L10nKey::Replace));
    s.settle();
    assert_eq!(s.far().asked, [agreed]);
}

/// To put a line away is no answer to what it asks, least of all before it does.
#[gpui::test]
fn an_upload_that_was_put_away_still_offers_to_replace(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let refused = s.upload("late.txt");
    s.put_the_tray_away();
    s.wait();
    assert!(!s.tray_is_up());
    s.far().find_taken(refused);
    s.wait();
    assert!(s.offers_to_replace(), "it is back");

    s.put_the_tray_away();
    s.wait();
    assert!(!s.tray_is_up(), "and does not come back again");
    s.app
        .update_in(&mut s.vcx, |app, _, cx| app.sftp_toggle_history(cx));
    s.settle();
    s.asked();
    s.click_replace();
    assert_eq!(s.asked(), [("/srv/app/late.txt".into(), true)]);
}

/// The button is there with the line, and the panel may still be busy with a
/// listing then. That it has been told of the end after that brings nothing back.
#[gpui::test]
fn an_answer_that_comes_before_the_listing_counts(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let refused = s.upload("late.txt");
    s.app
        .update_in(&mut s.vcx, |app, _, _| app.sftp_panel.loading = true);
    s.far().find_taken(refused);
    s.wait();
    s.click_replace();
    s.app.update_in(&mut s.vcx, |app, _, _| {
        app.sftp_panel.loading = false;
        app.sftp_panel.tray_expanded = false;
    });
    s.wait();
    assert_eq!(s.names(), BTreeSet::from([s.far().jobs[1].current.clone()]));
    assert!(!s.tray_is_open());
    s.far().jobs.truncate(1);
    s.wait();
    assert_eq!(s.jobs(), [(refused, SftpJobState::Error)]);
    assert!(!s.tray_is_up(), "the line stays away");
}

#[gpui::test]
fn an_upload_that_cannot_start_again_leaves_the_offer(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let refused = s.upload("late.txt");
    s.far().find_taken(refused);
    s.wait();
    s.asked();
    s.far().no_start = true;
    s.click_replace();
    let error = s
        .app
        .read_with(&s.vcx, |app, _| app.sftp_panel.action_error.clone());
    assert_eq!(error.as_deref(), Some("the connection was lost"));
    s.wait();
    assert!(s.offers_to_replace());

    s.far().no_start = false;
    s.click_replace();
    assert_eq!(s.asked(), [("/srv/app/late.txt".into(), true)]);
    assert!(!s.offers_to_replace());
}

/// Its line may be about one file in it, and the answer is about them all.
#[gpui::test]
fn a_folder_is_asked_about_before_it_is_replaced(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let here = tempfile::tempdir().unwrap();
    let folder = here.path().join("up");
    std::fs::create_dir(&folder).unwrap();
    let refused = s.upload_from(folder);
    s.far().find_taken(refused);
    s.wait();
    assert_eq!(s.asked(), [("/srv/app/up".into(), false)]);

    s.click_replace();
    let (title, body) = s.vcx.pending_prompt().expect("the question");
    assert_eq!(title, t(L10nKey::SftpReplaceTitle));
    let and_so = "already exists on the server. Uploading overwrites it.";
    assert_eq!(body, format!("up {and_so}"));
    s.vcx.simulate_prompt_answer(t(L10nKey::Cancel));
    s.settle();
    assert_eq!(s.asked(), []);

    // From another folder, the name alone would be that of one in there.
    s.app.update_in(&mut s.vcx, |app, _, cx| {
        app.sftp_navigate("/srv/other".into(), cx)
    });
    s.settle();
    s.click_replace();
    let (_, body) = s.vcx.pending_prompt().expect("the question");
    assert_eq!(body, format!("/srv/app/up {and_so}"));
    s.vcx.simulate_prompt_answer(t(L10nKey::Replace));
    s.settle();
    assert!(!s.offers_to_replace());
    let asked = std::mem::take(&mut s.far().asked);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].remote, "/srv/app/up");
    assert!(asked[0].recursive && !asked[0].keep_existing);
}

/// As those pasted together are. The name it has here is another one's there.
#[gpui::test]
fn an_upload_under_a_numbered_name_replaces_what_has_that_name(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let refused = s.far().start(SftpTransferSpec {
        pane_id: 1,
        kind: SftpTransferKind::Upload,
        local: "/here/notes.txt".into(),
        remote: "/srv/paste/notes (2).txt".into(),
        recursive: false,
        keep_existing: true,
    });
    s.far().find_taken(refused);
    s.wait();
    s.asked();
    s.click_replace();
    assert_eq!(s.asked(), [("/srv/paste/notes (2).txt".into(), true)]);
}

/// The first list of the pane does not come in, and the lines of the one before
/// would send their files to the wrong server.
#[gpui::test]
fn the_line_of_another_pane_replaces_nothing_in_this_one(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let refused = s.upload("late.txt");
    s.far().find_taken(refused);
    s.wait();
    assert!(s.offers_to_replace());
    s.asked();
    s.far().no_list = true;
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        let line = app.sftp_panel.jobs[0].clone();
        let no_cancel = &mut app.sftp_panel.cancel_failed;
        no_cancel.insert(refused, "no answer".into());
        app.active = 1;
        app.sftp_to_the_pane_in_front(window, cx);
        assert!(app.sftp_panel.jobs_error.is_some());
        assert_eq!(app.sftp_panel.jobs, [], "it is not about this pane");
        assert!(app.sftp_panel.cancel_failed.is_empty(), "nor is this");

        // Nor would it do anything if it were there.
        assert!(!app.sftp_offers_to_replace(&line));
        app.sftp_panel.jobs = vec![line];
        app.sftp_replace_taken(refused, window, cx);
    });
    assert_eq!(s.asked(), []);
}

/// The transfers of a remote workspace are the same in all of its panes.
#[gpui::test]
fn an_answer_in_a_workspace_counts_in_its_other_panes(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let spec = r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#;
    let workspace = PaneWorkspace {
        workspace: WorkspaceId::new(),
        target: RemoteTarget::direct("me", "build-box", 22),
        spec: Ok(serde_json::from_str(spec).unwrap()),
        label: None,
        resize_echo: false,
        size_lease: false,
    };
    let refused = s.far().start(SftpTransferSpec {
        pane_id: job_key(workspace.workspace),
        kind: SftpTransferKind::Upload,
        local: "/here/late.txt".into(),
        remote: "/srv/app/late.txt".into(),
        recursive: false,
        keep_existing: true,
    });
    s.far().find_taken(refused);
    s.asked();
    let far = s.far.clone();
    // In one go: drawn, the panel would show the workspace's own files instead.
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        for tab in [0, 1] {
            let pane = app.tabs[tab].pane.focused_or_first(window, cx).unwrap();
            pane.update(cx, |pane, _| pane.set_workspace(Some(workspace.clone())));
        }
        app.sftp_close_browser(cx);
        app.sftp_to_the_pane_in_front(window, cx);
        assert!(app.sftp_transfers_footer(cx).is_some());
        app.sftp_replace_taken(refused, window, cx);
        let mut daemon = far.lock().unwrap();
        assert_eq!(daemon.asked.len(), 1);
        assert!(!daemon.asked[0].keep_existing);
        daemon.jobs.truncate(1);
        drop(daemon);

        app.active = 1;
        app.sftp_to_the_pane_in_front(window, cx);
        let line = app.sftp_panel.jobs[0].clone();
        assert!(line.taken && line.job_id == refused);
        assert!(!app.sftp_offers_to_replace(&line), "answered");
        assert!(app.sftp_transfers_footer(cx).is_none(), "and put away");
        app.sftp_replace_taken(refused, window, cx);
        let mut daemon = far.lock().unwrap();
        assert_eq!(daemon.asked.len(), 1);
        daemon.jobs.clear();
        drop(daemon);
        app.sftp_poll_jobs(cx);
        let kept = &app.sftp_panel.replaced_jobs;
        assert!(kept.is_empty(), "its number can come back");
    });
}

/// The daemon was restarted, and has given the number to a transfer of the
/// other pane. Its line here would offer to replace on the wrong server.
#[gpui::test]
fn the_answer_to_a_cancel_brings_no_transfer_of_another_pane(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let upload = s.upload("new.txt");
    let mut others = s.far().asked[0].clone();
    others.pane_id = 2;
    s.far().restart();
    assert_eq!(s.far().start(others.clone()), upload, "the same number");
    let refused = s.far().start(others);
    s.far().find_taken(refused);
    s.cancel(upload);
    assert_eq!(s.jobs(), [(upload, SftpJobState::Running)], "as it was");
    s.wait();
    assert_eq!(s.jobs(), [], "this pane has none");
}

/// They go into one folder made for the paste.
#[gpui::test]
fn files_of_one_name_all_arrive_when_pasted(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let here = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for from in ["a", "b"] {
        let from = here.path().join(from);
        std::fs::create_dir_all(from.join("logs")).unwrap();
        std::fs::write(from.join("notes.txt"), "").unwrap();
        paths.extend([from.join("logs"), from.join("notes.txt")]);
    }
    s.vcx.write_to_clipboard(ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(paths.into()))],
    });
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        let pane = app.tabs[0].pane.focused_or_first(window, cx).unwrap();
        pane.update(cx, |pane, cx| pane.paste_from_clipboard(cx));
    });
    s.settle();
    let asked = s.asked();
    let folder = remote_parent(&asked[0].0);
    let names = ["logs", "notes.txt", "logs (2)", "notes (2).txt"];
    let paths = names.map(|name| format!("{folder}/{name}"));
    assert_eq!(asked, paths.clone().map(|path| (path, false)));

    s.links[0]
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let pasted = loop {
        match ClientMsg::read(&mut s.links[0]).expect("the paste") {
            ClientMsg::Input(bytes) => break String::from_utf8(bytes).unwrap(),
            _ => continue,
        }
    };
    let unquoted = pasted.replace(['\'', '"'], "");
    assert_eq!(unquoted, format!("{} ", paths.join(" ")));
}

#[gpui::test]
fn any_other_failure_offers_nothing_to_replace(cx: &mut TestAppContext) {
    let mut s = Transfers::new(cx);
    let failed = s.upload("new.txt");
    s.far().find_taken(failed);
    s.far().jobs[0].taken = false;
    s.wait();
    assert_eq!(s.jobs(), [(failed, SftpJobState::Error)]);
    assert!(!s.offers_to_replace());
    s.app.update_in(&mut s.vcx, |app, window, cx| {
        app.sftp_replace_taken(failed, window, cx)
    });
    assert_eq!(s.far().asked.len(), 1, "nor does it");
}
