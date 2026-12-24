use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{
    AnyElement, Context, Div, Entity, PromptLevel, Subscription, Window, div, prelude::*, px, rems,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, WindowExt as _};

use crate::core::cli_agent::CLIAgent;
use crate::core::config::Config;
use crate::core::shell_quote::types_as_written;
use crate::core::worktree::{
    self, Blockers, ManagedWorktree, NewWorktree, Removed, WorktreeDefaults, WorktreeRequest, setup,
};
use crate::terminal::pane_liveness::PaneLister;
use crate::ui::app::Tty7App;
use crate::ui::dialog::{self, Tone};
use crate::ui::host_ops::{Host, HostId};
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;
use crate::ui::right_panel::META_MONO;

pub(crate) struct WorktreePrompt {
    host: crate::ui::host_ops::SharedHost,
    cwd: std::path::PathBuf,
    dir: std::path::PathBuf,
    name: Entity<InputState>,
    branch: Entity<InputState>,
    base: Entity<InputState>,
    task: Entity<InputState>,
    agents: Vec<CLIAgent>,
    /// Which of `agents` the first pane starts; `None` is a plain shell.
    agent: Option<usize>,
    /// The Start dropdown is open.
    agent_menu: bool,
    has_setup: bool,
    setup_hint: Option<&'static str>,
    busy: bool,
    _subs: Vec<Subscription>,
}

