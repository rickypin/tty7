use gpui::{AnyElement, Context, Div, Entity, FontWeight, Window, div, prelude::*, px, rems};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use crate::core::ssh_profile::ForwardRule;
use crate::daemon::protocol::{ForwardStatus, ManagedForward, SshForwardKind, SshForwardRule};
use crate::terminal::view::TerminalView;
use crate::ui::app::{ForwardOwnerKey, ForwardRoute, LoopbackForwardPanelState, Tty7App};
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;
use crate::ui::right_panel::{META, TEXT_MONO};

/// How far a forward's target endpoint fades when the rule is Dynamic and has
/// no target to name. The rules editor in Settings and the live Forwards panel
/// draw the same row, so they fade it by the same amount.
pub(crate) const NO_TARGET_FADE: f32 = 0.4;

/// The managed-forward form's five text fields, read out of their inputs.
///
/// Split out so the question "do these make a rule?" can be asked without a
/// `Window` and answered the same way twice: `add_managed_forward` needs the
/// rule, and `forward_form` needs to know whether there is one yet — that is
/// what decides whether Add is live and whether the form says what is missing.
pub(crate) struct ForwardFields {
    /// Whether the whole `ssh -L` grammar is on screen. With it off the form
    /// is one number and the rule is derived from it.
    pub(crate) advanced: bool,
    pub(crate) kind: SshForwardKind,
    pub(crate) bind_host: String,
    pub(crate) bind_port: String,
    pub(crate) target_host: String,
    pub(crate) target_port: String,
    pub(crate) description: String,
}

impl ForwardFields {
    /// The rule these fields describe, or `None` while they do not describe
    /// one yet.
    ///
    /// The same conditions the settings sheet's `ForwardRuleForm::collect`
    /// applies, so a rule typed here and a rule typed there are accepted or
    /// refused alike — including port 0, which parses as a `u16` but asks the
    /// OS to pick the port, and there is nowhere in either form to say which
    /// one it picked.
    pub(crate) fn collect(&self) -> Option<SshForwardRule> {
        if !self.advanced {
            return self.simple_rule();
        }
        let bind_port: u16 = self.bind_port.trim().parse().ok().filter(|p| *p > 0)?;
        let (target_host, target_port) = if self.kind == SshForwardKind::Dynamic {
            (String::new(), 0)
        } else {
            let port: u16 = self.target_port.trim().parse().ok().filter(|p| *p > 0)?;
            let host = self.target_host.trim();
            if host.is_empty() {
                return None;
            }
            (host.to_string(), port)
        };
        let bind_host = match self.bind_host.trim() {
            // The panel's own default, and the one the strip's tooltip
            // promises: an empty bind host is loopback, not every interface.
            "" => "127.0.0.1".to_string(),
            host => host.to_string(),
        };
        let description = self.description.trim();
        Some(SshForwardRule {
            kind: self.kind,
            bind_host,
            bind_port,
            target_host,
            target_port,
            description: (!description.is_empty()).then(|| description.to_string()),
            enabled: true,
        })
    }

    /// The rule the short form's single number describes: bring the far
    /// side's own `:port` over to the same number here.
    ///
    /// The bind port is that same number rather than 0 so the address is one
    /// anybody can predict — remote :3000 is localhost:3000. When it is taken
    /// on this machine `add_managed_forward` retries with 0 and the OS picks,
    /// which is a better answer than handing the collision back to be solved
    /// by hand.
    fn simple_rule(&self) -> Option<SshForwardRule> {
        let port: u16 = self.target_port.trim().parse().ok().filter(|p| *p > 0)?;
        Some(SshForwardRule {
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".to_string(),
            bind_port: port,
            target_host: "localhost".to_string(),
            target_port: port,
            // No field for it on screen, so nothing to carry: a description
            // left over from a trip through the advanced form is not something
            // this rule was given.
            description: None,
            enabled: true,
        })
    }

    /// Whether the form is still empty enough that saying what is missing
    /// would be nagging rather than helping — the same restraint the settings
    /// sheet shows through `ForwardRuleForm::is_blank`.
    pub(crate) fn is_blank(&self) -> bool {
        if !self.advanced {
            return self.target_port.trim().is_empty();
        }
        [
            &self.bind_host,
            &self.bind_port,
            &self.target_host,
            &self.target_port,
            &self.description,
        ]
        .iter()
        .all(|v| v.trim().is_empty())
    }
}

/// How long the panel says nothing of a request that is out. Most are answered
/// sooner, and a line that comes and goes at once is only a flicker.
const SAY_SO_AFTER: std::time::Duration = std::time::Duration::from_millis(250);

/// What a request is to bring about.
#[derive(Clone, Debug)]
pub(crate) enum Wanted {
    /// A forward by this rule, in the place of the one it replaces.
    Rule {
        rule: SshForwardRule,
        replaces: Option<ManagedForward>,
        /// Another port of this machine does as well when that one is taken.
        any_port: bool,
    },
    Gone(ManagedForward),
    Enabled {
        forward: ManagedForward,
        on: bool,
        /// The saved host to write it to.
        profile: Option<uuid::Uuid>,
    },
}

impl Wanted {
    fn about(&self) -> Option<&ManagedForward> {
        match self {
            Wanted::Rule { replaces, .. } => replaces.as_ref(),
            Wanted::Gone(forward) | Wanted::Enabled { forward, .. } => Some(forward),
        }
    }

    /// Whether the forward this is about, which is `now` in the list, is as
    /// wanted.
    fn is_so(&self, now: Option<&ManagedForward>) -> bool {
        match self {
            Wanted::Enabled { on, .. } => now.is_some_and(|f| f.enabled == *on),
            Wanted::Gone(_) | Wanted::Rule { .. } => now.is_none(),
        }
    }
}

enum Progress {
    /// Out, and for how long is not worth a word yet.
    Sent,
    Waiting,
    /// It came to nothing. Kept for the forward's row to say so, until the
    /// next request.
    Failed(String),
}

pub(crate) struct ForwardRequest {
    id: u64,
    owner: ForwardOwnerKey,
    pane_id: u64,
    pub(crate) wanted: Wanted,
    progress: Progress,
    /// How many had been answered when it was sent.
    sent_at: u64,
}

impl ForwardRequest {
    fn is_out(&self) -> bool {
        !matches!(self.progress, Progress::Failed(_))
    }

    /// The number of a forward is only good with whose it is: another daemon's
    /// panes have forwards of the same numbers.
    fn is_about(&self, owner: ForwardOwnerKey, forward_id: u64) -> bool {
        self.owner == owner && self.wanted.about().is_some_and(|f| f.id == forward_id)
    }

    /// The forward as it will be when the request is granted, or as it still
    /// is when that is not to be at all.
    fn outcome(&self) -> ManagedForward {
        match &self.wanted {
            Wanted::Gone(forward) => forward.clone(),
            Wanted::Enabled { forward, on, .. } => ManagedForward {
                enabled: *on,
                status: ForwardStatus::Listening,
                ..forward.clone()
            },
            Wanted::Rule { rule, replaces, .. } => ManagedForward {
                // The session counts up from 1, so these are nobody's.
                id: replaces.as_ref().map_or(u64::MAX - self.id, |f| f.id),
                pane_id: self.pane_id,
                kind: rule.kind,
                bind_host: rule.bind_host.clone(),
                bind_port: rule.bind_port,
                target_host: rule.target_host.clone(),
                target_port: rule.target_port,
                description: rule.description.clone(),
                status: ForwardStatus::Listening,
                enabled: rule.enabled,
            },
        }
    }

    fn note(&self) -> Option<RowNote> {
        match &self.progress {
            Progress::Sent => None,
            Progress::Waiting => Some(RowNote::Waiting(t(match &self.wanted {
                Wanted::Rule { replaces: None, .. } => L10nKey::ForwardAdding,
                Wanted::Gone(_) => L10nKey::ForwardRemoving,
                _ => L10nKey::ForwardApplying,
            }))),
            Progress::Failed(why) => Some(RowNote::Failed(why.clone())),
        }
    }
}

/// What the panel's requests about forwards have come to. The session answers
/// in its own time, and when its server has stopped answering, much later.
#[derive(Default)]
pub(crate) struct ForwardRequests {
    list: Vec<ForwardRequest>,
    last_id: u64,
    landed: u64,
}

impl ForwardRequests {
    /// The request that is out about this forward of `owner`'s.
    pub(crate) fn about(&self, owner: ForwardOwnerKey, forward_id: u64) -> Option<&ForwardRequest> {
        self.list
            .iter()
            .find(|r| r.is_out() && r.is_about(owner, forward_id))
    }

    pub(crate) fn any_out(&self, owner: ForwardOwnerKey) -> bool {
        self.list.iter().any(|r| r.is_out() && r.owner == owner)
    }

    /// How many have been answered. A list asked for before the last one was
    /// may show what that one changed as it was.
    pub(crate) fn landed(&self) -> u64 {
        self.landed
    }

    /// Takes the place of one about the same forward, whose answer then comes
    /// to nobody.
    fn send(&mut self, owner: ForwardOwnerKey, pane_id: u64, wanted: Wanted) -> u64 {
        let about = wanted.about().map(|f| f.id);
        self.list.retain(|r| match r.is_out() {
            true => !about.is_some_and(|id| r.is_about(owner, id)),
            false => r.owner != owner,
        });
        self.last_id += 1;
        self.list.push(ForwardRequest {
            id: self.last_id,
            owner,
            pane_id,
            wanted,
            progress: Progress::Sent,
            sent_at: self.landed,
        });
        self.last_id
    }

    /// The request that is out for just this: the same rule, in the place of the
    /// same one, and as strict about its port.
    pub(crate) fn asks_for(&self, owner: ForwardOwnerKey, wanted: &Wanted) -> Option<u64> {
        fn asked(wanted: &Wanted) -> Option<(&SshForwardRule, Option<u64>, bool)> {
            match wanted {
                Wanted::Rule {
                    rule,
                    replaces,
                    any_port,
                } => Some((rule, replaces.as_ref().map(|f| f.id), *any_port)),
                _ => None,
            }
        }
        let wanted = asked(wanted)?;
        let mut out = self.list.iter().filter(|r| r.is_out() && r.owner == owner);
        out.find(|r| asked(&r.wanted) == Some(wanted)).map(|r| r.id)
    }

    fn land(&mut self, id: u64) -> Option<ForwardRequest> {
        let at = self.list.iter().position(|r| r.id == id)?;
        self.landed += 1;
        Some(self.list.remove(at))
    }

    /// The pane's forwards as the panel shows them: as they were last listed,
    /// with what has been asked for since laid over that.
    pub(crate) fn rows(
        &self,
        owner: ForwardOwnerKey,
        pane_id: u64,
        listed: &[ManagedForward],
    ) -> Vec<ForwardRow> {
        let mut rows: Vec<ForwardRow> = listed
            .iter()
            .filter(|m| m.pane_id == pane_id)
            .map(|m| ForwardRow {
                forward: m.clone(),
                note: None,
            })
            .collect();
        for request in self.list.iter().filter(|r| r.owner == owner) {
            let note = request.note();
            let listed = rows
                .iter_mut()
                .find(|r| request.is_about(owner, r.forward.id));
            match listed {
                Some(row) if request.is_out() => {
                    row.forward = request.outcome();
                    row.note = note;
                }
                // Unless it has come about since.
                Some(row) if !request.wanted.is_so(Some(&row.forward)) => row.note = note,
                Some(_) => {}
                None if request.is_out() && note.is_some() => rows.push(ForwardRow {
                    forward: request.outcome(),
                    note,
                }),
                None => {}
            }
        }
        // They may have been asked for from another pane of the workspace.
        for row in &mut rows {
            row.forward.pane_id = pane_id;
        }
        rows
    }
}

/// One forward as the panel shows it.
pub(crate) struct ForwardRow {
    pub(crate) forward: ManagedForward,
    pub(crate) note: Option<RowNote>,
}

