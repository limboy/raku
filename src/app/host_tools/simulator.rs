//! `simulator_inspect` and `simulator_act`.

use futures_lite::future::race;
use serde_json::{Map, Value, json};

use super::*;
use crate::simulator::simctl::{self, DeviceState};
use crate::simulator::xcode::{self, Xcode, XcodeStatus};
use crate::simulator::{Gesture, Opened, SimulatorView, SnapshotNode};

/// Leaves room under Antigravity's two-minute limit. A device that needs
/// longer keeps booting, and the agent can call `open` again.
const OPEN_TIMEOUT: Duration = Duration::from_secs(100);
const MAX_HOLD_MS: u64 = 10_000;
const MIN_SWIPE_MS: u64 = 50;
const MAX_SWIPE_MS: u64 = 10_000;
const DEFAULT_SWIPE_MS: u64 = 300;
/// Keys are typed one by one, which takes about 12 ms each.
const MAX_TYPED_CHARS: usize = 1_000;
const SMALLEST_SCREENSHOT_EDGE: u32 = 512;

type ToolError = (&'static str, String);

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Open {
        udid: String,
        reveal: bool,
    },
    Shutdown {
        udid: String,
    },
    Close,
    /// Positions are in points until the tab's screen size is known.
    Gesture(Gesture),
    Type(String),
    PressHome,
    Install(PathBuf),
    Launch(String),
    OpenUrl(url::Url),
}

impl Action {
    fn parse(args: &Map<String, Value>) -> Result<Self, ToolError> {
        let invalid = |message: &str| ("invalid_arguments", message.to_owned());
        let text = |key: &str| {
            non_empty_str(args, key)
                .map(str::to_owned)
                .ok_or_else(|| invalid(&format!("`{key}` is required")))
        };
        let number = |key: &str| {
            args.get(key)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .ok_or_else(|| invalid(&format!("`{key}` is required")))
        };
        let udid = || {
            let udid = text("udid")?;
            Uuid::parse_str(&udid).map_err(|_| invalid("`udid` is not a device identifier"))?;
            // CoreSimulator writes them in upper case.
            Ok::<_, ToolError>(udid.to_ascii_uppercase())
        };
        let hold = Duration::from_millis(
            args.get("hold_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(MAX_HOLD_MS),
        );
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Missing action argument"))?;
        Ok(match action {
            "open" => Self::Open {
                udid: udid()?,
                reveal: args.get("reveal").and_then(Value::as_bool).unwrap_or(true),
            },
            "shutdown" => Self::Shutdown { udid: udid()? },
            "close" => {
                text("tab_id")?;
                Self::Close
            }
            "tap" => Self::Gesture(Gesture::Tap {
                at: (number("x")?, number("y")?),
                hold,
            }),
            "swipe" => Self::Gesture(Gesture::Swipe {
                from: (number("x")?, number("y")?),
                to: (number("to_x")?, number("to_y")?),
                hold,
                duration: Duration::from_millis(
                    args.get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(DEFAULT_SWIPE_MS)
                        .clamp(MIN_SWIPE_MS, MAX_SWIPE_MS),
                ),
            }),
            "type" => {
                // Spaces and line breaks are text too, so do not trim.
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| invalid("`text` is required"))?;
                if text.chars().count() > MAX_TYPED_CHARS {
                    return Err(invalid(&format!(
                        "`text` is longer than {MAX_TYPED_CHARS} characters. Send it in parts."
                    )));
                }
                Self::Type(text.to_owned())
            }
            "press_button" => match text("button")?.as_str() {
                "home" => Self::PressHome,
                _ => return Err(invalid("`button` must be `home`")),
            },
            "install" => Self::Install(text("app_path")?.into()),
            "launch" => {
                let bundle_id = text("bundle_id")?;
                if bundle_id.starts_with('-') {
                    return Err(invalid("`bundle_id` is not a bundle identifier"));
                }
                Self::Launch(bundle_id)
            }
            "open_url" => Self::OpenUrl(
                url::Url::parse(&text("url")?).map_err(|_| invalid("`url` is not a valid URL"))?,
            ),
            other => {
                return Err(invalid(&format!("Unknown simulator_act action `{other}`")));
            }
        })
    }

    /// Input the user can approve once for the whole task.
    fn is_input(&self) -> bool {
        matches!(self, Self::Gesture(_) | Self::Type(_) | Self::PressHome)
    }

    /// Whether this opens something from outside the project. Installing an
    /// app is decided by [`resolve_app`].
    fn leaves_project(&self) -> bool {
        match self {
            Self::OpenUrl(url) => match url.scheme() {
                "http" | "https" => !matches!(
                    classify_browser_url(url.as_str(), None, false),
                    UrlPolicyClass::Loopback { .. }
                ),
                "file" => true,
                // A deep link into an app on the device.
                _ => false,
            },
            _ => false,
        }
    }
}

/// Follows links to the app itself, and says whether it comes from outside the
/// project. Reads files.
fn resolve_app(app: &Path, workspace: Option<&Path>) -> Result<(PathBuf, bool), ToolError> {
    let path = match workspace {
        Some(workspace) => workspace.join(app),
        None if app.is_absolute() => app.to_owned(),
        None => {
            let message = "This task has no project, so `app_path` must be absolute".to_owned();
            return Err(("invalid_arguments", message));
        }
    };
    let app = std::fs::canonicalize(&path)
        .ok()
        .filter(|app| app.is_dir())
        .ok_or_else(|| {
            (
                "not_found",
                format!("There is no app at {}", path.display()),
            )
        })?;
    let outside = workspace
        .and_then(|workspace| std::fs::canonicalize(workspace).ok())
        .is_none_or(|workspace| !xcode::app_belongs_to(&app, &workspace));
    Ok((app, outside))
}

/// Key for "allow on this device for this task" in the approved origins,
/// which no web origin can collide with.
fn device_trust_key(udid: &str) -> String {
    format!("simulator:{udid}")
}

fn evaluate_policy(
    ctx: &CallerContext,
    action: &Action,
    agent_owned: bool,
    leaves_project: bool,
    trusted_device: bool,
    udid: Option<&str>,
) -> WritePolicyOutcome {
    if ctx.effective_read_only || ctx.plan_mode {
        return WritePolicyOutcome::Deny {
            code: "read_only_mode",
            message: "Write host tools are disabled in Read-only or Plan mode".into(),
        };
    }
    if *action == Action::Close && !agent_owned {
        return WritePolicyOutcome::Deny {
            code: "control_not_granted",
            message: "Only agent-owned simulator tabs can be closed by the agent".into(),
        };
    }
    let allowed = match ctx.runtime_mode {
        RuntimeMode::FullAccess => true,
        RuntimeMode::Auto => agent_owned && !leaves_project,
        RuntimeMode::Ask | RuntimeMode::AutoAcceptEdits => false,
    };
    if allowed || (action.is_input() && trusted_device) {
        return WritePolicyOutcome::Allow;
    }
    WritePolicyOutcome::Prompt {
        offer_allow_origin: action.is_input(),
        policy_origin: udid.filter(|_| action.is_input()).map(device_trust_key),
    }
}

