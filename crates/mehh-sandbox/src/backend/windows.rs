#![cfg(windows)]

use std::collections::BTreeMap;
use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle as StdOwnedHandle};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::policy::{SandboxPolicy, SandboxStatus};
use crate::prepare::{is_secret_env_key, PreparedSandbox, SandboxError, SandboxPlan};

type Bool = i32;
type Dword = u32;
type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
const INFINITE: Dword = 0xFFFF_FFFF;
const WAIT_OBJECT_0: Dword = 0;
const WAIT_TIMEOUT: Dword = 0x0000_0102;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

const TOKEN_DUPLICATE: Dword = 0x0002;
const TOKEN_QUERY: Dword = 0x0008;
const TOKEN_ADJUST_DEFAULT: Dword = 0x0080;
const TOKEN_ASSIGN_PRIMARY: Dword = 0x0001;
const TOKEN_ADJUST_SESSIONID: Dword = 0x0100;
const TOKEN_LOW_INTEGRITY_RIGHTS: Dword =
    TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;

const DISABLE_MAX_PRIVILEGES: Dword = 0x0001;
const LUA_TOKEN: Dword = 0x0004;
const TOKEN_USER: i32 = 1;
const TOKEN_OWNER: i32 = 4;
const TOKEN_DEFAULT_DACL: i32 = 6;
const TOKEN_INTEGRITY_LEVEL: Dword = 25;
const SE_GROUP_INTEGRITY: Dword = 0x0000_0020;
const LOW_INTEGRITY_RID: u32 = 0x1000;
const MEDIUM_INTEGRITY_RID: u32 = 0x2000;

const ERROR_ALREADY_EXISTS: Dword = 183;
const UOI_NAME: i32 = 2;
const SDDL_REVISION_1: Dword = 1;
const SE_WINDOW_OBJECT: u32 = 7;
const DACL_SECURITY_INFORMATION: Dword = 4;
const GRANT_ACCESS: i32 = 1;
const TRUSTEE_IS_SID: i32 = 0;
const TRUSTEE_IS_USER: i32 = 1;
const NO_INHERITANCE: Dword = 0;
const WINSTA_CHILD_ACCESS_MASK: Dword = 0x0002_032B;
const WINSTA_WITH_WRITE_DAC_ACCESS_MASK: Dword = WINSTA_CHILD_ACCESS_MASK | 0x0004_0000;
const DESKTOP_CHILD_ACCESS_MASK: Dword = 0x0002_01FF;

const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;
const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
const CREATE_SUSPENDED: Dword = 0x0000_0004;
const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
const CREATE_NO_WINDOW: Dword = 0x0800_0000;

const GENERIC_READ: Dword = 0x8000_0000;
const GENERIC_WRITE: Dword = 0x4000_0000;
const FILE_SHARE_READ: Dword = 0x0000_0001;
const FILE_SHARE_WRITE: Dword = 0x0000_0002;
const OPEN_EXISTING: Dword = 3;

const JOB_OBJECT_BASIC_UI_RESTRICTIONS: i32 = 4;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: Dword = 0x0000_0008;
const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: Dword = 0x0000_0400;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: Dword = 0x0000_0100;
const JOB_OBJECT_LIMIT_JOB_MEMORY: Dword = 0x0000_0200;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;

const JOB_OBJECT_UILIMIT_HANDLES: Dword = 0x0000_0001;
const JOB_OBJECT_UILIMIT_READCLIPBOARD: Dword = 0x0000_0002;
const JOB_OBJECT_UILIMIT_WRITECLIPBOARD: Dword = 0x0000_0004;
const JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS: Dword = 0x0000_0008;
const JOB_OBJECT_UILIMIT_DISPLAYSETTINGS: Dword = 0x0000_0010;
const JOB_OBJECT_UILIMIT_GLOBALATOMS: Dword = 0x0000_0020;
const JOB_OBJECT_UILIMIT_DESKTOP: Dword = 0x0000_0040;
const JOB_OBJECT_UILIMIT_EXITWINDOWS: Dword = 0x0000_0080;

#[repr(C)]
pub(crate) struct SecurityAttributes {
    n_length: Dword,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: Bool,
}

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: Dword,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[repr(C)]
struct TokenOwner {
    owner: *mut c_void,
}

#[repr(C)]
struct TokenDefaultDacl {
    default_dacl: *mut c_void,
}

#[repr(C)]
struct TokenMandatoryLabel {
    label: SidAndAttributes,
}

#[repr(C)]
struct TrusteeW {
    p_multiple_trustee: *mut TrusteeW,
    multiple_trustee_operation: i32,
    trustee_form: i32,
    trustee_type: i32,
    ptstr_name: *mut u16,
}

#[repr(C)]
struct ExplicitAccessW {
    grf_access_permissions: Dword,
    grf_access_mode: i32,
    grf_inheritance: Dword,
    trustee: TrusteeW,
}

#[repr(C)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: Dword,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: Dword,
    affinity: usize,
    priority_class: Dword,
    scheduling_class: Dword,
}

#[repr(C)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[repr(C)]
struct JobObjectBasicUiRestrictions {
    ui_restrictions_class: Dword,
}

#[repr(C)]
struct StartupInfoW {
    cb: Dword,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: Dword,
    dw_y: Dword,
    dw_x_size: Dword,
    dw_y_size: Dword,
    dw_x_count_chars: Dword,
    dw_y_count_chars: Dword,
    dw_fill_attribute: Dword,
    dw_flags: Dword,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: Handle,
    h_std_output: Handle,
    h_std_error: Handle,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    lp_attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    h_process: Handle,
    h_thread: Handle,
    dw_process_id: Dword,
    dw_thread_id: Dword,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    pub(crate) fn CloseHandle(h_object: Handle) -> Bool;
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    fn CreatePipe(
        h_read_pipe: *mut Handle,
        h_write_pipe: *mut Handle,
        lp_pipe_attributes: *mut SecurityAttributes,
        n_size: Dword,
    ) -> Bool;
    fn SetHandleInformation(h_object: Handle, dw_mask: Dword, dw_flags: Dword) -> Bool;
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: Dword,
        dw_share_mode: Dword,
        lp_security_attributes: *mut SecurityAttributes,
        dw_creation_disposition: Dword,
        dw_flags_and_attributes: Dword,
        h_template_file: Handle,
    ) -> Handle;
    fn InitializeProcThreadAttributeList(
        lp_attribute_list: *mut c_void,
        dw_attribute_count: Dword,
        dw_flags: Dword,
        lp_size: *mut usize,
    ) -> Bool;
    fn UpdateProcThreadAttribute(
        lp_attribute_list: *mut c_void,
        dw_flags: Dword,
        attribute: usize,
        lp_value: *const c_void,
        cb_size: usize,
        lp_previous_value: *mut c_void,
        lp_return_size: *mut usize,
    ) -> Bool;
    fn DeleteProcThreadAttributeList(lp_attribute_list: *mut c_void);
    pub(crate) fn CreateJobObjectW(
        lp_job_attributes: *mut SecurityAttributes,
        lp_name: *const u16,
    ) -> Handle;
    pub(crate) fn SetInformationJobObject(
        h_job: Handle,
        job_object_information_class: i32,
        lp_job_object_information: *const c_void,
        cb_job_object_information_length: Dword,
    ) -> Bool;
    pub(crate) fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
    pub(crate) fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> Bool;
    fn ResumeThread(h_thread: Handle) -> Dword;
    fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> Bool;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: Dword) -> Dword;
    fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut Dword) -> Bool;
    fn GetLastError() -> Dword;
    fn SetLastError(dw_err_code: Dword);
}

