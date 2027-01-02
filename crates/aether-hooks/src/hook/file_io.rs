//! `NtReadFile`, `NtWriteFile`, `NtCopyFileChunk`, `NtLockFile`, `NtUnlockFile`, `NtFlushBuffersFile`.
#![deny(unsafe_op_in_unsafe_fn)]

use super::{
    open_synth, synth_path, TRAMP_COPY_CHUNK, TRAMP_FLUSH, TRAMP_LOCK, TRAMP_READ, TRAMP_UNLOCK,
    TRAMP_WRITE,
};
use crate::ntdef::{
    STATUS_DISK_FULL, STATUS_END_OF_FILE, STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_HANDLE,
    STATUS_INVALID_PARAMETER, STATUS_PENDING, STATUS_SUCCESS, STATUS_UNSUCCESSFUL,
};
use crate::synth_file::FileView;
use core::ffi::c_void;
use windows_sys::Win32::Foundation::{HANDLE, NTSTATUS};

/// What a successful call on a synthetic handle owes its caller, which has been
/// answered synchronously: its event set, and its APC queued to this thread. The
/// kernel does both even for an I/O that finished at once, and `ReadFileEx` needs
/// the second: its caller sleeps alertably until the APC runs, however done the
/// read is. Starfield reads its BA2s that way, and hung on the first one.
///
/// # Safety
/// `event`, `apc`, `apc_ctx` and `iosb` are the caller's NT arguments, and `iosb`
/// has been filled in.
unsafe fn complete(event: HANDLE, apc: *const c_void, apc_ctx: *const c_void, iosb: *mut c_void) {
    if !event.is_null() {
        // SAFETY: FFI call with valid arguments.
        unsafe { windows_sys::Win32::System::Threading::SetEvent(event) };
    }
    if !apc.is_null() {
        // SAFETY: the caller's APC routine and its arguments.
        unsafe { crate::regnotify::queue_apc_to_self(apc, apc_ctx, iosb) };
    }
}

/// `NtLockFile` hook: grants byte-range locks on synthetic handles locally.
///
/// A synthetic handle is a tagged value in `synth_file`'s table, not a kernel file
/// object, so an unhooked lock call gets `STATUS_INVALID_HANDLE` back, and
/// `GetPrivateProfileStringW` (how Skyrim loads `SkyrimPrefs.ini`) then returns the
/// caller's default for every key.
///
/// **The grant is fake, on purpose.** Nothing is recorded and nothing conflicts:
/// two callers asking for the same exclusive range both get `STATUS_SUCCESS`. There
/// is no cross-process lock table to consult, and refusing would leave the profile
/// APIs as broken as an unhooked call. The cost is real: two injected writers on
/// one INI can lose each other's update. `hookstats::note_synthetic_lock` counts
/// every grant by path, so contention shows up in a report.
///
/// Only handles [`open_synth`] resolves are answered (the tag test alone would also
/// catch `INVALID_HANDLE_VALUE` and closed handles). Answered synchronously, like
/// `read_hook`: `STATUS_SUCCESS`, a completed `IO_STATUS_BLOCK`, and [`complete`].
/// See docs/shim-invariants.md, "Lock semantics".
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn lock_hook_body(
    handle: HANDLE,
    event: HANDLE,
    apc: *const c_void,
    apc_ctx: *const c_void,
    iosb: *mut c_void,
    byte_offset: *const i64,
    length: *const i64,
    key: u32,
    fail_immediately: u8,
    exclusive: u8,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::Lock);
    let tramp = match TRAMP_LOCK.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_file::is_fuse_synth(handle as isize) {
        if !open_synth(handle) {
            return STATUS_INVALID_HANDLE;
        }
        // Classified the same way `read_hook`/`write_hook` classify theirs, so
        // that a lock asking for a completion shows in the async section
        // instead of looking like an ordinary synchronous grant.
        crate::hookstats::note_read_completion(!apc.is_null(), !event.is_null());
        crate::hookstats::note_synthetic_lock(
            if exclusive != 0 {
                "lock-exclusive"
            } else {
                "lock-shared"
            },
            synth_path(handle).as_deref(),
        );
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        unsafe { crate::ntbuf::iosb_set(iosb, STATUS_SUCCESS, 0) };
        // SAFETY: as above; the caller's `event`, `apc` and `iosb`.
        unsafe { complete(event, apc, apc_ctx, iosb) };
        return STATUS_SUCCESS;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe {
        tramp(
            handle,
            event,
            apc,
            apc_ctx,
            iosb,
            byte_offset,
            length,
            key,
            fail_immediately,
            exclusive,
        )
    }
}

