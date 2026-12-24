//! Where the source control actions and palette commands land.
//!
//! One `ScmIntent` match, so the four ways of asking for a verb — the action,
//! the key binding, the palette entry and the button on the row — cannot drift
//! into meaning different things.

use gpui::{Context, PromptButton, PromptLevel, Window};

use std::sync::Arc;

use tty7_core::core::git::ops::{Destructive, GitOp, PullMode};
use tty7_core::core::git::status::{HeadState, WorkingTreeStatus};

use crate::core::config::DiffViewMode;
use crate::ui::app::Tty7App;
use crate::ui::host_ops::SharedHost;
use crate::ui::host_registry::HostRegistry;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;
use crate::ui::scm::state::RepoKey;

/// One entry point for every source control verb.
///
/// A single enum rather than fourteen methods: the actions, the palette and
/// the row buttons all want the same behaviour, and routing them through one
/// match is what keeps the three from drifting apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ScmIntent {
    Commit,
    CommitAmend,
    /// Commit, then send it on. Two operations rather than one, so the commit
    /// still stands if the network half fails — and strictly in that order:
    /// the send rides in the commit's [`ScmFollowUp`], because a push
    /// dispatched alongside the commit resolves the branch tip whenever the
    /// pool gets to it, and pushing the *old* tip reports success while
    /// sending nothing.
    CommitAndPush,
    CommitAndSync,
    StageAll,
    UnstageAll,
    DiscardAll,
    Refresh,
    Sync,
    Push,
    Pull,
    Fetch,
    CheckoutBranch,
    CreateBranch,
}

impl ScmIntent {
    /// Whether it changes or sends the branch that is checked out.
    fn takes_the_branch(self) -> bool {
        matches!(
            self,
            ScmIntent::Commit
                | ScmIntent::CommitAmend
                | ScmIntent::CommitAndPush
                | ScmIntent::CommitAndSync
                | ScmIntent::Sync
                | ScmIntent::Push
                | ScmIntent::Pull
        )
    }
}

/// What to run once an operation has landed *successfully*.
///
/// Compound verbs — commit-and-push, pull-then-push, discard-all's two halves
/// — are sequences, not bundles: the second operation only makes sense against
/// the repository the first one produced. Dispatching both into the worker
/// pool at once lets them race, so the second rides here and is started from
/// the first one's landing closure instead. A failed or cancelled first half
/// drops the follow-up.
#[derive(Clone, Debug)]
pub(crate) enum ScmFollowUp {
    /// Push, re-reading the (by then updated) status. For the branch the
    /// first half ran on: another one checked out meanwhile is not sent.
    Push(HeadState),
    /// Pull, then push — the whole sync sequence. For that branch as well.
    Sync(HeadState),
    /// One more operation, run without a second confirmation: the prompt that
    /// approved the first half covered this one too.
    Op(GitOp),
}

/// What a commit asked for in the panel goes by: the switch and the text as
/// they were at that moment, and not once the repository has been read.
struct CommitForm {
    amend: bool,
    message: String,
}

impl Tty7App {
    /// Fold the history section open or shut and remember it.
    pub(crate) fn scm_toggle_graph(&mut self, cx: &mut Context<Self>) {
        let next = !self.scm.graph.expanded;
        self.scm.graph.expanded = next;
        self.update_config(cx, |cfg| cfg.scm_graph_expanded = next);
        cx.notify();
    }

    /// Switch the changed-file list between flat and tree, and remember it.
    ///
    /// Global like `diff_view`: someone who reads changes by directory reads
    /// every repository's that way.
    pub(crate) fn scm_toggle_changes_tree(&mut self, cx: &mut Context<Self>) {
        let next = !cx.global::<crate::core::config::Config>().scm_changes_tree;
        self.update_config(cx, |cfg| cfg.scm_changes_tree = next);
        cx.notify();
    }

    /// Flip the diff overlay between side-by-side and unified.
    ///
    /// Global rather than per-overlay, matching `diffEditor.renderSideBySide`:
    /// someone who prefers unified prefers it for every file.
    pub(crate) fn toggle_diff_view_mode(&mut self, cx: &mut Context<Self>) {
        let next = match cx.global::<crate::core::config::Config>().diff_view {
            DiffViewMode::Split => DiffViewMode::Unified,
            DiffViewMode::Unified => DiffViewMode::Split,
        };
        self.update_config(cx, |cfg| cfg.diff_view = next);
        cx.notify();
    }

    /// Run one operation against a repository, asking first when it can lose
    /// work.
    ///
    /// The gate lives here rather than in `run_git_op` because
    /// [`GitOp::destructive`] is advice about what the user stands to lose,
    /// and only a window can ask them. `window.prompt` is the project's one
    /// confirmation mechanism — deleting a file in the tree already uses it —
    /// so no modal component is introduced for this.
    pub(crate) fn scm_op(
        &mut self,
        repo: RepoKey,
        op: GitOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scm_op_then(repo, op, None, window, cx);
    }

    /// [`scm_op`], with something to run once this operation has succeeded.
    /// Cancelling the confirmation drops the follow-up along with the op.
    pub(crate) fn scm_op_then(
        &mut self,
        repo: RepoKey,
        op: GitOp,
        then: Option<ScmFollowUp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if op.destructive().is_none() {
            if let Some(host) = HostRegistry::get(cx, repo.host) {
                self.run_git_op(host, repo.root, op, then, window, cx);
            }
            return;
        }
        self.scm_read_repo(
            repo,
            None,
            window,
            cx,
            move |app, repo, status, window, cx| app.scm_op_on(repo, &status, op, then, window, cx),
        );
    }

    /// [`scm_op_then`](Self::scm_op_then) on a repository that was just read.
    fn scm_op_on(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        op: GitOp,
        then: Option<ScmFollowUp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = HostRegistry::get(cx, repo.host) else {
            return;
        };
        let Some(loss) = op.destructive() else {
            self.run_git_op(host, repo.root, op, then, window, cx);
            return;
        };
        // Another question came up while the repository was read. Asking over
        // it would answer it with nothing.
        if crate::ui::prompt::is_open_in(window, cx) {
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &confirm_question(&op, loss),
            Some(&where_it_is(&repo, status)),
            &guarded_answers(confirm_verb(&op, loss)),
            cx,
        );
        let asked = status.head.clone();
        cx.spawn_in(window, async move |app, cx| {
            let Ok(1) = answer.await else { return };
            let _ = own_window::update(&app, cx, |app, window, cx| {
                app.scm_run_agreed(host, repo, asked, op, then, window, cx)
            });
        })
        .detach();
    }

    /// Run what the user has just agreed to, on the branch the question named.
    /// It can have been up for long, and another one been checked out.
    #[allow(clippy::too_many_arguments)]
    fn scm_run_agreed(
        &mut self,
        host: SharedHost,
        repo: RepoKey,
        asked: HeadState,
        op: GitOp,
        then: Option<ScmFollowUp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scm_read_repo(
            repo,
            Some(asked),
            window,
            cx,
            move |app, repo, _, window, cx| app.run_git_op(host, repo.root, op, then, window, cx),
        );
    }

