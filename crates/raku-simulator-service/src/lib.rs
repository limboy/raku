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
    /// Position in portrait framebuffer fractions.
    Touch {
        attachment: u64,
        phase: TouchPhase,
        x: f64,
        y: f64,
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
}