/// `NtUnlockFile` hook — the release half of [`lock_hook`], and success for
/// the same reason: a lock that was never recorded cannot fail to be released.
pub(super) unsafe fn unlock_hook_body(
    handle: HANDLE,
    iosb: *mut c_void,
    byte_offset: *const i64,
    length: *const i64,
    key: u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::Unlock);
    let tramp = match TRAMP_UNLOCK.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_file::is_fuse_synth(handle as isize) {
        if !open_synth(handle) {
            return STATUS_INVALID_HANDLE;
        }
        crate::hookstats::note_synthetic_lock("unlock", synth_path(handle).as_deref());
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        unsafe { crate::ntbuf::iosb_set(iosb, STATUS_SUCCESS, 0) };
        return STATUS_SUCCESS;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe { tramp(handle, iosb, byte_offset, length, key) }
}

/// `NtFlushBuffersFile` hook. Success on a synthetic handle: the director owns
/// durability for everything behind one, and there is no user-mode buffer here
/// to push — `write_hook` forwards each write over the ring as it happens.
///
/// Unlike the lock pair this is not a lie about state, but it is still weaker
/// than what the caller asked for: it promises the bytes are durable, and what
/// it can actually guarantee is that they reached the director.
pub(super) unsafe fn flush_hook_body(handle: HANDLE, iosb: *mut c_void) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::FlushBuffers);
    let tramp = match TRAMP_FLUSH.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_file::is_fuse_synth(handle as isize) {
        if !open_synth(handle) {
            return STATUS_INVALID_HANDLE;
        }
        crate::hookstats::note_synthetic_lock("flush", synth_path(handle).as_deref());
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        unsafe { crate::ntbuf::iosb_set(iosb, STATUS_SUCCESS, 0) };
        return STATUS_SUCCESS;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe { tramp(handle, iosb) }
}

/// `NtWriteFile` hook. For synthetic (fuse) write handles, forward the game's
/// buffer to the director overlay over the ring and complete the IRP; real handles
/// pass straight through. `ByteOffset` NULL / negative sentinel = current pos.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn write_hook_body(
    handle: HANDLE,
    event: HANDLE,
    apc: *const c_void,
    apc_ctx: *const c_void,
    iosb: *mut c_void,
    buffer: *mut c_void,
    length: u32,
    byte_offset: *const i64,
    key: *const u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::Write);
    let tramp = match TRAMP_WRITE.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_file::is_fuse_synth(handle as isize) {
        crate::hookstats::note_read_completion(!apc.is_null(), !event.is_null());
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        let explicit = unsafe { crate::ntbuf::explicit_offset(byte_offset) };
        if let Some(FileView {
            fh,
            position: pos,
            append_only,
            ..
        }) = crate::synth_file::lookup(handle as isize)
        {
            // Append-only access (FILE_APPEND_DATA without FILE_WRITE_DATA)
            // forces every write to the current end of file at the kernel
            // level, ignoring any offset the caller supplies — a real handle
            // enforces this itself; ours has to do it here.
            let off = if append_only {
                pos
            } else {
                explicit.unwrap_or(pos)
            };
            let want = length as usize;
            // The file is changing: the read cache drops it. (A write handle
            // already dropped it at open; this keeps the rule local.)
            if want > 0 {
                if let Some(f) = crate::synth_file::cache(handle as isize) {
                    crate::read_cache::invalidate(&f);
                }
            }
            // What landed, and the failure that stopped the rest: a write that
            // fails part way grew the file by what its earlier chunks wrote,
            // and says so in `Information`, but leaves the file pointer where
            // it was, as NTFS does (docs/wire.md 3.4.5).
            let (n, failed) = if want == 0 || buffer.is_null() {
                (0usize, None)
            } else {
                // SAFETY: NtWriteFile contract — buffer is readable for `length` bytes.
                let slice = unsafe { core::slice::from_raw_parts(buffer as *const u8, want) };
                match crate::director::global() {
                    None => (0, Some(STATUS_UNSUCCESSFUL)),
                    Some(c) => match c.write(fh, off, slice) {
                        Ok(n) => (n, None),
                        Err(crate::director::WriteFailed { written, status }) => (
                            written,
                            Some(match status {
                                aether_protocol::Status::NoSpace => STATUS_DISK_FULL,
                                _ => STATUS_UNSUCCESSFUL,
                            }),
                        ),
                    },
                }
            };
            if failed.is_some() && n == 0 {
                // Nothing landed: nothing moves.
                let st = failed.unwrap_or(STATUS_UNSUCCESSFUL);
                // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
                unsafe { crate::ntbuf::iosb_set(iosb, st, 0) };
                return st;
            }
            // Append-only always tracks position (it is the end of file every
            // append lands at, and the landed bytes moved it, failed or not);
            // otherwise only an implicit-offset write that succeeded moves the
            // file pointer. A failed one leaves it, so a retry of the same
            // buffer lands where this one started.
            if append_only || (explicit.is_none() && failed.is_none()) {
                crate::synth_file::set_position(handle as isize, off + n as u64);
            }
            // The synthetic size is set at open; a write that extends the
            // file must bump it too, or `read_hook`'s EOF check and
            // `fuse_query_information`'s `metadata().len()` keep reporting the
            // pre-write length forever. A director-served file has no kernel
            // FCB to track this. A write that landed anything also drops the
            // time the handle kept (`docs/wire.md` 3.2, "Timestamps").
            if n > 0 {
                crate::synth_file::wrote(handle as isize, off + n as u64);
            }
            if let Some(st) = failed {
                // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
                unsafe { crate::ntbuf::iosb_set(iosb, st, n) };
                return st;
            }
            // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
            unsafe { crate::ntbuf::iosb_set(iosb, STATUS_SUCCESS, n) };
            // SAFETY: as above; the caller's `event`, `apc` and `iosb`.
            unsafe { complete(event, apc, apc_ctx, iosb) };
            return STATUS_SUCCESS;
        }
        // Tagged synth handle with no table entry — never hand it to the real
        // NtWriteFile (mirrors read_hook).
        return STATUS_UNSUCCESSFUL;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe {
        tramp(
            handle,
            event,
            apc,
            apc_ctx,
            iosb,
            buffer,
            length,
            byte_offset,
            key,
        )
    }
}