    /// Run a verb that came from the palette or a key binding, which names no
    /// repository.
    ///
    /// It goes to the one the user is in: what the panel shows, while it
    /// shows one, and the active pane's otherwise. Not to the one the panel
    /// showed last. That stays behind when the panel is closed or its tab
    /// left, and nothing on screen tells which one it was.
    pub(crate) fn run_scm_action(
        &mut self,
        intent: ScmIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Both open an input that only the panel draws, for the repository
        // the panel shows.
        if matches!(intent, ScmIntent::CreateBranch | ScmIntent::CheckoutBranch) {
            self.set_right_panel_tab(crate::core::config::RightPanelTab::Scm, cx);
            match intent {
                ScmIntent::CreateBranch => self.scm_begin_create_branch(window, cx),
                _ => self.scm_begin_checkout_branch(window, cx),
            }
            return;
        }
        if let Some(repo) = self.scm_shown_repo(window, cx) {
            self.run_scm_action_on(repo, intent, window, cx);
            return;
        }
        let Some((host, cwd)) = self.scm_pane_target(window, cx) else {
            let note = t(L10nKey::PanelNoWorkingDirectory).to_string();
            gpui_component::WindowExt::push_notification(window, note, cx);
            return;
        };
        let id = host.id();
        self.scm_read_now(
            host,
            cwd,
            None,
            window,
            cx,
            move |app, root, status, window, cx| {
                let repo = RepoKey { host: id, root };
                let form = app.scm_commit_form(&repo, cx);
                app.scm_act(repo, &status, intent, form, window, cx)
            },
        );
    }

    /// Run a verb on the repository a control of the panel belongs to.
    pub(crate) fn run_scm_action_on(
        &mut self,
        repo: RepoKey,
        intent: ScmIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if intent == ScmIntent::Refresh {
            self.scm_note_asked(repo.host, &repo.root, cx);
            self.scm_invalidate(repo.host, &repo.root, cx);
            cx.notify();
            return;
        }
        // What the user has in view as they ask.
        let seen = (intent.takes_the_branch() && self.scm_on_screen(cx))
            .then(|| crate::terminal::git_data::status_of(cx, repo.host, &repo.root))
            .flatten()
            .map(|status| status.head.clone());
        self.scm_run(repo, intent, seen, window, cx);
    }

    /// `seen` is the head this is meant for, if it is known.
    fn scm_run(
        &mut self,
        repo: RepoKey,
        intent: ScmIntent,
        seen: Option<HeadState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = self.scm_commit_form(&repo, cx);
        self.scm_read_repo(
            repo,
            seen,
            window,
            cx,
            move |app, repo, status, window, cx| {
                app.scm_act(repo, &status, intent, form, window, cx)
            },
        );
    }

    /// The repository the panel shows for the active pane: the one picked from
    /// its menu on this tab, or the pane's. `None` while the panel is closed,
    /// or shows that there is none.
    fn scm_shown_repo(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<RepoKey> {
        if !self.scm_on_screen(cx) {
            return None;
        }
        let (host, cwd) = self.scm_pane_target(window, cx)?;
        let host = host.id();
        // Before the pick: the panel shows none while the pane is in none.
        let root = self.scm.roots.get(&(host, cwd))?.1.clone()?;
        if self.scm.override_tab == Some(self.active)
            && let Some(picked) = &self.scm.repo_override
            && HostRegistry::lookup(cx, picked.host).is_some()
        {
            return Some(picked.clone());
        }
        Some(RepoKey { host, root })
    }

    fn scm_on_screen(&self, cx: &gpui::App) -> bool {
        self.right_panel_open(cx) && self.right_panel_tab == crate::core::config::RightPanelTab::Scm
    }

    /// [`scm_read_now`](Self::scm_read_now) for a repository that is known.
    fn scm_read_repo(
        &mut self,
        repo: RepoKey,
        seen: Option<HeadState>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, RepoKey, Arc<WorkingTreeStatus>, &mut Window, &mut Context<Self>)
        + 'static,
    ) {
        let Some(host) = HostRegistry::get(cx, repo.host) else {
            return;
        };
        let dir = repo.root.clone();
        self.scm_read_now(
            host,
            dir,
            seen,
            window,
            cx,
            move |app, root, status, window, cx| {
                // The repository is gone, and the directory is now part of the one
                // around it: not what the user saw, and its paths start elsewhere.
                if root != repo.root {
                    app.scm.forget_root(repo.host, &repo.root);
                    let note = t(L10nKey::PanelNotAGitRepo).to_string();
                    gpui_component::WindowExt::push_notification(window, note, cx);
                    return;
                }
                then(app, repo, status, window, cx)
            },
        );
    }

    fn scm_act(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        intent: ScmIntent,
        form: CommitForm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let head = || status.head.clone();
        match intent {
            ScmIntent::Refresh => {
                self.scm_invalidate(repo.host, &repo.root, cx);
                cx.notify();
            }
            ScmIntent::StageAll => self.scm_op(repo, GitOp::StageAll, window, cx),
            ScmIntent::UnstageAll => self.scm_op(repo, GitOp::UnstageAll, window, cx),
            ScmIntent::DiscardAll => self.scm_discard_all(repo, status, window, cx),
            ScmIntent::Commit => self.scm_commit_on(repo, status, form, None, window, cx),
            ScmIntent::CommitAmend => {
                let form = CommitForm {
                    amend: true,
                    ..form
                };
                self.scm_commit_on(repo, status, form, None, window, cx)
            }
            ScmIntent::CommitAndPush => {
                let then = ScmFollowUp::Push(head());
                self.scm_commit_on(repo, status, form, Some(then), window, cx)
            }
            ScmIntent::CommitAndSync => {
                let then = ScmFollowUp::Sync(head());
                self.scm_commit_on(repo, status, form, Some(then), window, cx)
            }
            ScmIntent::Sync => self.scm_sync_on(repo, status, window, cx),
            ScmIntent::Push => self.scm_push_on(repo, status, window, cx),
            ScmIntent::Pull => self.scm_op(
                repo,
                GitOp::Pull {
                    mode: PullMode::FfOnly,
                },
                window,
                cx,
            ),
            ScmIntent::Fetch => self.scm_op(
                repo,
                GitOp::Fetch {
                    remote: None,
                    prune: false,
                },
                window,
                cx,
            ),
            ScmIntent::CreateBranch => self.scm_begin_create_branch(window, cx),
            ScmIntent::CheckoutBranch => self.scm_begin_checkout_branch(window, cx),
        }
    }

