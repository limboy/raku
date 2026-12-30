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

/// Hand the native keyboard back to GPUI whenever a child view drops it.
///
/// AppKit makes the window itself first responder when the view holding the
/// keyboard is hidden or removed, as when a browser tab closes while its page
/// has focus. The window swallows key and mouse-moved events, and a click does
/// not recover them because GPUI's view does not accept first responder on
/// click. GPUI cannot see any of this: its own focus moves on and the caret
/// blinks, but typing and hover stay dead.
pub fn keep_native_keyboard_in_gpui<T: 'static>(window: &Window, cx: &mut gpui::Context<T>) {
    let Some(view) = native_ns_view(window) else {
        return;
    };
    let Some(native_window) = view.window() else {
        return;
    };
    let executor = cx.foreground_executor().clone();
    let observer = first_responder::Observer::new(native_window, move |native_window| {
        if !first_responder::is_window_itself(native_window) {
            return;
        }
        // AppKit is still inside the responder change, possibly under a GPUI
        // update. Finish both first, then check that nothing else took it.
        let view = view.clone();
        executor
            .spawn(async move {
                if let Some(native_window) = view.window()
                    && first_responder::is_window_itself(&native_window)
                {
                    native_window.makeFirstResponder(Some(&view));
                }
            })
            .detach();
    });
    cx.on_release(move |_, _| drop(observer)).detach();
}

mod first_responder {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{NSResponder, NSWindow};
    use objc2_foundation::{
        NSDictionary, NSKeyValueChangeKey, NSKeyValueObservingOptions,
        NSObjectNSKeyValueObserverRegistration, NSString, ns_string,
    };

    pub(super) struct Ivars {
        window: Retained<NSWindow>,
        on_change: Box<dyn Fn(&NSWindow)>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        pub(super) struct Observer;

        /// `firstResponder` is documented as KVO-compliant.
        impl Observer {
            #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
            fn observe_value_for_key_path(
                &self,
                _key_path: Option<&NSString>,
                _of_object: Option<&AnyObject>,
                _change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
                _context: *mut c_void,
            ) {
                (self.ivars().on_change)(&self.ivars().window);
            }
        }

        unsafe impl NSObjectProtocol for Observer {}
    );

    impl Observer {
        pub(super) fn new(
            window: Retained<NSWindow>,
            on_change: impl Fn(&NSWindow) + 'static,
        ) -> Retained<Self> {
            let observer = Self::alloc(window.mtm()).set_ivars(Ivars {
                window,
                on_change: Box::new(on_change),
            });
            let observer: Retained<Self> = unsafe { msg_send![super(observer), init] };
            unsafe {
                observer
                    .ivars()
                    .window
                    .addObserver_forKeyPath_options_context(
                        &observer,
                        ns_string!("firstResponder"),
                        NSKeyValueObservingOptions::New,
                        null_mut(),
                    );
            }
            observer
        }
    }

    impl Drop for Observer {
        fn drop(&mut self) {
            unsafe {
                self.ivars()
                    .window
                    .removeObserver_forKeyPath(self, ns_string!("firstResponder"));
            }
        }
    }

    pub(super) fn is_window_itself(window: &NSWindow) -> bool {
        let window_responder: &NSResponder = window;
        window
            .firstResponder()
            .is_some_and(|responder| std::ptr::eq(&*responder, window_responder))
    }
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

/// Configure a GPUI `WindowKind::PopUp` panel as a floating Quick Entry panel
/// that appears over the active Space (including fullscreen apps) without
/// showing up in Mission Control or activating Raku's main window.
pub fn configure_quick_entry_window(window: &Window) {
    use objc2_app_kit::NSWindowCollectionBehavior;

    let Some(native_window) = native_ns_window(window) else {
        return;
    };
    // NSFloatingWindowLevel (= 3): floats above normal windows while keeping
    // system IME candidate windows and popovers above the panel.
    native_window.setLevel(3);
    native_window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Transient,
    );
    native_window.setHidesOnDeactivate(false);
    native_window.setHasShadow(true);
}

