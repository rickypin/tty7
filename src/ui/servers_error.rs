//! What the app says while `servers.json`, the file with the saved SSH hosts,
//! is there but broken (`Config::servers_error`).

use gpui::{App, Context, Window};
use gpui_component::{Root, WindowExt as _, notification::Notification};

use crate::core::config::{Config, SERVERS_FILE, config_path};
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t_fmt};
use crate::ui::windows::WindowRegistry;

/// The id they share, so that a window shows no more than the latest of them.
struct ServersError;

/// `key` with the file's path and what is wrong with it, if anything is.
pub(crate) fn text(key: L10nKey, cx: &App) -> Option<String> {
    let error = cx.global::<Config>().servers_error.as_ref()?;
    let path = config_path(SERVERS_FILE)
        .map_or_else(|| SERVERS_FILE.to_string(), |p| p.display().to_string());
    Some(t_fmt(key, &[("path", &path), ("error", error)]))
}

/// It stays until it is closed, or the file is mended: it names the line to
/// look at.
fn notification(text: String) -> Notification {
    Notification::error(text)
        .id::<ServersError>()
        .autohide(false)
}

/// Says that the file is broken, in the window used last.
pub(crate) fn announce(key: L10nKey, cx: &mut App) {
    let Some(text) = text(key, cx) else {
        return;
    };
    let Some(handle) =
        WindowRegistry::most_recent(cx).and_then(|id| WindowRegistry::window_for(cx, id))
    else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        window.push_notification(notification(text), cx);
    });
}

/// Takes back whatever was said about it, in whichever window: the settings
/// have one of their own, and the registry knows only the workspaces'.
pub(crate) fn withdraw(cx: &mut App) {
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, cx| {
            if window.root::<Root>().flatten().is_some() {
                window.remove_notification::<ServersError>(cx);
            }
        });
    }
}

impl Tty7App {
    /// Whether the saved hosts can be changed, which has to be asked before
    /// anything is. While their file is broken it cannot be written without
    /// losing what the user has in it, so a change would last until the file is
    /// read again. Says so when the answer is no.
    pub(crate) fn can_change_hosts(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(text) = text(L10nKey::ServersBrokenNoChange, cx) else {
            return true;
        };
        window.push_notification(notification(text), cx);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_reloaded_config;
    use crate::core::session::{WindowViews, WorkspaceStore};
    use crate::core::ssh_profile::SshProfile;
    use gpui::{Entity, TestAppContext, VisualContext as _, VisualTestContext};
    use std::path::PathBuf;

    const BROKEN: &str =
        "{\n  \"ssh_profiles\": [\n    {\"name\": \"web\" \"host\": \"a\"}\n  ]\n}";

    /// An app with one window and the files of the test's own config directory.
    struct Running {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        announced: bool,
    }

    impl Running {
        fn with_hosts(names: &[&str], cx: &mut TestAppContext) -> Self {
            let (app, mut vcx) = crate::ui::app::test_window::harness(cx);
            let handle = vcx.window_handle();
            let (window, names) = (app.downgrade(), names.to_vec());
            app.update(&mut vcx, |app, cx| {
                WorkspaceStore::install_for_test(cx, WindowViews::default());
                WindowRegistry::init(cx);
                WindowRegistry::register(cx, app.workspace, handle, window);
                app.update_config(cx, |cfg| {
                    cfg.ssh_profiles = names.into_iter().map(SshProfile::new).collect();
                });
            });
            vcx.run_until_parked();
            Self {
                app,
                vcx,
                announced: false,
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            config_path(name).unwrap()
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.file(name)).unwrap()
        }

        /// Somebody writes the file, and the watcher sees it.
        fn edit(&mut self, name: &str, text: &str) {
            std::fs::write(self.file(name), text).unwrap();
            self.reload();
        }

        fn reload(&mut self) {
            let announced = &mut self.announced;
            self.vcx.cx.update(|cx| {
                apply_reloaded_config(cx, Config::load_with_outcome(), announced);
            });
            // A toast that is taken back takes a moment to leave.
            let moment = std::time::Duration::from_secs(1);
            self.vcx.executor().advance_clock(moment);
            self.vcx.run_until_parked();
        }

        fn hosts(&mut self) -> Vec<String> {
            let names = |cfg: &Config| cfg.ssh_profiles.iter().map(|p| p.name.clone()).collect();
            self.vcx.update(|_, cx| names(cx.global::<Config>()))
        }

        fn change_a_setting(&mut self, secs: u64) {
            self.app
                .update(&mut self.vcx, |app, cx| app.set_notify_threshold(secs, cx));
        }

        fn setting(&mut self) -> u64 {
            self.vcx
                .update(|_, cx| cx.global::<Config>().notify_threshold_secs)
        }

        /// How many toasts have come up since the last time.
        fn toasts(&mut self) -> usize {
            self.vcx.run_until_parked();
            self.vcx.update(|window, cx| {
                let shown = window.notifications(cx).len();
                window.clear_notifications(cx);
                shown
            })
        }
    }

    #[gpui::test]
    fn a_broken_servers_file_costs_neither_the_hosts_nor_the_settings(cx: &mut TestAppContext) {
        let mut running = Running::with_hosts(&["web"], cx);
        let good = running.read(SERVERS_FILE);
        assert_eq!(running.toasts(), 0);

        running.edit(SERVERS_FILE, BROKEN);
        assert_eq!(running.hosts(), ["web"]);
        let said = running
            .vcx
            .update(|_, cx| text(L10nKey::ServersBrokenReload, cx).unwrap());
        let path = running.file(SERVERS_FILE).display().to_string();
        assert!(
            said.contains(&path) && said.contains("line 3 column"),
            "{said}"
        );
        assert_eq!(running.toasts(), 1);

        // Saving a setting wakes the watcher again, which is nothing new.
        running.change_a_setting(73);
        assert!(running.read("config.json").contains("73"));
        assert_eq!(running.read(SERVERS_FILE), BROKEN);
        running.reload();
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["web".into()], 73)
        );
        assert_eq!(running.toasts(), 0, "the same thing is said once");