#[link(name = "user32")]
extern "system" {
    fn GetProcessWindowStation() -> Handle;
    fn SetProcessWindowStation(h_win_sta: Handle) -> Bool;
    fn CreateWindowStationW(
        lpwinsta: *const u16,
        dw_flags: Dword,
        dw_desired_access: Dword,
        lpsa: *mut SecurityAttributes,
    ) -> Handle;
    fn CloseWindowStation(h_win_sta: Handle) -> Bool;
    fn CreateDesktopW(
        lpsz_desktop: *const u16,
        lpsz_device: *const u16,
        p_devmode: *mut c_void,
        dw_flags: Dword,
        dw_desired_access: Dword,
        lpsa: *mut SecurityAttributes,
    ) -> Handle;
    fn CloseDesktop(h_desktop: Handle) -> Bool;
    fn GetUserObjectInformationW(
        h_obj: Handle,
        n_index: i32,
        pv_info: *mut c_void,
        n_length: Dword,
        lpn_length_needed: *mut Dword,
    ) -> Bool;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(
        process_handle: Handle,
        desired_access: Dword,
        token_handle: *mut Handle,
    ) -> Bool;
    fn CreateRestrictedToken(
        existing_token_handle: Handle,
        flags: Dword,
        disable_sid_count: Dword,
        sids_to_disable: *const c_void,
        delete_privilege_count: Dword,
        privileges_to_delete: *const c_void,
        restricted_sid_count: Dword,
        sids_to_restrict: *const c_void,
        new_token_handle: *mut Handle,
    ) -> Bool;
    fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: i32,
        token_information: *mut c_void,
        token_information_length: Dword,
        return_length: *mut Dword,
    ) -> Bool;
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> Bool;
    fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> Bool;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: Dword,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut Dword,
    ) -> Bool;
    fn GetSecurityDescriptorDacl(
        p_security_descriptor: *mut c_void,
        lpb_dacl_present: *mut Bool,
        p_dacl: *mut *mut c_void,
        lpb_dacl_defaulted: *mut Bool,
    ) -> Bool;
    fn GetSecurityInfo(
        handle: Handle,
        object_type: u32,
        security_info: Dword,
        ppsid_owner: *mut *mut c_void,
        ppsid_group: *mut *mut c_void,
        pp_dacl: *mut *mut c_void,
        pp_sacl: *mut *mut c_void,
        pp_security_descriptor: *mut *mut c_void,
    ) -> Dword;
    fn SetEntriesInAclW(
        c_count_of_explicit_entries: Dword,
        p_list_of_explicit_entries: *const ExplicitAccessW,
        old_acl: *mut c_void,
        new_acl: *mut *mut c_void,
    ) -> Dword;
    fn SetSecurityInfo(
        handle: Handle,
        object_type: u32,
        security_info: Dword,
        psid_owner: *mut c_void,
        psid_group: *mut c_void,
        p_dacl: *mut c_void,
        p_sacl: *mut c_void,
    ) -> Dword;
    fn GetLengthSid(p_sid: *mut c_void) -> Dword;
    fn SetTokenInformation(
        token_handle: Handle,
        token_information_class: i32,
        token_information: *const c_void,
        token_information_length: Dword,
    ) -> Bool;
    fn CreateProcessAsUserW(
        h_token: Handle,
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *mut SecurityAttributes,
        lp_thread_attributes: *mut SecurityAttributes,
        b_inherit_handles: Bool,
        dw_creation_flags: Dword,
        lp_environment: *const u16,
        lp_current_directory: *const u16,
        lp_startup_info: *const c_void,
        lp_process_information: *mut ProcessInformation,
    ) -> Bool;
}

struct RawHandleGuard(Handle);

impl RawHandleGuard {
    fn new(raw: Handle) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    fn as_raw(&self) -> Handle {
        self.0
    }
}

impl Drop for RawHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` was validated non-null/non-invalid and owned solely by this guard.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

// SAFETY: Windows kernel process and job handles (`HANDLE`) are process-wide kernel object handles
// that may safely be closed, waited on, or terminated from another thread.
unsafe impl Send for RawHandleGuard {}
// SAFETY: Methods called through `&RawHandleGuard` only invoke thread-safe kernel wait/terminate APIs.
unsafe impl Sync for RawHandleGuard {}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 API that documents cleanup with `LocalFree`.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

struct WinStaGuard(Handle);

impl Drop for WinStaGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned `HWINSTA` opened via `CreateWindowStationW`.
            unsafe {
                CloseWindowStation(self.0);
            }
        }
    }
}

// SAFETY: `HWINSTA` is a process-wide kernel user-object handle safe to hold/close once at rest.
unsafe impl Send for WinStaGuard {}
// SAFETY: Immutable `&WinStaGuard` only retains handle liveness for the process lifetime.
unsafe impl Sync for WinStaGuard {}

struct DesktopGuard(Handle);

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned `HDESK` created via `CreateDesktopW`.
            unsafe {
                CloseDesktop(self.0);
            }
        }
    }
}

// SAFETY: `HDESK` is a kernel desktop handle kept alive across worker threads until process exit.
unsafe impl Send for DesktopGuard {}
// SAFETY: Immutable `&DesktopGuard` only retains handle liveness for the process lifetime.
unsafe impl Sync for DesktopGuard {}

struct RestoreWindowStationGuard(Handle);

impl RestoreWindowStationGuard {
    fn restore(mut self) -> bool {
        let prev = std::mem::replace(&mut self.0, std::ptr::null_mut());
        if prev.is_null() {
            return false;
        }
        // SAFETY: `prev` came from `GetProcessWindowStation()` and remains open by OS reference.
        unsafe { SetProcessWindowStation(prev) != 0 }
    }
}

impl Drop for RestoreWindowStationGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` came from `GetProcessWindowStation()` and remains open by OS reference.
            unsafe {
                SetProcessWindowStation(self.0);
            }
        }
    }
}

struct SandboxDesktopEntry {
    _desktop: DesktopGuard,
    desktop_name_wide: Vec<u16>,
}

struct SandboxDesktops {
    _winsta: Option<WinStaGuard>,
    ro: Option<SandboxDesktopEntry>,
    rw: Option<SandboxDesktopEntry>,
}

static SANDBOX_DESKTOPS: OnceLock<Option<SandboxDesktops>> = OnceLock::new();
static WINSTA_SWITCH_MUTEX: Mutex<()> = Mutex::new(());

fn wide_z_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: Win32 NUL-terminated UTF-16 output strings remain valid until freed via `LocalFree`.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn sid_to_string(sid_ptr: *mut c_void) -> Option<String> {
    if sid_ptr.is_null() {
        return None;
    }
    let mut sid_w: *mut u16 = std::ptr::null_mut();
    // SAFETY: Caller supplies a valid Windows `SID` pointer; `sid_w` receives a `LocalAlloc` UTF-16 string.
    if unsafe { ConvertSidToStringSidW(sid_ptr, &mut sid_w) } == 0 || sid_w.is_null() {
        return None;
    }
    let _guard = LocalAllocGuard(sid_w.cast());
    let sid_str = wide_z_to_string(sid_w);
    sid_str.starts_with("S-").then_some(sid_str)
}

fn token_user_sid(token: Handle) -> Option<(Vec<u64>, String)> {
    let mut needed: Dword = 0;
    // SAFETY: First query with null buffer asks for required `TOKEN_USER` byte length.
    unsafe {
        GetTokenInformation(token, TOKEN_USER, std::ptr::null_mut(), 0, &mut needed);
    }
    let min_bytes = std::mem::size_of::<TokenUser>();
    if (needed as usize) < min_bytes {
        return None;
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; words];
    let mut returned: Dword = 0;
    // SAFETY: `buf` is 8-byte aligned and sized at least `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER,
            buf.as_mut_ptr().cast(),
            needed,
            &mut returned,
        )
    };
    if ok == 0 || (returned as usize) < min_bytes {
        return None;
    }
    // SAFETY: Buffer starts with initialized `TokenUser` pointing into the same backing buffer.
    let user_sid_ptr = unsafe { (*(buf.as_ptr().cast::<TokenUser>())).user.sid };
    let sid_str = sid_to_string(user_sid_ptr)?;
    Some((buf, sid_str))
}

