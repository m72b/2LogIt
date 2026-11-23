//! One engine per user, enforced with a named mutex.
//!
//! The data (config, database, logs) is per *user*, so the lock must be too:
//! a `Local\` (per logon session) mutex would let the same user run one
//! engine per session (fast user switching, RDP plus console) against the
//! same database. The lock is therefore `Global\2LogIt.Engine.<user SID>`.
//! Creating mutexes in `Global\` needs no privilege (unlike file mappings,
//! which need `SeCreateGlobalPrivilege`), so this works for standard users.
//!
//! If the `Global\` name cannot be opened (`ERROR_ACCESS_DENIED`: it exists
//! but was created by a different security context, e.g. our own elevated
//! engine or another user squatting the name, or the environment forbids the
//! global namespace) we fall back to `Local\2LogIt.Engine.<user SID>`. This
//! is safe because the engine claims its pipe with
//! `FILE_FLAG_FIRST_PIPE_INSTANCE` *before* touching config or the database,
//! so a second engine that slips past the lock still stops before modifying
//! anything.
//!
//! If the `Global\` mutex already exists, the caller-supplied check asks the
//! pipe whether a *verified* engine of this user answers. If one does, we are
//! a second instance. If none does (another local user pre-created the name,
//! or an engine is still starting or already exiting), we take the `Local\`
//! lock instead and let the pipe claim decide: the pipe, not the mutex, is
//! the real lock. A squatted mutex therefore no longer stops the engine;
//! a squatted *pipe* still does (denial of service only).

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::HSTRING;

use crate::error::{EngineError, Result};

/// Per-user lock name in the machine-wide namespace.
pub fn global_mutex_name(user_sid: &str) -> String {
    format!(r"Global\2LogIt.Engine.{user_sid}")
}

/// Per-session fallback name, used only if the global one is inaccessible.
pub fn local_mutex_name(user_sid: &str) -> String {
    format!(r"Local\2LogIt.Engine.{user_sid}")
}

/// Which lock an [`InstanceGuard`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockScope {
    /// `Global\...`: one engine per user across all sessions.
    Global,
    /// `Local\...` fallback: one engine per user per session; the pipe claim
    /// is the cross-session backstop.
    LocalFallback,
    /// `Local\...` because the `Global\` mutex exists but no verified engine
    /// answered on the pipe; the pipe claim decides.
    LocalGlobalUnanswered,
}

/// Holds the mutex for as long as it lives. The mutex itself is never
/// "owned" (waited on); its existence is the lock.
pub struct InstanceGuard {
    handle: HANDLE,
    scope: LockScope,
}

