//! Per-user pipe naming, the pipe's security descriptor, and verification of
//! the user behind a pipe server.
//!
//! # How the client decides to trust a pipe server
//!
//! Before anything is written, [`verify_pipe_server`] checks, in this order:
//!
//! 1. **Pipe owner** (`GetSecurityInfo` on the connected handle): must be the
//!    current user's SID. Our server sets it explicitly (`O:<sid>` in the
//!    SDDL), so it holds even when the engine runs elevated (whose default
//!    owner would be `Administrators`). Another user cannot assign our SID as
//!    owner without `SeRestorePrivilege`, i.e. without already being an admin.
//!    This check binds to the pipe *object*, so it is immune to pid reuse and
//!    to handle passing.
//! 2. **Pipe mandatory label**: must be at least Medium (no label counts as
//!    the implicit Medium). Objects created by a Low / AppContainer process
//!    get the creator's (lower) label automatically, and raising it needs
//!    `SeRelabelPrivilege`, so a low-integrity squatter of the same user is
//!    refused.
//! 3. **Server process token** (`GetNamedPipeServerProcessId`, defence in
//!    depth): if the token can be read, its user must be ours and its
//!    integrity level at least Medium. If reading it is *denied* (a
//!    non-elevated client cannot open an elevated engine's token), the
//!    server is accepted on the strength of checks 1 and 2, which are the
//!    authoritative ones. Any other failure is refused.
//!
//! Every failure maps to [`IpcError::UntrustedServer`] (fail closed).

use std::ffi::c_void;

use windows::Win32::Foundation::{
    CloseHandle, E_UNEXPECTED, ERROR_ACCESS_DENIED, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    ACE_HEADER, ACL, EqualSid, GetAce, GetSecurityDescriptorOwner, GetSecurityDescriptorSacl,
    GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    IsValidSid, LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_MANDATORY_LABEL_AUTHORITY, SYSTEM_MANDATORY_LABEL_ACE,
    TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel,
    TokenUser,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::{BOOL, HSTRING, PWSTR};

use crate::error::{IpcError, Result};

/// `SYSTEM_MANDATORY_LABEL_ACE_TYPE` (winnt.h).
const LABEL_ACE_TYPE: u8 = 0x11;
/// `INHERIT_ONLY_ACE` (winnt.h): the ACE does not apply to the object itself.
const INHERIT_ONLY_ACE: u8 = 0x08;
/// `SECURITY_MANDATORY_MEDIUM_RID` (winnt.h).
const MEDIUM_INTEGRITY_RID: u32 = 0x2000;

fn os(context: &str, e: windows::core::Error) -> IpcError {
    IpcError::Os(format!("{context}: {e}"))
}

fn untrusted(message: impl Into<String>) -> IpcError {
    IpcError::UntrustedServer(message.into())
}

/// Name of the engine pipe for a given user SID string.
pub fn pipe_name_for_sid(sid: &str) -> String {
    format!(r"\\.\pipe\2LogIt.engine.{sid}")
}

/// Name of the engine pipe for the user running this process.
pub fn pipe_name_for_current_user() -> Result<String> {
    Ok(pipe_name_for_sid(&current_user_sid_string()?))
}

/// A kernel handle closed on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful Open* call, is owned
        // exclusively by this value and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// A security descriptor allocated by the system with `LocalAlloc`; freed
/// with `LocalFree` on drop.
struct LocalSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalSecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetSecurityInfo or ConvertStringSecurity...
        // via LocalAlloc; freed exactly once.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

/// # Safety
/// `process` must be a valid process handle with at least
/// `PROCESS_QUERY_LIMITED_INFORMATION` access.
unsafe fn open_token(process: HANDLE) -> windows::core::Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: per the function contract; the token is closed by OwnedHandle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    Ok(OwnedHandle(token))
}