    /// Commit whatever the message box holds.
    ///
    /// The message comes from the box when it is the one on screen and from
    /// the saved draft otherwise, so the key binding and the palette entry
    /// commit the same text the user can see.
    fn scm_commit_on(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        form: CommitForm,
        then: Option<ScmFollowUp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CommitForm { amend, message } = form;
        let plan = crate::ui::scm::panel::commit_plan(status, amend, &message);
        if !plan.enabled {
            // The panel's own button exposes this through disabled + tooltip;
            // the palette and the key binding have no tooltip to hover, so
            // the toast has to carry the reason itself — "write a message
            // first" and "nothing to commit" call for opposite actions, and
            // answering the first with the second sends the user staging
            // files they already staged (#546).
            gpui_component::WindowExt::push_notification(window, t(plan.reason).to_string(), cx);
            // The follow-up dies with the commit: "commit and push" with
            // nothing to commit must not push whatever the branch holds.
            return;
        }
        let all = crate::ui::scm::panel::commit_stages_everything(status, amend);
        // The amend toggle is *not* cleared here: `run_git_op` clears it
        // where it arms `scm.committing`, at dispatch — after the amend
        // confirmation, not before it — so a cancelled prompt leaves the
        // toggle and the armed flag exactly as the user set them. Clearing
        // here made Cancel quietly switch amend off, and the next Commit
        // became the new-commit the user had just declined to risk. See
        // `scm_commit_landed`.
        self.scm_op_on(
            repo,
            status,
            GitOp::Commit {
                message,
                amend,
                signoff: false,
                no_verify: false,
                all,
            },
            then,
            window,
            cx,
        );
    }

    fn scm_commit_form(&self, repo: &RepoKey, cx: &gpui::App) -> CommitForm {
        CommitForm {
            amend: self.scm.amends(repo),
            message: self.scm_message(repo, cx),
        }
    }

    /// What the commit box holds for a repository, whether or not it is the
    /// one currently on screen.
    fn scm_message(&self, repo: &RepoKey, cx: &gpui::App) -> String {
        match (&self.scm.commit_input, &self.scm.commit_repo) {
            (Some(input), Some(showing)) if showing == repo => input.read(cx).value().to_string(),
            _ => self.scm.draft(repo).to_string(),
        }
    }

    /// Park everything, including the files git does not track yet.
    ///
    /// `-u`, because a stash that silently leaves new files behind is a stash
    /// that did not do what "stash all" says.
    pub(crate) fn scm_stash_all(
        &mut self,
        repo: RepoKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = match self.scm_message(&repo, cx) {
            m if m.trim().is_empty() => None,
            m => Some(m),
        };
        self.scm_op(
            repo,
            GitOp::Stash {
                message,
                include_untracked: true,
            },
            window,
            cx,
        );
    }

    /// Throw away every change in the worktree: unstaged edits and untracked
    /// files alike.
    ///
    /// Two operations, because git has no single command for it —
    /// `checkout --` cannot touch a file it has never heard of, and `clean`
    /// cannot touch one it has. One confirmation and one sequence, though:
    /// the second half rides in the first one's [`ScmFollowUp`], so the user
    /// answers a single dialog and the two gits never race each other.
    ///
    /// Only *unstaged* paths go to `checkout --`: it restores from the index,
    /// so a staged edit would survive it anyway, and a staged deletion — a
    /// path in neither index nor worktree — would make git reject the whole
    /// batch as an unmatched pathspec. What is staged stays staged, which is
    /// also what the button's own group implies.
    fn scm_discard_all(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (first, second) = match &discard_all_ops(status)[..] {
            [] => return,
            [one] => (one.clone(), None),
            [a, b, ..] => (a.clone(), Some(b.clone())),
        };
        let Some(host) = HostRegistry::get(cx, repo.host) else {
            return;
        };
        if crate::ui::prompt::is_open_in(window, cx) {
            return;
        }
        // Its own prompt rather than `scm_op_then`'s: that one names the file
        // when an op carries a single path, and "Discard changes to a.rs?"
        // would be the wrong question for a click that also sweeps the
        // untracked files.
        let answer = window.prompt(
            PromptLevel::Warning,
            t(L10nKey::ScmDiscardAllConfirm),
            Some(&where_it_is(&repo, status)),
            &guarded_answers(t(L10nKey::ScmDiscard)),
            cx,
        );
        let asked = status.head.clone();
        cx.spawn_in(window, async move |app, cx| {
            let Ok(1) = answer.await else { return };
            let _ = own_window::update(&app, cx, |app, window, cx| {
                let then = second.map(ScmFollowUp::Op);
                app.scm_run_agreed(host, repo, asked, first, then, window, cx)
            });
        })
        .detach();
    }

    /// Push the current branch to its upstream, or publish it if it has none.
    fn scm_push_on(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local = match crate::ui::scm::panel::pushable_branch(&status.head) {
            Ok(name) => name.to_string(),
            Err(reason) => {
                // "A swallowed click on Push looks exactly like a push that
                // finished instantly" — git_data.rs says it out loud about
                // the busy slot, and the same holds here. The tile and the
                // menu disable themselves, but the key binding, the palette
                // and the follow-up half of "Commit and Push" all land in
                // this guard, so the toast is the only place they can say
                // why nothing moved (#545).
                gpui_component::WindowExt::push_notification(window, t(reason).to_string(), cx);
                return;
            }
        };
        let (remote, branch) = match status.upstream.as_deref().and_then(split_upstream) {
            Some((remote, branch)) => (remote.to_string(), branch.to_string()),
            None => ("origin".to_string(), local.clone()),
        };
        let set_upstream = status.upstream.is_none();
        self.scm_op(
            repo,
            GitOp::Push {
                remote,
                local,
                branch,
                set_upstream,
                force_with_lease: false,
            },
            window,
            cx,
        );
    }

    /// Pull then push, which is what "sync" means everywhere else — and
    /// strictly in that order: the push rides in the pull's [`ScmFollowUp`],
    /// because a push racing the pull it was waiting for reads the pre-pull
    /// tip and earns a non-fast-forward rejection from the very sync that
    /// was fixing it. A failed pull stops the sequence.
    ///
    /// A branch with no upstream has nothing to pull, so sync is a publish.
    fn scm_sync_on(
        &mut self,
        repo: RepoKey,
        status: &WorkingTreeStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if status.upstream.is_some() {
            self.scm_op_then(
                repo,
                GitOp::Pull {
                    mode: PullMode::FfOnly,
                },
                Some(ScmFollowUp::Push(status.head.clone())),
                window,
                cx,
            );
        } else {
            self.scm_push_on(repo, status, window, cx);
        }
    }

    /// Run the second half of a compound verb, from the first half's landing.
    pub(crate) fn scm_follow_up(
        &mut self,
        host: tty7_core::host::HostId,
        root: std::path::PathBuf,
        follow: ScmFollowUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repo = RepoKey { host, root };
        match follow {
            ScmFollowUp::Push(head) => self.scm_run(repo, ScmIntent::Push, Some(head), window, cx),
            ScmFollowUp::Sync(head) => self.scm_run(repo, ScmIntent::Sync, Some(head), window, cx),
            ScmFollowUp::Op(op) => {
                let Some(shared) = HostRegistry::get(cx, repo.host) else {
                    return;
                };
                self.run_git_op(shared, repo.root, op, None, window, cx);
            }
        }
    }

    /// A dispatched commit came back with an error: disarm the latch that
    /// would otherwise clear the message box on the next unrelated HEAD move.
    /// The message itself stays where the user can see it.
    pub(crate) fn scm_commit_failed(
        &mut self,
        host: tty7_core::host::HostId,
        root: &std::path::Path,
    ) {
        if self
            .scm
            .committing
            .as_ref()
            .is_some_and(|(r, _, _)| r.host == host && r.root == root)
        {
            self.scm.committing = None;
        }
    }
}

