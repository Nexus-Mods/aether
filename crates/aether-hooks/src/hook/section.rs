//! Sections and views: `NtCreateSection`, `NtMapViewOfSection`, `NtUnmapViewOfSection`(`Ex`),
//! `NtFlushVirtualMemory`.
#![deny(unsafe_op_in_unsafe_fn)]

use super::{
    ShimIoGuard, TRAMP_CREATE_SECTION, TRAMP_FLUSH_VIEW, TRAMP_MAP_VIEW, TRAMP_UNMAP_VIEW,
    TRAMP_UNMAP_VIEW_EX,
};
use crate::ntdef::{
    NtCreateSectionFn, ObjectAttributes, SEC_IMAGE, STATUS_INVALID_FILE_FOR_SECTION,
    STATUS_INVALID_HANDLE, STATUS_NOT_MAPPED_DATA, STATUS_NOT_MAPPED_VIEW, STATUS_SECTION_TOO_BIG,
    STATUS_SUCCESS, STATUS_UNSUCCESSFUL,
};
use crate::synth_file::FileView;
use core::ffi::c_void;
use windows_sys::Win32::Foundation::{HANDLE, NTSTATUS};

/// Back a VFS-served PE with a real file so the kernel can build the image
/// section, and return the trampoline's status.
///
/// `None` means the backing file could not be produced, and the caller should
/// fall back to the manual mapper.
///
/// The cache is keyed on the vpath and the image's bytes
/// ([`aether_pe::image_cache_name`]), so an assembly loaded repeatedly
/// materialises once and a changed build of the same size never reuses it.
/// Files live in the session's state directory ([`pe_cache_dir`]) and are left for the host to
/// reclaim; they are content, not secrets, and the process
/// may still have sections open on them at exit.
#[allow(clippy::too_many_arguments)]
unsafe fn real_image_section(
    pe: &[u8],
    file_handle: HANDLE,
    section_handle: *mut HANDLE,
    access: u32,
    oa: *const ObjectAttributes,
    max_size: *mut i64,
    page_prot: u32,
    alloc_attrs: u32,
    tramp: NtCreateSectionFn,
) -> Option<NTSTATUS> {
    use std::os::windows::io::AsRawHandle;

    // Our own file I/O must not re-enter the hooks that brought us here.
    let _io = ShimIoGuard::enter();

    let vpath = crate::synth_file::abs_path(file_handle as isize)?;
    // Named by the vpath and the image's bytes: a same-size different build
    // (a patch, an update) never reuses a stale copy.
    let name = aether_pe::image_cache_name(&vpath, pe);
    let dir = pe_cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(&name);

    // Write once. A concurrent writer would be writing identical bytes, but a
    // reader must never see a half-written image, so build beside it and rename.
    let good =
        |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).ok() == Some(pe.len() as u64);
    if !good(&path) {
        let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, pe).ok()?;
        // Rename is atomic within a directory; an existing good file wins.
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            if !good(&path) {
                return None;
            }
        }
    }

    // GENERIC_READ | GENERIC_EXECUTE. An *image* section requires execute
    // access on the backing file; a plain `File::open` grants only read and
    // `NtCreateSection` answers STATUS_ACCESS_DENIED (0xC0000022).
    use std::os::windows::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .access_mode(0x8000_0000 | 0x2000_0000)
        .share_mode(0x0000_0001 | 0x0000_0002) // FILE_SHARE_READ | FILE_SHARE_WRITE
        .open(&path)
        .ok()?;
    // SAFETY: the original NT function, called with valid NT arguments.
    let st = unsafe {
        tramp(
            section_handle,
            access,
            oa,
            max_size,
            page_prot,
            alloc_attrs,
            f.as_raw_handle() as HANDLE,
        )
    };
    // The section holds its own reference to the file object, so closing ours
    // here (on drop) does not disturb it.
    if st < 0 {
        return None;
    }
    Some(st)
}