/// Move the Quick Entry window to the upper-third of the display that currently
/// contains the mouse cursor (falling back to the main screen).
pub fn reposition_quick_entry_window(window: &Window, width: f32, height: f32, top_ratio: f32) {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{MainThreadMarker, msg_send};
    use objc2_app_kit::NSEvent;
    use objc2_foundation::{NSArray, NSPoint, NSRect};

    let Some(_main_thread) = MainThreadMarker::new() else {
        return;
    };
    let Some(native_window) = native_ns_window(window) else {
        return;
    };
    let Some(ns_screen_class) = AnyClass::get(c"NSScreen") else {
        return;
    };
    let mouse = NSEvent::mouseLocation();
    let screens: Retained<NSArray<AnyObject>> = unsafe { msg_send![ns_screen_class, screens] };
    let mut target_screen: Option<Retained<AnyObject>> = None;
    for index in 0..screens.count() {
        let screen = screens.objectAtIndex(index);
        let frame: NSRect = unsafe { msg_send![&*screen, frame] };
        if mouse.x >= frame.origin.x
            && mouse.x < frame.origin.x + frame.size.width
            && mouse.y >= frame.origin.y
            && mouse.y < frame.origin.y + frame.size.height
        {
            target_screen = Some(screen);
            break;
        }
    }
    let target_screen = target_screen.or_else(|| unsafe { msg_send![ns_screen_class, mainScreen] });

    let Some(screen) = target_screen else {
        return;
    };
    let visible: NSRect = unsafe { msg_send![&*screen, visibleFrame] };
    let width = f64::from(width);
    let height = f64::from(height);
    let x = visible.origin.x + ((visible.size.width - width) * 0.5).max(0.0);
    // Cocoa coordinates place the origin at the bottom-left; position the top
    // edge `top_ratio` down from the top of the screen's visible frame.
    let top_y = visible.origin.y + visible.size.height - visible.size.height * f64::from(top_ratio);
    let max_y = (visible.origin.y + visible.size.height - height).max(visible.origin.y);
    let y = (top_y - height).clamp(visible.origin.y, max_y);
    native_window.setFrameOrigin(NSPoint::new(x, y));
}

/// Show the non-activating Quick Entry panel and make it key without raising
/// Raku's main window or deactivating the frontmost app.
pub fn show_quick_entry_window(window: &Window) {
    let Some(native_window) = native_ns_window(window) else {
        return;
    };
    native_window.orderFrontRegardless();
    native_window.makeKeyAndOrderFront(None);
}

/// Hide the Quick Entry panel. Because a non-activating `NSPanel` never
/// deactivates the user's other app, ordering it out hands keyboard focus back.
pub fn hide_quick_entry_window(window: &mut Window) {
    hide_window(window);
}

mod global_hotkey {
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    type OSStatus = i32;
    type EventTargetRef = *mut c_void;
    type EventHandlerCallRef = *mut c_void;
    type EventRef = *mut c_void;
    type EventHandlerRef = *mut c_void;
    type EventHotKeyRef = *mut c_void;

    const NO_ERR: OSStatus = 0;
    const EVENT_NOT_HANDLED_ERR: OSStatus = -9874;
    const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
    const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
    const K_EVENT_HOT_KEY_EXCLUSIVE: u32 = 1 << 0;
    const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
    const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
    const QUICK_ENTRY_SIGNATURE: u32 = u32::from_be_bytes(*b"RAKU");

    #[repr(C)]
    struct EventTypeSpec {
        event_class: u32,
        event_kind: u32,
    }

    #[repr(C)]
    struct EventHotKeyID {
        signature: u32,
        id: u32,
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn GetApplicationEventTarget() -> EventTargetRef;
        fn InstallEventHandler(
            in_target: EventTargetRef,
            in_handler: unsafe extern "C" fn(
                EventHandlerCallRef,
                EventRef,
                *mut c_void,
            ) -> OSStatus,
            in_num_types: usize,
            in_list: *const EventTypeSpec,
            in_user_data: *mut c_void,
            out_ref: *mut EventHandlerRef,
        ) -> OSStatus;
        fn GetEventParameter(
            in_event: EventRef,
            in_name: u32,
            in_desired_type: u32,
            out_actual_type: *mut u32,
            in_buffer_size: usize,
            out_actual_size: *mut usize,
            out_data: *mut c_void,
        ) -> OSStatus;
        fn RegisterEventHotKey(
            in_hot_key_code: u32,
            in_hot_key_modifiers: u32,
            in_hot_key_id: EventHotKeyID,
            in_target: EventTargetRef,
            in_options: u32,
            out_ref: *mut EventHotKeyRef,
        ) -> OSStatus;
        fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    }