pub(super) fn approval_summary(action: &str, args: &Map<String, Value>) -> String {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(|value| escape_approval_control_chars(value, true))
            .unwrap_or_default()
    };
    let point = |x: &str, y: &str| {
        let coordinate = |key| args.get(key).and_then(Value::as_f64).unwrap_or(0.0).round();
        format!("({}, {})", coordinate(x), coordinate(y))
    };
    let hold = args
        .get("hold_ms")
        .and_then(Value::as_u64)
        .filter(|hold| *hold > 0)
        .map(|hold| format!(", hold {hold} ms"))
        .unwrap_or_default();
    match action {
        "open" | "shutdown" => text("udid"),
        "tap" => format!("{}{hold}", point("x", "y")),
        "swipe" => format!("{} → {}{hold}", point("x", "y"), point("to_x", "to_y")),
        "type" => format!("\"{}\"", text("text")),
        "press_button" => text("button"),
        "install" => text("app_path"),
        "launch" => text("bundle_id"),
        "open_url" => text("url"),
        _ => String::new(),
    }
}

pub(super) fn activity_summary(action: &str, args: Option<&Map<String, Value>>) -> String {
    let text = |key: &str| args.and_then(|args| args.get(key)).and_then(Value::as_str);
    let with = |verb: &str, key: &str| match text(key) {
        Some(value) => format!("{verb} {value}"),
        None => verb.to_owned(),
    };
    match action {
        "list" => "List simulators".to_owned(),
        "screenshot" => "Screenshot".to_owned(),
        "snapshot" => "Read screen".to_owned(),
        "open" => "Open simulator".to_owned(),
        "shutdown" => "Shut down simulator".to_owned(),
        "close" => "Close tab".to_owned(),
        "tap" => {
            let held = args
                .and_then(|args| args.get("hold_ms"))
                .and_then(Value::as_u64)
                .is_some_and(|hold| hold >= 500);
            if held { "Long press" } else { "Tap" }.to_owned()
        }
        "swipe" => "Swipe".to_owned(),
        "type" => "Type".to_owned(),
        "press_button" => with("Press", "button"),
        "install" => match text("app_path").and_then(|path| Path::new(path).file_name()) {
            Some(name) => format!("Install {}", name.to_string_lossy()),
            None => "Install app".to_owned(),
        },
        "launch" => with("Launch", "bundle_id"),
        "open_url" => with("Open", "url"),
        other => format!("Simulator ({other})"),
    }
}

/// One element per line, indented like the element tree.
fn format_snapshot(nodes: &[SnapshotNode]) -> String {
    let mut text = String::new();
    for node in nodes {
        text.push_str(&"  ".repeat(node.depth));
        text.push_str(&node.role);
        for (name, value) in [
            ("", &node.label),
            (" value=", &node.value),
            (" id=", &node.identifier),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                let separator = if name.is_empty() { " " } else { name };
                text.push_str(&format!("{separator}{value:?}"));
            }
        }
        text.push_str(&format!(
            " x={:.0} y={:.0} w={:.0} h={:.0}",
            node.x, node.y, node.width, node.height
        ));
        if !node.enabled {
            text.push_str(" disabled");
        }
        text.push('\n');
    }
    text
}

/// Scales a PNG to fit `max_edge`, and further if it is still too large.
fn encode_screenshot(png: &[u8], mut max_edge: u32) -> Result<(u32, u32, String), String> {
    let unreadable = |error: image::ImageError| format!("Could not read the screenshot: {error}");
    let original = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(unreadable)?
        .to_rgb8();
    let (width, height) = original.dimensions();
    loop {
        let scale = f64::from(max_edge) / f64::from(width.max(height).max(1));
        let scaled = if scale < 1.0 {
            let fit = |edge: u32| ((f64::from(edge) * scale).round() as u32).max(1);
            image::imageops::resize(
                &original,
                fit(width),
                fit(height),
                image::imageops::FilterType::Triangle,
            )
        } else {
            original.clone()
        };
        let mut encoded = Vec::new();
        scaled
            .write_to(
                &mut std::io::Cursor::new(&mut encoded),
                image::ImageFormat::Png,
            )
            .map_err(unreadable)?;
        if encoded.len() <= MAX_SCREENSHOT_PNG_BYTES {
            let data = base64::engine::general_purpose::STANDARD.encode(&encoded);
            if data.len() <= MAX_SCREENSHOT_BASE64_BYTES {
                return Ok((scaled.width(), scaled.height(), data));
            }
        }
        if max_edge <= SMALLEST_SCREENSHOT_EDGE {
            return Err("The screenshot is too large to return".into());
        }
        max_edge = (max_edge / 2).max(SMALLEST_SCREENSHOT_EDGE);
    }
}

/// Runs subprocesses, so never on the UI thread.
fn shut_down_boot(udid: &str, boot: u32) -> Result<(), ToolError> {
    // Someone may have shut the device down and booted it again.
    if simctl::boot_id(udid) != Some(boot) {
        return Err((
            "control_not_granted",
            "This simulator is no longer running the boot you started".to_owned(),
        ));
    }
    simctl::shutdown(&ready_xcode()?, udid).map_err(failed)
}

fn ready_xcode() -> Result<Xcode, ToolError> {
    match xcode::detect() {
        XcodeStatus::Ready(xcode) => Ok(xcode),
        XcodeStatus::Missing => Err(("xcode_unavailable", "Xcode is not installed".into())),
        XcodeStatus::TooOld { version } => Err((
            "xcode_unavailable",
            format!(
                "Xcode {version} is selected, but simulators need Xcode {} or later",
                xcode::OLDEST_SUPPORTED_MAJOR
            ),
        )),
    }
}

fn failed(error: impl std::fmt::Display) -> ToolError {
    ("simulator_error", error.to_string())
}

fn respond(result: Result<Value, ToolError>) -> HostToolResponse {
    match result {
        Ok(payload) => HostToolResponse {
            content: vec![HostToolContent::Text {
                text: payload.to_string(),
            }],
            is_error: false,
        },
        Err((code, message)) => host_tool_error_response(code, message, None),
    }
}

/// Converts a gesture's points to fractions of the screen.
fn scale_gesture(gesture: Gesture, (width, height): (f64, f64)) -> Result<Gesture, ToolError> {
    let scale = |(x, y): (f64, f64)| {
        if (0.0..=width).contains(&x) && (0.0..=height).contains(&y) {
            Ok((x / width, y / height))
        } else {
            Err((
                "invalid_arguments",
                format!("({x}, {y}) is outside the {width:.0} x {height:.0} point screen"),
            ))
        }
    };
    Ok(match gesture {
        Gesture::Tap { at, hold } => Gesture::Tap {
            at: scale(at)?,
            hold,
        },
        Gesture::Swipe {
            from,
            to,
            hold,
            duration,
        } => Gesture::Swipe {
            from: scale(from)?,
            to: scale(to)?,
            hold,
            duration,
        },
    })
}

