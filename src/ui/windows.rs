use gpui::{
    AnyWindowHandle, App, AppContext as _, BorrowAppContext as _, Bounds, Global, Styled as _,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowDecorations, WindowOptions, point, px,
    size,
};
use gpui_component::{Root, TitleBar};
use tty7_core::daemon::control::{ControlClient, ControlRequest, ReplyOk};

use crate::core::config::{Config, StartupMode};
use crate::core::session::{HostId, RemoteRef, WorkspaceId, WorkspaceStore};
use crate::core::window_state::{WindowGeometry as _, WindowState};
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t, t_fmt, t_plural};
use crate::ui::ssh_leave::Agreed;
use crate::ui::tree_sync::{TreeLink, tree_control_for};

const CASCADE_STEP: f32 = 28.0;

const DEFAULT_SIZE: (f32, f32) = (1440.0, 900.0);

/// The smallest window tty7 still holds its shape in.
///
/// Below this the chrome stops being chrome: the sidebar is at its 180px floor
/// with barely forty columns beside it, and the overlays the app drops on top —
/// the palette at 560 wide, the switcher wider still — have nowhere to land.
/// Every one of those could be made to shrink further, but a terminal this
/// small is not a window anyone is working in, and a floor is the honest fix.
const MIN_SIZE: (f32, f32) = (720.0, 520.0);

struct WindowEntry {
    workspace: WorkspaceId,
    handle: AnyWindowHandle,
    app: WeakEntity<Tty7App>,
}

#[derive(Default)]
pub struct WindowRegistry {
    windows: Vec<WindowEntry>,
}

impl Global for WindowRegistry {}

impl WindowRegistry {
    pub fn init(cx: &mut App) {
        cx.set_global(Self::default());
    }

    pub fn count(cx: &mut App) -> usize {
        Self::sweep(cx);
        cx.global::<Self>().windows.len()
    }

    pub fn open_windows(cx: &mut App) -> Vec<(WorkspaceId, WeakEntity<Tty7App>)> {
        Self::sweep(cx);
        cx.global::<Self>()
            .windows
            .iter()
            .map(|w| (w.workspace, w.app.clone()))
            .collect()
    }

    pub fn window_for(cx: &mut App, workspace: WorkspaceId) -> Option<AnyWindowHandle> {
        Self::sweep(cx);
        cx.global::<Self>()
            .windows
            .iter()
            .find(|w| w.workspace == workspace)
            .map(|w| w.handle)
    }

    pub fn most_recent(cx: &mut App) -> Option<WorkspaceId> {
        Self::sweep(cx);
        let active = WorkspaceStore::all(cx).active;
        let registry = cx.global::<Self>();
        active
            .filter(|id| registry.windows.iter().any(|w| w.workspace == *id))
            .or_else(|| registry.windows.first().map(|w| w.workspace))
    }

    pub fn most_recent_local(cx: &mut App) -> Option<WorkspaceId> {
        Self::sweep(cx);
        let views = WorkspaceStore::all(cx);
        let registry = cx.global::<Self>();
        let is_open_local = |id: WorkspaceId| {
            registry.windows.iter().any(|window| window.workspace == id)
                && views.get(id).is_some_and(|view| !view.is_remote())
        };
        views.active.filter(|id| is_open_local(*id)).or_else(|| {
            registry
                .windows
                .iter()
                .filter(|window| is_open_local(window.workspace))
                .max_by_key(|window| {
                    views
                        .get(window.workspace)
                        .map(|view| view.last_active)
                        .unwrap_or_default()
                })
                .map(|window| window.workspace)
        })
    }

    pub fn app_in(cx: &mut App, window: &Window) -> Option<gpui::Entity<Tty7App>> {
        Self::sweep(cx);
        let handle = window.window_handle();
        cx.global::<Self>()
            .windows
            .iter()
            .find(|w| w.handle == handle)
            .and_then(|w| w.app.upgrade())
    }

    pub fn app_for(cx: &mut App, workspace: WorkspaceId) -> Option<WeakEntity<Tty7App>> {
        Self::sweep(cx);
        cx.global::<Self>()
            .windows
            .iter()
            .find(|w| w.workspace == workspace)
            .map(|w| w.app.clone())
    }

    pub fn refresh_locale(cx: &mut App, except: Option<WorkspaceId>) {
        Self::sweep(cx);
        let windows: Vec<_> = cx
            .global::<Self>()
            .windows
            .iter()
            .filter(|entry| Some(entry.workspace) != except)
            .map(|entry| (entry.handle, entry.app.clone()))
            .collect();
        for (handle, app) in windows {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = app.update(cx, |app, cx| app.refresh_locale_state(window, cx));
                window.refresh();
            });
        }
    }

    /// Rebuilds every window's shell inventory from disk.
    ///
    /// `custom_shells` is read while that inventory is assembled, and it lives
    /// in `config.json` — which hot-reloads. The menu it feeds has to follow the
    /// file there, or the one surface the feature has appears not to work until
    /// the app is restarted, while every other key in the same save takes hold
    /// at once.
    pub fn refresh_shells(cx: &mut App) {
        Self::sweep(cx);
        let apps: Vec<_> = cx
            .global::<Self>()
            .windows
            .iter()
            .map(|entry| entry.app.clone())
            .collect();
        for app in apps {
            let _ = app.update(cx, |app, cx| app.refresh_shells(cx));
        }
    }

    pub(crate) fn register(
        cx: &mut App,
        workspace: WorkspaceId,
        handle: AnyWindowHandle,
        app: WeakEntity<Tty7App>,
    ) {
        cx.global_mut::<Self>().windows.push(WindowEntry {
            workspace,
            handle,
            app,
        });
    }

    pub fn unregister(cx: &mut App, workspace: WorkspaceId) {
        cx.global_mut::<Self>()
            .windows
            .retain(|w| w.workspace != workspace);
    }

    pub fn rebind(cx: &mut App, from: WorkspaceId, to: WorkspaceId) {
        if let Some(entry) = cx
            .global_mut::<Self>()
            .windows
            .iter_mut()
            .find(|w| w.workspace == from)
        {
            entry.workspace = to;
        }
    }

    fn sweep(cx: &mut App) {
        let dead: Vec<WorkspaceId> = cx
            .global::<Self>()
            .windows
            .iter()
            .filter(|w| w.app.upgrade().is_none())
            .map(|w| w.workspace)
            .collect();
        if dead.is_empty() {
            return;
        }
        cx.global_mut::<Self>()
            .windows
            .retain(|w| !dead.contains(&w.workspace));
    }
}

/// What a quit does about the server behind the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerAtQuit {
    /// Stop it, once the user has agreed to end what runs in the shells.
    Stop,
    /// Leave it as it is. Only files with unsaved edits are asked about, and
    /// SSH sessions that no window could show again.
    Leave,
    /// Leave it as it is too, and start the installer of the update that is
    /// ready before going.
    LeaveForUpdate,
}

/// Quit, after asking in a workspace window.
///
/// Deferred: a chord is dispatched inside its window's own update, and until
/// that is over the window cannot be asked in.
pub(crate) fn quit(cx: &mut App, server: ServerAtQuit) {
    cx.defer(move |cx| quit_in_any(cx, server));
}

/// Take a quit on in `workspace`'s window, or in another if that one is gone.
pub(crate) fn quit_through(cx: &mut App, workspace: WorkspaceId, server: ServerAtQuit) {
    quit_through_agreed(cx, workspace, server, Agreed::default());
}

/// The same, the SSH sessions in `agreed` having been asked about.
pub(crate) fn quit_through_agreed(
    cx: &mut App,
    workspace: WorkspaceId,
    server: ServerAtQuit,
    agreed: Agreed,
) {
    cx.defer(move |cx| {
        if !ask_in(cx, workspace, server, agreed) {
            // Closed by force, for one. What was agreed to there is not taken
            // along: another window asks from the start.
            quit_in_any(cx, server);
        }
    });
}

/// With no window on screen there is no file to lose, but one is opened to ask
/// about the server in. Retiring to the tray leaves every shell running, so
/// there can be a whole session behind an app without windows. "Anything still
/// running in your shells is terminated" is the one thing standing between a
/// quit and all of it, and a confirmation needs a window to appear in. Stopping
/// the server without one would take the shells with no way to say no.
fn quit_in_any(cx: &mut App, server: ServerAtQuit) {
    if ask_to_quit(cx, server) {
        return;
    }
    if server != ServerAtQuit::Stop {
        return finish(cx, server);
    }
    reopen(cx);
    if ask_to_quit(cx, server) {
        return;
    }
    // The window would not open, so nothing can be confirmed in it. Quit still
    // has to work: a tray whose only exit is inert strands the app.
    log::warn!("no window to confirm the quit in; leaving the server running");
    leave(cx);
}

/// Start the quit in a workspace window, the last used one first, and say
/// whether there was one. Its answers carry the quit out, so the caller has
/// nothing more to do. Not for calling from inside a window's update.
fn ask_to_quit(cx: &mut App, server: ServerAtQuit) -> bool {
    while let Some(workspace) = WindowRegistry::most_recent(cx) {
        if ask_in(cx, workspace, server, Agreed::default()) {
            return true;
        }
    }
    false
}

/// A window that cannot be asked in is dropped from the registry: kept, it
/// would be asked first by every later quit, and none would get past it.
fn ask_in(cx: &mut App, workspace: WorkspaceId, server: ServerAtQuit, agreed: Agreed) -> bool {
    let window = WindowRegistry::window_for(cx, workspace);
    let app = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade());
    if let (Some(window), Some(app)) = (window, app)
        && window
            .update(cx, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.ask_to_quit_agreed(server, agreed, window, cx)
                })
            })
            .is_ok()
    {
        return true;
    }
    log::warn!("the window of workspace {workspace} is gone; not asking about the quit there");
    WindowRegistry::unregister(cx, workspace);
    false
}