fn current_user_sid() -> Option<(Vec<u64>, String)> {
    let mut cur_token_raw: Handle = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `cur_token_raw` receives an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut cur_token_raw) } == 0 {
        return None;
    }
    let cur_token = RawHandleGuard::new(cur_token_raw)?;
    token_user_sid(cur_token.as_raw())
}

fn sddl_to_security_descriptor(sddl: &str) -> Option<LocalAllocGuard> {
    let sddl_w = to_wide_null(OsStr::new(sddl));
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `sddl_w` is NUL-terminated UTF-16 and `sd` receives a `LocalAlloc` security descriptor.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        None
    } else {
        Some(LocalAllocGuard(sd))
    }
}

fn query_user_object_name(handle: Handle) -> Option<String> {
    if handle.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 128];
    let mut needed: Dword = 0;
    // SAFETY: `buf` provides `(buf.len() * 2)` writable bytes for `GetUserObjectInformationW(UOI_NAME)`.
    let mut ok = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            (buf.len() * std::mem::size_of::<u16>()) as Dword,
            &mut needed,
        )
    };
    if ok == 0 && (needed as usize) > buf.len() * std::mem::size_of::<u16>() {
        buf.resize((needed as usize).div_ceil(std::mem::size_of::<u16>()), 0);
        // SAFETY: Resized `buf` holds at least `needed` bytes.
        ok = unsafe {
            GetUserObjectInformationW(
                handle,
                UOI_NAME,
                buf.as_mut_ptr().cast(),
                (buf.len() * std::mem::size_of::<u16>()) as Dword,
                &mut needed,
            )
        };
    }
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn grant_winsta_access_for_sid(winsta: Handle, user_sid_ptr: *mut c_void) {
    let mut old_dacl: *mut c_void = std::ptr::null_mut();
    let mut psd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `winsta` is a valid `HWINSTA`; `psd` receives `LocalAlloc` storage owning `old_dacl`.
    let rc = unsafe {
        GetSecurityInfo(
            winsta,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut old_dacl,
            std::ptr::null_mut(),
            &mut psd,
        )
    };
    if rc != 0 {
        return;
    }
    let _psd_guard = LocalAllocGuard(psd);
    // Preserve an unrestricted NULL DACL rather than replacing it with a single-SID DACL.
    if old_dacl.is_null() {
        return;
    }

    let ea = ExplicitAccessW {
        grf_access_permissions: WINSTA_CHILD_ACCESS_MASK,
        grf_access_mode: GRANT_ACCESS,
        grf_inheritance: NO_INHERITANCE,
        trustee: TrusteeW {
            p_multiple_trustee: std::ptr::null_mut(),
            multiple_trustee_operation: 0,
            trustee_form: TRUSTEE_IS_SID,
            trustee_type: TRUSTEE_IS_USER,
            ptstr_name: user_sid_ptr.cast(),
        },
    };
    let mut new_dacl: *mut c_void = std::ptr::null_mut();
    // SAFETY: `ea`, `user_sid_ptr`, and `old_dacl` remain valid during `SetEntriesInAclW`; `new_dacl` uses `LocalAlloc`.
    if unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) } != 0 || new_dacl.is_null() {
        return;
    }
    let _acl_guard = LocalAllocGuard(new_dacl);
    // SAFETY: `winsta` and `new_dacl` remain valid for the synchronous `SetSecurityInfo` call.
    unsafe {
        SetSecurityInfo(
            winsta,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_dacl,
            std::ptr::null_mut(),
        );
    }
}

fn create_desktop_entry(
    ws_name: &str,
    dk_name: &str,
    sd: &LocalAllocGuard,
) -> Option<SandboxDesktopEntry> {
    let dk_name_w = to_wide_null(OsStr::new(dk_name));
    let mut dk_sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd.0,
        b_inherit_handle: 0,
    };
    // SAFETY: `dk_name_w` and `dk_sa` remain valid on the active process WindowStation for `CreateDesktopW`.
    let dk_raw = unsafe {
        CreateDesktopW(
            dk_name_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
            DESKTOP_CHILD_ACCESS_MASK,
            &mut dk_sa,
        )
    };
    if dk_raw.is_null() {
        return None;
    }
    let full_name = format!("{ws_name}\\{dk_name}");
    Some(SandboxDesktopEntry {
        _desktop: DesktopGuard(dk_raw),
        desktop_name_wide: to_wide_null(OsStr::new(&full_name)),
    })
}

fn create_sandbox_desktops_with_handles(
    suffix: &str,
) -> Option<(Handle, Handle, SandboxDesktops)> {
    let (token_user_buf, user_sid_str) = current_user_sid()?;
    // SAFETY: `token_user_buf` was populated and validated in `current_user_sid()`.
    let user_sid_ptr = unsafe { (*(token_user_buf.as_ptr().cast::<TokenUser>())).user.sid };

    let ws_sddl = format!(
        "D:(A;NP;0x2032b;;;{user_sid_str})(A;OICIIO;GAGXGWGR;;;SY)(A;NP;0xf037f;;;SY)"
    );
    let ro_sddl = format!(
        "D:(A;;CCDCLCWPDTLOCRRC;;;{user_sid_str})(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)S:(ML;;NW;;;LW)"
    );
    let rw_sddl = format!(
        "D:(A;;CCDCLCWPDTLOCRRC;;;{user_sid_str})(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)S:(ML;;NW;;;ME)"
    );
    let ws_sd = sddl_to_security_descriptor(&ws_sddl)?;
    let ro_sd = sddl_to_security_descriptor(&ro_sddl)?;
    let rw_sd = sddl_to_security_descriptor(&rw_sddl)?;

    let ro_name = format!("mehh_sb_ro_{suffix}");
    let rw_name = format!("mehh_sb_rw_{suffix}");

    let mut ws_sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: ws_sd.0,
        b_inherit_handle: 0,
    };

    // SAFETY: Clear stale `LastError` before probing `CreateWindowStationW(NULL, ...)` so we
    // can detect `ERROR_ALREADY_EXISTS` on pre-existing `Service-0x0-<LUID>$`.
    unsafe { SetLastError(0) };
    let mut can_write_dac = true;
    // SAFETY: `ws_sa` points to a stack struct holding a valid `LocalAlloc` security descriptor.
    let mut ws_raw = unsafe {
        CreateWindowStationW(
            std::ptr::null(),
            0,
            WINSTA_WITH_WRITE_DAC_ACCESS_MASK,
            &mut ws_sa,
        )
    };
    // SAFETY: Reading thread-local Win32 error code immediately after `CreateWindowStationW`.
    let mut create_ws_err = unsafe { GetLastError() };
    if ws_raw.is_null() {
        can_write_dac = false;
        // SAFETY: Clear stale error before retrying without `WRITE_DAC`.
        unsafe { SetLastError(0) };
        // SAFETY: Retry without `WRITE_DAC` when non-elevated callers open a pre-existing service WinSta.
        ws_raw = unsafe {
            CreateWindowStationW(std::ptr::null(), 0, WINSTA_CHILD_ACCESS_MASK, &mut ws_sa)
        };
        // SAFETY: Reading thread-local Win32 error code immediately after retry.
        create_ws_err = unsafe { GetLastError() };
    }

    // Serialize process-global `GetProcessWindowStation` / `SetProcessWindowStation` transitions.
    let _switch_lock = WINSTA_SWITCH_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: Process-wide current WindowStation handle is valid and must NOT be closed.
    let orig_ws = unsafe { GetProcessWindowStation() };
    if orig_ws.is_null() {
        return None;
    }

    if !ws_raw.is_null() {
        let ws_guard = WinStaGuard(ws_raw);
        if let Some(ws_name) = query_user_object_name(ws_guard.0) {
            if can_write_dac
                && create_ws_err == ERROR_ALREADY_EXISTS
                && !ws_name.eq_ignore_ascii_case("WinSta0")
            {
                grant_winsta_access_for_sid(ws_guard.0, user_sid_ptr);
            }
            // SAFETY: Briefly switch process WindowStation only to create private desktops,
            // restoring `orig_ws` via `RestoreWindowStationGuard`.
            if unsafe { SetProcessWindowStation(ws_guard.0) } != 0 {
                let restore = RestoreWindowStationGuard(orig_ws);
                let ro = create_desktop_entry(&ws_name, &ro_name, &ro_sd);
                let rw = create_desktop_entry(&ws_name, &rw_name, &rw_sd);
                if !restore.restore() {
                    return None;
                }
                if ro.is_some() || rw.is_some() {
                    // SAFETY: Verified inside `_switch_lock` right after restoring `orig_ws`.
                    let after_ws = unsafe { GetProcessWindowStation() };
                    return Some((
                        orig_ws,
                        after_ws,
                        SandboxDesktops {
                            _winsta: Some(ws_guard),
                            ro,
                            rw,
                        },
                    ));
                }
            }
        }
    }

    // Tier 2 fallback: create private desktops on `orig_ws` without switching WindowStation.
    let orig_name = query_user_object_name(orig_ws)?;
    let ro = create_desktop_entry(&orig_name, &ro_name, &ro_sd);
    let rw = create_desktop_entry(&orig_name, &rw_name, &rw_sd);
    if ro.is_some() || rw.is_some() {
        // SAFETY: Verified inside `_switch_lock` on caller's unchanged WindowStation.
        let after_ws = unsafe { GetProcessWindowStation() };
        Some((
            orig_ws,
            after_ws,
            SandboxDesktops {
                _winsta: None,
                ro,
                rw,
            },
        ))
    } else {
        None
    }
}

