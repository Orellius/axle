//! IPC peer authentication for the Axle Unix domain socket.
//!
//! Defends against same-UID confused-deputy attacks with two independent layers:
//! 1. Kernel-attested `LOCAL_PEERTOKEN` (`audit_token_t`) verified via macOS `Security.framework`
//!    (`SecCodeCopyGuestWithAttributes` + `SecCodeCheckValidity` against Axle's signing
//!    identity and allowed client bundle identifiers).
//! 2. Per-agent-session 256-bit capability (`session.cap`, `0600` in the `0700` support dir)
//!    checked in constant time on every JSON-RPC request.

use std::ffi::c_void;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;

const SOL_LOCAL: libc::c_int = 0;
const LOCAL_PEERPID: libc::c_int = 0x002;
const LOCAL_PEERTOKEN: libc::c_int = 0x006;

/// Allowed peer code-signing requirement: must be one of Axle's binaries signed by
/// `Axle Local Signing`.
pub const PEER_CODE_REQUIREMENT: &str = concat!(
    "(identifier \"com.orellius.axle.mcp\" or identifier \"com.orellius.axle.cli\" or identifier \"com.orellius.axle.agent\") ",
    "and certificate leaf[subject.CN] = \"Axle Local Signing\""
);

/// Raw macOS `audit_token_t` (8 x `u32` = 32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditToken {
    pub val: [u32; 8],
}

impl AuditToken {
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `AuditToken` is `#[repr(C)]` containing `[u32; 8]` with no padding.
        unsafe {
            std::slice::from_raw_parts(self.val.as_ptr() as *const u8, std::mem::size_of::<Self>())
        }
    }
}

/// Verified peer metadata extracted from kernel socket options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    pub uid: u32,
    pub pid: i32,
    pub audit_token: AuditToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerAuthError {
    UidMismatch {
        expected: u32,
        actual: Option<u32>,
    },
    MissingPeerPid,
    MissingAuditToken(i32),
    InvalidCodeSignature {
        pid: i32,
        status: i32,
        detail: &'static str,
    },
    InvalidSessionCap,
}

impl std::fmt::Display for PeerAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeerAuthError::UidMismatch { expected, actual } => {
                write!(f, "peer uid mismatch (expected {expected}, got {actual:?})")
            }
            PeerAuthError::MissingPeerPid => f.write_str("failed to read LOCAL_PEERPID"),
            PeerAuthError::MissingAuditToken(errno) => {
                write!(f, "failed to read LOCAL_PEERTOKEN (errno {errno})")
            }
            PeerAuthError::InvalidCodeSignature { pid, status, detail } => {
                write!(
                    f,
                    "peer pid={pid} failed code signature verification ({detail}, OSStatus={status})"
                )
            }
            PeerAuthError::InvalidSessionCap => f.write_str("missing or invalid session capability"),
        }
    }
}

impl std::error::Error for PeerAuthError {}

#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecGuestAttributeAudit: CFTypeRef;
    static kSecRandomDefault: *const c_void;

    fn SecRandomCopyBytes(rnd: *const c_void, count: usize, bytes: *mut u8) -> i32;
    fn SecCodeCopyGuestWithAttributes(
        host: *const c_void,
        attributes: CFTypeRef,
        flags: u32,
        guest: *mut *const c_void,
    ) -> i32;
    fn SecRequirementCreateWithString(
        text: CFTypeRef,
        flags: u32,
        requirement: *mut *const c_void,
    ) -> i32;
    fn SecCodeCheckValidity(code: *const c_void, flags: u32, requirement: *const c_void) -> i32;
}

struct OwnedCf(*const c_void);

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Extract UID, PID, and kernel `audit_token_t` from a connected Unix domain socket.
pub fn extract_peer_identity(stream: &UnixStream) -> Result<PeerIdentity, PeerAuthError> {
    let fd = stream.as_raw_fd();
    let expected_uid = unsafe { libc::getuid() };
    let (mut uid, mut gid) = (0u32, 0u32);
    let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    if r != 0 || uid != expected_uid {
        return Err(PeerAuthError::UidMismatch {
            expected: expected_uid,
            actual: (r == 0).then_some(uid),
        });
    }

    let mut pid: libc::pid_t = 0;
    let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERPID,
            &mut pid as *mut _ as *mut c_void,
            &mut pid_len,
        )
    };
    if r != 0 || pid <= 0 {
        return Err(PeerAuthError::MissingPeerPid);
    }

    let mut token = AuditToken { val: [0u32; 8] };
    let mut tok_len = std::mem::size_of::<AuditToken>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERTOKEN,
            &mut token as *mut _ as *mut c_void,
            &mut tok_len,
        )
    };
    if r != 0 || tok_len as usize != std::mem::size_of::<AuditToken>() {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        return Err(PeerAuthError::MissingAuditToken(errno));
    }

    Ok(PeerIdentity {
        uid,
        pid,
        audit_token: token,
    })
}

