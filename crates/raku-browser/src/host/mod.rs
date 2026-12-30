pub mod navigation;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use block2::RcBlock;
use gpui::{Bounds, Pixels};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSAutoresizingMaskOptions, NSEvent, NSEventType, NSView, NSWindow,
    NSWindowOrderingMode,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    MainThreadMarker, NSDictionary, NSError, NSKeyValueChangeKey, NSKeyValueObservingOptions,
    NSNumber, NSObjectNSKeyValueCoding, NSObjectNSKeyValueObserverRegistration, NSObjectProtocol,
    NSProcessInfo, NSString, NSURL, NSURLRequest, ns_string,
};
use objc2_web_kit::{
    WKContentWorld, WKInactiveSchedulingPolicy, WKNavigationActionPolicy,
    WKNavigationResponsePolicy, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWebsiteDataStore,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub(super) use navigation::{
    LoadObserver, NavigationActionInfo, NavigationError, NavigationLifecycle,
    NavigationResponseInfo, RakuDownloadDelegate, RakuNavigationDelegate, RakuUIDelegate,
};

/// Mirror Safari's UA so sites serve the webview their real desktop build.
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JsWorld {
    DefaultClient,
    Page,
}

pub(super) struct RakuWebViewIvars {
    accept_first_mouse: Bool,
}

define_class!(
    #[unsafe(super(WKWebView))]
    #[ivars = RakuWebViewIvars]
    pub(super) struct RakuWebView;

    impl RakuWebView {
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, _event: &NSEvent) -> Bool {
            // Child WKWebViews otherwise claim Cmd+L, Cmd+R, Cmd+[, Cmd+C, etc.
            // before GPUI's keybindings see them.
            Bool::NO
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accept_first_mouse(&self, _event: &NSEvent) -> Bool {
            self.ivars().accept_first_mouse
        }
    }

    unsafe impl NSObjectProtocol for RakuWebView {}
);

/// Keep a page's own scripts from taking the keyboard.
///
/// WebKit makes the webview first responder whenever a page focuses an
/// element, so an agent's click, an `autofocus` field, or a timer would pull
/// the keyboard out of the composer mid-word. This WebKit switch drops only
/// those requests: a real click and [`WebviewHost::focus`] still work, and
/// GPUI's view never resigns, which would break off an IME composition.
fn ignore_page_focus_requests(wk: &WKWebView) {
    // Private API, so tolerate its absence.
    if wk.respondsToSelector(sel!(_setShouldSuppressFirstResponderChanges:)) {
        let () = unsafe { msg_send![wk, _setShouldSuppressFirstResponderChanges: true] };
    }
}

/// Whether AppKit is currently dispatching (or just dispatched) a user input
/// event targeted at `wk` itself — never trusting clicks outside the webview
/// (such as clicking "Approve" in GPUI).
pub(super) fn recent_user_gesture_in_webview(wk: &WKWebView) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return false;
    };
    if NSProcessInfo::processInfo().systemUptime() - event.timestamp() >= 0.5 {
        return false;
    }
    let Some(wk_window) = wk.window() else {
        return false;
    };
    let Some(event_window) = event.window(mtm) else {
        return false;
    };
    if Retained::as_ptr(&wk_window) != Retained::as_ptr(&event_window) {
        return false;
    }
    match event.r#type() {
        NSEventType::LeftMouseDown
        | NSEventType::LeftMouseUp
        | NSEventType::RightMouseDown
        | NSEventType::OtherMouseDown => {
            let loc = event.locationInWindow();
            let hit = wk.convertPoint_fromView(loc, None);
            let bounds = wk.bounds();
            hit.x >= bounds.origin.x
                && hit.y >= bounds.origin.y
                && hit.x <= bounds.origin.x + bounds.size.width
                && hit.y <= bounds.origin.y + bounds.size.height
        }
        NSEventType::KeyDown => wk_window.firstResponder().is_some_and(|responder| {
            responder
                .downcast_ref::<NSView>()
                .is_some_and(|view| view.isDescendantOf(wk))
        }),
        _ => false,
    }
}

pub(super) struct ResponderObserverIvars {
    window: Retained<NSWindow>,
    wk: Retained<WKWebView>,
    handler: Box<dyn Fn(bool)>,
}

