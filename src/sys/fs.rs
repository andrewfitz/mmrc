//! Filesystem calls and the Unix metadata traits, with one interface on every OS. On Unix these
//! are std's own; on Windows, traits of the same names give what NTFS has.
//!
//! Windows differences: modes are only the read-only attribute (who may use a file is its
//! access list: [`make_private`], [`is_mine`], [`others_can_write`]). A Windows `Metadata`
//! carries no file index, link count, owner or change time, so on every OS identity, links and
//! change time come from [`stat`] and its kin; the `MetadataExt` stand-in's `dev()` and
//! `ino()` are 0, `nlink()` is 1 and `ctime()` the modification time.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
pub use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};

#[cfg(windows)]
pub use win::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, OsStrExt, OsStringExt, PermissionsExt,
};

/// The bytes the drive holds for a file of metadata `m`: its allocated blocks on Unix, its size
/// on Windows.
pub fn allocated(m: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        m.blocks().saturating_mul(512)
    }
    #[cfg(windows)]
    {
        m.len()
    }
}

/// The bytes of file `p` (metadata `m`) that no other file shares, on a Linux file system with
/// reflinks (btrfs, XFS, bcachefs): the lengths of its extents (`FS_IOC_FIEMAP`) not marked
/// shared. `None` on any other file system (known by `statfs`, once per device), or if they
/// can't be read.
#[cfg(target_os = "linux")]
pub fn unshared_bytes(p: &Path, m: &std::fs::Metadata) -> Option<u64> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static REFLINKS: RefCell<HashMap<u64, bool>> = RefCell::new(HashMap::new());
    }
    let dev = m.dev();
    let known = REFLINKS.with(|r| r.borrow().get(&dev).copied());
    let reflinks = match known {
        Some(r) => r,
        None => {
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
            // SAFETY: all-zero is a valid statfs; the path is NUL-terminated.
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
                return None;
            }
            const BTRFS: u32 = 0x9123_683E;
            const XFS: u32 = 0x5846_5342;
            const BCACHEFS: u32 = 0xCA45_1A4E;
            #[allow(clippy::unnecessary_cast)]
            let r = [BTRFS, XFS, BCACHEFS].contains(&(st.f_type as u32));
            REFLINKS.with(|m| m.borrow_mut().insert(dev, r));
            r
        }
    };
    if !reflinks {
        return None;
    }
    extents_unshared(&std::fs::File::open(p).ok()?)
}

/// The total length of `f`'s extents not marked shared (`FS_IOC_FIEMAP`, any file system
/// that maps extents). `None` if they can't be read.
#[cfg(target_os = "linux")]
pub fn extents_unshared(f: &std::fs::File) -> Option<u64> {
    use std::os::unix::io::AsRawFd;
    const COUNT: usize = 64;
    const FLAG_LAST: u32 = 0x1;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }
    #[repr(C)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        extents: [Extent; COUNT],
    }
    // `_IOWR('f', 11, struct fiemap)`: the struct without its extents is 32 bytes.
    const FS_IOC_FIEMAP: libc::Ioctl = libc::_IOWR::<[u64; 4]>(b'f' as u32, 11);
    let mut total = 0u64;
    let mut start = 0u64;
    for _ in 0..1 << 16 {
        // SAFETY: all-zero is a valid Fiemap.
        let mut fm: Fiemap = unsafe { std::mem::zeroed() };
        fm.start = start;
        fm.length = u64::MAX;
        fm.count = COUNT as u32;
        // SAFETY: `fm` has room for the `count` extents the kernel may write.
        if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_FIEMAP, &mut fm as *mut Fiemap) } != 0 {
            return None;
        }
        let got = &fm.extents[..(fm.mapped as usize).min(COUNT)];
        total += unshared(got.iter().map(|e| (e.length, e.flags)));
        match got.last() {
            Some(e) if e.flags & FLAG_LAST == 0 => start = e.logical.saturating_add(e.length),
            _ => return Some(total),
        }
    }
    None
}

/// The total length of the extents `(length, flags)` not marked shared
/// (`FIEMAP_EXTENT_SHARED`).
#[cfg(any(target_os = "linux", test))]
fn unshared(extents: impl Iterator<Item = (u64, u32)>) -> u64 {
    const FLAG_SHARED: u32 = 0x2000;
    extents
        .filter(|(_, flags)| flags & FLAG_SHARED == 0)
        .map(|(len, _)| len)
        .sum()
}

/// The bytes of file `p` (on the volume of serial number `dev`, [`Stat::dev`]) that no other
/// file shares, on a ReFS volume: the clusters of its extents
/// (`FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT`) referenced once. `None` on any other file
/// system (known by the volume's file system name, once per volume), or if they can't be read.
#[cfg(windows)]
pub fn unshared_bytes(p: &Path, dev: u64) -> Option<u64> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceW, GetVolumeInformationByHandleW, GetVolumePathNameW,
    };
    thread_local! {
        /// Volume serial number: its cluster size if it is ReFS.
        static REFS: RefCell<HashMap<u64, Option<u64>>> = RefCell::new(HashMap::new());
    }
    if let Some(known) = REFS.with(|r| r.borrow().get(&dev).copied()) {
        return refcount_unshared(&std::fs::File::open(p).ok()?, known?);
    }
    let f = std::fs::File::open(p).ok()?;
    let mut serial = 0u32;
    let mut fs_name = [0u16; 32];
    // SAFETY: the handle is open; the buffers are as long as said.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let name_len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let refs = String::from_utf16_lossy(&fs_name[..name_len]) == "ReFS";
    let cluster = refs
        .then(|| {
            let path = crate::sys::windows::wide_path(p);
            let mut root = [0u16; 1024];
            let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
            // SAFETY: NUL-terminated input; the buffers are as long as said.
            let ok = unsafe {
                GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
                    && GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total)
                        != 0
            };
            (ok && spc > 0 && bps > 0).then(|| u64::from(spc) * u64::from(bps))
        })
        .flatten();
    REFS.with(|r| r.borrow_mut().insert(u64::from(serial), cluster));
    refcount_unshared(&f, cluster?)
}

