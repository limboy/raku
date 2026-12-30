//! Focus between GPUI and an embedded page, in a real `WKWebView`.
//!
//! Every page runs twice: with the keyboard in the page, where WebKit sends
//! all focus events itself, and with the keyboard in GPUI, where an agent's
//! action has to produce the same ones without taking the keyboard.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use gpui::{
    AppContext, AsyncApp, Context, Entity, IntoElement, Render, Window, WindowHandle,
    WindowOptions, div,
};
use objc2::rc::Retained;
use objc2_app_kit::{NSResponder, NSView};
use raku_browser::{BrowserView, WaitUntil};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::json;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Case {
    name: &'static str,
    html: &'static str,
    /// Selectors the agent clicks, in order.
    clicks: &'static [&'static str],
    events: &'static str,
}

/// `track(name, element, types)` logs events as `type:name`.
const TRACK: &str = "<script>
    window.log = [];
    function track(name, el, types = ['focus', 'blur']) {
        for (const type of types) el.addEventListener(type, () => log.push(type + ':' + name));
    }
</script>";

const CASES: &[Case] = &[
    Case {
        name: "events arrive in the standard order",
        html: "<input id=a><input id=b><script>
            const all = ['focus', 'blur', 'focusin', 'focusout'];
            track('a', a, all); track('b', b, all);
        </script>",
        clicks: &["#a", "#b"],
        events: "focus:a focusin:a blur:a focusout:a focus:b focusin:b",
    },
    Case {
        name: "clicking a label focuses its field",
        html: "<input id=a><input id=b><label id=l for=b>label</label>
            <script>track('a', a); track('b', b);</script>",
        clicks: &["#a", "#l"],
        events: "focus:a blur:a focus:b",
    },
    Case {
        name: "a click handler moves focus",
        html: "<input id=a><input id=b><button id=s>next</button><script>
            track('a', a); track('b', b); track('s', s);
            s.addEventListener('click', () => b.focus());
        </script>",
        clicks: &["#a", "#s"],
        events: "focus:a blur:a focus:s blur:s focus:b",
    },
    Case {
        name: "a web component's inner field is told",
        html: "<x-field id=x tabindex=-1 style='display:block;width:200px;height:40px'></x-field>
            <button id=s>save</button><script>
            const root = x.attachShadow({ mode: 'open', delegatesFocus: true });
            root.innerHTML = '<input id=inner>';
            track('inner', root.getElementById('inner')); track('s', s);
        </script>",
        clicks: &["#x", "#s"],
        events: "focus:inner blur:inner focus:s",
    },
    Case {
        name: "focus moves inside one web component",
        html: "<x-field id=x tabindex=-1 style='display:block;width:200px;height:40px'></x-field>
            <button id=s>next</button><script>
            const root = x.attachShadow({ mode: 'open', delegatesFocus: true });
            root.innerHTML = '<input id=one><input id=two>';
            const [one, two] = root.querySelectorAll('input');
            track('one', one); track('two', two);
            s.addEventListener('mousedown', () => { one.focus(); two.focus(); });
        </script>",
        clicks: &["#x", "#s"],
        events: "focus:one blur:one focus:one blur:one focus:two",
    },
    Case {
        name: "a page that stops the events gets each once",
        html: "<input id=a><input id=b><script>
            for (const type of ['focus', 'blur']) {
                window.addEventListener(type, (event) => {
                    if (event.target.id) log.push(type + ':' + event.target.id);
                    event.stopImmediatePropagation();
                }, true);
            }
        </script>",
        clicks: &["#a", "#b"],
        events: "focus:a blur:a focus:b",
    },
    Case {
        name: "a blur handler takes focus back",
        html: "<input id=a><input id=b><script>
            track('a', a); track('b', b);
            a.addEventListener('blur', () => a.focus(), { once: true });
        </script>",
        clicks: &["#a", "#b"],
        events: "focus:a blur:a focus:a",
    },
    Case {
        name: "an autofocused field is told before it blurs",
        html: "<input id=a autofocus><input id=b><script>track('a', a); track('b', b);</script>",
        clicks: &["#b"],
        events: "focus:a blur:a focus:b",
    },
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Keyboard {
    Gpui,
    Page,
    /// The window itself, where keys and mouse moves are lost.
    Nobody,
}

struct Host(Option<Entity<BrowserView>>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

struct Fixture {
    window: WindowHandle<Host>,
    gpui_view: Retained<NSView>,
    origin: String,
}

impl Fixture {
    fn keyboard(&self) -> Keyboard {
        let window = self.gpui_view.window().expect("window");
        let responder = window.firstResponder().expect("first responder");
        let gpui_view: &NSResponder = &self.gpui_view;
        let native_window: &NSResponder = &window;
        if std::ptr::eq(&*responder, gpui_view) {
            Keyboard::Gpui
        } else if std::ptr::eq(&*responder, native_window) {
            Keyboard::Nobody
        } else {
            Keyboard::Page
        }
    }

    /// Hand the keyboard over the way a click by the user would.
    fn give_keyboard_to_page(&self) {
        let page = self.gpui_view.subviews().firstObject().expect("webview");
        let window = self.gpui_view.window().expect("window");
        assert!(window.makeFirstResponder(Some(&page)));
    }

    fn with_browser<R>(
        &self,
        cx: &mut AsyncApp,
        update: impl FnOnce(&mut BrowserView, &mut Context<BrowserView>) -> R,
    ) -> R {
        self.window
            .update(cx, |host, _, cx| {
                host.0.as_ref().expect("browser").update(cx, update)
            })
            .expect("window")
    }

    fn open_browser(&self, cx: &mut AsyncApp) {
        self.window
            .update(cx, |host, window, cx| {
                host.0 = Some(cx.new(|cx| BrowserView::new_agent(window, None, cx)));
            })
            .expect("window");
    }

    fn close_browser(&self, cx: &mut AsyncApp) {
        self.window
            .update(cx, |host, _, _| host.0 = None)
            .expect("window");
    }

    async fn run(&self, index: usize, start: Keyboard, cx: &mut AsyncApp) -> String {
        let case = &CASES[index];
        self.open_browser(cx);
        let url = format!("{}/{index}", self.origin);
        let load = self.with_browser(cx, |browser, cx| {
            browser.navigate_and_wait(url, WaitUntil::Load, TIMEOUT, cx)
        });
        assert!(load.await.is_ok(), "{}: page did not load", case.name);
        settle(cx).await;
        assert_eq!(
            self.keyboard(),
            Keyboard::Gpui,
            "{}: loading the page took the keyboard",
            case.name
        );
        if start == Keyboard::Page {
            self.give_keyboard_to_page();
            settle(cx).await;
        }
        for selector in case.clicks {
            let params = json!({ "action": "click", "selector": selector });
            let click = self.with_browser(cx, |browser, cx| browser.perform_dom_action(params, cx));
            let result = click.await.expect("click");
            assert!(result.ok, "{}: {selector}: {result:?}", case.name);
        }
        settle(cx).await;
        assert_eq!(
            self.keyboard(),
            start,
            "{}: the agent moved the keyboard",
            case.name
        );
        let log = self.with_browser(cx, |browser, cx| {
            browser.eval_page_js("log.join(' ')".into(), false, TIMEOUT, cx)
        });
        let log = log.await.expect("event log").value;
        self.close_browser(cx);
        settle(cx).await;
        assert_eq!(
            self.keyboard(),
            Keyboard::Gpui,
            "{}: closing the tab lost the keyboard",
            case.name
        );
        log.as_str().expect("event log").to_owned()
    }
}

/// Focus changes cross to the web process and back.
async fn settle(cx: &mut AsyncApp) {
    cx.background_executor()
        .timer(Duration::from_millis(150))
        .await;
}

fn serve_cases() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 4096];
            let read = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]);
            let body = request
                .split_whitespace()
                .nth(1)
                .and_then(|path| path.trim_start_matches('/').parse::<usize>().ok())
                .and_then(|index| CASES.get(index))
                .map(|case| format!("<!doctype html>{TRACK}{}", case.html))
                .unwrap_or_default();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    origin
}

