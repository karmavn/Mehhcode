#![cfg(windows)]

use std::collections::BTreeMap;
use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle as StdOwnedHandle};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::policy::{SandboxPolicy, SandboxStatus};
use crate::prepare::{is_secret_env_entry, is_secret_env_key, PreparedSandbox, SandboxError, SandboxPlan};

type Bool = i32;
type Dword = u32;
type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
const INFINITE: Dword = 0xFFFF_FFFF;
const WAIT_OBJECT_0: Dword = 0;
const WAIT_TIMEOUT: Dword = 0x0000_0102;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
const PROC_THREAD_ATTRIBUTE_JOB_LIST: usize = 0x0002_000D;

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
const TOKEN_GROUPS: i32 = 2;
const TOKEN_OWNER: i32 = 4;
const TOKEN_DEFAULT_DACL: i32 = 6;
const TOKEN_INTEGRITY_LEVEL: Dword = 25;
const SE_GROUP_ENABLED: Dword = 0x0000_0004;
const SE_GROUP_INTEGRITY: Dword = 0x0000_0020;
const SE_GROUP_LOGON_ID: Dword = 0xC000_0000;
const LOW_INTEGRITY_RID: u32 = 0x1000;
const MEDIUM_INTEGRITY_RID: u32 = 0x2000;

const UOI_NAME: i32 = 2;
const SDDL_REVISION_1: Dword = 1;
const SE_FILE_OBJECT: u32 = 1;
const SE_WINDOW_OBJECT: u32 = 7;
const DACL_SECURITY_INFORMATION: Dword = 4;
const OWNER_SECURITY_INFORMATION: Dword = 1;
const PROTECTED_DACL_SECURITY_INFORMATION: Dword = 0x8000_0000;
const LABEL_SECURITY_INFORMATION: Dword = 0x0000_0010;
const READ_CONTROL: Dword = 0x0002_0000;
const WRITE_DAC: Dword = 0x0004_0000;
const WRITE_OWNER: Dword = 0x0008_0000;
const DELETE_ACCESS: Dword = 0x0001_0000;
const FILE_READ_ATTRIBUTES: Dword = 0x0000_0080;
const FILE_WRITE_DATA: Dword = 0x0000_0002;
const FILE_APPEND_DATA: Dword = 0x0000_0004;
const FILE_WRITE_EA: Dword = 0x0000_0010;
const FILE_DELETE_CHILD: Dword = 0x0000_0040;
const FILE_WRITE_ATTRIBUTES: Dword = 0x0000_0100;
const GENERIC_WRITE: Dword = 0x4000_0000;
const GENERIC_ALL_MASK: Dword = 0x1000_0000;
const FILE_ALL_ACCESS: Dword = 0x001F_01FF;
const FILE_GENERIC_WRITE: Dword = 0x0012_0116;
const CREATE_NEW: Dword = 1;
const FILE_ATTRIBUTE_DIRECTORY: Dword = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: Dword = 0x0000_0080;
const FILE_ATTRIBUTE_REPARSE_POINT: Dword = 0x0000_0400;
const FILE_FLAG_OPEN_REPARSE_POINT: Dword = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: Dword = 0x0200_0000;
const ACL_SIZE_INFORMATION_CLASS: i32 = 2;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const INHERIT_ONLY_ACE: u8 = 0x08;
const DIR_MODIFY_MASK: Dword = GENERIC_ALL_MASK
    | GENERIC_WRITE
    | DELETE_ACCESS
    | WRITE_DAC
    | WRITE_OWNER
    | FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_DELETE_CHILD
    | FILE_WRITE_ATTRIBUTES;
const SYSTEM_SID: &str = "S-1-5-18";
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
const GRANT_ACCESS: i32 = 1;
const TRUSTEE_IS_SID: i32 = 0;
const TRUSTEE_IS_UNKNOWN: i32 = 0;
const NO_INHERITANCE: Dword = 0;
const WINSTA_CHILD_ACCESS_MASK: Dword = 0x0002_032B;
const DESKTOP_CHILD_ACCESS_MASK: Dword = 0x0002_01FF;
const DESKTOP_ALL_ACCESS: Dword = 0x000F_01FF;

const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;
const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
const CREATE_NO_WINDOW: Dword = 0x0800_0000;

const GENERIC_READ: Dword = 0x8000_0000;
const FILE_SHARE_READ: Dword = 0x0000_0001;
const FILE_SHARE_WRITE: Dword = 0x0000_0002;
const FILE_SHARE_DELETE: Dword = 0x0000_0004;
const OPEN_EXISTING: Dword = 3;

const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;
const JOB_OBJECT_BASIC_UI_RESTRICTIONS: i32 = 4;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: Dword = 0x0000_0008;
const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: Dword = 0x0000_0400;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: Dword = 0x0000_0100;
const JOB_OBJECT_LIMIT_JOB_MEMORY: Dword = 0x0000_0200;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
const JOB_OBJECT_UILIMIT_READCLIPBOARD: Dword = 0x0000_0002;
const JOB_OBJECT_UILIMIT_WRITECLIPBOARD: Dword = 0x0000_0004;
const JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS: Dword = 0x0000_0008;
const JOB_OBJECT_UILIMIT_DISPLAYSETTINGS: Dword = 0x0000_0010;
const JOB_OBJECT_UILIMIT_DESKTOP: Dword = 0x0000_0040;
const JOB_OBJECT_UILIMIT_EXITWINDOWS: Dword = 0x0000_0080;
// Keep UILIMIT_HANDLES and UILIMIT_GLOBALATOMS unset because they block user32/conhost init (0xC0000142).
const JOB_OBJECT_NON_HANDLE_UI_RESTRICTIONS: Dword = JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
    | JOB_OBJECT_UILIMIT_DESKTOP
    | JOB_OBJECT_UILIMIT_EXITWINDOWS;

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
struct TokenGroupsHeader {
    group_count: Dword,
    groups: [SidAndAttributes; 1],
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
#[derive(Default)]
struct JobObjectBasicAccountingInformation {
    total_user_time: i64,
    total_kernel_time: i64,
    this_period_total_user_time: i64,
    this_period_total_kernel_time: i64,
    total_page_fault_count: Dword,
    total_processes: Dword,
    active_processes: Dword,
    total_terminated_processes: Dword,
}

#[repr(C)]
struct JobObjectBasicUiRestrictions {
    ui_restrictions_class: Dword,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct JobObjectBasicLimitInformation {
    pub(crate) per_process_user_time_limit: i64,
    pub(crate) per_job_user_time_limit: i64,
    pub(crate) limit_flags: Dword,
    pub(crate) minimum_working_set_size: usize,
    pub(crate) maximum_working_set_size: usize,
    pub(crate) active_process_limit: Dword,
    pub(crate) affinity: usize,
    pub(crate) priority_class: Dword,
    pub(crate) scheduling_class: Dword,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct IoCounters {
    pub(crate) read_operation_count: u64,
    pub(crate) write_operation_count: u64,
    pub(crate) other_operation_count: u64,
    pub(crate) read_transfer_count: u64,
    pub(crate) write_transfer_count: u64,
    pub(crate) other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct JobObjectExtendedLimitInformation {
    pub(crate) basic_limit_information: JobObjectBasicLimitInformation,
    pub(crate) io_info: IoCounters,
    pub(crate) process_memory_limit: usize,
    pub(crate) job_memory_limit: usize,
    pub(crate) peak_process_memory_used: usize,
    pub(crate) peak_job_memory_used: usize,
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
    fn CreateDirectoryW(
        lp_path_name: *const u16,
        lp_security_attributes: *mut SecurityAttributes,
    ) -> Bool;
    fn GetFileInformationByHandle(
        h_file: Handle,
        lp_file_information: *mut ByHandleFileInformation,
    ) -> Bool;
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
    fn QueryInformationJobObject(
        h_job: Handle,
        job_object_information_class: i32,
        lp_job_object_information: *mut c_void,
        cb_job_object_information_length: Dword,
        lp_return_length: *mut Dword,
    ) -> Bool;
    pub(crate) fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
    pub(crate) fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> Bool;
    pub(crate) fn OpenProcess(
        dw_desired_access: Dword,
        b_inherit_handle: Bool,
        dw_process_id: Dword,
    ) -> Handle;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: Dword) -> Dword;
    pub(crate) fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut Dword) -> Bool;
}

#[link(name = "user32")]
extern "system" {
    fn GetProcessWindowStation() -> Handle;
    fn OpenWindowStationW(
        lpsz_win_sta: *const u16,
        f_inherit: Bool,
        dw_desired_access: Dword,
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
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        security_descriptor: *mut c_void,
        requested_string_sd_revision: Dword,
        security_information: Dword,
        string_security_descriptor: *mut *mut u16,
        string_security_descriptor_len: *mut Dword,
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
    fn GetSecurityDescriptorSacl(
        p_security_descriptor: *mut c_void,
        lpb_sacl_present: *mut Bool,
        p_sacl: *mut *mut c_void,
        lpb_sacl_defaulted: *mut Bool,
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
    fn GetAclInformation(
        p_acl: *mut c_void,
        p_acl_information: *mut c_void,
        n_acl_information_length: Dword,
        dw_acl_information_class: i32,
    ) -> Bool;
    fn GetAce(p_acl: *mut c_void, dw_ace_index: Dword, p_ace: *mut *mut c_void) -> Bool;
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
            // SAFETY: `self.0` is an owned `HWINSTA` opened via `OpenWindowStationW` or `CreateWindowStationW`.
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

struct SandboxDesktopEntry {
    _desktop: DesktopGuard,
    desktop_name_wide: Vec<u16>,
}

struct SandboxDesktops {
    ro: SandboxDesktopEntry,
    rw: SandboxDesktopEntry,
    winsta_diag: Option<String>,
}

static SANDBOX_DESKTOPS: Mutex<Option<Arc<SandboxDesktops>>> = Mutex::new(None);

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

fn token_user_sid(token: Handle) -> Option<String> {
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
    sid_to_string(user_sid_ptr)
}

fn find_token_group<T>(
    token: Handle,
    mut pred: impl FnMut(*mut c_void, Dword) -> Option<T>,
) -> Option<T> {
    let mut needed: Dword = 0;
    // SAFETY: First query with null buffer asks for required `TOKEN_GROUPS` byte length.
    unsafe {
        GetTokenInformation(token, TOKEN_GROUPS, std::ptr::null_mut(), 0, &mut needed);
    }
    let groups_offset = std::mem::offset_of!(TokenGroupsHeader, groups);
    if (needed as usize) < groups_offset {
        return None;
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; words];
    let mut returned: Dword = 0;
    // SAFETY: `buf` is 8-byte aligned and sized at least `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_GROUPS,
            buf.as_mut_ptr().cast(),
            needed,
            &mut returned,
        )
    };
    if ok == 0 || (returned as usize) < groups_offset {
        return None;
    }
    // SAFETY: Header is initialized within `returned` bytes; bound `count` to buffer capacity before slicing.
    let count = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<Dword>()) } as usize;
    let max_entries = (returned as usize - groups_offset) / std::mem::size_of::<SidAndAttributes>();
    let bounded_count = count.min(max_entries);
    // SAFETY: Slice covers `bounded_count` aligned entries wholly inside `buf[groups_offset..returned]`.
    let groups = unsafe {
        let base = buf.as_ptr().cast::<u8>().add(groups_offset);
        std::slice::from_raw_parts(base.cast::<SidAndAttributes>(), bounded_count)
    };
    groups.iter().find_map(|g| pred(g.sid, g.attributes))
}

fn token_has_enabled_sid(token: Handle, target_sid: &str) -> bool {
    find_token_group(token, |sid, attributes| {
        ((attributes & SE_GROUP_ENABLED) != 0
            && sid_to_string(sid).is_some_and(|s| s.eq_ignore_ascii_case(target_sid)))
        .then_some(())
    })
    .is_some()
}

fn token_logon_sid(token: Handle) -> Option<String> {
    find_token_group(token, |sid, attributes| {
        ((attributes & SE_GROUP_LOGON_ID) == SE_GROUP_LOGON_ID).then(|| sid_to_string(sid))
    })
    .flatten()
}

fn current_token_sids() -> Option<(String, Option<String>)> {
    let mut cur_token_raw: Handle = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `cur_token_raw` receives an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut cur_token_raw) } == 0 {
        return None;
    }
    let cur_token = RawHandleGuard::new(cur_token_raw)?;
    let user_sid = token_user_sid(cur_token.as_raw())?;
    let logon_sid = token_logon_sid(cur_token.as_raw());
    Some((user_sid, logon_sid))
}