        // Something else is wrong with it now, on another line.
        running.edit(SERVERS_FILE, "{");
        assert_eq!(running.hosts(), ["web"]);
        running
            .vcx
            .update(|window, cx| assert_eq!(window.notifications(cx).len(), 1));

        // Mended, with one host more.
        let mut mended: serde_json::Value = serde_json::from_str(&good).unwrap();
        let more = serde_json::to_value(SshProfile::new("db")).unwrap();
        mended["ssh_profiles"].as_array_mut().unwrap().push(more);
        running.edit(SERVERS_FILE, &mended.to_string());
        assert_eq!(running.hosts(), ["web", "db"]);
        assert_eq!(running.setting(), 73);
        assert_eq!(running.toasts(), 0, "and what was said is taken back");

        running.edit(SERVERS_FILE, BROKEN);
        assert_eq!(running.toasts(), 1);
    }

    #[gpui::test]
    fn a_servers_file_that_was_broken_from_the_start_is_not_passed_off_as_empty(
        cx: &mut TestAppContext,
    ) {
        let mut running = Running::with_hosts(&[], cx);
        std::fs::write(running.file(SERVERS_FILE), BROKEN).unwrap();
        // What `main` does.
        running.vcx.cx.update(|cx| {
            cx.set_global(Config::load());
            announce(L10nKey::ServersBrokenStartup, cx);
        });
        assert_eq!(running.toasts(), 1);
        running.reload();
        assert_eq!(running.toasts(), 0, "the watcher has nothing to add");

        running.change_a_setting(74);
        assert!(running.read("config.json").contains("74"));
        assert_eq!(running.read(SERVERS_FILE), BROKEN);

        running.edit(SERVERS_FILE, "{\"ssh_profiles\": [{\"name\": \"web\"}]}");
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["web".into()], 74)
        );
    }

    /// The settings are in a window of their own, which is where a change to the
    /// hosts is refused.
    #[gpui::test]
    fn what_the_settings_window_said_is_taken_back_too(cx: &mut TestAppContext) {
        let mut running = Running::with_hosts(&["web"], cx);
        let good = running.read(SERVERS_FILE);
        running.app.update_in(&mut running.vcx, |app, window, cx| {
            app.open_settings_window_then(window, cx, None);
        });
        running.vcx.run_until_parked();
        let (settings, workspace) = running
            .app
            .read_with(&running.vcx, |app, _| app.settings_window)
            .expect("the settings window is open");
        assert_ne!(settings, workspace);
        let shown = |running: &mut Running| {
            settings
                .update(&mut running.vcx, |_, window, cx| {
                    window.notifications(cx).len()
                })
                .unwrap()
        };

        running.edit(SERVERS_FILE, BROKEN);
        assert_eq!(shown(&mut running), 0, "said in the workspace's window");
        let app = running.app.clone();
        settings
            .update(&mut running.vcx, |_, window, cx| {
                app.update(cx, |app, cx| assert!(!app.can_change_hosts(window, cx)));
            })
            .unwrap();
        running.vcx.run_until_parked();
        assert_eq!(shown(&mut running), 1);

        running.edit(SERVERS_FILE, &good);
        assert_eq!(shown(&mut running), 0);
        assert_eq!(running.toasts(), 0);
    }

    /// The other way around: hosts edited while `config.json` is broken are the
    /// user's all the same, and no later save puts the old ones back.
    #[gpui::test]
    fn a_broken_config_json_does_not_hold_the_hosts_back(cx: &mut TestAppContext) {
        let mut running = Running::with_hosts(&["web"], cx);
        running.change_a_setting(75);
        running.edit("config.json", "{ nope");
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["web".into()], 75)
        );
        assert_eq!(running.toasts(), 1);

        let edited = "{\"ssh_profiles\": [{\"name\": \"db\"}]}";
        running.edit(SERVERS_FILE, edited);
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["db".into()], 75)
        );
        running.change_a_setting(76);
        running.reload();
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["db".into()], 76)
        );

        // Both at once.
        running.edit("config.json", "{ nope");
        assert_eq!(running.toasts(), 1);
        running.edit(SERVERS_FILE, BROKEN);
        assert_eq!(
            (running.hosts(), running.setting()),
            (vec!["db".into()], 76)
        );
        assert_eq!(running.toasts(), 1);
    }
}