/// The bytes of `f`'s clusters referenced once (`FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT`,
/// ReFS), clusters of `cluster` bytes. `None` if they can't be read.
#[cfg(windows)]
fn refcount_unshared(f: &std::fs::File, cluster: u64) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_MORE_DATA, GetLastError};
    use windows_sys::Win32::System::IO::DeviceIoControl;
    const FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT: u32 = 0x0009_03D3;
    const COUNT: usize = 64;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Extent {
        next_vcn: i64,
        lcn: i64,
        refs: u32,
    }
    #[repr(C)]
    struct Out {
        count: u32,
        starting_vcn: i64,
        extents: [Extent; COUNT],
    }
    let mut total = 0u64;
    let mut vcn = 0i64;
    for _ in 0..1 << 16 {
        // SAFETY: all-zero is a valid Out.
        let mut out: Out = unsafe { std::mem::zeroed() };
        let mut got = 0u32;
        // SAFETY: the handle is open; the input is one VCN; `out` is as long as said.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT,
                (&vcn as *const i64).cast(),
                8,
                (&mut out as *mut Out).cast(),
                std::mem::size_of::<Out>() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: no call in between.
        let err = unsafe { GetLastError() };
        if ok == 0 && err == ERROR_HANDLE_EOF {
            return Some(total);
        }
        if ok == 0 && err != ERROR_MORE_DATA {
            return None;
        }
        let extents = &out.extents[..(out.count as usize).min(COUNT)];
        let runs = extents.iter().map(|e| (e.next_vcn, e.lcn, e.refs));
        total += clusters_unshared(out.starting_vcn, runs).saturating_mul(cluster);
        match extents.last() {
            Some(e) if ok == 0 => vcn = e.next_vcn,
            _ => return Some(total),
        }
    }
    None
}

/// The clusters of the runs `(next VCN, LCN, reference count)` from VCN `start` that are
/// allocated (LCN not -1) and referenced once.
#[cfg(any(windows, test))]
fn clusters_unshared(start: i64, runs: impl Iterator<Item = (i64, i64, u32)>) -> u64 {
    let mut vcn = start;
    let mut n = 0u64;
    for (next, lcn, refs) in runs {
        if lcn != -1 && refs <= 1 {
            n += u64::try_from(next - vcn).unwrap_or(0);
        }
        vcn = next;
    }
    n
}

/// Set `path`'s permission bits to `mode` (Unix `chmod`). Windows: only the read-only
/// attribute follows `mode` (set when it grants no write).
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let mut p = std::fs::metadata(path)?.permissions();
        let ro = mode & 0o222 == 0;
        if p.readonly() == ro {
            return Ok(());
        }
        p.set_readonly(ro);
        std::fs::set_permissions(path, p)
    }
}

/// [`set_mode`] on an open file.
pub fn set_file_mode(f: &std::fs::File, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        f.set_permissions(std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let mut p = f.metadata()?.permissions();
        let ro = mode & 0o222 == 0;
        if p.readonly() == ro {
            return Ok(());
        }
        p.set_readonly(ro);
        f.set_permissions(p)
    }
}

/// Make a symlink at `link` naming `target` (Windows: a directory symlink when `target`, taken
/// relative to `link`'s directory, is a directory; it needs Developer Mode or the right to make
/// symlinks).
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let (target, link) = (target.as_ref(), link.as_ref());
        let resolved = match link.parent() {
            Some(d) if target.is_relative() => d.join(target),
            _ => target.to_path_buf(),
        };
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

/// Remove the symlink `link` (never what it names). Windows removes a link to a directory
/// as a directory.
pub fn remove_link(link: &Path) -> io::Result<()> {
    match std::fs::remove_file(link) {
        Err(e) if cfg!(windows) && e.kind() != io::ErrorKind::NotFound => {
            std::fs::remove_dir(link).map_err(|_| e)
        }
        r => r,
    }
}

/// Whether this OS checks each new file the first time it runs or loads it as code, at a cost
/// that grows with its size (macOS): a hard link to a file it checked already is not checked
/// again, a clone or copy is.
pub const CHECKS_NEW_CODE: bool = cfg!(target_os = "macos");

/// Whether `path` names a dynamic library by its extension (`.dylib`, `.so`, `.dll`).
pub fn is_dylib_name(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e == "dylib" || e == "so" || e == "dll")
}

/// Whether `path` is a file this OS can run: an executable bit on Unix; on Windows an existing
/// file (the caller names it with its extension, [`exe_name`]).
pub fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        #[cfg(unix)]
        Ok(m) => m.is_file() && m.permissions().mode() & 0o111 != 0,
        #[cfg(windows)]
        Ok(m) => m.is_file(),
        Err(_) => false,
    }
}

/// `name` as a program's file name here: `name.exe` on Windows (unless it has an extension
/// already), `name` elsewhere.
pub fn exe_name(name: &str) -> String {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty() || Path::new(name).extension().is_some() {
        name.to_string()
    } else {
        format!("{name}{suffix}")
    }
}

/// File name `name` without what makes it a program on Windows; the same elsewhere.
pub fn tool_name(name: &str) -> &str {
    if !cfg!(windows) {
        return name;
    }
    without_ext(name, &[".exe", ".cmd", ".bat"])
}

/// Whether `path` is a local socket (followed through a symlink on Unix). Windows: an AF_UNIX
/// socket is a reparse point that is not a symlink.
pub fn is_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        /// `FILE_ATTRIBUTE_REPARSE_POINT`.
        const REPARSE_POINT: u32 = 0x400;
        std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_attributes() & REPARSE_POINT != 0 && !m.file_type().is_symlink())
    }
}

/// An open file's identity, as [`file_id`] gives it.
pub fn file_id_of(f: &std::fs::File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = f.metadata()?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::handle_info(f).map(|(v, i, _)| (v, i))
    }
}

/// [`file_id`] of `path` itself, not following a symlink.
pub fn link_id(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = std::fs::symlink_metadata(path)?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let f = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        file_id_of(&f)
    }
}

/// A file's identity: (device, file number). Unix `st_dev`/`st_ino`; Windows the volume serial
/// number and file index (`GetFileInformationByHandle`, which needs the file opened). Follows
/// symlinks.
pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = std::fs::metadata(path)?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::file_id(path)
    }
}

/// What tells one file from another and a changed file from the same one, beyond what std's
/// `Metadata` holds on every OS: the device and file number, the number of hard links, and the
/// status-change time in ns since the epoch. Unix: `stat`'s `st_dev`, `st_ino`, `st_nlink` and
/// `st_ctime`; Windows: the volume serial number, file index, link count and change time of the
/// file opened (`GetFileInformationByHandle`, `FILE_BASIC_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub ctime_ns: i128,
}