    struct State {
        handler_installed: bool,
        hotkey_ref: usize,
        active_id: u32,
        next_id: u32,
        current_spec: Option<(u32, u32)>,
        callback: Option<Box<dyn Fn() + Send + Sync>>,
    }

    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(State {
                handler_installed: false,
                hotkey_ref: 0,
                active_id: 0,
                next_id: 1,
                current_spec: None,
                callback: None,
            })
        })
    }

    unsafe extern "C" fn hotkey_event_handler(
        _next_handler: EventHandlerCallRef,
        event: EventRef,
        _user_data: *mut c_void,
    ) -> OSStatus {
        let mut hotkey_id = EventHotKeyID {
            signature: 0,
            id: 0,
        };
        let status = unsafe {
            GetEventParameter(
                event,
                K_EVENT_PARAM_DIRECT_OBJECT,
                TYPE_EVENT_HOT_KEY_ID,
                std::ptr::null_mut(),
                std::mem::size_of::<EventHotKeyID>(),
                std::ptr::null_mut(),
                (&mut hotkey_id as *mut EventHotKeyID).cast::<c_void>(),
            )
        };
        if status != NO_ERR || hotkey_id.signature != QUICK_ENTRY_SIGNATURE {
            return EVENT_NOT_HANDLED_ERR;
        }
        if let Ok(guard) = state().lock()
            && guard.active_id != 0
            && hotkey_id.id == guard.active_id
            && let Some(callback) = guard.callback.as_ref()
        {
            callback();
            return NO_ERR;
        }
        EVENT_NOT_HANDLED_ERR
    }

    fn appkit_ready() -> bool {
        use objc2::MainThreadMarker;

        #[link(name = "AppKit", kind = "framework")]
        unsafe extern "C" {
            static NSApp: *const c_void;
        }

        MainThreadMarker::new().is_some() && !unsafe { NSApp.is_null() }
    }

    pub fn set_handler(handler: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut guard) = state().lock() {
            guard.callback = Some(Box::new(handler));
        }
    }

    pub fn register(spec: Option<(u32, u32)>) -> bool {
        if !appkit_ready() {
            return false;
        }
        let Ok(mut guard) = state().lock() else {
            return false;
        };
        if spec == guard.current_spec && (spec.is_none() || guard.hotkey_ref != 0) {
            return true;
        }
        let Some((key_code, modifiers)) = spec else {
            if guard.hotkey_ref != 0 {
                unsafe {
                    UnregisterEventHotKey(guard.hotkey_ref as EventHotKeyRef);
                }
                guard.hotkey_ref = 0;
                guard.active_id = 0;
            }
            guard.current_spec = None;
            return true;
        };
        unsafe {
            let target = GetApplicationEventTarget();
            if target.is_null() {
                return false;
            }
            if !guard.handler_installed {
                let event_type = EventTypeSpec {
                    event_class: K_EVENT_CLASS_KEYBOARD,
                    event_kind: K_EVENT_HOT_KEY_PRESSED,
                };
                let mut handler_ref: EventHandlerRef = std::ptr::null_mut();
                let status = InstallEventHandler(
                    target,
                    hotkey_event_handler,
                    1,
                    &event_type,
                    std::ptr::null_mut(),
                    &mut handler_ref,
                );
                if status != NO_ERR {
                    return false;
                }
                guard.handler_installed = true;
            }
            let new_id = guard.next_id;
            guard.next_id = guard.next_id.wrapping_add(1).max(1);
            // Register the replacement before releasing the existing hotkey so
            // a conflict keeps the previous shortcut active.
            let mut new_ref: EventHotKeyRef = std::ptr::null_mut();
            let status = RegisterEventHotKey(
                key_code,
                modifiers,
                EventHotKeyID {
                    signature: QUICK_ENTRY_SIGNATURE,
                    id: new_id,
                },
                target,
                K_EVENT_HOT_KEY_EXCLUSIVE,
                &mut new_ref,
            );
            if status == NO_ERR && !new_ref.is_null() {
                if guard.hotkey_ref != 0 {
                    UnregisterEventHotKey(guard.hotkey_ref as EventHotKeyRef);
                }
                guard.hotkey_ref = new_ref as usize;
                guard.active_id = new_id;
                guard.current_spec = Some((key_code, modifiers));
                true
            } else {
                false
            }
        }
    }
}

