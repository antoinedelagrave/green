//! The pieces of the private `Sharing.framework` C API we use: an `SFBrowser`, opened to wake
//! sharingd's AirDrop discovery, and an `SFOperation`, which sends to one receiver. All the
//! work happens in sharingd, so no UI is shown.
//!
//! The framework lives only in the dyld shared cache, so it is loaded with `dlopen`, and a
//! missing symbol is an error, not a crash. The browser and the operation symbols are looked
//! up separately: if a macOS update drops one, the other keeps working. Adapted from
//! zemse/macos-airdrop (MIT, LICENSES/macos-airdrop-MIT.txt).

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use core_foundation::array::CFArray;
use core_foundation::base::{CFAllocatorRef, CFIndex, CFTypeRef, TCFType};
use core_foundation::dictionary::CFDictionaryRef;
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::url::CFURL;

type SFBrowserRef = *mut c_void;
type SFNodeRef = *mut c_void;
pub type SFOperationRef = *mut c_void;

#[repr(C)]
struct ClientContext {
    version: CFIndex,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

/// A context with nothing in it, alive for the rest of the process: the framework may call
/// back until the process ends.
fn empty_context() -> &'static mut ClientContext {
    Box::leak(Box::new(ClientContext {
        version: 0,
        info: std::ptr::null_mut(),
        retain: std::ptr::null(),
        release: std::ptr::null(),
        copy_description: std::ptr::null(),
    }))
}

type BrowserCallback = extern "C" fn(SFBrowserRef, SFNodeRef, CFStringRef, u32, i32, *mut c_void);
pub type OperationCallback = extern "C" fn(SFOperationRef, CFIndex, CFDictionaryRef, *mut c_void);

/// `SFOperationEvent` values.
pub mod event {
    pub const CANCELED: isize = 4;
    pub const FINISHED: isize = 9;
    pub const ERROR: isize = 10;

    pub fn name(e: isize) -> &'static str {
        match e {
            1 => "new_operation",
            2 => "ask_user",
            3 => "waiting_for_answer",
            CANCELED => "canceled",
            5 => "started",
            6 => "preprocess",
            7 => "progress",
            8 => "postprocess",
            FINISHED => "finished",
            ERROR => "error",
            11 => "connecting",
            12 => "information",
            13 => "conflict",
            14 => "blocked",
            _ => "unknown",
        }
    }
}

struct Browser {
    create: unsafe extern "C" fn(CFAllocatorRef, CFStringRef) -> SFBrowserRef,
    set_client: unsafe extern "C" fn(SFBrowserRef, BrowserCallback, *mut ClientContext),
    set_dispatch_queue: unsafe extern "C" fn(SFBrowserRef, *const c_void),
    open_node: unsafe extern "C" fn(SFBrowserRef, SFNodeRef, CFStringRef, u64),
    kind_airdrop: CFStringRef,
}

struct Operation {
    create: unsafe extern "C" fn(
        CFAllocatorRef,
        CFStringRef,
        *const c_void,
        *const c_void,
    ) -> SFOperationRef,
    set_client: unsafe extern "C" fn(SFOperationRef, OperationCallback, *mut ClientContext),
    set_dispatch_queue: unsafe extern "C" fn(SFOperationRef, *const c_void),
    set_property: unsafe extern "C" fn(SFOperationRef, CFStringRef, CFTypeRef),
    resume: unsafe extern "C" fn(SFOperationRef),
    cancel: unsafe extern "C" fn(SFOperationRef),
    node_create: unsafe extern "C" fn(CFAllocatorRef, CFStringRef, CFStringRef) -> SFNodeRef,
    node_set_real_name: unsafe extern "C" fn(SFNodeRef, CFStringRef),
    node_set_display_name: unsafe extern "C" fn(SFNodeRef, CFStringRef),
    node_set_kinds: unsafe extern "C" fn(SFNodeRef, CFTypeRef),
    node_set_domain: unsafe extern "C" fn(SFNodeRef, CFStringRef),
    node_set_service_name: unsafe extern "C" fn(SFNodeRef, CFStringRef),
    node_add_bonjour_protocol: unsafe extern "C" fn(SFNodeRef, CFStringRef),
    node_kind_airdrop: CFStringRef,
    kind_sender: CFStringRef,
    items_key: CFStringRef,
    node_key: CFStringRef,
}

// The CFStringRef constants are immutable framework globals.
unsafe impl Send for Browser {}
unsafe impl Sync for Browser {}
unsafe impl Send for Operation {}
unsafe impl Sync for Operation {}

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

/// A symbol of the framework, loaded once.
fn sym(name: &CStr) -> Result<*mut c_void, String> {
    struct Handle(*mut c_void);
    // dlopen handles are process-wide and immutable.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}
    static LIB: OnceLock<Result<Handle, String>> = OnceLock::new();
    let lib = LIB.get_or_init(|| {
        let h = unsafe { dlopen(SHARING_PATH.as_ptr(), RTLD_NOW) };
        if h.is_null() {
            let e = unsafe { dlerror() };
            let why = match e.is_null() {
                true => "unknown dlopen error".into(),
                false => unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned(),
            };
            return Err(format!("cannot load Sharing.framework: {why}"));
        }
        Ok(Handle(h))
    });
    let lib = lib.as_ref().map_err(Clone::clone)?;
    let p = unsafe { dlsym(lib.0, name.as_ptr()) };
    match p.is_null() {
        true => Err(format!(
            "Sharing.framework is missing symbol {}",
            name.to_string_lossy()
        )),
        false => Ok(p),
    }
}