impl Stat {
    /// (device, file number).
    pub fn id(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

#[cfg(unix)]
fn stat_from(m: &std::fs::Metadata) -> Stat {
    Stat {
        dev: m.dev(),
        ino: m.ino(),
        nlink: m.nlink(),
        ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
    }
}

/// [`Stat`] of `path`, symlinks followed.
pub fn stat(path: &Path) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        std::fs::metadata(path).map(|m| stat_from(&m))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::path_stat(path, true)
    }
}

/// [`Stat`] of `path` itself, a symlink not followed.
pub fn lstat(path: &Path) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        std::fs::symlink_metadata(path).map(|m| stat_from(&m))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::path_stat(path, false)
    }
}

/// [`Stat`] of `path`, whose metadata `m` was just read (followed or not, as `m` was): on Unix
/// taken from `m`, with no call of its own.
pub fn stat_of(path: &Path, m: &std::fs::Metadata) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        let _ = path;
        Ok(stat_from(m))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::path_stat(path, !m.file_type().is_symlink())
    }
}

/// An entry of a dir as [`list_counts`] tells it.
#[derive(Debug)]
pub struct ListedFile {
    pub name: std::ffi::OsString,
    pub is_dir: bool,
    pub links: u32,
    pub allocated: u64,
    /// The bytes of its blocks no clone shares (a regular file's, on a file system that knows).
    pub unshared: Option<u64>,
}

/// The entries of dir `d` with their sizes, read together (`getattrlistbulk`). `None` where
/// that can't be done.
#[cfg(target_os = "macos")]
pub fn list_counts(d: &Path) -> Option<Vec<ListedFile>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::OpenOptionsExt;
    const RETURNED_ATTRS: u32 = 0x8000_0000;
    const NAME: u32 = 0x1;
    const OBJTYPE: u32 = 0x8;
    const FILE_LINKCOUNT: u32 = 0x1;
    const FILE_ALLOCSIZE: u32 = 0x4;
    const PRIVATESIZE: u32 = 0x8;
    const ATTR_CMN_EXTENDED: u64 = 0x20;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    let dir = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(d)
        .ok()?;
    let mut req = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: RETURNED_ATTRS | NAME | OBJTYPE,
        volattr: 0,
        dirattr: 0,
        fileattr: FILE_LINKCOUNT | FILE_ALLOCSIZE,
        forkattr: PRIVATESIZE,
    };
    let u32_at = |b: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
    };
    let u64_at = |b: &[u8], at: usize| -> Option<u64> {
        let n = i64::from_ne_bytes(b.get(at..at + 8)?.try_into().ok()?);
        u64::try_from(n).ok()
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        // SAFETY: the descriptor is open; the call writes at most `buf.len()` bytes to `buf`.
        let n = unsafe {
            libc::getattrlistbulk(
                dir.as_raw_fd(),
                (&mut req as *mut libc::attrlist).cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                ATTR_CMN_EXTENDED,
            )
        };
        if n < 0 {
            return None;
        }
        if n == 0 {
            return Some(out);
        }
        let mut rest = &buf[..];
        for _ in 0..n {
            // An entry: its length, the attributes returned (five sets of bits), then those, in
            // the order of their bits; the name where its reference points.
            let len = u32_at(rest, 0)? as usize;
            let (e, more) = rest.split_at_checked(len)?;
            rest = more;
            let common = u32_at(e, 4)?;
            let (file, fork) = (u32_at(e, 16)?, u32_at(e, 20)?);
            if common & (NAME | OBJTYPE) != NAME | OBJTYPE {
                return None;
            }
            let start = 24 + usize::try_from(u32_at(e, 24)?).ok()?;
            let long = usize::try_from(u32_at(e, 28)?).ok()?;
            let name = e.get(start..start + long.checked_sub(1)?)?.to_vec();
            let kind = u32_at(e, 32)?;
            let mut at = 36;
            let (mut links, mut allocated, mut unshared) = (1, 0, None);
            if file & FILE_LINKCOUNT != 0 {
                links = u32_at(e, at)?;
                at += 4;
            }
            if file & FILE_ALLOCSIZE != 0 {
                allocated = u64_at(e, at)?;
                at += 8;
            }
            if fork & PRIVATESIZE != 0 && kind == VREG {
                unshared = u64_at(e, at);
            }
            out.push(ListedFile {
                name: std::ffi::OsString::from_vec(name),
                is_dir: kind == VDIR,
                links,
                allocated,
                unshared,
            });
        }
    }
}

/// The entries of dir `d` with their sizes, read together: macOS alone can.
#[cfg(not(target_os = "macos"))]
pub fn list_counts(_: &Path) -> Option<Vec<ListedFile>> {
    None
}

/// [`Stat`] of an open file.
pub fn fstat(f: &std::fs::File) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        f.metadata().map(|m| stat_from(&m))
    }
    #[cfg(windows)]
    {
        crate::sys::windows::handle_stat(f)
    }
}

/// What a dir's entry is, a symlink not followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// An entry of a dir, as [`list`] found it.
#[derive(Clone, Debug)]
pub struct Listed {
    pub name: std::ffi::OsString,
    pub kind: Kind,
    /// A regular file's stamp, if the system gave it with the listing (macOS).
    pub stamp: Option<crate::hashcache::Stamp>,
}

/// The entries of `dir`, in no order; one that vanishes meanwhile is left out. On macOS a few
/// calls read a dir's names and its files' stamps, where a stat per file costs a call each.
pub fn list(dir: &Path) -> io::Result<Vec<Listed>> {
    #[cfg(target_os = "macos")]
    if let Some(all) = bulk::list(dir)? {
        return Ok(all);
    }
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let kind = match e.and_then(|e| Ok((e.file_name(), e.file_type()?))) {
            Ok((name, t)) => Listed {
                name,
                kind: match t {
                    t if t.is_symlink() => Kind::Symlink,
                    t if t.is_dir() => Kind::Dir,
                    t if t.is_file() => Kind::File,
                    _ => Kind::Other,
                },
                stamp: None,
            },
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e),
        };
        out.push(kind);
    }
    Ok(out)
}

/// `getattrlistbulk`: a dir's entries with their attributes.
#[cfg(target_os = "macos")]
mod bulk {
    use super::*;
    use crate::hashcache::Stamp;
    use std::os::fd::AsRawFd;