/// Install the callback fired when the global Quick Entry hotkey is pressed.
/// Keep the callback non-blocking (e.g. send on a channel).
pub fn set_quick_entry_hotkey_handler(handler: impl Fn() + Send + Sync + 'static) {
    global_hotkey::set_handler(handler);
}

/// Register (or unregister when `None`) the system-wide Quick Entry hotkey via
/// Carbon `RegisterEventHotKey` (no Accessibility permissions required).
pub fn register_quick_entry_hotkey(spec: Option<(u32, u32)>) -> bool {
    global_hotkey::register(spec)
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

/// Request to display the native macOS Look Up / dictionary definition popover.
#[derive(Clone)]
pub struct LookUpRequest {
    /// Text context passed to AppKit (`NSAttributedString`).
    pub text: String,
    /// Target UTF-16 range inside `text`. A zero-length range lets macOS
    /// auto-detect the word or phrase around that offset.
    pub target_utf16: std::ops::Range<usize>,
    /// Font size in points matching the rendered text.
    pub font_size: f32,
    /// Font family name matching the rendered text, when known.
    pub font_family: Option<String>,
    /// Maps an adjusted UTF-16 range inside `text` to the GPUI window-local
    /// baseline origin `(x, baseline_y)` of its first character.
    pub baseline_origin: std::rc::Rc<dyn Fn(std::ops::Range<usize>) -> gpui::Point<gpui::Pixels>>,
}

/// Convert a UTF-8 byte offset (clamped to a char boundary) into a UTF-16 code unit offset.
pub fn utf8_offset_to_utf16(text: &str, byte_offset: usize) -> usize {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    text[..clamped].encode_utf16().count()
}

/// Convert a UTF-16 code unit offset into a UTF-8 byte offset (clamped to `text.len()`).
pub fn utf16_offset_to_utf8(text: &str, utf16_offset: usize) -> usize {
    let mut utf16 = 0;
    for (byte_ix, ch) in text.char_indices() {
        let next_utf16 = utf16 + ch.len_utf16();
        if utf16_offset < next_utf16 {
            return byte_ix;
        }
        utf16 = next_utf16;
    }
    text.len()
}

fn native_ns_view(window: &Window) -> Option<objc2::rc::Retained<objc2_app_kit::NSView>> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSApp: *const std::ffi::c_void;
    }

    let _main_thread = MainThreadMarker::new()?;
    if unsafe { NSApp.is_null() } {
        return None;
    }
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: `ns_view` is a valid AppKit `NSView` owned by GPUI on the main thread.
    unsafe { objc2::rc::Retained::retain(handle.ns_view.cast::<NSView>().as_ptr()) }
}

type QuickLookResolver =
    dyn Fn(gpui::Point<gpui::Pixels>, &mut Window, &mut gpui::App) -> Option<LookUpRequest>;

struct QuickLookEntry {
    window_cx: gpui::AsyncWindowContext,
    resolver: std::rc::Rc<QuickLookResolver>,
}

impl Clone for QuickLookEntry {
    fn clone(&self) -> Self {
        Self {
            window_cx: self.window_cx.clone(),
            resolver: self.resolver.clone(),
        }
    }
}