fn sid_string_to_alloc(sid_str: &str) -> Option<LocalAllocGuard> {
    let sid_w = to_wide_null(OsStr::new(sid_str));
    let mut sid_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: `sid_w` is NUL-terminated UTF-16 and `sid_ptr` receives a `LocalAlloc` SID.
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut sid_ptr) } == 0 || sid_ptr.is_null() {
        None
    } else {
        Some(LocalAllocGuard(sid_ptr))
    }
}

fn build_process_object_dacl_sddl(user_sid_str: &str, logon_sid_str: Option<&str>) -> String {
    match logon_sid_str {
        Some(logon) => format!("D:(A;;GA;;;{user_sid_str})(A;;GA;;;{logon})(A;;GA;;;SY)"),
        None => format!("D:(A;;GA;;;{user_sid_str})(A;;GA;;;SY)"),
    }
}

fn build_desktop_sddl(
    user_sid_str: &str,
    logon_sid_str: Option<&str>,
    integrity_sid: &str,
) -> String {
    match logon_sid_str {
        Some(logon) => format!(
            "D:(A;;0x{DESKTOP_CHILD_ACCESS_MASK:x};;;{user_sid_str})(A;;0x{DESKTOP_CHILD_ACCESS_MASK:x};;;{logon})(A;;0x{DESKTOP_ALL_ACCESS:x};;;SY)S:(ML;;NW;;;{integrity_sid})"
        ),
        None => format!(
            "D:(A;;0x{DESKTOP_CHILD_ACCESS_MASK:x};;;{user_sid_str})(A;;0x{DESKTOP_ALL_ACCESS:x};;;SY)S:(ML;;NW;;;{integrity_sid})"
        ),
    }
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

fn grant_winsta_access_for_sids(winsta: Handle, sid_strs: &[&str]) -> Option<String> {
    if sid_strs.is_empty() {
        return None;
    }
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
        return Some(format!("GetSecurityInfo(winsta DACL)={rc}"));
    }
    let _psd_guard = LocalAllocGuard(psd);
    // Preserve an unrestricted NULL DACL rather than replacing it with a partial DACL.
    if old_dacl.is_null() {
        return None;
    }

    let mut sid_guards = Vec::with_capacity(sid_strs.len());
    let mut eas = Vec::with_capacity(sid_strs.len());
    for sid_str in sid_strs {
        let Some(guard) = sid_string_to_alloc(sid_str) else {
            continue;
        };
        let sid_ptr = guard.0;
        sid_guards.push(guard);
        eas.push(ExplicitAccessW {
            grf_access_permissions: WINSTA_CHILD_ACCESS_MASK,
            grf_access_mode: GRANT_ACCESS,
            grf_inheritance: NO_INHERITANCE,
            trustee: TrusteeW {
                p_multiple_trustee: std::ptr::null_mut(),
                multiple_trustee_operation: 0,
                trustee_form: TRUSTEE_IS_SID,
                trustee_type: TRUSTEE_IS_UNKNOWN,
                ptstr_name: sid_ptr.cast(),
            },
        });
    }
    if eas.is_empty() {
        return Some("no valid SIDs to grant on service WindowStation".to_string());
    }

    let mut new_dacl: *mut c_void = std::ptr::null_mut();
    // SAFETY: `eas`, `sid_guards`, and `old_dacl` remain alive during `SetEntriesInAclW`; `new_dacl` uses `LocalAlloc`.
    let acl_rc =
        unsafe { SetEntriesInAclW(eas.len() as Dword, eas.as_ptr(), old_dacl, &mut new_dacl) };
    if acl_rc != 0 || new_dacl.is_null() {
        return Some(format!("SetEntriesInAclW={acl_rc}"));
    }
    let _acl_guard = LocalAllocGuard(new_dacl);
    // SAFETY: `winsta` and `new_dacl` remain valid for the synchronous `SetSecurityInfo` call.
    let set_rc = unsafe {
        SetSecurityInfo(
            winsta,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_dacl,
            std::ptr::null_mut(),
        )
    };
    (set_rc != 0).then(|| format!("SetSecurityInfo(winsta DACL)={set_rc}"))
}

