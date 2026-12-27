//! Synthetic *section* bookkeeping for live PE image mapping.
//!
//! Zip-backed content is the director's to serve over the ring; the shim never
//! opens, maps, or reads container files itself. This module is a table of
//! synthetic section handles over address ranges the shim already owns, plus a
//! refcounted table of the views mapped out of them. `register_mapped_image`
//! takes a PE image [`crate::lazy_section`] or `fuse_create_section`'s
//! `SEC_IMAGE` path has already mapped into this process and hands back a
//! handle that `NtMapViewOfSection` can answer from — no second mapping, and no
//! file behind it at all.

use crate::handle_tags::SYNTH_SECTION_TAG;
use crate::ntdef::{STATUS_NOT_MAPPED_DATA, STATUS_NOT_MAPPED_VIEW, STATUS_SUCCESS};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::NTSTATUS;

/// A synthetic section: the base address of the region it covers and its byte
/// length. The region is always memory the shim itself mapped — there is no
/// file object behind one of these.
struct SynthSection {
    window: usize,
    length: u64,
    /// Over a PE image, not a file's data.
    image: bool,
}

// Raw addresses stored as usize -> Send/Sync-safe in the maps.
static SYNTH_SECTIONS: Mutex<BTreeMap<usize, SynthSection>> = Mutex::new(BTreeMap::new());

/// One outstanding synthetic view. Callers may map the same base twice (two
/// views at the same section offset), so keep a refcount rather than letting
/// the first unmap forget a base the process is still using.
struct SynthView {
    length: u64,
    refs: u32,
    /// Of an image section ([`SynthSection::image`]).
    image: bool,
    /// Some reference to it was mapped shared and writable. Its writes stay
    /// in the shim's memory: none reaches the director.
    writable: bool,
}

/// Mapped synthetic views: base address → view (for UnmapView no-op).
static SYNTH_VIEWS: Mutex<BTreeMap<usize, SynthView>> = Mutex::new(BTreeMap::new());
/// How many bases [`SYNTH_VIEWS`] holds, written under its lock: while it is
/// 0, [`is_synth_view`] answers without the lock, so the unmap of every real
/// view (each `UnmapViewOfFile`, the loader's) takes none.
static LIVE_VIEWS: AtomicUsize = AtomicUsize::new(0);
static NEXT_SLOT: Mutex<usize> = Mutex::new(0);

/// Whether `handle` is a synthetic section (from [`register_mapped_image`]).
pub(crate) fn is_synth_section(handle: isize) -> bool {
    (handle as usize) & SYNTH_SECTION_TAG != 0
}

/// Register an already-mapped PE image (from `map_image_from_pe_bytes_local`)
/// as a synthetic section so `MapViewOfSection` returns `base`.
pub(crate) fn register_mapped_image(base: usize, size: u64) -> Option<isize> {
    register(base, size, true)
}

/// Register a [`crate::lazy_section`] region (demand-paged or eager) holding
/// a file's data as a synthetic section, as [`register_mapped_image`].
pub(crate) fn register_data(base: usize, size: u64) -> Option<isize> {
    register(base, size, false)
}

fn register(base: usize, size: u64, image: bool) -> Option<isize> {
    let mut slot = NEXT_SLOT.lock().ok()?;
    let handle = SYNTH_SECTION_TAG | (*slot << 3);
    *slot += 1;
    drop(slot);
    SYNTH_SECTIONS.lock().ok()?.insert(
        handle,
        SynthSection {
            window: base,
            length: size,
            image,
        },
    );
    Some(handle as isize)
}

/// Close a synthetic section handle, returning the window base it covered.
///
/// The base lets the caller release shim-owned address space (see
/// [`crate::lazy_section::on_section_closed`]). Views may still be outstanding;
/// the owner frees only once the last one is unmapped.
pub(crate) fn close_section(handle: isize) -> Option<usize> {
    SYNTH_SECTIONS
        .lock()
        .ok()?
        .remove(&(handle as usize))
        .map(|s| s.window)
}

/// Map a view of a synthetic section into the current process.
///
/// `writable` says the view is mapped shared and writable (not
/// copy-on-write). Returns `(base, view_size)` on success. The base is a
/// pointer into the region the section already covers (no extra mapping), so
/// [`unmap_view`] must be used rather than `UnmapViewOfFile`, which would
/// tear down memory the owner is still tracking.
pub(crate) fn map_view(
    section_handle: isize,
    section_offset: u64,
    view_size: u64,
    writable: bool,
) -> Option<(usize, u64)> {
    let t = SYNTH_SECTIONS.lock().ok()?;
    let s = t.get(&(section_handle as usize))?;
    if section_offset > s.length {
        return None;
    }
    let max = s.length - section_offset;
    let size = if view_size == 0 {
        max
    } else {
        view_size.min(max)
    };
    if size == 0 && max == 0 {
        // Empty file: still "succeed" with a non-null? Prefer fail.
        return None;
    }
    let base = s.window.checked_add(section_offset as usize)?;
    let image = s.image;
    drop(t);
    if let Ok(mut views) = SYNTH_VIEWS.lock() {
        views
            .entry(base)
            .and_modify(|v| {
                v.refs += 1;
                v.length = v.length.max(size);
                v.writable |= writable;
            })
            .or_insert(SynthView {
                length: size,
                refs: 1,
                image,
                writable,
            });
        LIVE_VIEWS.store(views.len(), Ordering::Release);
    }
    Some((base, size))
}