/// A created worktree, and the setup script its checkout carries.
struct Created {
    wt: NewWorktree,
    setup: Option<(setup::Setup, Vec<(&'static str, String)>)>,
}

/// What the offer to remove a closed tab's worktree says is in it.
pub(crate) fn removal_detail(wt: &ManagedWorktree) -> String {
    let path = wt.path.display().to_string();
    let mut detail = t_fmt(
        if wt.dirty {
            L10nKey::AppWorktreeRemoveDetailDirty
        } else {
            L10nKey::AppWorktreeRemoveDetailClean
        },
        &[("path", &path)],
    );
    if wt.ignored.total > 0 {
        detail.push('\n');
        detail.push_str(&t_fmt(
            L10nKey::AppWorktreeRemoveDetailIgnored,
            &[("files", &wt.ignored.to_string())],
        ));
    }
    detail
}

/// Why a closed tab's worktree is not offered for removal, if it is not.
pub(crate) fn kept_notice(wt: &ManagedWorktree) -> Option<String> {
    (!wt.blocked.is_empty()).then(|| {
        t_fmt(
            L10nKey::AppWorktreeKept,
            &[
                ("branch", &wt.branch),
                ("paths", &Blockers(&wt.blocked).to_string()),
            ],
        )
    })
}

/// What is said of a removal that went through. Only now is it known which ref
/// has the checkout's last state.
pub(crate) fn removed_notice(removed: &Removed, branch: &str) -> String {
    let mut said = t_fmt(
        if removed.branch_kept {
            L10nKey::AppWorktreeRemovedBranchKept
        } else {
            L10nKey::AppWorktreeRemoved
        },
        &[("branch", branch)],
    );
    if let Some(snapshot) = &removed.snapshot {
        said.push('\n');
        said.push_str(&t_fmt(
            L10nKey::AppWorktreeRemovedSnapshot,
            &[("ref", snapshot)],
        ));
    }
    said
}

/// The pauses in which a pane that is being closed gets to leave its machine's
/// list, in milliseconds.
pub(crate) const CLOSING_PANES_LEAVE: [u64; 6] = [50, 100, 200, 400, 800, 1600];

/// Whether nobody is left in the worktree of a tab that was just closed: not
/// in this window, whose panes were in `open_here` as it closed, nor by the
/// machine's own list, which has those of other windows and of none.
///
/// The panes of the closed tab, and of others closed before it, are ended
/// behind the close, and can still be listed for a moment. They are waited out
/// rather than left out by their ids: what is still there after that is
/// running.
pub(crate) fn vacated(
    host: &dyn Host,
    path: &Path,
    open_here: &[PathBuf],
    panes: Option<&PaneLister>,
) -> Result<bool, String> {
    // Of several tabs this window closes together, the last one asks and it
    // alone. Another window closing one of its own can ask as well, and there
    // is another look after either answer.
    if worktree::occupied(host, path, open_here)? {
        return Ok(false);
    }
    for pause in CLOSING_PANES_LEAVE {
        if !in_use(host, path, panes)? {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(pause));
    }
    in_use(host, path, panes).map(|used| !used)
}

fn in_use(host: &dyn Host, path: &Path, panes: Option<&PaneLister>) -> Result<bool, String> {
    let panes = panes.ok_or("not connected")?.list()?;
    worktree::occupants(host, path, &panes).map(|found| !found.is_empty())
}

/// Why a removal the user agreed to did not happen.
pub(crate) enum NotRemoved {
    /// Somebody moved in while the question was up.
    InUse,
    /// Nobody could say whether somebody did.
    Unsure(String),
    Failed(String),
}

impl NotRemoved {
    fn sentence(&self, branch: &str) -> String {
        match self {
            NotRemoved::InUse => t_fmt(L10nKey::AppWorktreeKeptInUse, &[("branch", branch)]),
            NotRemoved::Unsure(e) => t_fmt(
                L10nKey::AppWorktreeKeptUnsure,
                &[("branch", branch), ("error", e)],
            ),
            NotRemoved::Failed(e) => t_fmt(L10nKey::AppWorktreeRemoveFailed, &[("error", e)]),
        }
    }

    pub(crate) fn notice(&self, branch: &str) -> Notification {
        let sentence = self.sentence(branch);
        match self {
            NotRemoved::InUse | NotRemoved::Unsure(_) => Notification::warning(sentence),
            NotRemoved::Failed(e) => crate::ui::host_ops::failure(sentence, e),
        }
    }
}

/// Remove the worktree the user was asked about, if it is still free: the
/// answer can take hours.
pub(crate) fn remove_if_free(
    host: &dyn Host,
    wt: &ManagedWorktree,
    force: bool,
    panes: Option<&PaneLister>,
) -> Result<Removed, NotRemoved> {
    match in_use(host, &wt.path, panes) {
        Ok(false) => worktree::remove(host, wt, force).map_err(NotRemoved::Failed),
        Ok(true) => Err(NotRemoved::InUse),
        Err(e) => Err(NotRemoved::Unsure(e)),
    }
}

impl Tty7App {
    pub(crate) fn open_worktree_prompt(
        &mut self,
        host: crate::ui::host_ops::SharedHost,
        cwd: std::path::PathBuf,
        defaults: WorktreeDefaults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // All three open on a suggestion, which is a value to accept or type
        // over — not a prefix. `default_value` parked the caret in front of it,
        // so naming a worktree "login" over the suggested "feature" produced
        // "loginfeature".
        let prefill = crate::ui::prefill::filled_box;
        let name = prefill(defaults.name.clone(), window, cx);
        let branch = prefill(defaults.name, window, cx);
        let base = prefill(defaults.base, window, cx);
        let task = cx.new(|cx| InputState::new(window, cx));
        name.update(cx, |state, cx| state.focus(window, cx));
        let subs = [&name, &branch, &base, &task]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(
                    input,
                    window,
                    |this, _, ev: &InputEvent, window, cx| match ev {
                        InputEvent::PressEnter { .. } => this.submit_worktree_prompt(window, cx),
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    },
                )
            })
            .collect();
        let agents = self.offered_agents(cx);
        // A worktree is usually for a task, so it opens on the agent last
        // used; Shell is one pick away.
        let agent =
            crate::ui::agent_launch::most_recent(&agents, &cx.global::<Config>().agent_frecency)
                .and_then(|a| agents.iter().position(|x| *x == a));
        self.worktree_prompt = Some(WorktreePrompt {
            host,
            cwd,
            dir: defaults.dir,
            name,
            branch,
            base,
            task,
            agents,
            agent,
            agent_menu: false,
            has_setup: defaults.has_setup,
            setup_hint: defaults.setup_hint,
            busy: false,
            _subs: subs,
        });
        cx.notify();
    }

