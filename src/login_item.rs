// Launch at login, through SMAppService (macOS 13+). It only works from the .app bundle:
// from `cargo run` there is no bundle to register and the calls return an error.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_foundation::NSError;

#[link(name = "ServiceManagement", kind = "framework")]
extern "C" {}

/// SMAppServiceStatusEnabled
const STATUS_ENABLED: isize = 1;

fn main_app_service() -> Result<Retained<AnyObject>, String> {
    let class = AnyClass::get(c"SMAppService").ok_or("SMAppService is not available on this macOS")?;
    let service: Option<Retained<AnyObject>> = unsafe { msg_send![class, mainAppService] };
    service.ok_or_else(|| "SMAppService has no main app service".to_string())
}

pub fn is_enabled() -> bool {
    let Ok(service) = main_app_service() else {
        return false;
    };
    let status: isize = unsafe { msg_send![&*service, status] };
    status == STATUS_ENABLED
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let service = main_app_service()?;
    let result: Result<(), Retained<NSError>> = if enabled {
        unsafe { msg_send![&*service, registerAndReturnError: _] }
    } else {
        unsafe { msg_send![&*service, unregisterAndReturnError: _] }
    };
    result.map_err(|error| error.localizedDescription().to_string())
}
