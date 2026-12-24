//! Native WebKit navigation, UI, download, and KVO observers.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::null_mut;

use block2::DynBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSData, NSDictionary, NSError, NSKeyValueChangeKey,
    NSKeyValueObservingOptions, NSObject, NSObjectNSKeyValueObserverRegistration, NSObjectProtocol,
    NSString, NSURL, NSURLResponse, ns_string,
};
use objc2_web_kit::{
    WKDownload, WKDownloadDelegate, WKFrameInfo, WKMediaCaptureType, WKNavigation,
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse,
    WKNavigationResponsePolicy, WKNavigationType, WKOpenPanelParameters, WKPermissionDecision,
    WKSecurityOrigin, WKUIDelegate, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
};

pub(super) const LOAD_KEY_PATHS: [&str; 6] = [
    "loading",
    "estimatedProgress",
    "URL",
    "title",
    "canGoBack",
    "canGoForward",
];

pub struct LoadObserverIvars {
    webview: Retained<WKWebView>,
    handler: Box<dyn Fn(&str)>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = LoadObserverIvars]
    pub struct LoadObserver;

    impl LoadObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value_for_key_path(
            &self,
            key_path: Option<&NSString>,
            _of_object: Option<&AnyObject>,
            _change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            let key = key_path.map(|s| s.to_string()).unwrap_or_default();
            (self.ivars().handler)(&key);
        }
    }

    unsafe impl NSObjectProtocol for LoadObserver {}
);

impl LoadObserver {
    pub fn new(webview: Retained<WKWebView>, handler: Box<dyn Fn(&str)>) -> Retained<Self> {
        let mtm = webview.mtm();
        let observer = Self::alloc(mtm).set_ivars(LoadObserverIvars { webview, handler });
        let observer: Retained<Self> = unsafe { msg_send![super(observer), init] };
        for key_path in LOAD_KEY_PATHS {
            unsafe {
                observer
                    .ivars()
                    .webview
                    .addObserver_forKeyPath_options_context(
                        &observer,
                        &NSString::from_str(key_path),
                        NSKeyValueObservingOptions::New,
                        null_mut(),
                    );
            }
        }
        observer
    }
}

impl Drop for LoadObserver {
    fn drop(&mut self) {
        for key_path in LOAD_KEY_PATHS {
            unsafe {
                self.ivars()
                    .webview
                    .removeObserver_forKeyPath(self, &NSString::from_str(key_path));
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationLifecycle {
    ProvisionalStart,
    Committed,
    Finished,
}

#[derive(Clone, Debug)]
pub struct NavigationActionInfo {
    pub url: Option<String>,
    pub is_main_frame: bool,
    pub navigation_type: WKNavigationType,
    pub should_perform_download: bool,
    pub user_gesture: bool,
}

#[derive(Clone, Debug)]
pub struct NavigationResponseInfo {
    pub url: Option<String>,
    pub is_main_frame: bool,
    pub can_show_mime_type: bool,
}

/// A main-frame navigation that failed, in WebKit's own words.
pub struct NavigationError {
    pub domain: String,
    pub code: isize,
    pub url: Option<String>,
    pub message: String,
    /// Whether the page had committed: a provisional failure never showed
    /// anything, while a committed one leaves partial content on screen.
    pub provisional: bool,
    pub nav_id: Option<usize>,
}

impl NavigationError {
    fn from_ns_error(error: &NSError, provisional: bool, nav_id: Option<usize>) -> Self {
        let user_info = error.userInfo();
        let url = user_info
            .objectForKey(ns_string!("NSErrorFailingURLStringKey"))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .or_else(|| {
                user_info
                    .objectForKey(ns_string!("NSErrorFailingURLKey"))
                    .and_then(|value| value.downcast::<NSURL>().ok())
                    .and_then(|value| value.absoluteString())
                    .map(|value| value.to_string())
            });
        Self {
            domain: error.domain().to_string(),
            code: error.code(),
            url,
            message: error.localizedDescription().to_string(),
            provisional,
            nav_id,
        }
    }
}

pub struct RakuDownloadDelegateIvars {
    destinations: RefCell<HashMap<usize, PathBuf>>,
    on_started: Box<dyn Fn(&str, &str) -> Option<PathBuf>>,
    on_completed: Box<dyn Fn(&str, Option<PathBuf>, bool)>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RakuDownloadDelegateIvars]
    pub struct RakuDownloadDelegate;

    unsafe impl NSObjectProtocol for RakuDownloadDelegate {}

    unsafe impl WKDownloadDelegate for RakuDownloadDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn download_decide_destination(
            &self,
            download: &WKDownload,
            _response: &NSURLResponse,
            suggested_filename: &NSString,
            completion_handler: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let url = unsafe { download.originalRequest() }
                .and_then(|req| req.URL())
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let suggested = suggested_filename.to_string();
            if let Some(dest) = (self.ivars().on_started)(&url, &suggested) {
                let key = download as *const WKDownload as usize;
                self.ivars()
                    .destinations
                    .borrow_mut()
                    .insert(key, dest.clone());
                let ns_path = NSString::from_str(&dest.to_string_lossy());
                let file_url = NSURL::fileURLWithPath_isDirectory(&ns_path, false);
                completion_handler.call((Retained::as_ptr(&file_url) as *mut NSURL,));
            } else {
                completion_handler.call((null_mut(),));
            }
        }

        #[unsafe(method(downloadDidFinish:))]
        fn download_did_finish(&self, download: &WKDownload) {
            let key = download as *const WKDownload as usize;
            let dest = self.ivars().destinations.borrow_mut().remove(&key);
            let url = unsafe { download.originalRequest() }
                .and_then(|req| req.URL())
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string())
                .unwrap_or_default();
            (self.ivars().on_completed)(&url, dest, true);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn download_did_fail(
            &self,
            download: &WKDownload,
            _error: &NSError,
            _resume_data: Option<&NSData>,
        ) {
            let key = download as *const WKDownload as usize;
            let dest = self.ivars().destinations.borrow_mut().remove(&key);
            let url = unsafe { download.originalRequest() }
                .and_then(|req| req.URL())
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string())
                .unwrap_or_default();
            (self.ivars().on_completed)(&url, dest, false);
        }
    }
);

impl RakuDownloadDelegate {
    pub fn new(
        mtm: MainThreadMarker,
        on_started: Box<dyn Fn(&str, &str) -> Option<PathBuf>>,
        on_completed: Box<dyn Fn(&str, Option<PathBuf>, bool)>,
    ) -> Retained<Self> {
        let delegate = Self::alloc(mtm).set_ivars(RakuDownloadDelegateIvars {
            destinations: RefCell::new(HashMap::new()),
            on_started,
            on_completed,
        });
        unsafe { msg_send![super(delegate), init] }
    }
}

pub struct RakuNavigationDelegateIvars {
    on_action: Box<dyn Fn(NavigationActionInfo) -> WKNavigationActionPolicy>,
    on_response: Box<dyn Fn(NavigationResponseInfo) -> WKNavigationResponsePolicy>,
    on_lifecycle: Box<dyn Fn(NavigationLifecycle, Option<String>, Option<usize>)>,
    on_failure: Box<dyn Fn(NavigationError)>,
    download_delegate: Retained<RakuDownloadDelegate>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RakuNavigationDelegateIvars]
    pub struct RakuNavigationDelegate;