/// Map a FUSE synthetic file into a synthetic section.
///
/// - **SEC_IMAGE**: map PE from director bytes (rare; PEs usually host-tramped).
/// - **Data ≤256 MiB**: eager stream into a private mapping (primary stack is
///   expanded to 16 MiB by aether-inject — matches the known-good director-only path).
/// - **Data >256 MiB**: lazy demand-page (reserve + warm + VEH) so multi‑GiB BSAs
///   never full-preload.
#[allow(clippy::too_many_arguments)]
unsafe fn fuse_create_section(
    section_handle: *mut HANDLE,
    access: u32,
    oa: *const ObjectAttributes,
    max_size: *mut i64,
    page_prot: u32,
    alloc_attrs: u32,
    file_handle: HANDLE,
    tramp: NtCreateSectionFn,
) -> NTSTATUS {
    let Some(FileView {
        fh, size, is_dir, ..
    }) = crate::synth_file::lookup(file_handle as isize)
    else {
        return STATUS_INVALID_HANDLE;
    };
    if is_dir || size == 0 {
        return STATUS_INVALID_FILE_FOR_SECTION;
    }
    // SEC_IMAGE: map PE image from director bytes.
    if alloc_attrs & SEC_IMAGE != 0 {
        if size > 256 * 1024 * 1024 {
            return STATUS_INVALID_FILE_FOR_SECTION;
        }
        let Some(client) = crate::director::global() else {
            return STATUS_UNSUCCESSFUL;
        };
        let mut pe = vec![0u8; size as usize];
        // Whole or not at all, as a data section's fill (docs/wire.md 3.4.4):
        // a truncated image is not the file.
        if !read_whole_retrying(client, fh, &mut pe) {
            crate::hookstats::note_section_failure(crate::hookstats::SectionFailure::ImageRead);
            return STATUS_UNSUCCESSFUL;
        }
        if !aether_pe::pe_looks_like_image(&pe) {
            return STATUS_INVALID_FILE_FOR_SECTION;
        }

        // Preferred path: write the bytes to a real file and let the kernel
        // build the image section.
        //
        // The manual mapper below reimplements what Windows does when it maps
        // a PE, and it is only ever approximately right: one `VirtualAlloc` of
        // `PAGE_EXECUTE_READWRITE` for the whole image, no per-section
        // protections, and a single shared region where a real image section
        // gives each view its own copy-on-write. A .NET application maps
        // hundreds of assemblies and the CLR faulted inside its own code
        // (`c0000005`) on that difference. A genuine section gets all of it
        // from the kernel for the price of one cached file on disk.
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        if let Some(st) = unsafe {
            real_image_section(
                &pe,
                file_handle,
                section_handle,
                access,
                oa,
                max_size,
                page_prot,
                alloc_attrs,
                tramp,
            )
        } {
            return st;
        }

        return match aether_inject::map_image_from_pe_bytes_local(&pe) {
            Ok((base, img_size)) => {
                match crate::synth_section::register_mapped_image(base as usize, img_size as u64) {
                    Some(h) => {
                        if !section_handle.is_null() {
                            // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                            unsafe {
                                *section_handle = h as HANDLE;
                            }
                        }
                        STATUS_SUCCESS
                    }
                    None => STATUS_INVALID_FILE_FOR_SECTION,
                }
            }
            Err(_) => STATUS_INVALID_FILE_FOR_SECTION,
        };
    }
    if !max_size.is_null() {
        // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
        let want = unsafe { core::ptr::read_unaligned(max_size) };
        if want > 0 && (want as u64) > size {
            return STATUS_SECTION_TOO_BIG;
        }
    }
    // Diagnostic: `VFS_REJECT_FUSE_DATA_SECTION=1` refuses *data* sections only,
    // so the game falls back to ReadFile for content while SEC_IMAGE (DLL
    // loading) keeps working. Rejecting every section would break the launch
    // outright.
    //
    // This is the one I/O path nothing else can observe: reads from a mapped
    // view are page faults served by the lazy-section VEH, so they appear in
    // neither NtReadFile nor the hook counters. Bypassing it makes that traffic
    // visible as ordinary reads.
    if aether_env::present(aether_env::REJECT_FUSE_DATA_SECTION) {
        return STATUS_INVALID_FILE_FOR_SECTION;
    }

    if size > crate::lazy_section::MAX_LAZY {
        return STATUS_SECTION_TOO_BIG;
    }
    if size > crate::lazy_section::eager_max() {
        // The section reads through `fh` for as long as it lives, so it holds
        // the director handle past the program's close of the file
        // (docs/wire.md 3.4.10).
        let Some(fh) = crate::synth_file::hold(file_handle as isize) else {
            return STATUS_INVALID_FILE_FOR_SECTION;
        };
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        return match unsafe { crate::lazy_section::create_lazy_data_section(fh, size) } {
            Some(h) => {
                if !section_handle.is_null() {
                    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                    unsafe {
                        *section_handle = h as HANDLE;
                    }
                }
                STATUS_SUCCESS
            }
            None => {
                // No region holds it: let it go (closing it, if another
                // thread closed the file meanwhile).
                crate::lazy_section::let_go(Some(fh));
                STATUS_SECTION_TOO_BIG
            }
        };
    }
    // Eager path (≤256 MiB): stream on this thread into VirtualAlloc.
    // Known-good with expand_primary_stack — avoid CreateThread from NtCreateSection.
    let Some(client) = crate::director::global() else {
        return STATUS_UNSUCCESSFUL;
    };
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };
    // At most `eager_max()` (256 MiB), so it fits; checked, not cast, so a
    // test's larger limit on x86 cannot wrap it.
    let Ok(map_len) = usize::try_from(size) else {
        return STATUS_SECTION_TOO_BIG;
    };
    // SAFETY: FFI call with valid arguments.
    let base = unsafe {
        VirtualAlloc(
            core::ptr::null(),
            map_len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if base.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
    let dest = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, map_len) };
    // Whole or not at all: OPEN gave the size, so a short answer before it
    // is a failed read, not the end of the file (docs/wire.md 3.4.4's
    // `n < len` is the end only at that size), and zeros in its place would
    // be data the file does not hold.
    let fill_ok = matches!(client.read_fragmented(fh, 0, dest), Ok(n) if n == map_len);
    // Opt-in trace only: this runs inside NtCreateSection, so the file I/O
    // re-enters our own hooks on every section the game creates.
    if let Some(path) = aether_env::raw(aether_env::SECTION_FILL_LOG) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = writeln!(f, "eager fh={fh} size={size} ok={fill_ok}");
        }
    }
    if !fill_ok {
        crate::hookstats::note_section_failure(crate::hookstats::SectionFailure::EagerFill);
        // SAFETY: FFI call with valid arguments.
        unsafe { VirtualFree(base, 0, MEM_RELEASE) };
        return STATUS_UNSUCCESSFUL;
    }
    // Track the allocation so NtClose frees it — otherwise every eager section
    // leaks up to EAGER_MAX for the life of the process.
    crate::lazy_section::track_eager_section(base as usize, size);
    match crate::synth_section::register_data(base as usize, size) {
        Some(h) => {
            if !section_handle.is_null() {
                // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                unsafe {
                    *section_handle = h as HANDLE;
                }
            }
            STATUS_SUCCESS
        }
        None => {
            // Reaps the tracked region (no view, no open section) — which frees
            // `base`, so do not VirtualFree it again here.
            crate::lazy_section::on_section_closed(base as usize);
            STATUS_INVALID_FILE_FOR_SECTION
        }
    }
}

