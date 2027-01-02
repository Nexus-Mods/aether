//! `CopyFileW` of files the director serves. Windows 11 (22H2 and later) copies
//! with `NtCopyFileChunk`, which takes the two handles and no buffer: every copy
//! with a director file at either end goes through the shim's hook of it.
//!
//! What the call answers is compared with what NT answers for two real files.
#![allow(unsafe_code)] // Win32 and ntdll calls

use crate::fakedirector::{self, Fake, Options, Served};
use crate::ntapi::ntdll_proc;
use core::ffi::c_void;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_EXISTS, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileW, CreateFileW, SetFilePointerEx, CREATE_ALWAYS, FILE_CURRENT, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const STATUS_PENDING: i32 = 0x103;

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain([0]).collect()
}

/// `n` bytes, no two blocks of them alike.
fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect()
}

/// A folder of real files beside the virtual root, and the root with a writable `save/`.
fn serve(fake: Fake) -> (PathBuf, PathBuf, &'static Served) {
    let dir = aether_testkit::tempdir().expect("temp folder");
    let (root, real) = (dir.path().join("root"), dir.path().join("real"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    std::mem::forget(dir);
    let fake = fake.with_dir("save").writable_under("save/");
    let served = fakedirector::install_with(&root, fake, Options::default());
    std::mem::forget(aether_hooks::install().expect("install"));
    (real, root, served)
}

/// `CopyFileW(from, to)`: `Ok` or the Win32 error.
fn copy(from: &Path, to: &Path, fail_if_exists: bool) -> Result<(), u32> {
    let (f, t) = (wide(from), wide(to));
    // SAFETY: NUL-terminated names.
    if unsafe { CopyFileW(f.as_ptr(), t.as_ptr(), fail_if_exists as i32) } != 0 {
        Ok(())
    } else {
        // SAFETY: reads this thread's last-error value.
        Err(unsafe { GetLastError() })
    }
}

/// Sizes about a page, the copy's own chunks, and more than one of them.
const SIZES: [usize; 7] = [0, 1, 4095, 4096, 70_001, 1 << 20, (3 << 20) + 17];

#[test]
fn copy_file_reads_a_director_file_and_writes_one() {
    isolate!();
    let mut fake = Fake::new();
    for n in SIZES {
        fake = fake.with_lower(&format!("save/in{n}"), bytes(n));
    }
    let (real, root, served) = serve(fake);
    let save = root.join("save");
    for n in SIZES {
        let want = bytes(n);
        // director file to real file
        let out = real.join(format!("out{n}"));
        assert_eq!(
            copy(&save.join(format!("in{n}")), &out, false),
            Ok(()),
            "{n} out"
        );
        assert!(std::fs::read(&out).unwrap() == want, "{n} out");
        // real to director
        assert_eq!(
            copy(&out, &save.join(format!("back{n}")), false),
            Ok(()),
            "{n} in"
        );
        assert!(
            served.fake.contents(&format!("save/back{n}")) == Some(want.clone()),
            "{n} in"
        );
        // director to director, as a game's save backup
        assert_eq!(
            copy(
                &save.join(format!("in{n}")),
                &save.join(format!("twin{n}")),
                false
            ),
            Ok(()),
            "{n} within"
        );
        assert!(
            served.fake.contents(&format!("save/twin{n}")) == Some(want),
            "{n} within"
        );
    }
}

#[test]
fn copy_file_over_a_longer_director_file_leaves_none_of_it() {
    isolate!();
    let fake = Fake::new()
        .with_lower("save/short", bytes(5000))
        .with_lower("save/long", vec![7; 90_000]);
    let (_, root, served) = serve(fake);
    let (short, long) = (
        root.join("save").join("short"),
        root.join("save").join("long"),
    );
    assert_eq!(copy(&short, &long, true), Err(ERROR_FILE_EXISTS));
    assert_eq!(copy(&short, &long, false), Ok(()));
    assert!(served.fake.contents("save/long") == Some(bytes(5000)));
}

fn open(p: &Path, access: u32, disposition: u32, flags: u32) -> HANDLE {
    let w = wide(p);
    // SAFETY: a NUL-terminated name; no security attributes or template.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            disposition,
            flags,
            core::ptr::null_mut(),
        )
    };
    assert_ne!(h, INVALID_HANDLE_VALUE, "{}", p.display());
    h
}