    const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
        | libc::ATTR_CMN_NAME
        | ERROR
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_CHGTIME
        | libc::ATTR_CMN_FILEID;
    const FILE: u32 = libc::ATTR_FILE_DATALENGTH;
    /// `ATTR_CMN_ERROR` (`sys/attr.h`).
    const ERROR: u32 = 0x2000_0000;

    /// The next `N` bytes of `b`, taken off it.
    fn take<const N: usize>(b: &mut &[u8]) -> Option<[u8; N]> {
        let (head, rest) = b.split_first_chunk::<N>()?;
        *b = rest;
        Some(*head)
    }

    fn u32_of(b: &mut &[u8]) -> Option<u32> {
        take(b).map(u32::from_ne_bytes)
    }

    /// A `timespec`, in nanoseconds since the epoch.
    fn time_of(b: &mut &[u8]) -> Option<i128> {
        let secs = i64::from_ne_bytes(take(b)?);
        let ns = i64::from_ne_bytes(take(b)?);
        Some(i128::from(secs) * 1_000_000_000 + i128::from(ns))
    }

    /// The entry `e` (its bytes after its length), attributes in the order `getattrlist(2)`
    /// gives them. `None` if it lacks one that was asked for.
    fn entry(e: &[u8]) -> Option<Listed> {
        let b = &mut &e[..];
        let common = u32_of(b)?;
        let _volume = u32_of(b)?;
        let _dir = u32_of(b)?;
        let file = u32_of(b)?;
        let _fork = u32_of(b)?;
        let wanted = COMMON & !(libc::ATTR_CMN_RETURNED_ATTRS | ERROR);
        // An error attribute says that this entry's others could not be read.
        if common & ERROR != 0 || common & wanted != wanted {
            return None;
        }
        // The name: its offset from here, and its length with the NUL.
        let at = e.len() - b.len();
        let offset = i32::from_ne_bytes(take(b)?);
        let len = u32_of(b)? as usize;
        let start = at.checked_add_signed(offset as isize)?;
        let name = e.get(start..start.checked_add(len.checked_sub(1)?)?)?;
        let kind = match u32_of(b)? {
            VREG => Kind::File,
            VDIR => Kind::Dir,
            VLNK => Kind::Symlink,
            _ => Kind::Other,
        };
        let (mtime_ns, ctime_ns) = (time_of(b)?, time_of(b)?);
        let ino = u64::from_ne_bytes(take(b)?);
        let stamp = match kind {
            Kind::File if file & FILE == 0 => return None,
            Kind::File => Some(Stamp {
                size: u64::from_ne_bytes(take(b)?),
                mtime_ns,
                ino,
                ctime_ns,
            }),
            _ => None,
        };
        Some(Listed {
            name: std::ffi::OsStr::from_bytes(name).to_owned(),
            kind,
            stamp,
        })
    }

    /// `enum vtype` (`sys/vnode.h`).
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    /// [`super::list`]; `None` if this file system can't, or an entry's attributes could not be
    /// read.
    pub fn list(dir: &Path) -> io::Result<Option<Vec<Listed>>> {
        let f = std::fs::File::open(dir)?;
        let mut attrs = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: COMMON,
            volattr: 0,
            dirattr: 0,
            fileattr: FILE,
            forkattr: 0,
        };
        let mut buf = vec![0u8; 32 * 1024];
        let mut out = Vec::new();
        loop {
            // SAFETY: the dir is open; `attrs` is a whole attrlist; the kernel writes at most
            // `buf.len()` bytes to `buf`.
            let n = unsafe {
                libc::getattrlistbulk(
                    f.as_raw_fd(),
                    (&raw mut attrs).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if n == 0 {
                return Ok(Some(out));
            }
            if n < 0 {
                match io::Error::last_os_error() {
                    e if e.kind() == io::ErrorKind::Interrupted => continue,
                    _ => return Ok(None),
                }
            }
            let mut rest = &buf[..];
            for _ in 0..n {
                let Some(len) = u32_of(&mut &rest[..]).map(|l| l as usize) else {
                    return Ok(None);
                };
                let Some(found) = rest.get(4..len).and_then(entry) else {
                    return Ok(None);
                };
                out.push(found);
                rest = &rest[len..];
            }
        }
    }
}

/// The device `path` (followed) is on: [`Stat::dev`].
pub fn device(path: &Path) -> io::Result<u64> {
    stat(path).map(|s| s.dev)
}

/// Whether `path` itself (a symlink not followed) belongs to this user: its owner is the
/// effective uid; on Windows its owner is this user's SID, or the Administrators group for a
/// process running elevated as a member of it.
pub fn is_mine(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() == crate::sys::euid())
    }
    #[cfg(windows)]
    {
        crate::sys::acl::owned_by_me(path).unwrap_or(false)
    }
}

/// Make dir `path` (followed) private to this user: mode 0700 on Unix; on Windows an access
/// list, not inherited, of this user, SYSTEM and the Administrators group, each with full
/// control of the dir and all it holds.
pub fn make_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        crate::sys::acl::make_private(path)
    }
}

/// Set the last-modified time of the file at `path`, which may be read-only, to now.
pub fn touch(path: &Path) -> io::Result<()> {
    // One call where opening the file takes three.
    #[cfg(target_os = "macos")]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let time = |tv_sec, tv_nsec| libc::timespec { tv_sec, tv_nsec };
        let times = [
            time(0, libc::UTIME_OMIT),
            time(now.as_secs() as _, now.subsec_nanos().into()),
        ];
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: the path is NUL-terminated and `times` has the two times the call reads.
        match unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    touch_open(path)
}

#[cfg(not(target_os = "macos"))]
fn touch_open(path: &Path) -> io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES;
        o.access_mode(FILE_WRITE_ATTRIBUTES);
    }
    o.open(path)?.set_modified(std::time::SystemTime::now())
}

/// Whether the dir `path` (followed) may be there: false once it is told to be missing, or no
/// dir. An error that tells neither (interrupted, not permitted, an I/O error) is no reason to
/// take it for gone.
pub fn dir_not_gone(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.is_dir(),
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ),
    }
}