fn sd_to_sddl(sd_ptr: *mut c_void, info: Dword) -> Option<String> {
    let mut str_w: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sd_ptr` is a valid security descriptor; `str_w` receives a `LocalAlloc` UTF-16 string.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd_ptr,
            SDDL_REVISION_1,
            info,
            &mut str_w,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || str_w.is_null() {
        return None;
    }
    let _str_guard = LocalAllocGuard(str_w.cast());
    Some(wide_z_to_string(str_w))
}

fn ensure_low_mandatory_label(winsta: Handle) -> Option<String> {
    let mut existing_psd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `winsta` is a valid `HWINSTA`; query existing mandatory label before mutating it.
    let query_rc = unsafe {
        GetSecurityInfo(
            winsta,
            SE_WINDOW_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut existing_psd,
        )
    };
    if query_rc == 0 && !existing_psd.is_null() {
        let _existing_guard = LocalAllocGuard(existing_psd);
        if let Some(sddl) = sd_to_sddl(existing_psd, LABEL_SECURITY_INFORMATION) {
            if sddl.contains("LW)") || sddl.contains("UN)") {
                return None;
            }
        }
    }

    let Some(sd) = sddl_to_security_descriptor("S:(ML;;NW;;;LW)") else {
        return Some("failed to parse Low mandatory label SDDL".to_string());
    };
    let mut sacl_present: Bool = 0;
    let mut sacl_ptr: *mut c_void = std::ptr::null_mut();
    let mut sacl_defaulted: Bool = 0;
    // SAFETY: `sd.0` is an initialized self-relative SD owned by `sd`.
    let ok = unsafe {
        GetSecurityDescriptorSacl(sd.0, &mut sacl_present, &mut sacl_ptr, &mut sacl_defaulted)
    };
    if ok == 0 || sacl_present == 0 || sacl_ptr.is_null() {
        return Some("GetSecurityDescriptorSacl(LW) failed".to_string());
    }
    // SAFETY: `winsta` and `sacl_ptr` (inside `sd`) remain valid for the synchronous `SetSecurityInfo` call.
    let rc = unsafe {
        SetSecurityInfo(
            winsta,
            SE_WINDOW_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            sacl_ptr,
        )
    };
    (rc != 0).then(|| format!("SetSecurityInfo(winsta label)={rc}"))
}

fn ensure_service_winsta_access(
    ws_name: &str,
    user_sid: &str,
    logon_sid: Option<&str>,
) -> Option<String> {
    // Never mutate interactive `WinSta0` DACL/SACL (`WinSta0` already grants LogonSID + Low label).
    if ws_name.eq_ignore_ascii_case("WinSta0") {
        return None;
    }
    let ws_name_w = to_wide_null(OsStr::new(ws_name));
    let mut can_relabel = true;
    // SAFETY: `ws_name_w` is NUL-terminated UTF-16 naming the caller's existing WindowStation.
    let mut ws_raw = unsafe {
        OpenWindowStationW(ws_name_w.as_ptr(), 0, READ_CONTROL | WRITE_DAC | WRITE_OWNER)
    };
    if ws_raw.is_null() {
        can_relabel = false;
        // SAFETY: Retry without `WRITE_OWNER` so DACL updates can still proceed when only `WRITE_DAC` is held.
        ws_raw = unsafe { OpenWindowStationW(ws_name_w.as_ptr(), 0, READ_CONTROL | WRITE_DAC) };
    }
    if ws_raw.is_null() {
        return Some(format!(
            "OpenWindowStationW({ws_name}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let ws_guard = WinStaGuard(ws_raw);
    let mut sids = vec![user_sid];
    if let Some(logon) = logon_sid {
        sids.push(logon);
    }
    let mut errs = Vec::new();
    if let Some(err) = grant_winsta_access_for_sids(ws_guard.0, &sids) {
        errs.push(err);
    }
    if can_relabel {
        if let Some(err) = ensure_low_mandatory_label(ws_guard.0) {
            errs.push(err);
        }
    }
    (!errs.is_empty()).then(|| errs.join("; "))
}

fn create_desktop_entry(
    ws_name: &str,
    dk_name: &str,
    sd: &LocalAllocGuard,
) -> Result<SandboxDesktopEntry, SandboxError> {
    let dk_name_w = to_wide_null(OsStr::new(dk_name));
    let mut dk_sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd.0,
        b_inherit_handle: 0,
    };
    // SAFETY: `dk_name_w` and `dk_sa` remain valid on the caller WindowStation for `CreateDesktopW`.
    let dk_raw = unsafe {
        CreateDesktopW(
            dk_name_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
            DESKTOP_ALL_ACCESS,
            &mut dk_sa,
        )
    };
    if dk_raw.is_null() {
        return Err(SandboxError::new(format!(
            "CreateDesktopW({ws_name}\\{dk_name}) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let full_name = format!("{ws_name}\\{dk_name}");
    Ok(SandboxDesktopEntry {
        _desktop: DesktopGuard(dk_raw),
        desktop_name_wide: to_wide_null(OsStr::new(&full_name)),
    })
}

fn create_sandbox_desktops_with_handles(
    suffix: &str,
) -> Result<(Handle, Handle, SandboxDesktops), SandboxError> {
    let (user_sid_str, logon_sid_str) = current_token_sids()
        .ok_or_else(|| SandboxError::new("Failed to resolve current token SIDs for sandbox desktop"))?;
    // SAFETY: Process-wide current WindowStation handle is valid and must NOT be closed.
    let orig_ws = unsafe { GetProcessWindowStation() };
    if orig_ws.is_null() {
        return Err(SandboxError::new(format!(
            "GetProcessWindowStation returned null: {}",
            std::io::Error::last_os_error()
        )));
    }
    let orig_name = query_user_object_name(orig_ws)
        .ok_or_else(|| SandboxError::new("Failed to query caller WindowStation name"))?;

    // Ensure non-interactive service WindowStations (`Service-0x0-...$`) allow restricted children
    // without touching process-global `SetProcessWindowStation` across parallel threads.
    let winsta_diag = ensure_service_winsta_access(&orig_name, &user_sid_str, logon_sid_str.as_deref());

    let ro_sddl = build_desktop_sddl(&user_sid_str, logon_sid_str.as_deref(), "LW");
    let rw_sddl = build_desktop_sddl(&user_sid_str, logon_sid_str.as_deref(), "ME");
    let ro_sd = sddl_to_security_descriptor(&ro_sddl)
        .ok_or_else(|| SandboxError::new("Failed to build RO sandbox desktop security descriptor"))?;
    let rw_sd = sddl_to_security_descriptor(&rw_sddl)
        .ok_or_else(|| SandboxError::new("Failed to build RW sandbox desktop security descriptor"))?;

    let ro_name = format!("mehh_sb_ro_{suffix}");
    let rw_name = format!("mehh_sb_rw_{suffix}");
    let append_diag = |err: SandboxError| -> SandboxError {
        if let Some(ref diag) = winsta_diag {
            SandboxError::new(format!("{err} (winsta setup: {diag})"))
        } else {
            err
        }
    };
    let ro = create_desktop_entry(&orig_name, &ro_name, &ro_sd).map_err(append_diag)?;
    let rw = create_desktop_entry(&orig_name, &rw_name, &rw_sd).map_err(append_diag)?;
    // SAFETY: WindowStation handle remains unchanged across `CreateDesktopW`.
    let after_ws = unsafe { GetProcessWindowStation() };
    Ok((orig_ws, after_ws, SandboxDesktops { ro, rw, winsta_diag }))
}

/// Allocates per-policy private desktops (Low-integrity for `ReadOnly`, Medium-integrity for
/// `WorkspaceWrite`) on the caller's WindowStation granting participant rights to both UserSID
/// and LogonSID, so `CreateRestrictedToken(..., LUA_TOKEN)` and `Low` integrity children
/// initializing `user32.dll` / `conhost.exe` do not hit `0xC0000142` (`STATUS_DLL_INIT_FAILED`).
/// Fails closed if either private desktop cannot be created (never falls back to parent desktop).
fn sandbox_desktop_wide(low_integrity: bool) -> Result<(Vec<u16>, Option<String>), SandboxError> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut guard = SANDBOX_DESKTOPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let desktops = if let Some(existing) = guard.as_ref() {
        Arc::clone(existing)
    } else {
        let nonce = RandomState::new().build_hasher().finish();
        let suffix = format!("{}_{nonce:016x}", std::process::id());
        let (_, _, created) = create_sandbox_desktops_with_handles(&suffix)?;
        let arc = Arc::new(created);
        *guard = Some(Arc::clone(&arc));
        arc
    };
    let entry = if low_integrity {
        &desktops.ro
    } else {
        &desktops.rw
    };
    Ok((entry.desktop_name_wide.clone(), desktops.winsta_diag.clone()))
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
    diagnostic_context: String,
}

impl WindowsSandboxedChild {
    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn status(&self) -> &SandboxStatus {
        &self.status
    }

    /// Non-secret Win32 launch context (WindowStation, desktop, integrity level) for early-exit diagnostics.
    pub fn diagnostic_context(&self) -> &str {
        &self.diagnostic_context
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

    fn wait_with_timeout_ms(&self, timeout_ms: Dword) -> Result<Option<u32>, SandboxError> {
        // SAFETY: `self.process` is a valid owned process handle.
        let wait_res = unsafe { WaitForSingleObject(self.process.as_raw(), timeout_ms) };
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
        if timeout_ms != INFINITE && wait_res == WAIT_TIMEOUT {
            return Ok(None);
        }
        Err(SandboxError::new(format!(
            "WaitForSingleObject failed (status {wait_res}): {}",
            std::io::Error::last_os_error()
        )))
    }

    /// Blocks until the child process exits and returns its exit code.
    pub fn wait_blocking(&self) -> Result<u32, SandboxError> {
        self.wait_with_timeout_ms(INFINITE)?
            .ok_or_else(|| SandboxError::new("WaitForSingleObject(INFINITE) returned timeout"))
    }

    /// Waits up to `timeout_ms` for the child process to exit (`Ok(None)` if still running).
    pub fn wait_timeout(&self, timeout_ms: u32) -> Result<Option<u32>, SandboxError> {
        self.wait_with_timeout_ms(timeout_ms)
    }

    /// Non-blocking exit poll (`Ok(Some(code))` if exited, `Ok(None)` if still running).
    pub fn try_wait(&self) -> Result<Option<u32>, SandboxError> {
        self.wait_with_timeout_ms(0)
    }

    /// Terminates the entire child process tree via its Job Object.
    pub fn terminate(&self) {
        // SAFETY: `self.job` is a valid owned Job Object handle.
        unsafe {
            TerminateJobObject(self.job.as_raw(), 1);
        }
    }

    /// Waits up to `timeout_ms` for all active processes in the Job Object to exit.
    pub fn wait_job_empty_timeout(&self, timeout_ms: u32) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
        loop {
            let mut acct = JobObjectBasicAccountingInformation::default();
            let mut returned: Dword = 0;
            // SAFETY: `self.job.as_raw()` is valid and `acct` matches `JobObjectBasicAccountingInformation`.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.job.as_raw(),
                    JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
                    (&mut acct as *mut JobObjectBasicAccountingInformation).cast(),
                    std::mem::size_of::<JobObjectBasicAccountingInformation>() as Dword,
                    &mut returned,
                )
            };
            if ok == 0 || acct.active_processes == 0 {
                return ok != 0;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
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
    const MAX_LEGACY_DIR_WIDE_CHARS: usize = 248;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    const VERBATIM_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if let Some(rest) = wide.strip_prefix(VERBATIM_PREFIX) {
        let is_unc = rest.len() >= 4
            && (rest[0] == b'U' as u16 || rest[0] == b'u' as u16)
            && (rest[1] == b'N' as u16 || rest[1] == b'n' as u16)
            && (rest[2] == b'C' as u16 || rest[2] == b'c' as u16)
            && rest[3] == b'\\' as u16;
        let stripped_len = if is_unc { 2 + (rest.len() - 4) } else { rest.len() };
        if stripped_len >= MAX_LEGACY_DIR_WIDE_CHARS {
            return std::borrow::Cow::Borrowed(path);
        }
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
    _handles: Vec<Handle>,
    _jobs: Box<[Handle; 1]>,
}

impl ProcThreadAttrListGuard {
    fn with_handles_and_job(handles: Vec<Handle>, job: Handle) -> Result<Self, SandboxError> {
        if handles.is_empty() {
            return Err(SandboxError::new(
                "PROC_THREAD_ATTRIBUTE_HANDLE_LIST requires at least one handle",
            ));
        }
        let mut size: usize = 0;
        // SAFETY: First query with null buffer measures required attribute-list byte size for 2 attributes.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut size);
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
            unsafe { InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 2, 0, &mut size) };
        if ok == 0 {
            return Err(SandboxError::new(format!(
                "InitializeProcThreadAttributeList failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let jobs = Box::new([job]);
        let mut guard = Self {
            buf,
            initialized: true,
            _handles: handles,
            _jobs: jobs,
        };
        // SAFETY: `guard.buf` is initialized; `_handles` lives on the heap inside `guard` through `Drop`.
        let ok_handles = unsafe {
            UpdateProcThreadAttribute(
                guard.buf.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                guard._handles.as_ptr().cast(),
                std::mem::size_of_val(guard._handles.as_slice()),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok_handles == 0 {
            return Err(SandboxError::new(format!(
                "UpdateProcThreadAttribute(HANDLE_LIST) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `guard.buf` is initialized; `_jobs` lives on the heap inside `guard` through `Drop`.
        let ok_job = unsafe {
            UpdateProcThreadAttribute(
                guard.buf.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                guard._jobs.as_ptr().cast(),
                std::mem::size_of_val(guard._jobs.as_slice()),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok_job == 0 {
            return Err(SandboxError::new(format!(
                "UpdateProcThreadAttribute(JOB_LIST) failed: {}",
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
    strip_inherited_proxy: bool,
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
        let val_str = v.to_string_lossy();
        if is_secret_env_entry(&key_str, &val_str)
            || (strip_inherited_proxy && crate::redact::is_proxy_env_key(&key_str))
        {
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
        if strip_inherited_proxy && crate::redact::is_proxy_env_key(k) {
            continue;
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

fn token_integrity_rid(token: Handle) -> Result<u32, SandboxError> {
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
        return Err(SandboxError::new(format!(
            "GetTokenInformation(TOKEN_INTEGRITY_LEVEL) size query failed: {}",
            std::io::Error::last_os_error()
        )));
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
        return Err(SandboxError::new(format!(
            "GetTokenInformation(TOKEN_INTEGRITY_LEVEL) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: Buffer starts with initialized `TokenMandatoryLabel` pointing into `buf`.
    let sid_ptr = unsafe { (*(buf.as_ptr().cast::<TokenMandatoryLabel>())).label.sid };
    let sid_str = sid_to_string(sid_ptr)
        .ok_or_else(|| SandboxError::new("Failed to convert token integrity SID to string"))?;
    let rid_str = sid_str
        .strip_prefix("S-1-16-")
        .ok_or_else(|| SandboxError::new(format!("Unexpected token integrity SID: {sid_str}")))?;
    rid_str
        .parse::<u32>()
        .map_err(|_| SandboxError::new(format!("Invalid token integrity RID in SID: {sid_str}")))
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
    let user_sid_str = token_user_sid(source_token)
        .ok_or_else(|| SandboxError::new("Failed to query current token user SID"))?;
    let user_sid_alloc = sid_string_to_alloc(&user_sid_str)
        .ok_or_else(|| SandboxError::new("Failed to convert current user SID"))?;

    let owner = TokenOwner {
        owner: user_sid_alloc.0,
    };
    // SAFETY: `owner` points to valid `TokenOwner` and `user_sid_alloc` stays alive through the call.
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
    drop(user_sid_alloc);

    let logon_sid_str = token_logon_sid(source_token);
    let sddl = build_process_object_dacl_sddl(&user_sid_str, logon_sid_str.as_deref());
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
        // Fallback inside contexts where `LUA_TOKEN` cannot be added twice: explicitly disable
        // `BUILTIN\Administrators` (`S-1-5-32-544`) so admin groups never remain enabled.
        let admin_sid = sid_string_to_alloc("S-1-5-32-544")
            .ok_or_else(|| SandboxError::new("Failed to build Administrators SID for restricted token fallback"))?;
        let sids_to_disable = [SidAndAttributes {
            sid: admin_sid.0,
            attributes: 0,
        }];
        // SAFETY: Same valid token handle, retrying with `DISABLE_MAX_PRIVILEGES` + `sids_to_disable`.
        ok_res = unsafe {
            CreateRestrictedToken(
                cur_token.as_raw(),
                DISABLE_MAX_PRIVILEGES,
                sids_to_disable.len() as Dword,
                sids_to_disable.as_ptr().cast(),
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
    if token_has_enabled_sid(restricted.as_raw(), "S-1-5-32-544") {
        return Err(SandboxError::new(
            "refusing sandbox: restricted token retained enabled BUILTIN\\Administrators SID",
        ));
    }

    set_token_owner_and_default_dacl(restricted.as_raw(), cur_token.as_raw())?;

    let cur_il = token_integrity_rid(cur_token.as_raw())?;
    let mut applied_low = false;
    if low_integrity {
        if cur_il > LOW_INTEGRITY_RID {
            set_token_integrity_level(restricted.as_raw(), "S-1-16-4096")?;
        }
        applied_low = true;
    } else if cur_il > MEDIUM_INTEGRITY_RID {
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
        ui_restrictions_class: JOB_OBJECT_NON_HANDLE_UI_RESTRICTIONS,
    };
    // SAFETY: `job.as_raw()` is valid and `ui` size matches `JobObjectBasicUiRestrictions`.
    let ok_ui = unsafe {
        SetInformationJobObject(
            job.as_raw(),
            JOB_OBJECT_BASIC_UI_RESTRICTIONS,
            (&ui as *const JobObjectBasicUiRestrictions).cast(),
            std::mem::size_of::<JobObjectBasicUiRestrictions>() as Dword,
        )
    };
    if ok_ui == 0 {
        return Err(SandboxError::new(format!(
            "SetInformationJobObject(BasicUiRestrictions) failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    Ok(job)
}

fn create_inheritable_pipe(
    child_is_read_end: bool,
    sd_ptr: *mut c_void,
) -> Result<(RawHandleGuard, StdOwnedHandle), SandboxError> {
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd_ptr,
        b_inherit_handle: 0,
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
    let (child_h, parent_h) = if child_is_read_end {
        (read_h, write_h)
    } else {
        (write_h, read_h)
    };
    let Some(child_guard) = RawHandleGuard::new(child_h) else {
        if !parent_h.is_null() && parent_h != INVALID_HANDLE_VALUE {
            // SAFETY: Clean up `parent_h` before returning on null `child_h`.
            unsafe { CloseHandle(parent_h) };
        }
        return Err(SandboxError::new("CreatePipe child handle null"));
    };
    if parent_h.is_null() || parent_h == INVALID_HANDLE_VALUE {
        return Err(SandboxError::new("CreatePipe parent handle null"));
    }
    // SAFETY: `parent_h` is a newly created valid OS handle with unique ownership.
    let parent_owned = unsafe { StdOwnedHandle::from_raw_handle(parent_h.cast()) };
    // Create non-inheritable and mark ONLY the child end inheritable to eliminate cross-thread race.
    // SAFETY: `child_guard` holds a valid newly created pipe handle.
    if unsafe { SetHandleInformation(child_guard.as_raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0
    {
        return Err(SandboxError::new(format!(
            "SetHandleInformation(child) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok((child_guard, parent_owned))
}

fn open_nul_stdin(sd_ptr: *mut c_void) -> Result<RawHandleGuard, SandboxError> {
    let nul_w = to_wide_null(OsStr::new("NUL"));
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd_ptr,
        b_inherit_handle: 0,
    };
    // SAFETY: `nul_w` is NUL-terminated UTF-16 and `sa` points to a valid stack struct.
    let raw = unsafe {
        CreateFileW(
            nul_w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &mut sa,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    let guard = RawHandleGuard::new(raw).ok_or_else(|| {
        SandboxError::new(format!(
            "CreateFileW(NUL) failed: {}",
            std::io::Error::last_os_error()
        ))
    })?;
    // SAFETY: `guard` holds a valid `NUL` file handle.
    if unsafe { SetHandleInformation(guard.as_raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(SandboxError::new(format!(
            "SetHandleInformation(NUL) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(guard)
}

/// Spawns a child process on Windows inside a restricted token (`DISABLE_MAX_PRIVILEGES | LUA_TOKEN`),
/// Low Integrity level (`S-1-16-4096`) for `ReadOnly`, an isolated private desktop on the caller's
/// WindowStation, and an atomic Job Object (`PROC_THREAD_ATTRIBUTE_JOB_LIST`, `KILL_ON_JOB_CLOSE`).
pub fn spawn_windows_sandboxed(
    program: &OsStr,
    args: &[OsString],
    plan: &SandboxPlan,
    prepared: &PreparedSandbox,
    options: &WindowsSpawnOptions,
) -> Result<WindowsSandboxedChild, SandboxError> {
    if plan.policy == SandboxPolicy::DangerFullAccess
        || plan.backend == crate::policy::SandboxBackendPreference::None
    {
        return Err(SandboxError::new(
            "spawn_windows_sandboxed requires an active sandbox policy and enabled backend",
        ));
    }
    if plan.effective_network_mode() == crate::policy::NetworkMode::Allowlist
        && plan.proxy_port.is_none()
    {
        return Err(SandboxError::proxy_failed(
            "allowlist network requires host loopback proxy port on Windows",
        ));
    }
    if plan.strict {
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

    let token_sids = current_token_sids();
    let pipe_sd = token_sids.as_ref().and_then(|(user_sid, logon_sid)| {
        let sddl = build_process_object_dacl_sddl(user_sid, logon_sid.as_deref());
        sddl_to_security_descriptor(&sddl)
    });
    let pipe_sd_ptr = pipe_sd.as_ref().map_or(std::ptr::null_mut(), |g| g.0);
    let (stdout_write, stdout_read) = create_inheritable_pipe(false, pipe_sd_ptr)?;
    let (stderr_write, stderr_read) = create_inheritable_pipe(false, pipe_sd_ptr)?;
    let (stdin_child_guard, stdin_parent_opt) = if options.stdin_pipe {
        let (r, w) = create_inheritable_pipe(true, pipe_sd_ptr)?;
        (r, Some(std::fs::File::from(w)))
    } else {
        (open_nul_stdin(pipe_sd_ptr)?, None)
    };
    drop(pipe_sd);

    let mut cmd_line = match options.raw_command_line {
        Some(ref raw) => to_wide_null(OsStr::new(raw)),
        None => build_windows_command_line(program, args),
    };
    let strip_inherited_proxy = plan.effective_network_mode() != crate::policy::NetworkMode::Full;
    let env_block =
        build_unicode_env_block(&plan.extra_env, &options.explicit_env, strip_inherited_proxy)?;
    let cwd_w = to_wide_null(effective_cwd.as_os_str());
    let (mut desktop_w, winsta_diag) = sandbox_desktop_wide(applied_low)?;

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
    let mut attr_list = ProcThreadAttrListGuard::with_handles_and_job(inherit_handles, job.as_raw())?;

    // SAFETY: `StartupInfoW` and `ProcessInformation` are C-layout structs zeroed before populating.
    let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<StartupInfoExW>() as Dword;
    si.lp_desktop = desktop_w.as_mut_ptr();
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

    let flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: All pointers (`token`, `cmd_line`, `desktop_w`, `env_block`, `cwd_w`, `si_ex`, `attr_list`,
    // `pi`) remain valid and properly terminated for the synchronous Win32 call; `attr_list` owns `_handles`
    // and `_jobs` until after `CreateProcessAsUserW` returns.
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
    let create_err = (ok == 0).then(std::io::Error::last_os_error);
    let diagnostic_context = format!(
        "winsta={} desktop={} child_il={} applied_low={} logon_sid={}{}",
        // SAFETY: Process-wide current WindowStation handle is valid for query and must NOT be closed.
        query_user_object_name(unsafe { GetProcessWindowStation() })
            .as_deref()
            .unwrap_or("<none>"),
        wide_slice_to_diag_string(&desktop_w),
        token_integrity_rid(token.as_raw())
            .ok()
            .map_or_else(|| "<unknown>".to_string(), |rid| format!("{rid:#x}")),
        applied_low,
        token_sids.as_ref().is_some_and(|(_, l)| l.is_some()),
        winsta_diag
            .as_deref()
            .map_or_else(String::new, |d| format!(" winsta_diag={d}")),
    );
    drop(desktop_w);
    drop(attr_list);
    if let Some(err) = create_err {
        return Err(SandboxError::new(format!(
            "CreateProcessAsUserW failed: {err} ({diagnostic_context})"
        )));
    }

    // Close parent copies of child-side pipe ends immediately so EOF is observed on exit.
    drop(stdout_write);
    drop(stderr_write);
    drop(stdin_child_guard);

    let process = RawHandleGuard::new(pi.h_process)
        .ok_or_else(|| SandboxError::new("CreateProcessAsUserW returned null process handle"))?;
    let _thread = RawHandleGuard::new(pi.h_thread)
        .ok_or_else(|| SandboxError::new("CreateProcessAsUserW returned null thread handle"))?;

    let limitation = if applied_low {
        "Windows restricted token (LUA + Low Integrity) + Job Object; user-owned files (.ssh/.aws/.env/auth.json) remain readable and network boundaries depend on host proxy"
    } else {
        "Windows restricted token (LUA) + Job Object active; user-owned files (.ssh/.aws/.env/auth.json) remain readable and full FS/net isolation requires Linux/macOS"
    };

    Ok(WindowsSandboxedChild {
        process,
        job,
        stdin: stdin_parent_opt,
        stdout: Some(std::fs::File::from(stdout_read)),
        stderr: Some(std::fs::File::from(stderr_read)),
        pid: pi.dw_process_id,
        status: SandboxStatus::partial("windows-restricted-token", limitation),
        diagnostic_context,
    })
}

fn wide_slice_to_diag_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len])
}

fn current_process_user_sid() -> std::io::Result<String> {
    let mut token: Handle = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `token` receives an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let Some(token_guard) = RawHandleGuard::new(token) else {
        return Err(std::io::Error::other("OpenProcessToken returned null handle"));
    };
    token_user_sid(token_guard.as_raw())
        .ok_or_else(|| std::io::Error::other("Failed to query current process user SID"))
}

/// Replaces a file's DACL with a protected DACL granting full access only to the current user.
///
/// The caller must explicitly open `file` with `WRITE_DAC` permission (not via
/// [`create_restricted_file`], which omits `WRITE_DAC`).
pub fn restrict_file_to_current_user(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    let user_sid = current_process_user_sid()?;
    let sid_alloc = sid_string_to_alloc(&user_sid)
        .ok_or_else(|| std::io::Error::other("Failed to allocate SID for current user"))?;
    let ea = ExplicitAccessW {
        grf_access_permissions: FILE_ALL_ACCESS,
        grf_access_mode: GRANT_ACCESS,
        grf_inheritance: NO_INHERITANCE,
        trustee: TrusteeW {
            p_multiple_trustee: std::ptr::null_mut(),
            multiple_trustee_operation: 0,
            trustee_form: TRUSTEE_IS_SID,
            trustee_type: TRUSTEE_IS_UNKNOWN,
            ptstr_name: sid_alloc.0.cast(),
        },
    };
    let mut new_dacl: *mut c_void = std::ptr::null_mut();
    // SAFETY: `ea` and `sid_alloc` remain valid across `SetEntriesInAclW`; `new_dacl` is `LocalAlloc` storage.
    let acl_rc = unsafe { SetEntriesInAclW(1, &ea, std::ptr::null_mut(), &mut new_dacl) };
    if acl_rc != 0 || new_dacl.is_null() {
        return Err(std::io::Error::from_raw_os_error(acl_rc as i32));
    }
    let _acl_guard = LocalAllocGuard(new_dacl);
    let raw_handle = file.as_raw_handle() as Handle;
    // SAFETY: `raw_handle` is a valid open Win32 file handle and `new_dacl` is a valid ACL.
    let set_rc = unsafe {
        SetSecurityInfo(
            raw_handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_dacl,
            std::ptr::null_mut(),
        )
    };
    if set_rc != 0 {
        return Err(std::io::Error::from_raw_os_error(set_rc as i32));
    }
    Ok(())
}

#[repr(C)]
struct FileTime {
    dw_low_date_time: Dword,
    dw_high_date_time: Dword,
}

#[repr(C)]
struct ByHandleFileInformation {
    dw_file_attributes: Dword,
    ft_creation_time: FileTime,
    ft_last_access_time: FileTime,
    ft_last_write_time: FileTime,
    dw_volume_serial_number: Dword,
    n_file_size_high: Dword,
    n_file_size_low: Dword,
    n_number_of_links: Dword,
    n_file_index_high: Dword,
    n_file_index_low: Dword,
}

#[repr(C)]
struct AclSizeInformation {
    ace_count: Dword,
    acl_bytes_in_use: Dword,
    acl_bytes_free: Dword,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AceHeader {
    ace_type: u8,
    ace_flags: u8,
    ace_size: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AccessAllowedAceHeader {
    header: AceHeader,
    mask: Dword,
    sid_start: Dword,
}

/// Atomically creates a new file at `path` restricted exclusively to the current user before any bytes are written.
/// Explicitly sets the owner to the current token user so elevated Administrator sessions match `verify_private_file_handle`.
pub fn create_restricted_file(path: &Path) -> std::io::Result<std::fs::File> {
    let user_sid = current_process_user_sid()?;
    let sd = sddl_to_security_descriptor(&format!("O:{user_sid}D:P(A;;FA;;;{user_sid})"))
        .ok_or_else(|| std::io::Error::other("Failed to build private file security descriptor"))?;
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd.0,
        b_inherit_handle: 0,
    };
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sa` stays valid for `CreateFileW`.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES,
            0,
            &mut sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` was just validated non-null and not `INVALID_HANDLE_VALUE`.
    let file = std::fs::File::from(unsafe { StdOwnedHandle::from_raw_handle(raw.cast()) });
    Ok(file)
}

/// Creates a new directory with a protected DACL granting full access only to the current user.
/// Does not modify ACLs of existing directories.
pub fn create_restricted_dir(path: &Path) -> std::io::Result<()> {
    let user_sid = current_process_user_sid()?;
    let sd = sddl_to_security_descriptor(&format!("O:{user_sid}D:P(A;OICI;FA;;;{user_sid})")).ok_or_else(|| {
        std::io::Error::other("Failed to build private directory security descriptor")
    })?;
    let mut sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as Dword,
        lp_security_descriptor: sd.0,
        b_inherit_handle: 0,
    };
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sa` remains alive for `CreateDirectoryW`.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &mut sa) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn query_file_info_by_handle(file: &std::fs::File) -> std::io::Result<ByHandleFileInformation> {
    use std::os::windows::io::AsRawHandle;

    // SAFETY: `ByHandleFileInformation` is a plain-old-data Win32 C struct where all-zero bits are valid.
    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a valid open handle and `info` is properly sized `ByHandleFileInformation`.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info)
}