/// Verify that the peer identified by `identity` satisfies `requirement_str` via
/// `SecCodeCopyGuestWithAttributes` + `SecCodeCheckValidity`.
///
/// Self-connections (`identity.pid == current_pid`) are always permitted (used by `server::bind`
/// liveness probes and in-process tests).
pub fn verify_peer_codesign(
    identity: &PeerIdentity,
    requirement_str: &str,
) -> Result<(), PeerAuthError> {
    if identity.pid as u32 == std::process::id() {
        return Ok(());
    }

    let token_data = CFData::from_buffer(identity.audit_token.as_bytes());
    let key = unsafe { CFString::wrap_under_get_rule(kSecGuestAttributeAudit as *const _) };
    let attrs = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), token_data.as_CFType())]);

    let mut code_ptr: *const c_void = std::ptr::null();
    let status = unsafe {
        SecCodeCopyGuestWithAttributes(
            std::ptr::null(),
            attrs.as_concrete_TypeRef() as CFTypeRef,
            0,
            &mut code_ptr,
        )
    };
    if status != 0 || code_ptr.is_null() {
        return Err(PeerAuthError::InvalidCodeSignature {
            pid: identity.pid,
            status,
            detail: "SecCodeCopyGuestWithAttributes failed",
        });
    }
    let _code = OwnedCf(code_ptr);

    let req_cf = CFString::new(requirement_str);
    let mut req_ptr: *const c_void = std::ptr::null();
    let req_status = unsafe {
        SecRequirementCreateWithString(req_cf.as_concrete_TypeRef() as CFTypeRef, 0, &mut req_ptr)
    };
    if req_status != 0 || req_ptr.is_null() {
        return Err(PeerAuthError::InvalidCodeSignature {
            pid: identity.pid,
            status: req_status,
            detail: "SecRequirementCreateWithString failed",
        });
    }
    let _req = OwnedCf(req_ptr);

    let valid_status = unsafe { SecCodeCheckValidity(code_ptr, 0, req_ptr) };
    if valid_status != 0 {
        return Err(PeerAuthError::InvalidCodeSignature {
            pid: identity.pid,
            status: valid_status,
            detail: "SecCodeCheckValidity rejected peer",
        });
    }
    Ok(())
}

/// Generate a cryptographically random 256-bit (64 hex char) session capability.
pub fn generate_session_cap() -> std::io::Result<String> {
    let mut buf = [0u8; 32];
    let rc = unsafe { SecRandomCopyBytes(kSecRandomDefault, buf.len(), buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::other(format!(
            "SecRandomCopyBytes failed with status {rc}"
        )));
    }
    let mut hex = String::with_capacity(64);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Atomically write the session capability file (`0600`) paired with `socket_path`.
pub fn write_session_cap(socket_path: &Path, cap: &str) -> std::io::Result<()> {
    let cap_path = axle_proto::paths::session_cap_for_socket(socket_path);
    if let Some(dir) = cap_path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let tmp = cap_path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{cap}\n"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &cap_path)?;
    Ok(())
}

/// Constant-time byte comparison to prevent timing side-channels on session capabilities.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify an incoming request's optional session capability against the active agent capability.
pub fn verify_session_cap(expected: &str, provided: Option<&str>) -> Result<(), PeerAuthError> {
    match provided {
        Some(p) if !expected.is_empty() && constant_time_eq(expected.as_bytes(), p.as_bytes()) => Ok(()),
        _ => Err(PeerAuthError::InvalidSessionCap),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn session_cap_generation_and_constant_time_verification() {
        let a = generate_session_cap().unwrap();
        let b = generate_session_cap().unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(verify_session_cap(&a, Some(&a)).is_ok());
        assert_eq!(
            verify_session_cap(&a, Some(&b)),
            Err(PeerAuthError::InvalidSessionCap)
        );
        assert_eq!(
            verify_session_cap(&a, None),
            Err(PeerAuthError::InvalidSessionCap)
        );
        assert_eq!(
            verify_session_cap(&a, Some("")),
            Err(PeerAuthError::InvalidSessionCap)
        );
        assert_eq!(
            verify_session_cap("", Some("")),
            Err(PeerAuthError::InvalidSessionCap)
        );
    }

    #[test]
    fn extract_peer_identity_reads_local_peertoken_and_pid() {
        let dir = std::env::temp_dir().join(format!("axle-peer-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("test.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let client = UnixStream::connect(&sock).unwrap();
        let (server_stream, _) = listener.accept().unwrap();

        let id = extract_peer_identity(&server_stream).expect("LOCAL_PEERTOKEN should succeed");
        assert_eq!(id.uid, unsafe { libc::getuid() });
        assert_eq!(id.pid as u32, std::process::id());
        // Self-connection is permitted by verify_peer_codesign.
        assert!(verify_peer_codesign(&id, PEER_CODE_REQUIREMENT).is_ok());

        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_session_cap_creates_0600_file() {
        let dir = std::env::temp_dir().join(format!("axle-cap-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("axle.sock");
        let cap = generate_session_cap().unwrap();
        write_session_cap(&sock, &cap).unwrap();
        let cap_path = dir.join("session.cap");
        let mode = std::fs::metadata(&cap_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&cap_path).unwrap().trim(), cap);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