/// Allocates per-policy private desktops (Low-integrity for `ReadOnly`, Medium-integrity for
/// `WorkspaceWrite`) inside an isolated service WindowStation (falling back to the current
/// WindowStation if switching fails) so `CreateRestrictedToken(..., LUA_TOKEN)` and `Low`
/// integrity children initializing `user32.dll` (e.g. `powershell.exe`) do not hit
/// `0xC0000142` (`STATUS_DLL_INIT_FAILED`) on `BA`-only CI desktops or mismatched integrity labels.
fn sandbox_desktop_wide(low_integrity: bool) -> Option<&'static [u16]> {
    let desktops = SANDBOX_DESKTOPS
        .get_or_init(|| {
            create_sandbox_desktops_with_handles(&std::process::id().to_string())
                .map(|(_, _, desktops)| desktops)
        })
        .as_ref()?;
    let entry = if low_integrity {
        desktops.ro.as_ref()
    } else {
        desktops.rw.as_ref()
    };
    entry.map(|d| d.desktop_name_wide.as_slice())
}

/// Resource and UI restrictions applied to Windows sandboxed children via Job Objects.
///
/// Setting `job_memory_limit_bytes` to `0` (the default) leaves virtual commit memory uncapped so
/// runtimes with large virtual address reservations (JVM, Node, `rustc`) do not hit false
/// `STATUS_COMMITMENT_LIMIT` crashes; any non-zero value enforces both per-process and job-wide
/// commit limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsSandboxLimits {
    /// Combined per-process and job commit memory cap in bytes, or `0` to disable memory capping.
    pub job_memory_limit_bytes: usize,
    pub max_active_processes: Dword,
}

