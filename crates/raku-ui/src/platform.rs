use gpui::Window;

pub fn show_about_panel() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;

    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    NSApplication::sharedApplication(main_thread).orderFrontStandardAboutPanel(None);
}

/// Register embedded font data with CoreText at process scope. GPUI's
/// `add_fonts` only feeds its private font-kit source, which CoreText cascade
/// matching cannot see — and it refuses symbols-only faces outright (fonts
/// with no 'm' glyph). Fonts referenced through `FontFallbacks` therefore
/// must be registered here instead.
pub fn register_fonts_with_coretext(fonts: &[&'static [u8]]) -> anyhow::Result<()> {
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const u8,
            size: usize,
            release_callback: *const c_void,
        ) -> *mut c_void;
        fn CGFontCreateWithDataProvider(provider: *mut c_void) -> *mut c_void;
        fn CGDataProviderRelease(provider: *mut c_void);
        fn CGFontRelease(font: *mut c_void);
    }
    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontManagerRegisterGraphicsFont(font: *mut c_void, error: *mut *mut c_void) -> bool;
    }

    for (index, data) in fonts.iter().enumerate() {
        unsafe {
            let provider = CGDataProviderCreateWithData(
                std::ptr::null_mut(),
                data.as_ptr(),
                data.len(),
                std::ptr::null(),
            );
            anyhow::ensure!(!provider.is_null(), "font {index}: not a readable buffer");
            let font = CGFontCreateWithDataProvider(provider);
            CGDataProviderRelease(provider);
            anyhow::ensure!(!font.is_null(), "font {index}: not a valid font");
            let registered = CTFontManagerRegisterGraphicsFont(font, std::ptr::null_mut());
            CGFontRelease(font);
            anyhow::ensure!(registered, "font {index}: CoreText registration failed");
        }
    }
    Ok(())
}

pub fn init_reduce_motion(cx: &mut gpui::App) {
    use objc2_app_kit::NSWorkspace;

    cx.set_reduce_motion(NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion());
}

/// Deliver an audible macOS notification. GPUI owns the notification-center
/// delegate (and therefore click responses); Raku only supplies content here
/// because GPUI's generic payload does not currently expose a sound field.
pub fn show_task_notification(tag: &str, title: &str, body: &str) {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle, NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
        UNNotificationSound, UNUserNotificationCenter,
    };

    // UserNotifications raises an Objective-C exception for an executable
    // outside an application bundle, including unit tests and `cargo run`.
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        return;
    }

    let tag = tag.to_owned();
    let title = title.to_owned();
    let body = body.to_owned();
    let authorization = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if !granted.as_bool() {
            return;
        }

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&title));
        content.setBody(&NSString::from_str(&body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));

        // A nil trigger delivers immediately. The stable task tag replaces an
        // older completion banner for the same task and comes back on click.
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&tag),
            &content,
            None,
        );
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, None);
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &authorization,
        );
}

/// Select `path` in Finder.
pub fn reveal_in_file_manager(path: &std::path::Path, cx: &gpui::App) {
    cx.reveal_path(path);
}

pub fn reveal_label() -> String {
    tr!("common.reveal_in_finder")
}

/// Open `path` with its default application — a document in its editor.
pub fn open_with_default_app(path: &std::path::Path, cx: &gpui::App) {
    cx.open_with_system(path);
}

/// Keep Raku's single main window alive when the user closes it. This preserves
/// the current session and lets a Dock activation reveal the same GPUI window.
pub fn configure_main_window_close_behavior(window: &Window, cx: &gpui::App) {
    window.on_window_should_close(cx, |window, _| {
        hide_window(window);
        false
    });
}

/// GPUI enables mouse-moved delivery for normal AppKit windows even when
/// they are inactive. Keep hover tracking confined to the key window.
pub fn configure_window_mouse_tracking<T: 'static>(window: &mut Window, cx: &mut gpui::Context<T>) {
    sync_window_mouse_tracking(window, cx);
    // GPUI emits this on activation changes too, after re-reading the native
    // pointer position. Clear that position after the update has completed.
    cx.observe_window_bounds(window, |_, window, cx| {
        sync_window_mouse_tracking(window, cx);
    })
    .detach();
}

fn native_ns_window(window: &Window) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSApp: *const std::ffi::c_void;
    }

    let _main_thread = MainThreadMarker::new()?;
    // GPUI's `TestPlatform` does not initialize AppKit (`NSApp` stays null),
    // whereas `MacPlatform`/`MacWindow` always initialize it on the main thread.
    // Checking `NSApp` prevents `HasWindowHandle::window_handle` from hitting
    // `TestWindow`'s `unimplemented!()` panic across crate boundaries.
    if unsafe { NSApp.is_null() } {
        return None;
    }

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };

    // The view and window belong to GPUI; access is confined to AppKit's
    // main thread.
    unsafe { handle.ns_view.cast::<NSView>().as_ref().window() }
}

