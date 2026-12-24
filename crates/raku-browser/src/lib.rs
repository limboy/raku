//! Native WKWebView surface for the right panel.
//!
//! AppKit hosts the view and routes input to it. Raku coordinates the
//! following with GPUI:
//!
//! - Geometry: the surface's content area syncs the native frame from element
//!   layout every frame, deduplicated so an unchanged frame costs nothing.
//! - Visibility: [`Raku`] recomputes "should the webview be on screen" once
//!   per frame — panel visible, Browser tab active, no settings page — and
//!   pushes it down here. On a window without GPUI's overlay plane the live
//!   view also swaps for a frozen snapshot while a menu or popover is open,
//!   because GPUI could not otherwise paint above it.
//! - Threading: native callbacks arrive on the main run loop, possibly while
//!   GPUI is mid-update, so they never touch entities directly. Each handler
//!   records intent and schedules the entity update on the foreground
//!   executor.
//!
//! [`Raku`]: https://raku.sh

#[macro_use]
extern crate raku_protocol;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AsyncApp, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, ForegroundExecutor,
    IntoElement, KeyDownEvent, ObjectFit, Render, SharedString, Stateful, Subscription, Task,
    WeakEntity, Window, actions, canvas, div, img, prelude::*, px,
};
use image::codecs::png::PngEncoder;
use image::{ImageEncoder, RgbaImage, imageops};
use objc2::rc::Retained;
use objc2_web_kit::{
    WKNavigationActionPolicy, WKNavigationResponsePolicy, WKNavigationType, WKWebsiteDataStore,
};
use serde::{Deserialize, Serialize};

use raku_input::text_field::TextField;
use raku_input::{InputEvent, TextInput};
use raku_ui::theme::{SMALL_UI_FONT_SIZE, Theme, sp};
use raku_ui::ui::icon;
use raku_ui::ui::tooltip::Tooltip;

mod host;

use host::{HostCallbacks, JsWorld, WebviewHost, WebviewHostConfig};

pub use host::navigation::{NavigationActionInfo, NavigationResponseInfo};
pub use objc2::rc::Retained as BrowserRetained;
pub use objc2_web_kit::{
    WKNavigationActionPolicy as BrowserNavActionPolicy,
    WKNavigationResponsePolicy as BrowserNavResponsePolicy, WKNavigationType as BrowserNavType,
    WKWebsiteDataStore as BrowserWebsiteDataStore,
};

pub fn new_ephemeral_data_store() -> Option<Retained<WKWebsiteDataStore>> {
    objc2::MainThreadMarker::new()
        .map(|mtm| unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) })
}

actions!(
    raku,
    [
        BrowserBack,
        BrowserForward,
        BrowserReload,
        BrowserHardReload,
        BrowserStop,
        BrowserDevtools,
        FocusBrowserAddress,
        BrowserAddressCancel,
        WebviewCopy,
        WebviewCut,
        WebviewPaste,
        WebviewSelectAll
    ]
);

const TOOLBAR_HEIGHT: f32 = 42.0;
const PAGE_CAPTURE_JS_TEMPLATE: &str = include_str!("page_capture.js");
const INSPECTOR_JS: &str = include_str!("inspector.js");
const MAX_RUST_LOG_ENTRIES: usize = 200;
const MAX_RUST_LOG_BYTES: usize = 64 * 1024;
const MAX_LOG_TEXT_CHARS: usize = 2048;
const MAX_LOG_SOURCE_CHARS: usize = 256;
const MAX_LOG_URL_CHARS: usize = 1024;
const MAX_LOG_ERROR_CHARS: usize = 512;
const MAX_PNG_BYTES: usize = 1_572_864;
const DEFAULT_SCREENSHOT_MAX_EDGE: u32 = 1280;
const MAX_SCREENSHOT_MAX_EDGE: u32 = 1920;

/// What the address input resolves to when the user submits it.
#[derive(Debug, PartialEq, Eq)]
enum AddressTarget {
    Url(String),
    Search(String),
}

/// Safari-style omnibox resolution: explicit schemes pass through, host-like
/// text gets a scheme guessed for it, anything else becomes a web search.
fn resolve_address(raw: &str) -> Option<AddressTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let has_scheme = trimmed.split_once(':').is_some_and(|(scheme, rest)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            && scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            && (rest.starts_with("//") || matches!(scheme, "about" | "data" | "mailto" | "file"))
    });
    if has_scheme {
        return Some(AddressTarget::Url(trimmed.to_owned()));
    }

    if trimmed.contains(char::is_whitespace) {
        return Some(AddressTarget::Search(trimmed.to_owned()));
    }

    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host, true)
        }
        Some(_) => return Some(AddressTarget::Search(trimmed.to_owned())),
        None => (authority, false),
    };
    let is_ip = !host.is_empty()
        && host.chars().all(|c| c.is_ascii_digit() || c == '.')
        && host.split('.').count() == 4;
    let is_local = host.eq_ignore_ascii_case("localhost") || is_ip;
    let host_like = is_local
        || (host.contains('.')
            && !host.starts_with('.')
            && !host.ends_with('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')));

    if !host_like {
        return Some(AddressTarget::Search(trimmed.to_owned()));
    }
    // Dev servers rarely speak TLS; the public web rarely speaks anything else.
    let scheme = if is_local || (port && host.eq_ignore_ascii_case("localhost")) {
        "http"
    } else {
        "https"
    };
    Some(AddressTarget::Url(format!("{scheme}://{trimmed}")))
}

fn search_url(query: &str) -> String {
    let mut encoded = String::with_capacity(query.len() * 3);
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("https://www.google.com/search?q={encoded}")
}

fn is_secure_url(url: &str) -> bool {
    url.starts_with("https://")
}

/// The address bar hides `https://` the way Safari does; everything else —
/// including `http://` — stays visible because it is information.
fn display_url(url: &str) -> &str {
    url.strip_prefix("https://").unwrap_or(url)
}