/// What "discard all" actually runs, in order. Pure so a test can hold it up
/// against a status without a window.
fn discard_all_ops(status: &tty7_core::core::git::status::WorkingTreeStatus) -> Vec<GitOp> {
    let unstaged: Vec<_> = status
        .unstaged()
        .filter(|e| e.path.pathspec().is_some())
        .map(|e| e.path.clone())
        .collect();
    let untracked: Vec<_> = status
        .untracked()
        .filter(|e| e.path.pathspec().is_some())
        .map(|e| e.path.clone())
        .collect();
    let mut ops = Vec::new();
    if !unstaged.is_empty() {
        ops.push(GitOp::DiscardWorktree { paths: unstaged });
    }
    if !untracked.is_empty() {
        let directories = untracked.iter().any(|p| p.as_str().ends_with('/'));
        ops.push(GitOp::DiscardUntracked {
            paths: untracked,
            directories,
        });
    }
    ops
}

/// `origin/main` → `("origin", "main")`.
///
/// The first component is the remote: a branch name may contain slashes, a
/// remote name may not.
pub(crate) fn split_upstream(upstream: &str) -> Option<(&str, &str)> {
    let (remote, branch) = upstream.split_once('/')?;
    (!remote.is_empty() && !branch.is_empty()).then_some((remote, branch))
}

/// The question a destructive operation has to answer before it runs.
fn confirm_question(op: &GitOp, loss: Destructive) -> String {
    // Its own question, not the discard one: a hard reset to an older commit
    // drops commits off the branch, and a dialog that says "Discard every
    // change in this repository?" never mentions the part that hurts.
    if matches!(op, GitOp::Reset { .. }) {
        return t(L10nKey::ScmResetHardConfirm).to_string();
    }
    match loss {
        Destructive::RewritesHistory => t(L10nKey::ScmAmendConfirm).to_string(),
        // One file gets named; a whole group does not, because a list of two
        // hundred paths in a system dialog says less than the count does.
        _ => match op.paths() {
            [only] => t_fmt(L10nKey::ScmDiscardConfirm, &[("path", only.as_str())]),
            _ => t(L10nKey::ScmDiscardAllConfirm).to_string(),
        },
    }
}

/// Which repository a question is about, and the branch it is on.
fn where_it_is(repo: &RepoKey, status: &WorkingTreeStatus) -> String {
    format!("{} ({})", repo.root.display(), status.head.label())
}

fn confirm_verb(op: &GitOp, loss: Destructive) -> &'static str {
    if matches!(op, GitOp::Reset { .. }) {
        return t(L10nKey::ScmReset);
    }
    match loss {
        Destructive::RewritesHistory => t(L10nKey::ScmAmendLastCommit),
        _ => t(L10nKey::ScmDiscard),
    }
}

/// Cancel first, so Return lands on it and not on the loss, then the action.
///
/// Cancel is marked as one rather than passed as a bare label: gpui only
/// recognises a cancel by its label when that label is the English word, so
/// in any other language Escape had nothing to answer and the dialog could
/// not tell which button was the safe one.
fn guarded_answers(action: &str) -> [PromptButton; 2] {
    [
        PromptButton::cancel(t(L10nKey::Cancel)),
        PromptButton::new(action),
    ]
}
#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::core::git::status::{ChangeCode, EntryKind, RepoPath, StatusEntry};

    fn entry(path: &str, index: ChangeCode, worktree: ChangeCode, kind: EntryKind) -> StatusEntry {
        StatusEntry {
            path: RepoPath::from_bytes(path.as_bytes()),
            orig_path: None,
            index,
            worktree,
            kind,
            submodule: None,
            rename_score: None,
            conflict: None,
        }
    }

    fn status_with(entries: Vec<StatusEntry>) -> WorkingTreeStatus {
        WorkingTreeStatus {
            root: std::path::PathBuf::from("/repo"),
            home: std::path::PathBuf::from("/repo"),
            head: HeadState::Branch {
                name: "main".into(),
                oid: "0".repeat(40),
            },
            upstream: None,
            ahead_behind: None,
            total_entries: entries.len(),
            entries,
            truncated: false,
            stash_count: 0,
            operation: None,
            prefilled_message: None,
        }
    }

    /// `checkout --` restores from the *index*: a staged-only path either
    /// survives it (staged edit) or — a staged deletion, in neither index nor
    /// worktree — makes git reject the whole batch as an unmatched pathspec,
    /// taking every real discard down with it. Only unstaged paths go in.
    #[test]
    fn discard_all_sends_only_unstaged_paths_to_checkout() {
        let status = status_with(vec![
            // Staged edit, clean worktree: not `checkout --`'s business.
            entry(
                "staged.rs",
                ChangeCode::Modified,
                ChangeCode::None,
                EntryKind::Tracked,
            ),
            // Staged deletion: the pathspec that used to sink the batch.
            entry(
                "deleted.rs",
                ChangeCode::Deleted,
                ChangeCode::None,
                EntryKind::Tracked,
            ),
            // Staged and edited again: the worktree half is discardable.
            entry(
                "both.rs",
                ChangeCode::Modified,
                ChangeCode::Modified,
                EntryKind::Tracked,
            ),
            entry(
                "edited.rs",
                ChangeCode::None,
                ChangeCode::Modified,
                EntryKind::Tracked,
            ),
            entry(
                "new.rs",
                ChangeCode::None,
                ChangeCode::None,
                EntryKind::Untracked,
            ),
        ]);
        let ops = discard_all_ops(&status);
        assert_eq!(ops.len(), 2, "one checkout batch, one clean batch");
        match &ops[0] {
            GitOp::DiscardWorktree { paths } => {
                let names: Vec<_> = paths.iter().map(|p| p.as_str()).collect();
                assert_eq!(names, vec!["both.rs", "edited.rs"]);
            }
            other => panic!("expected DiscardWorktree first, got {:?}", other.label()),
        }
        match &ops[1] {
            GitOp::DiscardUntracked { paths, directories } => {
                let names: Vec<_> = paths.iter().map(|p| p.as_str()).collect();
                assert_eq!(names, vec!["new.rs"]);
                assert!(!directories);
            }
            other => panic!("expected DiscardUntracked second, got {:?}", other.label()),
        }

        // Nothing to discard means nothing to run — and no prompt to answer.
        assert!(discard_all_ops(&status_with(Vec::new())).is_empty());
    }

    #[test]
    fn an_upstream_splits_on_its_first_slash_only() {
        assert_eq!(split_upstream("origin/main"), Some(("origin", "main")));
        // Branch names carry slashes; remote names cannot.
        assert_eq!(
            split_upstream("origin/feature/auth-retry"),
            Some(("origin", "feature/auth-retry"))
        );
        assert_eq!(split_upstream("main"), None);
        assert_eq!(split_upstream("/main"), None);
        assert_eq!(split_upstream("origin/"), None);
    }
}

