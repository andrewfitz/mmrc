//! Windows file and kernel-object security: owners and access lists, where Unix has owners and
//! mode bits.

use super::windows::{own_sid_ptr, wide, wide_path};
use std::io;
use std::path::Path;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CheckTokenMembership, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorDacl, INHERIT_ONLY_ACE,
    LookupAccountSidW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SID_NAME_USE, WELL_KNOWN_SID_TYPE,
    WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinCreatorOwnerSid, WinLocalSystemSid,
};

/// `ACCESS_ALLOWED_ACE_TYPE`.
const ACCESS_ALLOWED: u8 = 0;

/// The rights that let an account change what a dir holds or who may use it: add a file or
/// subdir (`FILE_WRITE_DATA`, `FILE_APPEND_DATA`), delete an entry (`FILE_DELETE_CHILD`,
/// `DELETE`), change the access list or owner (`WRITE_DAC`, `WRITE_OWNER`), and the generic
/// rights that include them.
const WRITE_RIGHTS: u32 =
    0x2 | 0x4 | 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;

/// A security descriptor the system allocated, freed when dropped.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a descriptor allocated by the system for us, freed once.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// A well-known SID.
fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; 68];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` bytes, the largest SID size.
    let ok = unsafe {
        CreateWellKnownSid(
            kind,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (ok != 0).then_some(buf)
}

fn same_sid(a: PSID, b: &[u8]) -> bool {
    // SAFETY: two valid SIDs.
    unsafe { EqualSid(a, b.as_ptr() as PSID) != 0 }
}

/// Whether this process's token has the Administrators group enabled (it runs elevated).
pub fn elevated_admin() -> bool {
    let Some(admins) = well_known(WinBuiltinAdministratorsSid) else {
        return false;
    };
    let mut member = 0;
    // SAFETY: a null token is this thread's or process's own; `admins` is a valid SID.
    let ok =
        unsafe { CheckTokenMembership(std::ptr::null_mut(), admins.as_ptr() as PSID, &mut member) };
    ok != 0 && member != 0
}

/// The owner and access list of object `name` (a path) or `handle`, as asked by `what`.
fn security(target: Target<'_>, what: u32) -> io::Result<(Descriptor, PSID, *mut ACL)> {
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let rc = match target {
        Target::Path(p) => {
            let w = wide_path(p);
            // SAFETY: a NUL-terminated path; the call allocates `sd`, which the owner and list
            // point into.
            unsafe {
                GetNamedSecurityInfoW(
                    w.as_ptr(),
                    SE_FILE_OBJECT,
                    what,
                    &mut owner,
                    std::ptr::null_mut(),
                    &mut dacl,
                    std::ptr::null_mut(),
                    &mut sd,
                )
            }
        }
        Target::Handle(h, kind) => {
            // SAFETY: a handle the caller keeps open; as above.
            unsafe {
                GetSecurityInfo(
                    h,
                    kind,
                    what,
                    &mut owner,
                    std::ptr::null_mut(),
                    &mut dacl,
                    std::ptr::null_mut(),
                    &mut sd,
                )
            }
        }
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok((Descriptor(sd), owner, dacl))
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Path(&'a Path),
    Handle(HANDLE, SE_OBJECT_TYPE),
}

/// Whether owner SID `owner` is this user: its SID, or the Administrators group when this
/// process runs elevated as a member of it (what an elevated process's new objects get).
fn owner_is_me(owner: PSID) -> bool {
    let Some(me) = own_sid_ptr() else {
        return false;
    };
    if owner.is_null() {
        return false;
    }
    // SAFETY: two valid SIDs.
    if unsafe { EqualSid(owner, me) } != 0 {
        return true;
    }
    well_known(WinBuiltinAdministratorsSid).is_some_and(|a| same_sid(owner, &a)) && elevated_admin()
}

/// Whether file or dir `path` belongs to this user ([`owner_is_me`]). On a drive that keeps
/// no owners (FAT, exFAT) everything does: the system names Everyone there, or nobody.
pub fn owned_by_me(path: &Path) -> io::Result<bool> {
    let told = security(Target::Path(path), OWNER_SECURITY_INFORMATION)
        .map(|(_sd, owner, _)| owner_is_me(owner));
    if matches!(told, Ok(true)) || keeps_owners(path).unwrap_or(true) {
        return told;
    }
    Ok(true)
}

/// Whether the drive of `path` (a link itself, not what it names) keeps owners and access
/// lists.
fn keeps_owners(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, GetVolumeInformationByHandleW,
    };
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut flags = 0u32;
    // SAFETY: the handle is open; the flags outlive the call, and nothing else is asked for.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & FILE_PERSISTENT_ACLS != 0)
}

/// Whether kernel object `h` (a semaphore, an event) belongs to this user.
pub fn handle_owned_by_me(h: HANDLE) -> io::Result<bool> {
    let (_sd, owner, _) = security(
        Target::Handle(h, SE_KERNEL_OBJECT),
        OWNER_SECURITY_INFORMATION,
    )?;
    Ok(owner_is_me(owner))
}

/// `sid` as `DOMAIN\name`, else as its `S-1-...` text.
///
/// # Safety
/// `sid` points at a valid SID.
pub unsafe fn sid_name(sid: PSID) -> String {
    let (mut n, mut d) = ([0u16; 256], [0u16; 256]);
    let (mut nl, mut dl) = (n.len() as u32, d.len() as u32);
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: both buffers hold the lengths given; the call writes NUL-terminated names.
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            sid,
            n.as_mut_ptr(),
            &mut nl,
            d.as_mut_ptr(),
            &mut dl,
            &mut use_,
        )
    };
    if ok != 0 {
        let name = String::from_utf16_lossy(&n[..nl as usize]);
        let domain = String::from_utf16_lossy(&d[..dl as usize]);
        return if domain.is_empty() {
            name
        } else {
            format!("{domain}\\{name}")
        };
    }
    // SAFETY: the caller's SID.
    unsafe { super::windows::sid_text(sid) }.unwrap_or_else(|| "an unknown account".into())
}

/// The account that owns `path`.
pub fn owner_name(path: &Path) -> Option<String> {
    let (_sd, owner, _) = security(Target::Path(path), OWNER_SECURITY_INFORMATION).ok()?;
    // SAFETY: the owner SID inside the descriptor `_sd` keeps.
    (!owner.is_null()).then(|| unsafe { sid_name(owner) })
}

/// Who besides this user, SYSTEM and the Administrators group may change what dir `path`
/// holds ([`WRITE_RIGHTS`]) by its access list: `None` if no one. An entry only children
/// inherit does not count, nor one for the owner when that is this user (Python's private
/// temporary dirs have it); a missing list lets everyone in.
pub fn others_can_write(path: &Path) -> io::Result<Option<String>> {
    let (_sd, owner, dacl) = security(
        Target::Path(path),
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
    )?;
    if dacl.is_null() {
        return Ok(Some(
            "it has no access list: any user can write to it".into(),
        ));
    }
    let me = own_sid_ptr();
    let trusted: Vec<Vec<u8>> = [
        WinLocalSystemSid,
        WinBuiltinAdministratorsSid,
        WinCreatorOwnerSid,
    ]
    .into_iter()
    .chain(owner_is_me(owner).then_some(WinCreatorOwnerRightsSid))
    .filter_map(well_known)
    .collect();
    // SAFETY: a valid ACL inside the descriptor `_sd` keeps alive.
    let count = unsafe { (*dacl).AceCount };
    for i in 0..u32::from(count) {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `i` is below the list's count; `ace` points into the list.
        if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
            continue;
        }
        // SAFETY: every ACE starts with its header.
        let h: ACE_HEADER = unsafe { std::ptr::read_unaligned(ace.cast()) };
        if h.AceType != ACCESS_ALLOWED || u32::from(h.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        // SAFETY: an access-allowed ACE: its mask, then its SID from `SidStart` on.
        let a: ACCESS_ALLOWED_ACE = unsafe { std::ptr::read_unaligned(ace.cast()) };
        if a.Mask & WRITE_RIGHTS == 0 {
            continue;
        }
        let sid = unsafe {
            ace.cast::<u8>()
                .add(std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart))
        } as PSID;
        // SAFETY: two valid SIDs.
        let mine = me.is_some_and(|m| unsafe { EqualSid(sid, m) } != 0);
        if mine || trusted.iter().any(|t| same_sid(sid, t)) {
            continue;
        }
        // SAFETY: the ACE's SID, inside the descriptor.
        let who = unsafe { sid_name(sid) };
        return Ok(Some(format!("{who} can write to it")));
    }
    Ok(None)
}

/// The access list [`make_private`] sets, in SDDL: protected (nothing inherited from the
/// parent), full control for this user, SYSTEM and Administrators, inherited by all it holds.
fn private_sddl() -> io::Result<String> {
    let me = super::windows::own_sid_text()
        .ok_or_else(|| io::Error::other("this user's SID cannot be read"))?;
    Ok(format!(
        "D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
    ))
}

/// `sddl` as a security descriptor.
fn descriptor(sddl: &str) -> io::Result<Descriptor> {
    let w = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a NUL-terminated string; the call allocates `sd`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Descriptor(sd))
}

/// Give dir `path` an access list of its own ([`private_sddl`]), which what it holds inherits,
/// and this user as its owner (an elevated process would otherwise leave the Administrators
/// group its owner).
pub fn make_private(path: &Path) -> io::Result<()> {
    let sd = descriptor(&private_sddl()?)?;
    let (mut present, mut defaulted) = (0, 0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: a valid descriptor; the list points into it.
    if unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let me = super::windows::own_sid_ptr()
        .ok_or_else(|| io::Error::other("this user's SID cannot be read"))?;
    let w = wide_path(path);
    // SAFETY: a NUL-terminated path, this process's SID (a valid owner) and a valid list.
    let rc = unsafe {
        SetNamedSecurityInfoW(
            w.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            me,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// Security attributes that give a new kernel object (a semaphore) to this user alone, with
/// SYSTEM: what keeps another user's process, in any session, from opening it. The descriptor
/// lives as long as the value.
pub struct PrivateAttributes {
    _sd: Descriptor,
    pub attrs: SECURITY_ATTRIBUTES,
}

/// [`PrivateAttributes`] for this user.
pub fn private_attributes() -> io::Result<PrivateAttributes> {
    let me = super::windows::own_sid_text()
        .ok_or_else(|| io::Error::other("this user's SID cannot be read"))?;
    let sd = descriptor(&format!("O:{me}D:P(A;;GA;;;{me})(A;;GA;;;SY)"))?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    Ok(PrivateAttributes { _sd: sd, attrs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dir_is_mine_and_closed_to_others() {
        let d = tempfile::tempdir().unwrap();
        assert!(owned_by_me(d.path()).unwrap());
        make_private(d.path()).unwrap();
        assert_eq!(others_can_write(d.path()).unwrap(), None);
        let inner = d.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        assert_eq!(others_can_write(&inner).unwrap(), None, "inherited");
        assert!(owner_name(d.path()).is_some_and(|n| !n.is_empty()));
    }

    /// The system's own dir is on a drive with owners, and is another account's.
    #[test]
    fn a_drive_with_owners_is_asked_for_them() {
        let d = tempfile::tempdir().unwrap();
        assert!(keeps_owners(d.path()).unwrap());
        let root = std::env::var_os("SystemRoot").unwrap();
        assert!(keeps_owners(Path::new(&root)).unwrap());
        assert!(!owned_by_me(Path::new(&root)).unwrap());
        assert!(owned_by_me(&d.path().join("absent")).is_err());
    }

    /// Give `path` the access list of `sddl`.
    fn set_list(path: &Path, sddl: &str) {
        let sd = descriptor(sddl).unwrap();
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: as in make_private.
        unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) };
        let w = wide_path(path);
        // SAFETY: as in make_private.
        let rc = unsafe {
            SetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        assert_eq!(rc, ERROR_SUCCESS);
    }

    /// A dir as Python's `mkdtemp` makes it: its owner, this user, is named by its rights.
    #[test]
    fn the_owner_is_no_other() {
        let d = tempfile::tempdir().unwrap();
        set_list(
            d.path(),
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)",
        );
        assert_eq!(others_can_write(d.path()).unwrap(), None);
    }

    #[test]
    fn a_dir_everyone_may_write_is_named() {
        let d = tempfile::tempdir().unwrap();
        set_list(d.path(), "D:P(A;;FA;;;SY)(A;;FA;;;WD)");
        let who = others_can_write(d.path()).unwrap().unwrap();
        assert!(who.contains("can write to it"), "{who}");
        make_private(d.path()).unwrap();
        assert_eq!(others_can_write(d.path()).unwrap(), None);
    }
}
