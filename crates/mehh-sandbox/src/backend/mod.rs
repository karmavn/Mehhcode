pub mod bwrap;
pub mod seatbelt;
#[cfg(windows)]
pub mod windows;

use crate::policy::SandboxPolicy;

/// How the cwd is exposed to a child. Derived once so backends agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CwdAccess {
    ReadOnly,
    Writable,
}

pub(crate) fn cwd_access(policy: SandboxPolicy) -> CwdAccess {
    match policy {
        SandboxPolicy::ReadOnly => CwdAccess::ReadOnly,
        // DangerFullAccess is short-circuited in wrap(); mapping it here keeps
        // this helper total without weakening either restricted policy.
        SandboxPolicy::WorkspaceWrite | SandboxPolicy::DangerFullAccess => CwdAccess::Writable,
    }
}
