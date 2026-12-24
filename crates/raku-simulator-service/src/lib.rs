//! Messages and XPC transport shared by Raku and its simulator service.
//!
//! The service loads Apple's private simulator frameworks so that a crash in
//! them cannot take Raku down. This library links none of them.

pub mod xpc;

use serde::{Deserialize, Serialize};

/// Appended to the containing app's bundle identifier to name the service.
pub const SERVICE_SUFFIX: &str = ".simulator";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HardwareButton {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Action,
}

/// Which way up the frontmost app draws. The framebuffer itself always stays
/// in the device's natural portrait orientation.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    #[default]
    Portrait,
    UpsideDown,
    LandscapeLeft,
    LandscapeRight,
}

impl Orientation {
    /// Decodes `SimScreenProperties.uiOrientation`. Screens that report no
    /// orientation draw unrotated.
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            2 => Self::UpsideDown,
            3 => Self::LandscapeLeft,
            4 => Self::LandscapeRight,
            _ => Self::Portrait,
        }
    }

    /// Converts this UI orientation (`SimScreenProperties.uiOrientation` /
    /// `UIInterfaceOrientation`) to the corresponding `UIDeviceOrientation`
    /// expected by `PurpleWorkspacePort`.
    ///
    /// UIKit defines `UIDeviceOrientationLandscapeLeft` (3, top on left) as
    /// `UIInterfaceOrientationLandscapeRight` (4) and vice versa.
    pub const fn to_device_orientation_raw(self) -> u32 {
        match self {
            Self::Portrait => 1,
            Self::UpsideDown => 2,
            Self::LandscapeLeft => 4,
            Self::LandscapeRight => 3,
        }
    }

    /// Rotates 90° counterclockwise (top moves UP -> LEFT -> DOWN -> RIGHT).
    pub const fn rotated_left(self) -> Self {
        match self {
            Self::Portrait => Self::LandscapeRight,
            Self::LandscapeRight => Self::UpsideDown,
            Self::UpsideDown => Self::LandscapeLeft,
            Self::LandscapeLeft => Self::Portrait,
        }
    }

    /// Rotates 90° clockwise (top moves UP -> RIGHT -> DOWN -> LEFT).
    pub const fn rotated_right(self) -> Self {
        match self {
            Self::Portrait => Self::LandscapeLeft,
            Self::LandscapeLeft => Self::UpsideDown,
            Self::UpsideDown => Self::LandscapeRight,
            Self::LandscapeRight => Self::Portrait,
        }
    }

    pub const fn is_landscape(self) -> bool {
        matches!(self, Self::LandscapeLeft | Self::LandscapeRight)
    }

    /// Maps a position on the upright picture to the portrait framebuffer.
    /// Both are fractions of their own width and height.
    pub fn to_framebuffer(self, u: f64, v: f64) -> (f64, f64) {
        match self {
            Self::Portrait => (u, v),
            Self::UpsideDown => (1.0 - u, 1.0 - v),
            Self::LandscapeLeft => (v, 1.0 - u),
            Self::LandscapeRight => (1.0 - v, u),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Loads the frameworks and checks every symbol the service relies on.
    Probe {
        developer_dir: String,
    },
    Attach {
        attachment: u64,
        udid: String,
        developer_dir: String,
    },
    Detach {
        attachment: u64,
    },
    /// Turns frame delivery on or off without giving up the attachment.
    Stream {
        attachment: u64,
        enabled: bool,
    },
    /// Position in portrait framebuffer fractions. `second` adds a second
    /// finger for pinch or two-finger drag gestures.
    Touch {
        attachment: u64,
        phase: TouchPhase,
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        second: Option<(f64, f64)>,
    },
    /// USB HID keyboard usage code.
    Key {
        attachment: u64,
        usage: u32,
        down: bool,
    },
    Button {
        attachment: u64,
        button: HardwareButton,
        down: bool,
    },
    /// Arbitrary HID usage button (e.g. from DeviceKit chrome.json inputs).
    HidButton {
        attachment: u64,
        usage_page: u32,
        usage: u32,
        down: bool,
    },
    Rotate {
        attachment: u64,
        orientation: Orientation,
    },
    Shake {
        attachment: u64,
    },
    SetHardwareKeyboard {
        attachment: u64,
        enabled: bool,
    },
    SetSlowAnimations {
        attachment: u64,
        enabled: bool,
    },
    SetAudioMuted {
        attachment: u64,
        muted: bool,
    },
    Snapshot {
        attachment: u64,
        request: u64,
        max_nodes: usize,
    },
}

/// One element of the frontmost app's accessibility tree. Frames are in
/// points on the upright screen.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SnapshotNode {
    pub depth: usize,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    pub enabled: bool,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// A framework, class, selector, or function is missing.
    UnsupportedXcode,
    DeviceNotFound,
    DeviceNotBooted,
    /// The service already loaded another Xcode. It exits after sending this,
    /// so the next connection starts clean.
    XcodeChanged,
    NoScreen,
    Input,
    Snapshot,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Ready,
    /// Carries the IOSurface. Sent on attach and whenever it is replaced.
    Surface {
        attachment: u64,
        width: usize,
        height: usize,
        /// Pixels per point.
        scale: f64,
    },
    Orientation {
        attachment: u64,
        orientation: Orientation,
    },
    /// Device metadata and toggleable runtime flags, sent on attach and after
    /// state changes.
    DeviceInfo {
        attachment: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chrome_identifier: Option<String>,
        #[serde(default)]
        slow_animations: bool,
        #[serde(default)]
        audio_muted: bool,
    },
    /// The current surface has new pixels.
    Damaged {
        attachment: u64,
    },
    DeviceGone {
        attachment: u64,
    },
    Snapshot {
        attachment: u64,
        request: u64,
        nodes: Vec<SnapshotNode>,
        truncated: bool,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<u64>,
        code: ErrorCode,
        message: String,
    },
}