/// Whether any synthetic view still falls inside `[base, base+len)`.
///
/// Owners of shim-allocated section memory use this to decide when a region is
/// unreferenced. On a poisoned lock this reports "still in use": leaking a
/// reservation is recoverable, freeing one out from under a live view is not.
pub(crate) fn has_view_in(base: usize, len: usize) -> bool {
    match SYNTH_VIEWS.lock() {
        Ok(v) => v.range(base..base.saturating_add(len)).next().is_some(),
        Err(_) => true,
    }
}

/// Whether `base` is a synthetic mapped view (should no-op on UnmapView).
pub(crate) fn is_synth_view(base: usize) -> bool {
    if LIVE_VIEWS.load(Ordering::Acquire) == 0 {
        return false;
    }
    SYNTH_VIEWS
        .lock()
        .map(|v| v.contains_key(&base))
        .unwrap_or(false)
}

/// What NT answers a flush of `size` bytes at `addr` (0: to the view's end)
/// in the synthetic view there, were it a file's:
///
/// - `STATUS_SUCCESS` when a view holds the whole range, to the end of its
///   last page;
/// - `STATUS_NOT_MAPPED_DATA` for an image's view;
/// - `STATUS_NOT_MAPPED_VIEW` when the range runs past the view.
///
/// `None` leaves NT's own answer: `addr` is in no synthetic view, or in one
/// mapped shared and writable, whose writes are lost and must not be
/// reported as flushed. Views of one section share its memory, so several
/// can hold `addr`: one that holds the range is enough.
pub(crate) fn flush_status(addr: usize, size: usize) -> Option<NTSTATUS> {
    const PAGE: usize = 4096;
    if LIVE_VIEWS.load(Ordering::Acquire) == 0 {
        return None;
    }
    let end = addr.checked_add(size.max(1))?;
    let views = SYNTH_VIEWS.lock().ok()?;
    let mut answer = None;
    for (base, v) in views.range(..=addr) {
        let view_end = (base + v.length as usize).next_multiple_of(PAGE);
        if addr >= view_end {
            continue;
        }
        if v.writable {
            return None;
        }
        if end > view_end {
            answer = answer.or(Some(STATUS_NOT_MAPPED_VIEW));
        } else if v.image {
            answer = Some(STATUS_NOT_MAPPED_DATA);
        } else {
            answer = Some(STATUS_SUCCESS);
        }
    }
    answer
}

/// Forget one reference to a synthetic mapped view (do not unmap the underlying
/// region). Returns true when this was the *last* reference to `base`.
pub(crate) fn unmap_view(base: usize) -> bool {
    let Ok(mut views) = SYNTH_VIEWS.lock() else {
        return false;
    };
    match views.get_mut(&base) {
        Some(v) if v.refs > 1 => {
            v.refs -= 1;
            false
        }
        Some(_) => {
            views.remove(&base);
            LIVE_VIEWS.store(views.len(), Ordering::Release);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The view of an image the shim mapped itself, which no integration
    /// test reaches: a real file backs every image that can have one.
    #[test]
    fn a_flush_of_a_self_mapped_image_s_view_is_not_mapped_data() {
        // In the first 64 KiB, where Windows allocates nothing, so no other
        // test's view is there; the table reads none of it.
        const BASE: usize = 0x1000;
        let h = register_mapped_image(BASE, 0x3001).expect("register");
        assert_eq!(flush_status(BASE, 0), None, "no view yet");
        assert_eq!(map_view(h, 0, 0, false), Some((BASE, 0x3001)));
        assert_eq!(flush_status(BASE + 5, 0), Some(STATUS_NOT_MAPPED_DATA));
        assert_eq!(flush_status(BASE, 0x4000), Some(STATUS_NOT_MAPPED_DATA));
        assert_eq!(flush_status(BASE, 0x4001), Some(STATUS_NOT_MAPPED_VIEW));
        assert_eq!(flush_status(BASE + 0x4000, 0), None, "past the view");
        assert!(unmap_view(BASE));
        assert_eq!(close_section(h), Some(BASE));
        assert_eq!(flush_status(BASE, 0), None);
    }
}
