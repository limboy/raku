//! Drives the real simulator tab against a real device: the calls agents
//! make, then clicks, scrolling, and keys sent through GPUI.
//!
//! Run it through `scripts/check-simulator.sh`, like `live_check`.

use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, AppContext as _, AsyncApp, Context, Entity, IntoElement, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseUpEvent, ParentElement as _, PlatformInput, Point, Render,
    ScrollDelta, ScrollWheelEvent, Styled as _, Task, TouchPhase, Window, WindowBounds,
    WindowOptions, div, point, px, size,
};
use raku_simulator::xcode::{self, Xcode, XcodeStatus};
use raku_simulator::{Gesture, Opened, SendEscape, SimulatorView, SnapshotNode, simctl};

struct Root {
    view: Entity<SimulatorView>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The panel does this once per frame.
        self.view
            .update(cx, |view, _| view.sync_native_state(true, false));
        div().size_full().flex().flex_col().child(self.view.clone())
    }
}

struct Check {
    view: Entity<SimulatorView>,
    window: AnyWindowHandle,
    xcode: Xcode,
    udid: String,
    /// Another device, which stays shut down.
    spare: String,
    cx: AsyncApp,
}

type Outcome<T = ()> = anyhow::Result<T>;

impl Check {
    async fn pause(&self, milliseconds: u64) {
        self.cx
            .background_executor()
            .timer(Duration::from_millis(milliseconds))
            .await;
    }

    async fn elements(&mut self) -> Outcome<Vec<SnapshotNode>> {
        let view = self.view.clone();
        let task = view.update(&mut self.cx, |view, cx| view.snapshot(400, cx));
        Ok(task.await?.0)
    }

    /// Waits for an element whose label or value contains `text`.
    async fn find(&mut self, text: &str) -> Outcome<SnapshotNode> {
        let started = Instant::now();
        loop {
            let elements = self.elements().await?;
            let found = elements.iter().find(|node| {
                [&node.label, &node.value]
                    .into_iter()
                    .flatten()
                    .any(|value| value.contains(text))
            });
            if let Some(found) = found {
                return Ok(found.clone());
            }
            if started.elapsed() > Duration::from_secs(8) {
                let labels: Vec<_> = elements.iter().filter_map(|n| n.label.as_deref()).collect();
                anyhow::bail!("{text:?} never appeared; the screen has {labels:?}");
            }
            self.pause(200).await;
        }
    }

    fn center(&mut self, node: &SnapshotNode) -> (f64, f64) {
        let view = self.view.clone();
        let (width, height) = view
            .read_with(&self.cx, |view, _| view.screen_points())
            .expect("the screen is live");
        (
            (node.x + node.width / 2.0) / width,
            (node.y + node.height / 2.0) / height,
        )
    }

    async fn gesture(&mut self, gesture: Gesture) -> Outcome {
        let view = self.view.clone();
        view.update(&mut self.cx, |view, cx| view.perform(gesture, cx))
            .await
    }

    async fn tap(&mut self, node: &SnapshotNode) -> Outcome {
        let at = self.center(node);
        self.gesture(Gesture::Tap {
            at,
            hold: Duration::ZERO,
        })
        .await
    }

    async fn type_text(&mut self, text: &str) -> Outcome {
        let view = self.view.clone();
        view.update(&mut self.cx, |view, cx| view.type_text(text.to_owned(), cx))
            .await
    }

    async fn launch(&self, bundle_id: &'static str) -> Outcome {
        let (xcode, udid) = (self.xcode.clone(), self.udid.clone());
        self.cx
            .background_executor()
            .spawn(async move { simctl::launch(&xcode, &udid, bundle_id) })
            .await
    }

    /// The window position of a fraction of the screen.
    fn in_window(&mut self, (u, v): (f64, f64)) -> Point<gpui::Pixels> {
        let view = self.view.clone();
        let picture = view.read_with(&self.cx, |view, _| view.picture_bounds());
        point(
            picture.left() + picture.size.width * u as f32,
            picture.top() + picture.size.height * v as f32,
        )
    }