/// Which repository a verb lands in, over real ones.
#[cfg(all(test, unix))]
mod target_gpui_tests {
    use super::*;
    use crate::daemon::protocol::DaemonMsg;
    use crate::terminal::git_data::status_of;
    use crate::terminal::git_diff::DiffSource;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::diff_overlay::DiffLoad;
    use crate::ui::host_ops::HostId;
    use crate::ui::scm::panel::RepoLookup;
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;
    use std::path::{Path, PathBuf};
    use tty7_core::core::config::RightPanelTab;

    fn git(root: &Path, args: &[&str]) -> String {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let out = std::process::Command::new("git")
            .args(who)
            .args(args)
            .current_dir(root)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Repositories `a` and `b`, each on `main` with one commit, its file
    /// `f` changed since; `a` with a bare `remote` it has pushed to.
    struct Repos {
        dir: tempfile::TempDir,
    }

    impl Repos {
        fn new() -> Self {
            let repos = Repos {
                dir: tempfile::tempdir().unwrap(),
            };
            for name in ["a", "b"] {
                let root = repos.dir.path().join(name);
                std::fs::create_dir(&root).unwrap();
                git(&root, &["init", "--quiet", "--initial-branch=main"]);
                git(&root, &["config", "user.name", "t"]);
                git(&root, &["config", "user.email", "t@example.com"]);
                std::fs::write(root.join("f"), "one\n").unwrap();
                git(&root, &["add", "f"]);
                git(&root, &["commit", "--quiet", "-m", "one"]);
                std::fs::write(root.join("f"), "two\n").unwrap();
            }
            let remote = repos.dir.path().join("remote");
            std::fs::create_dir(&remote).unwrap();
            git(&remote, &["init", "--quiet", "--bare"]);
            let a = repos.root("a");
            git(&a, &["remote", "add", "origin", remote.to_str().unwrap()]);
            git(&a, &["push", "--quiet", "-u", "origin", "main"]);
            repos
        }

        fn root(&self, name: &str) -> PathBuf {
            std::fs::canonicalize(self.dir.path().join(name)).unwrap()
        }
    }

    fn staged(root: &Path) -> String {
        git(root, &["diff", "--cached", "--name-only"])
    }

    fn until(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            app.update_in(vcx, |_, _, cx| cx.notify());
            vcx.background_executor.run_until_parked();
            if done(vcx) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn told(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> usize {
        app.update_in(vcx, |_, window, cx| window.notifications(cx).len())
    }

    /// Two tabs, in `first` and `second`, and the panel drawn for `first`
    /// until it has read the status of `a`.
    fn window_in(
        cx: &mut TestAppContext,
        first: &Path,
        second: &Path,
    ) -> (
        Entity<Tty7App>,
        VisualTestContext,
        Vec<crate::daemon::transport::Stream>,
    ) {
        let (app, mut vcx, mut panes) = harness_with_tabs(cx, 2);
        for (pane, dir) in panes.iter_mut().zip([first, second]) {
            DaemonMsg::Cwd(dir.to_path_buf())
                .encode(pane)
                .expect("the pane's socket takes the cwd");
        }
        app.update(&mut vcx, |app, cx| {
            app.set_right_panel_tab(RightPanelTab::Scm, cx)
        });
        let root = first.to_path_buf();
        until(&app, &mut vcx, "the panel never read the status", |vcx| {
            vcx.update(|_, cx| status_of(cx, HostId::LOCAL, &root).is_some())
        });
        for tab in 0..2 {
            until(&app, &mut vcx, "a pane never said where it is", |vcx| {
                app.update_in(vcx, |app, window, cx| {
                    app.active = tab;
                    let at = app.scm_pane_target(window, cx);
                    app.active = 0;
                    at.is_some_and(|(_, cwd)| cwd == [first, second][tab])
                })
            });
        }
        (app, vcx, panes)
    }

    fn close_the_panel(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) {
        app.update(vcx, |app, cx| {
            app.right_panel_visible = false;
            cx.notify();
        });
        vcx.background_executor.run_until_parked();
    }

    fn run(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, intent: ScmIntent) {
        app.update_in(vcx, |app, window, cx| {
            app.run_scm_action(intent, window, cx)
        });
    }

    #[gpui::test]
    fn a_verb_goes_to_the_active_pane_and_not_to_what_the_panel_showed(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, b) = (repos.root("a"), repos.root("b"));
        let (app, mut vcx, _panes) = window_in(cx, &a, &b);
        // Picked by hand on the first tab, which counts on that tab only, and
        // only while the panel shows it.
        app.update(&mut vcx, |app, _| {
            app.scm.repo_override = app.scm.repo.clone();
            app.scm.override_tab = Some(0);
        });
        close_the_panel(&app, &mut vcx);
        app.update(&mut vcx, |app, _| app.active = 1);

        run(&app, &mut vcx, ScmIntent::StageAll);
        until(&app, &mut vcx, "nothing was staged", |_| staged(&b) == "f");
        assert_eq!(staged(&a), "", "the other repository is left alone");

        git(&b, &["checkout", "--quiet", "-b", "topic"]);
        std::fs::write(b.join("f"), "three\n").unwrap();
        run(&app, &mut vcx, ScmIntent::DiscardAll);
        until(&app, &mut vcx, "it never asked", |vcx| {
            vcx.has_pending_prompt()
        });
        let (_, detail) = vcx.pending_prompt().unwrap();
        assert_eq!(detail, format!("{} (topic)", b.display()));
        vcx.simulate_prompt_answer(t(L10nKey::ScmDiscard));
        until(&app, &mut vcx, "nothing was discarded", |_| {
            // Not there for a moment, while git writes it anew.
            std::fs::read_to_string(b.join("f")).is_ok_and(|f| f == "two\n")
        });
        assert_eq!(std::fs::read_to_string(a.join("f")).unwrap(), "two\n");
    }

    #[gpui::test]
    fn the_panel_open_on_a_repository_is_what_a_verb_goes_to(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, b) = (repos.root("a"), repos.root("b"));
        let (app, mut vcx, _panes) = window_in(cx, &a, &b);
        app.update(&mut vcx, |app, _| {
            app.scm.repo_override = Some(RepoKey {
                host: HostId::LOCAL,
                root: b.clone(),
            });
            app.scm.override_tab = Some(0);
        });

        run(&app, &mut vcx, ScmIntent::StageAll);
        until(&app, &mut vcx, "nothing was staged", |_| staged(&b) == "f");
        assert_eq!(staged(&a), "", "the pane's repository is not what it shows");
    }

    /// One picked in the panel is out of sight with it, also on the tab it was
    /// picked on.
    #[gpui::test]
    fn a_repository_picked_in_a_closed_panel_gets_no_verb(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, b) = (repos.root("a"), repos.root("b"));
        let (app, mut vcx, _panes) = window_in(cx, &a, &b);
        app.update(&mut vcx, |app, _| {
            app.scm.repo_override = Some(RepoKey {
                host: HostId::LOCAL,
                root: b.clone(),
            });
            app.scm.override_tab = Some(0);
        });
        close_the_panel(&app, &mut vcx);

        run(&app, &mut vcx, ScmIntent::StageAll);
        until(&app, &mut vcx, "nothing was staged", |_| staged(&a) == "f");
        assert_eq!(staged(&b), "");
    }