define_class!(
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ResponderObserverIvars]
    pub(super) struct ResponderObserver;

    /// NSKeyValueObserving: the window's `firstResponder` is documented
    /// KVO-compliant, and observing it is the only push signal for native
    /// focus moves — the webview taking or losing the keyboard produces
    /// no GPUI event at all.
    impl ResponderObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value_for_key_path(
            &self,
            key_path: Option<&NSString>,
            _of_object: Option<&AnyObject>,
            _change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            if key_path.is_some_and(|path| path.isEqualToString(ns_string!("firstResponder"))) {
                let gesture = recent_user_gesture_in_webview(&self.ivars().wk);
                (self.ivars().handler)(gesture);
            }
        }
    }

    unsafe impl NSObjectProtocol for ResponderObserver {}
);

impl ResponderObserver {
    fn new(
        window: Retained<NSWindow>,
        wk: Retained<WKWebView>,
        handler: Box<dyn Fn(bool)>,
    ) -> Retained<Self> {
        let mtm = window.mtm();
        let observer = Self::alloc(mtm).set_ivars(ResponderObserverIvars {
            window,
            wk,
            handler,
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

impl Drop for ResponderObserver {
    fn drop(&mut self) {
        unsafe {
            self.ivars()
                .window
                .removeObserver_forKeyPath(self, ns_string!("firstResponder"));
        }
    }
}

/// Native callbacks the host forwards to the surface.
pub(super) struct HostCallbacks {
    pub on_responder_change: Box<dyn Fn(bool)>,
    pub on_kvo_change: Box<dyn Fn(&str)>,
    pub on_action: Box<dyn Fn(NavigationActionInfo) -> WKNavigationActionPolicy>,
    pub on_response: Box<dyn Fn(NavigationResponseInfo) -> WKNavigationResponsePolicy>,
    pub on_lifecycle: Box<dyn Fn(NavigationLifecycle, Option<String>, Option<usize>)>,
    pub on_navigation_failed: Box<dyn Fn(NavigationError)>,
    pub on_new_window: Box<dyn Fn(String, bool)>,
    pub on_download_started: Box<dyn Fn(&str, &str) -> Option<PathBuf>>,
    pub on_download_completed: Box<dyn Fn(&str, Option<PathBuf>, bool)>,
}

pub(super) struct WebviewHostConfig {
    pub data_store: Option<Retained<WKWebsiteDataStore>>,
    pub is_agent_owned: bool,
    pub initial_offscreen_bounds: Option<(f64, f64)>,
    pub page_capture_script: Option<String>,
    pub inspector_script: Option<String>,
}

/// Direct `WKWebView` host plus deduplication state, so per-frame syncs only
/// call into AppKit when geometry or visibility actually changed.
pub(super) struct WebviewHost {
    wk: Retained<RakuWebView>,
    parent_view: Retained<NSView>,
    last_bounds: Cell<Option<(i32, i32, i32, i32)>>,
    visible: Cell<bool>,
    _responder_observer: Option<Retained<ResponderObserver>>,
    _load_observer: Retained<LoadObserver>,
    _navigation_delegate: Retained<RakuNavigationDelegate>,
    _ui_delegate: Retained<RakuUIDelegate>,
    _download_delegate: Retained<RakuDownloadDelegate>,
}

impl WebviewHost {
    pub fn new(
        window: &mut gpui::Window,
        config_opts: WebviewHostConfig,
        callbacks: HostCallbacks,
    ) -> anyhow::Result<Self> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| anyhow::anyhow!("WKWebView must be created on the main thread"))?;
        let raw_handle = window
            .window_handle()
            .map_err(|err| anyhow::anyhow!("window handle unavailable: {err:?}"))?
            .as_raw();
        let parent_view_ptr = match raw_handle {
            RawWindowHandle::AppKit(handle) => handle.ns_view.as_ptr() as *mut NSView,
            _ => anyhow::bail!("unsupported window handle for macOS WKWebView"),
        };
        let parent_view = unsafe { (&*parent_view_ptr).retain() };

        let config = unsafe { WKWebViewConfiguration::new(mtm) };
        if let Some(store) = config_opts.data_store {
            unsafe { config.setWebsiteDataStore(&store) };
        }

        let prefs = unsafe { config.preferences() };
        let yes = NSNumber::numberWithBool(true);
        unsafe {
            prefs.setTabFocusesLinks(true);
            prefs.setElementFullscreenEnabled(true);
            prefs.setValue_forKey(
                Some(&yes),
                ns_string!("allowsPictureInPictureMediaPlayback"),
            );
            prefs.setValue_forKey(Some(&yes), ns_string!("developerExtrasEnabled"));
            let os_major = NSProcessInfo::processInfo()
                .operatingSystemVersion()
                .majorVersion;
            if os_major >= 14 && config_opts.is_agent_owned {
                prefs.setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
            }
        }

        let user_content = unsafe { config.userContentController() };
        if let Some(page_script) = config_opts.page_capture_script {
            unsafe {
                let world = WKContentWorld::pageWorld(mtm);
                let script =
                    WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(&page_script),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        true,
                        &world,
                    );
                user_content.addUserScript(&script);
            }
        }
        if let Some(inspector_script) = config_opts.inspector_script {
            unsafe {
                let world = WKContentWorld::defaultClientWorld(mtm);
                let script =
                    WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(&inspector_script),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        true,
                        &world,
                    );
                user_content.addUserScript(&script);
            }
        }

        let (init_w, init_h) = config_opts.initial_offscreen_bounds.unwrap_or((0.0, 0.0));
        let init_frame = CGRect {
            origin: window_position(&parent_view, 0.0, 0.0, init_h),
            size: CGSize::new(init_w, init_h),
        };

        let wk_alloc = RakuWebView::alloc(mtm).set_ivars(RakuWebViewIvars {
            accept_first_mouse: Bool::YES,
        });
        let wk: Retained<RakuWebView> = unsafe {
            msg_send![super(wk_alloc), initWithFrame: init_frame, configuration: &*config]
        };

        unsafe {
            wk.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
            wk.setAllowsBackForwardNavigationGestures(false);
            wk.setAllowsLinkPreview(true);
            wk.setCustomUserAgent(Some(&NSString::from_str(USER_AGENT)));
            if wk.respondsToSelector(sel!(setInspectable:)) {
                wk.setInspectable(true);
            }
            wk.setHidden(true);
        }
        ignore_page_focus_requests(&wk);

        let download_delegate = RakuDownloadDelegate::new(
            mtm,
            callbacks.on_download_started,
            callbacks.on_download_completed,
        );
        let navigation_delegate = RakuNavigationDelegate::new(
            mtm,
            download_delegate.clone(),
            callbacks.on_action,
            callbacks.on_response,
            callbacks.on_lifecycle,
            callbacks.on_navigation_failed,
        );
        let ui_delegate =
            RakuUIDelegate::new(mtm, config_opts.is_agent_owned, callbacks.on_new_window);

        unsafe {
            wk.setNavigationDelegate(Some(ProtocolObject::from_ref(&*navigation_delegate)));
            wk.setUIDelegate(Some(ProtocolObject::from_ref(&*ui_delegate)));
        }

        parent_view.addSubview(&wk);
        lower_below_scene_overlay(&wk);

        let wk_super: Retained<WKWebView> = Retained::into_super(wk.clone());
        let responder_observer = wk_super.window().map(|ns_window| {
            ResponderObserver::new(ns_window, wk_super.clone(), callbacks.on_responder_change)
        });
        let load_observer = LoadObserver::new(wk_super, callbacks.on_kvo_change);

        Ok(Self {
            wk,
            parent_view,
            last_bounds: Cell::new(None),
            visible: Cell::new(false),
            _responder_observer: responder_observer,
            _load_observer: load_observer,
            _navigation_delegate: navigation_delegate,
            _ui_delegate: ui_delegate,
            _download_delegate: download_delegate,
        })
    }