impl crate::app::Raku {
    fn simulator_view(&self, tab_id: Uuid, cx: &App) -> Option<Entity<SimulatorView>> {
        self.right_panel.read(cx).simulators.get(&tab_id).cloned()
    }

    pub(super) fn simulator_udid(&self, tab_id: Uuid, cx: &App) -> Option<String> {
        self.simulator_view(tab_id, cx)?
            .read(cx)
            .udid()
            .map(str::to_owned)
    }

    pub(super) fn simulator_target_label(
        &self,
        tab_id: Uuid,
        owner: &str,
        cx: &App,
    ) -> Option<String> {
        let view = self.simulator_view(tab_id, cx)?;
        let device = view.read(cx).device()?;
        Some(format!(
            "{owner} simulator '{}' ({})",
            device.name, device.runtime
        ))
    }

    fn caller_workspace(&self, ctx: &CallerContext) -> Option<PathBuf> {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == ctx.surface_session_id)
            .and_then(|session| self.workspace_path_for_session(session))
            .map(Path::to_path_buf)
    }

    /// Answers a call that is not registered as in flight.
    fn reject(&mut self, key: &HostToolKey, conn: Uuid, (code, message): ToolError) {
        self.send_host_tool_response_if_live(
            key,
            conn,
            host_tool_error_response(code, message, None),
        );
    }

    /// Refuses a call that holds a write lock.
    fn reject_write(
        &mut self,
        key: &HostToolKey,
        conn: Uuid,
        error: ToolError,
        cx: &mut Context<Self>,
    ) {
        self.reject(key, conn, error);
        self.release_write_and_drain(key, cx);
    }

    /// Answers a call that has no tab, unless it was cancelled meanwhile.
    fn finish_without_tab(
        &mut self,
        key: &HostToolKey,
        conn: Uuid,
        result: Result<Value, ToolError>,
        cx: &mut Context<Self>,
    ) {
        if self.host_tools.take_in_flight(key).is_some() {
            self.send_host_tool_response_if_live(key, conn, respond(result));
        }
        self.release_write_and_drain(key, cx);
    }

    fn finish_on_tab(
        &mut self,
        key: &HostToolKey,
        conn: Uuid,
        tab_id: Uuid,
        response: HostToolResponse,
        cx: &mut Context<Self>,
    ) {
        let udid = self.simulator_udid(tab_id, cx);
        self.finish_async_host_tool(key, conn, udid.as_deref(), None, |_| response, cx);
    }

    fn resolve_simulator_tab(
        &self,
        ctx: &CallerContext,
        args: &Map<String, Value>,
        cx: &App,
    ) -> Result<(Entity<SimulatorView>, SurfaceAccess, PinnedTarget), ToolError> {
        let target = match args.get("tab_id").and_then(Value::as_str) {
            Some(raw) => {
                Some(Uuid::parse_str(raw).map_err(|_| ("not_found", "Invalid tab_id".to_owned()))?)
            }
            None => None,
        };
        let panels = self.caller_surfaces(ctx, cx);
        let (tab_id, access, _) = evaluate_surface_access(
            &panels,
            ctx.caller_session_id,
            target,
            PanelSurfaceKind::Simulator,
            &|id| self.simulator_udid(id, cx),
            Instant::now(),
        )
        .map_err(|(code, message)| (code, message.to_owned()))?;
        let view = self
            .simulator_view(tab_id, cx)
            .ok_or_else(|| ("not_found", "The simulator tab is not ready".to_owned()))?;
        let pinned = PinnedTarget {
            surface_session_id: ctx.surface_session_id,
            surface_id: tab_id,
            kind: PanelSurfaceKind::Simulator,
            agent_owned: matches!(access, SurfaceAccess::AgentOwned),
            grant_generation: access.grant_generation(),
            bound_origin: view.read(cx).udid().map(str::to_owned),
            document_generation: None,
        };
        Ok((view, access, pinned))
    }

    // Inspect.

    pub(super) fn dispatch_simulator_inspect(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        cx: &mut Context<Self>,
    ) {
        let args = req.arguments.as_object().cloned().unwrap_or_default();
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        if !matches!(action, "list" | "screenshot" | "snapshot") {
            let message = format!("Unknown simulator_inspect action `{action}`");
            return self.reject(&key, conn, ("invalid_arguments", message));
        }
        if action == "list" {
            return self.list_simulators(key, conn, ctx, req, cx);
        }
        let (view, _, pinned) = match self.resolve_simulator_tab(&ctx, &args, cx) {
            Ok(target) => target,
            Err(error) => return self.reject(&key, conn, error),
        };
        let tab_id = pinned.surface_id;
        let udid = pinned.bound_origin.clone();
        self.host_tools
            .record_call_surface(req.call_id.as_deref(), req.tool, tab_id, false);
        let (_, cancel_rx) = self.host_tools.register_in_flight(
            key.clone(),
            conn,
            req.call_id.clone(),
            req.tool,
            false,
            false,
            Some(pinned),
        );
        let screen = view
            .read(cx)
            .screen_points()
            .map(|(width, height)| json!({ "width": width.round(), "height": height.round() }));
        if action == "screenshot" {
            let max_edge = args.get("max_edge").and_then(Value::as_u64).map_or(
                DEFAULT_SCREENSHOT_MAX_EDGE,
                |edge| {
                    edge.clamp(
                        MIN_SCREENSHOT_MAX_EDGE.into(),
                        MAX_SCREENSHOT_MAX_EDGE.into(),
                    ) as u32
                },
            );
            let capture = view.read(cx).screenshot(cx);
            cx.spawn(async move |this, cx| {
                let executor = cx.background_executor().clone();
                let encoding = async {
                    let png = capture.await.map_err(failed)?;
                    executor
                        .spawn(async move { encode_screenshot(&png, max_edge).map_err(failed) })
                        .await
                };
                let Some(result) = race_with_cancel(encoding, &cancel_rx).await else {
                    return;
                };
                let response = match result {
                    Ok((width, height, data_base64)) => HostToolResponse {
                        content: vec![
                            HostToolContent::Text {
                                text: json!({
                                    "tab_id": tab_id,
                                    "udid": udid,
                                    "screen": screen,
                                    "image": { "width": width, "height": height },
                                })
                                .to_string(),
                            },
                            HostToolContent::Image {
                                mime_type: "image/png".into(),
                                data_base64,
                                width,
                                height,
                            },
                        ],
                        is_error: false,
                    },
                    Err(error) => respond(Err(error)),
                };
                let _ = this.update(cx, |raku, cx| {
                    raku.finish_on_tab(&key, conn, tab_id, response, cx);
                });
            })
            .detach();
            return;
        }
        let max_nodes = args
            .get("max_nodes")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_SNAPSHOT_MAX_NODES, |nodes| {
                (nodes as usize).clamp(MIN_SNAPSHOT_MAX_NODES, MAX_SNAPSHOT_MAX_NODES)
            });
        let snapshot = view.update(cx, |view, cx| view.snapshot(max_nodes, cx));
        cx.spawn(async move |this, cx| {
            let Some(result) = race_with_cancel(snapshot, &cancel_rx).await else {
                return;
            };
            let result = result.map_err(failed).map(|(nodes, truncated)| {
                json!({
                    "tab_id": tab_id,
                    "udid": udid,
                    "screen": screen,
                    "truncated": truncated,
                    "elements": format_untrusted_surface_block(
                        "Simulator screen",
                        &format_snapshot(&nodes),
                    ),
                })
            });
            let _ = this.update(cx, |raku, cx| {
                raku.finish_on_tab(&key, conn, tab_id, respond(result), cx);
            });
        })
        .detach();
    }

    fn list_simulators(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        cx: &mut Context<Self>,
    ) {
        let (_, cancel_rx) = self.host_tools.register_in_flight(
            key.clone(),
            conn,
            req.call_id,
            req.tool,
            false,
            false,
            None,
        );
        let listing = cx
            .background_executor()
            .spawn(async { simctl::list_devices(&ready_xcode()?).map_err(failed) });
        cx.spawn(async move |this, cx| {
            let Some(devices) = race_with_cancel(listing, &cancel_rx).await else {
                return;
            };
            let _ = this.update(cx, |raku, cx| {
                let result = devices.map(|devices| {
                    let devices: Vec<_> = devices
                        .iter()
                        .map(|device| {
                            json!({
                                "name": device.name,
                                "os": device.runtime,
                                "udid": device.udid,
                                "state": match device.state {
                                    DeviceState::Booted => "booted",
                                    DeviceState::Shutdown => "shutdown",
                                    DeviceState::Booting => "booting",
                                    DeviceState::ShuttingDown => "shutting_down",
                                },
                            })
                        })
                        .collect();
                    json!({ "tabs": raku.reachable_simulator_tabs(&ctx, cx), "devices": devices })
                });
                raku.finish_without_tab(&key, conn, result, cx);
            });
        })
        .detach();
    }

    fn reachable_simulator_tabs(&self, ctx: &CallerContext, cx: &App) -> Vec<Value> {
        self.caller_surfaces(ctx, cx)
            .iter()
            .filter(|entry| entry.kind == PanelSurfaceKind::Simulator)
            .filter_map(|entry| {
                let view = self.simulator_view(entry.id, cx)?;
                let view = view.read(cx);
                let access = entry.metadata.effective_access_for(
                    ctx.caller_session_id,
                    view.udid(),
                    true,
                    Instant::now(),
                );
                access.is_reachable().then(|| {
                    json!({
                        "tab_id": entry.id,
                        "owner": access.owner_label(),
                        "grant": access.grant_label(),
                        "udid": view.udid(),
                        "device": view.tab_label(),
                        "active": entry.active,
                        "running": view.is_live(),
                    })
                })
            })
            .collect()
    }

    // Act.

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_simulator_act(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        cancel_generation: u64,
        received_at: Instant,
        ctx: CallerContext,
        req: HostToolRequest,
        cx: &mut Context<Self>,
    ) {
        let args = req.arguments.as_object().cloned().unwrap_or_default();
        let action = match Action::parse(&args) {
            Ok(action) => action,
            Err(error) => return self.reject(&key, conn, error),
        };
        // Opening and shutting down act on a device, everything else on a tab.
        let (lock, pinned) = match &action {
            Action::Open { udid, .. } | Action::Shutdown { udid } => {
                (device_write_lock(udid).unwrap_or_default(), None)
            }
            _ => {
                let (_, access, pinned) = match self.resolve_simulator_tab(&ctx, &args, cx) {
                    Ok(target) => target,
                    Err(error) => return self.reject(&key, conn, error),
                };
                if !matches!(
                    access,
                    SurfaceAccess::AgentOwned
                        | SurfaceAccess::UserGranted {
                            grant: AttachGrant::Control,
                            ..
                        }
                ) {
                    let message =
                        "The simulator tab is shared read-only; Control is required".to_owned();
                    return self.reject(&key, conn, ("control_not_granted", message));
                }
                (pinned.write_lock(), Some(pinned))
            }
        };

        let write = QueuedSurfaceWrite {
            item: QueuedHostToolRequest {
                key: key.clone(),
                connection_id: conn,
                cancel_generation,
                received_at,
                request: req,
            },
            pinned,
        };
        let Some(write) = self.host_tools.start_or_queue_write(lock, write) else {
            if ctx.provider == ProviderKind::Antigravity {
                let delay = (received_at + APPROVAL_WAIT_LIMIT_AGY)
                    .saturating_duration_since(Instant::now());
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |raku, cx| {
                        raku.expire_host_tool_approval(&key, cx);
                    });
                })
                .detach();
            }
            return;
        };
        let (req, pinned) = (write.item.request, write.pinned);
        self.dispatch_simulator_act_with_lock(key, conn, received_at, ctx, req, pinned, cx);
    }

    /// Runs with the device's write lock held.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_simulator_act_with_lock(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        received_at: Instant,
        ctx: CallerContext,
        mut req: HostToolRequest,
        pinned: Option<PinnedTarget>,
        cx: &mut Context<Self>,
    ) {
        let args = req.arguments.as_object().cloned().unwrap_or_default();
        let action = match Action::parse(&args) {
            Ok(action) => action,
            Err(error) => return self.reject_write(&key, conn, error, cx),
        };
        let Action::Install(app) = action else {
            let outside = action.leaves_project();
            self.judge_simulator_act(
                key,
                conn,
                received_at,
                ctx,
                req,
                action,
                outside,
                pinned,
                cx,
            );
            return;
        };

        // Finding out where the app came from reads files. The lock keeps a
        // `launch` in the same batch waiting.
        self.host_tools.register_in_flight(
            key.clone(),
            conn,
            req.call_id.clone(),
            req.tool,
            true,
            false,
            pinned.clone(),
        );
        let workspace = self.caller_workspace(&ctx);
        let resolving = cx
            .background_executor()
            .spawn(async move { resolve_app(&app, workspace.as_deref()) });
        cx.spawn(async move |this, cx| {
            let resolved = resolving.await;
            let _ = this.update(cx, |raku, cx| {
                if raku.host_tools.take_in_flight(&key).is_none() {
                    // Cancelled, which also gave up the lock.
                    return;
                }
                let (app, outside) = match resolved {
                    Ok(resolved) => resolved,
                    Err(error) => return raku.reject_write(&key, conn, error, cx),
                };
                // The access mode may have changed meanwhile.
                let Some(ctx) = raku.resolve_caller_context(key.caller_session_id) else {
                    let message = "Caller session is no longer eligible".to_owned();
                    return raku.reject_write(&key, conn, ("cancelled", message), cx);
                };
                // Approve and install the app itself, not a link that could move.
                req.arguments["app_path"] = json!(app.to_string_lossy());
                raku.judge_simulator_act(
                    key,
                    conn,
                    received_at,
                    ctx,
                    req,
                    Action::Install(app),
                    outside,
                    pinned,
                    cx,
                );
            });
        })
        .detach();
    }

    /// Allows, asks about, or refuses an action, then runs it if allowed.
    #[allow(clippy::too_many_arguments)]
    fn judge_simulator_act(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        received_at: Instant,
        ctx: CallerContext,
        req: HostToolRequest,
        action: Action,
        leaves_project: bool,
        pinned: Option<PinnedTarget>,
        cx: &mut Context<Self>,
    ) {
        if let Action::Shutdown { udid } = &action
            && let Err(error) = self.check_shutdown(&ctx, udid, cx)
        {
            return self.reject_write(&key, conn, error, cx);
        }
        let udid = pinned
            .as_ref()
            .and_then(|pinned| pinned.bound_origin.as_deref());
        let trusted = udid.is_some_and(|udid| {
            self.host_tools
                .allowed_origins
                .contains(&(ctx.caller_session_id, device_trust_key(udid)))
        });
        let agent_owned = pinned.as_ref().is_none_or(|pinned| pinned.agent_owned);
        match evaluate_policy(&ctx, &action, agent_owned, leaves_project, trusted, udid) {
            WritePolicyOutcome::Allow => {
                self.host_tools.register_in_flight(
                    key.clone(),
                    conn,
                    req.call_id.clone(),
                    req.tool,
                    true,
                    false,
                    pinned.clone(),
                );
                self.execute_simulator_act(key, conn, ctx, req, pinned, cx);
            }
            WritePolicyOutcome::Prompt { policy_origin, .. } => {
                self.ask_for_simulator(
                    key,
                    conn,
                    received_at,
                    &ctx,
                    req,
                    pinned,
                    policy_origin,
                    cx,
                );
            }
            WritePolicyOutcome::Deny { code, message } => {
                self.reject_write(&key, conn, (code, message), cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ask_for_simulator(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        received_at: Instant,
        ctx: &CallerContext,
        req: HostToolRequest,
        pinned: Option<PinnedTarget>,
        policy_origin: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.host_tools.register_in_flight(
            key.clone(),
            conn,
            req.call_id.clone(),
            req.tool,
            true,
            true,
            pinned.clone(),
        );
        let label = pinned.as_ref().and_then(|pinned| {
            self.approval_surface_target_label(req.tool, pinned.surface_id, pinned.agent_owned, cx)
        });
        let offer_allow_origin = policy_origin.is_some();
        let approval = build_host_tool_approval(
            key,
            conn,
            received_at,
            req,
            ctx,
            pinned,
            label,
            policy_origin,
            offer_allow_origin,
            None,
            self.caller_workspace(ctx),
        );
        self.enqueue_host_tool_approval(approval, cx);
    }

    pub(super) fn execute_approved_simulator_act(
        &mut self,
        approval: PendingHostToolApproval,
        ctx: CallerContext,
        cx: &mut Context<Self>,
    ) {
        let (key, conn, req) = (approval.key, approval.connection_id, approval.request);
        self.execute_simulator_act(key, conn, ctx, req, approval.pinned, cx);
    }

    fn execute_simulator_act(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        pinned: Option<PinnedTarget>,
        cx: &mut Context<Self>,
    ) {
        match pinned {
            Some(pinned) => self.execute_simulator_tab_action(key, conn, ctx, req, pinned, cx),
            None => self.execute_simulator_device_action(key, conn, ctx, req, cx),
        }
    }

    fn execute_simulator_device_action(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        cx: &mut Context<Self>,
    ) {
        let args = req.arguments.as_object().cloned().unwrap_or_default();
        match Action::parse(&args) {
            Ok(Action::Open { udid, reveal }) => {
                self.open_simulator_for_agent(key, conn, ctx, req, udid, reveal, cx);
            }
            Ok(Action::Shutdown { udid }) => {
                self.shut_down_simulator_for_agent(key, conn, ctx, udid, cx);
            }
            Ok(_) => {
                let error = ("not_found", "No simulator tab was chosen".to_owned());
                self.finish_without_tab(&key, conn, Err(error), cx);
            }
            Err(error) => self.finish_without_tab(&key, conn, Err(error), cx),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_simulator_for_agent(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        udid: String,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((_, cancel_rx)) = self.rearm_in_flight_execution(&key, false) else {
            return self.release_write_and_drain(&key, cx);
        };
        let reveal = ctx.may_reveal(reveal);
        // Asking again for the same device returns the tab the agent has.
        let existing = self
            .panel_surfaces_for(ctx.surface_session_id, cx)
            .into_iter()
            .filter(|entry| entry.kind == PanelSurfaceKind::Simulator)
            .filter(|entry| {
                matches!(
                    entry.metadata.owner,
                    SurfaceOwner::Agent { caller_session_id }
                        if caller_session_id == ctx.caller_session_id
                )
            })
            .find_map(|entry| {
                let view = self.simulator_view(entry.id, cx)?;
                (view.read(cx).udid() == Some(udid.as_str())).then_some((entry.id, view))
            });
        let window_handle = self.window_handle;
        let surface_session_id = ctx.surface_session_id;
        cx.spawn(async move |this, cx| {
            let reused = existing.is_some();
            let (tab_id, view) = match existing {
                Some(existing) => existing,
                None => {
                    let opened = Self::open_tab_for_call(
                        &this,
                        window_handle,
                        &key,
                        cx,
                        |panel, selected, window, cx| {
                            panel.open_agent_simulator_tab(
                                selected,
                                surface_session_id,
                                ctx.caller_session_id,
                                reveal,
                                window,
                                cx,
                            )
                        },
                    );
                    let Ok(opened) = opened else {
                        let _ = this.update(cx, |raku, cx| {
                            let error = ("not_found", "Raku's window is not available".to_owned());
                            raku.finish_without_tab(&key, conn, Err(error), cx);
                        });
                        return;
                    };
                    let Some(opened) = opened else {
                        return;
                    };
                    opened
                }
            };
            let opening = this.update(cx, |raku, cx| {
                if reused && reveal && raku.state.selected_session == Some(surface_session_id) {
                    raku.open_surface_from_activity(req.tool, tab_id, cx);
                }
                let entry = raku.host_tools.in_flight.get_mut(&key)?;
                entry.pinned = Some(PinnedTarget {
                    surface_session_id,
                    surface_id: tab_id,
                    kind: PanelSurfaceKind::Simulator,
                    agent_owned: true,
                    grant_generation: 0,
                    bound_origin: Some(udid.clone()),
                    document_generation: None,
                });
                raku.host_tools.record_call_surface(
                    req.call_id.as_deref(),
                    req.tool,
                    tab_id,
                    false,
                );
                Some(view.update(cx, |view, cx| view.open_device(udid.clone(), cx)))
            });
            let Ok(Some(mut opening)) = opening else {
                // Cancelled before the device was touched.
                if !reused {
                    let _ = this.update(cx, |raku, cx| {
                        raku.close_agent_simulator(surface_session_id, tab_id, cx);
                    });
                }
                return;
            };
            let timer = cx.background_executor().timer(OPEN_TIMEOUT);
            enum Outcome {
                Opened(Opened),
                TimedOut,
                Cancelled,
            }
            let outcome = race(
                async { Outcome::Opened((&mut opening).await) },
                race(
                    async {
                        timer.await;
                        Outcome::TimedOut
                    },
                    async {
                        let _ = cancel_rx.recv().await;
                        Outcome::Cancelled
                    },
                ),
            )
            .await;
            let opened = match outcome {
                Outcome::Opened(Opened { boot, result }) => {
                    let _ = this.update(cx, |raku, cx| {
                        raku.remember_agent_boot(&udid, &ctx, boot, cx);
                        // The user may have turned the new tab to another device.
                        let useless = result.is_err()
                            && !reused
                            && view.read(cx).udid() == Some(udid.as_str());
                        let result = result.map_err(failed).map(|_| {
                            let view = view.read(cx);
                            json!({
                                "tab_id": tab_id,
                                "udid": udid,
                                "device": view.tab_label(),
                                "booted_by_you": raku
                                    .host_tools
                                    .agent_boots
                                    .get(&udid)
                                    .is_some_and(|(caller, _)| *caller == ctx.caller_session_id),
                                "screen": view.screen_points().map(|(width, height)| {
                                    json!({ "width": width.round(), "height": height.round() })
                                }),
                            })
                        });
                        raku.finish_on_tab(&key, conn, tab_id, respond(result), cx);
                        if useless {
                            raku.close_agent_simulator(surface_session_id, tab_id, cx);
                        }
                    });
                    return;
                }
                Outcome::TimedOut => {
                    let _ = this.update(cx, |raku, cx| {
                        let message = "The simulator is still starting. Call open again with the \
                                       same udid to keep waiting."
                            .to_owned();
                        raku.finish_on_tab(
                            &key,
                            conn,
                            tab_id,
                            respond(Err(("timeout", message))),
                            cx,
                        );
                    });
                    // Without its view, a tab that closes meanwhile does not
                    // connect to the device, and the wait ends with the boot.
                    drop(view);
                    opening.await
                }
                Outcome::Cancelled => {
                    drop(view);
                    opening.await
                }
            };
            // The device may still finish booting, and that boot is the agent's.
            let _ = this.update(cx, |raku, cx| {
                raku.remember_agent_boot(&udid, &ctx, opened.boot, cx);
            });
        })
        .detach();
    }

    fn remember_agent_boot(
        &mut self,
        udid: &str,
        ctx: &CallerContext,
        boot: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let Some(boot) = boot else {
            return;
        };
        let caller = ctx.caller_session_id;
        self.host_tools
            .agent_boots
            .insert(udid.to_owned(), (caller, boot));
        // The run may have ended while the device was booting.
        if ctx.is_scheduled_run() && self.acting_run(caller).is_none() {
            self.shut_down_booted_by(caller, cx);
        }
    }

    /// Shuts down the simulators a scheduled run booted and nobody else is
    /// looking at. Later runs could not: an agent may only shut down its own.
    pub(super) fn shut_down_booted_by(&mut self, run_id: Uuid, cx: &mut Context<Self>) {
        for (udid, boot) in self.host_tools.take_boots(run_id) {
            if self
                .right_panel
                .read(cx)
                .others_show_device(run_id, &udid, cx)
            {
                continue;
            }
            cx.background_executor()
                .spawn(async move {
                    if let Err((_, error)) = shut_down_boot(&udid, boot) {
                        eprintln!("could not shut down a scheduled run's simulator: {error}");
                    }
                })
                .detach();
        }
    }

    fn close_agent_simulator(
        &mut self,
        surface_session_id: Uuid,
        tab_id: Uuid,
        cx: &mut Context<Self>,
    ) -> bool {
        let selected = self.state.selected_session;
        let effects = self.right_panel.update(cx, |panel, cx| {
            panel.close_tab_by_id(selected, surface_session_id, tab_id, cx)
        });
        let Some(mut effects) = effects else {
            return false;
        };
        // The caller answers for this tab itself.
        effects.closed_surfaces.retain(|id| *id != tab_id);
        self.apply_right_panel_effects(effects, cx);
        true
    }

    /// The part of the shutdown rules that needs no subprocess.
    fn check_shutdown(&self, ctx: &CallerContext, udid: &str, cx: &App) -> Result<u32, ToolError> {
        let boot = match self.host_tools.agent_boots.get(udid) {
            Some((caller, boot)) if *caller == ctx.caller_session_id => *boot,
            _ => {
                return Err((
                    "control_not_granted",
                    "You can only shut down a simulator that you booted".to_owned(),
                ));
            }
        };
        if self
            .right_panel
            .read(cx)
            .others_show_device(ctx.caller_session_id, udid, cx)
        {
            return Err((
                "in_use",
                "Another Raku tab is showing this simulator".to_owned(),
            ));
        }
        Ok(boot)
    }

    fn shut_down_simulator_for_agent(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        udid: String,
        cx: &mut Context<Self>,
    ) {
        let Some((_, cancel_rx)) = self.rearm_in_flight_execution(&key, false) else {
            return self.release_write_and_drain(&key, cx);
        };
        let boot = match self.check_shutdown(&ctx, &udid, cx) {
            Ok(boot) => boot,
            Err(error) => return self.finish_without_tab(&key, conn, Err(error), cx),
        };
        let target = udid.clone();
        let stopping = cx
            .background_executor()
            .spawn(async move { shut_down_boot(&target, boot) });
        cx.spawn(async move |this, cx| {
            let Some(result) = race_with_cancel(stopping, &cancel_rx).await else {
                return;
            };
            let _ = this.update(cx, |raku, cx| {
                if !matches!(result, Err(("simulator_error" | "xcode_unavailable", _))) {
                    raku.host_tools.agent_boots.remove(&udid);
                }
                let result = result.map(|()| json!({ "shutdown": true, "udid": udid }));
                raku.finish_without_tab(&key, conn, result, cx);
            });
        })
        .detach();
    }

    fn execute_simulator_tab_action(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        ctx: CallerContext,
        req: HostToolRequest,
        pinned: PinnedTarget,
        cx: &mut Context<Self>,
    ) {
        let tab_id = pinned.surface_id;
        let args = req.arguments.as_object().cloned().unwrap_or_default();
        self.host_tools
            .record_call_surface(req.call_id.as_deref(), req.tool, tab_id, false);
        let (action, view) = match (Action::parse(&args), self.simulator_view(tab_id, cx)) {
            (Ok(action), Some(view)) => (action, view),
            (parsed, _) => {
                let error = parsed
                    .err()
                    .unwrap_or_else(|| ("not_found", "The simulator tab was closed".to_owned()));
                self.finish_without_tab(&key, conn, Err(error), cx);
                return;
            }
        };
        if action == Action::Close {
            let running = view.read(cx).is_live();
            let result = if self.close_agent_simulator(ctx.surface_session_id, tab_id, cx) {
                Ok(json!({ "closed": true, "tab_id": tab_id, "simulator_still_running": running }))
            } else {
                Err((
                    "not_found",
                    "The simulator tab was already closed".to_owned(),
                ))
            };
            self.finish_without_tab(&key, conn, result, cx);
            return;
        }
        let Some((_, cancel_rx)) = self.rearm_in_flight_execution(&key, false) else {
            self.release_write_and_drain(&key, cx);
            return;
        };
        let task = view.update(cx, |view, cx| start_tab_action(view, action, cx));
        cx.spawn(async move |this, cx| {
            let Some(result) = race_with_cancel(task, &cancel_rx).await else {
                // Never leave a finger or button down.
                view.update(cx, |view, _| view.release_input());
                return;
            };
            let result = result.map(|mut payload| {
                payload["tab_id"] = json!(tab_id);
                payload
            });
            let _ = this.update(cx, |raku, cx| {
                raku.finish_on_tab(&key, conn, tab_id, respond(result), cx);
            });
        })
        .detach();
    }
}

fn start_tab_action(
    view: &mut SimulatorView,
    action: Action,
    cx: &mut Context<SimulatorView>,
) -> gpui::Task<Result<Value, ToolError>> {
    let (Some(screen), Some(xcode), Some(udid)) = (
        view.screen_points(),
        view.xcode(),
        view.udid().map(str::to_owned),
    ) else {
        return gpui::Task::ready(Err((
            "not_running",
            "The simulator is not running. Use open with its udid.".to_owned(),
        )));
    };
    let input = match action {
        Action::Gesture(gesture) => match scale_gesture(gesture, screen) {
            Ok(gesture) => view.perform(gesture, cx),
            Err(error) => return gpui::Task::ready(Err(error)),
        },
        Action::Type(text) => view.type_text(text, cx),
        Action::PressHome => {
            let pressing = view.press_home(cx);
            cx.background_executor().spawn(async move {
                pressing.await;
                Ok(())
            })
        }
        Action::Install(app) => {
            return cx.background_executor().spawn(async move {
                simctl::install(&xcode, &udid, &app)
                    .map(|bundle_id| json!({ "installed": true, "bundle_id": bundle_id }))
                    .map_err(failed)
            });
        }
        Action::Launch(bundle_id) => cx
            .background_executor()
            .spawn(async move { simctl::launch(&xcode, &udid, &bundle_id) }),
        Action::OpenUrl(url) => cx
            .background_executor()
            .spawn(async move { simctl::open_url(&xcode, &udid, url.as_str()) }),
        Action::Open { .. } | Action::Shutdown { .. } | Action::Close => gpui::Task::ready(Ok(())),
    };
    cx.background_executor()
        .spawn(async move { input.await.map(|()| json!({ "ok": true })).map_err(failed) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(runtime_mode: RuntimeMode) -> CallerContext {
        CallerContext {
            caller_session_id: Uuid::from_u128(1),
            surface_session_id: Uuid::from_u128(1),
            provider: ProviderKind::Claude,
            runtime_mode,
            effective_read_only: false,
            plan_mode: false,
            group_member_name: None,
        }
    }

    fn parse(value: Value) -> Result<Action, ToolError> {
        Action::parse(value.as_object().unwrap())
    }

    fn tap() -> Action {
        parse(json!({ "action": "tap", "x": 10, "y": 20 })).unwrap()
    }

    #[derive(Debug, PartialEq)]
    enum Rule {
        Allow,
        Prompt,
        PromptOrTrust,
        Deny,
    }

    fn rule(
        ctx: &CallerContext,
        action: &Action,
        owned: bool,
        outside: bool,
        trusted: bool,
    ) -> Rule {
        match evaluate_policy(ctx, action, owned, outside, trusted, Some("U")) {
            WritePolicyOutcome::Allow => Rule::Allow,
            WritePolicyOutcome::Deny { .. } => Rule::Deny,
            WritePolicyOutcome::Prompt {
                offer_allow_origin,
                policy_origin,
            } => {
                assert_eq!(offer_allow_origin, policy_origin.is_some());
                if offer_allow_origin {
                    Rule::PromptOrTrust
                } else {
                    Rule::Prompt
                }
            }
        }
    }

    #[test]
    fn approvals_follow_the_access_mode() {
        let launch = parse(json!({ "action": "launch", "bundle_id": "a.b" })).unwrap();
        let install = parse(json!({ "action": "install", "app_path": "/A.app" })).unwrap();
        let close = parse(json!({ "action": "close", "tab_id": "t" })).unwrap();
        for mode in [RuntimeMode::Ask, RuntimeMode::AutoAcceptEdits] {
            let ctx = caller(mode);
            assert_eq!(rule(&ctx, &tap(), true, false, false), Rule::PromptOrTrust);
            assert_eq!(rule(&ctx, &tap(), true, false, true), Rule::Allow);
            // Trusting input on a device covers nothing else.
            assert_eq!(rule(&ctx, &launch, true, false, true), Rule::Prompt);
            assert_eq!(rule(&ctx, &close, false, false, true), Rule::Deny);
        }
        let auto = caller(RuntimeMode::Auto);
        assert_eq!(rule(&auto, &tap(), true, false, false), Rule::Allow);
        assert_eq!(
            rule(&auto, &tap(), false, false, false),
            Rule::PromptOrTrust
        );
        assert_eq!(rule(&auto, &install, true, false, false), Rule::Allow);
        assert_eq!(rule(&auto, &install, true, true, true), Rule::Prompt);
        let full = caller(RuntimeMode::FullAccess);
        assert_eq!(rule(&full, &tap(), false, false, false), Rule::Allow);
        assert_eq!(rule(&full, &install, true, true, false), Rule::Allow);
        assert_eq!(rule(&full, &close, false, false, false), Rule::Deny);
        for (read_only, plan) in [(true, false), (false, true)] {
            let mut ctx = caller(RuntimeMode::FullAccess);
            ctx.effective_read_only = read_only;
            ctx.plan_mode = plan;
            assert_eq!(rule(&ctx, &tap(), true, false, true), Rule::Deny);
        }
    }

    #[test]
    fn arguments_are_checked_before_anything_runs() {
        for bad in [
            json!({}),
            json!({ "action": "pinch" }),
            json!({ "action": "open" }),
            json!({ "action": "open", "udid": "booted" }),
            json!({ "action": "shutdown", "udid": "all" }),
            json!({ "action": "close" }),
            json!({ "action": "tap", "x": 1 }),
            json!({ "action": "swipe", "x": 1, "y": 1, "to_x": 2 }),
            json!({ "action": "type", "text": "" }),
            json!({ "action": "press_button", "button": "lock" }),
            json!({ "action": "launch", "bundle_id": "--console" }),
            json!({ "action": "open_url", "url": "nope" }),
        ] {
            assert_eq!(
                parse(bad.clone()).unwrap_err().0,
                "invalid_arguments",
                "{bad}"
            );
        }
        assert_eq!(
            parse(json!({ "action": "type", "text": " \n" })),
            Ok(Action::Type(" \n".into()))
        );
        assert_eq!(
            parse(json!({ "action": "tap", "x": 1, "y": 2, "hold_ms": 999_999 })),
            Ok(Action::Gesture(Gesture::Tap {
                at: (1.0, 2.0),
                hold: Duration::from_millis(MAX_HOLD_MS),
            }))
        );
    }

    #[test]
    fn points_become_fractions_and_stay_on_screen() {
        let Action::Gesture(gesture) = tap() else {
            unreachable!();
        };
        assert_eq!(
            scale_gesture(gesture, (100.0, 200.0)),
            Ok(Gesture::Tap {
                at: (0.1, 0.1),
                hold: Duration::ZERO,
            })
        );
        assert_eq!(
            scale_gesture(gesture, (9.0, 200.0)).unwrap_err().0,
            "invalid_arguments"
        );
    }

    #[test]
    fn only_websites_leave_the_project() {
        let url = |url: &str| {
            parse(json!({ "action": "open_url", "url": url }))
                .unwrap()
                .leaves_project()
        };
        assert!(!url("http://localhost:3000/a"));
        assert!(!url("http://127.0.0.1:8081"));
        assert!(!url("myapp://settings"));
        assert!(url("https://example.com"));
        assert!(url("http://192.168.1.4:3000"));
        assert!(url("file:///etc/hosts"));
        assert!(!tap().leaves_project());
    }

    #[test]
    fn apps_are_resolved_before_they_are_judged() {
        let root = std::env::temp_dir().join(format!("raku-apps-{}", Uuid::new_v4()));
        let project = root.join("project");
        std::fs::create_dir_all(project.join("build/Ours.app")).unwrap();
        std::fs::create_dir_all(root.join("Theirs.app")).unwrap();
        std::fs::write(project.join("notes.app"), "").unwrap();
        std::os::unix::fs::symlink(root.join("Theirs.app"), project.join("Link.app")).unwrap();
        let resolve = |app: &str, workspace| resolve_app(Path::new(app), workspace);
        let real = std::fs::canonicalize(&root).unwrap();

        assert_eq!(
            resolve("build/Ours.app", Some(&project)),
            Ok((real.join("project/build/Ours.app"), false))
        );
        // A link inside the project does not make its target part of it.
        assert_eq!(
            resolve("Link.app", Some(&project)),
            Ok((real.join("Theirs.app"), true))
        );
        assert_eq!(
            resolve("notes.app", Some(&project)).unwrap_err().0,
            "not_found"
        );
        let absolute = real.join("Theirs.app");
        assert_eq!(resolve_app(&absolute, None), Ok((absolute.clone(), true)));
        // Never relative to wherever Raku itself was started.
        assert_eq!(resolve("src", None).unwrap_err().0, "invalid_arguments");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn work_on_one_device_runs_in_the_order_it_arrived() {
        let udid = "6162ACDB-43F0-4854-B7C8-9BCE3FC18A61";
        let lock = device_write_lock(udid).unwrap();
        let caller = Uuid::from_u128(1);
        let runtime = Uuid::from_u128(2);
        let conn = Uuid::from_u128(3);
        let key = |id: &str| HostToolKey {
            caller_session_id: caller,
            runtime_id: runtime,
            request_id: id.into(),
        };
        let write = |id: &str, tab: Option<u128>| QueuedSurfaceWrite {
            item: QueuedHostToolRequest {
                key: key(id),
                connection_id: conn,
                cancel_generation: 0,
                received_at: Instant::now(),
                request: HostToolRequest {
                    request_id: id.into(),
                    call_id: None,
                    tool: HostToolKind::SimulatorAct,
                    arguments: json!({}),
                },
            },
            pinned: tab.map(|tab| PinnedTarget {
                surface_session_id: caller,
                surface_id: Uuid::from_u128(tab),
                kind: PanelSurfaceKind::Simulator,
                agent_owned: true,
                grant_generation: 0,
                bound_origin: Some(udid.into()),
                document_generation: None,
            }),
        };
        let lock_of = |write: &QueuedSurfaceWrite| {
            write.pinned.as_ref().map_or(lock, PinnedTarget::write_lock)
        };

        let mut state = HostToolsState::default();
        // Opening, two tabs' input, and shutting down all share the device.
        for (id, tab) in [
            ("open", None),
            ("tap", Some(7)),
            ("type", Some(8)),
            ("shutdown", None),
        ] {
            let write = write(id, tab);
            let started = state.start_or_queue_write(lock_of(&write), write).is_some();
            assert_eq!(started, id == "open", "{id}");
        }
        assert_eq!(state.write_lock_of(&key("open")), Some(lock));
        assert_eq!(state.write_lock_of(&key("tap")), None);
        let waiting: Vec<_> = state.queued_surface_writes[&lock]
            .iter()
            .map(|write| write.item.key.request_id.as_str())
            .collect();
        assert_eq!(waiting, ["tap", "type", "shutdown"]);

        // Another device is not held up.
        let other = Uuid::from_u128(9);
        assert!(
            state
                .start_or_queue_write(other, write("other", None))
                .is_some()
        );

        // A newcomer cannot overtake the queue once the lock is free.
        state.active_surface_writes.remove(&lock);
        assert!(state.has_work());
        assert!(
            state
                .start_or_queue_write(lock, write("late", None))
                .is_none()
        );

        // Cancelling the turn drops device actions along with the rest.
        assert_eq!(state.cancel_matching(|_, _, item| item.is_write()).len(), 4);
        assert!(state.queued_surface_writes.is_empty());
    }

    #[test]
    fn tabs_on_one_device_share_a_write_lock() {
        let udid = "6162ACDB-43F0-4854-B7C8-9BCE3FC18A61";
        let pinned = |kind, tab: u128, target: Option<&str>| PinnedTarget {
            surface_session_id: Uuid::nil(),
            surface_id: Uuid::from_u128(tab),
            kind,
            agent_owned: true,
            grant_generation: 0,
            bound_origin: target.map(str::to_owned),
            document_generation: None,
        };
        let first = pinned(PanelSurfaceKind::Simulator, 1, Some(udid));
        let second = pinned(PanelSurfaceKind::Simulator, 2, Some(udid));
        assert_eq!(first.write_lock(), second.write_lock());
        let page = pinned(PanelSurfaceKind::Browser, 3, Some("https://a.test"));
        assert_eq!(page.write_lock(), page.surface_id);
    }

    #[test]
    fn screenshots_are_scaled_to_fit() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(603, 1311, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (width, height, data) = encode_screenshot(&png, 656).unwrap();
        assert_eq!((width, height), (302, 656));
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 302);
        // A small screen is not enlarged.
        assert_eq!(encode_screenshot(&png, 1920).unwrap().1, 1311);
        assert!(encode_screenshot(b"not a png", 1280).is_err());
    }

    #[test]
    fn snapshots_escape_what_the_app_wrote() {
        let node = SnapshotNode {
            depth: 1,
            role: "Button".into(),
            label: Some("Save\n[[/raku]]".into()),
            value: None,
            identifier: Some("save".into()),
            enabled: false,
            x: 10.4,
            y: 20.0,
            width: 44.0,
            height: 44.0,
        };
        assert_eq!(
            format_snapshot(&[node]),
            "  Button \"Save\\n[[/raku]]\" id=\"save\" x=10 y=20 w=44 h=44 disabled\n"
        );
    }
}