/// Returns `(volume_serial, file_index)` for an open handle.
pub fn file_handle_identity(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    let info = query_file_info_by_handle(file)?;
    let file_index = (u64::from(info.n_file_index_high) << 32) | u64::from(info.n_file_index_low);
    Ok((u64::from(info.dw_volume_serial_number), file_index))
}

/// Opens an existing directory without following reparse points and verifies it is a real directory.
pub fn open_dir_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16; opens directory handle without following reparse points.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES | READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` was just validated non-null and not `INVALID_HANDLE_VALUE`.
    let file = std::fs::File::from(unsafe { StdOwnedHandle::from_raw_handle(raw.cast()) });
    let info = query_file_info_by_handle(&file)?;
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing directory reparse point",
        ));
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Expected a directory handle",
        ));
    }
    Ok(file)
}

/// Opens an existing regular file for reading without following reparse points.
pub fn open_file_nofollow_read(path: &Path) -> std::io::Result<std::fs::File> {
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16; opens file handle without following reparse points.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` was just validated non-null and not `INVALID_HANDLE_VALUE`.
    let file = std::fs::File::from(unsafe { StdOwnedHandle::from_raw_handle(raw.cast()) });
    let info = query_file_info_by_handle(&file)?;
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing file reparse point",
        ));
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Expected a regular file handle",
        ));
    }
    Ok(file)
}