fn sync_window_mouse_tracking(window: &Window, cx: &mut gpui::App) {
    // This does not affect clicks, scrolling, or dragging.
    if let Some(native_window) = native_ns_window(window) {
        native_window.setAcceptsMouseMovedEvents(window.is_window_active());
    }

    if !window.is_window_active() {
        // Defer dispatch so hover listeners can update their entities without
        // re-entering the entity observing this window. A move outside clears
        // hover styles, on_hover state, and pending/visible tooltips together.
        // Keyboard modality already suppresses hover; preserve it so returning
        // via the keyboard keeps focus-visible styling.
        window.defer(cx, |window, cx| {
            if !window.is_window_active() {
                let event = if window.last_input_was_keyboard() {
                    gpui::PlatformInput::MouseExited(gpui::MouseExitEvent {
                        position: window.mouse_position(),
                        modifiers: window.modifiers(),
                        ..Default::default()
                    })
                } else {
                    gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                        position: gpui::point(gpui::px(-1.0), gpui::px(-1.0)),
                        modifiers: window.modifiers(),
                        ..Default::default()
                    })
                };
                window.dispatch_event(event, cx);
            }
        });
    }
}

pub fn hide_window(window: &mut Window) {
    // orderOut hides without triggering GPUI's close callback.
    if let Some(native_window) = native_ns_window(window) {
        native_window.orderOut(None);
    }
}

pub fn start_window_move(window: &Window) {
    window.start_window_move();
}

/// Respect the user's titlebar double-click preference.
pub fn titlebar_double_click(window: &Window) {
    window.titlebar_double_click();
}

/// Follow macOS when `dark` is `None`, otherwise force the native titlebar,
/// traffic lights, menus, and vibrancy to the selected appearance.
pub fn set_window_appearance(window: &Window, dark: Option<bool>) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    };

    let Some(native_window) = native_ns_window(window) else {
        return;
    };
    let appearance = dark.and_then(|dark| {
        NSAppearance::appearanceNamed(unsafe {
            if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            }
        })
    });
    native_window.setAppearance(appearance.as_deref());
}

#[cfg(test)]
mod mouse_tracking_tests {
    use super::configure_window_mouse_tracking;
    use gpui::{
        Context, IntoElement, Modifiers, Render, TestAppContext, div, point, prelude::*, px,
    };
    use std::{cell::Cell, rc::Rc, time::Duration};

    struct HoverTarget {
        hovered: Rc<Cell<bool>>,
        tooltips_built: Rc<Cell<usize>>,
    }

    struct EmptyTooltip;

    impl Render for EmptyTooltip {
        fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size(px(16.0))
        }
    }

    impl Render for HoverTarget {
        fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
            let hovered = self.hovered.clone();
            let tooltips_built = self.tooltips_built.clone();
            div().size_full().child(
                div()
                    .id("hover-target")
                    .size(px(100.0))
                    .on_hover(move |value, _, _| hovered.set(*value))
                    .tooltip(move |_, cx| {
                        tooltips_built.set(tooltips_built.get() + 1);
                        cx.new(|_| EmptyTooltip).into()
                    }),
            )
        }
    }

    #[gpui::test]
    fn deactivation_clears_hover_and_cancels_pending_tooltips(cx: &mut TestAppContext) {
        let hovered = Rc::new(Cell::new(false));
        let tooltips_built = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|window, cx| {
            configure_window_mouse_tracking(window, cx);
            HoverTarget {
                hovered: hovered.clone(),
                tooltips_built: tooltips_built.clone(),
            }
        });
        cx.update(|window, _| window.activate_window());
        cx.simulate_mouse_move(point(px(10.0), px(10.0)), None, Modifiers::none());
        assert!(hovered.get());

        cx.deactivate_window();
        assert!(!hovered.get(), "losing activation must end the hover");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(tooltips_built.get(), 0);

        cx.update(|window, _| window.activate_window());
        cx.simulate_mouse_move(point(px(10.0), px(10.0)), None, Modifiers::none());
        assert!(hovered.get(), "hover must work again after activation");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(tooltips_built.get(), 1);
    }

    #[gpui::test]
    fn deactivation_preserves_keyboard_input_modality(cx: &mut TestAppContext) {
        let hovered = Rc::new(Cell::new(false));
        let (_, cx) = cx.add_window_view(|window, cx| {
            configure_window_mouse_tracking(window, cx);
            HoverTarget {
                hovered: hovered.clone(),
                tooltips_built: Rc::new(Cell::new(0)),
            }
        });
        cx.update(|window, _| window.activate_window());
        cx.simulate_mouse_move(point(px(10.0), px(10.0)), None, Modifiers::none());
        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| window.last_input_was_keyboard()));

        cx.deactivate_window();
        assert!(!hovered.get());
        assert!(cx.update(|window, _| window.last_input_was_keyboard()));
    }
}