impl InstanceGuard {
    pub fn scope(&self) -> LockScope {
        self.scope
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: handle came from CreateMutexW and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

pub enum Acquired {
    /// We are the only engine; keep the guard alive for the process lifetime.
    First(InstanceGuard),
    /// Another engine already holds the mutex.
    AlreadyRunning,
}

enum Created {
    New(HANDLE),
    Existed,
    AccessDenied,
}

fn create(name: &str) -> Result<Created> {
    let name = HSTRING::from(name);
    // SAFETY: plain Win32 call with a valid NUL-terminated wide name that
    // outlives the call.
    let created = unsafe { CreateMutexW(None, false, &name) };
    // CreateMutexW succeeds with ERROR_ALREADY_EXISTS when the mutex existed;
    // read it before any other call can overwrite the thread's last error.
    // SAFETY: no Win32 call happened since CreateMutexW on this thread.
    let last_error = unsafe { GetLastError() };
    match created {
        Ok(handle) if last_error == ERROR_ALREADY_EXISTS => {
            // SAFETY: our extra handle to the existing mutex; closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
            Ok(Created::Existed)
        }
        Ok(handle) => Ok(Created::New(handle)),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(Created::AccessDenied),
        Err(e) => Err(EngineError::InstanceLock(e.to_string())),
    }
}

/// Try to become the single holder of the mutex `name`. A mutex that exists
/// but cannot be opened (`ERROR_ACCESS_DENIED`) counts as already running.
pub fn acquire(name: &str) -> Result<Acquired> {
    Ok(match create(name)? {
        Created::New(handle) => Acquired::First(InstanceGuard {
            handle,
            scope: if name.starts_with(r"Local\") {
                LockScope::LocalFallback
            } else {
                LockScope::Global
            },
        }),
        Created::Existed | Created::AccessDenied => Acquired::AlreadyRunning,
    })
}

/// Try to become the single running engine for the user `user_sid`: the
/// `Global\` lock, falling back to `Local\` if the global name is
/// inaccessible, or if it exists but `engine_answers` (a verified connect to
/// this user's engine pipe) returns false (see the module docs).
pub fn acquire_for_user(user_sid: &str, engine_answers: impl FnOnce() -> bool) -> Result<Acquired> {
    acquire_with_fallback(
        &global_mutex_name(user_sid),
        &local_mutex_name(user_sid),
        engine_answers,
    )
}

fn acquire_with_fallback(
    global: &str,
    local: &str,
    engine_answers: impl FnOnce() -> bool,
) -> Result<Acquired> {
    match create(global)? {
        Created::New(handle) => Ok(Acquired::First(InstanceGuard {
            handle,
            scope: LockScope::Global,
        })),
        Created::Existed if engine_answers() => Ok(Acquired::AlreadyRunning),
        Created::Existed => acquire_local(local, LockScope::LocalGlobalUnanswered),
        Created::AccessDenied => acquire_local(local, LockScope::LocalFallback),
    }
}

fn acquire_local(local: &str, scope: LockScope) -> Result<Acquired> {
    Ok(match create(local)? {
        Created::New(handle) => Acquired::First(InstanceGuard { handle, scope }),
        Created::Existed | Created::AccessDenied => Acquired::AlreadyRunning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_name(ns: &str, tag: &str) -> String {
        format!(r"{ns}\2LogIt.Test.{}.{tag}", std::process::id())
    }

    #[test]
    fn second_instance_is_detected_and_lock_is_released_on_drop() {
        let name = unique_name("Local", "single");
        let first = match acquire(&name).unwrap() {
            Acquired::First(g) => g,
            Acquired::AlreadyRunning => panic!("first acquire must succeed"),
        };
        assert!(matches!(acquire(&name).unwrap(), Acquired::AlreadyRunning));
        assert!(matches!(acquire(&name).unwrap(), Acquired::AlreadyRunning));
        drop(first);
        assert!(matches!(acquire(&name).unwrap(), Acquired::First(_)));
    }

    #[test]
    fn different_names_do_not_conflict() {
        let _a = acquire(&unique_name("Local", "a")).unwrap();
        assert!(matches!(
            acquire(&unique_name("Local", "b")).unwrap(),
            Acquired::First(_)
        ));
    }

    /// Runs as whatever user runs the tests; on a standard (or non-elevated)
    /// account this proves `Global\` mutexes need no privilege.
    #[test]
    fn global_namespace_works_without_privileges() {
        let global = unique_name("Global", "g");
        let local = unique_name("Local", "g");
        let not_consulted = || -> bool { panic!("engine check must not run") };
        let guard = match acquire_with_fallback(&global, &local, not_consulted).unwrap() {
            Acquired::First(g) => g,
            Acquired::AlreadyRunning => panic!("first acquire must succeed"),
        };
        assert_eq!(guard.scope(), LockScope::Global);
        // A verified engine answers: we are the second instance.
        assert!(matches!(
            acquire_with_fallback(&global, &local, || true).unwrap(),
            Acquired::AlreadyRunning
        ));
        drop(guard);
        assert!(matches!(
            acquire_with_fallback(&global, &local, not_consulted).unwrap(),
            Acquired::First(_)
        ));
    }

    /// The `Global\` mutex exists (e.g. squatted) but no verified engine
    /// answers: take the `Local\` lock and leave the decision to the pipe.
    #[test]
    fn existing_global_without_engine_falls_back_to_local() {
        let global = unique_name("Global", "unanswered");
        let local = unique_name("Local", "unanswered");
        let _squatter = match acquire(&global).unwrap() {
            Acquired::First(g) => g,
            Acquired::AlreadyRunning => panic!("first acquire must succeed"),
        };
        let mut asked = false;
        let guard = match acquire_with_fallback(&global, &local, || {
            asked = true;
            false
        })
        .unwrap()
        {
            Acquired::First(g) => g,
            Acquired::AlreadyRunning => panic!("fallback lock must be taken"),
        };
        assert!(asked, "the engine check must be consulted");
        assert_eq!(guard.scope(), LockScope::LocalGlobalUnanswered);
        // The per-session lock still stops a second engine in this session.
        assert!(matches!(
            acquire_with_fallback(&global, &local, || false).unwrap(),
            Acquired::AlreadyRunning
        ));
    }

    /// A `Global\` mutex we may not open (empty DACL, as an elevated engine
    /// or a squatter would leave it) makes us fall back to `Local\`.
    #[test]
    fn inaccessible_global_name_falls_back_to_local() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

        let global = unique_name("Global", "denied");
        let local = unique_name("Local", "denied");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid SDDL; the descriptor is freed below; the mutex handle
        // is closed by the guard wrapper.
        let blocker = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from("D:"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .unwrap();
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let handle = CreateMutexW(Some(&sa), false, &HSTRING::from(global.as_str())).unwrap();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            InstanceGuard {
                handle,
                scope: LockScope::Global,
            }
        };
        assert!(matches!(create(&global).unwrap(), Created::AccessDenied));

        let not_consulted = || -> bool { panic!("engine check must not run") };
        let guard = match acquire_with_fallback(&global, &local, not_consulted).unwrap() {
            Acquired::First(g) => g,
            Acquired::AlreadyRunning => panic!("fallback lock must be taken"),
        };
        assert_eq!(guard.scope(), LockScope::LocalFallback);
        assert!(matches!(
            acquire_with_fallback(&global, &local, not_consulted).unwrap(),
            Acquired::AlreadyRunning
        ));
        drop(guard);
        drop(blocker);
    }

    #[test]
    fn real_names_are_per_user() {
        let sid = twologit_ipc::current_user_sid_string().unwrap();
        assert_eq!(
            global_mutex_name(&sid),
            format!(r"Global\2LogIt.Engine.{sid}")
        );
        assert!(local_mutex_name(&sid).starts_with(r"Local\"));
    }
}
