//! Loads CoreSimulator and SimulatorKit from the selected Xcode and checks
//! everything the service calls before anything is called.

use std::ffi::{CString, c_void};
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::NSString;
use parking_lot::Mutex;
use raku_simulator_service::ErrorCode;

pub type IndigoMessage = *mut c_void;
type MouseMessage = unsafe extern "C" fn(
    *const CGPoint,
    *const CGPoint,
    target: u32,
    event_type: usize,
    size: CGSize,
    edge: usize,
) -> IndigoMessage;
type ButtonMessage =
    unsafe extern "C" fn(source: u32, direction: u32, target: u32) -> IndigoMessage;
type HidArbitraryMessage =
    unsafe extern "C" fn(target: u32, usage_page: u32, usage: u32, direction: u32) -> IndigoMessage;
type KeyMessage = unsafe extern "C" fn(usage: u32, direction: u32) -> IndigoMessage;
type KeyboardTypeFn = unsafe extern "C" fn() -> u32;

#[derive(Debug)]
pub struct ServiceError {
    pub code: ErrorCode,
    pub message: String,
}

impl ServiceError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Sends an Objective-C message without looking up the method's encoding.
/// CoreSimulator hands out forwarding proxies that do not implement their
/// methods directly, so checked sends would reject them.
macro_rules! send {
    ($ret:ty, $object:expr, $selector:literal $(, $ty:ty = $value:expr)* $(,)?) => {{
        let implementation: unsafe extern "C-unwind" fn(
            *mut objc2::runtime::AnyObject,
            objc2::runtime::Sel
            $(, $ty)*
        ) -> $ret = std::mem::transmute(objc2::ffi::objc_msgSend as *const ());
        implementation($object, objc2::runtime::Sel::register($selector) $(, $value)*)
    }};
}
pub(crate) use send;

/// Turns an Objective-C exception from the frameworks into an error, so one
/// failed call does not end the service.
pub fn catching<T>(
    code: ErrorCode,
    work: impl FnOnce() -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    match objc2::exception::catch(std::panic::AssertUnwindSafe(work)) {
        Ok(result) => result,
        Err(exception) => Err(ServiceError::new(
            code,
            exception.map_or_else(
                || "The simulator framework failed".to_owned(),
                |exception| exception.to_string(),
            ),
        )),
    }
}

/// Retains an autoreleased result.
pub unsafe fn retain(object: *mut AnyObject) -> Option<Retained<AnyObject>> {
    unsafe { Retained::retain(object) }
}

pub fn responds(object: &AnyObject, selector: &'static std::ffi::CStr) -> bool {
    unsafe {
        send!(
            bool,
            std::ptr::from_ref(object).cast_mut(),
            c"respondsToSelector:",
            Sel = Sel::register(selector)
        )
    }
}

#[derive(Clone, Copy)]
pub struct Frameworks {
    pub mouse_message: MouseMessage,
    pub button_message: ButtonMessage,
    pub hid_arbitrary_message: Option<HidArbitraryMessage>,
    pub key_message: KeyMessage,
    pub keyboard_type: Option<KeyboardTypeFn>,
    pub hid_client: &'static AnyClass,
    service_context: &'static AnyClass,
}

const CORE_SIMULATOR: &str =
    "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/CoreSimulator";

static LOADED: Mutex<Option<(PathBuf, Frameworks)>> = Mutex::new(None);

impl Frameworks {
    pub fn load(developer_dir: &str) -> Result<Self, ServiceError> {
        let developer_dir = PathBuf::from(developer_dir);
        let mut loaded = LOADED.lock();
        if let Some((directory, frameworks)) = loaded.as_ref() {
            // Loaded frameworks cannot be swapped inside one process.
            return if *directory == developer_dir {
                Ok(*frameworks)
            } else {
                Err(ServiceError::new(
                    ErrorCode::XcodeChanged,
                    "The selected Xcode changed",
                ))
            };
        }
        let frameworks = unsafe { Self::load_uncached(&developer_dir)? };
        *loaded = Some((developer_dir, frameworks));
        Ok(frameworks)
    }

    unsafe fn load_uncached(developer_dir: &Path) -> Result<Self, ServiceError> {
        unsafe {
            open_library(Path::new(CORE_SIMULATOR))?;
            let kit = simulator_kit_candidates(developer_dir)
                .into_iter()
                .find(|path| path.exists())
                .ok_or_else(|| missing("SimulatorKit.framework"))?;
            let kit = open_library(&kit)?;

            let frameworks = Self {
                mouse_message: std::mem::transmute::<*mut c_void, MouseMessage>(symbol(
                    kit,
                    "IndigoHIDMessageForMouseNSEvent",
                )?),
                button_message: std::mem::transmute::<*mut c_void, ButtonMessage>(symbol(
                    kit,
                    "IndigoHIDMessageForButton",
                )?),
                hid_arbitrary_message: symbol(kit, "IndigoHIDMessageForHIDArbitrary")
                    .ok()
                    .map(|ptr| std::mem::transmute::<*mut c_void, HidArbitraryMessage>(ptr)),
                key_message: std::mem::transmute::<*mut c_void, KeyMessage>(symbol(
                    kit,
                    "IndigoHIDMessageForKeyboardArbitrary",
                )?),
                keyboard_type: symbol(kit, "IndigoHIDGetKeyboardType")
                    .ok()
                    .map(|ptr| std::mem::transmute::<*mut c_void, KeyboardTypeFn>(ptr)),
                hid_client: class(c"SimulatorKit.SimDeviceLegacyHIDClient")?,
                service_context: class(c"SimServiceContext")?,
            };
            for selector in [
                c"initWithDevice:error:",
                c"sendWithMessage:freeWhenDone:completionQueue:completion:",
            ] {
                require_method(frameworks.hid_client, selector)?;
            }
            let device = class(c"SimDevice")?;
            for selector in [
                c"UDID",
                c"state",
                c"io",
                c"deviceType",
                c"registerNotificationHandlerOnQueue:handler:",
                c"unregisterNotificationHandler:error:",
            ] {
                require_method(device, selector)?;
            }
            if frameworks
                .service_context
                .class_method(Sel::register(c"sharedServiceContextForDeveloperDir:error:"))
                .is_none()
            {
                return Err(missing("sharedServiceContextForDeveloperDir:error:"));
            }
            Ok(frameworks)
        }
    }