/// `NtReadFile` hook. Synthetic (fuse) handles are answered from the director
/// over the ring; real handles pass straight through. `ByteOffset` of NULL or
/// the "use current position" sentinel (-1/-2) means "current position".
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn read_hook_body(
    handle: HANDLE,
    event: HANDLE,
    apc: *const c_void,
    apc_ctx: *const c_void,
    iosb: *mut c_void,
    buffer: *mut c_void,
    length: u32,
    byte_offset: *const i64,
    key: *const u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::Read);
    let tramp = match TRAMP_READ.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    if crate::synth_file::is_fuse_synth(handle as isize) {
        crate::hookstats::note_read_completion(!apc.is_null(), !event.is_null());
        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
        let explicit = unsafe { crate::ntbuf::explicit_offset(byte_offset) };
        if let Some(view) = crate::synth_file::lookup_read(handle as isize) {
            let (fh, size, pos) = (view.fh, view.size, view.position);
            let off = explicit.unwrap_or(pos);
            let want = length as usize;
            if off >= size {
                // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
                unsafe { crate::ntbuf::iosb_set(iosb, STATUS_END_OF_FILE, 0) };
                return STATUS_END_OF_FILE;
            }
            // Phase 1: fill the game's NtReadFile buffer in place (no intermediate tmp).
            let max = want.min((size - off) as usize);
            let n = if max == 0 || buffer.is_null() {
                0usize
            } else {
                // SAFETY: NtReadFile contract — buffer is writable for `length` bytes.
                let slice = unsafe { core::slice::from_raw_parts_mut(buffer as *mut u8, max) };
                // A small synchronous read of an immutable file is offered to
                // the read cache first. Not one that asked for completion by
                // APC or event (those keep exactly the path they had), and not
                // one whose handle's size has moved from what the cache was
                // told at open. A cache answer is `max` bytes, as the ring's
                // would be; `None` is the uncached read below, unchanged.
                let cached = match &view.cache {
                    Some(f) if apc.is_null() && event.is_null() && f.size() == Some(size) => {
                        crate::director::global().and_then(|c| c.read_cached(f, fh, off, slice))
                    }
                    _ => None,
                };
                match cached.ok_or(()).or_else(|()| {
                    crate::director::global()
                        .ok_or(aether_protocol::Status::IoError.code())
                        .and_then(|c| c.read_fragmented(fh, off, slice))
                }) {
                    Ok(n) => n,
                    Err(_) => {
                        // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
                        unsafe { crate::ntbuf::iosb_set(iosb, STATUS_UNSUCCESSFUL, 0) };
                        return STATUS_UNSUCCESSFUL;
                    }
                }
            };
            {
                if explicit.is_none() {
                    crate::synth_file::set_position(handle as isize, off + n as u64);
                }
                let at_eof = off + n as u64 >= size;
                let status = if at_eof && n == 0 {
                    STATUS_END_OF_FILE
                } else {
                    STATUS_SUCCESS
                };
                // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
                unsafe { crate::ntbuf::iosb_set(iosb, status, n) };
                if status == STATUS_SUCCESS {
                    // SAFETY: as above; the caller's `event`, `apc` and `iosb`.
                    unsafe { complete(event, apc, apc_ctx, iosb) };
                } else if !event.is_null() {
                    // SAFETY: FFI call with valid arguments.
                    unsafe { windows_sys::Win32::System::Threading::SetEvent(event) };
                }
                return status;
            }
        }
        return STATUS_UNSUCCESSFUL;
    }
    // SAFETY: the original NT function, called with valid NT arguments.
    unsafe {
        tramp(
            handle,
            event,
            apc,
            apc_ctx,
            iosb,
            buffer,
            length,
            byte_offset,
            key,
        )
    }
}

