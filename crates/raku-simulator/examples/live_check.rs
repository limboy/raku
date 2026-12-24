//! Checks the simulator service against a real, booted device.
//!
//! XPC services only answer the app that contains them, so run this through
//! `scripts/check-simulator.sh`, which builds a throwaway app around it and
//! creates a temporary simulator.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSDate, NSRunLoop, NSString};
use raku_simulator::client::{self, Attachment, Update};
use raku_simulator::host::{Rect, SimulatorHost};
use raku_simulator::xcode::{self, XcodeStatus};
use raku_simulator_service::{
    Event, HardwareButton, Orientation, Request, SnapshotNode, TouchPhase,
};

fn pump(seconds: f64) {
    let until = NSDate::dateWithTimeIntervalSinceNow(seconds);
    NSRunLoop::currentRunLoop().runUntilDate(&until);
}

struct Live {
    attachment: Attachment,
    events: mpsc::Receiver<Event>,
    frames: Arc<AtomicUsize>,
    disconnected: mpsc::Receiver<bool>,
}

fn attach(host: &SimulatorHost, udid: &str, developer_dir: &str) -> Live {
    let (sender, events) = mpsc::channel();
    let (gone, disconnected) = mpsc::channel();
    let frames = Arc::new(AtomicUsize::new(0));
    let counted = frames.clone();
    let sink = host.frames();
    let attachment = client::shared().attach(udid, developer_dir, move |update| match update {
        Update::Event(Event::Damaged { .. }, _) => {
            counted.fetch_add(1, Ordering::Relaxed);
            sink.damaged();
        }
        Update::Event(event, surface) => {
            if let Some(surface) = surface {
                sink.show(surface);
            }
            let _ = sender.send(event);
        }
        Update::Disconnected { may_retry } => {
            let _ = gone.send(may_retry);
        }
    });
    Live {
        attachment,
        events,
        frames,
        disconnected,
    }
}

impl Live {
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let started = Instant::now();
        // Loading Apple's frameworks is slow while a new device keeps the Mac
        // busy with its first boot.
        while started.elapsed() < Duration::from_secs(60) {
            pump(0.02);
            while let Ok(event) = self.events.try_recv() {
                if let Event::Error { code, message, .. } = &event {
                    panic!("{what}: {code:?} {message}");
                }
                if let Some(found) = pick(event) {
                    return found;
                }
            }
        }
        panic!("timed out waiting for {what}");
    }

    fn touch(&self, phase: TouchPhase, x: f64, y: f64) {
        self.attachment.send(|attachment| Request::Touch {
            attachment,
            phase,
            x,
            y,
            second: None,
        });
    }

    fn home(&self) {
        for down in [true, false] {
            self.attachment.send(|attachment| Request::Button {
                attachment,
                button: HardwareButton::Home,
                down,
            });
            pump(0.08);
        }
        pump(1.2);
    }

    fn snapshot(&self) -> Vec<SnapshotNode> {
        self.attachment.send(|attachment| Request::Snapshot {
            attachment,
            request: 1,
            max_nodes: 400,
        });
        self.wait("snapshot", |event| match event {
            Event::Snapshot { nodes, .. } => Some(nodes),
            _ => None,
        })
    }
}

/// Swipes down for Search and types there. Returns how many frames the swipe
/// drew, and what is on screen afterwards.
fn search_for_raku(live: &Live) -> (usize, Vec<SnapshotNode>) {
    live.home();
    let before = live.frames.load(Ordering::Relaxed);
    live.touch(TouchPhase::Down, 0.5, 0.45);
    for step in 1..=15 {
        pump(0.02);
        live.touch(TouchPhase::Move, 0.5, 0.45 + 0.02 * f64::from(step));
    }
    live.touch(TouchPhase::Up, 0.5, 0.75);
    pump(1.5);
    let frames = live.frames.load(Ordering::Relaxed) - before;
    // USB HID usages for "raku".
    for usage in [0x15, 0x04, 0x0e, 0x18] {
        for down in [true, false] {
            live.attachment.send(|attachment| Request::Key {
                attachment,
                usage,
                down,
            });
            pump(0.03);
        }
    }
    pump(1.0);
    (frames, live.snapshot())
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let udid = arguments.next().expect("device UDID");
    let output = arguments.next().expect("output directory");
    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let XcodeStatus::Ready(xcode) = xcode::detect() else {
        panic!("Xcode 27 or later is not selected");
    };
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            CGRect::new(CGPoint::new(60.0, 60.0), CGSize::new(330.0, 700.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("Raku simulator check"));
    let content = window.contentView().unwrap();
    let host = SimulatorHost::new(&content, mtm);
    host.set_visible(true);
    window.orderFrontRegardless();

    let live = attach(&host, &udid, &xcode.developer_dir);
    let (width, height, scale) = live.wait("surface", |event| match event {
        Event::Surface {
            width,
            height,
            scale,
            ..
        } => Some((width, height, scale)),
        _ => None,
    });
    println!("surface {width}x{height} at {scale}x");
    let rect = Rect {
        x: 10.0,
        y: 10.0,
        width: 310.0,
        height: 310.0 * height as f64 / width as f64,
    };
    host.set_layout(rect, rect, Orientation::Portrait, 1.0, false, None, None);
    let hit = content.hitTest(CGPoint::new(150.0, 300.0)).unwrap();
    assert!(
        std::ptr::eq(&*hit, &*content),
        "clicks must fall through the native view"
    );
    println!("clicks fall through");

    // A new device ignores input for a while after it reports booted.
    let settled = Instant::now();
    loop {
        let (frames, nodes) = search_for_raku(&live);
        println!(
            "swipe drew {frames} frames, snapshot has {} elements",
            nodes.len()
        );
        let typed = nodes.iter().any(|node| {
            node.value
                .as_deref()
                .is_some_and(|value| value.to_lowercase().contains("raku"))
        });
        if frames > 10 && typed {
            break;
        }
        assert!(
            settled.elapsed() < Duration::from_secs(60),
            "typed text should appear in Search: {nodes:#?}"
        );
        pump(3.0);
    }
    let window_number = window.windowNumber();
    let shown = format!("{output}/window.png");
    let captured = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-o", &format!("-l{window_number}"), &shown])
        .status();
    println!("window capture: {captured:?}");
    std::fs::write(
        format!("{output}/device.png"),
        raku_simulator::simctl::screenshot(&xcode, &udid).unwrap(),
    )
    .unwrap();
    live.home();

    // Kill the service: the app must survive, hear about it, and recover.
    let killed = std::process::Command::new("/usr/bin/pkill")
        .args([
            "-9",
            "-P",
            "1",
            "-f",
            "RakuSimulatorCheck.app.*raku-simulator-service",
        ])
        .status()
        .unwrap();
    assert!(killed.success(), "the service was not running");
    let started = Instant::now();
    let may_retry = loop {
        pump(0.02);
        if let Ok(may_retry) = live.disconnected.try_recv() {
            break may_retry;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no disconnect");
    };
    assert!(may_retry);
    let again = attach(&host, &udid, &xcode.developer_dir);
    again.wait("surface after a crash", |event| {
        matches!(event, Event::Surface { .. }).then_some(())
    });
    println!("recovered after the service was killed");
    println!("PASS");
}