    fn cancel_worktree_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.worktree_prompt.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn submit_worktree_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.worktree_prompt.as_ref() else {
            return;
        };
        if p.busy {
            return;
        }
        let name = p.name.read(cx).value().trim().to_string();
        let branch = p.branch.read(cx).value().trim().to_string();
        let base = p.base.read(cx).value().trim().to_string();
        let (name, branch) = match (name.is_empty(), branch.is_empty()) {
            (true, true) => {
                window.push_notification(t(L10nKey::WorktreePromptNeedsName), cx);
                return;
            }
            (true, false) => (branch.clone(), branch),
            (false, true) => (name.clone(), name),
            (false, false) => (name, branch),
        };
        let req = WorktreeRequest {
            name,
            branch,
            base: if base.is_empty() {
                "HEAD".to_string()
            } else {
                base
            },
        };
        // The agent's part of the line the first pane is given. Composed here,
        // once: what is typed later has to be what was checked, also when the
        // agent's launch command is changed in the settings meanwhile.
        let agent = p.agent.map(|i| {
            setup::agent_line(
                p.agents[i],
                &p.task.read(cx).value(),
                &cx.global::<Config>().agent_launch,
            )
        });
        if !agent.as_deref().is_none_or(types_as_written) {
            window.push_notification(t(L10nKey::AppControlCharacterNotTyped), cx);
            return;
        }
        let p = self.worktree_prompt.as_mut().expect("checked above");
        p.busy = true;
        let cwd = p.cwd.clone();
        let host = p.host.clone();
        let host_id = host.id();
        cx.notify();
        crate::ui::host_ops::HostOps::run_in(
            host,
            window,
            cx,
            move |h| {
                let wt = crate::core::worktree::create(h, &cwd, &req)?;
                // The script is a POSIX executable run through `env`; a
                // Windows host has neither.
                let setup = (h.separator() == '/')
                    .then(|| setup::find(h, &wt.path))
                    .flatten()
                    .zip(setup::env(h, &wt.main_root, &wt.path));
                Ok::<_, String>(Created { wt, setup })
            },
            move |this, result, window, cx| match result {
                Ok(created) => {
                    this.worktree_prompt = None;
                    this.start_worktree(host_id, created, agent, window, cx);
                }
                Err(e) => {
                    if let Some(p) = this.worktree_prompt.as_mut() {
                        p.busy = false;
                    }
                    window.push_notification(
                        crate::ui::host_ops::failure(
                            t_fmt(L10nKey::AppNewWorktreeFailed, &[("error", &e.to_string())]),
                            &e,
                        ),
                        cx,
                    );
                    cx.notify();
                }
            },
        );
    }

    /// Open the worktree's tab, running its setup first — once the script's
    /// content has been approved for this repo.
    fn start_worktree(
        &mut self,
        host: HostId,
        created: Created,
        agent: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Created { wt, setup } = created;
        if !wt.carried.skipped.is_empty() {
            let paths = wt
                .carried
                .skipped
                .iter()
                .map(|(p, why)| format!("{p} ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            window.push_notification(
                t_fmt(L10nKey::AppWorktreeNotCarried, &[("paths", &paths)]),
                cx,
            );
        }
        let Some((script, env)) = setup else {
            let line = setup::launch_line(&wt.path, None, agent);
            self.open_worktree_tab(wt, line, window, cx);
            return;
        };
        let key = setup::trust_key(host, &wt.main_root);
        if cx.global::<Config>().worktree_setup_trust.get(&key) == Some(&script.digest) {
            let line = setup::launch_line(&wt.path, Some((&script.script, &env)), agent);
            self.open_worktree_tab(wt, line, window, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            t(L10nKey::AppWorktreeSetupTitle),
            Some(&t_fmt(
                L10nKey::AppWorktreeSetupDetail,
                &[("path", &script.script.display().to_string())],
            )),
            &crate::ui::confirm_answers(
                t(L10nKey::AppWorktreeSetupRun),
                t(L10nKey::AppWorktreeSetupSkip),
            ),
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let run = matches!(answer.await, Ok(0));
            let _ = own_window::update(&this, cx, |this, window, cx| {
                if run {
                    this.update_config(cx, |cfg| {
                        cfg.worktree_setup_trust.insert(key, script.digest.clone());
                    });
                }
                let setup = run.then_some((script.script.as_path(), env.as_slice()));
                let line = setup::launch_line(&wt.path, setup, agent);
                this.open_worktree_tab(wt, line, window, cx);
            });
        })
        .detach();
    }

    fn close_worktree_start_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.worktree_prompt.as_mut().filter(|p| p.agent_menu) {
            p.agent_menu = false;
            cx.notify();
        }
    }

    /// The Start dropdown: Shell, then every agent this machine offers.
    fn render_worktree_start(&self, p: &WorktreePrompt, cx: &mut Context<Self>) -> Div {
        use crate::ui::settings::kit;
        let tk = kit::Tk::of(cx);
        let current = p.agent.map_or(t(L10nKey::WorktreePromptShell), |i| {
            p.agents[i].display_name()
        });
        let trigger = dialog::select_well("worktree-start", current, cx)
            // Not a click on the form, which closes the menu this reopens.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(p) = this.worktree_prompt.as_mut() {
                    p.agent_menu = !p.agent_menu;
                    cx.notify();
                }
            }));
        let menu = p.agent_menu.then(|| {
            let choices = std::iter::once((None, t(L10nKey::WorktreePromptShell))).chain(
                p.agents
                    .iter()
                    .enumerate()
                    .map(|(i, a)| (Some(i), a.display_name())),
            );
            let mut panel = kit::menu_panel(&tk).min_w(px(220.));
            for (row, (choice, label)) in choices.enumerate() {
                panel = panel.child(
                    kit::menu_row(
                        gpui::ElementId::NamedInteger("worktree-start-item".into(), row as u64),
                        false,
                        &tk,
                    )
                    .child(kit::check_mark(choice == p.agent, &tk))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this.worktree_prompt.as_mut() {
                            p.agent = choice;
                            p.agent_menu = false;
                            cx.notify();
                        }
                    })),
                );
            }
            kit::popover_below(false, dialog::FIELD_H, 4., panel)
        });
        dialog::labelled_control(
            t(L10nKey::WorktreePromptAgent),
            div().relative().child(trigger).children(menu),
            cx,
        )
    }

    pub(crate) fn render_worktree_prompt_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = self.worktree_prompt.as_ref()?;
        let muted = cx.theme().muted_foreground;
        let name_now = p.name.read(cx).value().trim().to_string();
        let branch_now = p.branch.read(cx).value().trim().to_string();
        // Submitting falls back from one field to the other, so either alone
        // is enough; only both blank has nothing to name a worktree after.
        // Offering Create there is offering a click that can only fail.
        let nothing_to_name = name_now.is_empty() && branch_now.is_empty();
        // Preview what submitting would actually make, which is the same
        // fallback: with only a branch typed, the worktree takes its name, and
        // showing "…" there described a path that would never be created.
        let effective = match name_now.is_empty() {
            true => branch_now.as_str(),
            false => name_now.as_str(),
        };
        let preview = p
            .dir
            .join(if effective.is_empty() {
                "…"
            } else {
                effective
            })
            .display()
            .to_string();
        let preview = crate::ui::path_display::readable_path(&preview).into_owned();
        let mono = cx.theme().mono_font_family.clone();
        let meta = move |text: String| {
            div()
                .truncate()
                .text_size(rems(META_MONO))
                .font_family(mono.clone())
                .text_color(muted)
                .child(text)
        };
        let setup_note = match (p.has_setup, p.setup_hint) {
            (true, _) => Some(t(L10nKey::WorktreePromptSetup).to_string()),
            (false, Some(command)) => Some(t_fmt(
                L10nKey::WorktreePromptSetupHint,
                &[("command", command)],
            )),
            (false, None) => None,
        };
        // Only an agent that can open on a first message gets the Task box;
        // for the rest it would be a field that does nothing.
        let takes_task = p
            .agent
            .is_some_and(|i| p.agents[i].prompt_args("").is_some());
        let start = (!p.agents.is_empty()).then(|| self.render_worktree_start(p, cx));

        let rungs = dialog::popover_rungs(cx);
        let card = dialog::card(
            "worktree-prompt-card",
            t(L10nKey::WorktreePromptTitle),
            440.,
            cx,
        )
        .child(dialog::header(t(L10nKey::WorktreePromptTitle), cx))
        .child(
            dialog::body()
                // A click anywhere else in the form closes the Start menu.
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                        this.close_worktree_start_menu(cx)
                    }),
                )
                // The path preview hangs off the Name field it follows,
                // closer to it than the next field is.
                .child(
                    dialog::labelled(t(L10nKey::WorktreePromptName), Input::new(&p.name), cx)
                        .child(meta(preview)),
                )
                .child(dialog::labelled(
                    t(L10nKey::WorktreePromptBranch),
                    Input::new(&p.branch),
                    cx,
                ))
                .child(
                    dialog::labelled(t(L10nKey::WorktreePromptBase), Input::new(&p.base), cx)
                        .children(setup_note.map(meta)),
                )
                .children(start)
                .when(takes_task, |body| {
                    body.child(dialog::labelled(
                        t(L10nKey::WorktreePromptTask),
                        Input::new(&p.task),
                        cx,
                    ))
                }),
        )
        .child(
            dialog::footer(cx)
                .child(dialog::button(
                    "worktree-cancel",
                    t(L10nKey::Cancel),
                    Tone::Secondary,
                    true,
                    rungs,
                    cx,
                    cx.listener(|this, _, window, cx| this.cancel_worktree_prompt(window, cx)),
                ))
                .child(dialog::button(
                    "worktree-create",
                    if p.busy {
                        t(L10nKey::WorktreePromptCreating)
                    } else {
                        t(L10nKey::WorktreePromptCreate)
                    },
                    Tone::Primary,
                    !(p.busy || nothing_to_name),
                    rungs,
                    cx,
                    cx.listener(|this, _, window, cx| this.submit_worktree_prompt(window, cx)),
                )),
        );

        Some(
            div()
                .absolute()
                .inset_0()
                // The backdrop already swallowed every click in the window; it
                // just did not look like it did. A scrim says the app is
                // waiting, and clicking it backs out — the same gesture the
                // palette and the switcher already answer to.
                .bg(crate::ui::presets::scrim_fill(cx))
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key != "escape" {
                        return;
                    }
                    // Escape backs out one level: an open menu first.
                    if this.worktree_prompt.as_ref().is_some_and(|p| p.agent_menu) {
                        this.close_worktree_start_menu(cx);
                    } else {
                        this.cancel_worktree_prompt(window, cx);
                    }
                }))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _: &gpui::MouseDownEvent, window, cx| {
                        this.cancel_worktree_prompt(window, cx)
                    }),
                )
                .flex()
                .flex_col()
                .items_center()
                .justify_start()
                .pt(px(crate::ui::switcher::CARD_TOP))
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::worktree::{Blocker, Ignored};
    use crate::ui::i18n::{SUPPORTED_LANGUAGES, set_locale};

    #[test]
    fn the_offer_names_the_ignored_files_that_go_and_what_cannot_be_saved() {
        let mut wt = ManagedWorktree {
            path: "/repo/.tty7/worktrees/quiet-otter".into(),
            branch: "otter".into(),
            main_root: "/repo".into(),
            dirty: false,
            ignored: Ignored::default(),
            blocked: Vec::new(),
        };
        for lang in SUPPORTED_LANGUAGES {
            set_locale(lang.code);
            wt.blocked.clear();
            for dirty in [false, true] {
                wt.dirty = dirty;
                wt.ignored = Ignored::default();
                let bare = removal_detail(&wt);
                assert!(bare.contains("quiet-otter"), "{bare}");
                assert_eq!(bare.lines().count(), 1, "{bare}");
                assert_eq!(bare.contains("refs/tty7/trash"), dirty, "{bare}");
                assert!(!bare.contains("refs/tty7/trash/"), "not known yet: {bare}");
                wt.ignored = Ignored {
                    named: vec![".env".into(), "x.db".into(), "target/".into()],
                    total: 5,
                };
                let detail = removal_detail(&wt);
                assert!(detail.starts_with(&bare), "{detail}");
                assert!(detail.contains(".env, x.db, target/ (+2)"), "{detail}");
                assert!(!detail.contains('{'), "{detail}");
            }

            assert_eq!(kept_notice(&wt), None);
            wt.blocked = vec![Blocker {
                path: "vendor/own".into(),
                why: "a git repository of its own",
            }];
            let kept = kept_notice(&wt).unwrap();
            assert!(kept.contains("otter"), "{kept}");
            assert!(kept.contains("vendor/own (a git"), "{kept}");
            assert!(!kept.contains('{'), "{kept}");
        }
    }

    #[test]
    fn a_machine_that_is_not_connected_does_not_say_its_worktree_is_free() {
        let host = tty7_core::host::local::LocalHost::new();
        let dir = tempfile::tempdir().unwrap();
        assert!(vacated(&*host, dir.path(), &[], None).is_err());
    }

    #[test]
    fn a_removed_worktree_says_where_its_last_state_is() {
        let at = "refs/tty7/trash/quiet-otter@2";
        let mut removed = Removed {
            snapshot: Some(at.into()),
            branch_kept: false,
            ignored: Ignored::default(),
        };
        for lang in SUPPORTED_LANGUAGES {
            set_locale(lang.code);
            for branch_kept in [false, true] {
                removed.branch_kept = branch_kept;
                let said = removed_notice(&removed, "otter");
                assert!(said.contains("otter") && said.contains(at), "{said}");
                assert!(!said.contains('{'), "{said}");
            }
        }
        removed.snapshot = None;
        assert_eq!(removed_notice(&removed, "otter").lines().count(), 1);
    }

    #[test]
    fn a_kept_worktree_says_which_and_why() {
        for lang in SUPPORTED_LANGUAGES {
            set_locale(lang.code);
            let used = NotRemoved::InUse.sentence("otter");
            assert!(used.contains("otter") && !used.contains('{'), "{used}");
            let unsure = NotRemoved::Unsure("no answer".into()).sentence("otter");
            assert!(unsure.contains("otter"), "{unsure}");
            assert!(unsure.contains("no answer"), "{unsure}");
            assert!(!unsure.contains('{'), "{unsure}");
        }
    }
}