/// How much of a copy is in memory at once.
const COPY_PIECE: usize = 1 << 20;

/// Memory of whole pages, as a handle opened without buffering needs, freed when dropped.
struct Pages(*mut c_void);

impl Pages {
    fn new(len: usize) -> Option<Pages> {
        use windows_sys::Win32::System::Memory::{
            VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE,
        };
        // SAFETY: a fresh allocation.
        let p = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        (!p.is_null()).then_some(Pages(p))
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        // SAFETY: what `new` allocated, freed once.
        unsafe { VirtualFree(self.0, 0, MEM_RELEASE) };
    }
}

/// An event of our own for a real handle that may be asynchronous, closed when dropped.
struct Waited(HANDLE);

impl Waited {
    fn new() -> Option<Waited> {
        // SAFETY: an unnamed manual-reset event.
        let h = unsafe {
            windows_sys::Win32::System::Threading::CreateEventW(
                core::ptr::null(),
                1,
                0,
                core::ptr::null(),
            )
        };
        (!h.is_null()).then_some(Waited(h))
    }

    /// What one read or write (`call`, given the event and a status block) came to, waited
    /// for when it is pending: its status and its count.
    fn run(&self, call: impl FnOnce(HANDLE, *mut c_void) -> NTSTATUS) -> (NTSTATUS, usize) {
        // `Status`, in the low half of a pointer's width, and `Information`.
        let mut iosb = [0usize; 2];
        // The low bit keeps the completion from a port the caller bound to the file: that port
        // waits for the copy, not for its parts. NT ignores it in the handle.
        let event = (self.0 as usize | 1) as HANDLE;
        let block = iosb.as_mut_ptr();
        let st = call(event, block.cast());
        if st != STATUS_PENDING {
            return (st, iosb[1]);
        }
        // SAFETY: our event, which the I/O that is pending sets. The block must outlive it, so
        // the wait has no end but that.
        unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(self.0, u32::MAX) };
        // SAFETY: as above: NT has filled it in, behind the compiler's back.
        let [st, n] = unsafe { core::ptr::read_volatile(block.cast::<[usize; 2]>()) };
        (st as u32 as NTSTATUS, n)
    }
}

