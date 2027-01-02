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

        for sid_str in PRIVILEGED_BUILTIN_SIDS {
            assert!(
                !token_has_enabled_sid(tok.as_raw(), sid_str),
                "restricted token must not retain enabled privileged SID {sid_str}"
            );
        }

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
