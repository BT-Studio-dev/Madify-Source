//! Forwarding shims for the Windows 8+ kernel32 functions that the Rust standard library (and the static CRT)
//! import statically: CreateWaitableTimerExW, GetFileInformationByHandleEx, SetFileInformationByHandle,
//! GetSystemTimePreciseAsFileTime and GetCurrentPackageFamilyName.
//!
//! The loader resolves every regular import before main() runs, so each of those would stop the programs on
//! Windows 7 with an "entry point not found" error, before they could show the needs-Windows-10-or-11 message -
//! even though the unsupported-Windows branch leaves long before any of them is called. kernel32 cannot be
//! delay-loaded instead: MSVC refuses that, because the delay-load helper itself calls into kernel32.
//!
//! Each shim below therefore defines both the plain function symbol and its `__imp_` pointer, so the linker uses
//! it instead of the import library and no regular import is generated for that function. At run time the shim
//! resolves the real function from kernel32 with GetProcAddress and forwards the call; on an older Windows the
//! function is simply missing and the shim fails the call the way the real one would (followed by SetLastError).
//! The unsupported-Windows branch returns before any shim can be reached there.
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(h: *mut c_void, name: *const u8) -> *mut c_void;
    fn SetLastError(code: u32);
}

/// The real kernel32 function behind a shim, resolved once and cached (0 while unresolved, usize::MAX when this
/// Windows does not have it). Returns 0 when there is no such function.
fn real(cache: &AtomicUsize, name: &[u8]) -> usize {
    let p = cache.load(Ordering::Relaxed);
    if p != 0 {
        return if p == usize::MAX { 0 } else { p };
    }
    let resolved = unsafe {
        let h = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
        if h.is_null() {
            0
        } else {
            GetProcAddress(h, name.as_ptr()) as usize
        }
    };
    cache.store(if resolved == 0 { usize::MAX } else { resolved }, Ordering::Relaxed);
    resolved
}

fn not_supported() {
    unsafe { SetLastError(50) }; // ERROR_NOT_SUPPORTED
}

/// Keep the shims (and their __imp_ pointers) in the binary: nothing in Rust code calls them directly, the
/// standard library and CRT objects reach them through the __imp_ symbols. Called first thing in main().
pub fn touch() {
    std::hint::black_box(
        (IMP_CREATE_WAITABLE_TIMER_EX_W as usize)
            .wrapping_add(IMP_GET_FILE_INFORMATION_BY_HANDLE_EX as usize)
            .wrapping_add(IMP_SET_FILE_INFORMATION_BY_HANDLE as usize)
            .wrapping_add(IMP_GET_SYSTEM_TIME_PRECISE_AS_FILE_TIME as usize)
            .wrapping_add(IMP_GET_CURRENT_PACKAGE_FAMILY_NAME as usize),
    );
}

#[export_name = "CreateWaitableTimerExW"]
pub unsafe extern "system" fn create_waitable_timer_ex_w(attrs: *const c_void, name: *const u16, flags: u32, access: u32) -> *mut c_void {
    static REAL: AtomicUsize = AtomicUsize::new(0);
    type F = unsafe extern "system" fn(*const c_void, *const u16, u32, u32) -> *mut c_void;
    let p = real(&REAL, b"CreateWaitableTimerExW\0");
    if p == 0 {
        not_supported();
        return std::ptr::null_mut();
    }
    let f: F = std::mem::transmute(p);
    f(attrs, name, flags, access)
}

#[used]
#[export_name = "__imp_CreateWaitableTimerExW"]
pub static IMP_CREATE_WAITABLE_TIMER_EX_W: unsafe extern "system" fn(*const c_void, *const u16, u32, u32) -> *mut c_void = create_waitable_timer_ex_w;

#[export_name = "GetFileInformationByHandleEx"]
pub unsafe extern "system" fn get_file_information_by_handle_ex(h: *mut c_void, class: u32, info: *mut c_void, size: u32) -> i32 {
    static REAL: AtomicUsize = AtomicUsize::new(0);
    type F = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32;
    let p = real(&REAL, b"GetFileInformationByHandleEx\0");
    if p == 0 {
        not_supported();
        return 0;
    }
    let f: F = std::mem::transmute(p);
    f(h, class, info, size)
}

#[used]
#[export_name = "__imp_GetFileInformationByHandleEx"]
pub static IMP_GET_FILE_INFORMATION_BY_HANDLE_EX: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32 = get_file_information_by_handle_ex;

#[export_name = "SetFileInformationByHandle"]
pub unsafe extern "system" fn set_file_information_by_handle(h: *mut c_void, class: u32, info: *mut c_void, size: u32) -> i32 {
    static REAL: AtomicUsize = AtomicUsize::new(0);
    type F = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32;
    let p = real(&REAL, b"SetFileInformationByHandle\0");
    if p == 0 {
        not_supported();
        return 0;
    }
    let f: F = std::mem::transmute(p);
    f(h, class, info, size)
}

#[used]
#[export_name = "__imp_SetFileInformationByHandle"]
pub static IMP_SET_FILE_INFORMATION_BY_HANDLE: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32 = set_file_information_by_handle;

#[export_name = "GetSystemTimePreciseAsFileTime"]
pub unsafe extern "system" fn get_system_time_precise_as_file_time(out: *mut c_void) {
    static REAL: AtomicUsize = AtomicUsize::new(0);
    type F = unsafe extern "system" fn(*mut c_void);
    let p = real(&REAL, b"GetSystemTimePreciseAsFileTime\0");
    if p != 0 {
        let f: F = std::mem::transmute(p);
        f(out);
        return;
    }
    // The precise clock is Windows 8+; the plain one gives the same FILETIME a little less precisely.
    static FALLBACK: AtomicUsize = AtomicUsize::new(0);
    let p = real(&FALLBACK, b"GetSystemTimeAsFileTime\0");
    if p != 0 {
        let f: F = std::mem::transmute(p);
        f(out);
    } else if !out.is_null() {
        std::ptr::write_bytes(out as *mut u8, 0, 16);
    }
}

#[used]
#[export_name = "__imp_GetSystemTimePreciseAsFileTime"]
pub static IMP_GET_SYSTEM_TIME_PRECISE_AS_FILE_TIME: unsafe extern "system" fn(*mut c_void) = get_system_time_precise_as_file_time;

#[export_name = "GetCurrentPackageFamilyName"]
pub unsafe extern "system" fn get_current_package_family_name(len: *mut u32, name: *mut u16) -> i32 {
    static REAL: AtomicUsize = AtomicUsize::new(0);
    type F = unsafe extern "system" fn(*mut u32, *mut u16) -> i32;
    let p = real(&REAL, b"GetCurrentPackageFamilyName\0");
    if p == 0 {
        return 15700; // ERROR_APPMODEL_NO_PACKAGE: not an app package (the caller treats any error as none)
    }
    let f: F = std::mem::transmute(p);
    f(len, name)
}

#[used]
#[export_name = "__imp_GetCurrentPackageFamilyName"]
pub static IMP_GET_CURRENT_PACKAGE_FAMILY_NAME: unsafe extern "system" fn(*mut u32, *mut u16) -> i32 = get_current_package_family_name;