#[derive(Default)]
pub struct BrowserViewOptions {
    pub show_toolbar: bool,
    pub data_store: Option<Retained<WKWebsiteDataStore>>,
    pub initial_offscreen_bounds: Option<(f64, f64)>,
    pub is_agent_owned: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserConsoleEntry {
    pub seq: u64,
    pub level: String,
    pub text: String,
    pub source: String,
    pub ts: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNetworkEntry {
    pub seq: u64,
    pub method: String,
    pub url: String,
    pub status: u16,
    pub ok: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSnapshot {
    pub snapshot_id: u64,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub tree: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSelection {
    pub url: String,
    pub text: String,
    pub html_snippet: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
pub struct ElementRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug)]
pub struct PickedBrowserElement {
    pub url: String,
    pub title: String,
    pub selector: String,
    pub tag: String,
    pub text: String,
    pub bounding_box: ElementRect,
    pub computed_styles: serde_json::Value,
    pub screenshot_png: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub enum BrowserEvent {
    SendPickedElement(PickedBrowserElement),
    SendConsoleErrors {
        url: String,
        title: String,
        entries: Vec<BrowserConsoleEntry>,
    },
    NavigationOriginChanged {
        url: Option<String>,
    },
    NavigationCommitted {
        url: String,
        document_generation: u64,
    },
    NavigationBlocked {
        url: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WaitUntil {
    None,
    #[default]
    Load,
    DomContentLoaded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavWaitError {
    Failed(String),
    Blocked(String),
    Cancelled,
    Timeout,
    Unavailable(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomActionResult {
    pub ok: bool,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub no_observable_change: Option<bool>,
    #[serde(default)]
    pub matched: Option<bool>,
    #[serde(default)]
    pub timed_out: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DomActionError {
    Timeout,
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectorRectError {
    NotFound(String),
    Offscreen(String),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageEvalResult {
    pub value: serde_json::Value,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageEvalError {
    Timeout,
    JsException(String),
    Unavailable(String),
}

struct PendingNavWaiter {
    nav_id: Option<usize>,
    target_epoch: u64,
    until: WaitUntil,
    committed_doc_gen: Option<u64>,
    tx: smol::channel::Sender<Result<(), NavWaitError>>,
}

fn has_pending_cross_origin_origin(provisional: Option<&str>, committed: Option<&str>) -> bool {
    provisional.is_some_and(|p| committed != Some(p))
}

fn resolve_waiters_on_commit(
    waiters: &mut Vec<PendingNavWaiter>,
    event_nav_id: Option<usize>,
    current_epoch: u64,
    doc_gen: u64,
) -> bool {
    waiters.retain(|w| !w.tx.is_closed());
    let mut needs_dom_probe = false;
    let mut remaining = Vec::with_capacity(waiters.len());
    for mut waiter in waiters.drain(..) {
        match (waiter.nav_id, event_nav_id) {
            (Some(w_id), Some(ev_id)) => {
                if w_id == ev_id {
                    if waiter.until == WaitUntil::DomContentLoaded {
                        waiter.committed_doc_gen = Some(doc_gen);
                        needs_dom_probe = true;
                    }
                    remaining.push(waiter);
                } else {
                    let _ = waiter.tx.try_send(Err(NavWaitError::Cancelled));
                }
            }
            _ => {
                if waiter.target_epoch == current_epoch {
                    if waiter.until == WaitUntil::DomContentLoaded {
                        waiter.committed_doc_gen = Some(doc_gen);
                        needs_dom_probe = true;
                    }
                    remaining.push(waiter);
                } else if waiter.target_epoch < current_epoch {
                    let _ = waiter.tx.try_send(Err(NavWaitError::Cancelled));
                } else {
                    remaining.push(waiter);
                }
            }
        }
    }
    *waiters = remaining;
    needs_dom_probe
}

fn resolve_waiters_on_dom_ready(waiters: &mut Vec<PendingNavWaiter>, doc_gen: u64) {
    waiters.retain(|w| !w.tx.is_closed());
    let mut remaining = Vec::with_capacity(waiters.len());
    for waiter in waiters.drain(..) {
        if waiter.until == WaitUntil::DomContentLoaded && waiter.committed_doc_gen == Some(doc_gen)
        {
            let _ = waiter.tx.try_send(Ok(()));
        } else {
            remaining.push(waiter);
        }
    }
    *waiters = remaining;
}

fn resolve_waiters_on_finish(
    waiters: &mut Vec<PendingNavWaiter>,
    event_nav_id: Option<usize>,
    current_epoch: u64,
) {
    waiters.retain(|w| !w.tx.is_closed());
    let mut remaining = Vec::with_capacity(waiters.len());
    for waiter in waiters.drain(..) {
        let matches = match (waiter.nav_id, event_nav_id) {
            (Some(w_id), Some(ev_id)) => w_id == ev_id,
            _ => waiter.target_epoch == current_epoch,
        };
        if matches {
            let _ = waiter.tx.try_send(Ok(()));
        } else {
            remaining.push(waiter);
        }
    }
    *waiters = remaining;
}

fn resolve_waiters_on_failure(
    waiters: &mut Vec<PendingNavWaiter>,
    event_nav_id: Option<usize>,
    active_nav_id: Option<usize>,
    current_epoch: u64,
    provisional: bool,
    outcome: Result<(), NavWaitError>,
) {
    waiters.retain(|w| !w.tx.is_closed());
    let mut remaining = Vec::with_capacity(waiters.len());
    for waiter in waiters.drain(..) {
        let matches = match (waiter.nav_id, event_nav_id) {
            (Some(w_id), Some(ev_id)) => w_id == ev_id,
            _ => {
                let nav_matches = event_nav_id.is_none() || event_nav_id == active_nav_id;
                let epoch_matches = if provisional {
                    waiter.target_epoch == current_epoch + 1
                } else {
                    waiter.target_epoch == current_epoch
                };
                nav_matches && epoch_matches
            }
        };
        if matches {
            let _ = waiter.tx.try_send(outcome.clone());
        } else {
            remaining.push(waiter);
        }
    }
    *waiters = remaining;
}

pub type NavigationActionCallback =
    Rc<dyn Fn(&host::navigation::NavigationActionInfo) -> WKNavigationActionPolicy>;
pub type NavigationResponseCallback =
    Rc<dyn Fn(&host::navigation::NavigationResponseInfo) -> WKNavigationResponsePolicy>;
pub type DownloadBlockedCallback = Rc<dyn Fn() -> bool>;

struct BrowserPolicyState {
    is_agent_owned: bool,
    last_origin: Option<String>,
    provisional_origin: Option<String>,
    navigation_action_policy: Option<NavigationActionCallback>,
    navigation_response_policy: Option<NavigationResponseCallback>,
    downloads_blocked_policy: Option<DownloadBlockedCallback>,
}

/// Schedules entity updates from webview delegate callbacks. The callbacks run
/// on the main thread but can fire while GPUI holds the app borrow, so the
/// update always takes the next executor turn instead of re-entering.
#[derive(Clone)]
struct Deferred {
    executor: ForegroundExecutor,
    cx: AsyncApp,
    view: WeakEntity<BrowserView>,
}

impl Deferred {
    fn update(&self, f: impl FnOnce(&mut BrowserView, &mut Context<BrowserView>) + 'static) {
        let mut cx = self.cx.clone();
        let view = self.view.clone();
        self.executor
            .spawn(async move {
                let _ = view.update(&mut cx, f);
            })
            .detach();
    }
}

pub struct BrowserView {
    show_toolbar: bool,
    is_agent_owned: bool,
    focus_handle: FocusHandle,
    back_focus: FocusHandle,
    forward_focus: FocusHandle,
    reload_focus: FocusHandle,
    picker_focus: FocusHandle,
    console_errors_focus: FocusHandle,
    external_focus: FocusHandle,
    address: Entity<TextInput>,
    host: Option<Rc<WebviewHost>>,
    /// Why the webview could not be created, shown in place of the page.
    host_error: Option<String>,
    /// Per-webview non-enumerable key exposed on `window` by `page_capture.js`.
    page_drain_key: String,
    /// A navigation has been requested at least once: the surface shows the
    /// page area instead of the start hint, and the native view may be shown.
    navigation_requested: bool,
    current_url: Option<String>,
    page_title: Option<String>,
    loading: bool,
    /// The last navigation never committed; shown in place of the page until
    /// a later one does.
    load_failure: Option<LoadFailure>,
    can_go_back: bool,
    can_go_forward: bool,
    /// The user has edited the address since it last echoed the page, so page
    /// navigations must not clobber the field until they commit or cancel.
    address_dirty: bool,
    /// Native-focus edge detection: whether the webview held the native first
    /// responder as of the last frame.
    was_natively_focused: bool,
    /// GPUI-focus edge detection: the window's focused handle last frame.
    last_window_focus: Option<FocusHandle>,
    occluded: bool,
    surface_visible: bool,
    /// Frozen page pixels drawn while a GPUI overlay is open above the panel.
    snapshot: Option<Arc<gpui::RenderImage>>,
    snapshot_pending: bool,
    /// Discards snapshot completions that land after their occlusion ended.
    snapshot_epoch: u64,
    document_generation: u64,
    snapshot_id: u64,
    navigation_epoch: u64,
    active_nav_id: Option<usize>,
    committed_nav_id: Option<usize>,
    console_seq: u64,
    network_seq: u64,
    console_entries: VecDeque<BrowserConsoleEntry>,
    console_bytes: usize,
    network_entries: VecDeque<BrowserNetworkEntry>,
    network_bytes: usize,
    console_error_count: usize,
    console_poll_active: bool,
    picker_active: bool,
    policy_state: Rc<RefCell<BrowserPolicyState>>,
    pending_nav_waiters: Vec<PendingNavWaiter>,
    last_blocked_url: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<BrowserEvent> for BrowserView {}

impl BrowserView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_options(
            window,
            BrowserViewOptions {
                show_toolbar: true,
                ..Default::default()
            },
            cx,
        )
    }

    pub fn new_embedded(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_options(
            window,
            BrowserViewOptions {
                show_toolbar: false,
                ..Default::default()
            },
            cx,
        )
    }

    pub fn new_agent(
        window: &mut Window,
        data_store: Option<Retained<WKWebsiteDataStore>>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_options(
            window,
            BrowserViewOptions {
                show_toolbar: true,
                data_store,
                initial_offscreen_bounds: Some((1280.0, 800.0)),
                is_agent_owned: true,
            },
            cx,
        )
    }

    pub fn new_with_options(
        window: &mut Window,
        options: BrowserViewOptions,
        cx: &mut Context<Self>,
    ) -> Self {
        let address = cx.new(|cx| {
            TextInput::new(window, cx)
                .select_all_on_focus_click()
                .placeholder(tr!("input.search_or_enter_address"))
        });

        let submit_subscription = cx.subscribe(
            &address,
            |this: &mut Self, address, event: &InputEvent, cx| match event {
                InputEvent::Submit(text) => this.navigate_to_input(text.clone(), cx),
                InputEvent::Edited => {
                    let shown = this.current_url.as_deref().map(display_url).unwrap_or("");
                    this.address_dirty = address.read(cx).content() != shown;
                }
                InputEvent::Focus => {}
                InputEvent::BackspaceOnEmpty => {}
            },
        );

        let focus_handle = cx.focus_handle();
        let address_focus = address.read(cx).focus();
        let weak_for_focus_in = cx.entity().downgrade();
        let weak_for_focus_out = cx.entity().downgrade();

        let focus_in_address = window.on_focus_in(&address_focus, cx, {
            let view = weak_for_focus_in;
            move |_, cx| {
                let _ = view.update(cx, |this: &mut Self, cx| {
                    if this
                        .host
                        .as_ref()
                        .is_some_and(|host| host.native_focus_within())
                    {
                        this.reclaim_native_keyboard(cx);
                    }
                });
            }
        });
        let focus_out_surface = window.on_focus_out(&focus_handle, cx, {
            let view = weak_for_focus_out;
            move |_, window, cx| {
                let focused_elsewhere = window.is_window_active() && window.focused(cx).is_some();
                let _ = view.update(cx, |this: &mut Self, cx| {
                    if focused_elsewhere
                        && this
                            .host
                            .as_ref()
                            .is_some_and(|host| host.native_focus_within())
                    {
                        this.reclaim_native_keyboard(cx);
                    }
                });
            }
        });

        let page_drain_key = format!("__raku_cap_{}", uuid::Uuid::new_v4().simple());

        let policy_state = Rc::new(RefCell::new(BrowserPolicyState {
            is_agent_owned: options.is_agent_owned,
            last_origin: None,
            provisional_origin: None,
            navigation_action_policy: None,
            navigation_response_policy: None,
            downloads_blocked_policy: None,
        }));

        let mut this = Self {
            show_toolbar: options.show_toolbar,
            is_agent_owned: options.is_agent_owned,
            focus_handle,
            back_focus: cx.focus_handle(),
            forward_focus: cx.focus_handle(),
            reload_focus: cx.focus_handle(),
            picker_focus: cx.focus_handle(),
            console_errors_focus: cx.focus_handle(),
            external_focus: cx.focus_handle(),
            address,
            host: None,
            host_error: None,
            page_drain_key,
            navigation_requested: false,
            current_url: None,
            page_title: None,
            loading: false,
            load_failure: None,
            can_go_back: false,
            can_go_forward: false,
            address_dirty: false,
            was_natively_focused: false,
            last_window_focus: None,
            occluded: false,
            surface_visible: false,
            snapshot: None,
            snapshot_pending: false,
            snapshot_epoch: 0,
            document_generation: 0,
            snapshot_id: 0,
            navigation_epoch: 0,
            active_nav_id: None,
            committed_nav_id: None,
            console_seq: 0,
            network_seq: 0,
            console_entries: VecDeque::new(),
            console_bytes: 0,
            network_entries: VecDeque::new(),
            network_bytes: 0,
            console_error_count: 0,
            console_poll_active: false,
            picker_active: false,
            policy_state,
            pending_nav_waiters: Vec::new(),
            last_blocked_url: None,
            _subscriptions: vec![submit_subscription, focus_in_address, focus_out_surface],
        };
        this.build_webview(
            window,
            options.data_store,
            options.initial_offscreen_bounds,
            cx,
        );
        this
    }

    pub fn set_navigation_policies(
        &mut self,
        on_action: Option<NavigationActionCallback>,
        on_response: Option<NavigationResponseCallback>,
        downloads_blocked: Option<DownloadBlockedCallback>,
    ) {
        let mut policy = self.policy_state.borrow_mut();
        policy.navigation_action_policy = on_action;
        policy.navigation_response_policy = on_response;
        policy.downloads_blocked_policy = downloads_blocked;
    }

    pub fn clear_navigation_policies(&mut self) {
        let mut policy = self.policy_state.borrow_mut();
        policy.navigation_action_policy = None;
        policy.navigation_response_policy = None;
        policy.downloads_blocked_policy = None;
    }

    pub fn current_url(&self) -> Option<&str> {
        self.current_url.as_deref()
    }

    /// Origin used for fail-closed revocation/revalidation, including any
    /// in-flight provisional cross-origin destination.
    pub fn current_origin(&self) -> Option<String> {
        self.policy_state
            .borrow()
            .provisional_origin
            .clone()
            .or_else(|| self.committed_origin())
    }

    /// Origin of the currently committed document only.
    pub fn committed_origin(&self) -> Option<String> {
        self.current_url.as_deref().and_then(url_origin_key)
    }

    /// True while a top-level cross-origin navigation is provisional and has
    /// not yet committed or failed.
    pub fn has_pending_cross_origin_navigation(&self) -> bool {
        let policy = self.policy_state.borrow();
        has_pending_cross_origin_origin(
            policy.provisional_origin.as_deref(),
            self.committed_origin().as_deref(),
        )
    }

    pub fn page_title(&self) -> Option<&str> {
        self.page_title.as_deref()
    }

    pub fn console_error_count(&self) -> usize {
        self.console_error_count
    }

    pub fn is_agent_owned(&self) -> bool {
        self.is_agent_owned
    }

    pub fn document_generation(&self) -> u64 {
        self.document_generation
    }

    pub fn snapshot_id(&self) -> u64 {
        self.snapshot_id
    }

    pub fn current_console_seq(&self) -> u64 {
        self.console_seq
    }

    pub fn can_go_back(&self) -> bool {
        self.can_go_back
    }

    pub fn can_go_forward(&self) -> bool {
        self.can_go_forward
    }

    pub fn recent_user_gesture(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host::recent_user_gesture_in_webview(host.wk()))
    }

    pub fn take_last_blocked_url(&mut self) -> Option<String> {
        self.last_blocked_url.take()
    }

    pub fn navigation_requested(&self) -> bool {
        self.navigation_requested
    }

    pub fn has_load_failure(&self) -> bool {
        self.load_failure.is_some()
    }

    pub fn refresh_localized_text(&mut self, cx: &mut Context<Self>) {
        self.address.update(cx, |address, cx| {
            address.set_placeholder(tr!("input.search_or_enter_address"), cx)
        });
        cx.notify();
    }

    /// The label the right panel tab shows for this surface.
    pub fn tab_label(&self) -> Option<String> {
        if let Some(title) = self.page_title.as_deref().filter(|t| !t.trim().is_empty()) {
            return Some(title.to_owned());
        }
        self.current_url
            .as_deref()
            .map(|url| display_url(url).to_owned())
    }

    fn build_webview(
        &mut self,
        window: &mut Window,
        data_store: Option<Retained<WKWebsiteDataStore>>,
        initial_offscreen_bounds: Option<(f64, f64)>,
        cx: &mut Context<Self>,
    ) {
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };

        let on_kvo = deferred.clone();
        let on_action_deferred = deferred.clone();
        let on_lifecycle = deferred.clone();
        let on_navigation_failed = deferred.clone();
        let on_new_window = deferred.clone();

        let on_responder_change: Box<dyn Fn(bool)> = {
            let executor = cx.foreground_executor().clone();
            let async_cx = cx.to_async();
            let view = cx.entity().downgrade();
            let window_handle = window.window_handle();
            Box::new(move |user_gesture| {
                let mut cx = async_cx.clone();
                let view = view.clone();
                executor
                    .spawn(async move {
                        let _ = window_handle.update(&mut cx, |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.native_responder_changed(user_gesture, window, cx);
                            });
                        });
                    })
                    .detach();
            })
        };

        let policy_action = self.policy_state.clone();
        let on_action_blocked = deferred.clone();
        let on_action: Box<
            dyn Fn(host::navigation::NavigationActionInfo) -> WKNavigationActionPolicy,
        > = Box::new(move |info| {
            let mut state = policy_action.borrow_mut();
            let policy = decide_navigation_action(&state, &info);
            if policy == WKNavigationActionPolicy::Cancel && info.is_main_frame {
                let url = info.url.clone().unwrap_or_default();
                on_action_blocked.update(move |this, cx| {
                    this.handle_navigation_blocked(url, cx);
                });
            } else if policy == WKNavigationActionPolicy::Allow && info.is_main_frame {
                let next_origin = info.url.as_deref().and_then(url_origin_key);
                if next_origin != state.last_origin {
                    let crossed = state.last_origin.is_some();
                    state.provisional_origin = next_origin.clone();
                    state.last_origin = next_origin;
                    if crossed {
                        let url = info.url.clone();
                        on_action_deferred.update(move |this, cx| {
                            this.handle_provisional_cross_origin(url, cx);
                        });
                    }
                }
            }
            policy
        });

        let policy_response = self.policy_state.clone();
        let on_response_blocked = deferred.clone();
        let on_response: Box<
            dyn Fn(host::navigation::NavigationResponseInfo) -> WKNavigationResponsePolicy,
        > = Box::new(move |info| {
            let state = policy_response.borrow();
            let policy = decide_navigation_response(&state, &info);
            if policy == WKNavigationResponsePolicy::Cancel && info.is_main_frame {
                let url = info.url.clone().unwrap_or_default();
                on_response_blocked.update(move |this, cx| {
                    this.handle_navigation_blocked(url, cx);
                });
            }
            policy
        });

        let policy_dl = self.policy_state.clone();
        let on_download_started: Box<dyn Fn(&str, &str) -> Option<std::path::PathBuf>> =
            Box::new(move |url, suggested| {
                let state = policy_dl.borrow();
                let blocked = state.is_agent_owned
                    || state.downloads_blocked_policy.as_ref().is_some_and(|f| f());
                if blocked {
                    return None;
                }
                download_destination(url, Path::new(suggested).to_path_buf())
            });

        let on_download_completed: Box<dyn Fn(&str, Option<std::path::PathBuf>, bool)> =
            Box::new(|_url, path, success| {
                if success && let Some(path) = path {
                    reveal_in_finder(&path);
                }
            });

        let page_capture_script = self
            .show_toolbar
            .then(|| PAGE_CAPTURE_JS_TEMPLATE.replace("__RAKU_DRAIN_KEY__", &self.page_drain_key));
        let inspector_script = self.show_toolbar.then(|| INSPECTOR_JS.to_owned());

        let host_config = WebviewHostConfig {
            data_store,
            is_agent_owned: self.is_agent_owned,
            initial_offscreen_bounds,
            page_capture_script,
            inspector_script,
        };

        let callbacks = HostCallbacks {
            on_responder_change,
            on_kvo_change: Box::new(move |key| {
                let key = key.to_owned();
                on_kvo.update(move |this, cx| this.webkit_kvo_changed(&key, cx));
            }),
            on_action,
            on_response,
            on_lifecycle: Box::new(move |lifecycle, url, nav_id| {
                on_lifecycle.update(move |this, cx| {
                    this.navigation_lifecycle_changed(lifecycle, url, nav_id, cx);
                });
            }),
            on_navigation_failed: Box::new(move |error| {
                on_navigation_failed.update(move |this, cx| {
                    this.navigation_failed(error, cx);
                });
            }),
            on_new_window: Box::new(move |url, user_gesture| {
                on_new_window
                    .update(move |this, cx| this.handle_popup_navigation(url, user_gesture, cx));
            }),
            on_download_started,
            on_download_completed,
        };

        match WebviewHost::new(window, host_config, callbacks) {
            Ok(host) => self.host = Some(Rc::new(host)),
            Err(error) => self.host_error = Some(error.to_string()),
        }
    }

    fn handle_popup_navigation(&mut self, url: String, user_gesture: bool, cx: &mut Context<Self>) {
        // Popups navigate in place without stealing focus away from composer
        // or other controls when driven by background pages or agent tabs.
        self.navigate_to_url_with_policy(url, false, user_gesture, cx);
    }

    fn webkit_kvo_changed(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(host) = &self.host else {
            return;
        };
        match key {
            "loading" | "estimatedProgress" | "canGoBack" | "canGoForward" => {
                let loading = host.is_loading();
                if self.loading != loading {
                    self.loading = loading;
                }
                self.refresh_navigation_state();
                cx.notify();
            }
            "title" => {
                if let Some(title) = host.current_title() {
                    self.title_changed(title, cx);
                }
            }
            "URL" => {
                if let Some(url) = host.committed_url()
                    && !url.is_empty()
                    && self.current_url.as_deref() != Some(url.as_str())
                {
                    let prev_origin = self.current_url.as_deref().and_then(url_origin_key);
                    let next_origin = url_origin_key(&url);
                    self.current_url = Some(url.clone());
                    {
                        let mut policy = self.policy_state.borrow_mut();
                        policy.last_origin = next_origin.clone();
                        policy.provisional_origin = None;
                    }
                    self.snapshot_id += 1;
                    self.echo_page_url(cx);
                    self.refresh_navigation_state();
                    if prev_origin != next_origin {
                        self.clear_captured_logs();
                        cx.emit(BrowserEvent::NavigationOriginChanged { url: Some(url) });
                    }
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn navigation_lifecycle_changed(
        &mut self,
        lifecycle: host::navigation::NavigationLifecycle,
        url: Option<String>,
        nav_id: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        match lifecycle {
            host::navigation::NavigationLifecycle::ProvisionalStart => {
                if nav_id.is_some() {
                    self.active_nav_id = nav_id;
                }
                self.loading = true;
                self.picker_active = false;
                self.refresh_navigation_state();
                cx.notify();
            }
            host::navigation::NavigationLifecycle::Committed => {
                self.committed_nav_id = nav_id;
                if nav_id.is_some() {
                    self.active_nav_id = nav_id;
                }
                let committed_url = url.unwrap_or_default();
                self.page_load_changed(PageLoad::Started, committed_url.clone(), cx);
                let resolved_url = self.current_url.clone().unwrap_or(committed_url);
                let doc_gen = self.document_generation;
                if resolve_waiters_on_commit(
                    &mut self.pending_nav_waiters,
                    nav_id,
                    self.navigation_epoch,
                    doc_gen,
                ) {
                    self.schedule_dom_content_loaded_probe(doc_gen, cx);
                }
                cx.emit(BrowserEvent::NavigationCommitted {
                    url: resolved_url,
                    document_generation: doc_gen,
                });
            }
            host::navigation::NavigationLifecycle::Finished => {
                self.page_load_changed(PageLoad::Finished, url.unwrap_or_default(), cx);
                resolve_waiters_on_finish(
                    &mut self.pending_nav_waiters,
                    nav_id,
                    self.navigation_epoch,
                );
                if self.show_toolbar {
                    self.schedule_finish_log_drain(cx);
                }
            }
        }
    }

    fn navigation_failed(
        &mut self,
        error: host::navigation::NavigationError,
        cx: &mut Context<Self>,
    ) {
        let err_kind = navigation_error_kind(&error.domain, error.code);
        let failed = error.provisional && err_kind == NavigationErrorKind::Failed;
        if failed {
            let url = error
                .url
                .clone()
                .or_else(|| self.current_url.clone())
                .unwrap_or_default();
            self.current_url = Some(url.clone());
            self.page_title = None;
            self.picker_active = false;
            self.load_failure = Some(LoadFailure {
                url,
                message: error.message.clone(),
            });
            self.echo_page_url(cx);
        }
        if error.nav_id.is_none() || error.nav_id == self.active_nav_id {
            let fallback_origin = self
                .committed_url()
                .as_deref()
                .and_then(url_origin_key)
                .or_else(|| self.committed_origin());
            let mut policy = self.policy_state.borrow_mut();
            policy.provisional_origin = None;
            policy.last_origin = fallback_origin;
        }
        let outcome = if let Some(blocked) = self.last_blocked_url.take() {
            Err(NavWaitError::Blocked(blocked))
        } else {
            match err_kind {
                NavigationErrorKind::Failed => Err(NavWaitError::Failed(error.message)),
                NavigationErrorKind::Cancelled => Err(NavWaitError::Cancelled),
                NavigationErrorKind::Handled => {
                    if error.domain == "WebKitErrorDomain" && error.code == 102 {
                        Err(NavWaitError::Blocked(
                            error
                                .url
                                .or_else(|| self.current_url.clone())
                                .unwrap_or_default(),
                        ))
                    } else {
                        Err(NavWaitError::Cancelled)
                    }
                }
            }
        };
        resolve_waiters_on_failure(
            &mut self.pending_nav_waiters,
            error.nav_id,
            self.active_nav_id,
            self.navigation_epoch,
            error.provisional,
            outcome,
        );
        if let Some(host) = &self.host {
            self.loading = host.is_loading();
        }
        self.refresh_navigation_state();
        cx.notify();
    }

    fn native_responder_changed(
        &mut self,
        user_gesture: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let natively_focused = self
            .host
            .as_ref()
            .is_some_and(|host| host.native_focus_within());
        if natively_focused {
            let address_focused = self.address.read(cx).focus().is_focused(window);
            if address_focused && !user_gesture {
                self.reclaim_native_keyboard(cx);
            } else {
                window.focus(&self.focus_handle, cx);
            }
        }
        self.was_natively_focused = natively_focused;
        self.last_window_focus = window.focused(cx);
        cx.notify();
    }

    fn handle_provisional_cross_origin(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        self.document_generation += 1;
        self.snapshot_id += 1;
        self.picker_active = false;
        self.clear_captured_logs();
        cx.emit(BrowserEvent::NavigationOriginChanged { url });
        cx.notify();
    }

    fn handle_navigation_blocked(&mut self, url: String, cx: &mut Context<Self>) {
        self.last_blocked_url = Some(url.clone());
        if let Some(host) = &self.host {
            self.loading = host.is_loading();
        } else {
            self.loading = false;
        }
        {
            let fallback_origin = self
                .committed_url()
                .as_deref()
                .and_then(url_origin_key)
                .or_else(|| self.committed_origin());
            let mut policy = self.policy_state.borrow_mut();
            policy.provisional_origin = None;
            policy.last_origin = fallback_origin;
        }
        resolve_waiters_on_failure(
            &mut self.pending_nav_waiters,
            self.active_nav_id,
            self.active_nav_id,
            self.navigation_epoch,
            true,
            Err(NavWaitError::Blocked(url.clone())),
        );
        self.refresh_navigation_state();
        cx.emit(BrowserEvent::NavigationBlocked { url });
        cx.notify();
    }

    fn schedule_dom_content_loaded_probe(&self, doc_gen: u64, cx: &mut Context<Self>) {
        let Some(host) = &self.host else {
            return;
        };
        let body = r#"
if (document.readyState === "interactive" || document.readyState === "complete") {
  return "ready";
}
await new Promise((resolve) => {
  const done = () => resolve("ready");
  document.addEventListener("DOMContentLoaded", done, { once: true });
  window.addEventListener("load", done, { once: true });
});
return "ready";
"#;
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };
        host.call_async_js(JsWorld::DefaultClient, body, None, move |res| {
            if matches!(res, Ok(Some(_))) {
                deferred.update(move |this, _| {
                    if this.document_generation == doc_gen {
                        resolve_waiters_on_dom_ready(&mut this.pending_nav_waiters, doc_gen);
                    }
                });
            }
        });
    }

    fn wait_for_nav_event(
        &mut self,
        nav_id: Option<usize>,
        target_epoch: u64,
        committed_doc_gen: Option<u64>,
        until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        if until == WaitUntil::None {
            return Task::ready(Ok(()));
        }
        self.pending_nav_waiters.retain(|w| !w.tx.is_closed());
        let (tx, rx) = smol::channel::bounded(1);
        self.pending_nav_waiters.push(PendingNavWaiter {
            nav_id,
            target_epoch,
            until,
            committed_doc_gen,
            tx,
        });
        if until == WaitUntil::DomContentLoaded
            && let Some(doc_gen) = committed_doc_gen
        {
            self.schedule_dom_content_loaded_probe(doc_gen, cx);
        }
        let bg = cx.background_executor().clone();
        let timeout = timeout.min(Duration::from_millis(30_000));
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move { rx.recv().await.unwrap_or(Err(NavWaitError::Cancelled)) },
                async move {
                    bg.timer(timeout).await;
                    Err(NavWaitError::Timeout)
                },
            )
            .await
        })
    }

    fn page_load_changed(&mut self, event: PageLoad, url: String, cx: &mut Context<Self>) {
        match event {
            PageLoad::Started => {
                self.loading = true;
                self.load_failure = None;
                self.last_blocked_url = None;
                self.page_title = None;
                self.snapshot = None;
                self.picker_active = false;
                self.document_generation += 1;
                self.snapshot_id += 1;
                self.navigation_epoch += 1;
                self.clear_captured_logs();
            }
            PageLoad::Finished => self.loading = false,
        }
        let prev_origin = self.current_url.as_deref().and_then(url_origin_key);
        if !url.is_empty() {
            self.current_url = Some(url.clone());
        }
        let next_origin = self.current_url.as_deref().and_then(url_origin_key);
        if matches!(event, PageLoad::Started) {
            let mut policy = self.policy_state.borrow_mut();
            policy.last_origin = next_origin.clone();
            policy.provisional_origin = None;
        }
        if matches!(event, PageLoad::Started) && prev_origin != next_origin {
            cx.emit(BrowserEvent::NavigationOriginChanged {
                url: self.current_url.clone(),
            });
        }
        self.refresh_navigation_state();
        self.echo_page_url(cx);
        cx.notify();
    }

    fn title_changed(&mut self, title: String, cx: &mut Context<Self>) {
        let title = (!title.trim().is_empty()).then_some(title);
        if self.page_title != title {
            self.page_title = title;
            cx.notify();
        }
    }

    fn refresh_navigation_state(&mut self) {
        if let Some(host) = &self.host {
            self.can_go_back = host.can_go_back()
                || (self.load_failure.is_some() && self.committed_url().is_some());
            self.can_go_forward = host.can_go_forward();
        }
    }

    fn committed_url(&self) -> Option<String> {
        self.host.as_ref().and_then(|host| host.committed_url())
    }

    fn retry_failed_load(&mut self, cx: &mut Context<Self>) {
        if let Some(url) = self
            .load_failure
            .as_ref()
            .map(|failure| failure.url.clone())
        {
            self.navigate_to_url(url, cx);
        }
    }

    fn echo_page_url(&mut self, cx: &mut Context<Self>) {
        if self.address_dirty {
            return;
        }
        let Some(url) = self.current_url.clone() else {
            return;
        };
        let shown = display_url(&url).to_owned();
        self.address.update(cx, |address, cx| {
            if address.content() != shown {
                address.set_content(shown, cx);
            }
        });
        self.address_dirty = false;
    }

    fn navigate_to_input(&mut self, raw: String, cx: &mut Context<Self>) {
        let Some(target) = resolve_address(&raw) else {
            return;
        };
        let url = match target {
            AddressTarget::Url(url) => url,
            AddressTarget::Search(query) => search_url(&query),
        };
        self.navigate_to_url(url, cx);
    }

    pub fn navigate_to_url(&mut self, url: String, cx: &mut Context<Self>) {
        self.navigate_to_url_with_policy(url, true, true, cx);
    }

    pub fn navigate_for_agent(&mut self, url: String, cx: &mut Context<Self>) -> bool {
        self.navigate_to_url_with_policy(url, false, false, cx)
    }

    pub fn navigate_and_wait(
        &mut self,
        url: String,
        wait_until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        self.last_blocked_url = None;
        if !self.navigate_to_url_with_policy(url, false, false, cx) {
            if let Some(blocked) = self.last_blocked_url.take() {
                return Task::ready(Err(NavWaitError::Blocked(blocked)));
            }
            return Task::ready(Err(NavWaitError::Unavailable(
                "webview could not start navigation".into(),
            )));
        }
        self.wait_for_nav_event(
            self.active_nav_id,
            self.navigation_epoch + 1,
            None,
            wait_until,
            timeout,
            cx,
        )
    }

    pub fn go_back_and_wait(
        &mut self,
        wait_until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        let Some(host) = &self.host else {
            return Task::ready(Err(NavWaitError::Unavailable("webview not ready".into())));
        };
        self.last_blocked_url = None;
        if self.load_failure.is_some()
            && let Some(url) = self.committed_url()
        {
            let info = host::navigation::NavigationActionInfo {
                url: Some(url.clone()),
                is_main_frame: true,
                navigation_type: WKNavigationType::BackForward,
                should_perform_download: false,
                user_gesture: false,
            };
            let policy = self
                .policy_state
                .borrow()
                .navigation_action_policy
                .as_ref()
                .map(|f| f(&info));
            if policy == Some(WKNavigationActionPolicy::Cancel) {
                self.handle_navigation_blocked(url.clone(), cx);
                return Task::ready(Err(NavWaitError::Blocked(url)));
            }
            self.go_back(cx);
            return Task::ready(Ok(()));
        }
        if !host.can_go_back() {
            return Task::ready(Err(NavWaitError::Failed(
                "Cannot go back: no back history entry".into(),
            )));
        }
        let nav_id = host.go_back();
        self.active_nav_id = nav_id;
        self.loading = true;
        self.refresh_navigation_state();
        cx.notify();
        self.wait_for_nav_event(
            nav_id,
            self.navigation_epoch + 1,
            None,
            wait_until,
            timeout,
            cx,
        )
    }

    pub fn go_forward_and_wait(
        &mut self,
        wait_until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        let Some(host) = &self.host else {
            return Task::ready(Err(NavWaitError::Unavailable("webview not ready".into())));
        };
        self.last_blocked_url = None;
        if !host.can_go_forward() {
            return Task::ready(Err(NavWaitError::Failed(
                "Cannot go forward: no forward history entry".into(),
            )));
        }
        let nav_id = host.go_forward();
        self.active_nav_id = nav_id;
        self.loading = true;
        self.refresh_navigation_state();
        cx.notify();
        self.wait_for_nav_event(
            nav_id,
            self.navigation_epoch + 1,
            None,
            wait_until,
            timeout,
            cx,
        )
    }

    pub fn reload_and_wait(
        &mut self,
        hard: bool,
        wait_until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        let Some(host) = &self.host else {
            return Task::ready(Err(NavWaitError::Unavailable("webview not ready".into())));
        };
        if !self.navigation_requested {
            return Task::ready(Err(NavWaitError::Unavailable(
                "No page has been loaded yet".into(),
            )));
        }
        self.last_blocked_url = None;
        if let Some(failure) = self.load_failure.take() {
            return self.navigate_and_wait(failure.url, wait_until, timeout, cx);
        }
        let nav_id = if hard {
            host.reload_from_origin()
        } else {
            host.reload()
        };
        self.active_nav_id = nav_id;
        self.loading = true;
        self.refresh_navigation_state();
        cx.notify();
        self.wait_for_nav_event(
            nav_id,
            self.navigation_epoch + 1,
            None,
            wait_until,
            timeout,
            cx,
        )
    }

    pub fn wait_for_load_state(
        &mut self,
        wait_until: WaitUntil,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), NavWaitError>> {
        if wait_until == WaitUntil::None {
            return Task::ready(Ok(()));
        }
        if let Some(failure) = &self.load_failure {
            return Task::ready(Err(NavWaitError::Failed(failure.message.clone())));
        }
        if !self.navigation_requested || !self.loading {
            return Task::ready(Ok(()));
        }
        let already_committed = self.committed_nav_id.is_some()
            && self.committed_nav_id == self.active_nav_id
            && self.document_generation > 0;
        let target_epoch = if already_committed {
            self.navigation_epoch
        } else {
            self.navigation_epoch + 1
        };
        let committed_doc_gen = (already_committed && wait_until == WaitUntil::DomContentLoaded)
            .then_some(self.document_generation);
        self.wait_for_nav_event(
            self.active_nav_id,
            target_epoch,
            committed_doc_gen,
            wait_until,
            timeout,
            cx,
        )
    }

    fn navigate_to_url_with_policy(
        &mut self,
        url: String,
        focus_page: bool,
        user_gesture: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        self.last_blocked_url = None;
        if !focus_page {
            let info = host::navigation::NavigationActionInfo {
                url: Some(url.clone()),
                is_main_frame: true,
                navigation_type: WKNavigationType::Other,
                should_perform_download: false,
                user_gesture,
            };
            let policy = self
                .policy_state
                .borrow()
                .navigation_action_policy
                .as_ref()
                .map(|f| f(&info));
            if policy == Some(WKNavigationActionPolicy::Cancel) {
                self.handle_navigation_blocked(url, cx);
                return false;
            }
        }
        let Some(host) = &self.host else {
            return false;
        };
        let (started, nav_id) = host.load_url(&url);
        if !started {
            return false;
        }
        self.active_nav_id = nav_id;
        self.navigation_requested = true;
        self.loading = true;
        self.picker_active = false;
        self.current_url = Some(url);
        self.address_dirty = false;
        self.echo_page_url(cx);
        if focus_page {
            self.focus_page(cx);
        }
        cx.notify();
        true
    }

    /// Load a local file (PDF, HTML, etc.) into the embedded preview without
    /// stealing keyboard focus away from the rest of the workspace.
    pub fn load_local_file(
        &mut self,
        file_path: &Path,
        read_access_dir: &Path,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = &self.host else {
            return;
        };
        host.load_local_file(file_path, read_access_dir);
        self.navigation_requested = true;
        self.loading = true;
        self.load_failure = None;
        self.page_title = None;
        self.snapshot = None;
        self.picker_active = false;
        self.clear_captured_logs();
        self.current_url = url::Url::from_file_path(file_path).ok().map(Into::into);
        self.address_dirty = false;
        self.echo_page_url(cx);
        cx.notify();
    }

    /// Render an in-memory HTML document (dirty buffer or attachment) in the
    /// embedded preview without stealing focus.
    pub fn load_html_string(
        &mut self,
        html: String,
        base_dir: Option<&Path>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = &self.host else {
            return;
        };
        host.load_html_string(&html, base_dir);
        self.navigation_requested = true;
        self.loading = true;
        self.load_failure = None;
        self.page_title = None;
        self.snapshot = None;
        self.picker_active = false;
        self.clear_captured_logs();
        self.current_url = base_dir
            .and_then(|dir| url::Url::from_file_path(dir).ok())
            .map(Into::into);
        self.address_dirty = false;
        self.echo_page_url(cx);
        cx.notify();
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    fn focus_page(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = self.host.clone() {
            cx.foreground_executor()
                .spawn(async move {
                    host.focus();
                })
                .detach();
        }
    }

    pub fn focus_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigation_requested {
            self.focus_page(cx);
            window.focus(&self.focus_handle, cx);
        } else if self.show_toolbar {
            self.focus_address(window, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    pub fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.address.update(cx, |address, cx| {
            address.select_all_text(cx);
        });
        window.focus(&self.address.read(cx).focus(), cx);
        self.reclaim_native_keyboard(cx);
        cx.notify();
    }

    fn restore_address(&mut self, cx: &mut Context<Self>) {
        self.address_dirty = false;
        self.echo_page_url(cx);
        cx.notify();
    }

    pub fn sync_native_state(
        &mut self,
        surface_visible: bool,
        occluded: bool,
        cx: &mut Context<Self>,
    ) {
        let occlusion_started = occluded && !self.occluded;
        self.occluded = occluded;

        let Some(host) = self.host.clone() else {
            self.surface_visible = false;
            return;
        };
        let has_page = self.navigation_requested && self.load_failure.is_none();

        if surface_visible && has_page && occlusion_started && !self.snapshot_pending {
            self.request_snapshot(cx);
        }
        if !occluded && (self.snapshot.is_some() || self.snapshot_pending) {
            self.snapshot = None;
            self.snapshot_pending = false;
            self.snapshot_epoch += 1;
        }

        let covered_by_snapshot = occluded && !self.snapshot_pending;
        let show = surface_visible && has_page && !covered_by_snapshot;
        let became_visible = show && !self.surface_visible;
        self.surface_visible = show;

        if !show && host.native_focus_within() {
            self.reclaim_native_keyboard(cx);
        }
        host.set_visible(show);

        if self.show_toolbar && show && !self.loading && !self.console_poll_active {
            self.start_console_poll(cx);
        }
        if became_visible && self.show_toolbar && !self.loading {
            self.refresh_page_logs_detached(cx);
        }
    }

    fn request_snapshot(&mut self, cx: &mut Context<Self>) {
        use objc2_app_kit::NSImage;
        use objc2_foundation::NSError;

        let Some(host) = &self.host else {
            return;
        };
        self.snapshot_pending = true;
        let epoch = self.snapshot_epoch;
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };
        let completion = block2::RcBlock::new(move |image: *mut NSImage, _: *mut NSError| {
            let render_image = unsafe { image.as_ref() }.and_then(snapshot_render_image);
            deferred.update(move |this, cx| {
                if this.snapshot_epoch == epoch {
                    this.snapshot_pending = false;
                    if this.occluded {
                        this.snapshot = render_image;
                    }
                    cx.notify();
                }
            });
        });
        unsafe {
            host.wk()
                .takeSnapshotWithConfiguration_completionHandler(None, &completion)
        };
    }

    fn reconcile_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let natively_focused = self
            .host
            .as_ref()
            .is_some_and(|host| host.native_focus_within());
        let window_focus = window.focused(cx);
        let native_became_focused = natively_focused && !self.was_natively_focused;
        let window_focus_changed = window_focus != self.last_window_focus;
        let focus_on_gpui_control = window_focus
            .as_ref()
            .is_some_and(|focus| *focus != self.focus_handle);

        if natively_focused && window_focus_changed && focus_on_gpui_control {
            self.reclaim_native_keyboard(cx);
        } else if native_became_focused && !window_focus_changed {
            if self.address.read(cx).focus().is_focused(window) {
                self.reclaim_native_keyboard(cx);
            } else {
                window.focus(&self.focus_handle, cx);
            }
        }

        self.was_natively_focused = natively_focused;
        self.last_window_focus = window_focus;
    }

    fn reclaim_native_keyboard(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = self.host.clone() {
            cx.foreground_executor()
                .spawn(async move {
                    host.focus_parent();
                })
                .detach();
        }
    }

    fn estimated_progress(&self) -> f64 {
        self.host
            .as_ref()
            .map(|host| unsafe { host.wk().estimatedProgress() })
            .unwrap_or(0.0)
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.load_failure.is_some()
            && let Some(url) = self.committed_url()
        {
            self.load_failure = None;
            self.current_url = Some(url);
            self.address_dirty = false;
            self.echo_page_url(cx);
            self.refresh_navigation_state();
            cx.notify();
            return;
        }
        if let Some(host) = &self.host {
            self.active_nav_id = host.go_back();
            self.refresh_navigation_state();
            cx.notify();
        }
    }

    fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            self.active_nav_id = host.go_forward();
            self.refresh_navigation_state();
            cx.notify();
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.load_failure.is_some() {
            return self.retry_failed_load(cx);
        }
        if let Some(host) = &self.host
            && self.navigation_requested
        {
            self.active_nav_id = host.reload();
            self.loading = true;
            cx.notify();
        }
    }

    fn hard_reload(&mut self, cx: &mut Context<Self>) {
        if self.load_failure.is_some() {
            return self.retry_failed_load(cx);
        }
        if let Some(host) = &self.host
            && self.navigation_requested
        {
            self.active_nav_id = host.reload_from_origin();
            self.loading = true;
            cx.notify();
        }
    }

    fn stop_loading(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.stop_loading();
            self.loading = false;
            {
                let fallback_origin = self
                    .committed_url()
                    .as_deref()
                    .and_then(url_origin_key)
                    .or_else(|| self.committed_origin());
                let mut policy = self.policy_state.borrow_mut();
                policy.provisional_origin = None;
                policy.last_origin = fallback_origin;
            }
            self.refresh_navigation_state();
            cx.notify();
        }
    }

    fn toggle_devtools(&mut self) {
        if let Some(host) = &self.host {
            if host.is_devtools_open() {
                host.close_devtools();
            } else {
                host.open_devtools();
            }
        }
    }

    fn open_external(&self, cx: &mut Context<Self>) {
        if let Some(url) = &self.current_url {
            cx.open_url(url);
        }
    }

    fn perform_editing_selector(&self, selector: objc2::runtime::Sel) {
        use objc2::runtime::{AnyObject, NSObjectProtocol};

        if let Some(host) = &self.host {
            let view = host.ns_view();
            if !view.respondsToSelector(selector) {
                return;
            }
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: *mut AnyObject =
                unsafe { objc2::msg_send![view, performSelector: selector, withObject: nil] };
        }
    }

    fn webview_copy(&self) {
        self.perform_editing_selector(objc2::sel!(copy:));
    }

    fn webview_cut(&self) {
        self.perform_editing_selector(objc2::sel!(cut:));
    }

    fn webview_paste(&self) {
        self.perform_editing_selector(objc2::sel!(paste:));
    }

    fn webview_select_all(&self) {
        self.perform_editing_selector(objc2::sel!(selectAll:));
    }

    // -------------------------------------------------------------------------
    // Page-world console / network drain & untrusted validation
    // -------------------------------------------------------------------------

    fn clear_captured_logs(&mut self) {
        self.console_entries.clear();
        self.console_bytes = 0;
        self.network_entries.clear();
        self.network_bytes = 0;
        self.console_error_count = 0;
    }

    fn ingest_untrusted_drain(&mut self, raw: &str, cx: &mut Context<Self>) {
        let parsed = parse_untrusted_page_drain(raw);
        for entry in parsed.console {
            self.console_seq += 1;
            let text_bytes = entry.text.len() + entry.source.len();
            let stored = BrowserConsoleEntry {
                seq: self.console_seq,
                level: entry.level,
                text: entry.text,
                source: entry.source,
                ts: entry.ts,
            };
            self.console_bytes += text_bytes;
            self.console_entries.push_back(stored);
            while self.console_entries.len() > MAX_RUST_LOG_ENTRIES
                || (self.console_bytes > MAX_RUST_LOG_BYTES && self.console_entries.len() > 1)
            {
                if let Some(removed) = self.console_entries.pop_front() {
                    self.console_bytes = self
                        .console_bytes
                        .saturating_sub(removed.text.len() + removed.source.len());
                }
            }
        }
        for entry in parsed.network {
            self.network_seq += 1;
            let text_bytes =
                entry.method.len() + entry.url.len() + entry.error.as_ref().map_or(0, String::len);
            let stored = BrowserNetworkEntry {
                seq: self.network_seq,
                method: entry.method,
                url: entry.url,
                status: entry.status,
                ok: entry.ok,
                duration_ms: entry.duration_ms,
                error: entry.error,
            };
            self.network_bytes += text_bytes;
            self.network_entries.push_back(stored);
            while self.network_entries.len() > MAX_RUST_LOG_ENTRIES
                || (self.network_bytes > MAX_RUST_LOG_BYTES && self.network_entries.len() > 1)
            {
                if let Some(removed) = self.network_entries.pop_front() {
                    let removed_bytes = removed.method.len()
                        + removed.url.len()
                        + removed.error.as_ref().map_or(0, String::len);
                    self.network_bytes = self.network_bytes.saturating_sub(removed_bytes);
                }
            }
        }
        let next_error_count = self
            .console_entries
            .iter()
            .filter(|e| e.level == "error")
            .count();
        if self.console_error_count != next_error_count {
            self.console_error_count = next_error_count;
            cx.notify();
        }
    }

    fn drain_page_logs(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.drain_page_logs_with_timeout(Duration::from_secs(5), cx)
    }

    fn drain_page_logs_with_timeout(
        &mut self,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let Some(host) = &self.host else {
            return Task::ready(Err("webview not ready".into()));
        };
        if !self.show_toolbar || !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Ok(()));
        }
        let doc_gen = self.document_generation;
        let script = format!(
            "const fn = window[{key}];\nreturn typeof fn === 'function' ? JSON.stringify(fn()) : null;",
            key = serde_json::to_string(&self.page_drain_key).unwrap_or_else(|_| "\"\"".into()),
        );
        let (tx, rx) = smol::channel::bounded(1);
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };
        host.call_async_js(JsWorld::Page, &script, None, move |result| {
            deferred.update(move |this, cx| {
                if this.document_generation == doc_gen
                    && let Ok(Some(json_str)) = &result
                {
                    this.ingest_untrusted_drain(json_str, cx);
                }
                let _ = tx.try_send(result.map(|_| ()));
            });
        });
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move { rx.recv().await.unwrap_or(Err("cancelled".into())) },
                async move {
                    bg.timer(timeout).await;
                    Err("page log drain timed out".into())
                },
            )
            .await
        })
    }

    fn refresh_page_logs_detached(&mut self, cx: &mut Context<Self>) {
        self.drain_page_logs(cx).detach();
    }

    fn schedule_finish_log_drain(&mut self, cx: &mut Context<Self>) {
        self.refresh_page_logs_detached(cx);
        let weak = cx.entity().downgrade();
        let doc_gen = self.document_generation;
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.document_generation == doc_gen && !this.loading {
                    this.refresh_page_logs_detached(cx);
                }
            });
        })
        .detach();
    }

    fn start_console_poll(&mut self, cx: &mut Context<Self>) {
        if self.console_poll_active {
            return;
        }
        self.console_poll_active = true;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if !this.show_toolbar
                            || !this.surface_visible
                            || !this.navigation_requested
                            || this.loading
                            || this.load_failure.is_some()
                        {
                            this.console_poll_active = false;
                            return false;
                        }
                        this.refresh_page_logs_detached(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn read_console_entries(
        &mut self,
        since_seq: u64,
        level: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<(u64, Vec<BrowserConsoleEntry>), String>> {
        self.read_console_entries_with_timeout(since_seq, level, Duration::from_secs(5), cx)
    }

    pub fn read_console_entries_with_timeout(
        &mut self,
        since_seq: u64,
        level: &str,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<(u64, Vec<BrowserConsoleEntry>), String>> {
        let level = level.to_owned();
        let drain = self.drain_page_logs_with_timeout(timeout, cx);
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = drain.await;
            weak.read_with(cx, |this, _| {
                let entries = this
                    .console_entries
                    .iter()
                    .filter(|e| e.seq > since_seq)
                    .filter(|e| match level.as_str() {
                        "error" => e.level == "error",
                        "warn" => e.level == "error" || e.level == "warn",
                        _ => true,
                    })
                    .cloned()
                    .collect();
                (this.console_seq, entries)
            })
            .map_err(|_| "browser closed".to_owned())
        })
    }

    pub fn read_network_entries(
        &mut self,
        since_seq: u64,
        failed_only: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(u64, Vec<BrowserNetworkEntry>), String>> {
        let drain = self.drain_page_logs(cx);
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = drain.await;
            weak.read_with(cx, |this, _| {
                let entries = this
                    .network_entries
                    .iter()
                    .filter(|e| e.seq > since_seq)
                    .filter(|e| !failed_only || !e.ok)
                    .cloned()
                    .collect();
                (this.network_seq, entries)
            })
            .map_err(|_| "browser closed".to_owned())
        })
    }

    pub fn drain_console_errors_since(
        &mut self,
        since_seq: u64,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<BrowserConsoleEntry>, String>> {
        self.drain_console_errors_since_with_timeout(since_seq, Duration::from_secs(5), cx)
    }

    pub fn drain_console_errors_since_with_timeout(
        &mut self,
        since_seq: u64,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<BrowserConsoleEntry>, String>> {
        let task = self.read_console_entries_with_timeout(since_seq, "error", timeout, cx);
        cx.foreground_executor()
            .spawn(async move { task.await.map(|(_, entries)| entries) })
    }

    pub fn perform_dom_action(
        &mut self,
        params: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Task<Result<DomActionResult, String>> {
        let task = self.perform_dom_action_with_timeout(params, Duration::from_secs(30), cx);
        cx.foreground_executor().spawn(async move {
            task.await.map_err(|err| match err {
                DomActionError::Timeout => "DOM action timed out".into(),
                DomActionError::Unavailable(msg) => msg,
            })
        })
    }

    pub fn perform_dom_action_with_timeout(
        &mut self,
        params: serde_json::Value,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<DomActionResult, DomActionError>> {
        let Some(host) = &self.host else {
            return Task::ready(Err(DomActionError::Unavailable("webview not ready".into())));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err(DomActionError::Unavailable("no page loaded".into())));
        }
        let timeout = timeout.min(Duration::from_millis(30_000));
        let input_json = params.to_string();
        let body = format!(
            "if (!globalThis.__rakuInspector) {{ {INSPECTOR_JS} }}\n\
             const args = JSON.parse(input);\n\
             const res = await globalThis.__rakuInspector.act(args);\n\
             return JSON.stringify(res);"
        );
        let (tx, rx) = smol::channel::bounded(1);
        host.call_async_js(
            JsWorld::DefaultClient,
            &body,
            Some(&input_json),
            move |res| {
                let parsed = res.map_err(DomActionError::Unavailable).and_then(|opt| {
                    let raw = opt.ok_or_else(|| {
                        DomActionError::Unavailable("empty DOM action response".to_owned())
                    })?;
                    serde_json::from_str::<DomActionResult>(&raw).map_err(|err| {
                        DomActionError::Unavailable(format!("invalid DOM action payload: {err}"))
                    })
                });
                let _ = tx.try_send(parsed);
            },
        );
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move {
                    rx.recv().await.unwrap_or_else(|_| {
                        Err(DomActionError::Unavailable(
                            "DOM action channel closed".into(),
                        ))
                    })
                },
                async move {
                    bg.timer(timeout).await;
                    Err(DomActionError::Timeout)
                },
            )
            .await
        })
    }

    pub fn eval_page_js(
        &mut self,
        expression: String,
        await_promise: bool,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) -> Task<Result<PageEvalResult, PageEvalError>> {
        let Some(host) = &self.host else {
            return Task::ready(Err(PageEvalError::Unavailable("webview not ready".into())));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err(PageEvalError::Unavailable("no page loaded".into())));
        }
        let timeout = timeout.min(Duration::from_millis(15_000));
        let input_json = serde_json::json!({
            "expression": expression,
            "awaitPromise": await_promise,
            "maxChars": 32768usize,
        })
        .to_string();
        let body = r#"
const args = JSON.parse(input);
try {
  let result = (0, eval)(args.expression);
  if (args.awaitPromise && result && (typeof result === "object" || typeof result === "function") && typeof result.then === "function") {
    result = await result;
  }
  if (result === undefined) {
    return JSON.stringify({ ok: true, isUndefined: true, valueJson: "null", truncated: false });
  }
  let encoded;
  if (typeof result === "bigint") {
    encoded = JSON.stringify(result.toString() + "n");
  } else {
    try {
      encoded = JSON.stringify(result);
      if (encoded === undefined) {
        encoded = JSON.stringify(String(result));
      }
    } catch (_serErr) {
      encoded = JSON.stringify(String(result));
    }
  }
  const maxChars = args.maxChars || 32768;
  let truncated = false;
  if (encoded.length > maxChars) {
    encoded = encoded.slice(0, maxChars);
    truncated = true;
  }
  return JSON.stringify({ ok: true, isUndefined: false, valueJson: encoded, truncated });
} catch (err) {
  const message = err && err.stack ? String(err.stack) : (err && err.message ? String(err.message) : String(err));
  return JSON.stringify({ ok: false, error: message });
}
"#;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawEvalOutcome {
            ok: bool,
            #[serde(default)]
            value_json: Option<String>,
            #[serde(default)]
            truncated: bool,
            #[serde(default)]
            error: Option<String>,
        }

        let (tx, rx) = smol::channel::bounded(1);
        host.call_async_js(JsWorld::Page, body, Some(&input_json), move |res| {
            let outcome = match res {
                Ok(Some(raw)) => match serde_json::from_str::<RawEvalOutcome>(&raw) {
                    Ok(decoded) if decoded.ok => {
                        let raw_val = decoded.value_json.unwrap_or_else(|| "null".to_owned());
                        let value = if decoded.truncated {
                            serde_json::Value::String(format!("{raw_val}…"))
                        } else {
                            serde_json::from_str(&raw_val)
                                .unwrap_or(serde_json::Value::String(raw_val))
                        };
                        Ok(PageEvalResult {
                            value,
                            truncated: decoded.truncated,
                        })
                    }
                    Ok(decoded) => Err(PageEvalError::JsException(
                        decoded.error.unwrap_or_else(|| "JavaScript error".into()),
                    )),
                    Err(err) => Err(PageEvalError::Unavailable(format!(
                        "invalid eval response: {err}"
                    ))),
                },
                Ok(None) => Err(PageEvalError::Unavailable("empty eval response".into())),
                Err(err) => Err(PageEvalError::JsException(err)),
            };
            let _ = tx.try_send(outcome);
        });
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move {
                    rx.recv().await.unwrap_or_else(|_| {
                        Err(PageEvalError::Unavailable("eval cancelled".into()))
                    })
                },
                async move {
                    bg.timer(timeout).await;
                    Err(PageEvalError::Timeout)
                },
            )
            .await
        })
    }

    fn send_console_errors_to_agent(&mut self, cx: &mut Context<Self>) {
        let task = self.read_console_entries(0, "error", cx);
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok((_, entries)) = task.await else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if entries.is_empty() {
                    return;
                }
                let url = this.current_url.clone().unwrap_or_default();
                let title = this.page_title.clone().unwrap_or_default();
                cx.emit(BrowserEvent::SendConsoleErrors {
                    url,
                    title,
                    entries,
                });
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Inspector, selection, picker, and off-UI-thread screenshots
    // -------------------------------------------------------------------------

    pub fn capture_dom_snapshot(
        &mut self,
        max_nodes: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<BrowserSnapshot, String>> {
        let Some(host) = &self.host else {
            return Task::ready(Err("webview not ready".into()));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err("no page loaded".into()));
        }
        self.snapshot_id += 1;
        let snapshot_id = self.snapshot_id;
        let max_nodes = max_nodes.clamp(1, 1000);
        let input_json = serde_json::json!({
            "snapshotId": snapshot_id,
            "maxNodes": max_nodes,
        })
        .to_string();
        let body = format!(
            "if (!globalThis.__rakuInspector) {{ {INSPECTOR_JS} }}\n\
             const args = JSON.parse(input);\n\
             return JSON.stringify(globalThis.__rakuInspector.snapshot(args.snapshotId, args.maxNodes));"
        );
        let (tx, rx) = smol::channel::bounded(1);
        host.call_async_js(
            JsWorld::DefaultClient,
            &body,
            Some(&input_json),
            move |res| {
                let parsed = res.and_then(|opt| {
                    let raw = opt.ok_or_else(|| "empty snapshot response".to_owned())?;
                    serde_json::from_str::<BrowserSnapshot>(&raw)
                        .map_err(|err| format!("invalid snapshot payload: {err}"))
                });
                let _ = tx.try_send(parsed);
            },
        );
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move { rx.recv().await.unwrap_or(Err("cancelled".into())) },
                async move {
                    bg.timer(Duration::from_secs(15)).await;
                    Err("snapshot timed out".into())
                },
            )
            .await
        })
    }

    pub fn capture_selection(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Result<BrowserSelection, String>> {
        let Some(host) = &self.host else {
            return Task::ready(Err("webview not ready".into()));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err("no page loaded".into()));
        }
        let body = format!(
            "if (!globalThis.__rakuInspector) {{ {INSPECTOR_JS} }}\n\
             return JSON.stringify(globalThis.__rakuInspector.selection());"
        );
        let (tx, rx) = smol::channel::bounded(1);
        host.call_async_js(JsWorld::DefaultClient, &body, None, move |res| {
            let parsed = res.and_then(|opt| {
                let raw = opt.ok_or_else(|| "empty selection response".to_owned())?;
                serde_json::from_str::<BrowserSelection>(&raw)
                    .map_err(|err| format!("invalid selection payload: {err}"))
            });
            let _ = tx.try_send(parsed);
        });
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move { rx.recv().await.unwrap_or(Err("cancelled".into())) },
                async move {
                    bg.timer(Duration::from_secs(15)).await;
                    Err("selection capture timed out".into())
                },
            )
            .await
        })
    }

    pub fn capture_selector_rect(
        &self,
        selector: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<(ElementRect, f64, f64), SelectorRectError>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SelectorRectResult {
            error: Option<String>,
            message: Option<String>,
            rect: Option<ElementRect>,
            viewport_width: Option<f64>,
            viewport_height: Option<f64>,
        }

        let Some(host) = &self.host else {
            return Task::ready(Err(SelectorRectError::Unavailable(
                "webview not ready".into(),
            )));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err(SelectorRectError::Unavailable("no page loaded".into())));
        }
        let input_json = serde_json::json!({ "selector": selector }).to_string();
        let body = format!(
            "if (!globalThis.__rakuInspector) {{ {INSPECTOR_JS} }}\n\
             const args = JSON.parse(input);\n\
             return JSON.stringify(globalThis.__rakuInspector.selectorRect(args.selector));"
        );
        let (tx, rx) = smol::channel::bounded(1);
        host.call_async_js(
            JsWorld::DefaultClient,
            &body,
            Some(&input_json),
            move |res| {
                let parsed = res.map_err(SelectorRectError::Unavailable).and_then(|opt| {
                    let raw = opt.ok_or_else(|| {
                        SelectorRectError::Unavailable("empty selector response".to_owned())
                    })?;
                    let decoded: SelectorRectResult =
                        serde_json::from_str(&raw).map_err(|err| {
                            SelectorRectError::Unavailable(format!(
                                "invalid selector rect payload: {err}"
                            ))
                        })?;
                    if let Some(err) = decoded.error {
                        let msg = decoded.message.unwrap_or_else(|| err.clone());
                        if err == "offscreen" {
                            return Err(SelectorRectError::Offscreen(msg));
                        }
                        return Err(SelectorRectError::NotFound(msg));
                    }
                    let rect = decoded.rect.ok_or_else(|| {
                        SelectorRectError::Unavailable("missing element rect".to_owned())
                    })?;
                    let vw = decoded.viewport_width.unwrap_or(1.0);
                    let vh = decoded.viewport_height.unwrap_or(1.0);
                    Ok((rect, vw, vh))
                });
                let _ = tx.try_send(parsed);
            },
        );
        let bg = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            smol::future::race(
                async move {
                    rx.recv()
                        .await
                        .unwrap_or_else(|_| Err(SelectorRectError::Unavailable("cancelled".into())))
                },
                async move {
                    bg.timer(Duration::from_secs(15)).await;
                    Err(SelectorRectError::Unavailable(
                        "selector rect lookup timed out".into(),
                    ))
                },
            )
            .await
        })
    }

    pub fn capture_screenshot_png(
        &self,
        crop: Option<(ElementRect, f64, f64)>,
        max_edge: u32,
        cx: &mut Context<Self>,
    ) -> Task<Result<(u32, u32, Vec<u8>), String>> {
        use objc2_app_kit::NSImage;
        use objc2_foundation::NSError;

        let Some(host) = &self.host else {
            return Task::ready(Err("webview not ready".into()));
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return Task::ready(Err("no page loaded".into()));
        }
        let max_edge = max_edge.clamp(256, MAX_SCREENSHOT_MAX_EDGE);
        let (tx, rx) = smol::channel::bounded::<Result<CapturedBitmap, String>>(1);
        let completion = block2::RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
            if let Some(err) = unsafe { error.as_ref() } {
                let _ = tx.try_send(Err(err.localizedDescription().to_string()));
                return;
            }
            let bitmap = unsafe { image.as_ref() }.and_then(CapturedBitmap::from_ns_image);
            let _ = tx.try_send(bitmap.ok_or_else(|| "failed to read webview snapshot".into()));
        });
        unsafe {
            host.wk()
                .takeSnapshotWithConfiguration_completionHandler(None, &completion);
        }
        let bg = cx.background_executor().clone();
        let bg_timeout = bg.clone();
        cx.foreground_executor().spawn(async move {
            let captured = smol::future::race(
                async move {
                    rx.recv()
                        .await
                        .map_err(|_| "snapshot channel closed".to_owned())?
                },
                async move {
                    bg_timeout.timer(Duration::from_secs(15)).await;
                    Err("snapshot timed out".to_owned())
                },
            )
            .await?;
            bg.spawn(async move { encode_captured_bitmap_png(captured, crop, max_edge) })
                .await
        })
    }

    fn toggle_element_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_active {
            self.cancel_element_picker(cx);
            return;
        }
        let Some(host) = self.host.clone() else {
            return;
        };
        if !self.navigation_requested || self.load_failure.is_some() {
            return;
        }
        self.picker_active = true;
        window.focus(&self.focus_handle, cx);
        cx.notify();

        let body = format!(
            "if (!globalThis.__rakuInspector) {{ {INSPECTOR_JS} }}\n\
             const res = await globalThis.__rakuInspector.pickerStart();\n\
             return JSON.stringify(res);"
        );
        let (tx, rx) = smol::channel::bounded::<Result<Option<String>, String>>(1);
        host.call_async_js(JsWorld::DefaultClient, &body, None, move |res| {
            let _ = tx.try_send(res);
        });
        let doc_gen = self.document_generation;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(raw))) = rx.recv().await else {
                let _ = weak.update(cx, |this, cx| {
                    this.picker_active = false;
                    cx.notify();
                });
                return;
            };
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct ViewportSize {
                width: f64,
                height: f64,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct PickedElementRaw {
                url: String,
                selector: String,
                tag: String,
                text: String,
                bounding_box: ElementRect,
                viewport: ViewportSize,
                computed_styles: serde_json::Value,
            }
            #[derive(Deserialize)]
            struct PickerOutcome {
                status: String,
                element: Option<PickedElementRaw>,
            }
            let outcome = serde_json::from_str::<PickerOutcome>(&raw).ok();
            let picked = match outcome {
                Some(o) if o.status == "picked" => o.element,
                _ => None,
            };
            let Some(picked) = picked else {
                let _ = weak.update(cx, |this, cx| {
                    this.picker_active = false;
                    cx.notify();
                });
                return;
            };
            let screenshot_task = weak
                .update(cx, |this, cx| {
                    this.picker_active = false;
                    cx.notify();
                    if this.document_generation != doc_gen {
                        return None;
                    }
                    Some(this.capture_screenshot_png(
                        Some((
                            picked.bounding_box,
                            picked.viewport.width,
                            picked.viewport.height,
                        )),
                        DEFAULT_SCREENSHOT_MAX_EDGE,
                        cx,
                    ))
                })
                .ok()
                .flatten();

            let screenshot_png = match screenshot_task {
                Some(task) => task.await.ok().map(|(_, _, png)| png),
                None => return,
            };

            let _ = weak.update(cx, |this, cx| {
                if this.document_generation != doc_gen {
                    return;
                }
                let title = this.page_title.clone().unwrap_or_default();
                cx.emit(BrowserEvent::SendPickedElement(PickedBrowserElement {
                    url: picked.url,
                    title,
                    selector: picked.selector,
                    tag: picked.tag,
                    text: picked.text,
                    bounding_box: picked.bounding_box,
                    computed_styles: picked.computed_styles,
                    screenshot_png,
                }));
            });
        })
        .detach();
    }

    fn step_element_picker(&self, delta: isize) {
        if !self.picker_active {
            return;
        }
        if let Some(host) = &self.host {
            let body = format!(
                "if (globalThis.__rakuInspector) {{ globalThis.__rakuInspector.pickerStep({delta}); }} return null;"
            );
            host.call_async_js(JsWorld::DefaultClient, &body, None, |_| {});
        }
    }

    fn confirm_element_picker(&self) {
        if !self.picker_active {
            return;
        }
        if let Some(host) = &self.host {
            host.call_async_js(
                JsWorld::DefaultClient,
                "if (globalThis.__rakuInspector) { globalThis.__rakuInspector.pickerConfirm(); } return null;",
                None,
                |_| {},
            );
        }
    }

    fn cancel_element_picker(&mut self, cx: &mut Context<Self>) {
        if !self.picker_active {
            return;
        }
        self.picker_active = false;
        if let Some(host) = &self.host {
            host.call_async_js(
                JsWorld::DefaultClient,
                "if (globalThis.__rakuInspector) { globalThis.__rakuInspector.pickerCancel(); } return null;",
                None,
                |_| {},
            );
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // UI Rendering
    // -------------------------------------------------------------------------

    fn toolbar_button(
        &self,
        id: &'static str,
        focus_handle: &FocusHandle,
        icon_path: &'static str,
        enabled: bool,
        active: bool,
        tooltip: String,
        theme: Theme,
        on_activate: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let base = div()
            .id(id)
            .track_focus(focus_handle)
            .tab_index(0)
            .tab_stop(enabled)
            .size(px(26.0))
            .rounded(px(6.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent));
        if !enabled {
            return base.child(icon(icon_path, 14.0, theme.text_ghost));
        }
        let on_click_cb = on_activate.clone();
        base.when(active, |el| el.bg(theme.overlay_strong))
            .when(!active, |el| el.hover(|element| element.bg(theme.overlay)))
            .active(|element| element.bg(theme.overlay_strong))
            .child(icon(
                icon_path,
                14.0,
                if active {
                    theme.accent
                } else {
                    theme.text_secondary
                },
            ))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click_cb(this, window, cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    on_activate(this, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn render_console_errors_button(&self, theme: Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let count = self.console_error_count;
        div()
            .id("browser-console-errors")
            .track_focus(&self.console_errors_focus)
            .tab_index(0)
            .tab_stop(true)
            .h(px(24.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.0))
            .cursor_default()
            .bg(theme.danger.opacity(0.12))
            .border_1()
            .border_color(theme.danger.opacity(0.35))
            .focus_visible(|style| style.border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .child(icon("icons/ant/alert-circle.svg", 12.0, theme.danger))
            .child(
                div()
                    .text_size(sp(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .child(count.to_string()),
            )
            .tooltip(Tooltip::text(tr!(
                "browser.send_console_errors",
                count = count
            )))
            .on_click(cx.listener(|this, _, _, cx| {
                this.send_console_errors_to_agent(cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    this.send_console_errors_to_agent(cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let has_page = self.navigation_requested;
        let can_inspect = self.navigation_requested && self.load_failure.is_none();
        let secure = self.current_url.as_deref().is_some_and(is_secure_url);
        let progress = self
            .loading
            .then(|| (self.estimated_progress().clamp(0.04, 1.0) * 1000.0).round() / 1000.0);

        div()
            .h(px(TOOLBAR_HEIGHT))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .border_b_1()
            .border_color(theme.border)
            .child(self.toolbar_button(
                "browser-back",
                &self.back_focus,
                "icons/arrow-left.svg",
                self.can_go_back,
                false,
                tr!("browser.back", shortcut = "⌘["),
                theme,
                |this, _, cx| this.go_back(cx),
                cx,
            ))
            .child(self.toolbar_button(
                "browser-forward",
                &self.forward_focus,
                "icons/arrow-right.svg",
                self.can_go_forward,
                false,
                tr!("browser.forward", shortcut = "⌘]"),
                theme,
                |this, _, cx| this.go_forward(cx),
                cx,
            ))
            .child(if self.loading {
                self.toolbar_button(
                    "browser-stop",
                    &self.reload_focus,
                    "icons/x.svg",
                    true,
                    false,
                    tr!("browser.stop_loading"),
                    theme,
                    |this, _, cx| this.stop_loading(cx),
                    cx,
                )
            } else {
                self.toolbar_button(
                    "browser-reload",
                    &self.reload_focus,
                    "icons/rotate-cw.svg",
                    has_page,
                    false,
                    tr!("browser.reload", shortcut = "⌘R"),
                    theme,
                    |this, _, cx| this.reload(cx),
                    cx,
                )
            })
            .child(
                TextField::new("browser-address", self.address.clone())
                    .icon(
                        if secure {
                            "icons/lock.svg"
                        } else {
                            "icons/globe.svg"
                        },
                        11.0,
                    )
                    .key_context("BrowserAddress")
                    .on_action(cx.listener(|this, _: &BrowserAddressCancel, _, cx| {
                        this.restore_address(cx);
                    }))
                    .min_w_0()
                    .flex_1()
                    .mx(px(4.0))
                    .relative()
                    .when_some(progress, |element, progress| {
                        element.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .h(px(2.0))
                                .w(gpui::relative(progress as f32))
                                .rounded_full()
                                .bg(theme.accent),
                        )
                    }),
            )
            .when(self.console_error_count > 0, |row| {
                row.child(self.render_console_errors_button(theme, cx))
            })
            .child(self.toolbar_button(
                "browser-pick-element",
                &self.picker_focus,
                "icons/target.svg",
                can_inspect,
                self.picker_active,
                if self.picker_active {
                    tr!("browser.cancel_pick_element")
                } else {
                    tr!("browser.pick_element")
                },
                theme,
                |this, window, cx| this.toggle_element_picker(window, cx),
                cx,
            ))
            .child(self.toolbar_button(
                "browser-open-external",
                &self.external_focus,
                "icons/external-link.svg",
                has_page,
                false,
                tr!("browser.open_external"),
                theme,
                |this, _, cx| this.open_external(cx),
                cx,
            ))
    }

    fn render_start_page(&self, theme: Theme) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(48.0))
            .pb(px(40.0))
            .child(icon("icons/globe.svg", 24.0, theme.text_ghost))
            .child(
                div()
                    .mt(px(14.0))
                    .text_size(sp(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("browser.browse_web")),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .max_w(px(310.0))
                    .text_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(theme.text_tertiary)
                    .whitespace_normal()
                    .child(tr!("browser.start_hint", shortcut = "⌘L")),
            )
    }

    fn render_host_error(&self, message: SharedString, theme: Theme) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(48.0))
            .pb(px(40.0))
            .child(icon("icons/alert.svg", 22.0, theme.text_tertiary))
            .child(
                div()
                    .mt(px(14.0))
                    .text_size(sp(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("browser.unavailable")),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .max_w(px(340.0))
                    .text_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(theme.text_tertiary)
                    .whitespace_normal()
                    .child(message),
            )
    }

    fn render_load_failure(
        &self,
        failure: &LoadFailure,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let retry = div()
            .id("browser-retry")
            .tab_index(0)
            .mt(px(16.0))
            .h(px(28.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme.border_strong)
            .flex()
            .items_center()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .text_color(theme.text)
            .cursor_default()
            .focus_visible(|style| style.border_color(theme.accent))
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("browser.retry_tooltip", shortcut = "⌘R")))
            .child(tr!("common.retry"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.retry_failed_load(cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.retry_failed_load(cx);
                    cx.stop_propagation();
                }
            }));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(48.0))
            .pb(px(40.0))
            .child(icon("icons/alert.svg", 22.0, theme.text_tertiary))
            .child(
                div()
                    .mt(px(14.0))
                    .text_size(sp(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("browser.load_failed")),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .max_w(px(340.0))
                    .text_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(theme.text_secondary)
                    .whitespace_normal()
                    .child(failure.message.clone()),
            )
            .when(!failure.url.is_empty(), |element| {
                element.child(
                    div()
                        .mt(px(4.0))
                        .max_w(px(340.0))
                        .text_center()
                        .text_size(sp(12.0))
                        .line_height(sp(16.0))
                        .text_color(theme.text_tertiary)
                        .truncate()
                        .child(display_url(&failure.url).to_owned()),
                )
            })
            .child(retry)
    }

    fn render_page_area(&self, theme: Theme) -> Div {
        let host = self.host.clone();
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .bg(theme.surface)
            .child(
                canvas(
                    move |bounds, _, _| {
                        if let Some(host) = &host {
                            host.sync_bounds(bounds);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when_some(
                self.occluded.then(|| self.snapshot.clone()).flatten(),
                |element, snapshot| {
                    element.child(
                        img(snapshot)
                            .absolute()
                            .size_full()
                            .object_fit(ObjectFit::Fill),
                    )
                },
            )
    }
}

/// A navigation that failed before committing, as the error page shows it.
struct LoadFailure {
    url: String,
    message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavigationErrorKind {
    /// A real failure: show the error page.
    Failed,
    /// Replaced by a newer navigation or stopped by the user.
    Cancelled,
    /// Taken over by something other than the page: a download, a plug-in.
    Handled,
}

fn navigation_error_kind(domain: &str, code: isize) -> NavigationErrorKind {
    const NS_URL_ERROR_CANCELLED: isize = -999;
    const FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE: isize = 102;
    const PLUG_IN_WILL_HANDLE_LOAD: isize = 204;
    match (domain, code) {
        ("NSURLErrorDomain", NS_URL_ERROR_CANCELLED) => NavigationErrorKind::Cancelled,
        ("WebKitErrorDomain", FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE)
        | ("WebKitErrorDomain", PLUG_IN_WILL_HANDLE_LOAD) => NavigationErrorKind::Handled,
        _ => NavigationErrorKind::Failed,
    }
}

#[derive(Clone, Copy)]
enum PageLoad {
    Started,
    Finished,
}

fn decide_navigation_action(
    state: &BrowserPolicyState,
    info: &NavigationActionInfo,
) -> WKNavigationActionPolicy {
    let downloads_blocked =
        state.is_agent_owned || state.downloads_blocked_policy.as_ref().is_some_and(|f| f());
    if info.should_perform_download && downloads_blocked {
        WKNavigationActionPolicy::Cancel
    } else if let Some(policy_fn) = &state.navigation_action_policy {
        policy_fn(info)
    } else if info.should_perform_download {
        WKNavigationActionPolicy::Download
    } else {
        WKNavigationActionPolicy::Allow
    }
}

fn decide_navigation_response(
    state: &BrowserPolicyState,
    info: &NavigationResponseInfo,
) -> WKNavigationResponsePolicy {
    let downloads_blocked =
        state.is_agent_owned || state.downloads_blocked_policy.as_ref().is_some_and(|f| f());
    if !info.can_show_mime_type && downloads_blocked {
        WKNavigationResponsePolicy::Cancel
    } else if let Some(policy_fn) = &state.navigation_response_policy {
        policy_fn(info)
    } else if !info.can_show_mime_type {
        WKNavigationResponsePolicy::Download
    } else {
        WKNavigationResponsePolicy::Allow
    }
}

pub fn url_origin_key(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme == "file" {
        let path = parsed
            .to_file_path()
            .ok()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .unwrap_or_else(|| std::path::PathBuf::from(parsed.path()));
        return Some(format!("file://{}", path.to_string_lossy()));
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default().unwrap_or(0);
    Some(format!("{scheme}://{host}:{port}"))
}

#[derive(Default)]
struct UntrustedDrain {
    console: Vec<BrowserConsoleEntry>,
    network: Vec<BrowserNetworkEntry>,
}

fn clip_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn normalize_log_level(raw: &str) -> &'static str {
    match raw {
        "error" => "error",
        "warn" | "warning" => "warn",
        "info" => "info",
        "debug" => "debug",
        _ => "log",
    }
}

fn parse_untrusted_page_drain(raw: &str) -> UntrustedDrain {
    let Ok(serde_json::Value::Object(root)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return UntrustedDrain::default();
    };
    let mut out = UntrustedDrain::default();
    if let Some(serde_json::Value::Array(items)) = root.get("console") {
        for item in items.iter().take(MAX_RUST_LOG_ENTRIES) {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let level = obj
                .get("level")
                .and_then(|v| v.as_str())
                .map(normalize_log_level)
                .unwrap_or("log")
                .to_owned();
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| clip_str(s, MAX_LOG_TEXT_CHARS))
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let source = obj
                .get("source")
                .and_then(|v| v.as_str())
                .map(|s| clip_str(s, MAX_LOG_SOURCE_CHARS))
                .unwrap_or_default();
            let ts = obj.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
            out.console.push(BrowserConsoleEntry {
                seq: 0,
                level,
                text,
                source,
                ts,
            });
        }
    }
    if let Some(serde_json::Value::Array(items)) = root.get("network") {
        for item in items.iter().take(MAX_RUST_LOG_ENTRIES) {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let method = obj
                .get("method")
                .and_then(|v| v.as_str())
                .map(|s| clip_str(s, 16))
                .unwrap_or_else(|| "GET".to_owned());
            let url = obj
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| clip_str(s, MAX_LOG_URL_CHARS))
                .unwrap_or_default();
            if url.is_empty() {
                continue;
            }
            let status = obj
                .get("status")
                .and_then(|v| v.as_u64())
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(0);
            let ok = obj.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let duration_ms = obj.get("durationMs").and_then(|v| v.as_u64()).unwrap_or(0);
            let error = obj
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| clip_str(s, MAX_LOG_ERROR_CHARS));
            out.network.push(BrowserNetworkEntry {
                seq: 0,
                method,
                url,
                status,
                ok,
                duration_ms,
                error,
            });
        }
    }
    out
}

struct CapturedBitmap {
    width: usize,
    height: usize,
    bytes_per_row: usize,
    samples: usize,
    alpha_first: bool,
    little_endian_words: bool,
    bytes: Vec<u8>,
}

impl CapturedBitmap {
    fn from_ns_image(image: &objc2_app_kit::NSImage) -> Option<Self> {
        use objc2::AnyThread;
        use objc2_app_kit::{NSBitmapFormat, NSBitmapImageRep};

        let cg_image = unsafe {
            image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
        }?;
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &cg_image);
        if rep.isPlanar() || rep.bitsPerSample() != 8 {
            return None;
        }
        let width = usize::try_from(rep.pixelsWide()).ok()?;
        let height = usize::try_from(rep.pixelsHigh()).ok()?;
        let bytes_per_row = usize::try_from(rep.bytesPerRow()).ok()?;
        let samples = usize::try_from(rep.samplesPerPixel()).ok()?;
        let format = rep.bitmapFormat();
        let data = rep.bitmapData();
        if data.is_null() {
            return None;
        }
        let total = bytes_per_row.checked_mul(height)?;
        let raw = unsafe { std::slice::from_raw_parts(data, total) };
        Some(Self {
            width,
            height,
            bytes_per_row,
            samples,
            alpha_first: format.contains(NSBitmapFormat::AlphaFirst),
            little_endian_words: format.contains(NSBitmapFormat::ThirtyTwoBitLittleEndian),
            bytes: raw.to_vec(),
        })
    }
}

fn rgba_from_bitmap(
    bytes: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    samples: usize,
    alpha_first: bool,
    little_endian_words: bool,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || !(3..=4).contains(&samples) {
        return None;
    }
    let row_bytes = width.checked_mul(samples)?;
    if bytes_per_row < row_bytes || bytes.len() < bytes_per_row.checked_mul(height)? {
        return None;
    }

    let [r, g, b] = match (samples, alpha_first, little_endian_words) {
        (4, true, true) => [2, 1, 0],   // B,G,R,A
        (4, false, false) => [0, 1, 2], // R,G,B,A
        (4, true, false) => [1, 2, 3],  // A,R,G,B
        (4, false, true) => [3, 2, 1],  // A,B,G,R
        _ => [0, 1, 2],                 // 3-sample R,G,B
    };
    let alpha = match (samples, alpha_first, little_endian_words) {
        (4, true, true) => Some(3),
        (4, false, false) => Some(3),
        (4, true, false) => Some(0),
        (4, false, true) => Some(0),
        _ => None,
    };

    if (r, g, b, alpha) == (0, 1, 2, Some(3)) && bytes_per_row == row_bytes {
        return Some(bytes[..row_bytes * height].to_vec());
    }

    let mut out = Vec::with_capacity(width * height * 4);
    for row in bytes.chunks_exact(bytes_per_row).take(height) {
        for pixel in row[..row_bytes].chunks_exact(samples) {
            out.extend_from_slice(&[
                pixel[r],
                pixel[g],
                pixel[b],
                alpha.map_or(u8::MAX, |a| pixel[a]),
            ]);
        }
    }
    Some(out)
}

fn encode_captured_bitmap_png(
    captured: CapturedBitmap,
    crop: Option<(ElementRect, f64, f64)>,
    max_edge: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    let rgba = rgba_from_bitmap(
        &captured.bytes,
        captured.width,
        captured.height,
        captured.bytes_per_row,
        captured.samples,
        captured.alpha_first,
        captured.little_endian_words,
    )
    .ok_or_else(|| "unsupported snapshot bitmap layout".to_owned())?;

    let mut img = RgbaImage::from_raw(captured.width as u32, captured.height as u32, rgba)
        .ok_or_else(|| "invalid snapshot image dimensions".to_owned())?;

    if let Some((rect, vp_w, vp_h)) = crop {
        let sx = f64::from(img.width()) / vp_w.max(1.0);
        let sy = f64::from(img.height()) / vp_h.max(1.0);
        let pad_x = 8.0 * sx;
        let pad_y = 8.0 * sy;
        let left = ((rect.x * sx - pad_x).floor())
            .clamp(0.0, f64::from(img.width().saturating_sub(1))) as u32;
        let top = ((rect.y * sy - pad_y).floor())
            .clamp(0.0, f64::from(img.height().saturating_sub(1))) as u32;
        let right = ((rect.x + rect.width) * sx + pad_x)
            .ceil()
            .clamp(f64::from(left + 1), f64::from(img.width())) as u32;
        let bottom = ((rect.y + rect.height) * sy + pad_y)
            .ceil()
            .clamp(f64::from(top + 1), f64::from(img.height())) as u32;
        let cw = right.saturating_sub(left).max(1);
        let ch = bottom.saturating_sub(top).max(1);
        img = imageops::crop_imm(&img, left, top, cw, ch).to_image();
    }

    let longest = img.width().max(img.height());
    if longest > max_edge {
        let scale = f64::from(max_edge) / f64::from(longest);
        let nw = ((f64::from(img.width()) * scale).round() as u32).max(1);
        let nh = ((f64::from(img.height()) * scale).round() as u32).max(1);
        img = imageops::resize(&img, nw, nh, imageops::FilterType::Triangle);
    }

    for attempt in 0..4 {
        let mut png = Vec::new();
        let encoder = PngEncoder::new(Cursor::new(&mut png));
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|err| format!("png encode failed: {err}"))?;
        if png.len() <= MAX_PNG_BYTES || attempt == 3 {
            if png.len() > MAX_PNG_BYTES {
                return Err("screenshot exceeds 1.5 MiB limit".to_owned());
            }
            return Ok((img.width(), img.height(), png));
        }
        let nw = ((f64::from(img.width()) * 0.75).round() as u32).max(1);
        let nh = ((f64::from(img.height()) * 0.75).round() as u32).max(1);
        img = imageops::resize(&img, nw, nh, imageops::FilterType::Triangle);
    }
    Err("screenshot encode failed".to_owned())
}

fn snapshot_render_image(image: &objc2_app_kit::NSImage) -> Option<Arc<gpui::RenderImage>> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSBitmapFormat, NSBitmapImageRep};

    let cg_image =
        unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }?;
    let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &cg_image);
    if rep.isPlanar() || rep.bitsPerSample() != 8 {
        return None;
    }
    let width = usize::try_from(rep.pixelsWide()).ok()?;
    let height = usize::try_from(rep.pixelsHigh()).ok()?;
    let bytes_per_row = usize::try_from(rep.bytesPerRow()).ok()?;
    let samples = usize::try_from(rep.samplesPerPixel()).ok()?;
    let format = rep.bitmapFormat();
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, bytes_per_row.checked_mul(height)?) };
    let bgra = bgra_from_bitmap(
        bytes,
        width,
        height,
        bytes_per_row,
        samples,
        format.contains(NSBitmapFormat::AlphaFirst),
        format.contains(NSBitmapFormat::ThirtyTwoBitLittleEndian),
    )?;
    let buffer = RgbaImage::from_raw(width as u32, height as u32, bgra)?;
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        buffer,
    )])))
}