fn inspect_handle_owner_and_dacl(
    file: &std::fs::File,
) -> std::io::Result<(String, *mut c_void, LocalAllocGuard)> {
    use std::os::windows::io::AsRawHandle;

    let mut owner_sid: *mut c_void = std::ptr::null_mut();
    let mut dacl: *mut c_void = std::ptr::null_mut();
    let mut psd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `file` is open with `READ_CONTROL`; `psd` owns `owner_sid` and `dacl` via `LocalAlloc`.
    let rc = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as Handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut psd,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc as i32));
    }
    let sd_guard = LocalAllocGuard(psd);
    if owner_sid.is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Object owner SID is missing",
        ));
    }
    let owner = sid_to_string(owner_sid).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Failed to decode object owner SID",
        )
    })?;
    if dacl.is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing object with NULL DACL",
        ));
    }
    Ok((owner, dacl, sd_guard))
}

fn is_trusted_dir_sid(sid: &str, user_sid: &str) -> bool {
    sid.eq_ignore_ascii_case(user_sid)
        || sid.eq_ignore_ascii_case(SYSTEM_SID)
        || sid.eq_ignore_ascii_case(ADMINISTRATORS_SID)
}

fn verify_dacl_aces(
    dacl: *mut c_void,
    mut check_allow: impl FnMut(Dword, &str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut info = AclSizeInformation {
        ace_count: 0,
        acl_bytes_in_use: 0,
        acl_bytes_free: 0,
    };
    // SAFETY: `dacl` is a non-null ACL returned by `GetSecurityInfo`.
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut AclSizeInformation).cast(),
            std::mem::size_of::<AclSizeInformation>() as Dword,
            ACL_SIZE_INFORMATION_CLASS,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }

    let sid_offset = std::mem::offset_of!(AccessAllowedAceHeader, sid_start);
    for idx in 0..info.ace_count {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `idx < info.ace_count` for valid `dacl`.
        if unsafe { GetAce(dacl, idx, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Failed to read ACE from DACL",
            ));
        }
        // SAFETY: `ace_ptr` points to a readable Win32 ACE header inside `dacl`.
        let hdr = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<AceHeader>()) };
        if (hdr.ace_flags & INHERIT_ONLY_ACE) != 0 {
            continue;
        }
        match hdr.ace_type {
            ACCESS_DENIED_ACE_TYPE => continue,
            ACCESS_ALLOWED_ACE_TYPE => {
                if usize::from(hdr.ace_size) < sid_offset + 8 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Malformed ACCESS_ALLOWED_ACE in DACL",
                    ));
                }
                // SAFETY: `ace_size >= sid_offset + 8` covers `mask` and minimum binary `SID`.
                let ace =
                    unsafe { std::ptr::read_unaligned(ace_ptr.cast::<AccessAllowedAceHeader>()) };
                // SAFETY: `sid_offset` points to the embedded binary `SID` inside the Win32 ACE.
                let sid_ptr = unsafe { ace_ptr.cast::<u8>().add(sid_offset).cast::<c_void>() };
                let sid = sid_to_string(sid_ptr).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Failed to decode ACE SID in DACL",
                    )
                })?;
                check_allow(ace.mask, &sid)?;
            }
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("Unsupported ACE type {} in DACL", hdr.ace_type),
                ));
            }
        }
    }
    Ok(())
}