    unsafe impl NSObjectProtocol for RakuNavigationDelegate {}

    unsafe impl WKNavigationDelegate for RakuNavigationDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy_for_action(
            &self,
            web_view: &WKWebView,
            navigation_action: &WKNavigationAction,
            decision_handler: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            let should_perform_download = unsafe {
                if navigation_action.respondsToSelector(sel!(shouldPerformDownload)) {
                    navigation_action.shouldPerformDownload()
                } else {
                    false
                }
            };
            let is_main_frame = unsafe {
                navigation_action
                    .targetFrame()
                    .is_none_or(|frame| frame.isMainFrame())
            };
            let navigation_type = unsafe { navigation_action.navigationType() };
            let url = unsafe { navigation_action.request() }
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string());
            let user_gesture = super::recent_user_gesture_in_webview(web_view);
            let policy = (self.ivars().on_action)(NavigationActionInfo {
                url,
                is_main_frame,
                navigation_type,
                should_perform_download,
                user_gesture,
            });
            decision_handler.call((policy,));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_policy_for_response(
            &self,
            _web_view: &WKWebView,
            navigation_response: &WKNavigationResponse,
            decision_handler: &DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            let is_main_frame = unsafe { navigation_response.isForMainFrame() };
            let can_show_mime_type = unsafe { navigation_response.canShowMIMEType() };
            let url = unsafe { navigation_response.response() }
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string());
            let policy = (self.ivars().on_response)(NavigationResponseInfo {
                url,
                is_main_frame,
                can_show_mime_type,
            });
            decision_handler.call((policy,));
        }

        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        fn did_start_provisional(&self, web_view: &WKWebView, navigation: Option<&WKNavigation>) {
            let url = unsafe { web_view.URL() }
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string());
            let nav_id = navigation.map(|n| n as *const WKNavigation as usize);
            (self.ivars().on_lifecycle)(NavigationLifecycle::ProvisionalStart, url, nav_id);
        }

        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, web_view: &WKWebView, navigation: Option<&WKNavigation>) {
            let url = unsafe { web_view.URL() }
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string());
            let nav_id = navigation.map(|n| n as *const WKNavigation as usize);
            (self.ivars().on_lifecycle)(NavigationLifecycle::Committed, url, nav_id);
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, web_view: &WKWebView, navigation: Option<&WKNavigation>) {
            let url = unsafe { web_view.URL() }
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string());
            let nav_id = navigation.map(|n| n as *const WKNavigation as usize);
            (self.ivars().on_lifecycle)(NavigationLifecycle::Finished, url, nav_id);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            _web_view: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            let nav_id = navigation.map(|n| n as *const WKNavigation as usize);
            (self.ivars().on_failure)(NavigationError::from_ns_error(error, true, nav_id));
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(
            &self,
            _web_view: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            let nav_id = navigation.map(|n| n as *const WKNavigation as usize);
            (self.ivars().on_failure)(NavigationError::from_ns_error(error, false, nav_id));
        }

        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        fn action_did_become_download(
            &self,
            _web_view: &WKWebView,
            _navigation_action: &WKNavigationAction,
            download: &WKDownload,
        ) {
            let delegate = ProtocolObject::from_ref(&*self.ivars().download_delegate);
            unsafe { download.setDelegate(Some(delegate)) };
        }

        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        fn response_did_become_download(
            &self,
            _web_view: &WKWebView,
            _navigation_response: &WKNavigationResponse,
            download: &WKDownload,
        ) {
            let delegate = ProtocolObject::from_ref(&*self.ivars().download_delegate);
            unsafe { download.setDelegate(Some(delegate)) };
        }
    }
);