fn bgra_from_bitmap(
    bytes: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    samples: usize,
    alpha_first: bool,
    little_endian_words: bool,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || !(3..=4).contains(&samples) {
        return None;
    }
    let row_bytes = width.checked_mul(samples)?;
    if bytes_per_row < row_bytes || bytes.len() < bytes_per_row.checked_mul(height)? {
        return None;
    }

    let [b, g, r] = match (samples, alpha_first, little_endian_words) {
        (4, true, true) => [0, 1, 2],
        (4, false, false) => [2, 1, 0],
        (4, true, false) => [3, 2, 1],
        (4, false, true) => [1, 2, 3],
        _ => [2, 1, 0],
    };
    let alpha = match (samples, alpha_first, little_endian_words) {
        (4, true, true) => Some(3),
        (4, false, false) => Some(3),
        (4, true, false) => Some(0),
        (4, false, true) => Some(0),
        _ => None,
    };

    if (b, g, r, alpha) == (0, 1, 2, Some(3)) && bytes_per_row == row_bytes {
        return Some(bytes[..row_bytes * height].to_vec());
    }

    let mut out = Vec::with_capacity(width * height * 4);
    for row in bytes.chunks_exact(bytes_per_row).take(height) {
        for pixel in row[..row_bytes].chunks_exact(samples) {
            out.extend_from_slice(&[
                pixel[b],
                pixel[g],
                pixel[r],
                alpha.map_or(u8::MAX, |a| pixel[a]),
            ]);
        }
    }
    Some(out)
}