impl Event {
    pub fn attachment(&self) -> Option<u64> {
        match self {
            Self::Ready => None,
            Self::Surface { attachment, .. }
            | Self::Orientation { attachment, .. }
            | Self::DeviceInfo { attachment, .. }
            | Self::Damaged { attachment }
            | Self::DeviceGone { attachment }
            | Self::Snapshot { attachment, .. } => Some(*attachment),
            Self::Error { attachment, .. } => *attachment,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        let request = Request::Touch {
            attachment: 7,
            phase: TouchPhase::Down,
            x: 0.25,
            y: 0.5,
            second: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

        let event = Event::Error {
            attachment: Some(7),
            request: None,
            code: ErrorCode::UnsupportedXcode,
            message: "missing".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        assert_eq!(event.attachment(), Some(7));
    }

    #[test]
    fn orientation_maps_picture_corners_to_the_framebuffer() {
        // The upright picture's top-left corner in each orientation.
        assert_eq!(Orientation::Portrait.to_framebuffer(0.0, 0.0), (0.0, 0.0));
        assert_eq!(Orientation::UpsideDown.to_framebuffer(0.0, 0.0), (1.0, 1.0));
        assert_eq!(
            Orientation::LandscapeLeft.to_framebuffer(0.0, 0.0),
            (0.0, 1.0)
        );
        assert_eq!(
            Orientation::LandscapeRight.to_framebuffer(0.0, 0.0),
            (1.0, 0.0)
        );
        assert_eq!(Orientation::from_raw(0), Orientation::Portrait);
        assert!(Orientation::from_raw(3).is_landscape());
    }

    #[test]
    fn rotation_helpers_and_device_orientation_match_uikit() {
        // Rotating left (CCW) moves the portrait top (0.5, 0.0) to the left edge (0.0, 0.5).
        let ccw = Orientation::Portrait.rotated_left();
        assert_eq!(ccw.to_framebuffer(0.0, 0.5), (0.5, 0.0));
        assert_eq!(ccw.to_device_orientation_raw(), 3); // UIDeviceOrientationLandscapeLeft

        // Rotating right (CW) moves the portrait top (0.5, 0.0) to the right edge (1.0, 0.5).
        let cw = Orientation::Portrait.rotated_right();
        assert_eq!(cw.to_framebuffer(1.0, 0.5), (0.5, 0.0));
        assert_eq!(cw.to_device_orientation_raw(), 4); // UIDeviceOrientationLandscapeRight

        // Four rotations in either direction return to Portrait.
        let mut o = Orientation::Portrait;
        for _ in 0..4 {
            o = o.rotated_right();
        }
        assert_eq!(o, Orientation::Portrait);
        for _ in 0..4 {
            o = o.rotated_left();
        }
        assert_eq!(o, Orientation::Portrait);
    }
}