fn main() {
    // A panic inside an AppKit callback, or a hung page, must fail the run.
    let report_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report_panic(info);
        std::process::exit(1);
    }));
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        eprintln!("page_focus timed out");
        std::process::exit(1);
    });

    let platform = gpui_platform::current_platform(false);
    gpui::Application::with_platform(platform).run(|cx| {
        let origin = serve_cases();
        let options = WindowOptions {
            show: false,
            focus: false,
            ..Default::default()
        };
        let window = cx
            .open_window(options, |window, cx| {
                cx.new(|cx| {
                    raku_ui::platform::keep_native_keyboard_in_gpui(window, cx);
                    Host(None)
                })
            })
            .expect("window");
        let gpui_view = window
            .update(cx, |_, window, _| {
                let handle = HasWindowHandle::window_handle(window).expect("handle");
                let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
                    panic!("not an AppKit window");
                };
                // SAFETY: GPUI's view, used on the main thread.
                unsafe { Retained::retain(handle.ns_view.cast::<NSView>().as_ptr()) }
            })
            .expect("window")
            .expect("view");
        let fixture = Fixture {
            window,
            gpui_view,
            origin,
        };
        cx.spawn(async move |cx| {
            let mut failed = false;
            for (index, case) in CASES.iter().enumerate() {
                for start in [Keyboard::Page, Keyboard::Gpui] {
                    let events = fixture.run(index, start, cx).await;
                    let passed = events == case.events;
                    failed |= !passed;
                    println!(
                        "{} {} (keyboard: {start:?})",
                        if passed { "ok    " } else { "FAILED" },
                        case.name
                    );
                    if !passed {
                        println!("    expected {}\n    got      {events}", case.events);
                    }
                }
            }
            std::process::exit(failed.into());
        })
        .detach();
    });
}