    /// GPUI skips frames for a covered window, but input needs one.
    fn draw(&mut self) -> Outcome {
        self.window.update(&mut self.cx, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
    }

    fn send(&mut self, input: PlatformInput) -> Outcome {
        self.window.update(&mut self.cx, |_, window, cx| {
            window.dispatch_event(input, cx);
        })
    }

    async fn click(&mut self, node: &SnapshotNode) -> Outcome {
        self.draw()?;
        let at = self.center(node);
        let position = self.in_window(at);
        self.send(PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }))?;
        self.pause(60).await;
        self.send(PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }))
    }

    async fn scroll(&mut self, distance: f32) -> Outcome {
        self.draw()?;
        let position = self.in_window((0.5, 0.6));
        let event = |touch_phase, y: f32| {
            PlatformInput::ScrollWheel(ScrollWheelEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.0), px(y))),
                modifiers: Modifiers::default(),
                touch_phase,
            })
        };
        self.send(event(TouchPhase::Started, 0.0))?;
        for _ in 0..10 {
            self.pause(17).await;
            self.send(event(TouchPhase::Moved, distance / 10.0))?;
        }
        self.pause(17).await;
        self.send(event(TouchPhase::Ended, 0.0))
    }

    fn key(&mut self, key: &str) -> Outcome {
        self.draw()?;
        let keystroke = Keystroke::parse(key)?;
        self.window.update(&mut self.cx, |_, window, cx| {
            window.dispatch_keystroke(keystroke, cx);
        })
    }

    fn open(&mut self) -> Task<Opened> {
        let (view, udid) = (self.view.clone(), self.udid.clone());
        view.update(&mut self.cx, |view, cx| view.open_device(udid, cx))
    }

    async fn boot_id(&self) -> Option<u32> {
        let udid = self.udid.clone();
        self.cx
            .background_executor()
            .spawn(async move { simctl::boot_id(&udid) })
            .await
    }

    /// Shuts the device down behind the tab's back.
    async fn shut_down(&mut self) -> Outcome {
        let (xcode, udid) = (self.xcode.clone(), self.udid.clone());
        self.cx
            .background_executor()
            .spawn(async move { simctl::shutdown(&xcode, &udid) })
            .await?;
        let stopped = Instant::now();
        while self.view.read_with(&self.cx, |view, _| view.is_live()) {
            anyhow::ensure!(
                stopped.elapsed() < Duration::from_secs(8),
                "the tab never noticed the shutdown"
            );
            self.pause(50).await;
        }
        Ok(())
    }

    async fn run(&mut self, screens: &str) -> Outcome {
        let view = self.view.clone();
        let started = Instant::now();
        let opened = self.open().await;
        opened.result?;
        anyhow::ensure!(
            opened.boot.is_none(),
            "a running device was reported as just booted"
        );
        println!("ok  opened a running device in {:.1?}", started.elapsed());

        self.launch("com.apple.Preferences").await?;
        let general = self.find("General").await?;
        self.tap(&general).await?;
        self.find("About").await?;
        println!("ok  an agent tap lands on the element from the snapshot");

        self.gesture(Gesture::Swipe {
            from: (0.01, 0.5),
            to: (0.8, 0.5),
            hold: Duration::ZERO,
            duration: Duration::from_millis(250),
        })
        .await?;
        let general = self.find("General").await?;
        println!("ok  an agent swipe from the edge goes back");

        self.pause(600).await;
        self.click(&general).await?;
        self.find("About").await?;
        println!("ok  a mouse click opens the row under it");

        let before = self.find("About").await?;
        self.pause(600).await;
        self.scroll(-150.0).await?;
        self.pause(900).await;
        let after = self
            .elements()
            .await?
            .into_iter()
            .find(|node| node.label == before.label);
        anyhow::ensure!(
            after.is_none_or(|after| after.y < before.y - 20.0),
            "scrolling did not move the list"
        );
        println!("ok  a trackpad scroll moves the list");

        self.launch("com.apple.mobilesafari").await?;
        self.pause(2500).await;
        let address = self.find("Address").await?;
        self.tap(&address).await?;
        self.pause(1200).await;
        self.type_text("Raku 1+1=2").await?;
        self.find("Raku 1+1=2").await?;
        println!("ok  typing produces capitals and symbols");
        self.type_text(" 東京é").await?;
        self.find("Raku 1+1=2 東京é").await?;
        println!("ok  other text is pasted");
        self.key("x")?;
        self.key("shift-y")?;
        self.find("東京éxY").await?;
        println!("ok  keys typed in Raku reach the device");
        self.key("escape")?;
        self.pause(800).await;

        let home = view.update(&mut self.cx, |view, cx| view.press_home(cx));
        home.await;
        self.pause(1200).await;
        let icon = self.find("Settings").await?;
        let at = self.center(&icon);
        self.gesture(Gesture::Tap {
            at,
            hold: Duration::from_millis(900),
        })
        .await?;
        self.find("Edit Home Screen").await?;
        println!("ok  Home and a long press open the icon's menu");
        view.update(&mut self.cx, |view, cx| view.press_home(cx))
            .await;

        let shot = view.read_with(&self.cx, |view, cx| view.screenshot(cx));
        let png = shot.await?;
        std::fs::write(format!("{screens}/view-check.png"), &png)?;
        anyhow::ensure!(png.starts_with(b"\x89PNG"), "the screenshot is not a PNG");
        println!("ok  the screenshot is a {} KB PNG", png.len() / 1024);

        self.shut_down().await?;
        self.pause(4000).await;
        anyhow::ensure!(
            self.boot_id().await.is_none(),
            "the tab booted the device again"
        );
        println!("ok  the tab notices a shutdown elsewhere and leaves the device off");

        let started = Instant::now();
        let first = self.open();
        self.pause(1000).await;
        let second = self.open();
        let (first, second) = (first.await, second.await);
        first.result?;
        second.result?;
        let running = self.boot_id().await;
        anyhow::ensure!(
            running.is_some() && first.boot == running && second.boot == running,
            "{:?} and {:?} are not {running:?}",
            first.boot,
            second.boot
        );
        println!(
            "ok  opening twice boots the device once, in {:.1?}",
            started.elapsed()
        );

        self.shut_down().await?;
        let abandoned = self.open();
        self.pause(1500).await;
        let spare = self.spare.clone();
        view.update(&mut self.cx, |view, cx| view.choose_device(spare, cx));
        let abandoned = abandoned.await;
        anyhow::ensure!(
            abandoned.result.is_err(),
            "opening succeeded on another device"
        );
        while self.boot_id().await.is_none() {
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(120),
                "the abandoned boot never happened"
            );
            self.pause(200).await;
        }
        self.pause(12_000).await;
        let (udid, live) = view.read_with(&self.cx, |view, _| {
            (view.udid().map(str::to_owned), view.is_live())
        });
        anyhow::ensure!(
            udid.as_deref() == Some(self.spare.as_str()) && !live,
            "the abandoned boot took the tab back"
        );
        println!("ok  switching device during a boot leaves the tab on the new one");

        let opened = self.open().await;
        opened.result?;
        println!("ok  the first device opens again afterwards");
        Ok(())
    }
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let udid = arguments
        .next()
        .expect("usage: view_check <udid> <folder> <spare udid>");
    let screens = arguments
        .next()
        .expect("usage: view_check <udid> <folder> <spare udid>");
    let spare = arguments
        .next()
        .expect("usage: view_check <udid> <folder> <spare udid>");
    let XcodeStatus::Ready(xcode) = xcode::detect() else {
        panic!("Xcode 27 or later is not selected");
    };
    gpui::Application::with_platform(gpui_platform::current_platform(false))
        .with_assets(raku_ui::assets::Assets)
        .run(move |cx| {
            raku_ui::ui::menu::init(cx);
            raku_ui::theme::init(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "escape",
                SendEscape,
                Some("Simulator"),
            )]);
            let bounds = gpui::Bounds::centered(None, size(px(420.0), px(860.0)), cx);
            let mut view = None;
            let window = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    |window, cx| {
                        let _ = window.enable_scene_overlay();
                        let simulator = cx.new(|cx| SimulatorView::new_agent(window, cx));
                        view = Some(simulator.clone());
                        cx.new(|_| Root { view: simulator })
                    },
                )
                .expect("a window");
            let view = view.expect("the window built its view");
            cx.spawn(async move |cx| {
                let mut check = Check {
                    view,
                    window: window.into(),
                    xcode,
                    udid,
                    spare,
                    cx: cx.clone(),
                };
                let code = match check.run(&screens).await {
                    Ok(()) => 0,
                    Err(error) => {
                        println!("FAILED  {error}");
                        1
                    }
                };
                std::process::exit(code);
            })
            .detach();
        });
}