std::thread_local! {
    static QUICK_LOOK_HANDLERS: std::cell::RefCell<std::collections::HashMap<usize, QuickLookEntry>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static LAST_QUICK_LOOK_AT: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// Show the native macOS Look Up overlay / dictionary popup for `request`.
pub fn show_definition(window: &Window, request: LookUpRequest) {
    let Some(ns_view) = native_ns_view(window) else {
        return;
    };
    show_definition_on_view(&ns_view, request);
}

fn resolve_ns_font(family: Option<&str>, size: f64) -> objc2::rc::Retained<objc2_app_kit::NSFont> {
    use objc2_app_kit::NSFont;
    use objc2_foundation::NSString;

    let normalized = family.map(|name| {
        if name == "JetBrains Mono Small" {
            "JetBrains Mono"
        } else {
            name
        }
    });
    if let Some(name) = normalized
        && !name.is_empty()
        && name != ".SystemUIFont"
        && name != ".AppleSystemUIFont"
    {
        if let Some(font) = NSFont::fontWithName_size(&NSString::from_str(name), size) {
            return font;
        }
        if (name.contains("Mono")
            || name.contains("Code")
            || name.contains("Menlo")
            || name.contains("Courier"))
            && let Some(font) = NSFont::userFixedPitchFontOfSize(size)
        {
            return font;
        }
    }
    NSFont::systemFontOfSize(size)
}

fn show_definition_on_view(ns_view: &objc2_app_kit::NSView, request: LookUpRequest) {
    use block2::RcBlock;
    use objc2::AnyThread;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::NSFontAttributeName;
    use objc2_foundation::{
        NSAttributedString, NSDictionary, NSNotFound, NSPoint, NSRange, NSString,
    };

    let ns_string = NSString::from_str(&request.text);
    let total_utf16 = ns_string.length();
    if total_utf16 == 0 {
        return;
    }
    let start = request.target_utf16.start.min(total_utf16);
    let end = request.target_utf16.end.clamp(start, total_utf16);
    let target_range = NSRange::new(start, end - start);

    let ns_font = resolve_ns_font(
        request.font_family.as_deref(),
        f64::from(request.font_size.max(9.0)),
    );
    let font_key = unsafe { NSFontAttributeName };
    let font_obj: &AnyObject = ns_font.as_ref();
    let attrs = NSDictionary::from_slices(&[font_key], &[font_obj]);
    let attr_string = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_string,
            Some(&attrs),
        )
    };

    let view_height = ns_view.bounds().size.height;
    let baseline_origin = request.baseline_origin;
    let origin_provider = RcBlock::new(move |adjusted: NSRange| -> NSPoint {
        let adjusted_range = if adjusted.location == NSNotFound as usize {
            start..end
        } else {
            let s = adjusted.location.min(total_utf16);
            let e = s.saturating_add(adjusted.length).min(total_utf16);
            s..e
        };
        let gpui_point = baseline_origin(adjusted_range);
        NSPoint::new(
            f64::from(f32::from(gpui_point.x)),
            view_height - f64::from(f32::from(gpui_point.y)),
        )
    });

    unsafe {
        ns_view.showDefinitionForAttributedString_range_options_baselineOriginProvider(
            Some(&attr_string),
            target_range,
            None,
            Some(&*origin_provider),
        );
    }
}