/// The mount points of the file systems mounted now, from the kernel's table: touches no drive.
#[cfg(target_os = "macos")]
pub fn mount_points() -> Vec<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: without a buffer the call counts them.
    let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    // Room for some mounted since.
    let mut all: Vec<libc::statfs> = Vec::with_capacity(usize::try_from(n).unwrap_or(0) + 8);
    let size = all.capacity() * size_of::<libc::statfs>();
    // SAFETY: the buffer holds `size` bytes, and the call returns how many entries it filled.
    unsafe {
        let n = libc::getfsstat(all.as_mut_ptr(), size as libc::c_int, libc::MNT_NOWAIT);
        all.set_len(usize::try_from(n).unwrap_or(0).min(all.capacity()));
    }
    (all.iter())
        .map(|s| {
            // SAFETY: the kernel ends the name with a NUL.
            let name = unsafe { std::ffi::CStr::from_ptr(s.f_mntonname.as_ptr()) };
            std::ffi::OsStr::from_bytes(name.to_bytes()).into()
        })
        .collect()
}

/// The mount points of the file systems mounted now, from the kernel's table: touches no drive.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn mount_points() -> Vec<std::path::PathBuf> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    crate::storage::mountinfo_points(&table)
}

/// Remove the file `path`, read-only or not. Windows removes a read-only one by itself only on
/// NTFS and the like: on FAT, exFAT and many network drives the attribute goes first (and comes
/// back if the file stays).
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let res = std::fs::remove_file(path);
    #[cfg(windows)]
    if let Err(e) = &res
        && e.kind() == io::ErrorKind::PermissionDenied
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.permissions().readonly())
        && set_mode(path, 0o644).is_ok()
    {
        let again = std::fs::remove_file(path);
        if again.is_err() {
            let _ = set_mode(path, 0o444);
        }
        return again;
    }
    res
}

/// Rename `from` to `to`, replacing it. On Windows that is refused for a while after either
/// file was written: a virus scanner reading it has it open, or the OS keeps it mapped with
/// nobody holding it. A `to` kept so is removed first, which is not refused (never when it is
/// `from` that can't be moved: `to` would be lost); then it is tried again for up to half a
/// second.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    for ms in [0, 1, 2, 5, 10, 20, 50, 100, 150, 200] {
        match std::fs::rename(from, to) {
            Err(e) if crate::sys::windows::held_open(&e) => {
                if e.kind() == io::ErrorKind::PermissionDenied && can_move(from) {
                    let _ = std::fs::remove_file(to);
                }
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            r => return r,
        }
    }
    std::fs::rename(from, to)
}

/// Whether nothing that has `p` open keeps it from being renamed.
#[cfg(windows)]
fn can_move(p: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_BACKUP_SEMANTICS};
    (std::fs::OpenOptions::new().access_mode(DELETE))
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
        .is_ok()
}

/// Create dir `path` and its missing parents, private to this user ([`make_private`]; on Windows
/// the first dir made gets the access list and the others inherit it, on a volume that has
/// access lists). Dirs already there stay as they are.
pub fn create_private(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let first = (path.ancestors())
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .last();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    #[cfg(windows)]
    if let Some(first) = first {
        let _ = make_private(first);
    }
    Ok(())
}

/// Who other than this user can write into dir `path` (followed), in words; `None` if nobody
/// can. Unix: any user (world-writable), or its group unless that group is private to this
/// user. Windows: any account but this user, SYSTEM and the Administrators group that its
/// access list lets add, delete or change entries, or change the list itself.
pub fn others_can_write(path: &Path) -> io::Result<Option<String>> {
    #[cfg(unix)]
    {
        let m = std::fs::metadata(path)?;
        // SAFETY: getegid cannot fail.
        let gid = unsafe { libc::getegid() };
        Ok(if m.mode() & 0o002 != 0 {
            Some("any user can write to it".to_string())
        } else if m.mode() & 0o020 != 0
            && !(m.gid() == gid && crate::sys::own_private_group(m.gid()))
        {
            Some(format!("group {} can write to it", m.gid()))
        } else {
            None
        })
    }
    #[cfg(windows)]
    {
        crate::sys::acl::others_can_write(path)
    }
}