/// Two-call `GetTokenInformation` into an 8-byte aligned buffer of at least
/// `min_size` bytes.
fn query_token(
    token: &OwnedHandle,
    class: TOKEN_INFORMATION_CLASS,
    min_size: usize,
) -> windows::core::Result<Vec<u64>> {
    // SAFETY: two-call protocol with a buffer of the reported size; the token
    // handle is valid for the lifetime of `token`.
    unsafe {
        let mut needed = 0u32;
        // Expected to fail with ERROR_INSUFFICIENT_BUFFER and report the size.
        let _ = GetTokenInformation(token.0, class, None, 0, &mut needed);
        if (needed as usize) < min_size {
            return Err(windows::core::Error::new(
                E_UNEXPECTED,
                format!("GetTokenInformation reported an implausible size ({needed})"),
            ));
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        GetTokenInformation(
            token.0,
            class,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )?;
        Ok(buf)
    }
}

/// The user SID of a process token (`TokenUser`), in an owned buffer.
pub(crate) struct TokenUserSid {
    // u64 backing store keeps TOKEN_USER suitably aligned.
    buf: Vec<u64>,
}

impl TokenUserSid {
    /// The user of the current process.
    pub(crate) fn current_process() -> Result<Self> {
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no close.
        let token =
            unsafe { open_token(GetCurrentProcess()) }.map_err(|e| os("OpenProcessToken", e))?;
        Self::of_token(&token).map_err(|e| os("GetTokenInformation(TokenUser)", e))
    }

    fn of_token(token: &OwnedHandle) -> windows::core::Result<Self> {
        let buf = query_token(token, TokenUser, std::mem::size_of::<TOKEN_USER>())?;
        Ok(Self { buf })
    }

    /// Pointer to the SID inside the owned buffer; valid while `self` lives.
    fn psid(&self) -> PSID {
        // SAFETY: buf holds a TOKEN_USER filled in by GetTokenInformation.
        unsafe { (*self.buf.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// True if both tokens belong to the same user (binary SID comparison).
    pub(crate) fn same_user_as(&self, other: &TokenUserSid) -> bool {
        sids_equal(self.psid(), other.psid())
    }

    /// String form, e.g. `S-1-5-21-...-1001`.
    pub(crate) fn to_sid_string(&self) -> Result<String> {
        // SAFETY: psid() is a valid SID; the returned string is freed with
        // LocalFree as required by ConvertSidToStringSidW.
        unsafe {
            let mut raw = PWSTR::null();
            ConvertSidToStringSidW(self.psid(), &mut raw)
                .map_err(|e| os("ConvertSidToStringSidW", e))?;
            let result = raw.to_string();
            let _ = LocalFree(Some(HLOCAL(raw.0.cast())));
            result.map_err(|e| IpcError::Os(format!("SID is not valid UTF-16: {e}")))
        }
    }
}

/// Who a process runs as, read from its *process token* (not from the owner
/// of anything it created).
struct ProcessIdentity {
    user: TokenUserSid,
    /// RID of the token's mandatory label, e.g. `0x2000` for Medium.
    integrity_rid: u32,
}

impl ProcessIdentity {
    /// The identity of the process with id `pid`. The raw Windows error is
    /// kept so callers can tell "access denied" from other failures.
    fn of_process(pid: u32) -> windows::core::Result<Self> {
        // SAFETY: the handles are closed by OwnedHandle; the label buffer
        // holds a TOKEN_MANDATORY_LABEL filled in by GetTokenInformation and
        // outlives the SID read from it.
        unsafe {
            let process = OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
            let token = open_token(process.0)?;
            let user = TokenUserSid::of_token(&token)?;
            let label = query_token(
                &token,
                TokenIntegrityLevel,
                std::mem::size_of::<TOKEN_MANDATORY_LABEL>(),
            )?;
            let label_sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let integrity_rid = integrity_rid(label_sid).ok_or_else(|| {
                windows::core::Error::new(E_UNEXPECTED, "token has no valid integrity label")
            })?;
            Ok(Self {
                user,
                integrity_rid,
            })
        }
    }
}

/// Binary SID comparison. Invalid SIDs never compare equal.
fn sids_equal(a: PSID, b: PSID) -> bool {
    if a.0.is_null() || b.0.is_null() {
        return false;
    }
    // SAFETY: EqualSid only reads the two SIDs; callers pass SIDs that live
    // for the duration of the call.
    unsafe { EqualSid(a, b).is_ok() }
}

/// The integrity RID of a mandatory label SID (`S-1-16-<rid>`), or `None` if
/// `sid` is not a valid label SID.
fn integrity_rid(sid: PSID) -> Option<u32> {
    if sid.0.is_null() {
        return None;
    }
    // SAFETY: IsValidSid validates the structure before the other accessors
    // read it; the caller keeps the SID alive for the call.
    unsafe {
        if !IsValidSid(sid).as_bool() {
            return None;
        }
        if (*GetSidIdentifierAuthority(sid)).Value != SECURITY_MANDATORY_LABEL_AUTHORITY.Value {
            return None;
        }
        if *GetSidSubAuthorityCount(sid) != 1 {
            return None;
        }
        Some(*GetSidSubAuthority(sid, 0))
    }
}

/// The current process's user SID, e.g. `S-1-5-21-...-1001`.
pub fn current_user_sid_string() -> Result<String> {
    TokenUserSid::current_process()?.to_sid_string()
}

/// The effective integrity RID of an object with descriptor `sd`: the lowest
/// label that applies to the object itself, or Medium if it has none (the
/// implicit default). A malformed label fails.
fn descriptor_integrity_rid(sd: PSECURITY_DESCRIPTOR) -> Result<u32> {
    let mut present = BOOL::default();
    let mut defaulted = BOOL::default();
    let mut sacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd` is a valid descriptor that outlives this function; ACE
    // pointers returned by GetAce point into its SACL, and each label ACE is
    // size-checked before its SID is read.
    unsafe {
        GetSecurityDescriptorSacl(sd, &mut present, &mut sacl, &mut defaulted)
            .map_err(|e| untrusted(format!("could not read the pipe's label: {e}")))?;
        if !present.as_bool() || sacl.is_null() {
            return Ok(MEDIUM_INTEGRITY_RID);
        }
        let mut lowest: Option<u32> = None;
        for index in 0..u32::from((*sacl).AceCount) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            GetAce(sacl, index, &mut ace)
                .map_err(|e| untrusted(format!("could not read the pipe's label: {e}")))?;
            let header = *ace.cast::<ACE_HEADER>();
            if header.AceType != LABEL_ACE_TYPE || header.AceFlags & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            if usize::from(header.AceSize) < std::mem::size_of::<SYSTEM_MANDATORY_LABEL_ACE>() {
                return Err(untrusted("the pipe has a malformed integrity label"));
            }
            let label = ace.cast::<SYSTEM_MANDATORY_LABEL_ACE>();
            let sid = PSID(std::ptr::addr_of_mut!((*label).SidStart).cast());
            let rid = integrity_rid(sid)
                .ok_or_else(|| untrusted("the pipe has a malformed integrity label"))?;
            lowest = Some(lowest.map_or(rid, |l| l.min(rid)));
        }
        Ok(lowest.unwrap_or(MEDIUM_INTEGRITY_RID))
    }
}

/// Check a pipe's security descriptor: owned by `user`, and labelled at least
/// Medium integrity (see the module docs).
fn check_pipe_descriptor(sd: PSECURITY_DESCRIPTOR, user: &TokenUserSid) -> Result<()> {
    let mut owner = PSID::default();
    let mut defaulted = BOOL::default();
    // SAFETY: `sd` is a valid descriptor; `owner` points into it and is only
    // used while it lives.
    unsafe { GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) }
        .map_err(|e| untrusted(format!("could not read the pipe's owner: {e}")))?;
    if !sids_equal(owner, user.psid()) {
        return Err(untrusted("the pipe is not owned by the current user"));
    }
    let rid = descriptor_integrity_rid(sd)?;
    if rid < MEDIUM_INTEGRITY_RID {
        return Err(untrusted(format!(
            "the pipe has integrity level {rid:#x}, below Medium"
        )));
    }
    Ok(())
}

/// Check a readable server process identity against the current user.
fn check_identity(ours: &TokenUserSid, theirs: &ProcessIdentity) -> Result<()> {
    if !ours.same_user_as(&theirs.user) {
        return Err(untrusted("the pipe server runs as a different user"));
    }
    if theirs.integrity_rid < MEDIUM_INTEGRITY_RID {
        return Err(untrusted(format!(
            "the pipe server runs at integrity level {:#x}, below Medium",
            theirs.integrity_rid
        )));
    }
    Ok(())
}

fn current_user_for_check() -> Result<TokenUserSid> {
    TokenUserSid::current_process()
        .map_err(|e| untrusted(format!("could not determine the current user: {e}")))
}

/// Strict process check: the process with id `server_pid` must be readable,
/// run as the current user and at least at Medium integrity.
#[cfg(test)]
fn verify_server_process(server_pid: u32) -> Result<()> {
    let ours = current_user_for_check()?;
    let theirs = ProcessIdentity::of_process(server_pid)
        .map_err(|e| untrusted(format!("could not determine the pipe server's user: {e}")))?;
    check_identity(&ours, &theirs)
}

/// Check that the server end of the connected pipe `pipe` belongs to the
/// current user at Medium integrity or above, before anything is sent. The
/// pipe name is predictable and lives in a machine-wide namespace, so another
/// local user, or a low-integrity process of ours, could create it while the
/// engine is not running; this refuses to talk to such an impostor. See the
/// module docs for the exact rules. Returns the server's process id.
pub(crate) fn verify_pipe_server(pipe: HANDLE) -> Result<u32> {
    let ours = current_user_for_check()?;

    // 1 + 2: owner and mandatory label of the pipe object itself.
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `pipe` is a valid client handle owned by the caller (opened with
    // GENERIC_READ, which includes READ_CONTROL); the returned descriptor is
    // freed by LocalSecurityDescriptor.
    unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        )
    }
    .ok()
    .map_err(|e| {
        untrusted(format!(
            "could not read the pipe's security descriptor: {e}"
        ))
    })?;
    let sd = LocalSecurityDescriptor(sd);
    check_pipe_descriptor(sd.0, &ours)?;
    drop(sd);

    // 3: the server process token, as defence in depth.
    let mut pid = 0u32;
    // SAFETY: `pipe` is a valid client handle owned by the caller.
    unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }
        .map_err(|e| untrusted(format!("could not identify the pipe server process: {e}")))?;
    match ProcessIdentity::of_process(pid) {
        Ok(theirs) => check_identity(&ours, &theirs).map(|()| pid),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            // Typical for a non-elevated client and an elevated engine. The
            // owner and label checks above already passed and are the
            // authoritative ones.
            tracing::debug!(
                pid,
                "pipe server token is not readable; trusting the pipe's owner and label"
            );
            Ok(pid)
        }
        Err(e) => Err(untrusted(format!(
            "could not determine the pipe server's user: {e}"
        ))),
    }
}

/// Security attributes restricting the pipe to the current user and SYSTEM.
pub(crate) struct PipeSecurity {
    /// Owns the allocation `attributes` points to (freed on drop); only read
    /// directly by tests.
    #[cfg_attr(not(test), allow(dead_code))]
    descriptor: LocalSecurityDescriptor,
    attributes: SECURITY_ATTRIBUTES,
}

// SAFETY: the descriptor is an immutable, self-contained allocation owned by
// this struct and only read by the kernel during pipe creation.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    pub(crate) fn for_current_user() -> Result<Self> {
        let sid = current_user_sid_string()?;
        // O:<sid>        = owner is the user, even when running elevated
        //                  (clients verify it).
        // D:P            = protected DACL (no inherited ACEs).
        // GA             = generic all, for the user and for SYSTEM; nobody else.
        // S:(ML;;NW;;;ME)= explicit Medium label, no write-up: lower-integrity
        //                  processes cannot write to it or add instances.
        Self::from_sddl(&format!(
            "O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;ME)"
        ))
    }

    fn from_sddl(sddl: &str) -> Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: sddl is a valid NUL-terminated wide string for the call; the
        // allocated descriptor is released by LocalSecurityDescriptor.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .map_err(|e| os("ConvertStringSecurityDescriptorToSecurityDescriptorW", e))?;
        }
        Ok(Self {
            descriptor: LocalSecurityDescriptor(descriptor),
            attributes: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            },
        })
    }

    /// Pointer for `ServerOptions::create_with_security_attributes_raw`.
    /// Valid for as long as `self` is neither moved nor dropped.
    pub(crate) fn as_raw(&self) -> *mut c_void {
        std::ptr::from_ref(&self.attributes).cast_mut().cast()
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;

    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use windows::Win32::Security::Authorization::ConvertStringSidToSidW;

    use super::*;

    /// A SID parsed from its string form; freed on drop.
    struct ParsedSid(PSID);

    impl ParsedSid {
        fn new(s: &str) -> Self {
            let mut sid = PSID::default();
            // SAFETY: valid wide string; the SID is freed with LocalFree.
            unsafe { ConvertStringSidToSidW(&HSTRING::from(s), &mut sid).unwrap() };
            Self(sid)
        }
    }

    impl Drop for ParsedSid {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSidToSidW via LocalAlloc.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }

    fn me() -> String {
        current_user_sid_string().unwrap()
    }

    fn check_sddl(sddl: &str) -> Result<()> {
        let sec = PipeSecurity::from_sddl(sddl).unwrap();
        check_pipe_descriptor(sec.descriptor.0, &TokenUserSid::current_process().unwrap())
    }

    fn assert_untrusted<T: std::fmt::Debug>(result: Result<T>, what: &str) {
        match result {
            Err(IpcError::UntrustedServer(_)) => {}
            other => panic!("{what}: expected UntrustedServer, got {other:?}"),
        }
    }

    #[test]
    fn sid_looks_like_a_sid() {
        let sid = me();
        assert!(sid.starts_with("S-1-"), "{sid}");
        assert!(pipe_name_for_current_user().unwrap().ends_with(&sid));
    }

    #[test]
    fn security_descriptor_builds() {
        let sec = PipeSecurity::for_current_user().unwrap();
        assert!(!sec.as_raw().is_null());
    }

    #[test]
    fn sid_comparison_is_binary_and_exact() {
        let me = TokenUserSid::current_process().unwrap();
        let me_again = TokenUserSid::current_process().unwrap();
        assert!(me.same_user_as(&me_again));

        let mine = ParsedSid::new(&me.to_sid_string().unwrap());
        assert!(sids_equal(me.psid(), mine.0), "string round trip");

        let system = ParsedSid::new("S-1-5-18");
        assert!(!sids_equal(me.psid(), system.0));
        let admins = ParsedSid::new("S-1-5-32-544");
        assert!(!sids_equal(me.psid(), admins.0));
        assert!(!sids_equal(me.psid(), PSID::default()));
    }

    #[test]
    fn integrity_rids_are_parsed_strictly() {
        assert_eq!(integrity_rid(ParsedSid::new("S-1-16-4096").0), Some(0x1000));
        assert_eq!(integrity_rid(ParsedSid::new("S-1-16-8192").0), Some(0x2000));
        assert_eq!(
            integrity_rid(ParsedSid::new("S-1-16-12288").0),
            Some(0x3000)
        );
        // Not a label SID.
        assert_eq!(integrity_rid(ParsedSid::new("S-1-5-18").0), None);
        assert_eq!(integrity_rid(PSID::default()), None);
    }

    #[test]
    fn own_pipe_descriptor_is_accepted() {
        let sec = PipeSecurity::for_current_user().unwrap();
        assert_eq!(
            descriptor_integrity_rid(sec.descriptor.0).unwrap(),
            MEDIUM_INTEGRITY_RID
        );
        check_pipe_descriptor(sec.descriptor.0, &TokenUserSid::current_process().unwrap()).unwrap();
    }

    #[test]
    fn unlabelled_or_higher_labelled_descriptors_are_accepted() {
        let sid = me();
        check_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})")).unwrap();
        check_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;HI)")).unwrap();
        check_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;SI)")).unwrap();
        // An inherit-only label does not apply to the object itself.
        check_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;OIIO;NW;;;LW)")).unwrap();
    }

    #[test]
    fn foreign_or_missing_owner_is_refused() {
        let sid = me();
        assert_untrusted(check_sddl("O:SYD:P(A;;GA;;;SY)"), "SYSTEM owner");
        assert_untrusted(check_sddl("O:BAD:P(A;;GA;;;BA)"), "Administrators owner");
        assert_untrusted(
            check_sddl(&format!("O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;{sid})")),
            "other user owner",
        );
        assert_untrusted(check_sddl(&format!("D:P(A;;GA;;;{sid})")), "no owner");
    }

    #[test]
    fn low_or_untrusted_label_is_refused() {
        let sid = me();
        for label in ["LW", "S-1-16-0", "S-1-16-8191"] {
            assert_untrusted(
                check_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;{label})")),
                label,
            );
        }
        // The lowest applicable label wins.
        assert_untrusted(
            check_sddl(&format!(
                "O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;ME)(ML;;NW;;;LW)"
            )),
            "Medium + Low",
        );
    }

    #[test]
    fn own_process_is_trusted() {
        verify_server_process(std::process::id()).unwrap();
    }

    #[test]
    fn foreign_or_unknown_processes_are_refused() {
        // pid 0 (idle) cannot be opened; pid 4 (System) either cannot be
        // queried or runs as SYSTEM. Both must fail closed.
        for pid in [0, 4] {
            assert_untrusted(verify_server_process(pid), &format!("pid {pid}"));
        }
    }

    /// End to end on real pipes created by this process: our own descriptor
    /// passes, the same owner with a Low label (as a low-integrity squatter
    /// would get) is refused.
    #[tokio::test]
    async fn real_pipes_are_checked_by_owner_and_label() {
        let sid = me();
        let cases = [
            (PipeSecurity::for_current_user().unwrap(), true),
            (
                PipeSecurity::from_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;LW)"))
                    .unwrap(),
                false,
            ),
        ];
        for (n, (sec, trusted)) in cases.iter().enumerate() {
            let name = format!(r"\\.\pipe\2LogIt.sectest.{}.{n}", std::process::id());
            // SAFETY: `sec` outlives the call and holds valid attributes.
            let _server = unsafe {
                ServerOptions::new()
                    .first_pipe_instance(true)
                    .create_with_security_attributes_raw(&name, sec.as_raw())
            }
            .unwrap();
            let client = ClientOptions::new().open(&name).unwrap();
            let result = verify_pipe_server(HANDLE(client.as_raw_handle()));
            if *trusted {
                result.unwrap();
            } else {
                assert_untrusted(result, "Low-labelled pipe");
            }
        }
    }
}