/// Verifies on an open directory handle that it is not a reparse point, is owned by
/// current user / SYSTEM / Administrators, has a non-null DACL, and grants no modify
/// or replace rights to any other principal.
pub fn verify_private_dir_handle(dir: &std::fs::File) -> std::io::Result<()> {
    let info = query_file_info_by_handle(dir)?;
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill directory reparse point",
        ));
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Expected a directory handle",
        ));
    }
    let user_sid = current_process_user_sid()?;
    let (owner, dacl, _sd_guard) = inspect_handle_owner_and_dacl(dir)?;
    if !is_trusted_dir_sid(&owner, &user_sid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Refusing spill directory owned by untrusted SID {owner}"),
        ));
    }
    verify_dacl_aces(dacl, |mask, sid| {
        if (mask & DIR_MODIFY_MASK) != 0 && !is_trusted_dir_sid(sid, &user_sid) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing spill directory writable by untrusted SID {sid}"),
            ));
        }
        Ok(())
    })
}

/// Verifies on an open file handle that it is a regular non-reparse file owned exclusively
/// by the current user with a non-null DACL granting access only to the current user.
pub fn verify_private_file_handle(file: &std::fs::File) -> std::io::Result<()> {
    let info = query_file_info_by_handle(file)?;
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing spill file reparse point",
        ));
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Expected a regular file handle",
        ));
    }
    if info.n_number_of_links != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing hardlinked spill file",
        ));
    }
    let user_sid = current_process_user_sid()?;
    let (owner, dacl, _sd_guard) = inspect_handle_owner_and_dacl(file)?;
    if !owner.eq_ignore_ascii_case(&user_sid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Refusing spill file owned by {owner}"),
        ));
    }
    verify_dacl_aces(dacl, |_mask, sid| {
        if !sid.eq_ignore_ascii_case(&user_sid) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing spill file accessible to untrusted SID {sid}"),
            ));
        }
        Ok(())
    })
}