/// The owner of `path` itself, in words (`uid 501`; on Windows the account), for messages.
pub fn owner_text(path: &Path) -> String {
    #[cfg(unix)]
    {
        std::fs::symlink_metadata(path).map_or_else(|_| "?".into(), |m| format!("uid {}", m.uid()))
    }
    #[cfg(windows)]
    {
        crate::sys::acl::owner_name(path).unwrap_or_else(|| "?".into())
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, OsString};
    use std::fs::{DirBuilder, FileType, Metadata, OpenOptions, Permissions};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// `std::os::unix::fs::PermissionsExt`: the read-only attribute as a mode.
    pub trait PermissionsExt {
        fn mode(&self) -> u32;
        fn set_mode(&mut self, mode: u32);
    }

    impl PermissionsExt for Permissions {
        fn mode(&self) -> u32 {
            if self.readonly() { 0o444 } else { 0o644 }
        }

        fn set_mode(&mut self, mode: u32) {
            self.set_readonly(mode & 0o222 == 0);
        }
    }

    /// `std::os::unix::fs::OpenOptionsExt::mode`: no mode bits on Windows.
    pub trait OpenOptionsExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
    }

    impl OpenOptionsExt for OpenOptions {
        fn mode(&mut self, _mode: u32) -> &mut Self {
            self
        }
    }

    /// `std::os::unix::fs::DirBuilderExt`: no mode bits on Windows.
    pub trait DirBuilderExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
    }

    impl DirBuilderExt for DirBuilder {
        fn mode(&mut self, _mode: u32) -> &mut Self {
            self
        }
    }

    /// `std::os::unix::fs::FileTypeExt`: Windows has no FIFOs, and an AF_UNIX socket is a
    /// reparse point std does not tell apart.
    pub trait FileTypeExt {
        fn is_fifo(&self) -> bool;
        fn is_socket(&self) -> bool;
    }

    impl FileTypeExt for FileType {
        fn is_fifo(&self) -> bool {
            false
        }

        fn is_socket(&self) -> bool {
            false
        }
    }

    /// (seconds, nanoseconds) of `t` since the Unix epoch, negative before it.
    fn split(t: Option<SystemTime>) -> (i64, i64) {
        match t {
            Some(t) => match t.duration_since(UNIX_EPOCH) {
                Ok(d) => (d.as_secs() as i64, i64::from(d.subsec_nanos())),
                Err(e) => {
                    let d = e.duration();
                    (-(d.as_secs() as i64), -i64::from(d.subsec_nanos()))
                }
            },
            None => (0, 0),
        }
    }

    /// `std::os::unix::fs::MetadataExt`, from what a Windows `Metadata` holds (see the module
    /// doc).
    pub trait MetadataExt {
        fn dev(&self) -> u64;
        fn ino(&self) -> u64;
        fn mode(&self) -> u32;
        fn nlink(&self) -> u64;
        fn uid(&self) -> u32;
        fn gid(&self) -> u32;
        fn size(&self) -> u64;
        fn mtime(&self) -> i64;
        fn mtime_nsec(&self) -> i64;
        fn ctime(&self) -> i64;
        fn ctime_nsec(&self) -> i64;
        fn atime(&self) -> i64;
    }

    impl MetadataExt for Metadata {
        fn dev(&self) -> u64 {
            0
        }

        fn ino(&self) -> u64 {
            0
        }

        fn mode(&self) -> u32 {
            let rw = if self.permissions().readonly() {
                0o444
            } else {
                0o644
            };
            if self.is_dir() { rw | 0o111 } else { rw }
        }

        fn nlink(&self) -> u64 {
            1
        }

        fn uid(&self) -> u32 {
            crate::sys::euid()
        }

        fn gid(&self) -> u32 {
            0
        }

        fn size(&self) -> u64 {
            self.len()
        }

        fn mtime(&self) -> i64 {
            split(self.modified().ok()).0
        }

        fn mtime_nsec(&self) -> i64 {
            split(self.modified().ok()).1
        }

        fn ctime(&self) -> i64 {
            split(self.modified().ok()).0
        }

        fn ctime_nsec(&self) -> i64 {
            split(self.modified().ok()).1
        }

        fn atime(&self) -> i64 {
            split(self.accessed().ok()).0
        }
    }

    /// `std::os::unix::ffi::OsStrExt`: the OS string's encoded bytes (WTF-8 on Windows, UTF-8
    /// for any valid Unicode name).
    pub trait OsStrExt {
        fn as_bytes(&self) -> &[u8];
        fn from_bytes(b: &[u8]) -> &Self;
    }

    impl OsStrExt for OsStr {
        fn as_bytes(&self) -> &[u8] {
            self.as_encoded_bytes()
        }

        /// Bytes that are not UTF-8 read as U+FFFD.
        fn from_bytes(b: &[u8]) -> &OsStr {
            match std::str::from_utf8(b) {
                Ok(s) => OsStr::new(s),
                Err(_) => OsStr::new("\u{FFFD}"),
            }
        }
    }

    /// `std::os::unix::ffi::OsStringExt`.
    pub trait OsStringExt {
        fn from_vec(v: Vec<u8>) -> Self;
        fn into_vec(self) -> Vec<u8>;
    }

    impl OsStringExt for OsString {
        fn from_vec(v: Vec<u8>) -> OsString {
            match String::from_utf8(v) {
                Ok(s) => s.into(),
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned().into(),
            }
        }

        fn into_vec(self) -> Vec<u8> {
            self.into_encoded_bytes()
        }
    }
}

/// `o` set to open a symlink (or other link) itself, never what it points at, and to keep the
/// file from programs this process runs.
pub fn no_follow(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::custom_flags(o, libc::O_NOFOLLOW | libc::O_CLOEXEC)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        std::os::windows::fs::OpenOptionsExt::custom_flags(o, FILE_FLAG_OPEN_REPARSE_POINT)
    }
}

/// Whether `p` is on a drive of another machine (NFS, SMB, ...), which several may share. No for
/// one that can't be asked.
// The field widths differ between platforms.
#[allow(clippy::unnecessary_cast)]
pub fn on_network(p: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: statfs writes only into the struct we pass; the path is NUL-terminated.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return false;
        }
        #[cfg(target_os = "macos")]
        return st.f_flags & libc::MNT_LOCAL as u32 == 0;
        #[cfg(not(target_os = "macos"))]
        {
            // NFS, SMB, CIFS, SMB2, 9P, AFS, Ceph, Lustre, GPFS, and FUSE (sshfs and such).
            const NETWORK: [u32; 10] = [
                0x6969,
                0x517B,
                0xFF53_4D42,
                0xFE53_4D42,
                0x0102_1997,
                0x5346_414F,
                0x00C3_6400,
                0x0BD0_0BD0,
                0x4750_4653,
                0x6573_5546,
            ];
            NETWORK.contains(&(st.f_type as u32))
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
        use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
        let w = crate::sys::windows::wide_path(p);
        let mut root = [0u16; 512];
        // SAFETY: NUL-terminated paths; the first call writes at most `root.len()` units.
        unsafe {
            GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
                && GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE
        }
    }
}

/// Whether the drive `p` is on is mounted without owners (macOS's "Ignore ownership on this
/// volume", on by default for an external one): to each user all on it is his own, whatever its
/// mode. No for one that can't be asked, and elsewhere.
pub fn ignores_owners(p: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: statfs writes only into the struct we pass; the path is NUL-terminated.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return false;
        }
        st.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = p;
        false
    }
}

/// The size of the volume holding `p` and the bytes on it this user may still use.
// The field widths differ between platforms.
#[allow(clippy::unnecessary_cast)]
pub fn volume_space(p: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        // macOS's statvfs keeps the low 32 bits of the counts: wrong from 16 TiB on.
        #[cfg(target_os = "macos")]
        let (st, block) = {
            // SAFETY: statfs writes only into the struct we pass; the path is NUL-terminated.
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
                return None;
            }
            (st, st.f_bsize)
        };
        #[cfg(not(target_os = "macos"))]
        let (st, block) = {
            // SAFETY: statvfs writes only into the struct we pass; the path is NUL-terminated.
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
                return None;
            }
            (st, st.f_frsize)
        };
        let total = (st.f_blocks as u64).saturating_mul(block as u64);
        let avail = (st.f_bavail as u64).saturating_mul(block as u64);
        Some((total, avail))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w = crate::sys::windows::wide_path(p);
        let (mut avail, mut total) = (0u64, 0u64);
        // SAFETY: a NUL-terminated path; the call writes the two counts.
        let ok = unsafe {
            GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, std::ptr::null_mut())
        };
        (ok != 0).then_some((total, avail))
    }
}