/// `NtCreateSection` hook: a FUSE synthetic file handle becomes a synthetic
/// section (lazy data section, or an eagerly mapped PE for `SEC_IMAGE`) via
/// [`fuse_create_section`]. Every other handle passes through.
pub(super) unsafe fn create_section_hook_body(
    section_handle: *mut HANDLE,
    access: u32,
    oa: *const ObjectAttributes,
    max_size: *mut i64,
    page_prot: u32,
    alloc_attrs: u32,
    file_handle: HANDLE,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::CreateSection);
    let tramp = match TRAMP_CREATE_SECTION.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    // FUSE synthetic file handles: lazy data section or eager SEC_IMAGE.
    // Without this, NtCreateSection fails on fake handles (game mmap of BSAs).
    if crate::synth_file::is_fuse_synth(file_handle as isize) {
        // Debug: VFS_REJECT_FUSE_SECTION=1 forces ReadFile path (no section map).
        if aether_env::present(aether_env::REJECT_FUSE_SECTION) {
            return STATUS_INVALID_FILE_FOR_SECTION;
        }
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        return unsafe {
            fuse_create_section(
                section_handle,
                access,
                oa,
                max_size,
                page_prot,
                alloc_attrs,
                file_handle,
                tramp,
            )
        };
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe {
        tramp(
            section_handle,
            access,
            oa,
            max_size,
            page_prot,
            alloc_attrs,
            file_handle,
        )
    }
}