    #[gpui::test]
    fn a_verb_without_a_repository_says_so(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let nowhere = tempfile::tempdir().unwrap();
        let nowhere = std::fs::canonicalize(nowhere.path()).unwrap();
        let (app, mut vcx, _panes) = window_in(cx, &a, &nowhere);
        // One picked on that tab before is not what the panel shows there.
        app.update(&mut vcx, |app, _| {
            app.scm.repo_override = app.scm.repo.clone();
            app.scm.override_tab = Some(1);
        });

        // With the panel open on it, saying that there is none, and closed.
        for close in [false, true] {
            if close {
                close_the_panel(&app, &mut vcx);
            }
            app.update(&mut vcx, |app, _| app.active = 1);
            let before = told(&app, &mut vcx);
            run(&app, &mut vcx, ScmIntent::StageAll);
            until(&app, &mut vcx, "it never said why", |vcx| {
                told(&app, vcx) > before
            });
        }
        assert_eq!(staged(&a), "");
    }

    #[gpui::test]
    fn a_push_goes_by_the_branch_that_is_checked_out_now(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, remote) = (repos.root("a"), repos.root("remote"));
        let main = git(&remote, &["rev-parse", "main"]);
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        close_the_panel(&app, &mut vcx);
        git(&a, &["checkout", "--quiet", "-b", "topic"]);
        git(&a, &["commit", "--quiet", "-am", "two"]);
        let topic = git(&a, &["rev-parse", "HEAD"]);