/// Read into `buf` from `f` at offset `off` (Windows moves the file's cursor too).
pub fn read_at(f: &std::fs::File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(f, buf, off)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(f, buf, off)
    }
}

/// `p` as a program's path here: on Windows `.exe` added when it has no extension; as is
/// elsewhere.
pub fn exe_path(p: &Path) -> std::path::PathBuf {
    if cfg!(windows) && p.extension().is_none() {
        p.with_extension(std::env::consts::EXE_EXTENSION)
    } else {
        p.to_path_buf()
    }
}

/// `p` without the Windows verbatim prefix `canonicalize` gives (`\\?\C:\x` is `C:\x`,
/// `\\?\UNC\h\s` is `\\h\s`); as is elsewhere and when the plain form would mean another
/// path.
pub fn simplified(p: &Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let s = p.as_os_str().to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let drive = rest.as_bytes();
            let plain = if let Some(unc) = rest.strip_prefix(r"UNC\") {
                Some(format!(r"\\{unc}"))
            } else if drive.len() >= 3
                && drive[0].is_ascii_alphabetic()
                && drive[1] == b':'
                && drive[2] == b'\\'
            {
                Some(rest.to_string())
            } else {
                None
            };
            if let Some(plain) = plain.filter(|q| q.len() < 260 && !q.contains(r"\.\")) {
                return plain.into();
            }
        }
    }
    p.to_path_buf()
}

/// Whether `path`'s file name is program `name`: `name` itself, or on Windows also
/// `name.exe` (in any case).
pub fn is_program_named(path: &Path, name: &str) -> bool {
    let Some(file) = path.file_name() else {
        return false;
    };
    if file == name {
        return true;
    }
    cfg!(windows)
        && file
            .to_str()
            .is_some_and(|f| f.eq_ignore_ascii_case(&format!("{name}.exe")))
}

/// The name `argv0` runs a program as: its file name, without the `.exe` (in any case) Windows
/// gives it. `None` if it has no file name or that is not UTF-8.
pub fn program_name(argv0: &std::ffi::OsStr) -> Option<&str> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    Some(if cfg!(windows) {
        without_exe(name)
    } else {
        name
    })
}

/// File name `name` without its `.exe`, in any case, unless that is all of it.
fn without_exe(name: &str) -> &str {
    without_ext(name, &[".exe"])
}

/// File name `name` without the one of `exts` (four bytes each) it ends in, in any case, unless
/// that is all of it.
fn without_ext<'a>(name: &'a str, exts: &[&str]) -> &'a str {
    let is_one = |ext: &str| exts.iter().any(|e| ext.eq_ignore_ascii_case(e));
    match (name.len().checked_sub(4)).and_then(|n| name.split_at_checked(n)) {
        Some((stem, ext)) if !stem.is_empty() && is_one(ext) => stem,
        _ => name,
    }
}

/// Bytes every mmrc binary holds, by which [`is_mmrc_binary`] knows one: a link to mmrc on
/// Windows is a hard link or a copy, not a symlink naming it.
static PROGRAM_MARK: &[u8] = b"\0mmrc-program-mark:7c1f0e9a4b2d6e83a5f1c0d9e7b3a6f2\0";

/// Whether file `p` is a mmrc binary (any version): it holds [`PROGRAM_MARK`].
pub fn is_mmrc_binary(p: &Path) -> bool {
    std::fs::read(p).is_ok_and(|b| memchr::memmem::find(&b, PROGRAM_MARK).is_some())
}