/// `NtCopyFileChunk` hook: what `CopyFile` copies with since Windows 11 22H2. Two real files
/// are NT's. With a director file at either end the bytes are read and written here, by the
/// bodies of `NtReadFile`'s and `NtWriteFile`'s hooks, which take either kind of handle, so
/// the caches, sizes and failures are theirs.
///
/// Answered synchronously, like [`read_hook_body`], with what NT answers for two real files:
/// a copy that meets the end of the source is shorter, one that begins there is
/// `STATUS_END_OF_FILE`. A failure after some of it landed reports the failure and how much.
/// See docs/shim-invariants.md, "Copying a file".
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn copy_chunk_hook_body(
    source: HANDLE,
    dest: HANDLE,
    event: HANDLE,
    iosb: *mut c_void,
    length: u32,
    source_offset: *const i64,
    dest_offset: *const i64,
    source_key: *const u32,
    dest_key: *const u32,
    flags: u32,
) -> NTSTATUS {
    let _hs = crate::hookstats::Timed::new(crate::hookstats::Hook::CopyChunk);
    let tramp = match TRAMP_COPY_CHUNK.get() {
        Some(t) => t,
        None => return STATUS_UNSUCCESSFUL,
    };
    let synth = |h: HANDLE| crate::synth_file::is_fuse_synth(h as isize);
    if !synth(source) && !synth(dest) {
        // SAFETY: the original NT function, called with valid NT arguments.
        return unsafe {
            tramp(
                source,
                dest,
                event,
                iosb,
                length,
                source_offset,
                dest_offset,
                source_key,
                dest_key,
                flags,
            )
        };
    }
    if [source, dest]
        .into_iter()
        .any(|h| synth(h) && !open_synth(h))
    {
        return STATUS_INVALID_HANDLE;
    }
    // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
    let offsets = unsafe {
        (
            crate::ntbuf::explicit_offset(source_offset),
            crate::ntbuf::explicit_offset(dest_offset),
        )
    };
    let (Some(from), Some(to)) = offsets else {
        return STATUS_INVALID_PARAMETER;
    };
    let want = length as usize;
    let (st, copied) = if want == 0 {
        (STATUS_SUCCESS, 0)
    } else {
        let (Some(buf), Some(waited)) = (Pages::new(want.min(COPY_PIECE)), Waited::new()) else {
            return STATUS_INSUFFICIENT_RESOURCES;
        };
        // SAFETY: two open handles, and a key each or NULL, as the caller gave them.
        unsafe {
            copy_pieces(
                source,
                dest,
                (from, to),
                want,
                &buf,
                &waited,
                (source_key, dest_key),
            )
        }
    };
    // SAFETY: same NT-pointer contract as this fn (hook/mod.rs).
    unsafe { crate::ntbuf::iosb_set(iosb, st, copied) };
    if st == STATUS_SUCCESS {
        // SAFETY: as above; no APC.
        unsafe { complete(event, core::ptr::null(), core::ptr::null(), iosb) };
    }
    st
}

/// Copies `want` bytes (not 0) from `from` in `source` to `to` in `dest`, a buffer at a time:
/// what it came to, and how many landed. A director file's position is left where a real
/// synchronous file's is, after the last byte copied.
///
/// # Safety
/// Both handles are open, `buf` holds `want.min(COPY_PIECE)` bytes, and a key is readable or
/// NULL.
unsafe fn copy_pieces(
    source: HANDLE,
    dest: HANDLE,
    (from, to): (u64, u64),
    want: usize,
    buf: &Pages,
    waited: &Waited,
    (source_key, dest_key): (*const u32, *const u32),
) -> (NTSTATUS, usize) {
    let none = core::ptr::null();
    let moved = |h: HANDLE, at: u64| {
        if crate::synth_file::is_fuse_synth(h as isize) {
            crate::synth_file::set_position(h as isize, at);
        }
    };
    let mut done = 0usize;
    while done < want {
        let piece = (want - done).min(COPY_PIECE);
        let at = (from + done as u64) as i64;
        // SAFETY: `buf` is writable for `piece` bytes and, like `at` and the block, outlives
        // the read, which is waited for.
        let (st, got) = waited.run(|event, block| unsafe {
            read_hook_body(
                source,
                event,
                none,
                none,
                block,
                buf.0,
                piece as u32,
                &at,
                source_key,
            )
        });
        if st < 0 {
            moved(source, at as u64);
            // the end after some bytes is a shorter copy
            let end = st == STATUS_END_OF_FILE && done > 0;
            return (if end { STATUS_SUCCESS } else { st }, done);
        }
        let put = (to + done as u64) as i64;
        // SAFETY: as above; `got` bytes of `buf` were read.
        let (st, landed) = waited.run(|event, block| unsafe {
            write_hook_body(
                dest, event, none, none, block, buf.0, got as u32, &put, dest_key,
            )
        });
        if st < 0 {
            return (st, done + landed);
        }
        done += landed;
        moved(source, at as u64 + got as u64);
        moved(dest, put as u64 + landed as u64);
        if got < piece || landed < got {
            break;
        }
    }
    (STATUS_SUCCESS, done)
}