/// Carry out a quit that leaves the server, with nothing more to ask.
pub(crate) fn finish(cx: &mut App, server: ServerAtQuit) {
    if server == ServerAtQuit::LeaveForUpdate {
        return crate::core::update::install_ready_and_leave(cx);
    }
    leave(cx);
}

/// End the app now. Everything there was to ask has been asked.
pub(crate) fn leave(cx: &mut App) {
    #[cfg(test)]
    {
        cx.default_global::<LeftForTest>().0 = true;
    }
    cx.quit();
}

/// Whether the app went as far as quitting: gpui's test platform does nothing
/// when told to, and does not say that it was.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct LeftForTest(pub(crate) bool);

#[cfg(test)]
impl Global for LeftForTest {}

pub fn open(cx: &mut App, workspace: Option<WorkspaceId>) {
    note_opened_on_purpose(cx, workspace);
    open_at(cx, workspace, None);
}

/// Everything that reaches [`open`] or [`open_at_tab`] is somebody asking for
/// that workspace — the switcher, a menu, `tty7 open` — so a window that starts
/// showing it takes it over from any other client driving it. Session restore
/// and relaunch go through [`open_at`] directly and do not: they only claim a
/// workspace nobody else holds. A window already on the workspace is merely
/// brought forward, which takes nothing.
fn note_opened_on_purpose(cx: &mut App, workspace: Option<WorkspaceId>) {
    if let Some(id) = workspace
        && WindowRegistry::window_for(cx, id).is_none()
    {
        crate::ui::local_link::LocalLink::open_explicitly(cx, id);
    }
}

/// Reveals `workspace` and activates one of its tabs. The window may already be
/// open, may belong to this process but be behind, or may not exist yet — the
/// caller does not care which. The tab is named by id rather than position
/// because the caller read it out of the machine tree, not out of that window.
pub fn open_at_tab(cx: &mut App, workspace: WorkspaceId, tab: tty7_core::core::machine::TabId) {
    note_opened_on_purpose(cx, Some(workspace));
    open_at(cx, Some(workspace), None);
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = WindowRegistry::app_for(cx, workspace) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        window.activate_window();
        let _ = app.update(cx, |this, cx| {
            // A window opened just now may still be hydrating its tabs, so the
            // request parks until the tab arrives rather than probing once.
            this.activate_tree_tab(tab, window, cx);
        });
    });
}

pub fn open_at(
    cx: &mut App,
    workspace: Option<WorkspaceId>,
    initial_cwd: Option<std::path::PathBuf>,
) {
    if let Some(id) = workspace
        && let Some(handle) = WindowRegistry::window_for(cx, id)
    {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        return;
    }

    let options = window_options(cx, workspace);
    let mut created: Option<gpui::Entity<Tty7App>> = None;
    let opened = cx.open_window(options, |window, cx| {
        let app = cx.new(|cx| match initial_cwd.clone() {
            Some(cwd) => Tty7App::for_workspace_at(workspace, Some(cwd), window, cx),
            None => Tty7App::for_workspace(workspace, window, cx),
        });
        created = Some(app.clone());
        cx.new(|cx| Root::new(app, window, cx).bg(gpui::transparent_black()))
    });

    let handle = match opened {
        Ok(handle) => handle,
        Err(e) => {
            log::error!("failed to open window: {e}");
            return;
        }
    };
    let Some(app) = created else {
        log::error!("opened a window but its Tty7App was never built; not registering");
        return;
    };

    let id = app.read(cx).workspace;
    WindowRegistry::register(cx, id, handle.into(), app.downgrade());
    refresh_menu(cx);
}

/// A named workspace is the one that gets the window: the CLI made it, knows
/// its id, and no other window would do. Everything else is `tty7 [PATH]`,
/// where the CLI has no opinion and this process picks.
pub fn open_named_workspace_from_cli(cx: &mut App, workspace: WorkspaceId) {
    cx.activate(true);
    open(cx, Some(workspace));
    if let Some(handle) = WindowRegistry::window_for(cx, workspace) {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
    }
}

pub fn open_from_cli(cx: &mut App, path: Option<std::path::PathBuf>) {
    // Only the GUI process knows which of its windows was focused most recently.
    // The daemon deliberately routes to a process, then leaves window selection
    // to this registry.
    let workspace = if path.is_some() {
        WindowRegistry::most_recent_local(cx)
    } else {
        WindowRegistry::most_recent(cx)
    };
    let Some(workspace) = workspace else {
        open_missing_cli_window_with(cx, path, open_at);
        return;
    };
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade()) else {
        return;
    };

    cx.activate(true);
    let _ = handle.update(cx, move |_, window, cx| {
        if let Some(path) = path {
            app.update(cx, |app, cx| app.new_tab_at(path, window, cx));
        }
        window.activate_window();
    });
}

/// Runs a local command in a new tab of the most recently active local
/// workspace, restoring or creating one if every open window is remote or
/// absent. Takes the same route as [`open_from_cli`], for the same reason: a
/// window whose layout is still being pulled has to be opened into by the
/// pull, not underneath it.
pub fn run_local_command(cx: &mut App, cwd: std::path::PathBuf, command: String) {
    let Some(workspace) = WindowRegistry::most_recent_local(cx) else {
        open_missing_cli_window_with(cx, Some(cwd), |cx, restore, cwd| {
            let Some(cwd) = cwd else { return };
            open_at(cx, restore, Some(cwd.clone()));
            let Some(workspace) = WindowRegistry::most_recent_local(cx) else {
                return;
            };
            // A window that is pulling its layout parked the folder itself, in
            // `for_workspace_at`; the command has to travel with it. One that
            // is not opened its first terminal in `cwd` already, so the command
            // goes straight there rather than into a second tab.
            if crate::ui::tree_sync::park_command_while_pulling(cx, workspace, &cwd, &command) {
                activate(cx, workspace);
            } else {
                run_command_in_active_terminal(cx, workspace, command);
            }
        });
        return;
    };
    if crate::ui::tree_sync::park_command_while_pulling(cx, workspace, &cwd, &command) {
        activate(cx, workspace);
        return;
    }
    run_local_command_in(cx, workspace, cwd, command);
}

fn activate(cx: &mut App, workspace: WorkspaceId) {
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    cx.activate(true);
    let _ = handle.update(cx, |_, window, _| window.activate_window());
}

fn run_command_in_active_terminal(cx: &mut App, workspace: WorkspaceId, command: String) {
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade()) else {
        return;
    };
    cx.activate(true);
    let _ = handle.update(cx, move |_, window, cx| {
        app.update(cx, |app, cx| {
            app.run_in_active_terminal(&command, window, cx)
        });
        window.activate_window();
    });
}

fn run_local_command_in(
    cx: &mut App,
    workspace: WorkspaceId,
    cwd: std::path::PathBuf,
    command: String,
) {
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade()) else {
        return;
    };
    cx.activate(true);
    let _ = handle.update(cx, move |_, window, cx| {
        app.update(cx, |app, cx| app.new_tab_running(cwd, command, window, cx));
        window.activate_window();
    });
}

/// Opens an `ssh://` link in the most recently active window, restoring or
/// creating one if none is up. Goes through the same restore as every other
/// windowless entry point, so a tray-resident tty7 comes back to the workspace
/// it retired with instead of claiming a fresh one.
pub fn quick_connect_from_url(cx: &mut App, ssh: tty7_core::core::ssh_profile::QuickConnect) {
    // An SSH link opens a tab, which any window can hold.
    let workspace = WindowRegistry::most_recent_local(cx)
        .or_else(|| WindowRegistry::most_recent(cx))
        .or_else(|| {
            open_missing_cli_window_with(cx, None, open_at);
            WindowRegistry::most_recent(cx)
        });
    let Some(workspace) = workspace else {
        return;
    };
    // A window still pulling its layout would take this tab as the whole
    // workspace and push it back over what it is about to restore.
    if crate::ui::tree_sync::park_ssh_while_pulling(cx, workspace, &ssh) {
        activate(cx, workspace);
        return;
    }
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade()) else {
        return;
    };
    cx.activate(true);
    let _ = handle.update(cx, move |_, window, cx| {
        app.update(cx, |app, cx| app.quick_connect(ssh, window, cx));
        window.activate_window();
    });
}

/// What a launch reopens: the workspace, and how many other open windows the
/// restore left detached. Their panes are still running — the count exists so
/// the launch can say so instead of letting them be forgotten (#597).
pub type RestoreTarget = (WorkspaceId, usize);

/// The workspace a launch reopens, if any.
///
/// A launch that carries a directory restores the last layout exactly like a
/// pathless one does, and the directory becomes another tab in it. The two used
/// to disagree: "Open in tty7" from Explorer, or `tty7 <PATH>`, skipped the
/// restore outright whenever no window was already up, so a folder opened that
/// way came back as one blank terminal with the previous tabs nowhere — still
/// live on the machine, but reachable only through the switcher.
///
/// What a path does change is that it will not follow the layout onto a remote
/// machine. The requested directory is a path on this computer and a remote
/// workspace has no business spawning it, so that case starts a fresh local
/// workspace — which is what every path-carrying launch used to do.
pub fn restore_target(cx: &mut App, path: Option<&std::path::Path>) -> Option<RestoreTarget> {
    if path.is_some() {
        let views = WorkspaceStore::all(cx);
        let candidate = views.workspace_to_restore()?;
        if views.get(candidate).is_some_and(|view| view.is_remote()) {
            return None;
        }
    }
    WorkspaceStore::restore_one(cx)
}

/// Tell the user about the workspaces a launch restored away. A desktop toast
/// would work, but the window is right there — and the notification names the
/// place the workspaces can be got back from.
pub fn announce_detached_at_launch(cx: &mut App, restored: Option<RestoreTarget>) {
    let Some((workspace, detached)) = restored else {
        return;
    };
    if detached == 0 {
        return;
    }
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        gpui_component::WindowExt::push_notification(
            window,
            t_plural(L10nKey::LaunchWorkspacesLeftRunning, detached, &[]),
            cx,
        );
    });
}