/// `NtMapViewOfSection` hook: synthetic sections return a pointer into the
/// region the shim already mapped for them. Real sections pass through.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn map_view_hook_body(
    section: HANDLE,
    process: HANDLE,
    base_address: *mut *mut c_void,
    zero_bits: usize,
    commit_size: usize,
    section_offset: *mut i64,
    view_size: *mut usize,
    inherit: u32,
    alloc_type: u32,
    protect: u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::MapView);
    let tramp = match TRAMP_MAP_VIEW.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_section::is_synth_section(section as isize) {
        // Only the current process: cross-process map of our private VA is N/A.
        let off = if section_offset.is_null() {
            0u64
        } else {
            // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
            let v = unsafe { core::ptr::read_unaligned(section_offset) };
            if v < 0 {
                return STATUS_UNSUCCESSFUL;
            }
            v as u64
        };
        let want = if view_size.is_null() {
            0u64
        } else {
            // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
            unsafe { *view_size as u64 }
        };
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, PAGE_READWRITE};
        let writable = protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE) != 0;
        match crate::synth_section::map_view(section as isize, off, want, writable) {
            Some((base, size)) => {
                if !base_address.is_null() {
                    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                    let preferred = unsafe { *base_address };
                    if !preferred.is_null() && preferred as usize != base {
                        // Caller demanded a specific VA we cannot satisfy.
                        crate::synth_section::unmap_view(base);
                        return STATUS_UNSUCCESSFUL;
                    }
                    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                    unsafe {
                        *base_address = base as *mut c_void;
                    }
                }
                if !view_size.is_null() {
                    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                    unsafe {
                        *view_size = size as usize;
                    }
                }
                if !section_offset.is_null() {
                    // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
                    unsafe { core::ptr::write_unaligned(section_offset, off as i64) };
                }
                STATUS_SUCCESS
            }
            None => STATUS_UNSUCCESSFUL,
        }
    } else {
        // SAFETY: the original NT function, called with valid NT arguments.
        unsafe {
            tramp(
                section,
                process,
                base_address,
                zero_bits,
                commit_size,
                section_offset,
                view_size,
                inherit,
                alloc_type,
                protect,
            )
        }
    }
}

/// `NtUnmapViewOfSection` hook: synthetic views are bookkeeping-only. Dropping
/// the last reference to one does not tear the memory down here — the region
/// belongs to whoever mapped it (see `lazy_section::on_section_closed`).
pub(super) unsafe fn unmap_view_hook_body(process: HANDLE, base: *mut c_void) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::UnmapView);
    let tramp = match TRAMP_UNMAP_VIEW.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if unmap_synth_view(process, base) {
        return STATUS_SUCCESS;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe { tramp(process, base) }
}

/// `NtUnmapViewOfSectionEx` hook, the call `UnmapViewOfFile` makes: as
/// [`unmap_view_hook_body`]. The flags (`MEM_UNMAP_WITH_TRANSIENT_BOOST`,
/// `MEM_PRESERVE_PLACEHOLDER`) say nothing a synthetic view needs.
pub(super) unsafe fn unmap_view_ex_hook_body(
    process: HANDLE,
    base: *mut c_void,
    flags: u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::UnmapViewEx);
    let tramp = match TRAMP_UNMAP_VIEW_EX.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if unmap_synth_view(process, base) {
        return STATUS_SUCCESS;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe { tramp(process, base, flags) }
}