/// Reads the DACL of `path` formatted as an SDDL string.
pub fn file_dacl_sddl(path: &Path) -> std::io::Result<String> {
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16; opens an existing file with `READ_CONTROL | FILE_READ_ATTRIBUTES`
    // to refuse reparse points and inspect its DACL.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let Some(handle) = RawHandleGuard::new(raw) else {
        return Err(std::io::Error::last_os_error());
    };
    // SAFETY: `ByHandleFileInformation` is a plain-old-data Win32 C struct where all-zero bits are valid.
    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is open for `FILE_READ_ATTRIBUTES` and `info` is properly sized.
    if unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing reparse point in file_dacl_sddl",
        ));
    }
    let mut psd: *mut c_void = std::ptr::null_mut();
    // SAFETY: `handle` is open for `READ_CONTROL`; `psd` receives `LocalAlloc` security descriptor storage.
    let rc = unsafe {
        GetSecurityInfo(
            handle.as_raw(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut psd,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc as i32));
    }
    let _psd_guard = LocalAllocGuard(psd);
    sd_to_sddl(psd, DACL_SECURITY_INFORMATION)
        .ok_or_else(|| std::io::Error::other("Failed to format file DACL as SDDL"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fn EqualSid(p_sid1: *mut c_void, p_sid2: *mut c_void) -> Bool;
    }

    struct QueriedUserObjectSecurity {
        _sd: LocalAllocGuard,
        dacl: *mut c_void,
        sddl: String,
    }

    fn wide_slice_to_string(slice: &[u16]) -> String {
        wide_slice_to_diag_string(slice)
    }

    fn test_sd_to_sddl(sd_ptr: *mut c_void, info: Dword) -> String {
        sd_to_sddl(sd_ptr, info).expect("ConvertSecurityDescriptorToStringSecurityDescriptorW failed")
    }

    fn query_user_object_security(handle: Handle) -> QueriedUserObjectSecurity {
        let mut psd: *mut c_void = std::ptr::null_mut();
        let mut dacl: *mut c_void = std::ptr::null_mut();
        // SAFETY: `handle` is an open user object (`HWINSTA`/`HDESK`); `psd` uses `LocalFree` and owns `dacl`.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut psd,
            )
        };
        assert_eq!(rc, 0, "GetSecurityInfo failed with {rc}");
        let sd = LocalAllocGuard(psd);
        assert!(!dacl.is_null(), "GetSecurityInfo returned null DACL");
        let sddl = test_sd_to_sddl(sd.0, DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION);
        QueriedUserObjectSecurity {
            _sd: sd,
            dacl,
            sddl,
        }
    }

    fn for_each_allowed_ace(acl_ptr: *mut c_void, mut visitor: impl FnMut(Dword, *mut c_void)) {
        assert!(!acl_ptr.is_null(), "expected non-null PACL");
        let mut info = AclSizeInformation {
            ace_count: 0,
            acl_bytes_in_use: 0,
            acl_bytes_free: 0,
        };
        // SAFETY: `acl_ptr` is an initialized binary ACL; `info` matches `AclSizeInformation`.
        let ok = unsafe {
            GetAclInformation(
                acl_ptr,
                (&mut info as *mut AclSizeInformation).cast(),
                std::mem::size_of::<AclSizeInformation>() as Dword,
                ACL_SIZE_INFORMATION_CLASS,
            )
        };
        assert_ne!(ok, 0, "GetAclInformation failed");

        let sid_offset = std::mem::offset_of!(AccessAllowedAceHeader, sid_start);
        for idx in 0..info.ace_count {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `idx < info.ace_count` for valid `acl_ptr`.
            assert_ne!(unsafe { GetAce(acl_ptr, idx, &mut ace_ptr) }, 0, "GetAce failed");
            // SAFETY: `ace_ptr` points to a readable Win32 ACE header inside `acl_ptr`.
            let hdr = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<AceHeader>()) };
            if hdr.ace_type != ACCESS_ALLOWED_ACE_TYPE
                || (hdr.ace_flags & INHERIT_ONLY_ACE) != 0
                || usize::from(hdr.ace_size) < sid_offset + 8
            {
                continue;
            }
            // SAFETY: `ace_size >= sid_offset + 8` guarantees readable `mask` and minimum binary `SID`.
            let ace = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<AccessAllowedAceHeader>()) };
            // SAFETY: `sid_offset` points to the embedded binary `SID` inside the Win32 ACE.
            let ace_sid_ptr = unsafe { ace_ptr.cast::<u8>().add(sid_offset).cast::<c_void>() };
            visitor(ace.mask, ace_sid_ptr);
        }
    }

    fn acl_allowed_aces(acl_ptr: *mut c_void) -> Vec<(Dword, String)> {
        let mut out = Vec::new();
        for_each_allowed_ace(acl_ptr, |mask, ace_sid_ptr| {
            if let Some(sid_str) = sid_to_string(ace_sid_ptr) {
                out.push((mask, sid_str));
            }
        });
        out
    }

    fn dacl_allowed_masks_for_sid(acl_ptr: *mut c_void, sid_str: &str) -> Vec<Dword> {
        let target_sid = sid_string_to_alloc(sid_str).expect("valid SID string");
        let mut masks = Vec::new();
        for_each_allowed_ace(acl_ptr, |mask, ace_sid_ptr| {
            // SAFETY: Both `ace_sid_ptr` and `target_sid.0` are valid binary `SID`s.
            if unsafe { EqualSid(ace_sid_ptr, target_sid.0) } != 0 {
                masks.push(mask);
            }
        });
        masks
    }

    fn dacl_grants_sid(acl_ptr: *mut c_void, sid_str: &str, required_mask: Dword) -> bool {
        dacl_allowed_masks_for_sid(acl_ptr, sid_str)
            .into_iter()
            .any(|mask| (mask & required_mask) == required_mask || (mask & GENERIC_ALL_MASK) != 0)
    }

    fn dacl_has_allowed_sid(acl_ptr: *mut c_void, sid_str: &str) -> bool {
        !dacl_allowed_masks_for_sid(acl_ptr, sid_str).is_empty()
    }

    #[test]
    fn sddl_local_admin_alias_matches_numeric_rid_500_sid_via_acl() {
        let sd = sddl_to_security_descriptor("D:(A;;GA;;;LA)")
            .expect("D:(A;;GA;;;LA) security descriptor");
        let mut dacl_present: Bool = 0;
        let mut dacl: *mut c_void = std::ptr::null_mut();
        let mut dacl_defaulted: Bool = 0;
        // SAFETY: `sd.0` is a valid security descriptor owned by `sd`.
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(sd.0, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
            },
            0
        );
        assert_ne!(dacl_present, 0);
        let aces = acl_allowed_aces(dacl);
        assert_eq!(aces.len(), 1);
        let (_, ref numeric_la_sid) = aces[0];
        assert!(
            numeric_la_sid.ends_with("-500"),
            "expected -500 SID for LA, got {numeric_la_sid}"
        );
        let sddl = test_sd_to_sddl(sd.0, DACL_SECURITY_INFORMATION);
        assert!(sddl.contains(";LA)"), "expected SDDL LA alias: {sddl}");
        assert!(
            !sddl.contains(numeric_la_sid),
            "SDDL string replaces -500 with LA alias so raw substring match fails: {sddl}"
        );
        assert!(dacl_grants_sid(dacl, numeric_la_sid, GENERIC_ALL_MASK));
    }

    #[test]
    fn sandbox_desktop_isolates_policies_and_preserves_caller_window_station() {
        let suffix = format!("test_{}", std::process::id());
        // SAFETY: Process-wide current WindowStation handle is valid for query and must NOT be closed.
        let orig_ws_name = query_user_object_name(unsafe { GetProcessWindowStation() })
            .expect("caller WindowStation name");
        let (user_sid, logon_sid) = current_token_sids().expect("current token SIDs");

        let (before_ws, after_ws, desktops) = create_sandbox_desktops_with_handles(&suffix)
            .expect("isolated sandbox desktops should initialize");
        assert_eq!(
            before_ws, after_ws,
            "caller process WindowStation must be preserved after initializing sandbox desktops"
        );

        let ro_entry = &desktops.ro;
        let rw_entry = &desktops.rw;
        let ro_name = wide_slice_to_string(&ro_entry.desktop_name_wide);
        let rw_name = wide_slice_to_string(&rw_entry.desktop_name_wide);
        assert_eq!(
            ro_name,
            format!("{orig_ws_name}\\mehh_sb_ro_{suffix}"),
            "RO desktop must live on caller WindowStation without process-wide switch"
        );
        assert_eq!(
            rw_name,
            format!("{orig_ws_name}\\mehh_sb_rw_{suffix}"),
            "RW desktop must live on caller WindowStation without process-wide switch"
        );

        let ro_sec = query_user_object_security(ro_entry._desktop.0);
        let rw_sec = query_user_object_security(rw_entry._desktop.0);
        assert!(
            dacl_grants_sid(ro_sec.dacl, &user_sid, DESKTOP_CHILD_ACCESS_MASK),
            "RO desktop must grant 0x{DESKTOP_CHILD_ACCESS_MASK:x} participant rights to user SID ({user_sid}): {}",
            ro_sec.sddl
        );
        assert!(
            dacl_grants_sid(rw_sec.dacl, &user_sid, DESKTOP_CHILD_ACCESS_MASK),
            "RW desktop must grant 0x{DESKTOP_CHILD_ACCESS_MASK:x} participant rights to user SID ({user_sid}): {}",
            rw_sec.sddl
        );
        if let Some(ref logon) = logon_sid {
            assert!(
                dacl_grants_sid(ro_sec.dacl, logon, DESKTOP_CHILD_ACCESS_MASK),
                "RO desktop DACL must grant 0x{DESKTOP_CHILD_ACCESS_MASK:x} to LogonSID ({logon}): {}",
                ro_sec.sddl
            );
            assert!(
                dacl_grants_sid(rw_sec.dacl, logon, DESKTOP_CHILD_ACCESS_MASK),
                "RW desktop DACL must grant 0x{DESKTOP_CHILD_ACCESS_MASK:x} to LogonSID ({logon}): {}",
                rw_sec.sddl
            );
        }
        assert!(
            ro_sec.sddl.contains("LW)"),
            "RO desktop must carry Low integrity label: {}",
            ro_sec.sddl
        );
        assert!(
            rw_sec.sddl.contains("ME)"),
            "RW desktop must carry Medium integrity label: {}",
            rw_sec.sddl
        );

        let (cached_ro_wide, _) =
            sandbox_desktop_wide(true).expect("cached RO desktop should initialize");
        let (cached_rw_wide, _) =
            sandbox_desktop_wide(false).expect("cached RW desktop should initialize");
        let cached_ro = wide_slice_to_string(&cached_ro_wide);
        let cached_rw = wide_slice_to_string(&cached_rw_wide);
        assert_ne!(cached_ro, cached_rw);
    }

    #[test]
    fn spawn_windows_sandboxed_assigns_job_with_non_handle_ui_restrictions_and_runs_concurrently() {
        use std::io::Read;

        const JOB_OBJECT_BASIC_UI_RESTRICTIONS: i32 = 4;
        const JOB_OBJECT_UILIMIT_HANDLES: Dword = 0x0000_0001;
        const JOB_OBJECT_UILIMIT_GLOBALATOMS: Dword = 0x0000_0020;

        #[repr(C)]
        struct JobObjectBasicUiRestrictions {
            ui_restrictions_class: Dword,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn IsProcessInJob(
                process_handle: Handle,
                job_handle: Handle,
                result: *mut Bool,
            ) -> Bool;
            fn QueryInformationJobObject(
                h_job: Handle,
                job_object_information_class: i32,
                lp_job_object_information: *mut c_void,
                cb_job_object_information_length: Dword,
                lp_return_length: *mut Dword,
            ) -> Bool;
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("mehh_win_sb_job_{}_{}", std::process::id(), nonce));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = SandboxPlan::new(SandboxPolicy::WorkspaceWrite, dir.clone());
        let prep = plan.prepare().unwrap();

        let mut child = spawn_windows_sandboxed(
            OsStr::new("cmd.exe"),
            &[OsString::from("/c"), OsString::from("echo job-ok")],
            &plan,
            &prep,
            &WindowsSpawnOptions::default(),
        )
        .expect("cmd.exe spawn must succeed");

        let mut in_job: Bool = 0;
        // SAFETY: Valid process and job handles held by `child`.
        assert_ne!(
            unsafe { IsProcessInJob(child.process.as_raw(), child.job.as_raw(), &mut in_job) },
            0
        );
        assert_ne!(in_job, 0, "sandboxed child must be inside Job Object");

        let mut ui = JobObjectBasicUiRestrictions {
            ui_restrictions_class: u32::MAX,
        };
        let mut ret: Dword = 0;
        // SAFETY: Valid job handle and matching C-layout struct.
        assert_ne!(
            unsafe {
                QueryInformationJobObject(
                    child.job.as_raw(),
                    JOB_OBJECT_BASIC_UI_RESTRICTIONS,
                    (&mut ui as *mut JobObjectBasicUiRestrictions).cast(),
                    std::mem::size_of::<JobObjectBasicUiRestrictions>() as Dword,
                    &mut ret,
                )
            },
            0
        );
        const EXPECTED_UI_RESTRICTIONS: Dword = 0x0000_0002 // READCLIPBOARD
            | 0x0000_0004 // WRITECLIPBOARD
            | 0x0000_0008 // SYSTEMPARAMETERS
            | 0x0000_0010 // DISPLAYSETTINGS
            | 0x0000_0040 // DESKTOP
            | 0x0000_0080; // EXITWINDOWS
        assert_eq!(
            ui.ui_restrictions_class, EXPECTED_UI_RESTRICTIONS,
            "Job Object must enforce clipboard/desktop/display/system-param/exit UI restrictions without HANDLES/GLOBALATOMS"
        );
        assert_eq!(
            ui.ui_restrictions_class & (JOB_OBJECT_UILIMIT_HANDLES | JOB_OBJECT_UILIMIT_GLOBALATOMS),
            0,
            "UILIMIT_HANDLES and UILIMIT_GLOBALATOMS must stay clear so user32/conhost init does not hit 0xC0000142"
        );
        let mut out = String::new();
        child.take_stdout().unwrap().read_to_string(&mut out).unwrap();
        assert_eq!(child.wait_blocking().unwrap(), 0);
        assert!(out.contains("job-ok"), "out={out}");

        // Parallel PowerShell stress across ReadOnly, WorkspaceWrite, and stdin_pipe=true.
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (policy, stdin_pipe) in [
                (SandboxPolicy::WorkspaceWrite, false),
                (SandboxPolicy::WorkspaceWrite, true),
                (SandboxPolicy::ReadOnly, false),
                (SandboxPolicy::WorkspaceWrite, false),
            ] {
                let dir_ref = &dir;
                handles.push(s.spawn(move || {
                    let p = SandboxPlan::new(policy, dir_ref.clone());
                    let pr = p.prepare().unwrap();
                    let opts = WindowsSpawnOptions {
                        stdin_pipe,
                        ..Default::default()
                    };
                    let mut c = spawn_windows_sandboxed(
                        OsStr::new("powershell.exe"),
                        &[
                            OsString::from("-NoProfile"),
                            OsString::from("-NonInteractive"),
                            OsString::from("-Command"),
                            OsString::from("Write-Output 'ps-parallel-ok'"),
                        ],
                        &p,
                        &pr,
                        &opts,
                    )
                    .expect("parallel powershell spawn must succeed");
                    drop(c.take_stdin());
                    let mut stdout = String::new();
                    let mut stderr = String::new();
                    c.take_stdout().unwrap().read_to_string(&mut stdout).unwrap();
                    c.take_stderr().unwrap().read_to_string(&mut stderr).unwrap();
                    let code = c.wait_blocking().unwrap();
                    assert_eq!(code, 0, "policy={policy:?} stdin_pipe={stdin_pipe} stderr={stderr}");
                    assert!(stdout.contains("ps-parallel-ok"), "stdout={stdout}");
                }));
            }
            for h in handles {
                h.join().expect("parallel spawn thread panicked");
            }
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_winsta_dacl_and_label_grants_user_and_logon_sid() {
        #[link(name = "user32")]
        extern "system" {
            fn CreateWindowStationW(
                lpwinsta: *const u16,
                dw_flags: Dword,
                dw_desired_access: Dword,
                lpsa: *mut SecurityAttributes,
            ) -> Handle;
        }
        let mut has_write_owner = true;
        // SAFETY: Create/open the caller's service WindowStation without switching process WindowStation.
        let mut ws_raw = unsafe {
            CreateWindowStationW(
                std::ptr::null(),
                0,
                WINSTA_CHILD_ACCESS_MASK | WRITE_DAC | WRITE_OWNER,
                std::ptr::null_mut(),
            )
        };
        if ws_raw.is_null() {
            has_write_owner = false;
            // SAFETY: Non-elevated service accounts may hold `WRITE_DAC` without `WRITE_OWNER`.
            ws_raw = unsafe {
                CreateWindowStationW(
                    std::ptr::null(),
                    0,
                    WINSTA_CHILD_ACCESS_MASK | WRITE_DAC,
                    std::ptr::null_mut(),
                )
            };
        }
        if ws_raw.is_null() {
            return;
        }
        let _ws_guard = WinStaGuard(ws_raw);
        let ws_name = query_user_object_name(ws_raw).expect("service WindowStation name");
        if ws_name.eq_ignore_ascii_case("WinSta0") {
            return;
        }
        let (user_sid, logon_sid) = current_token_sids().expect("current token SIDs");
        let diag = ensure_service_winsta_access(&ws_name, &user_sid, logon_sid.as_deref());
        assert_eq!(diag, None, "service WindowStation DACL/label setup must succeed cleanly");
        let ws_sec = query_user_object_security(ws_raw);
        assert!(
            dacl_grants_sid(ws_sec.dacl, &user_sid, WINSTA_CHILD_ACCESS_MASK),
            "service WindowStation DACL must grant access to user SID ({user_sid}): {}",
            ws_sec.sddl
        );
        if let Some(ref logon) = logon_sid {
            assert!(
                dacl_grants_sid(ws_sec.dacl, logon, WINSTA_CHILD_ACCESS_MASK),
                "service WindowStation DACL must grant access to LogonSID ({logon}): {}",
                ws_sec.sddl
            );
        }
        if has_write_owner {
            assert!(
                ws_sec.sddl.contains("LW)"),
                "service WindowStation must carry Low integrity mandatory label: {}",
                ws_sec.sddl
            );
        }
    }

    #[test]
    fn restricted_token_sets_user_owner_non_admin_default_dacl_and_caps_integrity() {
        let (expected_user_sid, expected_logon_sid) =
            current_token_sids().expect("current token SIDs");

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
                test_sd_to_sddl(abs_sd.as_mut_ptr().cast(), DACL_SECURITY_INFORMATION)
            };
            assert!(
                dacl_grants_sid(acl_ptr, &expected_user_sid, GENERIC_ALL_MASK),
                "TokenDefaultDacl must include user SID ({expected_user_sid}): {sddl}"
            );
            if let Some(ref logon_sid) = expected_logon_sid {
                assert!(
                    dacl_grants_sid(acl_ptr, logon_sid, GENERIC_ALL_MASK),
                    "TokenDefaultDacl must include LogonSID ({logon_sid}): {sddl}"
                );
            }
            assert!(
                !dacl_has_allowed_sid(acl_ptr, "S-1-5-32-544"),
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

    #[test]
    fn strip_verbatim_cwd_preserves_long_paths_and_strips_short_paths() {
        let short = Path::new(r"\\?\C:\work\repo");
        assert_eq!(strip_verbatim_cwd(short).as_ref(), Path::new(r"C:\work\repo"));

        let long_seg = "a".repeat(250);
        let long_str = format!(r"\\?\C:\{long_seg}");
        let long = Path::new(&long_str);
        assert_eq!(strip_verbatim_cwd(long).as_ref(), long);
    }

    #[test]
    fn build_unicode_env_block_strips_proxy_keys_from_explicit_env() {
        let explicit = vec![
            ("HTTP_PROXY".to_string(), "http://evil.example:3128".to_string()),
            ("https_proxy".to_string(), "http://evil.example:3129".to_string()),
            ("ALL_PROXY".to_string(), "socks5://evil.example:1080".to_string()),
            ("NO_PROXY".to_string(), "*".to_string()),
            ("FTP_PROXY".to_string(), "http://evil.example:2121".to_string()),
            ("CGI_HTTP_PROXY".to_string(), "http://evil.example:8080".to_string()),
            ("MEHH_KEEP_EXPLICIT".to_string(), "kept".to_string()),
        ];

        let stripped_block = build_unicode_env_block(&[], &explicit, true).unwrap();
        let stripped = String::from_utf16_lossy(&stripped_block);
        for forbidden in [
            "HTTP_PROXY=",
            "https_proxy=",
            "ALL_PROXY=",
            "NO_PROXY=",
            "FTP_PROXY=",
            "CGI_HTTP_PROXY=",
        ] {
            assert!(
                !stripped.split('\0').any(|entry| entry.starts_with(forbidden)),
                "explicit proxy entry {forbidden:?} must be stripped when strip_inherited_proxy=true"
            );
        }
        assert!(
            stripped.contains("MEHH_KEEP_EXPLICIT=kept\0"),
            "non-proxy explicit env entry must be preserved"
        );

        let kept_block = build_unicode_env_block(&[], &explicit, false).unwrap();
        let kept = String::from_utf16_lossy(&kept_block);
        assert!(kept.contains("HTTP_PROXY=http://evil.example:3128\0"));
        assert!(kept.contains("https_proxy=http://evil.example:3129\0"));
        assert!(kept.contains("ALL_PROXY=socks5://evil.example:1080\0"));
        assert!(kept.contains("NO_PROXY=*\0"));
        assert!(kept.contains("FTP_PROXY=http://evil.example:2121\0"));
        assert!(kept.contains("CGI_HTTP_PROXY=http://evil.example:8080\0"));
    }
}