/// Opens the window a launch starts with.
///
/// `restore_session` is about this window and nothing else. Off, the window
/// gets a workspace of its own, and the earlier ones stay in the switcher with
/// whatever runs in them. Coming back to an app that is still running
/// ([`reopen`], or `tty7 <PATH>` with no window up) restores whatever the
/// setting says: that is not a launch.
pub fn open_at_launch(cx: &mut App, path: Option<std::path::PathBuf>) {
    open_at_launch_with(cx, path, open_at);
}

fn open_at_launch_with(
    cx: &mut App,
    path: Option<std::path::PathBuf>,
    open: impl FnOnce(&mut App, Option<WorkspaceId>, Option<std::path::PathBuf>),
) {
    if cx.global::<Config>().restore_session {
        return open_missing_cli_window_with(cx, path, open);
    }
    WorkspaceStore::restore_none(cx);
    open(cx, None, path);
}

/// Opens a window after CLI routing reaches a GUI process with no live windows.
///
/// Both shapes of request follow the same restoration policy as a launch with
/// `restore_session` on; see [`restore_target`] for the one way a path narrows
/// it.
fn open_missing_cli_window_with(
    cx: &mut App,
    path: Option<std::path::PathBuf>,
    open: impl FnOnce(&mut App, Option<WorkspaceId>, Option<std::path::PathBuf>),
) {
    let restore = restore_target(cx, path.as_deref());
    open(cx, restore.map(|(id, _)| id), path);
    announce_detached_at_launch(cx, restore);
}

/// Brings the UI back when macOS relaunches a tty7 that is already running.
///
/// AppKit only asks when it found no visible window, and that is a state
/// tty7 lives in on purpose: closing the last window with the tray icon on
/// retires to the tray, process alive and Dock icon up. A window that is
/// still there is activated rather than doubled — `activate_window` is
/// `makeKeyAndOrderFront:`, which is what orders a window AppKit left behind
/// back to the front. None at all gets the last layout back the way a
/// pathless launch and the tray's windowless path do, so the workspace that
/// retired is the one that returns and not a blank one beside it.
pub fn reopen(cx: &mut App) {
    reopen_with(cx, open_at);
}

fn reopen_with(
    cx: &mut App,
    open: impl FnOnce(&mut App, Option<WorkspaceId>, Option<std::path::PathBuf>),
) {
    match WindowRegistry::most_recent(cx) {
        Some(workspace) => activate(cx, workspace),
        None => open_missing_cli_window_with(cx, None, open),
    }
}

pub fn refresh_menu(cx: &mut App) {
    crate::ui::theme::set_menus(cx);
}

pub const MENU_SLOTS: usize = 9;

/// The workspaces behind `SelectWorkspace1`…`9` and the Workspaces menu, in
/// slot order, each with whether a window has it open. A stable order —
/// [`WindowViews::numbered`](crate::core::session::WindowViews::numbered) —
/// not the most recently used one: slot 3 is the same workspace however
/// often the others are switched to (#760).
pub fn menu_order(cx: &App) -> Vec<(WorkspaceId, bool)> {
    WorkspaceStore::all(cx)
        .numbered()
        .take(MENU_SLOTS)
        .map(|w| (w.id, w.open))
        .collect()
}

pub struct PaneCountQuery {
    route: crate::terminal::PaneRoute,
    claimed: Vec<u64>,
}

pub fn pane_count_query(cx: &App, workspace: WorkspaceId) -> Option<PaneCountQuery> {
    let ws = WorkspaceStore::all(cx).get(workspace)?;
    Some(PaneCountQuery {
        route: crate::ui::remote_workspace::pane_route_for(cx, workspace),
        claimed: crate::ui::machine_mirror::pane_ids(cx, ws)?,
    })
}

/// What a stop or a delete can tell about the shells it would end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveShells {
    /// The list says this many of the workspace's shells are running.
    Counted(usize),
    /// The workspace's machine is not connected.
    Unreachable,
    /// The machine is there, and what runs in the workspace could not be told.
    Unlisted,
}

pub fn live_pane_count(q: &PaneCountQuery) -> LiveShells {
    let PaneCountQuery { route, claimed } = q;
    if claimed.is_empty() {
        return LiveShells::Counted(0);
    }
    count_live(
        claimed,
        crate::terminal::RemoteTerminal::try_list_panes_on(route),
        matches!(route, crate::terminal::PaneRoute::Local),
        crate::terminal::RemoteTerminal::local_daemon_answers,
    )
}

/// How many of `claimed` the list says are running. Without a list there is
/// no count, except on this machine when no server answers at all, which is
/// read as none of them running. That reading is wrong while a server hands
/// over to a new build (it holds the panes before it listens again) or takes
/// longer than a second to answer. A server that answers but could not list
/// (an older one holding a broken pane, say) still runs the shells it holds, and still
/// ends them when asked, so stopping them is confirmed, saying why there is no
/// count.
fn count_live(
    claimed: &[u64],
    listed: anyhow::Result<Vec<crate::daemon::protocol::PaneInfo>>,
    local: bool,
    daemon_answers: impl FnOnce() -> bool,
) -> LiveShells {
    match listed {
        Ok(panes) => {
            let alive: std::collections::HashSet<u64> = panes
                .into_iter()
                .filter(|p| p.alive)
                .map(|p| p.pane_id)
                .collect();
            LiveShells::Counted(claimed.iter().filter(|id| alive.contains(id)).count())
        }
        Err(_) if local && !daemon_answers() => LiveShells::Counted(0),
        Err(_) => LiveShells::Unlisted,
    }
}

pub fn confirm_and_stop(cx: &mut App, window: &mut Window, workspace: WorkspaceId) {
    confirm_destructive(cx, window, workspace, "Stop", stop_as_confirmed);
}

pub fn confirm_and_delete(cx: &mut App, window: &mut Window, workspace: WorkspaceId) {
    confirm_destructive(cx, window, workspace, "Delete", delete_as_confirmed);
}

fn destructive_detail(live: LiveShells, verb: &str) -> String {
    match (live, verb) {
        (LiveShells::Unreachable, "Delete") => t(L10nKey::WindowDeleteUnreachable).to_string(),
        (LiveShells::Unreachable, _) => t(L10nKey::WindowStopUnreachable).to_string(),
        (LiveShells::Unlisted, "Delete") => t(L10nKey::WindowDeleteUnlisted).to_string(),
        (LiveShells::Unlisted, _) => t(L10nKey::WindowStopUnlisted).to_string(),
        (LiveShells::Counted(0), _) => t_plural(L10nKey::WindowStopShells, 0, &[]),
        (LiveShells::Counted(n), "Delete") => t_plural(L10nKey::WindowDeleteShells, n, &[]),
        (LiveShells::Counted(n), _) => t_plural(L10nKey::WindowStopShells, n, &[]),
    }
}

fn confirm_destructive(
    cx: &mut App,
    window: &mut Window,
    workspace: WorkspaceId,
    verb: &'static str,
    act: fn(&mut App, WorkspaceId),
) {
    let name = crate::ui::machine_mirror::display_name_for(cx, workspace)
        .unwrap_or_else(|| t(L10nKey::WindowThisWorkspace).to_string());
    let count: Box<dyn FnOnce() -> anyhow::Result<LiveShells> + Send> =
        match WorkspaceStore::remote_ref(cx, workspace) {
            Some(remote) => {
                let there = There::reach(cx, workspace, &remote);
                Box::new(move || there.map_or(Ok(LiveShells::Unreachable), |t| t.live_shells()))
            }
            None => {
                let query = pane_count_query(cx, workspace);
                Box::new(move || Ok(query.map_or(LiveShells::Unlisted, |q| live_pane_count(&q))))
            }
        };
    let handle = window.window_handle();

    cx.spawn(async move |cx| {
        let live = match cx.background_spawn(async move { count() }).await {
            Ok(live) => live,
            Err(e) => {
                cx.update(|cx| report_failure(cx, Some(handle), verb, &name, &e));
                return;
            }
        };

        if live == LiveShells::Counted(0) && verb == "Stop" {
            cx.update(|cx| end_workspace(cx, workspace, act));
            return;
        }

        let detail = destructive_detail(live, verb);
        let act = match (live, verb) {
            (LiveShells::Unreachable, "Delete") => delete_here,
            (LiveShells::Unreachable, _) => {
                cx.update(|cx| report_not_ended(cx, Some(handle), verb, &name, &detail));
                return;
            }
            _ => act,
        };
        let (detail, agreed) =
            cx.update(|cx| crate::ui::ssh_leave::noted_for(cx, workspace, detail));
        let verb_key = if verb == "Delete" {
            L10nKey::WindowDelete
        } else {
            L10nKey::WindowStop
        };
        let verb_label = t(verb_key);
        let title = t_fmt(
            L10nKey::WindowConfirmTitle,
            &[("verb", verb_label), ("name", &name)],
        );
        let Ok(answer) = handle.update(cx, |_, window, cx| {
            window.prompt(
                gpui::PromptLevel::Warning,
                &title,
                Some(&detail),
                &crate::ui::confirm_answers(verb_label, t(L10nKey::Cancel)),
                cx,
            )
        }) else {
            return;
        };

        if let Ok(0) = answer.await {
            cx.update(|cx| end_workspace_agreed(cx, workspace, act, agreed));
        }
    })
    .detach();
}

/// Stop or delete `workspace` with `end`, once the unsaved files its window
/// would take along have been asked about.
///
/// The last question before it, so that no file is discarded for an end that is
/// then called off over the shells. A file edited since brings the question
/// back, and what was discarded by then stays discarded. Deferred: the answer
/// comes inside the update of the very window that is to close.
pub(crate) fn end_workspace(cx: &mut App, workspace: WorkspaceId, end: fn(&mut App, WorkspaceId)) {
    end_workspace_agreed(cx, workspace, end, Agreed::default());
}