impl ForwardRow {
    /// Whether this is where the pane's `port` comes out on this machine. Not
    /// while it is being changed, but still when that has failed.
    pub(crate) fn brings_here(&self, port: u16) -> bool {
        !matches!(self.note, Some(RowNote::Waiting(_)))
            && crate::ui::right_panel::forwards_port(&self.forward, port)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RowNote {
    Waiting(&'static str),
    Failed(String),
}

/// Why a request came to nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Refusal {
    /// It never got to the session.
    Unreachable,
    /// The session did not answer, and may do it all the same.
    NoAnswer,
    /// In the session's own words.
    Said(String),
}

impl Refusal {
    fn of(e: &anyhow::Error) -> Self {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        log::warn!("a request about a forward failed: {e:#}");
        match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
            None => Refusal::Said(e.to_string()),
            Some(io) if matches!(io.kind(), ConnectionRefused | NotFound) => Refusal::Unreachable,
            Some(_) => Refusal::NoAnswer,
        }
    }

    fn text(self) -> String {
        match self {
            Refusal::Unreachable => t(L10nKey::ForwardRequestFailed).to_string(),
            Refusal::NoAnswer => t(L10nKey::ForwardUnanswered).to_string(),
            Refusal::Said(why) => why,
        }
    }
}

/// What a request came to.
#[derive(Default)]
struct Settled {
    /// The forwards there are after it, if the session said.
    list: Option<Vec<ManagedForward>>,
    refusal: Option<Refusal>,
    /// The forward an edit took out and put back when the new rule would not
    /// come up, under the id it has now.
    restored: Option<ManagedForward>,
}

/// Has `wanted` done. Blocks for as long as the session takes to answer, which
/// is limited, and with it the number of requests this makes.
///
/// What a request that failed has done all the same is in the list, so that is
/// asked for before the request is called a failure.
fn settle(route: &ForwardRoute, wanted: &Wanted) -> Settled {
    let (id, asked) = match wanted {
        Wanted::Rule {
            rule,
            replaces,
            any_port,
        } => return settle_rule(route, rule, replaces.as_ref(), *any_port),
        Wanted::Gone(forward) => (forward.id, route.remove(forward.id)),
        Wanted::Enabled { forward, on, .. } => (forward.id, route.set_enabled(forward.id, *on)),
    };
    let e = match asked {
        Ok(list) => {
            return Settled {
                list: Some(list),
                ..Default::default()
            };
        }
        Err(e) => e,
    };
    let list = route.try_list();
    let done = list
        .as_ref()
        .is_some_and(|list| wanted.is_so(list.iter().find(|f| f.id == id)));
    Settled {
        list,
        refusal: (!done).then(|| Refusal::of(&e)),
        restored: None,
    }
}

fn settle_rule(
    route: &ForwardRoute,
    rule: &SshForwardRule,
    replaces: Option<&ManagedForward>,
    any_port: bool,
) -> Settled {
    let failed = |list, refusal| Settled {
        list,
        refusal: Some(refusal),
        restored: None,
    };
    let mut list = match route.list() {
        Ok(list) => list,
        Err(e) if crate::terminal::pane_session_over(&e) => return failed(None, Refusal::of(&e)),
        Err(_) => return failed(None, Refusal::Unreachable),
    };
    // A saved edit is a replace, and the rule being replaced has to come
    // out first: the ordinary edit keeps the bind port, and the far side
    // really does bind it, so adding first would collide with the very
    // rule it is replacing and fail every edit that only renames a rule or
    // moves its target.
    if let Some(old) = replaces {
        let removed = settle(route, &Wanted::Gone(old.clone()));
        match (removed.list, removed.refusal) {
            (Some(left), None) => list = left,
            // The old rule may still be listening. Adding on top of that
            // would collide with it, and putting it back afterwards would
            // leave two of it.
            (list, refusal) => return failed(list, refusal.unwrap_or(Refusal::NoAnswer)),
        }
    }
    let mut placed = place(route, rule.clone(), &list);
    if any_port && placed.rejected {
        let before = placed.list.as_deref().unwrap_or(&list);
        let rule = SshForwardRule {
            bind_port: 0,
            ..rule.clone()
        };
        placed = place(route, rule, before);
    }
    let mut settled = Settled {
        list: placed.list,
        refusal: placed.refusal,
        restored: None,
    };
    // Put back what the edit took out, so the worst a failed Save can do is
    // leave everything exactly as it was. Also when the last question had no
    // answer: this one may.
    if let (Some(_), Some(old)) = (&settled.refusal, replaces) {
        let back = rule_of(old);
        if let Ok(now) = route.add(back.clone()) {
            let before = settled.list.as_ref().unwrap_or(&list);
            settled.restored = added_forward(&back, before, &now).cloned();
            settled.list = Some(now);
        }
    }
    settled
}

#[derive(Default)]
struct Placed {
    list: Option<Vec<ManagedForward>>,
    refusal: Option<Refusal>,
    /// The session answered and could not start it: a port that is taken, one
    /// this process may not have. Another port might do.
    rejected: bool,
}

/// Has the session put one rule up, and says what became of it.
///
/// A rule that could not be started is listed all the same, with the reason in
/// its status, so whether the add worked is a question about the entry it
/// appended rather than about whether the call returned. The dead entry is
/// taken back out: a forward listed as listening on nothing is worse than no
/// forward.
fn place(route: &ForwardRoute, rule: SshForwardRule, before: &[ManagedForward]) -> Placed {
    let (list, refusal) = match route.add(rule.clone()) {
        Ok(list) => (list, None),
        Err(e) => {
            let refusal = Some(Refusal::of(&e));
            match route.try_list() {
                Some(list) => (list, refusal),
                None => {
                    return Placed {
                        refusal,
                        ..Default::default()
                    };
                }
            }
        }
    };
    let Some(added) = added_forward(&rule, before, &list) else {
        return Placed {
            list: Some(list),
            refusal,
            rejected: false,
        };
    };
    match &added.status {
        // A switched-off rule reports an error because it binds nothing, and
        // that is what it was asked to do.
        ForwardStatus::Error(why) if added.enabled => Placed {
            refusal: Some(Refusal::Said(why.clone())),
            rejected: true,
            list: route.remove(added.id).ok().or(Some(list)),
        },
        _ => Placed {
            list: Some(list),
            ..Default::default()
        },
    }
}

/// The entry a request for `rule` just appended: the one the session did not
/// have before it was asked.
///
/// Ids come from a counter that only goes up, so "none of the ids from before"
/// names what is new exactly. That can be more than one: the port watch and
/// other windows have forwards put up too.
pub(crate) fn added_forward<'a>(
    rule: &SshForwardRule,
    before: &[ManagedForward],
    list: &'a [ManagedForward],
) -> Option<&'a ManagedForward> {
    list.iter().find(|m| {
        !before.iter().any(|b| b.id == m.id)
            && m.kind == rule.kind
            && m.bind_host == rule.bind_host
            && (rule.bind_port == 0 || m.bind_port == rule.bind_port)
            && m.target_host == rule.target_host
            && m.target_port == rule.target_port
            && m.description == rule.description
    })
}

/// The rule a live forward was made from.
///
/// An edit removes the old forward before adding the new one, so when the new
/// one will not come up this is what puts the old one back.
pub(crate) fn rule_of(forward: &ManagedForward) -> SshForwardRule {
    SshForwardRule {
        kind: forward.kind,
        bind_host: forward.bind_host.clone(),
        bind_port: forward.bind_port,
        target_host: forward.target_host.clone(),
        target_port: forward.target_port,
        description: forward.description.clone(),
        enabled: forward.enabled,
    }
}

/// Which of a saved host's rules a live forward was opened from, among
/// those not already switched to `enabled` — the one a switch in the panel
/// has to be written back to.
///
/// Matched on the whole mapping, since a live forward carries no reference to
/// the rule it came from. A saved rule always names its port, so the port the
/// forward bound is the one the rule asked for. A forward added in the panel
/// matches nothing and stays as temporary as it always was.
pub(crate) fn saved_rule_index(
    rules: &[ForwardRule],
    forward: &ManagedForward,
    enabled: bool,
) -> Option<usize> {
    rules.iter().position(|r| {
        let saved = crate::ui::ssh_connect::map_forward(r);
        saved.enabled != enabled
            && saved.kind == forward.kind
            && saved.bind_host == forward.bind_host
            && saved.bind_port == forward.bind_port
            && saved.target_host == forward.target_host
            && saved.target_port == forward.target_port
    })
}

/// What a forward's row says: the mapping, always, and the error beneath it
/// when the forward is on and failed.
///
/// The error used to take the mapping's place on the one truncated line, so a
/// failed row lost both: which forward it was, and most of why it failed. A
/// switched-off forward reports an error only because it binds nothing, so it
/// has none to show.
pub(crate) fn forward_row_lines(forward: &ManagedForward) -> (String, Option<String>) {
    let mapping = match forward.kind {
        SshForwardKind::Dynamic => "SOCKS".to_string(),
        _ => format!("→ {}:{}", forward.target_host, forward.target_port),
    };
    let error = match &forward.status {
        ForwardStatus::Error(msg) if forward.enabled => Some(msg.clone()),
        _ => None,
    };
    (mapping, error)
}

impl LoopbackForwardPanelState {
    /// A forward the panel shows, which are `owner`'s. It can be missing from
    /// the list while a request about it is out.
    pub(crate) fn forward(
        &self,
        owner: ForwardOwnerKey,
        forward_id: u64,
    ) -> Option<ManagedForward> {
        let listed = self.managed.iter().find(|m| m.id == forward_id);
        listed
            .or_else(|| self.requests.about(owner, forward_id)?.wanted.about())
            .cloned()
    }
}

impl Tty7App {
    /// Has something done about the forwards `pane_id` shows, and returns at
    /// once. The panel says what is under way and what came of it.
    pub(crate) fn ask_for_forward(
        &mut self,
        pane_id: u64,
        wanted: Wanted,
        cx: &mut Context<Self>,
    ) -> u64 {
        let route = self.forward_route(pane_id, cx);
        let requests = &mut self.loopback_panel.requests;
        let id = requests.send(route.owner_key(), pane_id, wanted.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let settled = crate::ui::host_ops::off_thread(move || settle(&route, &wanted)).await;
            let settled = settled.unwrap_or_else(|| Settled {
                refusal: Some(Refusal::NoAnswer),
                ..Default::default()
            });
            let _ = own_window::update(&this, cx, |app, window, cx| {
                app.land_forward_request(id, settled, window, cx)
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAY_SO_AFTER).await;
            let _ = this.update(cx, |app, cx| {
                let requests = &mut app.loopback_panel.requests.list;
                if let Some(request) = requests.iter_mut().find(|r| r.id == id && r.is_out()) {
                    request.progress = Progress::Waiting;
                    cx.notify();
                }
            });
        })
        .detach();
        id
    }

    fn land_forward_request(
        &mut self,
        id: u64,
        settled: Settled,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A later request about the same forward has taken its place, and
        // brings the list as it is after both.
        let Some(mut request) = self.loopback_panel.requests.land(id) else {
            return;
        };
        cx.notify();
        if let Some(list) = settled.list {
            let now = self.loopback_panel.requests.landed();
            if now == request.sent_at + 1 {
                self.show_forward_list(request.owner, now, list, cx);
            } else if let Some(shown) = self.right_panel.procs_pane {
                // Another one has been answered since this was sent, and there
                // is no telling which of the two lists is the later one.
                self.refresh_managed_forwards(shown, cx);
            }
        }
        let form_waits = self.loopback_panel.mf_request == Some(id);
        if form_waits {
            self.loopback_panel.mf_request = None;
        }
        let Some(refusal) = settled.refusal else {
            match &request.wanted {
                Wanted::Rule { .. } if form_waits => self.empty_forward_form(window, cx),
                Wanted::Enabled {
                    forward,
                    on,
                    profile: Some(profile),
                } => self.remember_forward_enabled(*profile, forward, *on, window, cx),
                _ => {}
            }
            return;
        };
        let why = refusal.text();
        if form_waits {
            self.loopback_panel.mf_error = Some(why.clone());
            // The rule came back under a new id and the form is still editing
            // it, so the form has to be pointed at the entry that now exists.
            // Otherwise the next Save would remove an id nobody has and add a
            // second copy of the rule.
            if settled.restored.is_some() {
                self.loopback_panel.mf_editing = settled.restored;
            }
        }
        let mut panes = self.tabs.iter().flat_map(|tab| tab.pane.terminals());
        let asked = |view: &crate::terminal::view::TerminalView| {
            view.pane_id == request.pane_id && view.forward_route().owner_key() == request.owner
        };
        if !panes.any(|leaf| asked(leaf.read(cx))) {
            return;
        }
        let what = match &request.wanted {
            Wanted::Rule { .. } if form_waits && self.shows_forward_form(cx) => return,
            Wanted::Rule { .. } => L10nKey::ForwardSetUpFailed,
            Wanted::Gone(_) => L10nKey::ForwardRemoveFailed,
            Wanted::Enabled { .. } => L10nKey::ForwardSwitchFailed,
        };
        window.push_notification(
            crate::ui::host_ops::failure(t_fmt(what, &[("error", &why)]), &why),
            cx,
        );
        if !matches!(request.wanted, Wanted::Rule { .. }) {
            request.progress = Progress::Failed(why);
            self.loopback_panel.requests.list.push(request);
        }
    }