        run(&app, &mut vcx, ScmIntent::Push);
        until(&app, &mut vcx, "nothing was pushed", |_| {
            git(
                &remote,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )
            .contains(&format!("refs/heads/topic {topic}"))
        });
        assert_eq!(git(&remote, &["rev-parse", "main"]), main);
    }

    #[gpui::test]
    fn a_commit_takes_only_what_is_staged_now(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        close_the_panel(&app, &mut vcx);
        std::fs::write(a.join("g"), "one\n").unwrap();
        git(&a, &["add", "g"]);

        app.update_in(&mut vcx, |app, window, cx| {
            let input = app.scm.commit_input.clone().expect("the panel made it");
            input.update(cx, |input, cx| input.set_value("two", window, cx));
        });
        run(&app, &mut vcx, ScmIntent::Commit);
        until(&app, &mut vcx, "nothing was committed", |_| {
            git(&a, &["log", "-1", "--format=%s"]) == "two"
        });
        let committed = git(&a, &["show", "--name-only", "--format="]);
        assert_eq!(committed, "g", "`f` was changed, and not staged");
    }

    /// The window's clock stands still here, so the panel goes on showing the
    /// branch it has read.
    #[gpui::test]
    fn a_push_from_a_panel_that_shows_another_branch_does_nothing(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, remote) = (repos.root("a"), repos.root("remote"));
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        git(&a, &["checkout", "--quiet", "-b", "topic"]);
        let before = told(&app, &mut vcx);

        run(&app, &mut vcx, ScmIntent::Push);
        until(&app, &mut vcx, "it never said why", |vcx| {
            told(&app, vcx) > before
        });
        assert_eq!(
            git(&remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
        // It shows the branch now, so the same again is meant.
        run(&app, &mut vcx, ScmIntent::Push);
        until(&app, &mut vcx, "nothing was pushed", |_| {
            git(&remote, &["for-each-ref", "--format=%(refname)"]).contains("refs/heads/topic")
        });
    }

    /// The switch is thrown for one repository, and the text is what stood
    /// there as the commit was asked for.
    #[gpui::test]
    fn a_commit_goes_by_the_form_as_it_was_for_that_repository(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, b) = (repos.root("a"), repos.root("b"));
        let first = git(&b, &["rev-parse", "HEAD"]);
        let (app, mut vcx, _panes) = window_in(cx, &a, &b);
        let key = |root: &Path| RepoKey {
            host: HostId::LOCAL,
            root: root.to_path_buf(),
        };
        app.update_in(&mut vcx, |app, window, cx| {
            app.scm.amend = Some(key(&a));
            app.scm.drafts.insert(key(&b), "asked".into());
            app.run_scm_action_on(key(&b), ScmIntent::Commit, window, cx);
            app.scm.drafts.insert(key(&b), "typed since".into());
        });
        until(&app, &mut vcx, "nothing was committed", |vcx| {
            assert!(!vcx.has_pending_prompt(), "not an amend, which asks");
            git(&b, &["rev-parse", "HEAD"]) != first
        });
        assert_eq!(git(&b, &["log", "-1", "--format=%s"]), "asked");
        assert_eq!(git(&b, &["rev-parse", "HEAD^"]), first);
        app.update(&mut vcx, |app, _| assert!(app.scm.amends(&key(&a))));
    }

    /// A pane in a repository, and the panel open on it, have it read again and
    /// again. Its own filter has a part in that once the user asked to see what
    /// changed, in whichever way, and not before.
    #[gpui::test]
    fn a_repositorys_filter_waits_for_the_user_to_ask(cx: &mut TestAppContext) {
        type Ask = fn(&mut Tty7App, RepoKey, &mut Window, &mut Context<Tty7App>);
        let ways: [(&str, Ask); 5] = [
            ("refresh", |app, repo, window, cx| {
                app.run_scm_action_on(repo, ScmIntent::Refresh, window, cx)
            }),
            ("retry", |app, repo, _, cx| {
                let host = HostRegistry::get(cx, repo.host).unwrap();
                app.scm_retry_status(host, repo.root, cx)
            }),
            ("a verb", |app, _, window, cx| {
                app.run_scm_action(ScmIntent::Refresh, window, cx)
            }),
            ("an operation", |app, repo, window, cx| {
                app.scm_op(repo, GitOp::StageAll, window, cx)
            }),
            ("a diff", |app, repo, window, cx| {
                app.open_diff_overlay(repo.host, repo.root, DiffSource::Worktree, None, window, cx)
            }),
        ];
        for (way, ask) in ways {
            let repos = Repos::new();
            let a = repos.root("a");
            let mark = repos.dir.path().join("ran");
            let filter = format!("echo x >'{}'; cat", mark.display());
            git(&a, &["config", "filter.f.clean", &filter]);
            std::fs::write(a.join(".git/info/attributes"), "* filter=f\n").unwrap();
            let ran = || std::fs::remove_file(&mark).is_ok();
            let (app, mut vcx, mut panes) = window_in(cx, &a, &repos.root("b"));
            let mut cd = |vcx: &mut VisualTestContext, name: &str| {
                let dir = a.join(name);
                std::fs::create_dir(&dir).unwrap();
                DaemonMsg::Cwd(dir.clone()).encode(&mut panes[0]).unwrap();
                until(&app, vcx, "the pane was never counted", |vcx| {
                    // A pane looks where it is now and then.
                    vcx.executor()
                        .advance_clock(std::time::Duration::from_secs(1));
                    vcx.update(|_, cx| {
                        cx.try_global::<crate::terminal::git_status::GitStatusCache>()
                            .and_then(|cache| cache.status_for(HostId::LOCAL, &dir))
                            .is_some_and(|status| (status.added, status.removed) == (1, 1))
                    })
                });
            };
            cd(&mut vcx, "first");
            assert!(!ran(), "{way}: nobody asked");
            close_the_panel(&app, &mut vcx);

            let repo = RepoKey {
                host: HostId::LOCAL,
                root: a.clone(),
            };
            app.update_in(&mut vcx, |app, window, cx| ask(app, repo, window, cx));
            until(&app, &mut vcx, "it was not taken for asking", |vcx| {
                asked(vcx, HostId::LOCAL, &a)
            });
            if way == "refresh" {
                let host = vcx.update(|_, cx| HostRegistry::get(cx, HostId::LOCAL).unwrap());
                app.update(&mut vcx, |app, cx| app.scm_refresh(host, a.clone(), cx));
                until(&app, &mut vcx, "the panel left the filter out", |_| ran());
            }
            if way == "an operation" {
                until(&app, &mut vcx, "nothing was staged", |_| staged(&a) == "f");
            }
            // For all of them, a file that is not in the index as it is.
            std::fs::write(a.join("f"), "three\n").unwrap();
            ran();
            cd(&mut vcx, "second");
            assert!(ran(), "{way}: the pane left the filter out");
            assert!(!asked(&mut vcx, HostId::LOCAL, &repos.root("b")));
        }
    }

    fn asked(vcx: &mut VisualTestContext, host: HostId, root: &Path) -> bool {
        vcx.update(|_, cx| crate::terminal::git_data::asked_on(cx, host)(root))
    }

    fn open_a_diff(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        host: HostId,
        dir: &Path,
        source: DiffSource,
    ) {
        app.update_in(vcx, |app, window, cx| {
            app.open_diff_overlay(host, dir.to_path_buf(), source, None, window, cx)
        });
    }

    /// The root, and the lines added and removed, of the diff on screen.
    fn diff_on_screen(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> Option<(PathBuf, (u32, u32))> {
        app.update(vcx, |app, _| {
            let overlay = app.tabs[app.active].diff_overlay.as_ref()?;
            match &overlay.load {
                DiffLoad::Ready(snap) => Some((snap.root.clone(), snap.totals())),
                _ => None,
            }
        })
    }

    /// The panel has read a file as changed that the repository's own filter
    /// has as it is in the index. The diff the user opens says so, and the
    /// panel then too, with nothing having happened to the repository.
    #[gpui::test]
    fn what_was_read_before_the_user_asked_is_read_again(cx: &mut TestAppContext) {
        for in_flight in [false, true] {
            let repos = Repos::new();
            let a = repos.root("a");
            git(&a, &["config", "filter.f.clean", "sed s/two/one/"]);
            std::fs::write(a.join(".git/info/attributes"), "* filter=f\n").unwrap();
            let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
            let changed = |vcx: &mut VisualTestContext| {
                vcx.update(|_, cx| status_of(cx, HostId::LOCAL, &a).unwrap().entries.len())
            };
            assert_eq!(changed(&mut vcx), 1, "nobody asked");

            if in_flight {
                // One more look, which does not land before the user asked.
                app.update(&mut vcx, |app, cx| {
                    let host = HostRegistry::get(cx, HostId::LOCAL).unwrap();
                    app.scm_invalidate(HostId::LOCAL, &a, cx);
                    app.scm_refresh(host, a.clone(), cx);
                    app.scm_note_asked(HostId::LOCAL, &a, cx);
                });
            } else {
                open_a_diff(&app, &mut vcx, HostId::LOCAL, &a, DiffSource::Worktree);
                until(&app, &mut vcx, "the diff never came", |vcx| {
                    diff_on_screen(&app, vcx) == Some((a.clone(), (0, 0)))
                });
            }
            until(&app, &mut vcx, "the panel kept what it had read", |vcx| {
                changed(vcx) == 0
            });
        }
    }

    /// A diff that is open is read again when the counts beside it move. The
    /// directory it was opened in can be in another repository by then, and
    /// that one nobody asked about.
    #[gpui::test]
    fn a_diff_that_is_read_again_by_itself_was_not_asked_for(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, b) = (repos.root("a"), repos.root("b"));
        let mark = repos.dir.path().join("ran");
        let filter = format!("echo x >'{}'; sed /three/d", mark.display());
        git(&b, &["config", "filter.f.clean", &filter]);
        std::fs::write(b.join(".git/info/attributes"), "* filter=f\n").unwrap();
        std::fs::write(b.join("f"), "two\nthree\n").unwrap();
        let ran = || std::fs::remove_file(&mark).is_ok();
        let sub = a.join("sub");
        std::fs::create_dir(&sub).unwrap();

        let (app, mut vcx, mut panes) = window_in(cx, &a, &a);
        close_the_panel(&app, &mut vcx);
        let mut cd = |vcx: &mut VisualTestContext, dir: &Path, counts: (u32, u32)| {
            DaemonMsg::Cwd(dir.to_path_buf())
                .encode(&mut panes[0])
                .unwrap();
            until(&app, vcx, "the pane was never counted", |vcx| {
                vcx.executor()
                    .advance_clock(std::time::Duration::from_secs(1));
                let there = app.update_in(vcx, |app, window, cx| {
                    app.scm_pane_target(window, cx)
                        .is_some_and(|(_, cwd)| cwd == dir)
                });
                there
                    && vcx.update(|_, cx| {
                        cx.try_global::<crate::terminal::git_status::GitStatusCache>()
                            .and_then(|cache| cache.status_for(HostId::LOCAL, dir))
                            .is_some_and(|status| (status.added, status.removed) == counts)
                    })
            });
        };
        cd(&mut vcx, &sub, (1, 1));
        open_a_diff(&app, &mut vcx, HostId::LOCAL, &sub, DiffSource::Head);
        until(&app, &mut vcx, "the diff never came", |vcx| {
            diff_on_screen(&app, vcx) == Some((a.clone(), (1, 1)))
        });
        assert!(asked(&mut vcx, HostId::LOCAL, &a));

        cd(&mut vcx, &a, (1, 1));
        std::fs::remove_dir(&sub).unwrap();
        std::fs::rename(&b, &sub).unwrap();
        cd(&mut vcx, &sub, (2, 1));
        until(&app, &mut vcx, "the diff was not read again", |vcx| {
            diff_on_screen(&app, vcx) == Some((sub.clone(), (2, 1)))
        });
        assert!(!ran(), "nobody asked");
        assert!(!asked(&mut vcx, HostId::LOCAL, &sub));

        // Opened once more, while it is being read by itself.
        app.update(&mut vcx, |app, cx| {
            let host = HostRegistry::get(cx, HostId::LOCAL).unwrap();
            for by_user in [false, false, true, false] {
                let (host, dir) = (host.clone(), sub.clone());
                app.spawn_diff_probe_for(host, dir, DiffSource::Head, by_user, cx);
            }
        });
        until(&app, &mut vcx, "it was not taken for asking", |vcx| {
            diff_on_screen(&app, vcx) == Some((sub.clone(), (1, 1)))
        });
        assert!(ran());
        assert!(asked(&mut vcx, HostId::LOCAL, &sub));

        // By itself again, but now of a repository that was asked about.
        cd(&mut vcx, &a, (1, 1));
        std::fs::write(sub.join("f"), "two\nthree\nfour\n").unwrap();
        cd(&mut vcx, &sub, (2, 1));
        until(&app, &mut vcx, "it was read without the filter", |vcx| {
            diff_on_screen(&app, vcx) == Some((sub.clone(), (2, 1)))
        });
    }

    /// What stands before the line end in its path is another repository.
    #[gpui::test]
    fn the_panel_finds_the_repository_whose_path_has_a_line_end(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        let odd = a.with_file_name("a\nb");
        std::fs::rename(repos.root("b"), &odd).unwrap();
        let mut found = None;
        until(&app, &mut vcx, "it was never looked up", |vcx| {
            app.update(vcx, |app, cx| {
                let host = HostRegistry::get(cx, HostId::LOCAL).unwrap();
                if let RepoLookup::Root(root) = app.scm_repo_root(&host, &odd, cx) {
                    found = Some(root);
                }
            });
            found.is_some()
        });
        assert_eq!(found, Some(odd));
    }

    /// The next connection to the machine has the same id.
    #[gpui::test]
    fn what_was_asked_goes_with_the_connection(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        close_the_panel(&app, &mut vcx);
        let connect = |vcx: &mut VisualTestContext| {
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            std::thread::spawn(move || {
                use tty7_core::host::{local::LocalHost, server::serve};
                let _ = serve(server, LocalHost::new());
            });
            let hello = tty7_core::daemon::control::ControlHello::host_rpc("t", "h");
            let host = tty7_core::host::remote::RemoteHost::over_unix(client, "test:away", &hello)
                .unwrap();
            let host = host.into_shared();
            let id = host.id();
            vcx.update(|_, cx| HostRegistry::insert(cx, host));
            id
        };
        let landed = |vcx: &mut VisualTestContext| {
            until(&app, vcx, "the diff never came", |vcx| {
                app.update(vcx, |app, _| app.diff_probes_inflight.is_empty())
            });
        };

        // Gone, and there again, before the first answer.
        let away = connect(&mut vcx);
        open_a_diff(&app, &mut vcx, away, &a, DiffSource::Worktree);
        vcx.update(|_, cx| HostRegistry::remove(cx, away));
        connect(&mut vcx);
        landed(&mut vcx);
        assert_eq!(diff_on_screen(&app, &mut vcx), Some((a.clone(), (1, 1))));
        assert!(!asked(&mut vcx, away, &a), "the answer came too late");

        // The same for what a verb reads first.
        let read = std::rc::Rc::new(());
        app.update_in(&mut vcx, |app, window, cx| {
            let host = HostRegistry::get(cx, away).unwrap();
            let read = std::rc::Rc::clone(&read);
            let then = move |_: &mut Tty7App, _, _, _: &mut Window, _: &mut Context<Tty7App>| {
                panic!("went on with the answer of another connection, {read:?}")
            };
            app.scm_read_now(host, a.clone(), None, window, cx, then);
            HostRegistry::remove(cx, away);
        });
        connect(&mut vcx);
        until(&app, &mut vcx, "it was never read", |_| {
            std::rc::Rc::strong_count(&read) == 1
        });
        assert!(!asked(&mut vcx, away, &a), "nor there");

        // The diff is all that was ever read there.
        open_a_diff(&app, &mut vcx, away, &a, DiffSource::Head);
        landed(&mut vcx);
        assert!(asked(&mut vcx, away, &a));
        vcx.update(|_, cx| HostRegistry::remove(cx, away));
        until(&app, &mut vcx, "it was kept", |vcx| !asked(vcx, away, &a));
        connect(&mut vcx);
        vcx.background_executor.run_until_parked();
        assert!(!asked(&mut vcx, away, &a));

        // Opened once more on the new connection, before the answer of the old.
        open_a_diff(&app, &mut vcx, away, &a, DiffSource::Staged);
        vcx.update(|_, cx| HostRegistry::remove(cx, away));
        connect(&mut vcx);
        app.update(&mut vcx, |app, _| app.tabs[app.active].diff_overlay = None);
        open_a_diff(&app, &mut vcx, away, &a, DiffSource::Staged);
        landed(&mut vcx);
        assert!(asked(&mut vcx, away, &a), "that one was asked too");
    }

    #[gpui::test]
    fn the_push_after_a_commit_is_for_the_branch_that_was_committed_to(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let (a, remote) = (repos.root("a"), repos.root("remote"));
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        close_the_panel(&app, &mut vcx);
        // Checks another branch out in the moment between the two.
        let hook = a.join(".git/hooks/post-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\ngit checkout --quiet -b topic\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        app.update_in(&mut vcx, |app, window, cx| {
            let input = app.scm.commit_input.clone().expect("the panel made it");
            input.update(cx, |input, cx| input.set_value("two", window, cx));
        });
        let before = told(&app, &mut vcx);

        run(&app, &mut vcx, ScmIntent::CommitAndPush);
        until(&app, &mut vcx, "it never said why", |vcx| {
            told(&app, vcx) > before
        });
        assert_eq!(git(&a, &["log", "-1", "--format=%s", "topic"]), "two");
        assert_eq!(
            git(&remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    }

    #[gpui::test]
    fn an_answer_is_for_the_branch_the_question_named(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let (app, mut vcx, _panes) = window_in(cx, &a, &repos.root("b"));
        close_the_panel(&app, &mut vcx);
        for (intent, action) in [
            (ScmIntent::CommitAmend, L10nKey::ScmAmendLastCommit),
            (ScmIntent::DiscardAll, L10nKey::ScmDiscard),
        ] {
            git(&a, &["checkout", "--quiet", "main"]);
            let head = git(&a, &["rev-parse", "HEAD"]);
            run(&app, &mut vcx, intent);
            until(&app, &mut vcx, "it never asked", |vcx| {
                vcx.has_pending_prompt()
            });
            git(&a, &["checkout", "--quiet", "-B", "topic"]);
            let before = told(&app, &mut vcx);
            vcx.simulate_prompt_answer(t(action));
            until(&app, &mut vcx, "it never said why", |vcx| {
                told(&app, vcx) > before
            });
            assert_eq!(git(&a, &["rev-parse", "HEAD"]), head, "{intent:?}");
            assert_eq!(std::fs::read_to_string(a.join("f")).unwrap(), "two\n");
        }
    }

    #[gpui::test]
    fn a_repository_that_is_gone_is_not_taken_for_the_one_around_it(cx: &mut TestAppContext) {
        let repos = Repos::new();
        let a = repos.root("a");
        let inner = a.join("inner");
        std::fs::create_dir(&inner).unwrap();
        git(&inner, &["init", "--quiet"]);
        std::fs::write(inner.join("g"), "one\n").unwrap();
        let (app, mut vcx, _panes) = window_in(cx, &inner, &repos.root("b"));
        std::fs::remove_dir_all(inner.join(".git")).unwrap();
        let before = told(&app, &mut vcx);

        run(&app, &mut vcx, ScmIntent::StageAll);
        until(&app, &mut vcx, "it never said why", |vcx| {
            told(&app, vcx) > before
        });
        assert_eq!(staged(&a), "", "nobody asked to stage in there");
    }
}