/// The same, the SSH sessions in `agreed` having been asked about. Those are
/// ended here: they are not the workspace's, so `end` knows nothing of them.
pub(crate) fn end_workspace_agreed(
    cx: &mut App,
    workspace: WorkspaceId,
    end: fn(&mut App, WorkspaceId),
    agreed: Agreed,
) {
    cx.defer(move |cx| {
        let waiting = agreed.clone();
        if !crate::ui::ssh_leave::waits_for_an_ending(cx, move |cx| {
            end_workspace_agreed(cx, workspace, end, waiting)
        }) && !ask_about_files_in(cx, workspace, end, &agreed)
            && !crate::ui::ssh_leave::ends_first_in(cx, workspace, end, agreed)
        {
            end(cx, workspace);
        }
    });
}

/// Ask about the unsaved files in the window that ending `workspace` closes,
/// and say whether there were any: the answer then carries the end out. The
/// only window is not closed but goes on with a fresh workspace, and keeps its
/// files (see [`close_window_for`]).
fn ask_about_files_in(
    cx: &mut App,
    workspace: WorkspaceId,
    end: fn(&mut App, WorkspaceId),
    agreed: &Agreed,
) -> bool {
    if WindowRegistry::count(cx) <= 1 {
        return false;
    }
    let window = WindowRegistry::window_for(cx, workspace);
    let app = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade());
    let (Some(window), Some(app)) = (window, app) else {
        return false;
    };
    window
        .update(cx, |_, window, cx| {
            app.update(cx, |app, cx| {
                let unsaved = app.editor_unsaved();
                if unsaved.is_empty() {
                    return false;
                }
                cx.activate(true);
                window.activate_window();
                let then = app.and_ending_ssh(
                    crate::ui::ssh_leave::Leaves::ThisWindow,
                    agreed.clone(),
                    crate::ui::code_editor::AfterUnsaved::EndWorkspace(workspace, end),
                    cx,
                );
                // As for a quit: a question that is up there goes first, and
                // one raised over it would answer it with nothing.
                crate::ui::prompt::is_open_in(window, cx)
                    || app.editor_guard_unsaved(unsaved, then, window, cx)
            })
        })
        .unwrap_or(false)
}

/// A workspace on a machine that is connected.
struct There {
    client: std::sync::Arc<ControlClient>,
    workspace: WorkspaceId,
    route: crate::terminal::PaneRoute,
}

impl There {
    /// None without a connection. Its shells are not looked for then: that
    /// would dial the machine, which the user may just have disconnected from.
    fn reach(cx: &mut App, workspace: WorkspaceId, remote: &RemoteRef) -> Option<Self> {
        match tree_control_for(cx, remote.host_id()) {
            TreeLink::Ready(client) => Some(Self {
                client,
                workspace: remote.workspace,
                route: crate::ui::remote_workspace::pane_route_for(cx, workspace),
            }),
            TreeLink::Unserved | TreeLink::Down => None,
        }
    }

    /// Asked of the machine: what is known of it here can be old, and is
    /// nothing for one no window has been on since it was connected.
    fn shells(&self) -> anyhow::Result<Vec<u64>> {
        let workspace = self.workspace;
        match self
            .client
            .call(ControlRequest::WorkspaceTree { workspace })
        {
            Ok(ReplyOk::WorkspaceTree(tree)) => {
                Ok(tree.tabs.iter().flat_map(|t| t.root.pane_ids()).collect())
            }
            Ok(other) => anyhow::bail!("WorkspaceTree answered {other:?}"),
            // Another client has deleted it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn live_shells(self) -> anyhow::Result<LiveShells> {
        let claimed = self.shells()?;
        Ok(live_pane_count(&PaneCountQuery {
            route: self.route,
            claimed,
        }))
    }

    /// Ends the shells and then, for a delete, removes the workspace: without
    /// it nothing would lead to a shell that could not be ended. Gives up at the
    /// first of those, since the machine is likely gone and the rest would wait
    /// for it as long again.
    fn end(&self, delete: bool) -> anyhow::Result<()> {
        let shells = self.shells()?;
        for pane in &shells {
            self.end_shell(*pane)?;
        }
        if !delete {
            return Ok(());
        }
        let removed = match self.client.call(self.removal()) {
            Ok(ReplyOk::Panes(panes)) => panes,
            Ok(other) => anyhow::bail!("WorkspaceRemove answered {other:?}"),
            // Another client was faster.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        // Opened by another client since they were looked up, or of a tab closed
        // lately and stopped with it. Nothing leads to them any more, so each is
        // tried.
        let since = removed.into_iter().filter(|pane| !shells.contains(pane));
        since.fold(Ok(()), |ended, pane| ended.and(self.end_shell(pane)))
    }

    fn end_shell(&self, pane: u64) -> anyhow::Result<()> {
        crate::terminal::RemoteTerminal::try_kill_pane_on(&self.route, pane)
    }

    fn removal(&self) -> ControlRequest {
        ControlRequest::WorkspaceRemove {
            workspace: self.workspace,
        }
    }
}

fn stop_as_confirmed(cx: &mut App, workspace: WorkspaceId) {
    match WorkspaceStore::remote_ref(cx, workspace) {
        Some(remote) => end_on_machine(cx, workspace, remote, "Stop"),
        None => stop_workspace(cx, workspace),
    }
}

fn delete_as_confirmed(cx: &mut App, workspace: WorkspaceId) {
    match WorkspaceStore::remote_ref(cx, workspace) {
        Some(remote) => end_on_machine(cx, workspace, remote, "Delete"),
        None => delete_workspace(cx, workspace),
    }
}

/// Stops or deletes a workspace of another machine. That can fail there, which
/// the user is told, and the workspace stays on the list then: it may be all
/// that leads to a shell that still runs.
fn end_on_machine(cx: &mut App, workspace: WorkspaceId, remote: RemoteRef, verb: &'static str) {
    let host = remote.host_id();
    let name = crate::ui::machine_mirror::display_name_for(cx, workspace)
        .unwrap_or_else(|| t(L10nKey::WindowThisWorkspace).to_string());
    // The answer took its time, and the machine may be gone since.
    let Some(there) = There::reach(cx, workspace, &remote) else {
        return report_not_ended(cx, None, verb, &name, t(L10nKey::WindowStopUnreachable));
    };
    stop_workspace_keeping(cx, workspace, Vec::new());
    let delete = verb == "Delete";
    let removal = there.removal();
    cx.spawn(async move |cx| {
        let ended = cx.background_spawn(async move { there.end(delete) }).await;
        cx.update(|cx| match ended {
            Ok(()) if delete => {
                crate::ui::machine_mirror::MachineMirrors::note_workspace_op(cx, host, &removal);
                delete_here(cx, workspace);
            }
            Ok(()) => {}
            Err(e) => report_failure(cx, None, verb, &name, &e),
        });
    })
    .detach();
}

/// Takes a workspace off the list here, and leaves its machine as it is.
pub(crate) fn delete_here(cx: &mut App, workspace: WorkspaceId) {
    let remote = WorkspaceStore::remote_ref(cx, workspace);
    close_window_for(cx, workspace);
    forget_workspace(cx, workspace);
    if let Some(remote) = remote {
        scrub_host_snapshots(cx, &remote);
    }
}

fn report_failure(
    cx: &mut App,
    window: Option<AnyWindowHandle>,
    verb: &str,
    name: &str,
    error: &anyhow::Error,
) {
    log::warn!("could not {verb} workspace {name:?} on its machine: {error:#}");
    let why = t_fmt(L10nKey::WindowEndFailed, &[("error", &error.to_string())]);
    report_not_ended(cx, window, verb, name, &why);
}

fn report_not_ended(
    cx: &mut App,
    window: Option<AnyWindowHandle>,
    verb: &str,
    name: &str,
    why: &str,
) {
    let key = match verb {
        "Delete" => L10nKey::WindowDeleteFailed,
        _ => L10nKey::WindowStopFailed,
    };
    let said = t_fmt(key, &[("name", name), ("error", why)]);
    crate::ui::lsp::tell(window, crate::ui::host_ops::failure(said, &why), cx);
}

pub fn stop_workspace(cx: &mut App, workspace: WorkspaceId) {
    let doomed = doomed_pane_ids(cx, workspace);
    stop_workspace_keeping(cx, workspace, doomed);
}

fn doomed_pane_ids(cx: &App, workspace: WorkspaceId) -> Vec<u64> {
    WorkspaceStore::all(cx)
        .get(workspace)
        .and_then(|ws| crate::ui::machine_mirror::pane_ids(cx, ws))
        .unwrap_or_default()
}

fn stop_workspace_keeping(cx: &mut App, workspace: WorkspaceId, ids: Vec<u64>) {
    let route = crate::ui::remote_workspace::pane_route_for(cx, workspace);
    let host = WorkspaceStore::all(cx)
        .get(workspace)
        .map(|w| w.host_id())
        .unwrap_or(crate::ui::host_ops::HostId::LOCAL);
    if !ids.is_empty() {
        let route = route.clone();
        cx.background_executor()
            .spawn(async move {
                for pane_id in ids {
                    crate::terminal::RemoteTerminal::kill_pane_on(&route, pane_id);
                }
            })
            .detach();
    }
    if cx
        .try_global::<crate::terminal::pane_liveness::PaneLivenessCache>()
        .is_some()
    {
        cx.update_global::<crate::terminal::pane_liveness::PaneLivenessCache, _>(|cache, _| {
            cache.invalidate(host)
        });
    }
    if let Some(app) = WindowRegistry::app_for(cx, workspace)
        && let Some(app) = app.upgrade()
    {
        let app = app.read(cx);
        app.teardown_workspace_forwards(cx);
        app.end_panes_on_arrival(cx);
    }
    close_window_for(cx, workspace);
    WorkspaceStore::close_window(cx, workspace);
    refresh_menu(cx);
}

pub fn delete_workspace(cx: &mut App, workspace: WorkspaceId) {
    let doomed = delete_from_tree(cx, workspace);
    stop_workspace_keeping(cx, workspace, doomed);
    WorkspaceStore::remove(cx, workspace);
    release_unused_hosts(cx);
    refresh_menu(cx);
}

/// Drops a deleted workspace's row from every window's machine-listing
/// snapshot. The snapshot is captured at connect time and merged into the
/// switcher every frame, deduped against the store — so with the store entry
/// just removed, nothing holds that row back any more and the workspace the
/// user deleted pops straight back into the panel as an adoptable machine row
/// until the next reconnect replaces the snapshot. `forget_workspace` must
/// *not* do this: forgetting keeps the machine's session, and re-discovering
/// it from the listing is that flow's whole point (#485).
fn scrub_host_snapshots(cx: &mut App, remote: &crate::core::session::RemoteRef) {
    let host = remote.host_id();
    let machine_ws = remote.workspace;
    in_every_window(cx, |app| {
        if let Some(snapshot) = app.host_snapshots.get_mut(&host) {
            snapshot.rows.retain(|row| row.id != machine_ws);
        }
    });
}

/// Drops what `host` said it has from every window, for a machine that there is
/// no route to any more. The next connect to it brings a new listing.
pub(crate) fn forget_listing(cx: &mut App, host: HostId) {
    in_every_window(cx, |app| drop(app.host_snapshots.remove(&host)));
}

fn in_every_window(cx: &mut App, change: impl Fn(&mut Tty7App)) {
    for (_, app) in WindowRegistry::open_windows(cx) {
        let Some(app) = app.upgrade() else {
            continue;
        };
        app.update(cx, |app, cx| {
            change(app);
            cx.notify();
        });
    }
}

/// Drop a workspace's local bookmark without telling its machine anything.
/// A delete sends `WorkspaceRemove`, and ends the remote panes when it can
/// reach them. Forgetting only stops tracking the entry here; the remote daemon
/// keeps the session, and the switcher re-discovers it from the machine's
/// own workspace list if a route to it ever exists again (#485).
pub fn forget_workspace(cx: &mut App, workspace: WorkspaceId) {
    crate::ui::tree_sync::forget(cx, workspace);
    WorkspaceStore::remove(cx, workspace);
    release_unused_hosts(cx);
    refresh_menu(cx);
}

/// [`forget_workspace`] for each of `entries` but those whose window is still
/// on screen, and whether that was all of them. [`cascade_for_profile`] says
/// what would become of such a window.
pub fn forget_unshown(cx: &mut App, entries: &[WorkspaceId]) -> bool {
    let (shown, unshown): (Vec<_>, Vec<_>) = entries
        .iter()
        .partition(|ws| WindowRegistry::app_for(cx, **ws).is_some());
    for ws in unshown {
        forget_workspace(cx, ws);
    }
    shown.is_empty()
}

/// The local entries routing through a profile, minus the ones a profile
/// deletion must not touch (#485): an entry with a live or in-flight link
/// keeps its bookmark — the link holds an authenticated connection rather
/// than a profile reference, and forgetting the entry would release the
/// link under any window still attached to the machine. An entry whose
/// window is still on screen keeps it too: `forget_workspace` drops the
/// store entry without closing the window, and a window whose workspace
/// the store has forgotten reads as local — its next tab would open a
/// local shell on what the user still sees as a remote box. Whatever
/// survives the deletion falls into the parked state instead, which is
/// where the entry can be dismissed deliberately, once no window shows it.
pub fn cascade_for_profile(cx: &mut App, profile: uuid::Uuid) -> Vec<WorkspaceId> {
    WorkspaceStore::all(cx)
        .workspaces_via_profile(profile)
        .into_iter()
        .filter(|ws| {
            let host = WorkspaceStore::host_of(cx, *ws);
            !crate::ui::remote_workspace::link_alive_or_connecting(cx, host)
                && WindowRegistry::app_for(cx, *ws).is_none()
        })
        .collect()
}

fn delete_from_tree(cx: &mut App, workspace: WorkspaceId) -> Vec<u64> {
    let doomed = doomed_pane_ids(cx, workspace);
    crate::ui::tree_sync::fire_workspace_op(cx, workspace, |ws| {
        tty7_core::daemon::control::ControlRequest::WorkspaceRemove { workspace: ws }
    });
    crate::ui::tree_sync::forget(cx, workspace);
    doomed
}

fn release_unused_hosts(cx: &mut App) {
    let live: Vec<_> = WorkspaceStore::all(cx)
        .views
        .iter()
        .filter(|w| w.is_remote())
        .map(|w| w.host_id())
        .collect();
    for id in crate::ui::host_registry::HostRegistry::ids(cx) {
        if !id.is_local() && !live.contains(&id) {
            crate::ui::remote_connect::HostLinks::remove(cx, id);
        }
    }
}

fn close_window_for(cx: &mut App, workspace: WorkspaceId) {
    let showing = WindowRegistry::app_for(cx, workspace);
    let Some(handle) = WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let Some(app) = showing.and_then(|weak| weak.upgrade()) else {
        return;
    };

    if WindowRegistry::count(cx) > 1 {
        WindowRegistry::unregister(cx, workspace);
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        return;
    }

    let fresh = WorkspaceStore::claim(cx, None);
    WindowRegistry::rebind(cx, workspace, fresh);
    let _ = handle.update(cx, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.adopt_workspace(fresh, crate::core::session::Session::default(), window, cx)
        });
    });
}

