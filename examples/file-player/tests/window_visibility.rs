//! AppKit notification regression without drawing an egui or renderer frame.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[allow(dead_code)]
#[path = "../src/visibility.rs"]
mod visibility;

fn main() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    test_hidden_notification();
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn test_hidden_notification() {
    use eframe::egui;
    use egui_video::{AvFoundationPlaybackState as State, AvFoundationPlayer};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSBackingStoreType, NSWindowStyleMask};
    use objc2_app_kit::{NSWindow, NSWindowDidMiniaturizeNotification};
    use objc2_foundation::NSNotificationCenter;
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use std::{cell::RefCell, rc::Rc};
    use visibility::WindowVisibility;

    // This creates an unordered window (no GUI renderer, no actual desktop minimize).
    let Some(clip) = std::env::var_os("EGUI_VIDEO_NATIVE_SMOKE_MP4") else {
        println!("Set EGUI_VIDEO_NATIVE_SMOKE_MP4 to run the AppKit notification regression");
        return;
    };
    let mtm = MainThreadMarker::new().unwrap();
    let _app = NSApplication::sharedApplication(mtm);
    // SAFETY: normal AppKit window construction on the main thread.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            true,
        )
    };
    let ctx = egui::Context::default();
    let repaint = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    ctx.set_request_repaint_callback({
        let repaint = repaint.clone();
        move |_| repaint.store(true, std::sync::atomic::Ordering::Relaxed)
    });
    let player = Rc::new(RefCell::new(None));
    let visibility = WindowVisibility::observe(window.clone(), player.clone(), ctx, mtm);
    assert!(!window.isVisible());
    assert!(!visibility.can_paint()); // Empty startup does not require a player.
    let mut video = AvFoundationPlayer::new(clip).unwrap();
    video.set_muted(true);
    video.play();
    assert_eq!(video.state(), State::Loading);
    *player.borrow_mut() = Some(video);
    // SAFETY: post a matching NSWindow notification on the main thread.
    unsafe {
        NSNotificationCenter::defaultCenter()
            .postNotificationName_object(NSWindowDidMiniaturizeNotification, Some(&window))
    };
    assert_eq!(
        player.borrow().as_ref().unwrap().state(),
        State::Stopped,
        "no egui pass was run"
    );
    assert!(repaint.load(std::sync::atomic::Ordering::Relaxed));
    player.borrow_mut().as_mut().unwrap().play();
    assert!(!visibility.can_paint());
    assert_eq!(player.borrow().as_ref().unwrap().state(), State::Stopped);
    drop(visibility);
    println!("AppKit hidden window: notification stops without a UI pass, requests repaint, and early guard stops before painting: OK");
}