    fn empty_forward_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loopback_panel.mf_editing = None;
        self.loopback_panel.mf_error = None;
        self.loopback_panel.form_pane_id = None;
        self.loopback_panel.mf_subs.clear();
        for input in [
            &self.loopback_panel.mf_bind_port,
            &self.loopback_panel.mf_target_host,
            &self.loopback_panel.mf_target_port,
            &self.loopback_panel.mf_description,
        ] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// The forwards of the pane on show, for its ports to be matched with. None
    /// for an SSH pane of the workspace's machine: the workspace's forwards
    /// lead to the machine, and the pane's ports are on another host.
    pub(crate) fn forward_rows(&self, pane_id: u64, cx: &gpui::App) -> Vec<ForwardRow> {
        let pane = self.pane_of_panel(pane_id, cx);
        if pane.is_some_and(|leaf| leaf.read(cx).is_ssh_of_its_machine()) {
            return Vec::new();
        }
        let owner = self.forward_route(pane_id, cx).owner_key();
        let panel = &self.loopback_panel;
        panel.requests.rows(owner, pane_id, &panel.managed)
    }

    /// Whether the form is open for this pane, and not for another daemon's of
    /// the same number.
    pub(crate) fn forward_form_is_for(&self, pane_id: u64, cx: &gpui::App) -> bool {
        self.loopback_panel.form_pane_id == Some(pane_id)
            && self.loopback_panel.form_owner == Some(self.forward_route(pane_id, cx).owner_key())
    }

    fn shows_forward_form(&self, cx: &gpui::App) -> bool {
        let shown = self.right_panel.procs_pane;
        self.right_panel_visible
            && self.right_panel_tab == crate::core::config::RightPanelTab::Info
            && shown.is_some_and(|pane_id| self.forward_form_is_for(pane_id, cx))
    }

    /// Takes what the session listed for the panel, and says whether it did:
    /// not when another pane's forwards are on show by now, nor when it was
    /// asked for before a request that has been answered since.
    pub(crate) fn show_forward_list(
        &mut self,
        owner: ForwardOwnerKey,
        asked_at: u64,
        mut list: Vec<ManagedForward>,
        cx: &gpui::App,
    ) -> bool {
        let Some(shown) = self.right_panel.procs_pane else {
            return false;
        };
        if self.forward_route(shown, cx).owner_key() != owner
            || self.loopback_panel.requests.landed() != asked_at
        {
            return false;
        }
        for forward in &mut list {
            forward.pane_id = shown;
        }
        self.loopback_panel.managed = list;
        true
    }

    /// Whether what the form is about is still being asked for.
    pub(crate) fn forward_form_waits(&self) -> bool {
        let panel = &self.loopback_panel;
        let editing = panel.form_owner.zip(panel.mf_editing.as_ref());
        panel.mf_request.is_some()
            || editing.is_some_and(|(owner, f)| panel.requests.about(owner, f.id).is_some())
    }