#[cfg(test)]
mod gpui_tests {
    use super::*;
    use crate::ui::app::test_window;

    /// The agent's line is typed, so a task the line editor would act on is
    /// turned down while the dialog is still open, before there is a worktree.
    #[gpui::test]
    fn a_task_that_cannot_be_typed_keeps_the_dialog_open(cx: &mut gpui::TestAppContext) {
        let (app, mut vcx) = test_window::harness(cx);
        let dir = tempfile::tempdir().unwrap();
        app.update_in(&mut vcx, |app, window, cx| {
            app.open_worktree_prompt(
                tty7_core::host::local::LocalHost::new(),
                dir.path().to_path_buf(),
                WorktreeDefaults {
                    name: "quiet-otter".into(),
                    base: "HEAD".into(),
                    dir: dir.path().join(".tty7/worktrees"),
                    has_setup: false,
                    setup_hint: None,
                },
                window,
                cx,
            );
            let p = app.worktree_prompt.as_mut().unwrap();
            p.agents = vec![CLIAgent::Claude];
            p.agent = Some(0);
            let task = p.task.clone();
            task.update(cx, |state, cx| state.set_value("a\tb", window, cx));
            app.submit_worktree_prompt(window, cx);
            assert!(!app.worktree_prompt.as_ref().unwrap().busy);
            assert_eq!(window.notifications(cx).len(), 1, "and says why");

            task.update(cx, |state, cx| state.set_value("a b", window, cx));
            app.submit_worktree_prompt(window, cx);
            assert!(app.worktree_prompt.as_ref().unwrap().busy);
        });
    }
}
