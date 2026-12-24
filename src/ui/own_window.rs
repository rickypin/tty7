//! The one window an entity lives in.
//!
//! gpui's `update_in` and `subscribe_in` run in the window that drew the
//! entity last, and nowhere at all once that one is closed. The settings
//! window draws the app of the workspace window it belongs to, and reads its
//! panes for the hosts that are connected. What comes back to either of them
//! later goes by the window they live in instead.

use gpui::{
    AnyWindowHandle, App, AsyncApp, Context, Entity, EventEmitter, Subscription, WeakEntity, Window,
};

pub(crate) trait OwnWindow: Sized + 'static {
    fn own_window(&self) -> AnyWindowHandle;
}

/// [`WeakEntity::update_in`], in the entity's own window.
pub(crate) fn update<T: OwnWindow, R>(
    this: &WeakEntity<T>,
    cx: &mut AsyncApp,
    then: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
) -> anyhow::Result<R> {
    let window = this.read_with(cx, |this, _| this.own_window())?;
    window.update(cx, |_, window, cx| {
        this.update(cx, |this, cx| then(this, window, cx))
    })?
}

/// The same in `asked`, where the user is looking, while that window is there.
/// It can be the settings window, which is shut before the one it belongs to.
pub(crate) fn update_where_asked<T: OwnWindow, R>(
    this: &WeakEntity<T>,
    asked: AnyWindowHandle,
    cx: &mut AsyncApp,
    then: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
) -> anyhow::Result<R> {
    if !cx.update(|cx| cx.windows().contains(&asked)) {
        return update(this, cx, then);
    }
    asked.update(cx, |_, window, cx| {
        this.update(cx, |this, cx| then(this, window, cx))
    })?
}

/// [`Context::subscribe_in`], in the subscriber's own window.
pub(crate) fn subscribe<T: OwnWindow, E: EventEmitter<Ev>, Ev: 'static>(
    from: &Entity<E>,
    cx: &mut Context<T>,
    mut on_event: impl FnMut(&mut T, &Entity<E>, &Ev, &mut Window, &mut Context<T>) + 'static,
) -> Subscription {
    let this = cx.weak_entity();
    App::subscribe(cx, from, move |from, event: &Ev, cx| {
        let Ok(window) = this.read_with(cx, |this, _| this.own_window()) else {
            return;
        };
        let _ = window.update(cx, |_, window, cx| {
            this.update(cx, |this, cx| on_event(this, &from, event, window, cx))
        });
    })
}