impl Default for WindowsSandboxLimits {
    fn default() -> Self {
        Self {
            job_memory_limit_bytes: 0,
            max_active_processes: 64,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WindowsSpawnOptions {
    pub limits: WindowsSandboxLimits,
    /// When `true`, allocates an anonymous stdin pipe (for MCP stdio servers);
    /// otherwise binds `NUL` to stdin so interactive prompts get immediate EOF.
    pub stdin_pipe: bool,
    /// Explicit env vars preserved even if their key matches `is_secret_env_key`
    /// (e.g. MCP config `env` overrides after scrubbing inherited host secrets).
    pub explicit_env: Vec<(String, String)>,
    /// Optional pre-quoted Win32 command line (e.g. `cmd.exe /d /s /c "\"script.cmd\""`).
    pub raw_command_line: Option<String>,
}

/// Running Windows child wrapped in a restricted token + hardened Job Object.
pub struct WindowsSandboxedChild {
    process: RawHandleGuard,
    job: RawHandleGuard,
    stdin: Option<std::fs::File>,
    stdout: Option<std::fs::File>,
    stderr: Option<std::fs::File>,
    pid: u32,
    status: SandboxStatus,
}

impl WindowsSandboxedChild {
    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn status(&self) -> &SandboxStatus {
        &self.status
    }

    pub fn take_stdin(&mut self) -> Option<std::fs::File> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<std::fs::File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<std::fs::File> {
        self.stderr.take()
    }

    /// Blocks until the child process exits and returns its exit code.
    pub fn wait_blocking(&self) -> Result<u32, SandboxError> {
        // SAFETY: `self.process` is a valid owned process handle.
        let wait_res = unsafe { WaitForSingleObject(self.process.as_raw(), INFINITE) };
        if wait_res != WAIT_OBJECT_0 {
            return Err(SandboxError::new(format!(
                "WaitForSingleObject failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut code: Dword = 1;
        // SAFETY: `self.process` is valid and `code` is writable aligned storage.
        let ok = unsafe { GetExitCodeProcess(self.process.as_raw(), &mut code) };
        if ok == 0 {
            return Err(SandboxError::new(format!(
                "GetExitCodeProcess failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(code)
    }

    /// Non-blocking exit poll (`Ok(Some(code))` if exited, `Ok(None)` if still running).
    pub fn try_wait(&self) -> Result<Option<u32>, SandboxError> {
        // SAFETY: `self.process` is a valid owned process handle; timeout 0 polls without blocking.
        let wait_res = unsafe { WaitForSingleObject(self.process.as_raw(), 0) };
        if wait_res == WAIT_OBJECT_0 {
            let mut code: Dword = 1;
            // SAFETY: `self.process` is valid and `code` is writable aligned storage.
            let ok = unsafe { GetExitCodeProcess(self.process.as_raw(), &mut code) };
            if ok == 0 {
                return Err(SandboxError::new(format!(
                    "GetExitCodeProcess failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            return Ok(Some(code));
        }
        if wait_res == WAIT_TIMEOUT {
            return Ok(None);
        }
        Err(SandboxError::new(format!(
            "WaitForSingleObject failed (status {wait_res}): {}",
            std::io::Error::last_os_error()
        )))
    }

    /// Terminates the entire child process tree via its Job Object.
    pub fn terminate(&self) {
        // SAFETY: `self.job` is a valid owned Job Object handle.
        unsafe {
            TerminateJobObject(self.job.as_raw(), 1);
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn validate_no_nul(label: &str, s: &OsStr) -> Result<(), SandboxError> {
    if s.encode_wide().any(|u| u == 0) {
        return Err(SandboxError::new(format!(
            "{label} contains interior NUL byte"
        )));
    }
    Ok(())
}

fn strip_verbatim_cwd(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::os::windows::ffi::OsStringExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    const VERBATIM_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if let Some(rest) = wide.strip_prefix(VERBATIM_PREFIX) {
        let is_unc = rest.len() >= 4
            && (rest[0] == b'U' as u16 || rest[0] == b'u' as u16)
            && (rest[1] == b'N' as u16 || rest[1] == b'n' as u16)
            && (rest[2] == b'C' as u16 || rest[2] == b'c' as u16)
            && rest[3] == b'\\' as u16;
        let stripped = if is_unc {
            let mut unc = vec![b'\\' as u16, b'\\' as u16];
            unc.extend_from_slice(&rest[4..]);
            OsString::from_wide(&unc)
        } else {
            OsString::from_wide(rest)
        };
        std::borrow::Cow::Owned(std::path::PathBuf::from(stripped))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

struct ProcThreadAttrListGuard {
    buf: Vec<u64>,
    initialized: bool,
}

impl ProcThreadAttrListGuard {
    fn with_handle_list(handles: &[Handle]) -> Result<Self, SandboxError> {
        if handles.is_empty() {
            return Err(SandboxError::new(
                "PROC_THREAD_ATTRIBUTE_HANDLE_LIST requires at least one handle",
            ));
        }
        let mut size: usize = 0;
        // SAFETY: First query with null buffer measures required attribute-list byte size.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(SandboxError::new(format!(
                "InitializeProcThreadAttributeList size query failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let words = size.div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; words];
        // SAFETY: `buf` is 8-byte aligned and sized at least `size` bytes.
        let ok =
            unsafe { InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut size) };
        if ok == 0 {
            return Err(SandboxError::new(format!(
                "InitializeProcThreadAttributeList failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut guard = Self {
            buf,
            initialized: true,
        };
        // SAFETY: `guard.buf` is initialized; caller keeps `handles` alive until `CreateProcessAsUserW` returns.
        let ok_upd = unsafe {
            UpdateProcThreadAttribute(
                guard.buf.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok_upd == 0 {
            return Err(SandboxError::new(format!(
                "UpdateProcThreadAttribute failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(guard)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for ProcThreadAttrListGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `self.buf` was initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.buf.as_mut_ptr().cast());
            }
            self.initialized = false;
        }
    }
}

/// Escapes `program` and `args` per Win32 `CommandLineToArgvW` rules.
pub fn build_windows_command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    fn push_quoted(buf: &mut Vec<u16>, arg: &OsStr) {
        let wide: Vec<u16> = arg.encode_wide().collect();
        let needs_quotes =
            wide.is_empty() || wide.iter().any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
        if !needs_quotes {
            buf.extend_from_slice(&wide);
            return;
        }
        buf.push(b'"' as u16);
        let mut backslashes = 0usize;
        for &ch in &wide {
            if ch == b'\\' as u16 {
                backslashes += 1;
            } else if ch == b'"' as u16 {
                for _ in 0..(backslashes * 2 + 1) {
                    buf.push(b'\\' as u16);
                }
                buf.push(b'"' as u16);
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    buf.push(b'\\' as u16);
                }
                backslashes = 0;
                buf.push(ch);
            }
        }
        for _ in 0..(backslashes * 2) {
            buf.push(b'\\' as u16);
        }
        buf.push(b'"' as u16);
    }

    let mut out = Vec::new();
    push_quoted(&mut out, program);
    for arg in args {
        out.push(b' ' as u16);
        push_quoted(&mut out, arg);
    }
    out.push(0);
    out
}

pub(crate) fn build_unicode_env_block(
    extra_env: &[(String, String)],
    explicit_env: &[(String, String)],
) -> Result<Vec<u16>, SandboxError> {
    // Keep uppercase proxy names (e.g., `HTTP_PROXY`) when a lowercase duplicate with identical value
    // follows, so case-sensitive MSYS2/Git Bash children see both Win32 lookup and `$HTTP_PROXY`.
    let insert_case_aware = |entries: &mut BTreeMap<String, (OsString, OsString)>, k: OsString, v: OsString| {
        let k_str = k.to_string_lossy();
        let upper = k_str.to_ascii_uppercase();
        if let Some((prev_k, prev_v)) = entries.get(&upper) {
            if *prev_v == v {
                let prev_str = prev_k.to_string_lossy();
                let prev_has_upper = prev_str.bytes().any(|b| b.is_ascii_uppercase());
                let new_has_upper = k_str.bytes().any(|b| b.is_ascii_uppercase());
                if prev_has_upper && !new_has_upper {
                    return;
                }
            }
        }
        entries.insert(upper, (k, v));
    };

    // Windows requires case-insensitive ASCII/Unicode sorted environment blocks (`CREATE_UNICODE_ENVIRONMENT`).
    let mut entries: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let key_str = k.to_string_lossy();
        if is_secret_env_key(&key_str) {
            continue;
        }
        validate_no_nul("inherited environment key", &k)?;
        validate_no_nul("inherited environment value", &v)?;
        insert_case_aware(&mut entries, k, v);
    }
    // Explicit MCP config env overrides apply after inherited secret scrubbing,
    // followed by sandbox proxy overrides so configs cannot bypass Allowlist proxies.
    for (k, v) in explicit_env {
        if k.is_empty() || k.contains('=') {
            return Err(SandboxError::new(format!(
                "Invalid explicit environment key '{k}': must be non-empty without '='"
            )));
        }
        validate_no_nul("explicit environment key", OsStr::new(k))?;
        validate_no_nul("explicit environment value", OsStr::new(v))?;
        insert_case_aware(&mut entries, OsString::from(k), OsString::from(v));
    }
    for (k, v) in extra_env {
        if k.is_empty() || k.contains('=') {
            return Err(SandboxError::new(format!(
                "Invalid sandbox environment key '{k}': must be non-empty without '='"
            )));
        }
        validate_no_nul("sandbox environment key", OsStr::new(k))?;
        validate_no_nul("sandbox environment value", OsStr::new(v))?;
        if !is_secret_env_key(k) {
            insert_case_aware(&mut entries, OsString::from(k), OsString::from(v));
        }
    }

    let mut block = Vec::new();
    if entries.is_empty() {
        block.push(0);
        block.push(0);
        return Ok(block);
    }
    for (_, (k, v)) in entries {
        block.extend(k.encode_wide());
        block.push(b'=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn token_integrity_rid(token: Handle) -> Option<u32> {
    let mut needed: Dword = 0;
    // SAFETY: First query with null buffer asks for required `TOKEN_MANDATORY_LABEL` byte length.
    unsafe {
        GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL as i32,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    let min_bytes = std::mem::size_of::<TokenMandatoryLabel>();
    if (needed as usize) < min_bytes {
        return None;
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; words];
    let mut returned: Dword = 0;
    // SAFETY: `buf` is 8-byte aligned and sized at least `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL as i32,
            buf.as_mut_ptr().cast(),
            needed,
            &mut returned,
        )
    };
    if ok == 0 || (returned as usize) < min_bytes {
        return None;
    }
    // SAFETY: Buffer starts with initialized `TokenMandatoryLabel` pointing into `buf`.
    let sid_ptr = unsafe { (*(buf.as_ptr().cast::<TokenMandatoryLabel>())).label.sid };
    let sid_str = sid_to_string(sid_ptr)?;
    let (_, rid_str) = sid_str
        .strip_prefix("S-1-16-")
        .map(|rid| ("S-1-16", rid))?;
    rid_str.parse::<u32>().ok()
}

fn set_token_integrity_level(token: Handle, sid_str: &str) -> Result<(), SandboxError> {
    let il_sid_w = to_wide_null(OsStr::new(sid_str));
    let mut sid_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: `il_sid_w` is NUL-terminated UTF-16 and `sid_ptr` receives a `LocalAlloc` SID.
    if unsafe { ConvertStringSidToSidW(il_sid_w.as_ptr(), &mut sid_ptr) } == 0 || sid_ptr.is_null() {
        return Err(SandboxError::new(format!(
            "ConvertStringSidToSidW failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let _sid_guard = LocalAllocGuard(sid_ptr);
    // SAFETY: `sid_ptr` was validated by `ConvertStringSidToSidW`.
    let sid_len = unsafe { GetLengthSid(sid_ptr) };
    let header_len = std::mem::size_of::<TokenMandatoryLabel>();
    let info_len = header_len + sid_len as usize;
    let info_len_dword = Dword::try_from(info_len)
        .map_err(|_| SandboxError::new("TOKEN_MANDATORY_LABEL buffer overflow"))?;
    let words = info_len.div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; words];
    // SAFETY: `buf` is at least `header_len + sid_len` bytes, 8-byte aligned, and non-overlapping with `sid_ptr`.
    unsafe {
        let base = buf.as_mut_ptr().cast::<u8>();
        let sid_dst = base.add(header_len);
        std::ptr::copy_nonoverlapping(sid_ptr.cast::<u8>(), sid_dst, sid_len as usize);
        let label = TokenMandatoryLabel {
            label: SidAndAttributes {
                sid: sid_dst.cast(),
                attributes: SE_GROUP_INTEGRITY,
            },
        };
        std::ptr::write(base.cast::<TokenMandatoryLabel>(), label);
        if SetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL as i32,
            base.cast(),
            info_len_dword,
        ) == 0
        {
            return Err(SandboxError::new(format!(
                "SetTokenInformation(TokenIntegrityLevel) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

/// On elevated tokens, `CreateRestrictedToken(..., LUA_TOKEN)` leaves `TokenOwner` as
/// `BUILTIN\Administrators` and `TokenDefaultDacl` granting `BA + SY` (without the user's SID)
/// even though `BA` just became `SE_GROUP_USE_FOR_DENY_ONLY`. Resetting both prevents newly
/// created child objects from locking out the child itself (`0xC0000142`).
fn set_token_owner_and_default_dacl(token: Handle, source_token: Handle) -> Result<(), SandboxError> {
    let (user_buf, user_sid_str) = token_user_sid(source_token)
        .ok_or_else(|| SandboxError::new("Failed to query current token user SID"))?;
    // SAFETY: `token_user_sid` guarantees `user_buf` holds an initialized `TokenUser` with non-null SID.
    let user_sid_ptr = unsafe { (*(user_buf.as_ptr().cast::<TokenUser>())).user.sid };

    let owner = TokenOwner { owner: user_sid_ptr };
    // SAFETY: `owner` points to valid `TokenOwner` and `user_buf` stays alive through the call.
    if unsafe {
        SetTokenInformation(
            token,
            TOKEN_OWNER,
            (&owner as *const TokenOwner).cast(),
            std::mem::size_of::<TokenOwner>() as Dword,
        )
    } == 0
    {
        return Err(SandboxError::new(format!(
            "SetTokenInformation(TokenOwner) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    drop(user_buf);

    let sddl = format!("D:(A;;GA;;;{user_sid_str})(A;;GA;;;SY)");
    let sd = sddl_to_security_descriptor(&sddl)
        .ok_or_else(|| SandboxError::new("Failed to build restricted TokenDefaultDacl"))?;
    let mut dacl_present: Bool = 0;
    let mut dacl_ptr: *mut c_void = std::ptr::null_mut();
    let mut dacl_defaulted: Bool = 0;
    // SAFETY: `sd.0` is a valid security descriptor owned by `sd`.
    let ok_dacl = unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut dacl_present, &mut dacl_ptr, &mut dacl_defaulted)
    };
    if ok_dacl == 0 || dacl_present == 0 || dacl_ptr.is_null() {
        return Err(SandboxError::new("Security descriptor has no DACL for TokenDefaultDacl"));
    }

    let def_dacl = TokenDefaultDacl {
        default_dacl: dacl_ptr,
    };
    // SAFETY: `dacl_ptr` lives inside `sd`, which stays alive past `SetTokenInformation`.
    if unsafe {
        SetTokenInformation(
            token,
            TOKEN_DEFAULT_DACL,
            (&def_dacl as *const TokenDefaultDacl).cast(),
            std::mem::size_of::<TokenDefaultDacl>() as Dword,
        )
    } == 0
    {
        return Err(SandboxError::new(format!(
            "SetTokenInformation(TokenDefaultDacl) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    drop(sd);
    Ok(())
}

fn make_restricted_token(low_integrity: bool) -> Result<(RawHandleGuard, bool), SandboxError> {
    let mut cur_token_raw: Handle = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `cur_token_raw` receives an owned token handle.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_LOW_INTEGRITY_RIGHTS, &mut cur_token_raw) };
    if ok == 0 {
        return Err(SandboxError::new(format!(
            "OpenProcessToken failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let cur_token = RawHandleGuard::new(cur_token_raw)
        .ok_or_else(|| SandboxError::new("OpenProcessToken returned null handle"))?;

    let mut restricted_raw: Handle = std::ptr::null_mut();
    // SAFETY: `cur_token.as_raw()` is a valid token opened with `TOKEN_DUPLICATE`.
    let mut ok_res = unsafe {
        CreateRestrictedToken(
            cur_token.as_raw(),
            DISABLE_MAX_PRIVILEGES | LUA_TOKEN,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            &mut restricted_raw,
        )
    };
    if ok_res == 0 {
        // Fallback inside contexts where `LUA_TOKEN` cannot be added twice.
        // SAFETY: Same valid token handle, retrying with `DISABLE_MAX_PRIVILEGES` only.
        ok_res = unsafe {
            CreateRestrictedToken(
                cur_token.as_raw(),
                DISABLE_MAX_PRIVILEGES,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut restricted_raw,
            )
        };
    }
    if ok_res == 0 {
        return Err(SandboxError::new(format!(
            "CreateRestrictedToken failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let restricted = RawHandleGuard::new(restricted_raw)
        .ok_or_else(|| SandboxError::new("CreateRestrictedToken returned null handle"))?;

    set_token_owner_and_default_dacl(restricted.as_raw(), cur_token.as_raw())?;

    let cur_il = token_integrity_rid(cur_token.as_raw());
    let mut applied_low = false;
    if low_integrity {
        if cur_il.is_none_or(|rid| rid > LOW_INTEGRITY_RID) {
            set_token_integrity_level(restricted.as_raw(), "S-1-16-4096")?;
        }
        applied_low = true;
    } else if cur_il.is_some_and(|rid| rid > MEDIUM_INTEGRITY_RID) {
        set_token_integrity_level(restricted.as_raw(), "S-1-16-8192")?;
    }

    Ok((restricted, applied_low))
}

fn create_hardened_job(limits: WindowsSandboxLimits) -> Result<RawHandleGuard, SandboxError> {
    // SAFETY: Creating an unnamed Job Object with null attributes and name.
    let job_raw = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    let job = RawHandleGuard::new(job_raw).ok_or_else(|| {
        SandboxError::new(format!(
            "CreateJobObjectW failed: {}",
            std::io::Error::last_os_error()
        ))
    })?;

    // SAFETY: `JobObjectExtendedLimitInformation` is C-layout and zero-initialized before setting known fields.
    let mut ext: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
    ext.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    if limits.job_memory_limit_bytes > 0 {
        ext.basic_limit_information.limit_flags |=
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY;
        ext.process_memory_limit = limits.job_memory_limit_bytes;
        ext.job_memory_limit = limits.job_memory_limit_bytes;
    }
    ext.basic_limit_information.active_process_limit = limits.max_active_processes.max(1);

    // SAFETY: `job.as_raw()` is valid and `ext` size matches `JobObjectExtendedLimitInformation`.
    let ok_ext = unsafe {
        SetInformationJobObject(
            job.as_raw(),
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&ext as *const JobObjectExtendedLimitInformation).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as Dword,
        )
    };
    if ok_ext == 0 {
        return Err(SandboxError::new(format!(
            "SetInformationJobObject(Extended) failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let ui = JobObjectBasicUiRestrictions {
        ui_restrictions_class: JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    // SAFETY: Best-effort UI restriction call with valid Job handle and C-layout struct.
    unsafe {
        SetInformationJobObject(
            job.as_raw(),
            JOB_OBJECT_BASIC_UI_RESTRICTIONS,
            (&ui as *const JobObjectBasicUiRestrictions).cast(),
            std::mem::size_of::<JobObjectBasicUiRestrictions>() as Dword,
        );
    }

    Ok(job)
}

fn create_inheritable_pipe() -> Result<(StdOwnedHandle, RawHandleGuard), SandboxError> {
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: std::ptr::null_mut(),
        b_inherit_handle: 1,
    };
    let mut read_h: Handle = std::ptr::null_mut();
    let mut write_h: Handle = std::ptr::null_mut();
    // SAFETY: `sa`, `read_h`, and `write_h` are valid aligned pointers.
    if unsafe { CreatePipe(&mut read_h, &mut write_h, &mut sa, 0) } == 0 {
        return Err(SandboxError::new(format!(
            "CreatePipe failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let write_guard =
        RawHandleGuard::new(write_h).ok_or_else(|| SandboxError::new("CreatePipe write null"))?;
    // Parent read end must NOT be inherited by child so EOF triggers immediately when child exits.
    // SAFETY: `read_h` is a valid pipe handle owned until wrapped below.
    if unsafe { SetHandleInformation(read_h, HANDLE_FLAG_INHERIT, 0) } == 0 {
        // SAFETY: Close leaked `read_h` before returning error; `write_guard` drops automatically.
        unsafe { CloseHandle(read_h) };
        return Err(SandboxError::new(format!(
            "SetHandleInformation failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `read_h` is a newly created OS handle with unique ownership.
    let read_owned = unsafe { StdOwnedHandle::from_raw_handle(read_h.cast()) };
    Ok((read_owned, write_guard))
}

fn create_inheritable_stdin_pipe() -> Result<(RawHandleGuard, StdOwnedHandle), SandboxError> {
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: std::ptr::null_mut(),
        b_inherit_handle: 1,
    };
    let mut read_h: Handle = std::ptr::null_mut();
    let mut write_h: Handle = std::ptr::null_mut();
    // SAFETY: `sa`, `read_h`, and `write_h` are valid aligned pointers.
    if unsafe { CreatePipe(&mut read_h, &mut write_h, &mut sa, 0) } == 0 {
        return Err(SandboxError::new(format!(
            "CreatePipe(stdin) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let read_guard =
        RawHandleGuard::new(read_h).ok_or_else(|| SandboxError::new("CreatePipe read null"))?;
    // Parent write end must NOT be inherited by child.
    // SAFETY: `write_h` is a valid pipe handle owned until wrapped below.
    if unsafe { SetHandleInformation(write_h, HANDLE_FLAG_INHERIT, 0) } == 0 {
        // SAFETY: Close leaked `write_h` before returning error; `read_guard` drops automatically.
        unsafe { CloseHandle(write_h) };
        return Err(SandboxError::new(format!(
            "SetHandleInformation(stdin) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `write_h` is a newly created OS handle with unique ownership.
    let write_owned = unsafe { StdOwnedHandle::from_raw_handle(write_h.cast()) };
    Ok((read_guard, write_owned))
}

fn open_nul_stdin() -> Result<RawHandleGuard, SandboxError> {
    let nul_w = to_wide_null(OsStr::new("NUL"));
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: std::ptr::null_mut(),
        b_inherit_handle: 1,
    };
    // SAFETY: `nul_w` is NUL-terminated UTF-16 and `sa` points to a valid stack struct.
    let raw = unsafe {
        CreateFileW(
            nul_w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &mut sa,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    RawHandleGuard::new(raw).ok_or_else(|| {
        SandboxError::new(format!(
            "CreateFileW(NUL) failed: {}",
            std::io::Error::last_os_error()
        ))
    })
}

/// Spawns a child process on Windows inside a restricted token (`DISABLE_MAX_PRIVILEGES | LUA_TOKEN`),
/// Low Integrity level (`S-1-16-4096`) for `ReadOnly`, an isolated low-integrity sandbox desktop,
/// and a hardened Job Object (`KILL_ON_JOB_CLOSE`).
pub fn spawn_windows_sandboxed(
    program: &OsStr,
    args: &[OsString],
    plan: &SandboxPlan,
    prepared: &PreparedSandbox,
    options: WindowsSpawnOptions,
) -> Result<WindowsSandboxedChild, SandboxError> {
    if plan.strict && plan.policy != SandboxPolicy::DangerFullAccess {
        return Err(SandboxError::strict_unavailable(
            "Windows native sandbox enforces restricted token + Job Object (partial) without kernel FS/net namespace isolation; disable strict mode or run on Linux/macOS",
        ));
    }

    validate_no_nul("program", program)?;
    for arg in args {
        validate_no_nul("argument", arg)?;
    }
    if let Some(ref raw) = options.raw_command_line {
        validate_no_nul("raw command line", OsStr::new(raw))?;
    }
    validate_no_nul("working directory", prepared.cwd().as_os_str())?;
    let effective_cwd = strip_verbatim_cwd(prepared.cwd());

    let want_low_integrity = plan.policy == SandboxPolicy::ReadOnly;
    let (token, applied_low) = make_restricted_token(want_low_integrity)?;
    let job = create_hardened_job(options.limits)?;

    let (stdout_read, stdout_write) = create_inheritable_pipe()?;
    let (stderr_read, stderr_write) = create_inheritable_pipe()?;
    let (stdin_child_guard, stdin_parent_opt) = if options.stdin_pipe {
        let (r, w) = create_inheritable_stdin_pipe()?;
        (r, Some(std::fs::File::from(w)))
    } else {
        (open_nul_stdin()?, None)
    };

    let mut cmd_line = match options.raw_command_line {
        Some(ref raw) => to_wide_null(OsStr::new(raw)),
        None => build_windows_command_line(program, args),
    };
    let env_block = build_unicode_env_block(&plan.extra_env, &options.explicit_env)?;
    let cwd_w = to_wide_null(effective_cwd.as_os_str());
    let mut desktop_w: Option<Vec<u16>> =
        sandbox_desktop_wide(applied_low).map(|slice| slice.to_vec());

    let mut inherit_handles = Vec::with_capacity(3);
    for h in [
        stdin_child_guard.as_raw(),
        stdout_write.as_raw(),
        stderr_write.as_raw(),
    ] {
        if !inherit_handles.contains(&h) {
            inherit_handles.push(h);
        }
    }
    let mut attr_list = ProcThreadAttrListGuard::with_handle_list(&inherit_handles)?;

    // SAFETY: `StartupInfoW` and `ProcessInformation` are C-layout structs zeroed before populating.
    let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<StartupInfoExW>() as Dword;
    si.lp_desktop = desktop_w
        .as_mut()
        .map_or(std::ptr::null_mut(), |buf| buf.as_mut_ptr());
    si.dw_flags = STARTF_USESTDHANDLES;
    si.h_std_input = stdin_child_guard.as_raw();
    si.h_std_output = stdout_write.as_raw();
    si.h_std_error = stderr_write.as_raw();

    let si_ex = StartupInfoExW {
        startup_info: si,
        lp_attribute_list: attr_list.as_ptr(),
    };

    // SAFETY: Zeroed out-parameter struct for `CreateProcessAsUserW`.
    let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };

    let flags =
        CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: All pointers (`token`, `cmd_line`, `desktop_w`, `env_block`, `cwd_w`, `si_ex`, `attr_list`,
    // `inherit_handles`, `pi`) remain valid and properly terminated for the synchronous Win32 call.
    let ok = unsafe {
        CreateProcessAsUserW(
            token.as_raw(),
            std::ptr::null(),
            cmd_line.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1, // inherit only the handles listed in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
            flags,
            env_block.as_ptr(),
            cwd_w.as_ptr(),
            (&si_ex as *const StartupInfoExW).cast(),
            &mut pi,
        )
    };
    drop(desktop_w);
    drop(attr_list);
    drop(inherit_handles);
    if ok == 0 {
        return Err(SandboxError::new(format!(
            "CreateProcessAsUserW failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // Close parent copies of child-side pipe ends immediately so EOF is observed on exit.
    drop(stdout_write);
    drop(stderr_write);
    drop(stdin_child_guard);

    let process = RawHandleGuard::new(pi.h_process)
        .ok_or_else(|| SandboxError::new("CreateProcessAsUserW returned null process handle"))?;
    let thread = RawHandleGuard::new(pi.h_thread)
        .ok_or_else(|| SandboxError::new("CreateProcessAsUserW returned null thread handle"))?;

    // Assign to Job Object while main thread is still suspended so no grandchild can escape.
    // SAFETY: Both `job` and `process` are valid owned kernel handles.
    if unsafe { AssignProcessToJobObject(job.as_raw(), process.as_raw()) } == 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: Child was never resumed; terminate before releasing handles.
        unsafe { TerminateProcess(process.as_raw(), 1) };
        return Err(SandboxError::new(format!(
            "AssignProcessToJobObject failed: {err}"
        )));
    }

    // SAFETY: `thread` is the suspended initial thread of `process`.
    if unsafe { ResumeThread(thread.as_raw()) } == u32::MAX {
        let err = std::io::Error::last_os_error();
        // SAFETY: Clean up the process via its job on resume failure.
        unsafe { TerminateJobObject(job.as_raw(), 1) };
        return Err(SandboxError::new(format!("ResumeThread failed: {err}")));
    }

    let limitation = if applied_low {
        "Windows restricted token (LUA + Low Integrity) + Job Object; write/network boundaries beyond MIC depend on host proxy/ACLs"
    } else {
        "Windows restricted token (LUA) + Job Object active; full FS/net namespaces require Linux/macOS"
    };

    Ok(WindowsSandboxedChild {
        process,
        job,
        stdin: stdin_parent_opt,
        stdout: Some(std::fs::File::from(stdout_read)),
        stderr: Some(std::fs::File::from(stderr_read)),
        pid: pi.dw_process_id,
        status: SandboxStatus::partial("windows-restricted-token", limitation),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_slice_to_string(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len])
    }

    #[test]
    fn sandbox_desktop_isolates_policies_and_preserves_caller_window_station() {
        let suffix = format!("test_{}", std::process::id());
        let (before_ws, after_ws, desktops) = create_sandbox_desktops_with_handles(&suffix)
            .expect("isolated sandbox desktops should initialize");
        assert_eq!(
            before_ws, after_ws,
            "caller process WindowStation must be restored after initializing sandbox desktops"
        );

        let ro_name = wide_slice_to_string(
            &desktops
                .ro
                .as_ref()
                .expect("ReadOnly low-integrity desktop should initialize")
                .desktop_name_wide,
        );
        let rw_name = wide_slice_to_string(
            &desktops
                .rw
                .as_ref()
                .expect("WorkspaceWrite medium-integrity desktop should initialize")
                .desktop_name_wide,
        );
        assert!(
            ro_name.ends_with(&format!("\\mehh_sb_ro_{suffix}")),
            "unexpected RO desktop name: {ro_name}"
        );
        assert!(
            rw_name.ends_with(&format!("\\mehh_sb_rw_{suffix}")),
            "unexpected RW desktop name: {rw_name}"
        );
        assert_ne!(ro_name, rw_name);

        let cached_ro = wide_slice_to_string(
            sandbox_desktop_wide(true).expect("cached RO desktop should initialize"),
        );
        let cached_rw = wide_slice_to_string(
            sandbox_desktop_wide(false).expect("cached RW desktop should initialize"),
        );
        assert_ne!(cached_ro, cached_rw);
    }

    #[test]
    fn restricted_token_sets_user_owner_non_admin_default_dacl_and_caps_integrity() {
        #[link(name = "advapi32")]
        extern "system" {
            fn InitializeSecurityDescriptor(
                p_security_descriptor: *mut c_void,
                dw_revision: Dword,
            ) -> Bool;
            fn SetSecurityDescriptorDacl(
                p_security_descriptor: *mut c_void,
                b_dacl_present: Bool,
                p_dacl: *mut c_void,
                b_dacl_defaulted: Bool,
            ) -> Bool;
            fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
                security_descriptor: *mut c_void,
                requested_string_sd_revision: Dword,
                security_information: Dword,
                string_security_descriptor: *mut *mut u16,
                string_security_descriptor_len: *mut Dword,
            ) -> Bool;
        }

        let (_, expected_user_sid) = current_user_sid().expect("current user SID");

        for low_integrity in [true, false] {
            let (tok, applied_low) = make_restricted_token(low_integrity)
                .expect("make_restricted_token should succeed");
            assert_eq!(applied_low, low_integrity);

            // 1. Verify TokenOwner equals the user SID rather than BUILTIN\Administrators.
            let mut needed: Dword = 0;
            // SAFETY: Querying size of `TOKEN_OWNER`.
            unsafe {
                GetTokenInformation(tok.as_raw(), TOKEN_OWNER, std::ptr::null_mut(), 0, &mut needed);
            }
            assert!(needed as usize >= std::mem::size_of::<TokenOwner>());
            let mut owner_buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
            let mut ret: Dword = 0;
            // SAFETY: `owner_buf` holds `needed` bytes and `TokenOwner` layout.
            let ok_owner = unsafe {
                GetTokenInformation(
                    tok.as_raw(),
                    TOKEN_OWNER,
                    owner_buf.as_mut_ptr().cast(),
                    needed,
                    &mut ret,
                )
            };
            assert_ne!(ok_owner, 0);
            // SAFETY: Valid `TokenOwner` populated by `GetTokenInformation`.
            let owner_ptr = unsafe { (*(owner_buf.as_ptr().cast::<TokenOwner>())).owner };
            let owner_sid = sid_to_string(owner_ptr).expect("TokenOwner SID string");
            assert_eq!(owner_sid, expected_user_sid);

            // 2. Verify TokenDefaultDacl grants user SID and omits BUILTIN\Administrators (`BA`).
            let mut dacl_needed: Dword = 0;
            // SAFETY: Querying size of `TOKEN_DEFAULT_DACL`.
            unsafe {
                GetTokenInformation(
                    tok.as_raw(),
                    TOKEN_DEFAULT_DACL,
                    std::ptr::null_mut(),
                    0,
                    &mut dacl_needed,
                );
            }
            assert!(dacl_needed as usize >= std::mem::size_of::<TokenDefaultDacl>());
            let mut dacl_buf =
                vec![0u64; (dacl_needed as usize).div_ceil(std::mem::size_of::<u64>())];
            // SAFETY: `dacl_buf` holds `dacl_needed` bytes.
            let ok_dacl = unsafe {
                GetTokenInformation(
                    tok.as_raw(),
                    TOKEN_DEFAULT_DACL,
                    dacl_buf.as_mut_ptr().cast(),
                    dacl_needed,
                    &mut ret,
                )
            };
            assert_ne!(ok_dacl, 0);
            // SAFETY: Valid `TokenDefaultDacl` populated by `GetTokenInformation`.
            let acl_ptr = unsafe { (*(dacl_buf.as_ptr().cast::<TokenDefaultDacl>())).default_dacl };
            assert!(!acl_ptr.is_null());

            let mut abs_sd = [0u64; 16];
            let mut sd_str_w: *mut u16 = std::ptr::null_mut();
            // SAFETY: Stack security descriptor initialized and formatted to SDDL while `dacl_buf` lives.
            let sddl = unsafe {
                assert_ne!(
                    InitializeSecurityDescriptor(abs_sd.as_mut_ptr().cast(), SDDL_REVISION_1),
                    0
                );
                assert_ne!(
                    SetSecurityDescriptorDacl(abs_sd.as_mut_ptr().cast(), 1, acl_ptr, 0),
                    0
                );
                assert_ne!(
                    ConvertSecurityDescriptorToStringSecurityDescriptorW(
                        abs_sd.as_mut_ptr().cast(),
                        SDDL_REVISION_1,
                        DACL_SECURITY_INFORMATION,
                        &mut sd_str_w,
                        std::ptr::null_mut(),
                    ),
                    0
                );
                let _sddl_guard = LocalAllocGuard(sd_str_w.cast());
                wide_z_to_string(sd_str_w)
            };
            assert!(
                sddl.contains(&expected_user_sid),
                "TokenDefaultDacl must include user SID ({expected_user_sid}): {sddl}"
            );
            assert!(
                !sddl.contains(";BA)") && !sddl.contains(";S-1-5-32-544)"),
                "TokenDefaultDacl must omit deny-only BUILTIN\\Administrators: {sddl}"
            );

            // 3. Verify integrity level is capped to Low (ReadOnly) or <= Medium (WorkspaceWrite).
            let rid = token_integrity_rid(tok.as_raw()).expect("integrity RID");
            if low_integrity {
                assert!(rid <= LOW_INTEGRITY_RID, "expected <= Low IL, got {rid:#x}");
            } else {
                assert!(rid <= MEDIUM_INTEGRITY_RID, "expected <= Medium IL, got {rid:#x}");
            }
        }
    }
}