fn window_options(cx: &mut App, workspace: Option<WorkspaceId>) -> WindowOptions {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    static APP_ICON: std::sync::LazyLock<Option<std::sync::Arc<image::RgbaImage>>> =
        std::sync::LazyLock::new(|| {
            image::load_from_memory(include_bytes!("../../assets/app-icon.png"))
                .ok()
                .map(|image| std::sync::Arc::new(image.thumbnail(256, 256).into_rgba8()))
        });

    let remember = cx.global::<Config>().remember_window_size;
    let remembered = remember
        .then(|| {
            workspace
                .and_then(|id| WorkspaceStore::all(cx).get(id).and_then(|w| w.window))
                .or_else(WindowState::load)
        })
        .flatten();

    let existing = WindowRegistry::count(cx);
    let bounds = match remembered {
        Some(state) => {
            let bounds = at_least_min_size(state.bounds());
            if cx.displays().iter().any(|d| d.bounds().intersects(&bounds)) {
                bounds
            } else {
                Bounds::centered(None, bounds.size, cx)
            }
        }
        None => Bounds::centered(None, size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)), cx),
    };
    let bounds = cascade(bounds, existing);

    let window_bounds = match cx.global::<Config>().startup_mode {
        _ if existing > 0 => WindowBounds::Windowed(bounds),
        StartupMode::Normal => WindowBounds::Windowed(bounds),
        StartupMode::Maximized => WindowBounds::Maximized(bounds),
        StartupMode::Fullscreen => WindowBounds::Fullscreen(bounds),
    };

    WindowOptions {
        window_bounds: Some(window_bounds),
        app_id: Some("tty7".to_owned()),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        icon: APP_ICON.as_ref().cloned(),
        titlebar: Some(TitlebarOptions {
            traffic_light_position: Some(crate::ui::theme::traffic_light_position()),
            ..TitleBar::title_bar_options()
        }),
        // The title bar above is tty7's own, so the compositor must not add a
        // second one: left unset, gpui asks Wayland for server-side
        // decorations (#679). Only the Linux backends read this — macOS and
        // Windows ignore the request — and X11 falls back to the window
        // manager's frame on its own when no compositor is running.
        window_decorations: Some(WindowDecorations::Client),
        window_background: crate::ui::theme::background_appearance(cx),
        window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
        ..Default::default()
    }
}

/// Grow a remembered bound back up to `MIN_SIZE`.
///
/// `window_min_size` only governs what a *drag* may do to a window; the bounds
/// we open with are taken as given. A window that got under the minimum — an
/// older build that had no minimum, a hand-edited `views.json`, a display that
/// went away — was reopened at whatever it had been saved at, and the settings
/// page it opened onto had never been laid out for that width.
fn at_least_min_size(bounds: Bounds<gpui::Pixels>) -> Bounds<gpui::Pixels> {
    Bounds {
        origin: bounds.origin,
        size: size(
            bounds.size.width.max(px(MIN_SIZE.0)),
            bounds.size.height.max(px(MIN_SIZE.1)),
        ),
    }
}

fn cascade(bounds: Bounds<gpui::Pixels>, existing: usize) -> Bounds<gpui::Pixels> {
    if existing == 0 {
        return bounds;
    }
    let step = (existing % 5) as f32 * CASCADE_STEP;
    Bounds {
        origin: bounds.origin + point(px(step), px(step)),
        size: bounds.size,
    }
}