    pub fn wk(&self) -> &WKWebView {
        &self.wk
    }

    pub fn ns_view(&self) -> &NSView {
        &self.wk
    }

    pub fn is_loading(&self) -> bool {
        unsafe { self.wk.isLoading() }
    }

    pub fn can_go_back(&self) -> bool {
        unsafe { self.wk.canGoBack() }
    }

    pub fn can_go_forward(&self) -> bool {
        unsafe { self.wk.canGoForward() }
    }

    /// The last committed page's URL. After a provisional failure WebKit
    /// falls back to it; `None` if nothing has committed yet.
    pub fn committed_url(&self) -> Option<String> {
        unsafe { self.wk.URL() }
            .and_then(|url| url.absoluteString())
            .map(|url| url.to_string())
    }

    pub fn current_title(&self) -> Option<String> {
        unsafe { self.wk.title() }.map(|title| title.to_string())
    }

    pub fn go_back(&self) -> Option<usize> {
        unsafe { self.wk.goBack() }.map(|nav| Retained::as_ptr(&nav) as usize)
    }

    pub fn go_forward(&self) -> Option<usize> {
        unsafe { self.wk.goForward() }.map(|nav| Retained::as_ptr(&nav) as usize)
    }

    pub fn reload(&self) -> Option<usize> {
        unsafe { self.wk.reload() }.map(|nav| Retained::as_ptr(&nav) as usize)
    }