/// Whether `a` runs the same program as `b`: the same file (a symlink to it, or on Windows a
/// hard link), or on Windows a copy of it (the same size and bytes).
pub fn same_program(a: &Path, b: &Path) -> bool {
    match (file_id(a), file_id(b)) {
        (Ok(x), Ok(y)) if x == y => return true,
        (Ok(_), Ok(_)) => {}
        _ => return false,
    }
    cfg!(windows)
        && match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(x), Ok(y)) if x.is_file() && y.is_file() && x.len() == y.len() => {
                matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
            }
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing has every entry of the dir, with the stamp a stat of the file gives.
    #[test]
    fn a_listing_is_what_stat_says() {
        use crate::hashcache::Stamp;
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let at = |n: &str| d.path().join(n);
        let mut names: Vec<String> = Vec::new();
        // More than one call's worth, of many name lengths, some empty files among them.
        for i in 0..700 {
            names.push(format!("file-{i}-é{}", "x".repeat(i % 97)));
            std::fs::write(at(names.last().unwrap()), vec![7u8; i % 5 * 1000]).unwrap();
        }
        std::fs::create_dir(at("dir")).unwrap();
        names.push("dir".into());
        #[cfg(unix)]
        for (link, to) in [
            ("to-file", "grown"),
            ("to-dir", "dir"),
            ("dangling", "none"),
        ] {
            symlink(to, at(link)).unwrap();
            names.push(link.into());
        }
        // One just written and still open for writing.
        let mut grown = std::fs::File::create(at("grown")).unwrap();
        names.push("grown".into());
        for round in 0..3 {
            grown.write_all(&[round; 12_345]).unwrap();
            let all = list(d.path()).unwrap();
            let mut found: Vec<String> = (all.iter())
                .map(|e| e.name.to_str().unwrap().to_string())
                .collect();
            found.sort();
            names.sort();
            assert_eq!(found, names);
            for e in &all {
                let p = d.path().join(&e.name);
                let m = std::fs::symlink_metadata(&p).unwrap();
                let is = match e.kind {
                    Kind::File => m.is_file(),
                    Kind::Dir => m.is_dir(),
                    Kind::Symlink => m.is_symlink(),
                    Kind::Other => false,
                };
                assert!(is, "{e:?}");
                assert_eq!(
                    e.stamp.is_some(),
                    cfg!(target_os = "macos") && m.is_file(),
                    "{e:?}"
                );
                if let Some(s) = e.stamp {
                    assert_eq!(s, Stamp::of_path(&p).unwrap(), "{e:?}");
                }
            }
        }
        let gone = list(&at("none")).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
        assert!(list(&at("grown")).is_err());
        assert!(list(&at("dir")).unwrap().is_empty());
    }

    /// Touching dates a read-only file now, and changes nothing else of it.
    #[test]
    fn a_touch_dates_a_read_only_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, "text").unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let old = std::time::SystemTime::now() - hour;
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_times(
            std::fs::FileTimes::new()
                .set_accessed(old)
                .set_modified(old),
        )
        .unwrap();
        drop(f);
        set_mode(&p, 0o444).unwrap();
        let before = std::fs::metadata(&p).unwrap();
        touch(&p).unwrap();
        let now = std::fs::metadata(&p).unwrap();
        assert!(now.modified().unwrap() > old + hour / 2);
        assert_eq!(now.accessed().unwrap(), before.accessed().unwrap());
        assert_eq!(now.permissions(), before.permissions());
        assert!(touch(&d.path().join("none")).is_err());
        set_mode(&p, 0o644).unwrap();
    }

    /// A `from` held open is not moved, and `to` is still there.
    #[cfg(windows)]
    #[test]
    fn a_rename_refused_for_its_source_keeps_the_target() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tempfile::tempdir().unwrap();
        let (from, to) = (d.path().join("from"), d.path().join("to"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        let held = (std::fs::OpenOptions::new().read(true).share_mode(1))
            .open(&from)
            .unwrap();
        assert!(rename(&from, &to).is_err());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "old");
        drop(held);
        rename(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
    }

    #[test]
    fn a_name_loses_its_exe_whatever_its_characters() {
        for (name, stem) in [
            ("mmrc.exe", "mmrc"),
            ("MMRC.EXE", "MMRC"),
            ("mmrc", "mmrc"),
            (".exe", ".exe"),
            ("日本", "日本"),
            ("日本.exe", "日本"),
            ("é.é", "é.é"),
        ] {
            assert_eq!(without_exe(name), stem);
        }
        // A tool's scripts too, on Windows only.
        for name in ["cc.cmd", "cc.CMD", "cc.Bat", "cc.EXE"] {
            assert_eq!(without_ext(name, &[".exe", ".cmd", ".bat"]), "cc");
            assert_eq!(tool_name(name), if cfg!(windows) { "cc" } else { name });
        }
        assert_eq!(without_exe("cc.cmd"), "cc.cmd");
    }

    /// Extents marked shared count nothing; the rest their length.
    #[test]
    fn shared_extents_not_counted() {
        let extents = [(4096, 0), (8192, 0x2000), (4096, 0x2001), (100, 0x1)];
        assert_eq!(unshared(extents.into_iter()), 4196);
        assert_eq!(unshared(std::iter::empty()), 0);
    }

    /// Runs referenced more than once, and holes, count nothing; the rest their clusters.
    #[test]
    fn clusters_referenced_once_counted() {
        let runs = [(4, 100, 1), (10, 200, 2), (12, -1, 0), (15, 300, 1)];
        assert_eq!(clusters_unshared(0, runs.into_iter()), 4 + 3);
        assert_eq!(clusters_unshared(20, [(24, 7, 3)].into_iter()), 0);
        assert_eq!(clusters_unshared(20, [(24, 7, 1)].into_iter()), 4);
        assert_eq!(clusters_unshared(0, std::iter::empty()), 0);
    }

    /// The root is among the mount points.
    #[cfg(unix)]
    #[test]
    fn mount_points_are_listed() {
        let all = mount_points();
        assert!(all.iter().any(|m| m == Path::new("/")), "{all:?}");
    }

    /// A dir is gone when it is missing or no dir, not when it can't be read.
    #[test]
    fn an_unreadable_dir_is_not_gone() {
        let d = tempfile::tempdir().unwrap();
        let inner = d.path().join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(d.path().join("f"), "x").unwrap();
        assert!(dir_not_gone(&inner));
        for gone in ["none", "none/x", "f", "f/x"] {
            assert!(!dir_not_gone(&d.path().join(gone)), "{gone}");
        }
        #[cfg(unix)]
        {
            set_mode(&d.path().join("a"), 0o000).unwrap();
            assert!(dir_not_gone(&inner));
            set_mode(&d.path().join("a"), 0o700).unwrap();
        }
    }

    #[test]
    fn removes_a_read_only_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        set_mode(&f, 0o444).unwrap();
        remove_file(&f).unwrap();
        assert!(!f.exists());
        assert_eq!(remove_file(&f).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn touches_a_read_only_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(5000);
        std::fs::File::options()
            .write(true)
            .open(&f)
            .and_then(|f| f.set_modified(old))
            .unwrap();
        set_mode(&f, 0o444).unwrap();
        touch(&f).unwrap();
        let m = std::fs::metadata(&f).unwrap();
        assert!(m.modified().unwrap() > old + std::time::Duration::from_secs(4000));
        assert!(m.permissions().readonly());
        assert!(touch(&d.path().join("none")).is_err());
        set_mode(&f, 0o644).unwrap();
    }

    /// Every dir made is private, whoever may write to the one above them, which stays as it was.
    #[test]
    fn dirs_made_private() {
        let d = tempfile::tempdir().unwrap();
        let shared = d.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        #[cfg(unix)]
        set_mode(&shared, 0o777).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("icacls")
                .arg(&shared)
                .args(["/grant", "*S-1-1-0:(OI)(CI)F"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        let inner = shared.join("a/b");
        create_private(&inner).unwrap();
        create_private(&inner).unwrap();
        assert!(others_can_write(&shared).unwrap().is_some());
        for made in [&shared.join("a"), &inner] {
            assert_eq!(others_can_write(made).unwrap(), None);
            #[cfg(unix)]
            assert_eq!(std::fs::metadata(made).unwrap().mode() & 0o777, 0o700);
        }
    }

    /// A file of its own counts its extents' bytes, its allocated blocks; a reflink of it (where
    /// the file system has them) shares every extent.
    #[cfg(target_os = "linux")]
    #[test]
    fn extents_read_from_the_file_system() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, vec![3u8; 256 << 10]).unwrap();
        let f = std::fs::File::open(&p).unwrap();
        f.sync_all().unwrap();
        let m = std::fs::metadata(&p).unwrap();
        match extents_unshared(&f) {
            Some(n) => assert_eq!(n, allocated(&m), "{}", d.path().display()),
            None => eprintln!("no extents to read in {}: skipped", d.path().display()),
        }
        let c = d.path().join("c");
        if crate::fsutil::clone_file_raw(&p, &c).is_ok() {
            let mc = std::fs::metadata(&c).unwrap();
            assert_eq!(unshared_bytes(&c, &mc), Some(0));
            assert_eq!(unshared_bytes(&p, &m), Some(0));
        }
    }
}
