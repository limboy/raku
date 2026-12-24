//! Reads the frontmost app's accessibility tree through macOS's
//! accessibility translation, the way Accessibility Inspector does.

use std::collections::HashMap;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::{Arc, LazyLock, OnceLock, mpsc};
use std::time::Duration;

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, define_class, msg_send};
use objc2_core_foundation::CGRect;
use objc2_foundation::NSString;
use parking_lot::Mutex;
use raku_simulator_service::{ErrorCode, SnapshotNode};

use crate::frameworks::{
    ServiceError, array, open_library, pointer, responds, retain, send, string,
};
use crate::session::Shared;

const TRANSLATION: &str = "/System/Library/PrivateFrameworks/AccessibilityPlatformTranslation.framework/AccessibilityPlatformTranslation";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DEPTH: usize = 60;

type Bridge = RcBlock<dyn Fn(*mut AnyObject) -> *mut AnyObject>;

struct SharedBridge {
    device: Arc<Shared>,
    bridge: Bridge,
}
unsafe impl Send for SharedBridge {}

/// One bridge per device, kept for the life of the service because the
/// translator holds on to the token that names it and may still ask for it
/// after a snapshot has finished.
static BRIDGES: LazyLock<Mutex<HashMap<String, SharedBridge>>> = LazyLock::new(Mutex::default);

define_class!(
    #[unsafe(super(NSObject))]
    struct BridgeDelegate;

    unsafe impl NSObjectProtocol for BridgeDelegate {}

    impl BridgeDelegate {
        #[unsafe(method(accessibilityTranslationDelegateBridgeCallbackWithToken:))]
        fn bridge_callback(&self, token: &NSString) -> *mut Block<dyn Fn(*mut AnyObject) -> *mut AnyObject> {
            BRIDGES
                .lock()
                .get(&token.to_string())
                .map_or(null_mut(), |shared| {
                    // The caller gets its own reference, as Objective-C
                    // expects, because the entry can be replaced meanwhile.
                    let block = RcBlock::into_raw(shared.bridge.clone());
                    unsafe { objc2::ffi::objc_autorelease(block.cast()) }.cast()
                })
        }

        #[unsafe(method(accessibilityTranslationConvertPlatformFrameToSystem:withToken:))]
        fn convert_frame(&self, frame: CGRect, _token: &NSString) -> CGRect {
            frame
        }

        #[unsafe(method(accessibilityTranslationRootParentWithToken:))]
        fn root_parent(&self, _token: &NSString) -> *mut AnyObject {
            null_mut()
        }
    }
);

struct Translator(Shared, #[allow(dead_code)] Shared);

fn translator() -> Result<&'static Translator, ServiceError> {
    static TRANSLATOR: OnceLock<Option<Translator>> = OnceLock::new();
    TRANSLATOR
        .get_or_init(|| unsafe {
            open_library(Path::new(TRANSLATION)).ok()?;
            let class = AnyClass::get(c"AXPTranslator")?;
            let shared = retain(send!(
                *mut AnyObject,
                std::ptr::from_ref(class).cast_mut().cast(),
                c"sharedInstance"
            ))?;
            for selector in [
                c"setBridgeTokenDelegate:",
                c"frontmostApplicationWithDisplayId:bridgeDelegateToken:",
                c"macPlatformElementFromTranslation:",
            ] {
                if !responds(&shared, selector) {
                    return None;
                }
            }
            let delegate: Retained<BridgeDelegate> = msg_send![BridgeDelegate::alloc(), init];
            let delegate: Retained<AnyObject> = Retained::cast_unchecked(delegate);
            send!(
                (),
                pointer(&shared),
                c"setBridgeTokenDelegate:",
                *mut AnyObject = pointer(&delegate)
            );
            Some(Translator(Shared(shared), Shared(delegate)))
        })
        .as_ref()
        .ok_or_else(|| {
            ServiceError::new(
                ErrorCode::Snapshot,
                "This macOS version cannot read simulator elements",
            )
        })
}