#[cfg(all(test, unix))]
mod end_remote_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::{RemoteRef, RemoteTarget, WindowView, WindowViews};
    use crate::ui::i18n::{L10nKey, set_locale, t_plural};

    fn bounds_at(x: f32, y: f32) -> Bounds<gpui::Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(800.), px(600.)),
        }
    }

    #[test]
    fn the_first_window_is_not_cascaded() {
        let b = bounds_at(100., 100.);
        assert_eq!(cascade(b, 0).origin, b.origin);
    }

    #[test]
    fn each_extra_window_steps_down_and_right() {
        let b = bounds_at(100., 100.);
        assert_eq!(
            cascade(b, 1).origin,
            point(px(100. + CASCADE_STEP), px(100. + CASCADE_STEP))
        );
        assert_eq!(
            cascade(b, 2).origin,
            point(px(100. + 2. * CASCADE_STEP), px(100. + 2. * CASCADE_STEP))
        );
        assert_eq!(cascade(b, 3).size, b.size);
    }

    #[test]
    fn a_remembered_bound_under_the_minimum_is_grown_back_to_it() {
        // The window in the report this was fixed for: 641x830, saved and
        // reopened at a width no settings page is laid out for.
        let undersized = Bounds {
            origin: point(px(700.), px(60.)),
            size: size(px(641.), px(830.)),
        };
        let grown = at_least_min_size(undersized);
        assert_eq!(grown.size.width, px(MIN_SIZE.0));
        assert_eq!(grown.size.height, px(830.), "a tall enough height is kept");
        assert_eq!(grown.origin, undersized.origin, "the corner does not move");

        let short = at_least_min_size(Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1200.), px(300.)),
        });
        assert_eq!(short.size, size(px(1200.), px(MIN_SIZE.1)));
    }

    #[test]
    fn a_remembered_bound_at_or_over_the_minimum_is_left_alone() {
        let b = bounds_at(100., 100.);
        assert_eq!(at_least_min_size(b).size, b.size);
        let exact = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(MIN_SIZE.0), px(MIN_SIZE.1)),
        };
        assert_eq!(at_least_min_size(exact).size, exact.size);
    }

    #[test]
    fn cascade_wraps_so_windows_never_march_off_screen() {
        let b = bounds_at(100., 100.);
        assert_eq!(cascade(b, 5).origin, b.origin);
        assert_eq!(cascade(b, 6).origin, cascade(b, 1).origin);
    }

    #[gpui::test]
    fn a_window_asks_the_compositor_for_client_side_decorations(cx: &mut gpui::TestAppContext) {
        // #679: tty7 draws its own title bar, so the request must say so —
        // gpui's default asks Wayland for a server-side frame on top of it.
        cx.update(|cx| {
            WindowRegistry::init(cx);
            let mut config = Config::default();
            config.remember_window_size = false;
            cx.set_global(config);

            let options = window_options(cx, None);
            assert_eq!(options.window_decorations, Some(WindowDecorations::Client));
            assert!(
                options.titlebar.is_some_and(|t| t.appears_transparent),
                "the in-app title bar is what the client-side request stands in for"
            );
        });
    }

    #[gpui::test]
    fn a_pathless_cli_request_restores_a_workspace_when_no_window_is_open(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = WindowView::default();
        let restored = view.id;
        let mut opened = None;

        cx.update(|cx| {
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: Some(restored),
                },
            );
            open_missing_cli_window_with(cx, None, |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((Some(restored), None)));
    }

    #[gpui::test]
    fn a_pathless_cli_request_creates_a_default_window_without_history(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut opened = None;

        cx.update(|cx| {
            WorkspaceStore::install_for_test(cx, WindowViews::default());
            open_missing_cli_window_with(cx, None, |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((None, None)));
    }

    #[gpui::test]
    fn a_reopen_with_no_window_up_restores_the_workspace_that_retired(
        cx: &mut gpui::TestAppContext,
    ) {
        // The Dock icon after the last window retired to the tray: the
        // process is alive with nothing on screen, and the click has to bring
        // back the layout that was there, not mint a blank workspace beside it.
        // The restore saves `views.json`; run alone, this test would otherwise
        // write it into the real config dir.
        crate::core::config::pin_test_config_dir();
        let view = WindowView::default();
        let restored = view.id;
        let mut opened = None;

        cx.update(|cx| {
            WindowRegistry::init(cx);
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: Some(restored),
                },
            );
            reopen_with(cx, |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((Some(restored), None)));
    }

    #[gpui::test]
    fn a_reopen_with_a_window_up_activates_it_instead_of_opening_another(
        cx: &mut gpui::TestAppContext,
    ) {
        // AppKit also asks while a window is still there but off screen. That
        // window is the thing to activate; a second one would take the
        // restore away from it.
        use gpui::VisualContext as _;

        let (app, mut vcx) = crate::ui::app::test_window::harness(cx);
        let handle = vcx.window_handle();
        app.update_in(&mut vcx, |_, _, cx| {
            WindowRegistry::init(cx);
            let view = WindowView::default();
            let open = view.id;
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: Some(open),
                },
            );
            WindowRegistry::register(cx, open, handle, app.downgrade());

            reopen_with(cx, |_, workspace, _| {
                panic!("a reopen with a window up opened another for {workspace:?}");
            });
            assert_eq!(WindowRegistry::count(cx), 1);
        });
    }

    #[gpui::test]
    fn a_request_carrying_a_path_restores_the_layout_and_brings_the_path_along(
        cx: &mut gpui::TestAppContext,
    ) {
        // The Explorer "Open in tty7" case with no window up: the folder is
        // wanted *and* so are the tabs that were there, which used to be
        // dropped on the floor by every launch that named a directory.
        let view = WindowView::default();
        let restored = view.id;
        let path = std::path::PathBuf::from("/tmp/somewhere");
        let mut opened = None;

        cx.update(|cx| {
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: Some(restored),
                },
            );
            open_missing_cli_window_with(cx, Some(path.clone()), |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((Some(restored), Some(path))));
    }

    #[gpui::test]
    fn a_path_will_not_follow_the_layout_onto_a_remote_machine(cx: &mut gpui::TestAppContext) {
        // The directory is a path on this computer, so a remote workspace is
        // the one restore candidate a path-carrying launch declines.
        let remote = WindowView::on_remote(RemoteRef::new(
            RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            },
            WorkspaceId::new(),
        ));
        let remote_id = remote.id;
        let path = std::path::PathBuf::from("/tmp/somewhere");
        let mut opened = None;

        cx.update(|cx| {
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![remote],
                    active: Some(remote_id),
                },
            );
            open_missing_cli_window_with(cx, Some(path.clone()), |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((None, Some(path))));

        // Declining it is not the same as detaching it: the remote window is
        // left exactly as it was for the next pathless launch to restore.
        cx.update(|cx| {
            assert!(
                WorkspaceStore::all(cx)
                    .get(remote_id)
                    .is_some_and(|view| view.open),
                "a declined remote candidate must not be closed on its behalf"
            );
        });
    }

    #[test]
    fn a_count_comes_from_a_list_or_from_no_daemon_at_all() {
        let info = |pane_id, alive| crate::daemon::protocol::PaneInfo {
            pane_id,
            cwd: None,
            title: String::new(),
            osc_title: None,
            alive,
            owner: None,
        };
        let claimed = [1, 2, 3];
        assert_eq!(
            count_live(
                &claimed,
                Ok(vec![info(1, true), info(2, false), info(9, true)]),
                true,
                || panic!("a list needs no probe"),
            ),
            LiveShells::Counted(1)
        );
        assert_eq!(
            count_live(&claimed, Err(anyhow::anyhow!("refused")), true, || false),
            LiveShells::Counted(0),
            "no server on this machine: none of its shells runs"
        );
        assert_eq!(
            count_live(&claimed, Err(anyhow::anyhow!("eof")), true, || true),
            LiveShells::Unlisted,
            "a server that answers but could not list still runs them"
        );
        assert_eq!(
            count_live(&claimed, Err(anyhow::anyhow!("eof")), false, || {
                panic!("a remote's list is not probed for here")
            }),
            LiveShells::Unlisted
        );
    }

    #[test]
    fn the_confirmation_says_which_answer_it_got() {
        set_locale("en");
        assert_eq!(
            destructive_detail(LiveShells::Counted(1), "Stop"),
            t_plural(L10nKey::WindowStopShells, 1, &[])
        );
        assert_eq!(
            destructive_detail(LiveShells::Counted(3), "Stop"),
            t_plural(L10nKey::WindowStopShells, 3, &[])
        );
        assert_eq!(
            destructive_detail(LiveShells::Counted(1), "Delete"),
            t_plural(L10nKey::WindowDeleteShells, 1, &[])
        );
        assert_eq!(
            destructive_detail(LiveShells::Counted(3), "Delete"),
            t_plural(L10nKey::WindowDeleteShells, 3, &[])
        );
        assert_eq!(
            destructive_detail(LiveShells::Counted(0), "Delete"),
            t_plural(L10nKey::WindowStopShells, 0, &[])
        );

        for verb in ["Stop", "Delete"] {
            for (live, why) in [
                (LiveShells::Unreachable, "could not be reached"),
                (LiveShells::Unlisted, "could not be listed"),
            ] {
                let detail = destructive_detail(live, verb);
                assert!(
                    detail.contains(why),
                    "{verb}: {detail:?} must say why there is no count"
                );
                assert!(
                    !detail
                        .replace("tty7", "")
                        .chars()
                        .any(|c| c.is_ascii_digit()),
                    "{verb}: {detail:?} states a count it does not have"
                );
            }

            let unlisted = destructive_detail(LiveShells::Unlisted, verb);
            assert!(
                !unlisted.contains("could not be reached"),
                "{verb}: {unlisted:?} says a machine that is there could not be reached"
            );
            assert_eq!(
                unlisted.contains("forgotten."),
                verb == "Delete",
                "{verb}: {unlisted:?} goes by the other one about the layout"
            );
        }
    }

    /// Nothing is ended on a machine that cannot be reached, and no language
    /// says that it is.
    #[test]
    fn shells_out_of_reach_are_said_to_keep_running() {
        for (locale, keep, ended) in [
            ("en", "keep running", "ended"),
            ("zh-CN", "继续运行", "终止"),
            ("ja-JP", "動き続けます", "終了"),
            ("ru-RU", "продолжат работу", "заверш"),
        ] {
            set_locale(locale);
            for verb in ["Stop", "Delete"] {
                let said = destructive_detail(LiveShells::Unreachable, verb);
                assert!(said.contains(keep) && !said.contains(ended), "{said}");
            }
        }
        set_locale("en");
    }

    #[gpui::test]
    fn a_delete_reads_its_kill_list_before_the_removal_blanks_the_mirror(
        cx: &mut gpui::TestAppContext,
    ) {
        use tty7_core::core::machine::{Machine, PaneRecord, Tab, Workspace as TreeWorkspace};

        cx.update(|cx| {
            let view = WindowView::default();
            let id = view.id;
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            crate::ui::machine_mirror::MachineMirrors::install(
                cx,
                crate::ui::host_ops::HostId::LOCAL,
                Machine {
                    workspaces: vec![TreeWorkspace {
                        id,
                        tabs: vec![Tab::leaf(1), Tab::leaf(2), Tab::leaf(3)],
                        ..TreeWorkspace::default()
                    }],
                    panes: vec![PaneRecord::new(1), PaneRecord::new(2), PaneRecord::new(3)],
                },
            );

            let doomed = delete_from_tree(cx, id);
            assert_eq!(
                doomed,
                vec![1, 2, 3],
                "every shell the confirm prompt counted must be on the kill list"
            );
            assert!(
                doomed_pane_ids(cx, id).is_empty(),
                "the removal has been folded into the mirror — which is exactly why \
                 the list must be read first"
            );
        });
    }

    #[gpui::test]
    fn the_cascade_counts_only_the_deleted_profiles_unlinked_entries(
        cx: &mut gpui::TestAppContext,
    ) {
        // #485: deleting a profile forgets every entry routing through it —
        // its own entries, all of them, and nothing else's.
        cx.update(|cx| {
            WindowRegistry::init(cx);
            let doomed = uuid::Uuid::new_v4();
            let on_doomed_a = WindowView::on_remote(RemoteRef::new(
                RemoteTarget::Profile { id: doomed },
                WorkspaceId::new(),
            ));
            let on_doomed_b = WindowView::on_remote(RemoteRef::new(
                RemoteTarget::Profile { id: doomed },
                WorkspaceId::new(),
            ));
            let on_other = WindowView::on_remote(RemoteRef::new(
                RemoteTarget::Profile {
                    id: uuid::Uuid::new_v4(),
                },
                WorkspaceId::new(),
            ));
            let local = WindowView::default();
            let (a, b) = (on_doomed_a.id, on_doomed_b.id);
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![on_doomed_a, on_doomed_b, on_other, local],
                    active: None,
                },
            );

            // No links exist in a test app, so nothing is excluded as
            // connected or connecting.
            let cascade = cascade_for_profile(cx, doomed);
            assert_eq!(cascade.len(), 2, "exactly the deleted profile's entries");
            assert!(cascade.contains(&a) && cascade.contains(&b));
            assert!(
                cascade_for_profile(cx, uuid::Uuid::new_v4()).is_empty(),
                "a profile with no entries cascades to nothing"
            );
        });
    }

    #[gpui::test]
    fn the_cascade_leaves_an_entry_whose_window_is_still_open(cx: &mut gpui::TestAppContext) {
        // #485: forgetting an entry does not close its window, and a window
        // the store has forgotten reads as local — so the one entry the user
        // is looking at must survive the cascade and park instead.
        use gpui::VisualContext as _;

        let (app, mut vcx) = crate::ui::app::test_window::harness(cx);
        let handle = vcx.window_handle();
        app.update_in(&mut vcx, |_, _, cx| {
            WindowRegistry::init(cx);
            let doomed = uuid::Uuid::new_v4();
            let onscreen = WindowView::on_remote(RemoteRef::new(
                RemoteTarget::Profile { id: doomed },
                WorkspaceId::new(),
            ));
            let offscreen = WindowView::on_remote(RemoteRef::new(
                RemoteTarget::Profile { id: doomed },
                WorkspaceId::new(),
            ));
            let (open, closed) = (onscreen.id, offscreen.id);
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![onscreen, offscreen],
                    active: None,
                },
            );
            WindowRegistry::register(cx, open, handle, app.downgrade());

            let cascade = cascade_for_profile(cx, doomed);
            assert_eq!(
                cascade,
                vec![closed],
                "only the entry with no window on screen is forgotten"
            );
        });
    }

    #[gpui::test]
    fn forgetting_a_workspace_never_tells_its_machine(cx: &mut gpui::TestAppContext) {
        // #485: the profile-deletion cascade forgets rather than deletes —
        // `WorkspaceRemove` on a live link would kill the remote panes. The
        // machine mirror observes every op `fire_workspace_op` fires, so "the
        // mirror still lists the workspace" pins "no remove ever went out".
        use tty7_core::core::machine::{Machine, Workspace as TreeWorkspace};

        // `WorkspaceStore::remove` saves; a test has no business writing the
        // real views.
        let _ = tty7_core::core::config::set_config_dir(
            std::env::temp_dir().join(format!("tty7-windows-test-{}", std::process::id())),
        );
        cx.update(|cx| {
            let target = RemoteTarget::Profile {
                id: uuid::Uuid::new_v4(),
            };
            let machine_ws = WorkspaceId::new();
            let view = WindowView::on_remote(RemoteRef::new(target.clone(), machine_ws));
            let entry = view.id;
            let host = view.host_id();
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            crate::ui::machine_mirror::MachineMirrors::install(
                cx,
                host,
                Machine {
                    workspaces: vec![TreeWorkspace {
                        id: machine_ws,
                        ..TreeWorkspace::default()
                    }],
                    panes: vec![],
                },
            );

            forget_workspace(cx, entry);
            assert!(
                WorkspaceStore::all(cx).get(entry).is_none(),
                "the local bookmark is gone"
            );
            let machine = crate::ui::machine_mirror::MachineMirrors::machine(cx, host)
                .expect("the mirror itself stays");
            assert!(
                machine.workspaces.iter().any(|w| w.id == machine_ws),
                "forgetting fired no WorkspaceRemove — the machine keeps its session"
            );

            // Contrast: the delete path means it, and the mirror folds the
            // removal in even with the control link down.
            let view = WindowView::on_remote(RemoteRef::new(target, machine_ws));
            let entry = view.id;
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            delete_from_tree(cx, entry);
            let machine = crate::ui::machine_mirror::MachineMirrors::machine(cx, host).unwrap();
            assert!(
                !machine.workspaces.iter().any(|w| w.id == machine_ws),
                "delete_from_tree noted the remove it fired"
            );
        });
    }
}

