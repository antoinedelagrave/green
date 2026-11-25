//! The one piece of the private `Sharing.framework` C API discovery needs: an `SFBrowser`,
//! opened to wake sharingd's AirDrop discovery. Sending (`SFOperation`) is not here yet.
//!
//! The framework lives only in the dyld shared cache, so it is loaded with `dlopen`, and a
//! missing symbol is an error, not a crash. Adapted from zemse/macos-airdrop (MIT,
//! LICENSES/macos-airdrop-MIT.txt).

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use core_foundation::base::{CFAllocatorRef, CFIndex};
use core_foundation::string::CFStringRef;

type SFBrowserRef = *mut c_void;
type SFNodeRef = *mut c_void;

#[repr(C)]
struct ClientContext {
    version: CFIndex,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type BrowserCallback = extern "C" fn(SFBrowserRef, SFNodeRef, CFStringRef, u32, i32, *mut c_void);

struct Sharing {
    browser_create: unsafe extern "C" fn(CFAllocatorRef, CFStringRef) -> SFBrowserRef,
    browser_set_client: unsafe extern "C" fn(SFBrowserRef, BrowserCallback, *mut ClientContext),
    browser_set_dispatch_queue: unsafe extern "C" fn(SFBrowserRef, *const c_void),
    browser_open_node: unsafe extern "C" fn(SFBrowserRef, SFNodeRef, CFStringRef, u64),
    k_browser_kind_airdrop: CFStringRef,
}

// The CFStringRef constant is an immutable framework global.
unsafe impl Send for Sharing {}
unsafe impl Sync for Sharing {}

const SHARING_PATH: &CStr = c"/System/Library/PrivateFrameworks/Sharing.framework/Sharing";
const RTLD_NOW: c_int = 2;

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
    static _dispatch_main_q: u8;
}

/// `dispatch_get_main_queue()` is a macro over this symbol.
pub fn main_queue() -> *const c_void {
    (&raw const _dispatch_main_q).cast()
}

fn dl_error() -> String {
    let e = unsafe { dlerror() };
    if e.is_null() {
        "unknown dlopen error".into()
    } else {
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

impl Sharing {
    fn get() -> Result<&'static Sharing, String> {
        static LIB: OnceLock<Result<Sharing, String>> = OnceLock::new();
        LIB.get_or_init(|| unsafe { Self::load() })
            .as_ref()
            .map_err(Clone::clone)
    }

    #[allow(clippy::missing_transmute_annotations)] // Each target type comes from the field.
    unsafe fn load() -> Result<Sharing, String> {
        let handle = unsafe { dlopen(SHARING_PATH.as_ptr(), RTLD_NOW) };
        if handle.is_null() {
            return Err(format!("cannot load Sharing.framework: {}", dl_error()));
        }
        let sym = |name: &CStr| -> Result<*mut c_void, String> {
            let p = unsafe { dlsym(handle, name.as_ptr()) };
            if p.is_null() {
                Err(format!(
                    "Sharing.framework is missing symbol {}",
                    name.to_string_lossy()
                ))
            } else {
                Ok(p)
            }
        };
        Ok(Sharing {
            browser_create: unsafe { std::mem::transmute(sym(c"SFBrowserCreate")?) },
            browser_set_client: unsafe { std::mem::transmute(sym(c"SFBrowserSetClient")?) },
            browser_set_dispatch_queue: unsafe {
                std::mem::transmute(sym(c"SFBrowserSetDispatchQueue")?)
            },
            browser_open_node: unsafe { std::mem::transmute(sym(c"SFBrowserOpenNode")?) },
            k_browser_kind_airdrop: unsafe {
                *(sym(c"kSFBrowserKindAirDrop")? as *const CFStringRef)
            },
        })
    }
}

extern "C" fn ignore_browser_event(
    _b: SFBrowserRef,
    _n: SFNodeRef,
    _p: CFStringRef,
    _flags: u32,
    _err: i32,
    _info: *mut c_void,
) {
}

/// Opens an AirDrop `SFBrowser` for the life of the process.
///
/// Without Apple's private discovery entitlement it never reports any nodes, but opening it
/// makes sharingd start its Bonjour, Bluetooth and AWDL discovery: receivers on AWDL are not
/// reachable unless one is open. Finder's AirDrop window keeps one open the same way, with
/// the same cost: AWDL takes the Wi-Fi radio to other channels part of the time, which shows
/// as latency spikes on the Wi-Fi network while it runs. Never closed: sharingd drops it
/// when the process exits.
pub fn wake_airdrop() -> Result<(), String> {
    let s = Sharing::get()?;
    let ctx = Box::leak(Box::new(ClientContext {
        version: 0,
        info: std::ptr::null_mut(),
        retain: std::ptr::null(),
        release: std::ptr::null(),
        copy_description: std::ptr::null(),
    }));
    unsafe {
        let browser = (s.browser_create)(std::ptr::null(), s.k_browser_kind_airdrop);
        if browser.is_null() {
            return Err("Sharing.framework would not open an AirDrop browser".into());
        }
        (s.browser_set_dispatch_queue)(browser, main_queue());
        (s.browser_set_client)(browser, ignore_browser_event, ctx);
        (s.browser_open_node)(browser, std::ptr::null_mut(), std::ptr::null(), 0);
    }
    Ok(())
}