/// `NtCopyFileChunk`, waited for: the status, and the block's status and count.
fn chunk(from: HANDLE, to: HANDLE, len: u32, at: i64, put: i64) -> (i32, i32, usize) {
    type F = unsafe extern "system" fn(
        HANDLE,
        HANDLE,
        HANDLE,
        *mut [usize; 2],
        u32,
        *const i64,
        *const i64,
        *const u32,
        *const u32,
        u32,
    ) -> i32;
    let p = ntdll_proc("NtCopyFileChunk").expect("NtCopyFileChunk");
    // SAFETY: the export's signature.
    let f: F = unsafe { core::mem::transmute::<*const c_void, F>(p) };
    let mut iosb = [0x5555_5555usize; 2];
    // SAFETY: handles this test opened, an event of its own, and live out parameters.
    let st = unsafe {
        let event = CreateEventW(core::ptr::null(), 1, 0, core::ptr::null());
        let none = core::ptr::null();
        let st = f(from, to, event, &mut iosb, len, &at, &put, none, none, 0);
        if st >= 0 {
            assert_eq!(WaitForSingleObject(event, 10_000), 0, "the event is set");
        }
        CloseHandle(event);
        st
    };
    (st, iosb[0] as i32, iosb[1])
}

fn position(h: HANDLE) -> i64 {
    let mut at = -1;
    // SAFETY: a handle this test opened.
    assert_ne!(unsafe { SetFilePointerEx(h, 0, &mut at, FILE_CURRENT) }, 0);
    at
}

#[test]
fn a_chunk_answers_as_between_two_real_files() {
    isolate!();
    if ntdll_proc("NtCopyFileChunk").is_none() {
        return; // before Windows 11 22H2
    }
    let n = 10_000usize;
    let (real, root, served) = serve(Fake::new().with_lower("save/in", bytes(n)));
    let save = root.join("save");
    std::fs::write(real.join("in"), bytes(n)).unwrap();
    for flags in [0, FILE_FLAG_OVERLAPPED] {
        let run = |from: &Path, to: &Path| {
            let (a, b) = (
                open(from, GENERIC_READ, OPEN_EXISTING, flags),
                open(to, GENERIC_READ | GENERIC_WRITE, CREATE_ALWAYS, flags),
            );
            let said: Vec<_> = [
                (4096, 100, 4096),       // from one place to another
                (100_000, 8192, 20_000), // past the end: what there is, and a gap before it
                (4096, n as i64, 0),     // at the end
                (4096, 1 << 30, 0),      // far past it
                (0, 0, 0),               // nothing
                (4096, 0, 0),            // inside
            ]
            .into_iter()
            .map(|(len, at, put)| {
                let (st, block, count) = chunk(a, b, len, at, put);
                // pending is the real disk's affair; what it came to is in the block
                (if st == STATUS_PENDING { block } else { st }, count)
            })
            .collect();
            let at = (flags == 0).then(|| (position(a), position(b)));
            // SAFETY: opened above, closed once.
            unsafe { (CloseHandle(a), CloseHandle(b)) };
            (said, at)
        };
        let want = run(&real.join("in"), &real.join("want"));
        for (from, to) in [(&save, &real), (&real, &save), (&save, &save)] {
            let to = to.join("got");
            assert_eq!(
                run(&from.join("in"), &to),
                want,
                "{flags:#x} {}",
                to.display()
            );
            let got = if to.starts_with(&root) {
                served.fake.contents("save/got").unwrap()
            } else {
                std::fs::read(&to).unwrap()
            };
            assert!(got == std::fs::read(real.join("want")).unwrap());
        }
    }
}

/// `NtQueryInformationFile(FileVolumeNameInformation)` into `len` bytes: the status, the
/// count, and the buffer.
fn volume_name(h: HANDLE, len: usize) -> (i32, usize, Vec<u8>) {
    type F = unsafe extern "system" fn(HANDLE, *mut [usize; 2], *mut u8, u32, u32) -> i32;
    let p = ntdll_proc("NtQueryInformationFile").expect("NtQueryInformationFile");
    // SAFETY: the export's signature.
    let f: F = unsafe { core::mem::transmute::<*const c_void, F>(p) };
    let mut iosb = [0usize; 2];
    let mut buf = vec![0xAAu8; len];
    // SAFETY: a handle this test opened and a buffer of `len` bytes.
    let st = unsafe { f(h, &mut iosb, buf.as_mut_ptr(), len as u32, 58) };
    (st, iosb[1], buf)
}

#[test]
fn a_director_file_is_on_the_volume_a_real_file_beside_it_is_on() {
    isolate!();
    let (real, root, _) = serve(Fake::new().with_lower("save/in", bytes(10)));
    std::fs::write(real.join("in"), bytes(10)).unwrap();
    let ask = |p: &Path| {
        let h = open(p, GENERIC_READ, OPEN_EXISTING, 0);
        let said: Vec<_> = [4, 8, 20, 200].iter().map(|&n| volume_name(h, n)).collect();
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(h) };
        said
    };
    let want = ask(&real.join("in"));
    assert_eq!(want[3].0, 0, "the name fits 200 bytes");
    assert_eq!(ask(&root.join("save").join("in")), want);
}