/// Stopping or deleting a workspace whose window holds unsaved files.
#[cfg(test)]
pub(crate) mod end_workspace_gpui_tests {
    use super::*;
    use crate::core::session::{WindowView, WindowViews};
    use crate::ui::app::quit_gpui_tests::{Asked, Win, launch, open_window};
    use gpui::TestAppContext;
    use std::time::{Duration, Instant};
    use tty7_core::core::machine::{Machine, Workspace as TreeWorkspace};

    /// Two windows, the second with a file nobody has saved, on workspaces
    /// whose machine says that nothing runs in them.
    pub(crate) fn two_windows(cx: &mut TestAppContext, file: Option<&std::path::Path>) -> [Win; 2] {
        let mut wins = [open_window(cx), open_window(cx)];
        known_to_the_machine(cx, &wins);
        wins[1].edit(file);
        wins[0].vcx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        wins
    }

    fn known_to_the_machine(cx: &mut TestAppContext, wins: &[Win]) {
        let ids: Vec<_> = wins.iter().map(|win| workspace_of(win)).collect();
        cx.update(|cx| {
            let views = ids.iter().map(|id| WindowView {
                id: *id,
                open: true,
                ..WindowView::default()
            });
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: views.collect(),
                    active: None,
                },
            );
            let workspaces = ids.iter().map(|id| TreeWorkspace {
                id: *id,
                ..TreeWorkspace::default()
            });
            crate::ui::machine_mirror::MachineMirrors::install(
                cx,
                crate::ui::host_ops::HostId::LOCAL,
                Machine {
                    workspaces: workspaces.collect(),
                    panes: Vec::new(),
                },
            );
        });
    }

    pub(crate) fn workspace_of(win: &Win) -> WorkspaceId {
        win.app.read_with(&win.vcx, |app, _| app.workspace)
    }

    /// Ask for the end of `workspace` in `win`, as its switcher does.
    pub(crate) fn press(
        win: &mut Win,
        workspace: WorkspaceId,
        ask: fn(&mut App, &mut Window, WorkspaceId),
    ) {
        win.vcx.update(|window, cx| ask(cx, window, workspace));
        win.vcx.run_until_parked();
    }

    fn unsaved(win: &Win) -> usize {
        win.app
            .read_with(&win.vcx, |app, _| app.editor_unsaved().len())
    }

    pub(crate) fn window_id(win: &mut Win) -> gpui::WindowId {
        win.vcx
            .update(|window, _| window.window_handle().window_id())
    }

    /// Whether that window is there at all, whatever [`is_open`] has on record.
    pub(crate) fn has_window(cx: &mut TestAppContext, window: gpui::WindowId) -> bool {
        cx.run_until_parked();
        cx.update(|cx| cx.windows().iter().any(|w| w.window_id() == window))
    }

    pub(crate) fn is_open(cx: &mut TestAppContext, workspace: WorkspaceId) -> bool {
        cx.run_until_parked();
        cx.update(|cx| {
            WindowRegistry::window_for(cx, workspace).is_some()
                && WorkspaceStore::all(cx)
                    .get(workspace)
                    .is_some_and(|view| view.open)
        })
    }

    #[gpui::test]
    fn a_stop_asks_in_the_window_that_would_lose_a_file(cx: &mut TestAppContext) {
        launch(cx, true);
        let [mut here, mut there] = two_windows(cx, None);
        let doomed = workspace_of(&there);
        for _ in 0..2 {
            press(&mut here, doomed, confirm_and_stop);
            assert!(is_open(cx, doomed), "the file went with its window");
            assert_eq!(here.asked(), Asked::Nothing);
            assert_eq!(there.asked(), Asked::SomethingElse);
            let front = cx.update(|cx| cx.active_window()).map(|w| w.window_id());
            let window = there.vcx.update(|window, _| window.window_handle());
            assert_eq!(front, Some(window.window_id()), "and it comes forward");

            // Pressed again while that is up, it leaves the question alone.
            press(&mut here, doomed, confirm_and_stop);
            assert_eq!(there.asked(), Asked::SomethingElse);
            there.vcx.simulate_keystrokes("escape");
            assert_eq!(there.asked(), Asked::Nothing);
            assert!(is_open(cx, doomed), "Cancel stops nothing");
            assert_eq!(unsaved(&there), 1);
        }
    }

    #[gpui::test]
    fn a_stop_leaves_a_question_that_is_up_to_its_answer(cx: &mut TestAppContext) {
        launch(cx, true);
        let [mut here, mut there] = two_windows(cx, None);
        let doomed = workspace_of(&there);
        let mut answer = there.vcx.update(|window, cx| {
            let answers = crate::ui::confirm_answers("Delete", "Cancel");
            window.prompt(gpui::PromptLevel::Warning, "Delete it?", None, &answers, cx)
        });
        there.vcx.run_until_parked();
        press(&mut here, doomed, confirm_and_stop);
        assert!(is_open(cx, doomed));
        assert_eq!(answer.try_recv(), Ok(None), "still waiting for its answer");
        there.vcx.simulate_keystrokes("enter");
        assert_eq!(answer.try_recv(), Ok(Some(0)), "and gets the one given");
        assert!(is_open(cx, doomed));
        assert_eq!(unsaved(&there), 1);
    }

    #[gpui::test]
    fn discarding_the_file_carries_the_stop_on(cx: &mut TestAppContext) {
        launch(cx, false);
        let [mut here, mut there] = two_windows(cx, None);
        let (doomed, window) = (workspace_of(&there), window_id(&mut there));
        press(&mut here, doomed, confirm_and_stop);
        // A file edited since is asked about in its turn.
        there.app.update_in(&mut there.vcx, |app, window, cx| {
            app.editor_new_file(window, cx)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsaved(&there) < 2 {
            assert!(Instant::now() < deadline, "the editor never took the text");
            let _ = there.vcx.update(|window, cx| window.draw(cx));
            there.vcx.simulate_input("draft");
            std::thread::sleep(Duration::from_millis(10));
        }
        for left in [1, 0] {
            assert!(is_open(cx, doomed));
            cx.simulate_prompt_answer(t(L10nKey::EditorDiscard));
            cx.run_until_parked();
            assert_eq!(cx.has_pending_prompt(), left == 1);
        }
        assert!(!is_open(cx, doomed), "the stop went no further");
        assert!(!has_window(cx, window), "its window is still there");
        assert!(
            cx.update(|cx| WorkspaceStore::all(cx).get(doomed).is_some()),
            "stopped, not deleted"
        );
    }

    /// The question about the shells comes first, and neither is answered by
    /// the other.
    #[gpui::test]
    fn a_delete_waits_for_the_file_to_be_saved(cx: &mut TestAppContext) {
        launch(cx, false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\n").unwrap();
        let [_here, mut there] = two_windows(cx, Some(&path));
        let (doomed, window) = (workspace_of(&there), window_id(&mut there));

        // From the window's own menu this time.
        press(&mut there, doomed, confirm_and_delete);
        cx.simulate_prompt_answer(t(L10nKey::Cancel));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "nothing is left to ask");
        assert!(is_open(cx, doomed));

        press(&mut there, doomed, confirm_and_delete);
        cx.simulate_prompt_answer(t(L10nKey::WindowDelete));
        cx.run_until_parked();
        assert!(is_open(cx, doomed), "the file was not asked about");
        cx.simulate_prompt_answer(t(L10nKey::Save));
        let deadline = Instant::now() + Duration::from_secs(5);
        while cx.update(|cx| WorkspaceStore::all(cx).get(doomed).is_some()) {
            assert!(Instant::now() < deadline, "the delete stopped at the save");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!is_open(cx, doomed));
        assert!(!has_window(cx, window), "its window is still there");
        assert!(std::fs::read_to_string(&path).unwrap().contains("draft"));
    }

    /// Another client can close the last tab, or delete the workspace: that is
    /// done, and the window stays with what it holds.
    #[gpui::test]
    fn an_end_from_elsewhere_leaves_the_window_and_its_files(cx: &mut TestAppContext) {
        use tty7_core::core::machine::LayoutDelta;

        launch(cx, true);
        let [_here, mut there] = two_windows(cx, None);
        let doomed = workspace_of(&there);
        there.app.update_in(&mut there.vcx, |app, window, cx| {
            let tab = app.tabs[0].tree_id.get();
            assert!(app.apply_layout_delta(&LayoutDelta::TabClosed { tab }, window, cx));
            assert!(app.tabs.is_empty());
        });
        let _ = there.vcx.update(|window, cx| window.draw(cx));
        cx.update(|cx| {
            crate::ui::tree_sync::on_layout_delta(
                cx,
                crate::ui::host_ops::HostId::LOCAL,
                &doomed.to_string(),
                LayoutDelta::WorkspaceDeleted,
            )
        });
        assert!(is_open(cx, doomed));
        assert_eq!(there.asked(), Asked::Nothing);
        assert_eq!(unsaved(&there), 1);
    }

    /// The only window stays, and so does what is open in it.
    #[gpui::test]
    fn the_only_window_keeps_its_files_without_a_question(cx: &mut TestAppContext) {
        launch(cx, true);
        let mut win = open_window(cx);
        known_to_the_machine(cx, std::slice::from_ref(&win));
        win.edit(None);
        let stopped = workspace_of(&win);
        press(&mut win, stopped, confirm_and_stop);
        assert_eq!(win.asked(), Asked::Nothing);
        assert_ne!(workspace_of(&win), stopped, "it goes on with a fresh one");
        assert_eq!(unsaved(&win), 1);
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use crate::core::session::{RemoteRef, RemoteTarget, WindowView, WindowViews};
    use gpui::TestAppContext;

    /// An app about to open its first window, with `views` left over from the
    /// last time it ran.
    fn launching(cx: &mut TestAppContext, restore_session: bool, views: Vec<WindowView>) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            let mut config = Config::default();
            config.restore_session = restore_session;
            cx.set_global(config);
            crate::ui::keymap::init(cx);
            WindowRegistry::init(cx);
            let active = views.first().map(|view| view.id);
            WorkspaceStore::install_for_test(cx, WindowViews { views, active });
        });
    }

    fn remote_view() -> WindowView {
        WindowView::on_remote(RemoteRef::new(
            RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            },
            WorkspaceId::new(),
        ))
    }

    #[gpui::test]
    fn a_launch_that_restores_nothing_opens_a_workspace_of_its_own(cx: &mut TestAppContext) {
        let last = WindowView::default();
        let left = [last.id];
        launching(cx, false, vec![last]);

        cx.update(|cx| open_at_launch(cx, None));
        cx.run_until_parked();

        cx.update(|cx| {
            let open: Vec<_> = WindowRegistry::open_windows(cx)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            assert_eq!(open.len(), 1, "a launch opens a window");
            assert!(
                !left.contains(&open[0]),
                "the window is not to be on the workspace it does not restore"
            );
            let views = WorkspaceStore::all(cx);
            assert!(views.get(open[0]).is_some_and(|view| view.open));
            assert!(
                views.get(left[0]).is_some_and(|view| !view.open),
                "the last workspace is still listed, and no longer as open"
            );
        });
    }

    #[gpui::test]
    fn a_launch_that_restores_nothing_leaves_every_workspace_to_the_switcher(
        cx: &mut TestAppContext,
    ) {
        let views = vec![remote_view(), WindowView::default()];
        let left: Vec<_> = views.iter().map(|view| view.id).collect();
        launching(cx, false, views);
        let path = std::path::PathBuf::from("/tmp/somewhere");
        let mut opened = None;

        cx.update(|cx| {
            open_at_launch_with(cx, Some(path.clone()), |_, workspace, path| {
                opened = Some((workspace, path));
            });
        });

        assert_eq!(opened, Some((None, Some(path))));
        cx.update(|cx| {
            let views = WorkspaceStore::all(cx);
            for id in left {
                assert!(
                    views.get(id).is_some_and(|view| !view.open),
                    "{id} is to be listed, as a workspace without a window"
                );
            }
        });
    }

    #[gpui::test]
    fn a_launch_restores_the_last_workspace_unless_told_not_to(cx: &mut TestAppContext) {
        let last = WindowView::default();
        let restored = last.id;
        launching(cx, true, vec![last]);
        let mut opened = None;

        cx.update(|cx| {
            open_at_launch_with(cx, None, |_, workspace, _| opened = Some(workspace));
        });

        assert_eq!(opened, Some(Some(restored)));
    }

    /// Closing the last window retires tty7 to the tray. Bringing it back is
    /// not a launch, and the workspace that retired is the one to show.
    #[gpui::test]
    fn coming_back_to_a_running_app_is_not_a_launch(cx: &mut TestAppContext) {
        let last = WindowView {
            open: false,
            ..WindowView::default()
        };
        let retired = last.id;
        launching(cx, false, vec![last]);
        let mut opened = None;

        cx.update(|cx| {
            reopen_with(cx, |_, workspace, _| opened = Some(workspace));
        });

        assert_eq!(opened, Some(Some(retired)));
    }

    /// The machine tree is not pulled yet, so nothing says whether the
    /// workspace has tabs. It is to be asked, not given a new terminal.
    #[gpui::test]
    fn a_workspace_opened_with_restoring_off_still_shows_what_is_in_it(cx: &mut TestAppContext) {
        let last = WindowView::default();
        let id = last.id;
        launching(cx, false, vec![last]);

        cx.update(|cx| {
            open(cx, Some(id));
            assert!(WindowRegistry::window_for(cx, id).is_some());
            assert!(
                crate::ui::tree_sync::layout_is_pending(cx, id),
                "the window waits for the layout the machine has"
            );
        });
    }
}