/// `NtFlushVirtualMemory` hook, the call `FlushViewOfFile` makes: a flush in
/// a view of a director file answers as one in a read-only view of a real
/// file does. A synthetic view is the shim's own memory, not a file's view,
/// so NT refuses it; there is nothing to write back, so nothing is read,
/// filled or sent.
///
/// NT goes first: it checks the process handle, the pointers and the range,
/// rounds the base down to its page, and flushes a view that is a real
/// file's. Only its "no such view" and "not a data file's view" are looked
/// at again ([`crate::synth_section::flush_status`]).
/// See docs/shim-invariants.md, "Flushing a mapped view".
pub(super) unsafe fn flush_view_hook_body(
    process: HANDLE,
    base_address: *mut *mut c_void,
    region_size: *mut usize,
    iosb: *mut c_void,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::FlushView);
    let tramp = match TRAMP_FLUSH_VIEW.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    // Read first: NT rounds the base, and the range runs from the address
    // the caller gave.
    let asked = if base_address.is_null() || region_size.is_null() {
        None
    } else {
        // SAFETY: raw access under the NT-pointer contract (hook/mod.rs).
        Some(unsafe {
            (
                core::ptr::read_unaligned(base_address) as usize,
                core::ptr::read_unaligned(region_size),
            )
        })
    };
    // SAFETY: the original NT function, called with the caller's arguments.
    let st = unsafe { tramp(process, base_address, region_size, iosb) };
    if st != STATUS_NOT_MAPPED_VIEW && st != STATUS_NOT_MAPPED_DATA {
        return st;
    }
    let Some(st_synth) = asked
        .and_then(|(addr, size)| crate::synth_section::flush_status(addr, size))
        .filter(|_| is_this_process(process))
    else {
        return st;
    };
    // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
    unsafe { crate::ntbuf::iosb_set(iosb, st_synth, 0) };
    st_synth
}

/// Retire one reference to the synthetic view at `base`; `false` when it is
/// not one. The backing VA outlives it unless the section handle is already
/// closed and this was the last view: a BSA reader slides views over one open
/// section and must keep the others.
///
/// Only an unmap in this process: synthetic views are this process's, so an
/// unmap that names another (`UnmapViewOfFile2` of a child) at an address
/// that happens to be one of ours goes to NT untouched.
fn unmap_synth_view(process: HANDLE, base: *mut c_void) -> bool {
    if base.is_null() || !crate::synth_section::is_synth_view(base as usize) {
        return false;
    }
    if !is_this_process(process) {
        return false;
    }
    let b = base as usize;
    crate::synth_section::unmap_view(b);
    crate::lazy_section::on_view_unmapped(b);
    true
}

/// Whether `process` names this process: the `NtCurrentProcess()`
/// pseudo-handle (-1), or a real handle to it. A handle whose process id
/// cannot be read (one opened with `PROCESS_VM_OPERATION` only, enough for
/// an unmap) is taken as this process's: a
/// handle to a child from `CreateProcess` has full access and is told apart.
fn is_this_process(process: HANDLE) -> bool {
    use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetProcessId};
    if process as isize == -1 {
        return true;
    }
    // SAFETY: plain FFI; it answers 0 for a handle it cannot query.
    match unsafe { GetProcessId(process) } {
        0 => true,
        pid => pid == unsafe { GetCurrentProcessId() },
    }
}

/// Where images served from the VFS are written for the loader to map: beside
/// the shim's config, in the session's state directory, which the host owns.
/// Not `%TEMP%`: that is under the user's profile, which a host may serve
/// purely virtually, and the shim's own writes go to real disk. `%TEMP%` only
/// for a shim started without a config.
fn pe_cache_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        aether_env::text(aether_env::SHIM_CONFIG)
            .and_then(|c| {
                std::path::Path::new(&c)
                    .parent()
                    .map(|p| p.join("pe-cache"))
            })
            .unwrap_or_else(|| std::env::temp_dir().join("vfs-pe-cache"))
    })
    .clone()
}

/// Read all of `buf` from the start of `fh`: the first try and up to
/// [`crate::lazy_section::FILL_RETRIES`] more, none started after the
/// client's deadline has passed since the first, as a demand-paged fill is
/// asked again. `true` only when the director answered every byte.
fn read_whole_retrying(client: &crate::director::FuseClient, fh: u64, buf: &mut [u8]) -> bool {
    let started = std::time::Instant::now();
    let mut tries = 0;
    loop {
        if matches!(client.read_fragmented(fh, 0, buf), Ok(n) if n == buf.len()) {
            return true;
        }
        tries += 1;
        if tries > crate::lazy_section::FILL_RETRIES || started.elapsed() >= client.deadline() {
            return false;
        }
    }
}