pub fn capture(
    device: Shared,
    udid: &str,
    max_nodes: usize,
) -> Result<(Vec<SnapshotNode>, bool), ServiceError> {
    // The translator is a process-wide singleton.
    static CAPTURE: Mutex<()> = Mutex::new(());
    let _capture = CAPTURE.lock();
    if !responds(
        &device.0,
        c"sendAccessibilityRequestAsync:completionQueue:completionHandler:",
    ) {
        return Err(ServiceError::new(
            ErrorCode::Snapshot,
            "This Xcode version cannot read simulator elements",
        ));
    }
    let translator = translator()?;
    {
        let mut bridges = BRIDGES.lock();
        let current = bridges
            .get(udid)
            .is_some_and(|shared| pointer(&shared.device.0) == pointer(&device.0));
        if !current {
            let device = Arc::new(device);
            let bridge = bridge(device.clone());
            bridges.insert(udid.to_owned(), SharedBridge { device, bridge });
        }
    }

    objc2::rc::autoreleasepool(|_| unsafe {
        let token = NSString::from_str(udid);
        let application = send!(
            *mut AnyObject,
            pointer(&translator.0.0),
            c"frontmostApplicationWithDisplayId:bridgeDelegateToken:",
            u32 = 0,
            *const NSString = &*token,
        );
        if application.is_null() {
            return Err(ServiceError::new(
                ErrorCode::Snapshot,
                "The simulator reported no frontmost app",
            ));
        }
        send!(
            (),
            application,
            c"setBridgeDelegateToken:",
            *const NSString = &*token
        );
        let root = send!(
            *mut AnyObject,
            pointer(&translator.0.0),
            c"macPlatformElementFromTranslation:",
            *mut AnyObject = application,
        );
        let Some(root) = retain(root) else {
            return Err(ServiceError::new(
                ErrorCode::Snapshot,
                "The frontmost app has no readable elements",
            ));
        };
        let mut nodes = Vec::new();
        let mut truncated = false;
        // Depth first, in reading order.
        let mut pending = vec![(root, 0_usize)];
        while let Some((element, depth)) = pending.pop() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            // Each element creates several temporary objects.
            objc2::rc::autoreleasepool(|_| {
                let object = pointer(&element);
                let translation = send!(*mut AnyObject, object, c"translation");
                if !translation.is_null() {
                    send!(
                        (),
                        translation,
                        c"setBridgeDelegateToken:",
                        *const NSString = &*token
                    );
                }
                nodes.push(read_element(&element, depth));
                if depth < MAX_DEPTH {
                    let children = array(send!(*mut AnyObject, object, c"accessibilityChildren"));
                    pending.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
                } else {
                    truncated = true;
                }
            });
        }
        Ok((nodes, truncated))
    })
}

unsafe fn read_element(element: &Retained<AnyObject>, depth: usize) -> SnapshotNode {
    let object = pointer(element);
    let text = |selector: &'static std::ffi::CStr| unsafe {
        let implementation: unsafe extern "C-unwind" fn(
            *mut AnyObject,
            objc2::runtime::Sel,
        ) -> *mut AnyObject = std::mem::transmute(objc2::ffi::objc_msgSend as *const ());
        string(implementation(
            object,
            objc2::runtime::Sel::register(selector),
        ))
        .filter(|text| !text.is_empty())
    };
    let frame: CGRect = unsafe { msg_send![&**element, accessibilityFrame] };
    SnapshotNode {
        depth,
        role: text(c"accessibilityRole").unwrap_or_default(),
        label: text(c"accessibilityLabel"),
        value: text(c"accessibilityValue"),
        identifier: text(c"accessibilityIdentifier"),
        enabled: unsafe { send!(bool, object, c"isAccessibilityEnabled") },
        x: frame.origin.x,
        y: frame.origin.y,
        width: frame.size.width,
        height: frame.size.height,
    }
}

/// Forwards one translation request to the device and waits for its answer.
fn bridge(device: Arc<Shared>) -> Bridge {
    RcBlock::new(move |request: *mut AnyObject| -> *mut AnyObject {
        let (sender, receiver) = mpsc::channel::<Option<Shared>>();
        let handler = RcBlock::new(move |response: *mut AnyObject| {
            let _ = sender.send(unsafe { retain(response) }.map(Shared));
        });
        unsafe {
            send!(
                (),
                pointer(&device.0),
                c"sendAccessibilityRequestAsync:completionQueue:completionHandler:",
                *mut AnyObject = request,
                *mut AnyObject = dispatch_get_global_queue(0, 0),
                &Block<dyn Fn(*mut AnyObject)> = &handler,
            );
        }
        match receiver.recv_timeout(REQUEST_TIMEOUT) {
            Ok(Some(response)) => Retained::autorelease_ptr(response.0),
            _ => null_mut(),
        }
    })
}

unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut AnyObject;
}