    /// What takes the form down. A request that is out is not called back by
    /// that: the list goes on showing it.
    pub(crate) fn forward_form_dismissal(&self) -> &'static str {
        match self.loopback_panel.mf_request {
            Some(_) => t(L10nKey::Close),
            None => t(L10nKey::Cancel),
        }
    }

    pub(crate) fn render_ssh_status_strip(
        &self,
        leaf: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let view = leaf.read(cx);
        view.ssh_phase()?;
        let elsewhere = view
            .ssh_ended_on_its_machine()
            .then(|| self.remote_machine_label(cx));
        if !view.ssh_disconnected() && elsewhere.is_none() {
            return None;
        }
        let host = view
            .terminal
            .ssh_endpoint()
            .map(|(h, _)| h)
            .or_else(|| view.remote_context().map(|c| c.target))
            .unwrap_or_default();

        // Why it ended. The strip used to say only that it *had* ended, so a
        // rejected key and a dropped network read identically — and the reason
        // scrolled away with the pane's own output.
        let reason = match view.ssh_phase() {
            Some(crate::daemon::protocol::SshPhase::Failed { reason }) if !reason.is_empty() => {
                Some(reason)
            }
            _ => None,
        };
        // A saved connection is editable; a one-off `user@host` is not, and
        // offering to edit one would open an empty page.
        let profile = view
            .ssh_spec()
            .and_then(|s| s.profile_id.clone())
            .and_then(|id| uuid::Uuid::parse_str(&id).ok());

        let theme = cx.theme();
        let (danger, foreground) = (theme.danger, theme.foreground);
        let theme_popover = theme.popover;

        let bar = crate::ui::notice::pill(danger, cx)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(foreground)
                    .child(if host.is_empty() {
                        t(L10nKey::ForwardDisconnected).to_string()
                    } else {
                        t_fmt(L10nKey::ForwardDisconnectedFrom, &[("host", &host)])
                    }),
            )
            .children(reason.map(|reason| {
                // The reason is whatever ssh said, and it runs past 360px more
                // often than not — a truncated "…" was the only account of a
                // rejected key the pane had left, its own output having
                // scrolled away. Hovering gives the whole sentence back.
                let full = reason.clone();
                div()
                    .id("ssh-strip-reason")
                    .max_w(px(360.))
                    .truncate()
                    .text_color(danger)
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                    })
                    .child(reason)
            }))
            // The chord was spelled "⌘⇧R" here. That is one platform's
            // rendering of one default: off macOS it names a modifier the
            // keyboard does not have, and either way it kept saying ⌘⇧R after
            // the user had rebound Reconnect to something else. Ask the keymap,
            // and say nothing at all when the action carries no binding.
            .children(
                elsewhere
                    .is_none()
                    .then(|| crate::ui::home::key_hint("RestartSshSession", cx))
                    .flatten()
                    .map(|keys| div().child(format!("· {keys}"))),
            )
            .child(match elsewhere {
                // The machine's connection is the machine's to make.
                Some(machine) => div()
                    .child(t_fmt(
                        L10nKey::SshReconnectOnMachine,
                        &[("machine", &machine)],
                    ))
                    .into_any_element(),
                // The strip's one action, as v4's primary: inverted neutral on
                // the popover fill the pill floats on. The red is the edge
                // and the reason; the button does not repeat it.
                None => Button::new("ssh-reconnect")
                    .label(crate::ui::i18n::t(crate::ui::i18n::L10nKey::Reconnect))
                    .custom(crate::ui::theme::inverted_button(theme_popover, cx))
                    .small()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.restart_ssh_session(window, cx)),
                    )
                    .into_any_element(),
            })
            .children(profile.map(|id| {
                Button::new("ssh-edit-profile")
                    .label(crate::ui::i18n::t(crate::ui::i18n::L10nKey::SshEditProfile))
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_ssh_profile_in_settings(id, window, cx)
                    }))
            }));
        // The bar only. `body_area` anchors it, together with whatever else is
        // floating down there — this used to place itself at `bottom_4` and so
        // did the remote input notice, on the same container.
        Some(bar.into_any_element())
    }

    pub(crate) fn forward_row(
        &self,
        ForwardRow { forward, note }: &ForwardRow,
        mono: &gpui::SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let sf = cx.global::<crate::ui::presets::Surfaces>().sidebar;
        let letter = match forward.kind {
            SshForwardKind::Local => "L",
            SshForwardKind::Remote => "R",
            SshForwardKind::Dynamic => "D",
        };
        // A switched-off forward has an error status only because it binds
        // nothing; it is drawn faded, not red.
        let off = !forward.enabled;
        let (mapping, error) = forward_row_lines(forward);
        let (waiting, error) = match note {
            Some(RowNote::Waiting(what)) => (Some(*what), None),
            Some(RowNote::Failed(why)) => (None, Some(why.clone())),
            None => (None, error),
        };
        // One that is being switched can still be removed.
        let owner = self.forward_route(forward.pane_id, cx).owner_key();
        let asked = self.loopback_panel.requests.about(owner, forward.id);
        let removable =
            waiting.is_none() || asked.is_some_and(|r| matches!(r.wanted, Wanted::Enabled { .. }));
        let errored = error.is_some();
        let bind = if matches!(forward.bind_host.as_str(), "127.0.0.1" | "localhost" | "") {
            forward.bind_port.to_string()
        } else {
            format!("{}:{}", forward.bind_host, forward.bind_port)
        };
        // The second line is the error when there is one, else what is under
        // way, else the description: the row grows to two lines at most, and the error is
        // the more urgent of the two. The description is still in the edit
        // form a click away.
        let danger = theme.danger;
        let second_line = match error.clone() {
            Some(msg) => {
                let full = gpui::SharedString::from(msg.clone());
                Some(
                    div()
                        .id(("panel-forward-error", forward.id as usize))
                        .truncate()
                        .text_size(rems(META))
                        .text_color(danger)
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                        })
                        .child(msg)
                        .into_any_element(),
                )
            }
            None => waiting
                .map(String::from)
                .or(forward.description.clone())
                .map(|line| {
                    div()
                        .truncate()
                        .text_size(rems(META))
                        .text_color(muted)
                        .child(line)
                        .into_any_element()
                }),
        };
        let pane_id = forward.pane_id;
        let forward_id = forward.id;
        let forward_for_edit = forward.clone();
        let group = gpui::SharedString::from(format!("panel-forward-{forward_id}"));

        let row = h_flex()
            .id(("panel-forward", forward_id as usize))
            .group(group.clone())
            .items_center()
            .gap(px(8.))
            // The port and process rows' box: 26px, padded `ROW_INSET` so the
            // text lands on the panel's 20px column and the trailing tile ends
            // 20px from the edge, on the panel's row corner. A described
            // forward, or a failed one, grows by its second line instead of
            // being clipped to one.
            .min_h(px(26.))
            .py(px(3.))
            .px(px(crate::ui::right_panel::ROW_INSET))
            .rounded(crate::ui::right_panel::ROW_FILL_RADIUS)
            .cursor_pointer()
            .hover(|s| s.bg(gpui::rgb(sf.hover)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.edit_managed_forward(forward_for_edit.clone(), window, cx)
            }))
            .child(crate::ui::right_panel::git_badge(
                letter,
                if errored { theme.danger } else { muted },
                mono,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.))
                    .when(off || waiting.is_some(), |col| col.opacity(0.5))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(crate::ui::right_panel::info_chip(
                                &bind,
                                theme.accent,
                                theme.foreground,
                                mono,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rems(TEXT_MONO))
                                    .font_family(mono.clone())
                                    .text_color(muted)
                                    .child(mapping),
                            ),
                    )
                    .children(second_line),
            )
            // Always shown, unlike Remove beside it: whether a forward is on is
            // state to read at a glance, not an action to go looking for.
            .child({
                let tip = if off {
                    t(L10nKey::ForwardTooltipTurnOn)
                } else {
                    t(L10nKey::ForwardTooltipTurnOff)
                };
                div()
                    .id(("panel-forward-enabled-tip", forward_id as usize))
                    .flex_shrink_0()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
                    })
                    .child(
                        crate::ui::settings::kit::switch((
                            "panel-forward-enabled",
                            forward_id as usize,
                        ))
                        .checked(forward.enabled)
                        .disabled(waiting.is_some())
                        .small()
                        .on_click(cx.listener(
                            move |this, on: &bool, _window, cx| {
                                this.set_managed_forward_enabled(pane_id, forward_id, *on, cx)
                            },
                        )),
                    )
            })
            .children(removable.then(|| {
                div()
                    .flex_shrink_0()
                    .opacity(0.)
                    .group_hover(group, |s| s.opacity(1.))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        crate::ui::tab_strip::chrome_tile(
                            Button::new(("panel-forward-del", forward_id as usize))
                                .icon(IconName::Close)
                                .xsmall(),
                            false,
                            cx,
                        )
                        .w(px(crate::ui::tab_strip::MIN_TARGET))
                        .h(px(crate::ui::tab_strip::MIN_TARGET))
                        .rounded(px(crate::ui::tab_strip::RAIL_TILE_RADIUS))
                        .tooltip(t(L10nKey::ForwardTooltipRemove))
                        .on_click(cx.listener(
                            move |this, _, _window, cx| {
                                this.remove_managed_forward(pane_id, forward_id, cx)
                            },
                        )),
                    )
            }));
        // An ssh error is something to paste into a search or a bug report,
        // and a tooltip cannot be selected.
        match error {
            Some(msg) => row
                .context_menu(move |menu, _window, _cx| {
                    let msg = msg.clone();
                    menu.item(PopupMenuItem::new(t(L10nKey::ForwardCopyError)).on_click(
                        move |_, _window, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(msg.clone()))
                        },
                    ))
                })
                .into_any_element(),
            None => row.into_any_element(),
        }
    }

    /// The form that adds a forward.
    ///
    /// Short by default — one number, because "bring the remote's :3000 over
    /// here" is what nearly every hand-built forward is, and collecting one
    /// number through five fields is what made this read like paperwork. The
    /// full `ssh -L` grammar is one disclosure away for the rest.
    pub(crate) fn forward_form(&self, pane_id: u64, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let sf = cx.global::<crate::ui::presets::Surfaces>().sidebar;
        let kind = self.loopback_panel.mf_kind;
        let editing = self.loopback_panel.mf_editing.is_some();
        let advanced = self.loopback_panel.mf_advanced;
        // What was asked for is what was typed when it was.
        let sent = self.loopback_panel.mf_request.is_some();
        let fields = self.managed_forward_fields(cx);
        // The form used to accept a click on Add and then do nothing at all
        // when the fields did not make a rule. Now Add is only live when there
        // is something to add, and the line below the form says what is still
        // missing — but not while the form has barely been touched.
        let rule = fields.collect();
        let complete = rule.is_some();
        let incomplete = !complete && !fields.is_blank();
        let selected = match kind {
            SshForwardKind::Local => 0,
            SshForwardKind::Remote => 1,
            SshForwardKind::Dynamic => 2,
        };
        let needs_target = kind != SshForwardKind::Dynamic;

        let pair = |label: &'static str,
                    host: &Entity<gpui_component::input::InputState>,
                    port: &Entity<gpui_component::input::InputState>| {
            h_flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .flex_none()
                        .w(px(30.))
                        .text_size(rems(META))
                        .text_color(muted)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(host).disabled(sent).xsmall()),
                )
                .child(div().text_size(rems(META)).text_color(muted).child(":"))
                .child(
                    div()
                        .w(px(52.))
                        .child(Input::new(port).disabled(sent).xsmall()),
                )
        };

        // Form text, not rows: on the panel's text column.
        v_flex()
            .px(px(crate::ui::right_panel::TEXT_INSET))
            .pt(px(6.))
            .pb(px(2.))
            .gap(px(5.))
            // Escape backs out of the form, the way it backs out of the sftp
            // edit box and every sheet the app puts up. Return is answered by
            // the boxes themselves — see `open_forward_form` — because
            // an Input takes Return before it can bubble to here.
            .on_key_down(
                cx.listener(move |this, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" {
                        this.close_managed_forward_form(window, cx);
                    }
                }),
            )
            .when(!advanced, |form| {
                form.child(
                    h_flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(rems(META))
                                .text_color(muted)
                                .child(t(L10nKey::ForwardPortLabel)),
                        )
                        .child(
                            div().w(px(64.)).child(
                                Input::new(&self.loopback_panel.mf_target_port)
                                    .disabled(sent)
                                    .xsmall(),
                            ),
                        )
                        // Where the port will come out, said before the click
                        // rather than after it. The number is the same one on
                        // both ends unless it is taken here, which is the case
                        // the row itself reports once the forward exists.
                        .children(rule.as_ref().map(|r| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(rems(META))
                                .text_color(muted)
                                .child(t_fmt(
                                    L10nKey::ForwardPortHere,
                                    &[("port", &r.bind_port.to_string())],
                                ))
                        })),
                )
            })
            .when(advanced, |form| {
                form.child(self.segmented(
                    "ssh-managed-forward-kind",
                    &[
                        t(L10nKey::ForwardLocal),
                        t(L10nKey::ForwardRemote),
                        t(L10nKey::ForwardDynamic),
                    ],
                    selected,
                    cx,
                    move |this, ix, _window, cx| {
                        let kind = match ix {
                            1 => SshForwardKind::Remote,
                            2 => SshForwardKind::Dynamic,
                            _ => SshForwardKind::Local,
                        };
                        this.set_managed_forward_kind(kind, cx);
                    },
                ))
                .child(pair(
                    t(L10nKey::ForwardBindLabel),
                    &self.loopback_panel.mf_bind_host,
                    &self.loopback_panel.mf_bind_port,
                ))
                .child(
                    div()
                        .opacity(if needs_target { 1.0 } else { NO_TARGET_FADE })
                        .child(pair(
                            if needs_target {
                                t(L10nKey::ForwardToLabel)
                            } else {
                                t(L10nKey::ForwardSocksLabel)
                            },
                            &self.loopback_panel.mf_target_host,
                            &self.loopback_panel.mf_target_port,
                        )),
                )
                .child(
                    Input::new(&self.loopback_panel.mf_description)
                        .disabled(sent)
                        .xsmall(),
                )
            })
            .when(incomplete, |form| {
                form.child(div().text_size(rems(META)).text_color(danger).child(
                    match (advanced, needs_target) {
                        (false, _) => t(L10nKey::ForwardNeedsPort),
                        (true, true) => t(L10nKey::SettingsFwdNeedsBoth),
                        (true, false) => t(L10nKey::SettingsFwdNeedsListen),
                    },
                ))
            })
            .when_some(self.loopback_panel.mf_error.clone(), |form, msg| {
                form.child(div().text_size(rems(META)).text_color(danger).child(msg))
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .pt(px(1.))
                    // An edit is always shown whole — the short form cannot
                    // spell what an existing rule may contain — so there is
                    // nothing to disclose and no toggle to offer.
                    .child(div().when(!editing, |slot| {
                        slot.child(
                            Button::new(("ssh-managed-forward-advanced", pane_id))
                                .label(if advanced {
                                    t(L10nKey::ForwardSimpleToggle)
                                } else {
                                    t(L10nKey::ForwardAdvancedToggle)
                                })
                                .ghost()
                                .xsmall()
                                .disabled(sent)
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.toggle_managed_forward_advanced(cx)
                                })),
                        )
                    }))
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .child(
                                Button::new(("ssh-managed-forward-cancel", pane_id))
                                    .label(self.forward_form_dismissal())
                                    .ghost()
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.close_managed_forward_form(window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("ssh-managed-forward-add", pane_id))
                                    .label(if editing {
                                        t(L10nKey::Save)
                                    } else {
                                        t(L10nKey::ForwardAdd)
                                    })
                                    // v4's primary: the panel's ink as the
                                    // fill, its opaque surface as the label.
                                    .custom(crate::ui::theme::inverted_button(
                                        gpui::rgb(sf.base).into(),
                                        cx,
                                    ))
                                    .xsmall()
                                    .disabled(!complete || self.forward_form_waits())
                                    .on_click(cx.listener(move |this, _, _window, cx| {
                                        this.add_managed_forward(pane_id, cx)
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(kind: SshForwardKind, bind_port: &str, host: &str, port: &str) -> ForwardFields {
        ForwardFields {
            advanced: true,
            kind,
            bind_host: "127.0.0.1".to_string(),
            bind_port: bind_port.to_string(),
            target_host: host.to_string(),
            target_port: port.to_string(),
            description: String::new(),
        }
    }

    fn managed(id: u64, bind_port: u16) -> ManagedForward {
        ManagedForward {
            id,
            pane_id: 7,
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".to_string(),
            bind_port,
            target_host: "10.0.0.5".to_string(),
            target_port: 80,
            description: Some("the staging box".to_string()),
            status: ForwardStatus::Listening,
            enabled: true,
        }
    }

    #[test]
    fn a_complete_local_rule_is_collected() {
        let rule = fields(SshForwardKind::Local, "8080", "10.0.0.5", "80")
            .collect()
            .expect("a bind port and a target make a rule");
        assert_eq!(rule.bind_port, 8080);
        assert_eq!(rule.target_host, "10.0.0.5");
        assert_eq!(rule.target_port, 80);
        assert_eq!(rule.description, None);
    }

    #[test]
    fn a_half_typed_rule_is_not_a_rule() {
        assert!(
            fields(SshForwardKind::Local, "", "10.0.0.5", "80")
                .collect()
                .is_none()
        );
        assert!(
            fields(SshForwardKind::Local, "8080", "", "80")
                .collect()
                .is_none()
        );
        assert!(
            fields(SshForwardKind::Local, "8080", "10.0.0.5", "")
                .collect()
                .is_none()
        );
        assert!(
            fields(SshForwardKind::Local, "http", "10.0.0.5", "80")
                .collect()
                .is_none(),
            "a service name is not a port"
        );
    }

    #[test]
    fn port_zero_is_refused_rather_than_quietly_ephemeral() {
        assert!(
            fields(SshForwardKind::Local, "0", "10.0.0.5", "80")
                .collect()
                .is_none(),
            "there is nowhere in this form to say which port the OS picked"
        );
        assert!(
            fields(SshForwardKind::Local, "8080", "10.0.0.5", "0")
                .collect()
                .is_none()
        );
    }

    /// The short form: one number, and the rule it makes reaches the far
    /// side's own loopback and comes out here under the same number.
    #[test]
    fn one_number_is_a_whole_rule_in_the_short_form() {
        let mut form = fields(SshForwardKind::Local, "", "", "3000");
        form.advanced = false;
        // Whatever a trip through the advanced form left behind is not part of
        // what the short form was asked for.
        form.bind_host = "0.0.0.0".to_string();
        form.description = "left over".to_string();
        let rule = form.collect().expect("a port is enough");
        assert_eq!(rule.kind, SshForwardKind::Local);
        assert_eq!(rule.bind_host, "127.0.0.1");
        assert_eq!(rule.bind_port, 3000, "the address has to be predictable");
        assert_eq!(rule.target_host, "localhost");
        assert_eq!(rule.target_port, 3000);
        assert_eq!(rule.description, None);
    }

    #[test]
    fn the_short_form_is_blank_until_the_port_is_typed() {
        let mut form = fields(SshForwardKind::Local, "8080", "10.0.0.5", "");
        form.advanced = false;
        assert!(
            form.is_blank(),
            "fields the short form does not show cannot make it dirty"
        );
        assert!(form.collect().is_none());
        form.target_port = "http".to_string();
        assert!(
            !form.is_blank(),
            "a typed port that is not one still counts"
        );
        assert!(form.collect().is_none());
    }

    #[test]
    fn a_socks_proxy_needs_nothing_but_a_port_to_listen_on() {
        let rule = fields(SshForwardKind::Dynamic, "1080", "", "")
            .collect()
            .expect("a dynamic forward has no target");
        assert_eq!(rule.bind_port, 1080);
        assert_eq!(rule.target_host, "");
        assert_eq!(rule.target_port, 0);
    }

    #[test]
    fn an_untouched_form_is_blank_and_a_touched_one_is_not() {
        let mut form = fields(SshForwardKind::Local, "", "", "");
        form.bind_host = String::new();
        assert!(form.is_blank());
        form.description = "  ".to_string();
        assert!(form.is_blank(), "whitespace is not typing");
        form.bind_port = "8".to_string();
        assert!(!form.is_blank());
    }

    #[test]
    fn a_rule_survives_the_round_trip_through_a_live_forward() {
        let rule = rule_of(&managed(3, 8080));
        assert_eq!(rule.kind, SshForwardKind::Local);
        assert_eq!(rule.bind_host, "127.0.0.1");
        assert_eq!(rule.bind_port, 8080);
        assert_eq!(rule.target_host, "10.0.0.5");
        assert_eq!(rule.target_port, 80);
        assert_eq!(rule.description.as_deref(), Some("the staging box"));
    }

    #[test]
    fn the_entry_an_add_appended_is_the_one_that_was_not_there_before() {
        let mut watched = managed(3, 3000);
        watched.target_host = "127.0.0.1".into();
        let list = vec![managed(1, 8080), watched, managed(4, 9090)];
        let rule = rule_of(&managed(0, 9090));
        let added = added_forward(&rule, &list[..1], &list).expect("the new entry");
        assert_eq!(added.id, 4);
        let any_port = SshForwardRule {
            bind_port: 0,
            ..rule.clone()
        };
        assert_eq!(added_forward(&any_port, &list[..1], &list), Some(added));
        assert!(
            added_forward(&rule, &list, &list).is_none(),
            "nothing was added, so there is nothing to point at"
        );
    }

    /// A failed forward keeps naming where it goes and says why it failed on
    /// a line of its own, whole, rather than in the mapping's place.
    #[test]
    fn a_failed_forward_keeps_its_mapping_and_adds_the_error_beneath_it() {
        let reason = "bind 127.0.0.1:8080: address already in use (os error 48)";
        let mut failed = managed(3, 8080);
        failed.status = ForwardStatus::Error(reason.to_string());
        let (mapping, error) = forward_row_lines(&failed);
        assert_eq!(mapping, "→ 10.0.0.5:80");
        assert_eq!(error.as_deref(), Some(reason));

        let (mapping, error) = forward_row_lines(&managed(3, 8080));
        assert_eq!(mapping, "→ 10.0.0.5:80");
        assert_eq!(error, None, "a listening forward has nothing to report");

        failed.enabled = false;
        assert_eq!(
            forward_row_lines(&failed).1,
            None,
            "a switched-off forward fails only because it binds nothing"
        );

        let mut socks = managed(4, 1080);
        socks.kind = SshForwardKind::Dynamic;
        socks.status = ForwardStatus::Error(reason.to_string());
        assert_eq!(
            forward_row_lines(&socks),
            ("SOCKS".to_string(), Some(reason.to_string()))
        );
    }

    #[test]
    fn a_switched_off_forward_keeps_its_switch_through_an_edit() {
        let mut off = managed(3, 8080);
        off.enabled = false;
        assert!(!rule_of(&off).enabled);
        assert!(rule_of(&managed(3, 8080)).enabled);
    }

    /// The panel's switch is written back to the saved host only for the rule
    /// the forward was opened from, and a rule added in the panel — which no
    /// saved rule describes — is left as temporary as it always was.
    #[test]
    fn a_switch_is_written_back_to_the_saved_rule_it_came_from() {
        use crate::core::ssh_profile::{ForwardKind, HostPort};
        let saved = |target: &str, enabled: bool| ForwardRule {
            kind: ForwardKind::Local,
            bind: HostPort::new("127.0.0.1", 8080),
            target: HostPort::new(target, 80),
            description: "the staging box".to_string(),
            enabled,
        };
        let rules = vec![saved("10.0.0.9", true), saved("10.0.0.5", true)];
        let live = managed(3, 8080);
        assert_eq!(saved_rule_index(&rules, &live, false), Some(1));
        assert_eq!(
            saved_rule_index(&rules, &live, true),
            None,
            "already on: nothing to write"
        );

        let mut elsewhere = managed(3, 8081);
        elsewhere.description = None;
        assert_eq!(saved_rule_index(&rules, &elsewhere, false), None);

        let mut remote = managed(3, 8080);
        remote.kind = SshForwardKind::Remote;
        assert_eq!(saved_rule_index(&rules, &remote, false), None);
    }
}

/// What the panel does while the session has yet to answer, against a daemon
/// that is told when to.
#[cfg(test)]
mod forward_request_tests {
    use super::*;
    use crate::daemon::protocol::{
        ClientMsg, DaemonMsg, DaemonVersion, PaneProcs, PortEntry, WorkspaceOp, WorkspaceRequest,
    };
    use crate::daemon::transport;
    use crate::terminal::view::test_stream_pair;
    use crate::terminal::{LocalPane, PaneRoute, TermSize};
    use crate::ui::app::WatchedKey;
    use crate::ui::app::test_window::harness_with_tabs;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::input::InputEvent;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// Long past anything these tests wait for: reaching it is the failure.
    const TOO_LONG: Duration = Duration::from_secs(20);

    /// What the session picks when it is to pick a port.
    const FREE_PORT: u16 = 40000;

    #[derive(Default)]
    struct Session {
        forwards: Vec<ManagedForward>,
        last_id: u64,
        /// What came in, in order: `list`, `add 8080`, `remove 1`, `on 1`,
        /// `off 1`.
        asked: Vec<String>,
        /// Changes are taken and neither made nor answered for now.
        held: bool,
        /// Nothing at all is answered.
        mute: bool,
        /// Changes are made, and not answered.
        tells_nobody: bool,
        /// This one change is taken and not made for now.
        stops_before: Option<&'static str>,
        /// This one is made, and answered with what there was then, but not
        /// for now.
        stops_after: Option<&'static str>,
        /// This one is answered with a no.
        refuses: Option<&'static str>,
        /// From the first of these on, whoever asks for something is hung up
        /// on, until it is the second.
        hangs_up: Option<(&'static str, &'static str)>,
        hanging_up: bool,
        /// What the pane's processes listen on.
        ports: Vec<u16>,
        /// How many daemons there were before this one.
        before: u32,
        /// It hangs up on whoever asks which daemon it is.
        says_no_name: bool,
    }

    #[derive(Clone)]
    struct FarSession(Arc<(Mutex<Session>, Condvar)>);

    impl FarSession {
        fn with(forwards: &[ManagedForward]) -> Self {
            crate::core::config::pin_test_config_dir();
            let session = Self(Arc::default());
            session.set(|s| {
                s.last_id = forwards.iter().map(|f| f.id).max().unwrap_or(0);
                s.forwards = forwards.to_vec();
            });
            let listener = transport::bind().expect("the scratch endpoint is free");
            let serving = session.clone();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let session = serving.clone();
                    std::thread::spawn(move || {
                        transport::authenticate(&mut stream)?;
                        let msg = ClientMsg::read(&mut stream)?;
                        match session.answer(msg) {
                            Some(answer) => answer.encode(&mut stream),
                            None => Ok(()),
                        }
                    });
                }
            });
            session
        }

        fn set(&self, change: impl FnOnce(&mut Session)) {
            change(&mut self.0.0.lock().unwrap());
            self.0.1.notify_all();
        }

        fn asked(&self) -> Vec<String> {
            self.0.0.lock().unwrap().asked.clone()
        }

        fn answer(&self, msg: ClientMsg) -> Option<DaemonMsg> {
            let msg = match msg {
                ClientMsg::OnWorkspace(req) => pane_request(*req)?,
                msg => msg,
            };
            let (lock, wake) = &*self.0;
            let mut s = lock.lock().unwrap();
            if let ClientMsg::Version = msg {
                return (!s.says_no_name).then(|| {
                    DaemonMsg::Version(DaemonVersion {
                        instance: format!("number {}", s.before),
                        ..DaemonVersion::current()
                    })
                });
            }
            let asked = match &msg {
                ClientMsg::ListForwards { .. } => "list".to_string(),
                ClientMsg::AddForward { rule, .. } => format!("add {}", rule.bind_port),
                ClientMsg::RemoveForward { forward_id, .. } => format!("remove {forward_id}"),
                ClientMsg::SetForwardEnabled {
                    forward_id,
                    enabled,
                    ..
                } => format!("{} {forward_id}", if *enabled { "on" } else { "off" }),
                ClientMsg::EnsureLoopbackForward(req) => format!("watched {}", req.remote_port),
                ClientMsg::QueryProcs { .. } => "ports".to_string(),
                _ => return None,
            };
            let lists = matches!(&asked[..], "list" | "ports");
            s.asked.push(asked.clone());
            wake.notify_all();
            let is = |one: Option<&str>| one == Some(&asked);
            if let Some((from, to)) = s.hangs_up {
                s.hanging_up |= asked == from;
                match asked == to {
                    true => s.hangs_up = None,
                    false if s.hanging_up => return None,
                    false => {}
                }
            }
            let mut s = wake
                .wait_while(s, |s| s.mute || (s.held && !lists) || is(s.stops_before))
                .unwrap();
            if is(s.refuses) {
                return Some(DaemonMsg::Error("not now".into()));
            }
            match msg {
                ClientMsg::AddForward { pane_id, rule } => {
                    s.last_id += 1;
                    let port = match rule.bind_port {
                        0 => FREE_PORT,
                        port => port,
                    };
                    let taken = s.forwards.iter().any(|f| f.enabled && f.bind_port == port);
                    let forward = ManagedForward {
                        id: s.last_id,
                        pane_id,
                        kind: rule.kind,
                        bind_host: rule.bind_host,
                        bind_port: port,
                        target_host: rule.target_host,
                        target_port: rule.target_port,
                        description: rule.description,
                        status: match taken {
                            true => ForwardStatus::Error("the port is taken".into()),
                            false => ForwardStatus::Listening,
                        },
                        enabled: rule.enabled,
                    };
                    s.forwards.push(forward);
                }
                ClientMsg::RemoveForward { forward_id, .. } => {
                    s.forwards.retain(|f| f.id != forward_id);
                }
                ClientMsg::SetForwardEnabled {
                    forward_id,
                    enabled,
                    ..
                } => match s.forwards.iter_mut().find(|f| f.id == forward_id) {
                    Some(forward) => forward.enabled = enabled,
                    None => return Some(DaemonMsg::Error(format!("no forward {forward_id}"))),
                },
                ClientMsg::QueryProcs { .. } => {
                    let listens = |port: &u16| PortEntry {
                        port: *port,
                        pid: 1,
                        name: "node".into(),
                        addr: "127.0.0.1".into(),
                    };
                    return Some(DaemonMsg::Procs(PaneProcs {
                        ports: s.ports.iter().map(listens).collect(),
                        ..Default::default()
                    }));
                }
                ClientMsg::EnsureLoopbackForward(_) => return None,
                _ => {}
            }
            if s.tells_nobody && !lists {
                // For longer than anybody waits.
                drop(s);
                std::thread::sleep(TOO_LONG);
                return None;
            }
            let answer = DaemonMsg::ForwardList(s.forwards.clone());
            drop(wake.wait_while(s, |s| is(s.stops_after)).unwrap());
            Some(answer)
        }

        /// Until it was asked to do `what`.
        fn wait_until_asked(&self, what: &str, vcx: &mut VisualTestContext) {
            let deadline = Instant::now() + TOO_LONG;
            while !self.asked().iter().any(|a| a == what) {
                assert!(Instant::now() < deadline, "never asked to {what}");
                std::thread::sleep(Duration::from_millis(5));
                vcx.run_until_parked();
            }
        }
    }

    /// What a pane would ask for where a workspace asks for this.
    fn pane_request(req: WorkspaceRequest) -> Option<ClientMsg> {
        let pane_id = req.view_pane;
        Some(match req.op {
            WorkspaceOp::ListForwards => ClientMsg::ListForwards { pane_id },
            WorkspaceOp::AddForward { rule } => ClientMsg::AddForward { pane_id, rule },
            WorkspaceOp::RemoveForward { forward_id } => ClientMsg::RemoveForward {
                pane_id,
                forward_id,
            },
            WorkspaceOp::SetForwardEnabled {
                forward_id,
                enabled,
            } => ClientMsg::SetForwardEnabled {
                pane_id,
                forward_id,
                enabled,
            },
            _ => return None,
        })
    }

    fn forward(id: u64, port: u16) -> ManagedForward {
        ManagedForward {
            id,
            pane_id: 1,
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".to_string(),
            bind_port: port,
            target_host: "10.0.0.5".to_string(),
            target_port: 80,
            description: None,
            status: ForwardStatus::Listening,
            enabled: true,
        }
    }

    type Click = fn(&mut Tty7App, &mut gpui::Window, &mut Context<Tty7App>);

    /// Each of the clicks that ask the session for something returns while the
    /// session keeps its answer to itself. What each has asked for in the end
    /// stands next to it.
    #[gpui::test]
    fn no_click_waits_for_the_session(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let clicks: [(&str, Click, &str); 5] = [
            (
                "switching one off",
                |app, _, cx| app.set_managed_forward_enabled(1, 1, false, cx),
                "off 1",
            ),
            (
                "removing one",
                |app, _, cx| app.remove_managed_forward(1, 1, cx),
                "remove 1",
            ),
            (
                "opening the form",
                |app, window, cx| app.toggle_managed_forward_form(1, window, cx),
                "list",
            ),
            (
                "adding one",
                |app, window, cx| {
                    fill(app, "9000", window, cx);
                    app.add_managed_forward(1, cx)
                },
                "add 9000",
            ),
            (
                "editing one",
                |app, window, cx| {
                    app.edit_managed_forward(forward(1, 8080), window, cx);
                    app.add_managed_forward(1, cx)
                },
                "remove 1",
            ),
        ];
        let mut held_up = Vec::new();
        for (what, click, asks) in clicks {
            let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
            session.set(|s| {
                s.mute = true;
                s.held = true;
                s.asked.clear();
            });
            // A window that waits is let go after a while, for the test to say
            // so and not to hang. That is before any of the requests gives up.
            let (done, waiting) = std::sync::mpsc::channel::<()>();
            let watched = session.clone();
            let watch = std::thread::spawn(move || {
                let waited = waiting.recv_timeout(Duration::from_millis(1500)).is_err();
                if waited {
                    watched.set(|s| s.mute = false);
                }
                waited
            });
            app.update_in(&mut vcx, |app, window, cx| {
                app.loopback_panel.managed = vec![forward(1, 8080)];
                click(app, window, cx);
            });
            // What the click leaves the window to do next is on its time too.
            vcx.run_until_parked();
            let _ = done.send(());
            if watch.join().unwrap() {
                held_up.push(what);
            }
            // The list some of them ask for first is not all they want.
            session.set(|s| s.mute = false);
            session.wait_until_asked(asks, &mut vcx);
        }
        assert!(held_up.is_empty(), "the window waited: {held_up:?}");
    }

    /// Fills the long form in with a forward of `port` to 10.0.0.5:80.
    fn fill(app: &mut Tty7App, port: &str, window: &mut gpui::Window, cx: &mut Context<Tty7App>) {
        app.open_forward_form(1, cx);
        app.loopback_panel.mf_advanced = true;
        let typed = [
            (&app.loopback_panel.mf_bind_port, port),
            (&app.loopback_panel.mf_target_host, "10.0.0.5"),
            (&app.loopback_panel.mf_target_port, "80"),
        ];
        for (input, value) in typed {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
    }

    /// Lets the window go on until `so`, which then stays so.
    fn until(
        what: &str,
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        so: impl Fn(&Tty7App) -> bool,
    ) {
        let deadline = Instant::now() + TOO_LONG;
        loop {
            // The panel asks for the list every two seconds.
            vcx.background_executor
                .advance_clock(Duration::from_millis(100));
            vcx.run_until_parked();
            if app.read_with(vcx, |app, _| so(app)) {
                return;
            }
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whose forwards the only pane there is has asked for.
    fn the_pane(app: &Tty7App) -> ForwardOwnerKey {
        let asked = app.loopback_panel.requests.list.first();
        asked.map_or(owner_of(1), |request| request.owner)
    }

    fn owner_of(pane: u64) -> ForwardOwnerKey {
        ForwardOwnerKey::Pane(LocalPane::for_test(pane).key())
    }

    fn nothing_is_out(app: &Tty7App) -> bool {
        !app.loopback_panel.requests.any_out(the_pane(app))
    }

    /// Each forward the panel draws: its port, whether it is on, and what it
    /// says of itself.
    fn drawn(app: &Tty7App) -> Vec<(u16, bool, Option<RowNote>)> {
        let panel = &app.loopback_panel;
        panel
            .requests
            .rows(the_pane(app), 1, &panel.managed)
            .into_iter()
            .map(|row| (row.forward.bind_port, row.forward.enabled, row.note))
            .collect()
    }

    fn waiting(what: L10nKey) -> Option<RowNote> {
        Some(RowNote::Waiting(t(what)))
    }

    fn failed(why: &str) -> Option<RowNote> {
        Some(RowNote::Failed(why.to_string()))
    }

    fn notices(vcx: &mut VisualTestContext) -> usize {
        vcx.update(|window, cx| window.notifications(cx).len())
    }

    /// A window on pane 1, an SSH session whose forwards the panel has listed
    /// and goes on listing.
    fn panel_of(
        session: &FarSession,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Tty7App>,
        VisualTestContext,
        Vec<crate::daemon::transport::Stream>,
    ) {
        let (app, mut vcx, mut streams) = harness_with_tabs(cx, 1);
        connect(&mut streams[0]);
        app.update(&mut vcx, |app, cx| {
            app.right_panel_visible = true;
            app.right_panel_tab = crate::core::config::RightPanelTab::Info;
            cx.notify();
        });
        let forwards = session.0.0.lock().unwrap().forwards.clone();
        until("the panel has the list", &app, &mut vcx, |app| {
            app.right_panel.managed_fresh && app.loopback_panel.managed == forwards
        });
        (app, vcx, streams)
    }

    /// The window shows pane 1 anew.
    fn attach_again(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> crate::daemon::transport::Stream {
        app.update_in(vcx, |app, window, cx| {
            let (view, mut stream) = crate::terminal::view::quiet_test_ssh_pane(1, window, cx);
            connect(&mut stream);
            app.tabs[0].pane = crate::ui::pane::Pane::leaf(crate::ui::pane::PaneSlot::Ready(view));
            cx.notify();
            stream
        })
    }

    /// What the daemon says of a pane with an SSH session that is up.
    fn connect(pane: &mut crate::daemon::transport::Stream) {
        use crate::daemon::protocol::{RemoteContext, RemoteKind, SshPhase};
        for msg in [
            DaemonMsg::RemoteContext(Some(RemoteContext {
                kind: RemoteKind::NativeSsh,
                argv: Vec::new(),
                target: "build-box".into(),
            })),
            DaemonMsg::SshStatus {
                phase: SshPhase::Connected,
            },
        ] {
            msg.encode(pane).unwrap();
        }
    }

    fn a_while_later(vcx: &mut VisualTestContext) {
        vcx.background_executor.advance_clock(SAY_SO_AFTER * 2);
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_forward_on_its_way_out_says_so_until_it_is_gone(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080), forward(2, 9090)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        session.wait_until_asked("remove 1", &mut vcx);
        vcx.run_until_parked();
        let on = |port| (port, true, None);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [on(8080), on(9090)]
        );

        a_while_later(&mut vcx);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(8080, true, waiting(L10nKey::ForwardRemoving)), on(9090)]
        );
        // Clicked again, and asked to be something else.
        app.update_in(&mut vcx, |app, window, cx| {
            app.remove_managed_forward(1, 1, cx);
            app.set_managed_forward_enabled(1, 1, false, cx);
            app.edit_managed_forward(forward(1, 8080), window, cx);
            assert_eq!(app.loopback_panel.form_pane_id, None);
        });
        // The panel goes to another pane and comes back, and the session takes
        // it off its list before it answers.
        app.update(&mut vcx, |app, _| {
            app.loopback_panel.managed = vec![forward(2, 9090)];
            assert_eq!(
                drawn(app),
                [on(9090), (8080, true, waiting(L10nKey::ForwardRemoving))]
            );
        });

        session.set(|s| s.held = false);
        until("it is gone", &app, &mut vcx, nothing_is_out);
        assert_eq!(app.read_with(&vcx, |app, _| drawn(app)), [on(9090)]);
        assert_eq!(notices(&mut vcx), 0);
        let asked = session.asked();
        assert_eq!(asked.iter().filter(|a| *a == "remove 1").count(), 1);
        assert!(!asked.contains(&"off 1".to_string()));
    }

    /// The time is up, the forward says that, and can be asked for again. What
    /// the session does later shows in its list, and ends the complaint.
    #[gpui::test]
    fn a_switch_nobody_answers_fails_and_a_late_one_is_seen(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| {
            app.set_managed_forward_enabled(1, 1, false, cx)
        });
        a_while_later(&mut vcx);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(8080, false, waiting(L10nKey::ForwardApplying))],
            "the switch stands where it was put"
        );
        until("it is given up", &app, &mut vcx, nothing_is_out);
        let no_answer = failed(t(L10nKey::ForwardUnanswered));
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(8080, true, no_answer)],
            "what is there, and that this is not what was wanted"
        );
        assert_eq!(notices(&mut vcx), 1);

        session.set(|s| s.held = false);
        until("the late change is seen", &app, &mut vcx, |app| {
            drawn(app) == [(8080, false, None)]
        });
        app.update(&mut vcx, |app, cx| {
            app.set_managed_forward_enabled(1, 1, true, cx)
        });
        until("it is answered", &app, &mut vcx, nothing_is_out);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(8080, true, None)]
        );
        assert_eq!(notices(&mut vcx), 1);
    }

    /// The session's first list after the time was up has it done: no failure.
    #[gpui::test]
    fn a_change_that_was_made_without_an_answer_is_no_failure(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.tells_nobody = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
            app.remove_managed_forward(1, 1, cx);
        });
        until("both are settled", &app, &mut vcx, nothing_is_out);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(9000, true, None)]
        );
        assert_eq!(
            app.read_with(&vcx, |app, _| app.loopback_panel.form_pane_id),
            None
        );
        assert_eq!(notices(&mut vcx), 0);
    }

    #[gpui::test]
    fn one_that_is_being_switched_can_be_removed(cx: &mut TestAppContext) {
        let mut off = forward(1, 8080);
        off.enabled = false;
        let session = FarSession::with(&[off]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| {
            app.set_managed_forward_enabled(1, 1, true, cx)
        });
        session.wait_until_asked("on 1", &mut vcx);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        session.wait_until_asked("remove 1", &mut vcx);
        a_while_later(&mut vcx);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(8080, false, waiting(L10nKey::ForwardRemoving))]
        );
        session.set(|s| s.held = false);
        until("it is gone", &app, &mut vcx, nothing_is_out);
        until("both were answered", &app, &mut vcx, |_| {
            crate::ui::host_ops::all_done()
        });
        assert!(app.read_with(&vcx, |app, _| drawn(app)).is_empty());
        assert_eq!(
            notices(&mut vcx),
            0,
            "nobody asks about the switch any more"
        );
    }

    #[gpui::test]
    fn the_form_waits_for_its_rule_and_closes_on_it(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
            app.add_managed_forward(1, cx);
        });
        session.wait_until_asked("add 9000", &mut vcx);
        a_while_later(&mut vcx);
        app.read_with(&vcx, |app, _| {
            assert_eq!(drawn(app), [(9000, true, waiting(L10nKey::ForwardAdding))]);
            assert_eq!(app.loopback_panel.form_pane_id, Some(1));
            assert!(app.forward_form_waits());
        });
        session.set(|s| s.held = false);
        until("it is up", &app, &mut vcx, nothing_is_out);
        app.read_with(&vcx, |app, _| {
            assert_eq!(drawn(app), [(9000, true, None)]);
            assert_eq!(app.loopback_panel.form_pane_id, None);
        });
        assert_eq!(
            session.asked().iter().filter(|a| *a == "add 9000").count(),
            1
        );
    }

    /// Nobody answers: the form says so and keeps what was typed. The session
    /// put it up after all, and the next list has it.
    #[gpui::test]
    fn an_add_nobody_answers_stays_in_the_form(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
        });
        until("it is given up", &app, &mut vcx, nothing_is_out);
        app.read_with(&vcx, |app, cx| {
            let panel = &app.loopback_panel;
            assert!(drawn(app).is_empty());
            assert_eq!(panel.form_pane_id, Some(1));
            assert_eq!(
                panel.mf_error.as_deref(),
                Some(t(L10nKey::ForwardUnanswered))
            );
            assert_eq!(panel.mf_bind_port.read(cx).value(), "9000");
            assert!(!app.forward_form_waits(), "it can be asked for again");
        });
        assert_eq!(notices(&mut vcx), 0, "the form has said it");
        session.set(|s| s.held = false);
        until("the late one is seen", &app, &mut vcx, |app| {
            drawn(app) == [(9000, true, None)]
        });
    }

    /// Taking the form down does not call the request back, so the panel shows
    /// it all the same, and a failure has to be told without the form.
    #[gpui::test]
    fn a_form_that_is_closed_leaves_its_rule_under_way(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 9000)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
            assert_eq!(app.forward_form_dismissal(), t(L10nKey::Close));
            app.close_managed_forward_form(window, cx);
        });
        a_while_later(&mut vcx);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [
                (9000, true, None),
                (9000, true, waiting(L10nKey::ForwardAdding))
            ]
        );
        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_managed_forward_form(1, window, cx);
            assert_eq!(app.forward_form_dismissal(), t(L10nKey::Cancel));
        });
        session.set(|s| s.held = false);
        until("it is refused", &app, &mut vcx, nothing_is_out);
        app.read_with(&vcx, |app, _| {
            assert_eq!(drawn(app), [(9000, true, None)], "the dead one is gone");
            assert_eq!(app.loopback_panel.mf_error, None, "it is another form now");
            assert_eq!(app.loopback_panel.form_pane_id, Some(1));
        });
        assert_eq!(notices(&mut vcx), 1);
    }

    /// The pane has been closed, and a failure is nobody's business.
    #[gpui::test]
    fn a_pane_that_is_gone_hears_of_no_failure(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        session.wait_until_asked("remove 1", &mut vcx);
        app.update(&mut vcx, |app, _| app.tabs.clear());
        until("it is given up", &app, &mut vcx, nothing_is_out);
        assert_eq!(notices(&mut vcx), 0);
        assert!(app.read_with(&vcx, |app, _| app.loopback_panel.requests.list.is_empty()));
    }

    /// Puts a pane of another machine in front that has the number of the one
    /// in the first tab, with lists of its forwards still to come.
    fn show_the_machines_pane_1(
        session: &FarSession,
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> crate::daemon::transport::Stream {
        session.set(|s| s.stops_before = Some("list"));
        let stream = app.update_in(vcx, |app, window, cx| {
            let spec = serde_json::from_str(
                r#"{"host":"dev.example.com","port":22,"user":"me","auth_mode":"auto"}"#,
            );
            let (view, stream) = crate::terminal::view::quiet_test_pane(1, window, cx);
            let workspace = crate::terminal::PaneWorkspace {
                workspace: crate::core::session::WorkspaceId::new(),
                target: crate::core::session::RemoteTarget::direct("me", "dev.example.com", 22),
                spec: Ok(spec.unwrap()),
                label: None,
                resize_echo: false,
                size_lease: false,
            };
            view.update(cx, |view, _| view.set_workspace(Some(workspace)));
            let pane = crate::ui::pane::Pane::leaf(crate::ui::pane::PaneSlot::Ready(view));
            app.tabs.push(crate::ui::app::Tab::new(pane));
            app.active = 1;
            cx.notify();
            stream
        });
        vcx.run_until_parked();
        stream
    }

    /// Each daemon numbers its panes on its own. What was asked for one is
    /// settled for that one, whatever has come to the front since.
    #[gpui::test]
    fn an_answer_is_not_for_another_daemons_pane_of_the_same_number(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_managed_forward_form(1, window, cx);
            app.set_managed_forward_enabled(1, 1, false, cx);
        });
        session.wait_until_asked("off 1", &mut vcx);

        let _stream = show_the_machines_pane_1(&session, &app, &mut vcx);
        let nothing_of_it = |app: &Tty7App, cx: &gpui::App| {
            app.loopback_panel.managed.is_empty()
                && app.forward_rows(1, cx).is_empty()
                && !app.forward_form_is_for(1, cx)
        };
        assert!(app.read_with(&vcx, nothing_of_it));
        session.set(|s| s.held = false);
        until("it is off", &app, &mut vcx, nothing_is_out);
        assert!(app.read_with(&vcx, nothing_of_it));

        app.update(&mut vcx, |app, cx| {
            app.active = 0;
            cx.notify();
        });
        session.set(|s| s.stops_before = None);
        until("its own list is back", &app, &mut vcx, |app| {
            drawn(app) == [(8080, false, None)]
        });
        assert!(app.read_with(&vcx, |app, cx| app.forward_form_is_for(1, cx)));
    }

    /// The form is out of sight: what is in front is a pane of another daemon
    /// that only has the number.
    #[gpui::test]
    fn a_failure_is_told_when_its_form_is_out_of_sight(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
        });
        session.wait_until_asked("add 9000", &mut vcx);
        let _stream = show_the_machines_pane_1(&session, &app, &mut vcx);
        until("it is given up", &app, &mut vcx, nothing_is_out);
        assert_eq!(notices(&mut vcx), 1);
    }

    /// The pane has been closed, and the one that is left only has its number.
    #[gpui::test]
    fn another_daemons_pane_does_not_hear_of_it_either(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        session.wait_until_asked("remove 1", &mut vcx);
        let _stream = show_the_machines_pane_1(&session, &app, &mut vcx);
        app.update(&mut vcx, |app, cx| {
            app.tabs.remove(0);
            app.active = 0;
            cx.notify();
        });
        until("it is given up", &app, &mut vcx, nothing_is_out);
        assert_eq!(notices(&mut vcx), 0);
    }

    #[gpui::test]
    fn a_port_that_is_taken_is_swapped_only_in_the_short_form(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 9000)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
        });
        until("it is refused", &app, &mut vcx, nothing_is_out);
        app.update_in(&mut vcx, |app, window, cx| {
            let error = app.loopback_panel.mf_error.clone();
            assert_eq!(error.as_deref(), Some("the port is taken"));
            assert_eq!(drawn(app), [(9000, true, None)]);

            app.close_managed_forward_form(window, cx);
            app.toggle_managed_forward_form(1, window, cx);
            let port = app.loopback_panel.mf_target_port.clone();
            port.update(cx, |port, cx| port.set_value("9000", window, cx));
            app.add_managed_forward(1, cx);
        });
        until("it is up", &app, &mut vcx, nothing_is_out);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(9000, true, None), (FREE_PORT, true, None)]
        );
    }

    /// The new rule does not come up, so the old one is put back, and that is
    /// what the form goes on editing.
    #[gpui::test]
    fn an_edit_that_fails_puts_the_old_rule_back(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080), forward(2, 9000)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.edit_managed_forward(forward(1, 8080), window, cx);
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
        });
        until("it is refused", &app, &mut vcx, nothing_is_out);
        app.update_in(&mut vcx, |app, window, cx| {
            assert_eq!(drawn(app), [(9000, true, None), (8080, true, None)]);
            let editing = app.loopback_panel.mf_editing.as_ref();
            assert_eq!(editing.map(|f| (f.id, f.bind_port)), Some((4, 8080)));
            fill(app, "9001", window, cx);
            app.add_managed_forward(1, cx);
        });
        until("it is up", &app, &mut vcx, nothing_is_out);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(9000, true, None), (9001, true, None)]
        );
    }

    /// The same when the session is gone for a moment, and says neither whether
    /// the new rule came up nor what there is. It is back by the time it is
    /// asked for the old one.
    #[gpui::test]
    fn an_edit_that_nobody_answers_puts_the_old_rule_back(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.hangs_up = Some(("add 9001", "add 8080")));
        app.update_in(&mut vcx, |app, window, cx| {
            app.edit_managed_forward(forward(1, 8080), window, cx);
            fill(app, "9001", window, cx);
            app.add_managed_forward(1, cx);
        });
        until("it is given up", &app, &mut vcx, nothing_is_out);
        app.read_with(&vcx, |app, _| {
            assert_eq!(drawn(app), [(8080, true, None)]);
            let panel = &app.loopback_panel;
            let editing = panel.mf_editing.as_ref();
            assert_eq!(editing.map(|f| (f.id, f.bind_port)), Some((2, 8080)));
            let error = panel.mf_error.as_deref();
            assert_eq!(error, Some(t(L10nKey::ForwardUnanswered)));
        });
    }

    /// Two are removed one after the other. The first is answered last, with
    /// what there was before the second had gone.
    #[gpui::test]
    fn an_answer_that_was_overtaken_does_not_bring_a_forward_back(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080), forward(2, 9090)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.stops_after = Some("remove 1"));
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        until("the first is made", &app, &mut vcx, |_| {
            session.0.0.lock().unwrap().forwards.len() == 1
        });
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 2, cx));
        until("the second is answered", &app, &mut vcx, |app| {
            app.loopback_panel
                .requests
                .about(the_pane(app), 2)
                .is_none()
        });
        session.set(|s| s.stops_after = None);
        until("the first is answered", &app, &mut vcx, nothing_is_out);
        assert_eq!(app.read_with(&vcx, |app, _| drawn(app)), []);
    }

    /// Which of two answers is the later one cannot be told, so the session is
    /// asked again. No time goes by here for the panel to do so by itself.
    #[gpui::test]
    fn answers_that_cross_are_followed_by_a_question(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080), forward(2, 9090)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.stops_before = Some("remove 2"));
        app.update(&mut vcx, |app, cx| {
            app.remove_managed_forward(1, 1, cx);
            app.remove_managed_forward(1, 2, cx);
        });
        session.wait_until_asked("remove 2", &mut vcx);
        let deadline = Instant::now() + TOO_LONG;
        for (freed, left) in [(Some("remove 2"), 1), (None, 0)] {
            session.set(|s| s.stops_before = freed);
            while app.read_with(&vcx, |app, _| {
                app.loopback_panel.managed.len() > left
                    || app.loopback_panel.requests.list.len() > left
            }) {
                assert!(Instant::now() < deadline, "{left} are left in the end");
                std::thread::sleep(Duration::from_millis(5));
                vcx.run_until_parked();
            }
        }
    }

    /// A form that was closed with its rule under way, and filled in again.
    #[gpui::test]
    fn the_same_rule_is_not_asked_for_twice(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.add_managed_forward(1, cx);
            app.close_managed_forward_form(window, cx);
            fill(app, "9000", window, cx);
            assert!(!app.forward_form_waits());
            app.add_managed_forward(1, cx);
            assert!(app.forward_form_waits(), "for the one that is out");
        });
        session.wait_until_asked("add 9000", &mut vcx);
        session.set(|s| s.held = false);
        until("it is up", &app, &mut vcx, nothing_is_out);
        app.read_with(&vcx, |app, _| {
            assert_eq!(drawn(app), [(9000, true, None)]);
            assert_eq!(app.loopback_panel.form_pane_id, None);
        });
        let asked = session.asked();
        assert_eq!(asked.iter().filter(|a| *a == "add 9000").count(), 1);
    }

    /// Only the same rule for the same forwards, and in the same one's place.
    #[test]
    fn another_rule_is_another_request() {
        let owner = owner_of(1);
        let rule = rule_of(&forward(0, 9000));
        let mut requests = ForwardRequests::default();
        let wanted = |rule: &SshForwardRule, replaces, any_port| Wanted::Rule {
            rule: rule.clone(),
            replaces,
            any_port,
        };
        let just_that = wanted(&rule, None, false);
        let id = requests.send(owner, 1, wanted(&rule, None, false));
        assert_eq!(requests.asks_for(owner, &just_that), Some(id));
        // The short form takes another port when that one is taken. The full one
        // was told which it is to be.
        let any_port = wanted(&rule, None, true);
        assert_eq!(requests.asks_for(owner, &any_port), None);
        let named = SshForwardRule {
            description: Some("the staging box".into()),
            ..rule.clone()
        };
        assert_eq!(requests.asks_for(owner, &wanted(&named, None, false)), None);
        let old = forward(1, 8080);
        let edit = wanted(&rule, Some(old), false);
        assert_eq!(requests.asks_for(owner, &edit), None);
        let elsewhere = owner_of(2);
        assert_eq!(requests.asks_for(elsewhere, &just_that), None);
        requests.list[0].progress = Progress::Failed("no".into());
        assert_eq!(requests.asks_for(owner, &just_that), None);

        // Two that differ in nothing but that, put up at once.
        let mut mine = forward(2, 9000);
        mine.description = named.description.clone();
        let list = [forward(1, 9000), mine];
        let added = added_forward(&named, &[], &list).map(|f| f.id);
        assert_eq!(added, Some(2));
    }

    #[gpui::test]
    fn a_form_that_waits_keeps_its_kind(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "9000", window, cx);
            app.set_managed_forward_kind(SshForwardKind::Remote, cx);
            app.add_managed_forward(1, cx);
            app.set_managed_forward_kind(SshForwardKind::Dynamic, cx);
            assert_eq!(app.loopback_panel.mf_kind, SshForwardKind::Remote);
            app.close_managed_forward_form(window, cx);
            app.set_managed_forward_kind(SshForwardKind::Dynamic, cx);
            assert_eq!(app.loopback_panel.mf_kind, SshForwardKind::Dynamic);
        });
    }

    /// To pane 1 of a workspace.
    fn on_workspace(
        spec: Result<Box<crate::daemon::protocol::NativeSshSpec>, String>,
    ) -> ForwardRoute {
        use crate::core::session::{RemoteTarget, WorkspaceId};
        let target = RemoteTarget::Direct {
            user: "me".into(),
            host: "box".into(),
            port: 22,
        };
        let workspace = crate::terminal::PaneWorkspace {
            workspace: WorkspaceId::new(),
            target,
            spec,
            label: None,
            resize_echo: false,
            size_lease: false,
        };
        ForwardRoute::new(LocalPane::for_test(1), Some(workspace))
    }

    /// Pane 1 of the daemon here is another one, with forwards of its own.
    #[test]
    fn a_workspace_with_no_connection_is_not_taken_for_a_pane_here() {
        let session = FarSession::with(&[forward(1, 8080)]);
        let route = on_workspace(Err("no SSH connection".into()));
        assert_eq!(route.try_list(), None);
        let changes = [
            route.set_enabled(1, false),
            route.add(rule_of(&forward(0, 9000))),
            route.remove(1),
        ];
        for change in changes {
            assert_eq!(change.unwrap_err().to_string(), "no SSH connection");
        }
        assert!(route.ensure_loopback("localhost", 3000).is_err());
        assert_eq!(session.asked(), [""; 0]);
    }

    /// The daemon here can have another pane by its number.
    #[test]
    fn a_pane_whose_session_is_over_says_so() {
        let session = FarSession::with(&[forward(1, 8080)]);
        let route = ForwardRoute::new(LocalPane::gone(1), None);
        let old = forward(1, 8080);
        for wanted in [
            Wanted::Rule {
                rule: rule_of(&forward(0, 9000)),
                replaces: None,
                any_port: false,
            },
            Wanted::Rule {
                rule: rule_of(&forward(0, 9000)),
                replaces: Some(old.clone()),
                any_port: false,
            },
            Wanted::Gone(old),
        ] {
            let settled = settle(&route, &wanted);
            assert_eq!(settled.list, None);
            let why = settled.refusal.unwrap().text();
            assert_eq!(why, t(L10nKey::PaneSessionOver));
        }
        assert_eq!(session.asked(), [""; 0]);
    }

    /// A workspace's forwards are asked for elsewhere, and for no longer.
    #[test]
    fn a_workspace_waits_as_long_as_a_pane() {
        let session = FarSession::with(&[forward(1, 8080)]);
        let spec = r#"{"host":"box","port":22,"user":"me","auth_mode":"auto"}"#;
        let route = on_workspace(Ok(Box::new(serde_json::from_str(spec).unwrap())));
        assert_eq!(route.try_list(), Some(vec![forward(1, 8080)]));
        assert_eq!(route.set_enabled(1, false).unwrap().len(), 1);
        assert_eq!(route.add(rule_of(&forward(0, 9000))).unwrap().len(), 2);
        assert_eq!(route.remove(1).unwrap().len(), 1);

        session.set(|s| s.mute = true);
        let asks: [fn(&ForwardRoute) -> bool; 4] = [
            |route| route.try_list().is_some(),
            |route| route.set_enabled(2, false).is_ok(),
            |route| route.add(rule_of(&forward(0, 9001))).is_ok(),
            |route| route.remove(2).is_ok(),
        ];
        let begun = Instant::now();
        std::thread::scope(|all| {
            for ask in asks {
                let route = &route;
                all.spawn(move || assert!(!ask(route), "nobody has answered"));
            }
        });
        assert!(begun.elapsed() < TOO_LONG, "{:?}", begun.elapsed());
    }

    /// A forward that could not be removed is still where its port comes out:
    /// what the port's row says is what it opens. Not while it is on its way
    /// out.
    #[gpui::test]
    fn a_port_opens_where_its_row_says(cx: &mut TestAppContext) {
        let mut here = forward(1, 53000);
        here.target_host = "localhost".into();
        here.target_port = 3000;
        let session = FarSession::with(&[here]);
        session.set(|s| s.ports = vec![3000]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        let says = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            vcx.debug_bounds("panel-port-3000-is-53000").is_some()
        };
        let open = |app: &mut Tty7App, cx: &mut Context<Tty7App>| {
            app.open_pane_port(3000, "localhost", "box:3000".into(), cx)
        };
        until("the port is listed", &app, &mut vcx, |app| {
            let procs = app.right_panel.procs.as_ref();
            procs.is_some_and(|p| !p.ports.is_empty())
        });
        assert!(says(&mut vcx));

        session.set(|s| s.stops_before = Some("remove 1"));
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        a_while_later(&mut vcx);
        assert!(!says(&mut vcx), "it is on its way out");
        app.update(&mut vcx, |app, cx| open(app, cx));
        session.wait_until_asked("watched 3000", &mut vcx);
        assert_eq!(vcx.opened_url(), None);

        session.set(|s| {
            s.refuses = Some("remove 1");
            s.stops_before = None;
        });
        until("it is refused", &app, &mut vcx, nothing_is_out);
        assert_eq!(
            app.read_with(&vcx, |app, _| drawn(app)),
            [(53000, true, failed("not now"))]
        );
        assert!(says(&mut vcx));
        app.update(&mut vcx, |app, cx| open(app, cx));
        assert_eq!(vcx.opened_url().as_deref(), Some("http://127.0.0.1:53000"));
    }

    /// The port watch looks at the same port while it is being forwarded by
    /// hand, and has to leave it alone: the two would be after one port here.
    #[gpui::test]
    fn the_port_watch_stays_out_of_an_add(cx: &mut TestAppContext) {
        let session = FarSession::with(&[]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        session.set(|s| s.held = true);
        app.update_in(&mut vcx, |app, window, cx| {
            fill(app, "3000", window, cx);
            let host = app.loopback_panel.mf_target_host.clone();
            host.update(cx, |host, cx| host.set_value("localhost", window, cx));
            let port = app.loopback_panel.mf_target_port.clone();
            port.update(cx, |port, cx| port.set_value("3000", window, cx));
            app.add_managed_forward(1, cx);
        });
        session.wait_until_asked("add 3000", &mut vcx);
        session.set(|s| s.ports = vec![3000]);
        let lists = |s: &FarSession| s.asked().iter().filter(|a| *a == "list").count();
        let before = lists(&session);
        until("the watch has looked twice", &app, &mut vcx, |_| {
            lists(&session) >= before + 2
        });
        session.set(|s| s.held = false);
        until("it is up", &app, &mut vcx, nothing_is_out);
        let before = lists(&session);
        until("the watch has looked again", &app, &mut vcx, |_| {
            lists(&session) >= before + 2
        });
        assert!(!session.asked().contains(&"watched 3000".to_string()));
    }

    /// A window can let go of a pane and attach to it again, by going to another
    /// workspace and back. It is another pane that has the number after a
    /// restart of the daemon.
    #[gpui::test]
    fn the_port_watch_remembers_a_pane_by_its_daemon(cx: &mut TestAppContext) {
        let to_3000 = ManagedForward {
            target_host: "localhost".into(),
            target_port: 3000,
            ..forward(1, 53000)
        };
        let session = FarSession::with(&[to_3000]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        until("it is gone", &app, &mut vcx, nothing_is_out);
        session.set(|s| s.ports = vec![3000]);

        let lists = |s: &FarSession| s.asked().iter().filter(|a| *a == "list").count();
        let _attached = attach_again(&app, &mut vcx);
        let before = lists(&session);
        until("the watch has looked twice", &app, &mut vcx, |app| {
            app.right_panel.managed_fresh && lists(&session) >= before + 2
        });
        let watched = || session.asked().contains(&"watched 3000".to_string());
        assert!(!watched());

        session.set(|s| s.before += 1);
        let _started = attach_again(&app, &mut vcx);
        until("the port is forwarded", &app, &mut vcx, |_| watched());
    }

    /// The daemon could not say which it is while the forward was removed, and
    /// can by the time the port is looked at again.
    #[gpui::test]
    fn a_forward_stays_removed_once_the_daemon_has_a_name(cx: &mut TestAppContext) {
        let to_3000 = ManagedForward {
            target_host: "localhost".into(),
            target_port: 3000,
            ..forward(1, 53000)
        };
        let session = FarSession::with(&[to_3000]);
        session.set(|s| s.says_no_name = true);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        app.update(&mut vcx, |app, cx| app.remove_managed_forward(1, 1, cx));
        until("it is gone", &app, &mut vcx, nothing_is_out);
        let known_by = |app: &Tty7App, cx: &gpui::App| app.forward_route(1, cx).watched_key();
        let unnamed = app.read_with(&vcx, known_by);
        assert!(matches!(unnamed, WatchedKey::Unnamed(_)), "{unnamed:?}");

        session.set(|s| {
            s.says_no_name = false;
            s.ports = vec![3000];
        });
        let lists = |s: &FarSession| s.asked().iter().filter(|a| *a == "list").count();
        let watched = || session.asked().contains(&"watched 3000".to_string());
        let mut attached = Vec::new();
        for since in ["it has a name", "attached again", "another link"] {
            match since {
                "attached again" => attached.push(attach_again(&app, &mut vcx)),
                "another link" => {
                    session.set(|s| s.says_no_name = true);
                    let (link, mut theirs) = test_stream_pair();
                    let view = app.read_with(&vcx, |app, _| app.tabs[0].pane.terminals().remove(0));
                    view.update(&mut vcx, |view, cx| {
                        let (route, size) = (PaneRoute::Local, TermSize::new(80, 24));
                        view.adopt_relink(link, Vec::new(), &route, size, 8, 17, cx)
                            .unwrap();
                    });
                    connect(&mut theirs);
                    attached.push(theirs);
                }
                _ => {}
            }
            let before = lists(&session);
            until("the watch has looked twice", &app, &mut vcx, |app| {
                app.right_panel.managed_fresh && lists(&session) >= before + 2
            });
            let named = app.read_with(&vcx, known_by);
            assert!(matches!(named, WatchedKey::Pane(1, _)), "{named:?}");
            assert!(!watched(), "{since}");
        }

        session.set(|s| {
            s.says_no_name = false;
            s.before += 1;
        });
        attached.push(attach_again(&app, &mut vcx));
        until("the port is forwarded", &app, &mut vcx, |_| watched());
    }

    /// Return in the form is for the pane it is open for, as its button is,
    /// whichever it was open for before. It is there for a form that was opened
    /// to change a forward as well.
    #[gpui::test]
    fn return_in_the_form_is_for_the_pane_it_is_open_for(cx: &mut TestAppContext) {
        let _session = FarSession::with(&[]);
        for first_for_another in [true, false] {
            let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
            app.update_in(&mut vcx, |app, window, cx| {
                if first_for_another {
                    app.toggle_managed_forward_form(1, window, cx);
                }
                app.active = 1;
                let theirs = ManagedForward {
                    pane_id: 2,
                    ..forward(1, 8080)
                };
                app.edit_managed_forward(theirs, window, cx);
                let host = app.loopback_panel.mf_target_host.clone();
                host.update(cx, |host, cx| {
                    host.set_value("10.0.0.6", window, cx);
                    cx.emit(InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    });
                });
            });
            app.read_with(&vcx, |app, cx| {
                let [asked] = &app.loopback_panel.requests.list[..] else {
                    panic!(
                        "one request, not {}",
                        app.loopback_panel.requests.list.len()
                    );
                };
                let owner = app.forward_route(2, cx).owner_key();
                assert_eq!((asked.pane_id, asked.owner), (2, owner));
            });
        }
    }

    /// Two daemons, one after the other, number their forwards the same way.
    #[test]
    fn a_request_is_not_taken_for_one_about_another_panes_forward() {
        let [theirs, ours] = [1, 2].map(owner_of);
        let switched = Wanted::Enabled {
            forward: forward(1, 8080),
            on: false,
            profile: None,
        };
        let mut requests = ForwardRequests::default();
        let out = requests.send(theirs, 1, switched);
        assert!(requests.about(theirs, 1).is_some());
        assert!(requests.about(ours, 1).is_none(), "nothing holds it up");

        requests.send(ours, 1, Wanted::Gone(forward(1, 9090)));
        assert!(requests.any_out(ours) && requests.any_out(theirs));
        let answered = requests.land(out).expect("it is still waited for");
        assert_eq!(answered.owner, theirs);
    }

    /// The saved host opens the rule as it was last switched, so it is written
    /// there when it has been, and not when the session refused.
    #[gpui::test]
    fn a_switch_is_saved_once_it_is_made(cx: &mut TestAppContext) {
        use crate::core::config::Config;
        use crate::core::ssh_profile::{ForwardKind, HostPort, SshProfile};
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        let profile = SshProfile {
            forwards: vec![ForwardRule {
                kind: ForwardKind::Local,
                bind: HostPort::new("127.0.0.1", 8080),
                target: HostPort::new("10.0.0.5", 80),
                description: String::new(),
                enabled: true,
            }],
            ..Default::default()
        };
        let id = profile.id;
        app.update(&mut vcx, |app, cx| {
            app.update_config(cx, |cfg| cfg.ssh_profiles = vec![profile]);
        });
        let switch = |app: &mut Tty7App, on: bool, cx: &mut Context<Tty7App>| {
            let owner = app.forward_route(1, cx).owner_key();
            let forward = app.loopback_panel.forward(owner, 1).unwrap();
            let profile = Some(id);
            app.ask_for_forward(
                1,
                Wanted::Enabled {
                    forward,
                    on,
                    profile,
                },
                cx,
            );
        };
        let saved = |vcx: &mut VisualTestContext| {
            vcx.update(|_, cx| cx.global::<Config>().ssh_profiles[0].forwards[0].enabled)
        };
        session.set(|s| s.held = true);
        app.update(&mut vcx, |app, cx| switch(app, false, cx));
        until("it is given up", &app, &mut vcx, nothing_is_out);
        assert!(saved(&mut vcx), "it was not switched");

        session.set(|s| s.held = false);
        until("the late one is seen", &app, &mut vcx, |app| {
            drawn(app) == [(8080, false, None)]
        });
        app.update(&mut vcx, |app, cx| switch(app, true, cx));
        until("it is on", &app, &mut vcx, nothing_is_out);
        app.update(&mut vcx, |app, cx| switch(app, false, cx));
        until("it is off", &app, &mut vcx, nothing_is_out);
        assert!(!saved(&mut vcx));
    }

    /// A list that was asked for before a change was answered still has what
    /// that took away.
    #[gpui::test]
    fn an_older_list_does_not_bring_a_forward_back(cx: &mut TestAppContext) {
        let session = FarSession::with(&[forward(1, 8080)]);
        let (app, mut vcx, _streams) = panel_of(&session, cx);
        let asked_at = app.update(&mut vcx, |app, cx| {
            app.remove_managed_forward(1, 1, cx);
            app.loopback_panel.requests.landed()
        });
        until("it is gone", &app, &mut vcx, nothing_is_out);
        app.update(&mut vcx, |app, cx| {
            let owner = app.forward_route(1, cx).owner_key();
            assert!(!app.show_forward_list(owner, asked_at, vec![forward(1, 8080)], cx));
            assert!(drawn(app).is_empty());
            let now = app.loopback_panel.requests.landed();
            assert!(!app.show_forward_list(owner_of(2), now, vec![], cx));
            assert!(app.show_forward_list(owner, now, vec![forward(3, 1)], cx));
        });
    }

    /// The panes of a workspace share its forwards, whichever one asked.
    #[test]
    fn a_request_shows_in_every_pane_of_its_workspace() {
        let owner = ForwardOwnerKey::Workspace(crate::core::session::WorkspaceId::new());
        let mut requests = ForwardRequests::default();
        requests.send(owner, 1, Wanted::Gone(forward(1, 8080)));
        requests.list[0].progress = Progress::Waiting;
        let mut here = forward(1, 8080);
        here.pane_id = 2;
        for listed in [vec![here], vec![]] {
            let rows = requests.rows(owner, 2, &listed);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].forward.pane_id, 2);
            assert_eq!(rows[0].note, waiting(L10nKey::ForwardRemoving));
        }
        assert!(requests.rows(owner_of(2), 2, &[]).is_empty());
    }
}
