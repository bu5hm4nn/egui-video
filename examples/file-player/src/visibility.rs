//! Observe native visibility even when a minimized window receives no egui pass.

use eframe::egui;
use egui_video::VideoPlayer;
use objc2::{define_class, rc::Retained, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::NSView;
use objc2_app_kit::{
    NSWindow, NSWindowDidChangeOcclusionStateNotification, NSWindowDidDeminiaturizeNotification,
    NSWindowDidMiniaturizeNotification, NSWindowOcclusionState,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObject};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

struct Visibility {
    window: Retained<NSWindow>,
    stop_player: Box<dyn Fn() -> bool>,
    ctx: egui::Context,
    stop_pending: Cell<bool>,
    #[cfg(all(feature = "avfoundation", feature = "wgpu", feature = "screen-e2e"))]
    saw_minimize: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject permits subclassing and AppKit window access is main-thread-only.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Visibility]
    struct VideoWindowObserver;

    impl VideoWindowObserver {
        #[unsafe(method(videoWindowVisibilityChanged:))]
        fn visibility_changed(&self, _notification: &NSNotification) {
            #[cfg(all(feature = "avfoundation", feature = "wgpu", feature = "screen-e2e"))]
            if &*_notification.name() == unsafe { NSWindowDidMiniaturizeNotification } {
                self.ivars().saw_minimize.set(true);
            }
            if !self.visible() {
                let visibility = self.ivars();
                if !(visibility.stop_player)() {
                    // A synchronous notification during update must not reborrow the player.
                    visibility.stop_pending.set(true);
                }
            }
            // Deliver any texture frees and refresh the stopped UI once visible again.
            self.ivars().ctx.request_repaint();
        }
    }
);

impl VideoWindowObserver {
    fn visible(&self) -> bool {
        let window = &self.ivars().window;
        !window.isMiniaturized()
            && window.isVisible()
            && window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible)
    }
}

pub(super) struct WindowVisibility(Retained<VideoWindowObserver>);

impl WindowVisibility {
    pub(super) fn new<P: VideoPlayer + 'static>(
        cc: &eframe::CreationContext<'_>,
        player: Rc<RefCell<Option<P>>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let RawWindowHandle::AppKit(handle) = cc.window_handle()?.as_raw() else {
            return Err("Expected an AppKit window".into());
        };
        let mtm = MainThreadMarker::new().expect("eframe must create the app on the main thread");
        // SAFETY: eframe's borrowed AppKit handle refers to a live NSView on the main thread.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let window = view
            .window()
            .ok_or("AppKit view is not attached to a window")?;
        Ok(Self::observe(window, player, cc.egui_ctx.clone(), mtm))
    }

    pub(super) fn observe<P: VideoPlayer + 'static>(
        window: Retained<NSWindow>,
        player: Rc<RefCell<Option<P>>>,
        ctx: egui::Context,
        mtm: MainThreadMarker,
    ) -> Self {
        let observer = mtm.alloc::<VideoWindowObserver>().set_ivars(Visibility {
            window,
            stop_player: Box::new(move || {
                let Ok(mut player) = player.try_borrow_mut() else {
                    return false;
                };
                if let Some(player) = player.as_mut() {
                    player.stop();
                }
                true
            }),
            ctx,
            stop_pending: Cell::new(false),
            #[cfg(all(feature = "avfoundation", feature = "wgpu", feature = "screen-e2e"))]
            saw_minimize: Cell::new(false),
        });
        // SAFETY: initialize NSObject; the registered selector has the notification signature.
        // AppKit posts these notifications on the main thread, and Drop unregisters the observer.
        unsafe {
            let observer: Retained<VideoWindowObserver> = objc2::msg_send![super(observer), init];
            let center = NSNotificationCenter::defaultCenter();
            for name in [
                NSWindowDidMiniaturizeNotification,
                NSWindowDidDeminiaturizeNotification,
                NSWindowDidChangeOcclusionStateNotification,
            ] {
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(videoWindowVisibilityChanged:),
                    Some(name),
                    Some(&observer.ivars().window),
                );
            }
            Self(observer)
        }
    }

    #[cfg(all(feature = "avfoundation", feature = "wgpu", feature = "screen-e2e"))]
    #[allow(dead_code)] // Used by the screen E2E executable only.
    pub(super) fn window(&self) -> &NSWindow {
        &self.0.ivars().window
    }

    #[cfg(all(feature = "avfoundation", feature = "wgpu", feature = "screen-e2e"))]
    #[allow(dead_code)] // Used by the screen E2E executable only.
    pub(super) fn saw_minimize(&self) -> bool {
        self.0.ivars().saw_minimize.get()
    }

    pub(super) fn can_paint(&self) -> bool {
        let visible = self.0.visible();
        if self.0.ivars().stop_pending.replace(false) || !visible {
            self.0
                .ivars()
                .stop_pending
                .set(!(self.0.ivars().stop_player)());
        }
        visible
    }
}

impl Drop for WindowVisibility {
    fn drop(&mut self) {
        // SAFETY: this is the observer registered by `observe`, accessed on the main thread.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.0) };
    }
}