/// Register a window-level handler for macOS Quick Look / Look Up gestures
/// (such as trackpad 3-finger tap) on the native GPUI view.
pub fn install_quick_look_handler(
    window: &Window,
    cx: &gpui::App,
    resolver: impl Fn(gpui::Point<gpui::Pixels>, &mut Window, &mut gpui::App) -> Option<LookUpRequest>
    + 'static,
) {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use std::sync::Once;

    let Some(ns_view) = native_ns_view(window) else {
        return;
    };

    unsafe extern "C-unwind" fn quick_look_with_event(
        this: *mut AnyObject,
        _sel: Sel,
        event: *mut objc2_app_kit::NSEvent,
    ) {
        use objc2::ClassType;
        use objc2_app_kit::NSView;

        if this.is_null() || event.is_null() {
            return;
        }
        let view_key = this as usize;
        let entry = QUICK_LOOK_HANDLERS.with(|handlers| handlers.borrow().get(&view_key).cloned());
        let ns_view = unsafe { &*(this as *const NSView) };
        let ns_event = unsafe { &*event };

        if let Some(mut entry) = entry {
            let loc_in_window = ns_event.locationInWindow();
            let loc_in_view = ns_view.convertPoint_fromView(loc_in_window, None);
            let bounds = ns_view.bounds();
            let gpui_point = gpui::point(
                gpui::px(loc_in_view.x as f32),
                gpui::px((bounds.size.height - loc_in_view.y) as f32),
            );
            match entry
                .window_cx
                .update(|window, cx| (entry.resolver)(gpui_point, window, cx))
            {
                Ok(Some(request)) => {
                    LAST_QUICK_LOOK_AT.with(|at| at.set(Some(std::time::Instant::now())));
                    show_definition_on_view(ns_view, request);
                    return;
                }
                Ok(None) => {}
                Err(_) => {
                    QUICK_LOOK_HANDLERS.with(|handlers| {
                        handlers.borrow_mut().remove(&view_key);
                    });
                }
            }
        }

        unsafe {
            let _: () =
                objc2::msg_send![super(&*this, NSView::class()), quickLookWithEvent: ns_event];
        }
    }

    static REGISTER_QUICK_LOOK: Once = Once::new();
    REGISTER_QUICK_LOOK.call_once(|| unsafe {
        let cls = objc2::ffi::object_getClass(Retained::as_ptr(&ns_view).cast()) as *mut AnyClass;
        if !cls.is_null() {
            let imp: Imp = std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut objc2_app_kit::NSEvent),
                Imp,
            >(quick_look_with_event);
            let _ = objc2::ffi::class_addMethod(
                cls,
                objc2::sel!(quickLookWithEvent:),
                imp,
                c"v@:@".as_ptr(),
            );
        }
    });

    let view_key = Retained::as_ptr(&ns_view) as usize;
    let entry = QuickLookEntry {
        window_cx: window.to_async(cx),
        resolver: std::rc::Rc::new(resolver),
    };
    QUICK_LOOK_HANDLERS.with(|handlers| {
        handlers.borrow_mut().insert(view_key, entry);
    });
}

/// Release the per-view resolver when a secondary window goes away.
pub fn remove_quick_look_handler(window: gpui::AnyWindowHandle) {
    QUICK_LOOK_HANDLERS.with(|handlers| {
        handlers
            .borrow_mut()
            .retain(|_, entry| entry.window_cx.window_handle() != window);
    });
}

/// True when `quickLookWithEvent:` just handled a Look Up gesture, avoiding
/// duplicate triggers from `MousePressureEvent` during a Force Click.
pub fn recently_handled_quick_look() -> bool {
    LAST_QUICK_LOOK_AT.with(|at| {
        at.get()
            .is_some_and(|instant| instant.elapsed() < std::time::Duration::from_millis(300))
    })
}

/// True when macOS trackpad preferences permit Force Click Look Up.
pub fn force_click_look_up_enabled() -> bool {
    use objc2_foundation::{NSNumber, NSString, NSUserDefaults};

    let defaults = NSUserDefaults::standardUserDefaults();
    let force_click_key = NSString::from_str("com.apple.trackpad.forceClick");
    if let Some(val) = defaults.objectForKey(&force_click_key)
        && let Some(num) = val.downcast_ref::<NSNumber>()
        && !num.boolValue()
    {
        return false;
    }

    let tap_key = NSString::from_str("TrackpadThreeFingerTapGesture");
    for domain_name in [
        "com.apple.AppleMultitouchTrackpad",
        "com.apple.driver.AppleBluetoothMultitouch.trackpad",
    ] {
        let domain_ns = NSString::from_str(domain_name);
        if let Some(domain) = defaults.persistentDomainForName(&domain_ns)
            && let Some(val) = domain.objectForKey(&tap_key)
            && let Some(num) = val.downcast_ref::<NSNumber>()
            && num.integerValue() == 2
        {
            return false;
        }
    }
    true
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