/// Fills a struct of function pointers and string constants from the framework.
macro_rules! load {
    ($ty:ident { $($field:ident: $kind:ident $name:literal),* $(,)? }) => {{
        fn load() -> Result<$ty, String> {
            #[allow(clippy::missing_transmute_annotations)] // Each type comes from the field.
            Ok($ty { $($field: load!(@$kind $name)),* })
        }
        static CELL: OnceLock<Result<$ty, String>> = OnceLock::new();
        CELL.get_or_init(load).as_ref().map_err(Clone::clone)
    }};
    (@func $name:literal) => { unsafe { std::mem::transmute(sym($name)?) } };
    (@string $name:literal) => { unsafe { *(sym($name)? as *const CFStringRef) } };
}

fn browser() -> Result<&'static Browser, String> {
    load!(Browser {
        create: func c"SFBrowserCreate",
        set_client: func c"SFBrowserSetClient",
        set_dispatch_queue: func c"SFBrowserSetDispatchQueue",
        open_node: func c"SFBrowserOpenNode",
        kind_airdrop: string c"kSFBrowserKindAirDrop",
    })
}

fn operation() -> Result<&'static Operation, String> {
    load!(Operation {
        create: func c"SFOperationCreate",
        set_client: func c"SFOperationSetClient",
        set_dispatch_queue: func c"SFOperationSetDispatchQueue",
        set_property: func c"SFOperationSetProperty",
        resume: func c"SFOperationResume",
        cancel: func c"SFOperationCancel",
        node_create: func c"SFNodeCreate",
        node_set_real_name: func c"SFNodeSetRealName",
        node_set_display_name: func c"SFNodeSetDisplayName",
        node_set_kinds: func c"SFNodeSetKinds",
        node_set_domain: func c"SFNodeSetDomain",
        node_set_service_name: func c"SFNodeSetServiceName",
        node_add_bonjour_protocol: func c"SFNodeAddBonjourProtocol",
        node_kind_airdrop: string c"kSFNodeKindAirDrop",
        kind_sender: string c"kSFOperationKindSender",
        items_key: string c"kSFOperationItemsKey",
        node_key: string c"kSFOperationNodeKey",
    })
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
/// reachable, and sends stall in `connecting`, unless one is open. Finder's AirDrop window
/// keeps one open the same way, with the same cost: AWDL takes the Wi-Fi radio to other
/// channels part of the time, which shows as latency spikes on the Wi-Fi network while it
/// runs. Never closed: sharingd drops it when the process exits.
pub fn wake_airdrop() -> Result<(), String> {
    let b = browser()?;
    unsafe {
        let browser = (b.create)(std::ptr::null(), b.kind_airdrop);
        if browser.is_null() {
            return Err("Sharing.framework would not open an AirDrop browser".into());
        }
        (b.set_dispatch_queue)(browser, main_queue());
        (b.set_client)(browser, ignore_browser_event, empty_context());
        (b.open_node)(browser, std::ptr::null_mut(), std::ptr::null(), 0);
    }
    Ok(())
}

/// Starts sending `urls` (an array of `CFURL`) to the receiver whose Bonjour instance name is
/// `peer_id`. Events arrive on `callback`, on the main queue. The operation lives until the
/// process ends.
pub fn start_send(
    peer_id: &str,
    urls: &CFArray<CFURL>,
    callback: OperationCallback,
) -> Result<SFOperationRef, String> {
    let s = operation()?;
    let id = CFString::new(peer_id);
    let empty = CFString::new("");
    unsafe {
        let node = (s.node_create)(
            std::ptr::null(),
            empty.as_concrete_TypeRef(),
            empty.as_concrete_TypeRef(),
        );
        if node.is_null() {
            return Err("Sharing.framework would not describe the receiver".into());
        }
        // The node names the receiver the way Bonjour does: sharingd resolves it itself.
        (s.node_set_real_name)(node, id.as_concrete_TypeRef());
        (s.node_set_display_name)(node, id.as_concrete_TypeRef());
        (s.node_set_service_name)(node, id.as_concrete_TypeRef());
        (s.node_set_domain)(node, CFString::new("local.").as_concrete_TypeRef());
        (s.node_add_bonjour_protocol)(node, CFString::new("_airdrop._tcp.").as_concrete_TypeRef());
        let kinds = CFArray::from_CFTypes(&[CFString::wrap_under_get_rule(s.node_kind_airdrop)]);
        (s.node_set_kinds)(node, kinds.as_CFTypeRef());

        let op = (s.create)(
            std::ptr::null(),
            s.kind_sender,
            std::ptr::null(),
            std::ptr::null(),
        );
        if op.is_null() {
            return Err("Sharing.framework would not start a transfer".into());
        }
        (s.set_property)(op, s.items_key, urls.as_CFTypeRef());
        (s.set_property)(op, s.node_key, node as CFTypeRef);
        (s.set_dispatch_queue)(op, main_queue());
        (s.set_client)(op, callback, empty_context());
        (s.resume)(op);
        Ok(op)
    }
}

/// Cancels a send: sharingd withdraws the receiver's prompt, or stops the transfer.
pub fn cancel_send(op: SFOperationRef) {
    if let Ok(s) = operation() {
        unsafe { (s.cancel)(op) };
    }
}