    pub fn device(
        &self,
        developer_dir: &str,
        udid: &str,
    ) -> Result<Retained<AnyObject>, ServiceError> {
        unsafe {
            let directory = NSString::from_str(developer_dir);
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let context = send!(
                *mut AnyObject,
                std::ptr::from_ref(self.service_context).cast_mut().cast(),
                c"sharedServiceContextForDeveloperDir:error:",
                *const NSString = &*directory,
                *mut *mut AnyObject = &mut error,
            );
            let set = send!(
                *mut AnyObject,
                context,
                c"defaultDeviceSetWithError:",
                *mut *mut AnyObject = &mut error,
            );
            if set.is_null() {
                return Err(ServiceError::new(
                    ErrorCode::DeviceNotFound,
                    describe(error, "CoreSimulator has no device set"),
                ));
            }
            let devices = send!(*mut AnyObject, set, c"devices");
            for device in array(devices) {
                let id = send!(*mut AnyObject, pointer(&device), c"UDID");
                let id = send!(*mut AnyObject, id, c"UUIDString");
                if string(id).is_some_and(|id| id.eq_ignore_ascii_case(udid)) {
                    return Ok(device);
                }
            }
            Err(ServiceError::new(
                ErrorCode::DeviceNotFound,
                "The simulator no longer exists",
            ))
        }
    }
}

/// Xcode has moved SimulatorKit between releases.
fn simulator_kit_candidates(developer_dir: &Path) -> Vec<PathBuf> {
    let framework = "SimulatorKit.framework/SimulatorKit";
    let mut candidates = Vec::new();
    if let Some(contents) = developer_dir.parent() {
        candidates.push(contents.join("SharedFrameworks").join(framework));
    }
    candidates.push(
        developer_dir
            .join("Library/PrivateFrameworks")
            .join(framework),
    );
    candidates
}

pub fn pointer(object: &Retained<AnyObject>) -> *mut AnyObject {
    Retained::as_ptr(object).cast_mut()
}

/// Copies an `NSArray` into retained elements.
pub unsafe fn array(array: *mut AnyObject) -> Vec<Retained<AnyObject>> {
    if array.is_null() {
        return Vec::new();
    }
    unsafe {
        let count = send!(usize, array, c"count");
        (0..count)
            .filter_map(|index| {
                retain(send!(
                    *mut AnyObject,
                    array,
                    c"objectAtIndex:",
                    usize = index
                ))
            })
            .collect()
    }
}

/// Reads an object as text, using `description` for anything but a string.
pub unsafe fn string(object: *mut AnyObject) -> Option<String> {
    if object.is_null() {
        return None;
    }
    unsafe {
        let text = send!(*mut AnyObject, object, c"description");
        text.cast::<NSString>().as_ref().map(ToString::to_string)
    }
}

pub unsafe fn describe(error: *mut AnyObject, fallback: &str) -> String {
    if error.is_null() {
        return fallback.to_owned();
    }
    unsafe {
        let text = send!(*mut AnyObject, error, c"localizedDescription");
        string(text).unwrap_or_else(|| fallback.to_owned())
    }
}

fn missing(name: &str) -> ServiceError {
    ServiceError::new(ErrorCode::UnsupportedXcode, format!("Missing {name}"))
}

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass, ServiceError> {
    AnyClass::get(name).ok_or_else(|| missing(&name.to_string_lossy()))
}

fn require_method(class: &AnyClass, selector: &'static std::ffi::CStr) -> Result<(), ServiceError> {
    class
        .instance_method(Sel::register(selector))
        .map(|_| ())
        .ok_or_else(|| missing(&selector.to_string_lossy()))
}

pub unsafe fn open_library(path: &Path) -> Result<*mut c_void, ServiceError> {
    let name = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| missing(&path.to_string_lossy()))?;
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
    if handle.is_null() {
        let reason = unsafe { libc::dlerror() };
        let reason = if reason.is_null() {
            path.to_string_lossy().into_owned()
        } else {
            unsafe { std::ffi::CStr::from_ptr(reason) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(ServiceError::new(ErrorCode::UnsupportedXcode, reason));
    }
    Ok(handle)
}

unsafe fn symbol(library: *mut c_void, name: &str) -> Result<*mut c_void, ServiceError> {
    let symbol = CString::new(name).map_err(|_| missing(name))?;
    let address = unsafe { libc::dlsym(library, symbol.as_ptr()) };
    if address.is_null() {
        Err(missing(name))
    } else {
        Ok(address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulator_kit_is_searched_beside_and_inside_the_developer_directory() {
        let candidates =
            simulator_kit_candidates(Path::new("/Applications/Xcode.app/Contents/Developer"));
        assert_eq!(
            candidates[0],
            Path::new(
                "/Applications/Xcode.app/Contents/SharedFrameworks/SimulatorKit.framework/SimulatorKit"
            )
        );
        assert_eq!(candidates.len(), 2);
    }
}