impl RakuNavigationDelegate {
    pub fn new(
        mtm: MainThreadMarker,
        download_delegate: Retained<RakuDownloadDelegate>,
        on_action: Box<dyn Fn(NavigationActionInfo) -> WKNavigationActionPolicy>,
        on_response: Box<dyn Fn(NavigationResponseInfo) -> WKNavigationResponsePolicy>,
        on_lifecycle: Box<dyn Fn(NavigationLifecycle, Option<String>, Option<usize>)>,
        on_failure: Box<dyn Fn(NavigationError)>,
    ) -> Retained<Self> {
        let delegate = Self::alloc(mtm).set_ivars(RakuNavigationDelegateIvars {
            on_action,
            on_response,
            on_lifecycle,
            on_failure,
            download_delegate,
        });
        unsafe { msg_send![super(delegate), init] }
    }
}

pub struct RakuUIDelegateIvars {
    is_agent_owned: bool,
    on_new_window: Box<dyn Fn(String, bool)>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RakuUIDelegateIvars]
    pub struct RakuUIDelegate;

    unsafe impl NSObjectProtocol for RakuUIDelegate {}

    unsafe impl WKUIDelegate for RakuUIDelegate {
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(
            &self,
            web_view: &WKWebView,
            _configuration: &WKWebViewConfiguration,
            navigation_action: &WKNavigationAction,
            _window_features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            if let Some(url) = unsafe { navigation_action.request() }
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string())
            {
                let user_gesture = super::recent_user_gesture_in_webview(web_view);
                (self.ivars().on_new_window)(url, user_gesture);
            }
            None
        }

        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn run_open_panel(
            &self,
            _web_view: &WKWebView,
            parameters: &WKOpenPanelParameters,
            _initiated_by_frame: &WKFrameInfo,
            completion_handler: &DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
        ) {
            if self.ivars().is_agent_owned {
                completion_handler.call((null_mut(),));
                return;
            }
            let Some(mtm) = MainThreadMarker::new() else {
                completion_handler.call((null_mut(),));
                return;
            };
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseFiles(true);
            unsafe {
                panel.setAllowsMultipleSelection(parameters.allowsMultipleSelection());
                panel.setCanChooseDirectories(parameters.allowsDirectories());
            }
            if panel.runModal() == NSModalResponseOK {
                let urls = panel.URLs();
                completion_handler.call((Retained::as_ptr(&urls) as *mut NSArray<NSURL>,));
            } else {
                completion_handler.call((null_mut(),));
            }
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn request_media_capture_permission(
            &self,
            _web_view: &WKWebView,
            _origin: &WKSecurityOrigin,
            _initiated_by_frame: &WKFrameInfo,
            _type: WKMediaCaptureType,
            decision_handler: &DynBlock<dyn Fn(WKPermissionDecision)>,
        ) {
            let decision = if self.ivars().is_agent_owned {
                WKPermissionDecision::Deny
            } else {
                WKPermissionDecision::Prompt
            };
            decision_handler.call((decision,));
        }
    }
);

impl RakuUIDelegate {
    pub fn new(
        mtm: MainThreadMarker,
        is_agent_owned: bool,
        on_new_window: Box<dyn Fn(String, bool)>,
    ) -> Retained<Self> {
        let delegate = Self::alloc(mtm).set_ivars(RakuUIDelegateIvars {
            is_agent_owned,
            on_new_window,
        });
        unsafe { msg_send![super(delegate), init] }
    }
}