    pub fn reload_from_origin(&self) -> Option<usize> {
        unsafe { self.wk.reloadFromOrigin() }.map(|nav| Retained::as_ptr(&nav) as usize)
    }

    pub fn stop_loading(&self) {
        unsafe { self.wk.stopLoading() };
    }

    pub fn load_url(&self, url: &str) -> (bool, Option<usize>) {
        let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            return (false, None);
        };
        let request = NSURLRequest::requestWithURL(&ns_url);
        let nav_id =
            unsafe { self.wk.loadRequest(&request) }.map(|nav| Retained::as_ptr(&nav) as usize);
        (true, nav_id)
    }

    pub fn focus(&self) {
        if let Some(window) = self.wk.window() {
            window.makeFirstResponder(Some(&self.wk));
        }
    }

    pub fn focus_parent(&self) {
        if let Some(window) = self.wk.window() {
            window.makeFirstResponder(Some(&self.parent_view));
        }
    }

    pub fn open_devtools(&self) {
        unsafe {
            let tool: Retained<AnyObject> = msg_send![&self.wk, _inspector];
            let () = msg_send![&tool, show];
        }
    }

    pub fn close_devtools(&self) {
        unsafe {
            let tool: Retained<AnyObject> = msg_send![&self.wk, _inspector];
            let () = msg_send![&tool, close];
        }
    }

    pub fn is_devtools_open(&self) -> bool {
        unsafe {
            let tool: Retained<AnyObject> = msg_send![&self.wk, _inspector];
            let is_visible: bool = msg_send![&tool, isVisible];
            is_visible
        }
    }

    /// GPUI window coordinates are top-left-origin logical points. Round each
    /// edge (not origin + size) so every side stays within half a point of
    /// the layout rect, and deduplicate on the rounded rect so per-frame syncs
    /// are free.
    pub fn sync_bounds(&self, bounds: Bounds<Pixels>) {
        let left = f32::from(bounds.origin.x).round() as i32;
        let top = f32::from(bounds.origin.y).round() as i32;
        let right = f32::from(bounds.origin.x + bounds.size.width).round() as i32;
        let bottom = f32::from(bounds.origin.y + bounds.size.height).round() as i32;
        if self.last_bounds.get() == Some((left, top, right, bottom)) {
            return;
        }
        self.last_bounds.set(Some((left, top, right, bottom)));
        let width = f64::from((right - left).max(0));
        let height = f64::from((bottom - top).max(0));
        let frame = CGRect {
            origin: window_position(&self.parent_view, f64::from(left), f64::from(top), height),
            size: CGSize::new(width, height),
        };
        self.wk.setFrame(frame);
    }

    pub fn set_visible(&self, visible: bool) {
        if self.visible.get() == visible {
            return;
        }
        self.visible.set(visible);
        self.wk.setHidden(!visible);
    }

    /// Whether the native first responder is the webview (or one of its
    /// internal views) — i.e. plain keystrokes currently go to the page,
    /// not to GPUI.
    pub fn native_focus_within(&self) -> bool {
        let view = self.ns_view();
        let Some(window) = view.window() else {
            return false;
        };
        window.firstResponder().is_some_and(|responder| {
            responder
                .downcast_ref::<NSView>()
                .is_some_and(|responder| responder.isDescendantOf(view))
        })
    }

    pub fn load_local_file(&self, file_path: &Path, read_access_dir: &Path) {
        // The `isDirectory:` constructors take the answer instead of
        // stat-ing the path, so these loads do no filesystem I/O on the
        // UI thread that requests them.
        let file_url = NSURL::fileURLWithPath_isDirectory(
            &NSString::from_str(&file_path.to_string_lossy()),
            false,
        );
        let read_url = NSURL::fileURLWithPath_isDirectory(
            &NSString::from_str(&read_access_dir.to_string_lossy()),
            true,
        );
        unsafe {
            let _ = self
                .wk
                .loadFileURL_allowingReadAccessToURL(&file_url, &read_url);
        }
    }

    pub fn load_html_string(&self, html: &str, base_dir: Option<&Path>) {
        let html = NSString::from_str(html);
        let base_url = base_dir.map(|dir| {
            NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true)
        });
        unsafe {
            let _ = self.wk.loadHTMLString_baseURL(&html, base_url.as_deref());
        }
    }

    pub fn call_async_js(
        &self,
        world: JsWorld,
        function_body: &str,
        input_json: Option<&str>,
        on_done: impl FnOnce(Result<Option<String>, String>) + 'static,
    ) {
        let Some(mtm) = MainThreadMarker::new() else {
            on_done(Err("not on main thread".into()));
            return;
        };
        let content_world = unsafe {
            match world {
                JsWorld::DefaultClient => WKContentWorld::defaultClientWorld(mtm),
                JsWorld::Page => WKContentWorld::pageWorld(mtm),
            }
        };
        let dict = input_json.map(|json| {
            let val = NSString::from_str(json);
            let typed = NSDictionary::from_slices(&[ns_string!("input")], &[&*val]);
            // SAFETY: NSDictionary<NSString, NSString> is layout-identical to
            // NSDictionary<NSString, AnyObject> and only read by WebKit.
            unsafe { Retained::cast_unchecked::<NSDictionary<NSString, AnyObject>>(typed) }
        });
        let cb = RefCell::new(Some(on_done));
        let block = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
            let Some(on_done) = cb.borrow_mut().take() else {
                return;
            };
            if let Some(err) = unsafe { error.as_ref() } {
                on_done(Err(err.localizedDescription().to_string()));
                return;
            }
            if value.is_null() {
                on_done(Ok(None));
                return;
            }
            let obj = unsafe { &*value };
            if let Some(ns_str) = obj.downcast_ref::<NSString>() {
                on_done(Ok(Some(ns_str.to_string())));
            } else {
                on_done(Ok(None));
            }
        });
        unsafe {
            self.wk
                .callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
                    &NSString::from_str(function_body),
                    dict.as_deref(),
                    None,
                    &content_world,
                    Some(&block),
                );
        }
    }
}

impl Drop for WebviewHost {
    fn drop(&mut self) {
        unsafe {
            self.wk.setNavigationDelegate(None);
            self.wk.setUIDelegate(None);
            self.wk.stopLoading();
        }
        self.wk.removeFromSuperview();
    }
}

fn window_position(parent_view: &NSView, x: f64, y: f64, height: f64) -> CGPoint {
    if parent_view.isFlipped() {
        CGPoint::new(x, y)
    } else {
        let frame = parent_view.frame();
        CGPoint::new(x, frame.size.height - y - height)
    }
}

/// GPUI's scene-overlay view — the transparent plane its menus and
/// tooltips composite on — is added to the window before this webview
/// existed, and AppKit stacks later siblings on top. Left alone, a fresh
/// webview would cover the overlay and every menu with it; re-anchor the
/// webview just beneath the overlay plane.
fn lower_below_scene_overlay(view: &NSView) {
    let Some(superview) = (unsafe { view.superview() }) else {
        return;
    };
    for sibling in superview.subviews().to_vec() {
        if sibling.class().name() == c"GPUIOverlayView" {
            superview.addSubview_positioned_relativeTo(
                view,
                NSWindowOrderingMode::Below,
                Some(&sibling),
            );
            return;
        }
    }
}