fn download_destination(url: &str, suggested: std::path::PathBuf) -> Option<std::path::PathBuf> {
    let downloads = dirs::download_dir()?;
    let name = suggested
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            url.split(['?', '#'])
                .next()?
                .rsplit('/')
                .next()
                .map(str::to_owned)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "download".to_owned());

    let path = downloads.join(&name);
    if !path.exists() {
        return Some(path);
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem.to_owned(), format!(".{extension}")),
        _ => (name, String::new()),
    };
    (2..1000)
        .map(|counter| downloads.join(format!("{stem} ({counter}){extension}")))
        .find(|candidate| !candidate.exists())
}

fn reveal_in_finder(path: &std::path::Path) {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSArray, NSString, NSURL};

    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let urls = NSArray::from_retained_slice(&[url]);
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
}

impl Focusable for BrowserView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        self.reconcile_focus(window, cx);
        let body = if let Some(error) = self.host_error.clone() {
            self.render_host_error(error.into(), theme)
                .into_any_element()
        } else if let Some(failure) = &self.load_failure {
            self.render_load_failure(failure, theme, cx)
                .into_any_element()
        } else if self.navigation_requested {
            self.render_page_area(theme).into_any_element()
        } else {
            self.render_start_page(theme).into_any_element()
        };

        div()
            .id("browser-surface")
            .track_focus(&self.focus_handle)
            .key_context("Browser")
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if !this.picker_active || event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" | "left" => {
                        this.step_element_picker(-1);
                        cx.stop_propagation();
                    }
                    "down" | "right" => {
                        this.step_element_picker(1);
                        cx.stop_propagation();
                    }
                    "enter" | "space" => {
                        this.confirm_element_picker();
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.cancel_element_picker(cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .on_action(cx.listener(|this, _: &BrowserBack, _, cx| this.go_back(cx)))
            .on_action(cx.listener(|this, _: &BrowserForward, _, cx| this.go_forward(cx)))
            .on_action(cx.listener(|this, _: &BrowserReload, _, cx| this.reload(cx)))
            .on_action(cx.listener(|this, _: &BrowserHardReload, _, cx| this.hard_reload(cx)))
            .on_action(cx.listener(|this, _: &BrowserStop, _, cx| this.stop_loading(cx)))
            .on_action(cx.listener(|this, _: &BrowserDevtools, _, _| this.toggle_devtools()))
            .on_action(cx.listener(|this, _: &FocusBrowserAddress, window, cx| {
                if this.show_toolbar {
                    this.focus_address(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &WebviewCopy, _, _| this.webview_copy()))
            .on_action(cx.listener(|this, _: &WebviewCut, _, _| this.webview_cut()))
            .on_action(cx.listener(|this, _: &WebviewPaste, _, _| this.webview_paste()))
            .on_action(cx.listener(|this, _: &WebviewSelectAll, _, _| this.webview_select_all()))
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .when(self.show_toolbar, |view| {
                view.child(self.render_toolbar(cx))
            })
            .child(body)
    }
}

/// The address input's context menu floats above the native webview's area,
/// so the app's occlusion sync needs to know when it is open.
impl BrowserView {
    pub fn overlay_open(&self, cx: &App) -> bool {
        self.address.read(cx).context_menu_open()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_resolve_like_an_omnibox() {
        assert_eq!(
            resolve_address("https://example.com"),
            Some(AddressTarget::Url("https://example.com".into()))
        );
        assert_eq!(
            resolve_address("localhost:3000"),
            Some(AddressTarget::Url("http://localhost:3000".into()))
        );
        assert_eq!(
            resolve_address("127.0.0.1:8080/api"),
            Some(AddressTarget::Url("http://127.0.0.1:8080/api".into()))
        );
        assert_eq!(
            resolve_address("example.com/docs?q=1"),
            Some(AddressTarget::Url("https://example.com/docs?q=1".into()))
        );
        assert_eq!(
            resolve_address("about:blank"),
            Some(AddressTarget::Url("about:blank".into()))
        );
        assert_eq!(
            resolve_address("rust borrow checker"),
            Some(AddressTarget::Search("rust borrow checker".into()))
        );
        assert_eq!(
            resolve_address("what is wry"),
            Some(AddressTarget::Search("what is wry".into()))
        );
        assert_eq!(
            resolve_address("readme"),
            Some(AddressTarget::Search("readme".into()))
        );
        assert_eq!(resolve_address("   "), None);
    }

    #[test]
    fn only_real_navigation_failures_get_an_error_page() {
        assert_eq!(
            navigation_error_kind("NSURLErrorDomain", -1004),
            NavigationErrorKind::Failed
        );
        assert_eq!(
            navigation_error_kind("NSURLErrorDomain", -1003),
            NavigationErrorKind::Failed
        );
        assert_eq!(
            navigation_error_kind("NSURLErrorDomain", -999),
            NavigationErrorKind::Cancelled
        );
        assert_eq!(
            navigation_error_kind("WebKitErrorDomain", 102),
            NavigationErrorKind::Handled
        );
        assert_eq!(
            navigation_error_kind("WebKitErrorDomain", 101),
            NavigationErrorKind::Failed
        );
    }

    #[test]
    fn search_urls_encode_queries() {
        assert_eq!(
            search_url("rust borrow checker"),
            "https://www.google.com/search?q=rust+borrow+checker"
        );
        assert_eq!(
            search_url("a&b=c"),
            "https://www.google.com/search?q=a%26b%3Dc"
        );
    }

    #[test]
    fn the_address_bar_hides_only_the_https_scheme() {
        assert_eq!(display_url("https://example.com/x"), "example.com/x");
        assert_eq!(
            display_url("http://localhost:3000"),
            "http://localhost:3000"
        );
        assert!(is_secure_url("https://example.com"));
        assert!(!is_secure_url("http://localhost:3000"));
    }

    #[test]
    fn bitmap_repacking_reaches_bgra_from_every_snapshot_layout() {
        let bgra = [0u8, 0, 255, 255, 0, 255, 0, 255];
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 255];
        let argb = [255u8, 255, 0, 0, 255, 0, 255, 0];
        let abgr = [255u8, 0, 0, 255, 255, 0, 255, 0];
        let rgb = [255u8, 0, 0, 0, 255, 0];
        let expected_bgra = vec![0u8, 0, 255, 255, 0, 255, 0, 255];
        let expected_rgba = vec![255u8, 0, 0, 255, 0, 255, 0, 255];

        assert_eq!(
            bgra_from_bitmap(&bgra, 2, 1, 8, 4, true, true),
            Some(expected_bgra.clone())
        );
        assert_eq!(
            bgra_from_bitmap(&rgba, 2, 1, 8, 4, false, false),
            Some(expected_bgra.clone())
        );
        assert_eq!(
            bgra_from_bitmap(&argb, 2, 1, 8, 4, true, false),
            Some(expected_bgra.clone())
        );
        assert_eq!(
            bgra_from_bitmap(&abgr, 2, 1, 8, 4, false, true),
            Some(expected_bgra.clone())
        );
        assert_eq!(
            bgra_from_bitmap(&rgb, 2, 1, 6, 3, false, false),
            Some(expected_bgra)
        );

        assert_eq!(
            rgba_from_bitmap(&bgra, 2, 1, 8, 4, true, true),
            Some(expected_rgba.clone())
        );
        assert_eq!(
            rgba_from_bitmap(&rgba, 2, 1, 8, 4, false, false),
            Some(expected_rgba.clone())
        );
        assert_eq!(
            rgba_from_bitmap(&argb, 2, 1, 8, 4, true, false),
            Some(expected_rgba.clone())
        );
        assert_eq!(
            rgba_from_bitmap(&abgr, 2, 1, 8, 4, false, true),
            Some(expected_rgba.clone())
        );
        assert_eq!(
            rgba_from_bitmap(&rgb, 2, 1, 6, 3, false, false),
            Some(expected_rgba)
        );
    }

    #[test]
    fn bitmap_repacking_honors_row_padding_and_rejects_bad_layouts() {
        let padded = [
            255u8, 0, 0, 255, 9, 9, 9, 9, //
            0, 255, 0, 255, 9, 9, 9, 9,
        ];
        assert_eq!(
            bgra_from_bitmap(&padded, 1, 2, 8, 4, false, false),
            Some(vec![0, 0, 255, 255, 0, 255, 0, 255])
        );
        assert_eq!(bgra_from_bitmap(&[0; 8], 2, 1, 8, 2, false, false), None);
        assert_eq!(bgra_from_bitmap(&[0; 7], 2, 1, 8, 4, false, false), None);
        assert_eq!(bgra_from_bitmap(&[], 0, 0, 0, 4, false, false), None);
    }

    #[test]
    fn download_names_do_not_overwrite() {
        let unique = std::env::temp_dir().join(format!("raku-download-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&unique).unwrap();
        std::fs::write(unique.join("file.txt"), "x").unwrap();
        let (stem, extension) = match "file.txt".rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => {
                (stem.to_owned(), format!(".{extension}"))
            }
            _ => ("file.txt".to_owned(), String::new()),
        };
        let next = (2..1000)
            .map(|counter| unique.join(format!("{stem} ({counter}){extension}")))
            .find(|candidate| !candidate.exists())
            .unwrap();
        assert_eq!(next.file_name().unwrap().to_str().unwrap(), "file (2).txt");
        std::fs::remove_dir_all(unique).unwrap();
    }

    #[test]
    fn untrusted_drain_validates_schema_and_caps_lengths() {
        assert!(parse_untrusted_page_drain("not json").console.is_empty());
        assert!(parse_untrusted_page_drain("123").network.is_empty());

        let long_text = "a".repeat(3000);
        let payload = serde_json::json!({
            "console": [
                { "seq": 999999, "level": "error", "text": long_text, "source": "app.js", "ts": 42 },
                { "level": "bogus", "text": "" },
                42
            ],
            "network": [
                { "method": "POST", "url": "http://localhost:3000/api", "status": 500, "ok": false, "durationMs": 12, "error": "fail" },
                { "url": "" }
            ]
        })
        .to_string();

        let parsed = parse_untrusted_page_drain(&payload);
        assert_eq!(parsed.console.len(), 1);
        assert_eq!(parsed.console[0].seq, 0);
        assert_eq!(parsed.console[0].level, "error");
        assert!(parsed.console[0].text.chars().count() <= MAX_LOG_TEXT_CHARS + 1);
        assert_eq!(parsed.network.len(), 1);
        assert_eq!(parsed.network[0].status, 500);
        assert!(!parsed.network[0].ok);
    }

    #[test]
    fn off_ui_png_encoder_crops_scales_and_bounds_size() {
        let width = 400usize;
        let height = 300usize;
        let bytes = vec![120u8; width * height * 4];
        let captured = CapturedBitmap {
            width,
            height,
            bytes_per_row: width * 4,
            samples: 4,
            alpha_first: false,
            little_endian_words: false,
            bytes,
        };
        let (out_w, out_h, png) = encode_captured_bitmap_png(
            captured,
            Some((
                ElementRect {
                    x: 50.0,
                    y: 40.0,
                    width: 100.0,
                    height: 60.0,
                },
                200.0,
                150.0,
            )),
            1280,
        )
        .unwrap();
        assert!(out_w > 0 && out_h > 0);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() <= MAX_PNG_BYTES);
    }

    #[test]
    fn url_origin_key_distinguishes_ports_schemes_and_canonical_file_paths() {
        assert_eq!(
            url_origin_key("http://localhost:3000/a"),
            url_origin_key("http://localhost:3000/b")
        );
        assert_ne!(
            url_origin_key("http://localhost:3000"),
            url_origin_key("http://localhost:3001")
        );
        assert_ne!(
            url_origin_key("http://example.com"),
            url_origin_key("https://example.com")
        );
        assert_eq!(url_origin_key("about:blank"), None);
        assert_ne!(
            url_origin_key("file:///tmp/one.html"),
            url_origin_key("file:///tmp/two.html")
        );
    }

    #[test]
    fn dom_action_result_and_wait_until_decode_phase3_shapes() {
        assert_eq!(WaitUntil::default(), WaitUntil::Load);

        let click: DomActionResult =
            serde_json::from_str(r#"{"ok":true,"noObservableChange":true}"#).unwrap();
        assert!(click.ok);
        assert_eq!(click.no_observable_change, Some(true));

        let stale: DomActionResult = serde_json::from_str(
            r#"{"ok":false,"errorCode":"stale_ref","error":"snapshot mismatch"}"#,
        )
        .unwrap();
        assert!(!stale.ok);
        assert_eq!(stale.error_code.as_deref(), Some("stale_ref"));

        let wait_timeout: DomActionResult =
            serde_json::from_str(r#"{"ok":true,"matched":false,"timedOut":true}"#).unwrap();
        assert!(wait_timeout.ok);
        assert_eq!(wait_timeout.matched, Some(false));
        assert_eq!(wait_timeout.timed_out, Some(true));
    }

    #[test]
    fn inspector_script_exposes_snapshot_ref_and_act_actions() {
        for needle in [
            "globalThis.__rakuInspector",
            "snapshot,",
            "act,",
            "stale_ref",
            "element_not_visible",
            "element_disabled",
            "noObservableChange",
            "contextmenu",
            "auxclick",
            "dblclick",
            "requestSubmit",
        ] {
            assert!(
                INSPECTOR_JS.contains(needle),
                "inspector.js missing expected token `{needle}`"
            );
        }
    }

    #[test]
    fn navigation_and_download_policy_blocks_agent_downloads_redirects_and_control_tab_downloads() {
        let agent_state = BrowserPolicyState {
            is_agent_owned: true,
            last_origin: None,
            provisional_origin: None,
            navigation_action_policy: Some(Rc::new(|info| {
                let url = info.url.as_deref().unwrap_or("");
                if url.starts_with("http://localhost:") {
                    WKNavigationActionPolicy::Allow
                } else {
                    WKNavigationActionPolicy::Cancel
                }
            })),
            navigation_response_policy: None,
            downloads_blocked_policy: None,
        };

        // Agent download is cancelled even if origin policy would allow the URL.
        assert_eq!(
            decide_navigation_action(
                &agent_state,
                &NavigationActionInfo {
                    url: Some("http://localhost:3000/export.zip".into()),
                    is_main_frame: true,
                    navigation_type: WKNavigationType::LinkActivated,
                    should_perform_download: true,
                    user_gesture: false,
                },
            ),
            WKNavigationActionPolicy::Cancel
        );

        // Agent MIME response that WebKit cannot render is cancelled instead of downloaded.
        assert_eq!(
            decide_navigation_response(
                &agent_state,
                &NavigationResponseInfo {
                    url: Some("http://localhost:3000/file.bin".into()),
                    is_main_frame: true,
                    can_show_mime_type: false,
                },
            ),
            WKNavigationResponsePolicy::Cancel
        );

        // External redirect / popup / form target blocked by agent origin policy.
        for nav_type in [
            WKNavigationType::Other,
            WKNavigationType::LinkActivated,
            WKNavigationType::FormSubmitted,
            WKNavigationType::BackForward,
        ] {
            assert_eq!(
                decide_navigation_action(
                    &agent_state,
                    &NavigationActionInfo {
                        url: Some("https://external.example/oauth".into()),
                        is_main_frame: true,
                        navigation_type: nav_type,
                        should_perform_download: false,
                        user_gesture: false,
                    },
                ),
                WKNavigationActionPolicy::Cancel
            );
        }

        // Control-granted user tab blocks downloads while unshared user tab downloads normally.
        let control_user_state = BrowserPolicyState {
            is_agent_owned: false,
            last_origin: None,
            provisional_origin: None,
            navigation_action_policy: None,
            navigation_response_policy: None,
            downloads_blocked_policy: Some(Rc::new(|| true)),
        };
        assert_eq!(
            decide_navigation_action(
                &control_user_state,
                &NavigationActionInfo {
                    url: Some("http://localhost:3000/report.csv".into()),
                    is_main_frame: true,
                    navigation_type: WKNavigationType::LinkActivated,
                    should_perform_download: true,
                    user_gesture: true,
                },
            ),
            WKNavigationActionPolicy::Cancel
        );

        let ordinary_user_state = BrowserPolicyState {
            is_agent_owned: false,
            last_origin: None,
            provisional_origin: None,
            navigation_action_policy: None,
            navigation_response_policy: None,
            downloads_blocked_policy: Some(Rc::new(|| false)),
        };
        assert_eq!(
            decide_navigation_action(
                &ordinary_user_state,
                &NavigationActionInfo {
                    url: Some("http://localhost:3000/report.csv".into()),
                    is_main_frame: true,
                    navigation_type: WKNavigationType::LinkActivated,
                    should_perform_download: true,
                    user_gesture: true,
                },
            ),
            WKNavigationActionPolicy::Download
        );
        assert_eq!(
            decide_navigation_response(
                &ordinary_user_state,
                &NavigationResponseInfo {
                    url: Some("http://localhost:3000/report.bin".into()),
                    is_main_frame: true,
                    can_show_mime_type: false,
                },
            ),
            WKNavigationResponsePolicy::Download
        );
    }

    #[test]
    fn pending_nav_waiters_resolve_on_domcontentloaded_finish_and_block() {
        let mut waiters = Vec::new();
        let (tx_dcl, rx_dcl) = smol::channel::bounded(1);
        let (tx_load, rx_load) = smol::channel::bounded(1);
        waiters.push(PendingNavWaiter {
            nav_id: Some(10),
            target_epoch: 1,
            until: WaitUntil::DomContentLoaded,
            committed_doc_gen: None,
            tx: tx_dcl,
        });
        waiters.push(PendingNavWaiter {
            nav_id: Some(10),
            target_epoch: 1,
            until: WaitUntil::Load,
            committed_doc_gen: None,
            tx: tx_load,
        });

        // didCommit alone must NOT resolve DOMContentLoaded; it only arms doc_gen & requests probe.
        assert!(resolve_waiters_on_commit(&mut waiters, Some(10), 1, 7));
        assert!(rx_dcl.try_recv().is_err());
        assert!(rx_load.try_recv().is_err());

        // True DOM readiness resolves DOMContentLoaded while Load still waits.
        resolve_waiters_on_dom_ready(&mut waiters, 7);
        assert_eq!(rx_dcl.try_recv(), Ok(Ok(())));
        assert!(rx_load.try_recv().is_err());

        // An unrelated navigation failure (nav_id = 99) must not disturb nav_id = 10.
        resolve_waiters_on_failure(
            &mut waiters,
            Some(99),
            Some(10),
            1,
            true,
            Err(NavWaitError::Cancelled),
        );
        assert!(rx_load.try_recv().is_err());

        // Matching nav_id blocked settles nav_id = 10.
        resolve_waiters_on_failure(
            &mut waiters,
            Some(10),
            Some(10),
            1,
            true,
            Err(NavWaitError::Blocked("https://evil.test".into())),
        );
        assert_eq!(
            rx_load.try_recv(),
            Ok(Err(NavWaitError::Blocked("https://evil.test".into())))
        );

        // Strict nav_id isolation on didFinishNavigation: nav_id = 41 must not resolve nav_id = 42.
        let (tx_42, rx_42) = smol::channel::bounded(1);
        waiters.push(PendingNavWaiter {
            nav_id: Some(42),
            target_epoch: 5,
            until: WaitUntil::Load,
            committed_doc_gen: None,
            tx: tx_42,
        });
        resolve_waiters_on_finish(&mut waiters, Some(41), 5);
        assert!(rx_42.try_recv().is_err());
        resolve_waiters_on_finish(&mut waiters, Some(42), 5);
        assert_eq!(rx_42.try_recv(), Ok(Ok(())));
    }

    #[test]
    fn provisional_origin_tracks_cross_origin_navigation_until_commit_or_reset() {
        let mut policy = BrowserPolicyState {
            is_agent_owned: false,
            last_origin: Some("https://a.example".into()),
            provisional_origin: Some("https://b.example".into()),
            navigation_action_policy: None,
            navigation_response_policy: None,
            downloads_blocked_policy: None,
        };
        let committed = Some("https://a.example");
        assert!(has_pending_cross_origin_origin(
            policy.provisional_origin.as_deref(),
            committed,
        ));
        // Same-origin provisional navigation is not pending cross-origin.
        policy.provisional_origin = Some("https://a.example".into());
        assert!(!has_pending_cross_origin_origin(
            policy.provisional_origin.as_deref(),
            committed,
        ));
        // First navigation from uncommitted page (committed == None) IS pending cross-origin.
        assert!(has_pending_cross_origin_origin(
            Some("https://b.example"),
            None,
        ));
        // Cleared provisional origin clears pending flag and retains last committed origin.
        policy.provisional_origin = None;
        assert!(!has_pending_cross_origin_origin(
            policy.provisional_origin.as_deref(),
            committed,
        ));
        assert_eq!(policy.last_origin.as_deref(), committed);
    }
}
