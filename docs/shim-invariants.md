# Shim invariants

The hook code under `crates/aether-hooks/src/hook/` keeps each invariant in two to five lines of
comment next to the code it protects. This document gives the reasoning and the measurements
behind them, one section per invariant, each naming the code it is about.

## Close-path locking

The per-handle state lives in one table, `HANDLES`, a `HandleTable` of `HandleInfo` records with
the fields `dir`, `opened_as` (bounded by `HANDLE_PATHS_MAX`), `identity` and `under_root`. A
close takes one `try_lock` and drops the whole record.

There is one policy for every table `NtClose` touches, the file handle table and the registry
tables (`SYNTH`, `PASS`, `NOT_OURS`, the enumeration and notification state):
`sync::lock_for_close(&mutex, &CloseLock)`. It only ever `try_lock`s, a bounded number of times
(a `yield_now` between two attempts that found the lock held), and then gives up and returns
`None`; a poisoned lock is given up at once. It never blocks. The budget is the one thing that
differs, in two named constants:

- `CloseLock::FILE`: one attempt, silent. Every `NtClose` of every handle pays for it.
- `CloseLock::REGISTRY`: up to 10,000 attempts, each give-up counted in `hookstats`
  (`reg_close_lock_given_up`), because a lost registry record leaves a stale key handle behind.

### `close_hook_body`: `try_lock`, never `lock`

From `hook/close.rs`.

**`try_lock`, never `lock`.** This is best-effort reclamation, and a blocking acquisition here
hangs the process permanently.

A thread terminated while holding a `std::sync::Mutex` leaves it locked forever, and not
poisoned, so every `if let Ok(..)` in this crate is no defence against it. At process exit
Windows terminates every thread but one before `DLL_PROCESS_DETACH`, and the surviving thread
then closes handles on its way out. A blocking `lock` in the close path would then wait on a
dead frame for ever: one thread, zero CPU, immune to `TerminateProcess`. `aether_shim`'s own
`DllMain` keeps the same rule for a different lock: "one killed mid-write leaves a lock the
flush waits on forever".

`try_lock` cannot deadlock. Losing a reclamation is harmless: the entry is keyed by a handle
value that is about to become invalid, `opened_as` is bounded by `HANDLE_PATHS_MAX` against
unbounded growth, and the process is on its way out in the case that matters.

## Enumeration containment

A directory listing under a managed root is the director's `readdir`, whole and unmerged. The
real directory behind the mount never appears in one. The caller's buffer is filled after the
table lock is released.

### `serve_dir_query`, phase 2: what a listing may contain

From `hook/dirquery.rs`.

Phase 2 (unlocked): build the listing. The handle is tracked as a directory only because
`record_open` found `path_is_ours` true for it, so *every* listing built here is a listing
under a managed root, and the governing invariant says the real filesystem beneath a managed
root is unreachable by any spelling. A directory listing is a spelling. So exactly one thing may
appear in one: what the director serves. When the director's client routes the directory, its
`readdir` is the whole answer, authoritative and unmerged. No code can read a real directory
into a served listing.

A tracked directory the client does not route gets an empty listing, counted `contained` in the
report. It is not reached: `path_is_ours` (which decides tracking) and `FuseClient::route` (which
decides the listing) are the same question, `vpath_under_root`. It is kept because a branch that
would otherwise fail *open* is exactly the one worth having fail closed, should the two
predicates ever answer differently.

### `serve_dir_query`: whiteout markers in the director's listing

From `hook/dirquery.rs`.

A director's write layer may hold files spelled `<name>.__vfs_wh__`, whiteout markers a shim
wrote into it. The director lists them as ordinary files, so the listing would show the game a
phantom `<file>.__vfs_wh__` entry *and* leave the file it names listed. The shim drops every
marker, and the file it names, from the director's listing before the wildcard filter, not
after: see `hook/whiteout.rs::strip_whiteout_markers`, which also records why the filter is here
rather than in a shared spelling. The shim writes no markers itself; a handle-based delete under
a root asks the director, like a path-based one.

### `serve_dir_query`: what the whiteout filter does not cover

From `hook/dirquery.rs`.

**Enumeration only.** A marker does not hide its target from an `open` through the director:
there is no per-open hook here that could ask without a `stat` on every read.

### `serve_dir_query`, phase 3: fill the caller's buffer outside the lock

From `hook/dirquery.rs`.

Phase 3 (locked): store the built listing (if rebuilt) and serve a slice.

**The caller's buffer is filled after the guard is released, never under it.**
`write_dir_info` writes into a scratch buffer we own; the copy into `info` happens unlocked.

`info` belongs to the caller and may lie inside one of our own demand-paged regions, so touching
it can fault into `lazy_section`, which does file I/O, whose `NtClose` re-enters the shim and
takes the table lock again. `std::sync::Mutex` is not reentrant, so that second acquisition would
block forever on a lock the same thread already holds: zero CPU, one thread, and immune to
`TerminateProcess`, the shape `VFS_SHIM_BREADCRUMB` traces show for it.

A scratch buffer rather than cloning the entries: the copy is bounded by `length`, whereas a
directory listing is unbounded.

## Sealed root: opens

Under a managed root the director's answer is the caller's answer. Nothing is excepted by
file name, and nothing falls through to the real file system.

### `try_fuse_create`: no name is excepted

From `hook/file_open.rs`.

No basename is matched and sent elsewhere: `steam_appid.txt`, `SkyrimSELauncher.exe`,
`steam_api{,64}.dll` and `SkyrimSE.exe` are served by the director like any other name, and the
kernel is never called for them. The open either gets a synthetic handle from the director or is
sealed.

What needs the on-disk EXE is outside this hook: `CreateProcess` of the host image (the staged
copy).

That these names are served by the director is asserted by
`director_overlay/drm_names_route_to_director.rs` (each name is `Routed`, and the bytes come from
the director). The tracer is off unless `VFS_DRM_EXE_LOG` names a file.

### `try_fuse_create`: every under-root open is the director's

From `hook/file_open.rs`.

Every under-root open, read *and* write, goes through the director, and every answer it gives,
including the failures, is this function's answer too: no decision returns `None`, except behind
the explicit `allow_disk_fallthrough` opt-out.

A poisoned synth table fails closed: `STATUS_UNSUCCESSFUL`, and the director's `fh` is closed,
so the caller is never sent to the real call after the director has opened the file.
`try_fuse_mkdir`'s two `open_fuse` calls do the same.

Poisoning is not a live route either. The workspace builds with `panic = "unwind"` for both
profiles, deliberately, so nothing about poisoning is ruled out by the profile. What rules it out
is that nothing inside those critical sections can unwind. `synth_file` holds `TABLE`/`NEXT`
across `usize` arithmetic, `BTreeMap` insert/get/get_mut/remove keyed by `usize`, and `String`
clone/drop: no `unwrap`, no slice indexing, no caller-supplied closure, no `Ord` or `Drop` impl
that can panic. Allocation failure aborts rather than unwinding. Poisoning requires a panic to
unwind *out of a held guard*, and there is no panic here to unwind.

`contain_panic` does not make this safe by itself: it catches a panic at the hook boundary, but
the guard's drop has already set the poison flag by then, so later calls would see it. Re-check
the argument above if `synth_file` ever grows a fallible or reentrant operation under those
locks.

## Sealed root: statuses

A path the director does not serve is sealed, for reads and writes. The statuses that go with it
are chosen by cause, so callers' idioms (open-for-write then create, delete then create) keep working.

### `try_fuse_create`: a path the director does not have is sealed

From `hook/file_open.rs`.

Not in director: seal the path, for reads and writes alike. The *only* way out of this arm
without a status is the explicit `VFS_ALLOW_DISK_FALLTHROUGH` opt-out, which unseals the root
wholesale (see `allow_disk_fallthrough`) and is off by default. Behind it an under-root miss
passes through to the real file, for reads and writes.

A write that fell through would put content the provider graph never saw somewhere the director
cannot account for, and would physically create a file under a root whose whole contract is that
the real filesystem beneath it is unreachable.

### `try_fuse_create`: the two meanings of `ST_NOT_FOUND` on a write open

From `hook/file_open.rs`.

Two different failures wear `ST_NOT_FOUND` on a write open, and NT distinguishes them, so this
must too:

- The open asked to create (any of SUPERSEDE / CREATE / OPEN_IF / OVERWRITE_IF set
  `OPEN_CREATE`) and the director still said not-found: no writable provider is mounted anywhere
  over this path. The name is not what is missing (the caller was going to supply it), so this is
  `STATUS_OBJECT_PATH_NOT_FOUND` (`ERROR_PATH_NOT_FOUND`), the same answer NTFS gives for a
  create whose containing directory does not exist.
- The open did not ask to create (FILE_OPEN / FILE_OVERWRITE with write access: "open the
  existing file for writing"). Then the file itself is absent and the answer is the ordinary
  `STATUS_OBJECT_NAME_NOT_FOUND` (`ERROR_FILE_NOT_FOUND`), the same one the read seal returns.
  Answering PATH_NOT_FOUND here would mislead the common "open-for-write, and on
  ERROR_FILE_NOT_FOUND create it" idiom into thinking the directory was gone.

### `try_fuse_create`: other director errors on a write

From `hook/file_open.rs`.

Deliberately *not* merged with the `ST_NOT_FOUND` arm above. That one is a path no provider
serves; this one is a provider that served the path and then refused or failed the write, and the
two want different answers at the NT boundary:

- `ST_READ_ONLY` is the director's own policy status, meaning "no writable provider serves this
  path". That is a permission fact, not a fault, and `STATUS_ACCESS_DENIED` is what a real
  read-only filesystem answers, a status callers already have code for, unlike
  `STATUS_UNSUCCESSFUL`'s `ERROR_GEN_FAILURE`.
- `ST_IS_DIR` means the path is a directory and the caller asked to create or replace a file over
  it. The two non-creating dispositions never get here (`dir_open_downgrades` already turned them
  into the directory open the caller meant), so what is left is a file create aimed at a
  directory, and NT has a status that says exactly that.
- Anything else (I/O error, bad request, a provider that broke) is a failure:
  `STATUS_UNSUCCESSFUL`, matching the read side, which likewise refuses to fall through.

There is no `allow_disk_fallthrough` escape here, again matching the read side: that switch
relaxes "the director does not have this", never "the director failed".

## Sealed root: deletes and renames

Deletes and renames follow the opens: both sides under one root and routed, or no root at all and
trampolined. Anything in between is refused.

### `delete_hook_body`: the path-based delete

From `hook/file_mutate.rs`.

`NtDeleteFile` hook: the path-based delete.

**It is the one NT API that takes a path and deletes.** The others that change a file take a
handle, so an unhooked one fails safely: under a managed root the caller is holding a synthetic
handle, the kernel does not own it, and the call comes back `STATUS_INVALID_HANDLE`.
`NtDeleteFile` takes only an `OBJECT_ATTRIBUTES`; unhooked, it would resolve the path itself and
unlink the real file under the root.

**The decision is made on the path, like `create_hook`/`open_hook`, and by the same machinery.**
`path_of_tracked` decodes the `OBJECT_ATTRIBUTES` (including a handle-relative name, and including
the FUSE-synthetic `RootDirectory` a virtual directory handle produces), and the question asked of
that path is the one the open hooks ask: `FuseClient::route`, the director's notion of the root. If
it claims the path, the director's answer is the caller's answer, both ways: `Opcode::Delete`
accepted is `STATUS_SUCCESS`, `Opcode::Delete` refused is a failure the caller sees. It never
continues to the kernel from here, for the same reason `try_fuse_create` does not: a refusal that
falls through is not a refusal. `setinfo_hook` gives a handle-based delete of the same path the
same answer (`director_delete_or_rename`).

Outside every root the call is trampolined unchanged, which is most of them: a hook with an
opinion about every delete in the process would break the rest of it.

### `close_hook_body`: `FILE_DELETE_ON_CLOSE` on a synthetic handle

From `hook/close.rs` and `hook/file_open.rs`.

**A third delete route.** A delete can be an `NtCreateFile` with `FILE_DELETE_ON_CLOSE` followed
by `NtClose` rather than a disposition set-info. The director has no
delete-on-close of its own, so the shim keeps it: `route_open` records the flag on the synthetic
handle it returns (`synth_file::set_delete_on_close`), and `close_hook_body` sends
`Opcode::Delete` for the handle's path (the path it is named by when it closes, so after a rename
through it, the new one) after releasing the `fh`, as NT deletes at the last close.

- **A refusal cannot be reported.** `NtClose` has no way to say the delete failed, and
  `DeleteFileW` returns TRUE either way, so a refusal (a read-only layer, a provider error, a
  director that is gone) is counted with its path (`hookstats::note_delete_on_close_refused`, the
  report's "FILE_DELETE_ON_CLOSE deletes the director refused" section, and the trace). It is not
  refused up front with `STATUS_CANNOT_DELETE` as NT would: the open carries `DELETE` access,
  which is not a write open, and nothing in a read open's answer says whether the path is
  deletable, so knowing would cost a round trip on every such open.
- **No second delete.** A set-info delete that succeeds through a handle that also has the flag
  clears it, so the close does not send `Opcode::Delete` again, which could delete a file
  recreated under the same name in between.
- **Not honoured on a directory `try_fuse_mkdir` created.** That handle is synthesised without a
  path recorded on it (`open_fuse(0, 0, true)`) and the flag is never set, so a directory created
  with `FILE_DELETE_ON_CLOSE` survives its close. Not seen in practice; a known gap.

### `delete_status_for`: mapping a director refusal

From `hook/file_mutate.rs`.

The NT status for a director `Opcode::Delete` refusal.

**Flattening every refusal to `STATUS_UNSUCCESSFUL` is not neutral.** That maps to
`ERROR_GEN_FAILURE`, and the delete-then-create idiom (the single most common thing callers do
with a delete) treats only `ERROR_FILE_NOT_FOUND` as benign and gives up on anything else. So a
delete of a path the director does not have would stop callers that a real filesystem lets
straight through. The open path distinguishes these (`try_fuse_create`'s `Err` arms); this is the
same mapping for the same reason, kept as one function so the two cannot drift:

- `ST_NOT_FOUND` -> `STATUS_OBJECT_NAME_NOT_FOUND` (`ERROR_FILE_NOT_FOUND`). Nothing to delete is
  not a failure to delete.
- `ST_READ_ONLY` -> `STATUS_ACCESS_DENIED`. The director's own policy status for "no writable
  provider serves this path", and `ERROR_ACCESS_DENIED` is what a real read-only filesystem
  answers a `DeleteFileW`.
- `ST_IS_DIR` -> `STATUS_FILE_IS_A_DIRECTORY`, which `RtlNtStatusToDosError` folds to
  `ERROR_ACCESS_DENIED`, which is what `DeleteFileW` returns when the name is a directory.
- Anything else (I/O error, a provider that broke) is a failure and keeps `STATUS_UNSUCCESSFUL`.

### `setinfo_source_path`: finding the path of a handle

From `hook/file_mutate.rs`.

The NT path a handle-based delete/rename should act on, and whether finding it required
consulting the OS about the handle's *current* target (the same provenance bit [`DecodedPath`]
carries, for the same reason: a `RootMap`-backed answer computed from it must not be cached under
it).

**The third source is what closes an escape.** The `under_root` record is written only on an open
*this shim intercepted*. A handle inherited across `CreateProcess`, duplicated in from another
process, or opened before injection is in no table of ours, and treating that miss as "nothing to
do" would hand a delete to the real `NtSetInformationFile`, unlinking the real file under a
managed root: the breach `delete_hook` exists to prevent, by a different door. There is no cheap
backstop for it: a miss leaves no path at all, so there is nothing to apply `path_is_ours` to
until one is recovered.

So ask the OS, as `parent_dir_of_handle`'s case 4 does for `OBJECT_ATTRIBUTES.RootDirectory`:
`GetFinalPathNameByHandleW` needs no reopen, since the caller is handing us a handle it currently
holds.

**The order is correctness, not only cost.** The table holds the path the caller *named*, so it
wins wherever there is one:

1. `under_root`: an intercepted open whose path was under a managed root.
2. `opened_as`: every other intercepted open. A handle here but not in (1) is one `record_open`
   declined, i.e. outside every root, so this answers the common "delete a file that is none of
   our business" case without touching the OS.
3. `GetFinalPathNameByHandleW`. Only reached for a handle the shim never saw opened, and only on a
   delete/rename set-info, which is rare; this is not a per-call cost on any hot path.

### `setinfo_hook_body`: what sits on top of the handle routes

From `hook/file_mutate.rs`.

`NtSetInformationFile` hook. For a synthetic (director-served) handle it routes truncate
(`FileEndOfFileInformation`), delete and rename over the ring. A real handle whose path is under a
root (opened before injection, inherited, duplicated in, or a fall-through open) gets the same
delete and rename answer from the same function (`director_delete_or_rename`), and the real
operation never runs, so the real file is preserved while the path reads as gone or moved.

Two things sit on top of that, each with its own comment at the check itself:

- **The source is resolved even when no table knows the handle** (`setinfo_source_path`).
- **A refusal keyed on the *target*, not the source.** A rename whose destination lands under a
  managed root is refused even when the source is outside every one of them and no source-keyed
  arm ever looked at it.

Between them the rule is one sentence: a rename either has both sides under the same root, and is
routed, or it touches no root at all, and passes through. Everything else is refused, and nothing
under a root reaches the kernel.

### Hard links (`FileLinkInformation`, `FileLinkInformationEx`)

From `hook/file_mutate.rs` (`refuse_link_touching_root`; the synthetic-handle arm in
`setinfo_hook_body`). The link classes are laid out exactly as the rename classes
(`ReplaceIfExists`/`Flags` at 0, `RootDirectory` at 8, name length at 16, name at 20), so the target
is read with `parse_rename_target`. The director protocol has no link operation, so a link has no
route: it either touches no root and passes through, or it is refused.

- A synthetic handle as the source: refused, `STATUS_ACCESS_DENIED`.
- A real handle whose resolved path is under a root (`setinfo_source_path`, which asks the OS for a
  handle no table knows): refused.
- A target under a root, from a source outside every root: refused. This is the write escape: the
  kernel would otherwise create a real file under a root that seals everything the graph does not
  serve.
- A target that cannot be parsed (a name length past the buffer, a handle-relative name against an
  unknown directory): refused, fail closed. Only a parsed target can be shown to be outside a root.
- Both ends outside every root: passes to the trampoline.

Each refusal is counted (`hookstats::link_refused_count`).

### `setinfo_hook_body`: a rename to a different root

From `hook/file_mutate.rs`.

A rename whose target lands under a *different* root is refused rather than guessed at: RENAME
carries one root for both sides, and the provider contract has no cross-root move here. It does
not fall through: the answer is `STATUS_UNSUCCESSFUL`, the same as any other refused
delete/rename, for both kinds of handle.

### `setinfo_hook_body`: the source is under a root

From `hook/file_mutate.rs`.

**The source is under a managed root, so the director answers.** `tramp` would hand the operation
to the kernel, which acts on the real file. Three operations would reach the kernel that way:

 - A delete of a path resolving with an empty remainder, the root itself.
 - A rename out of a managed root to a target outside every one of them, which *unlinks a real
   file under a managed root*. That the destination is legitimately outside does not make the
   source side any less of a breach.
 - A rename whose target cannot be parsed at all (`parse_rename_target` -> `None`, e.g. a target
   named against a directory handle we cannot resolve).

All three go to `director_delete_or_rename`, which answers every operation on a routed source:
the delete is the director's, and a rename whose target is not under the same root is refused
with `STATUS_UNSUCCESSFUL`.

### `setinfo_hook_body`: a rename whose target lands under a root

From `hook/file_mutate.rs`.

**A rename whose *target* lands under a managed root.** Everything above is keyed on the
*source*, and for a source outside every root none of it runs: `record_open` records a handle as
under a root only when `path_is_ours(path)`, so an outside handle is never recorded and the
source-keyed arm is skipped. Without this check `tramp` would perform the move, physically
creating a file under the destination root, where it would then read back as missing because that
root seals every path the provider graph does not serve.

The destination is what decides containment. Content crossing *into* the VFS by a route the
director never saw is the same failure as content crossing out of it, and the source being
legitimately outside does not make the target's root any less managed.

Refused rather than routed, and there is no third option available: `Opcode::Rename` carries one
root and two vpaths under it (see `FuseClient::rename`), so the provider contract has no operation
for an import from outside. `STATUS_ACCESS_DENIED` rather than the `STATUS_UNSUCCESSFUL` the
cross-root arm returns, because it is a different answer: cross-root is "the graph cannot express
this move", this is "the destination will not accept content by this route at all".

NOTE: `parse_rename_target` discards `parent_dir_of_handle`'s OS-consulted provenance bit, so a
target named against a directory handle the shim never saw opened reaches `path_is_ours` here
without an `UncachedScope`. That is the known gap `parse_rename_target` records; it is listed
there so both callers are fixed at once.

## Panic containment

Every `extern "system"` entry point runs its body inside `contain_panic`. A panic becomes a
failure status and a log record instead of a dead game process, and the reentrancy counter is
only ever raised by a guard whose `Drop` lowers it.

### `ShimIoGuard`: the only way to raise the reentrancy counter

From `hook/entry.rs`.

RAII form of [`HOOK_REENTER`] for shim-initiated file I/O. `enter()` returns `None` when the guard
is already held on this thread, the caller's signal that it is already running *inside* the
shim's own I/O and must not start more. While it is held, every NT file call this thread makes
takes `create_hook`/`open_hook`'s `in_hook_reenter` fast path straight to the real ntdll, which is
the point: the shim's own file I/O (the stats report, the panic log, the diagnostic traces) must
reach the real filesystem rather than be re-decided by the hooks it runs inside.

**This is the only way to raise the counter, and that is deliberate rather than tidy.** A raw
begin/end pair around file I/O loses the end when a panic lands between the two, and that
failure is permanent and silent: the counter stays at 1 for the life of the thread, so every
later hook call from it takes the `in_hook_reenter` fast path to real ntdll, and the process
quietly stops being virtualized on that thread while every counter keeps reporting ordinary
activity. Since `hook::contain_panic` catches panics, that "later" exists, so the counter can only
be raised by a value whose `Drop` lowers it, unwinding included.

### `STATUS_HOOK_PANICKED`: why a generic failure

From `hook/entry.rs`.

What every hook returns when [`contain_panic`] catches a panic in its body.

The choice that matters is that it is a failure, with the NTSTATUS severity bits set, so no caller
can mistake it for a completed operation. A hook that panicked half way through has written
nothing to the caller's output buffer and stored nothing in its `*mut HANDLE`; answering
`STATUS_SUCCESS` would hand the game an uninitialised handle value and a buffer of stack garbage
to parse, which is worse than an abort: a crash at least stops at the fault.

It is `STATUS_UNSUCCESSFUL` and not something more specific for the opposite reason. A panic
means the shim does not know what happened, and every *specific* status is a claim it is not
entitled to make: returning `STATUS_OBJECT_NAME_NOT_FOUND` tells the game the file does not exist,
and it may carry on without it; `STATUS_ACCESS_DENIED` invites a retry loop; `STATUS_NO_MORE_FILES` from an enumeration hook
silently truncates a directory listing. Generic failure is the only answer that says "this
operation did not happen" without also asserting why.

It is uniform across every ntdll entry point because a panic is the same event in each of them,
and because a per-hook table of "best" statuses would be one more chance per hook to pick one that
a caller treats as benign. `cpiw_hook` is the one exception and is not an exception to the
principle: `CreateProcessInternalW` returns a Win32 `BOOL`, where this constant's bit pattern is
*non-zero* and therefore reads as success. It returns `FALSE` instead; see the `on_panic` column of
the `CreateProcessInternalW` row in `detour_table!`.

Several hooks return this same status when their trampoline is missing, so the value alone does
not distinguish a panic from that. The distinguishing record is `hookstats::note_hook_panic` plus
the shim panic log, both of which a panic writes and a missing trampoline does not.

### `contain_panic`: what the wrapper changes

From `hook/entry.rs`.

Run one hook body with its panic contained at the `extern "system"` boundary, and report
`on_panic`'s value to the caller if it faults.

**What this changes, and what it does not.** With `panic = "unwind"`, a panic inside an
`extern "system"` fn runs the `Drop` impls of every Rust frame below the boundary, in order, and
*then* hits rustc's forced `core::panicking::panic_cannot_unwind` and takes the process down with
`0xC0000409`. The wrapper does not change which destructors run (the same unwind runs the same
ones); it changes only where the unwind stops and what happens there. The unwind never reaches the
game's frames either way (the forced abort is at *our* boundary, not theirs); what the game gets is
a returned status instead of a dead process.

That the inner destructors run is a requirement here, not a tolerated cost: [`ShimIoGuard`]'s
`Drop` is what releases this thread's reentrancy counter, and a panic that skipped it would leave
every later hook call on that thread falling through to real ntdll, a silent un-virtualization far
harder to diagnose than a crash.

#### `AssertUnwindSafe`

Every hook body captures raw pointers from the NT call and touches process statics, so none of
these closures is `UnwindSafe` and the assertion is unavoidable. It is also true here, for a reason
narrower than the general case: `UnwindSafe` guards against *observing* state that a caught unwind
left half-updated, and this function observes nothing. On the `Err` arm it reads nothing out of the
closure, touches none of the captured pointers, and returns a constant. Every process-wide table
this crate shares between hooks (`HANDLES` and `hookstats`' accumulators) is behind a
`std::sync::Mutex`, which poisons on a panic taken while held, and every lock site in this crate
treats `Err` as "no entry". So a later call cannot read a torn value out of one; it reads nothing,
which is the same thing it does on any other lock failure.

The consequence: a panic taken while one of those tables is locked poisons it for the rest of the
process, and the handle tracking it backs degrades to permanently empty. That is a loss of
fidelity and it is why the caught panic is counted loudly rather than swallowed.

#### Visibility

`pub` because the shim's `extern "system"` surface is not confined to this crate: `aether-shim`
owns `DllMain` and `vfs_shim_sync_bootstrap`, which are entry points Windows calls, and which must
contain their panics for the same reason and by the same route. One containment function for the
whole injected DLL is what lets `no_extern_hook_bypasses_the_panic_containment_macro` check both
crates against a single marker.

### `install_panic_hook`: the log is the only record of a contained panic

From `hook/entry.rs`.

Record shim panics, which do not take the game down.

The workspace builds with `panic = "unwind"` for both profiles, deliberately, so a binding can
turn a panic into a host-language exception. Every hook is `extern "system"`, and rustc plants a
forced abort wherever an unwind would cross that boundary: without containment, a panic inside
such a function prints `thread caused non-unwinding panic. aborting.` and exits `0xC0000409`
(`FAST_FAIL_FATAL_APP_EXIT`). [`contain_panic`] catches at each boundary and returns
[`STATUS_HOOK_PANICKED`] instead. Deleting the `catch_unwind` makes
`a_panicking_hook_returns_a_failure_status_instead_of_aborting` kill the *test process* with
exactly that code.

So this hook's job is to be the only record there was a fault at all: a contained panic is
invisible from outside the process (the game gets a failed file operation and carries on), and
this log is the only place the message, location and thread survive. (`hookstats`' caught-panic
counters are the aggregate, but they only reach a reader if `VFS_SHIM_STATS_LOG` is set.) The
`0xC0000409` attribution still matters for the panics that *do* abort (a panic inside this hook,
or in code the containment does not cover), where the exit is otherwise an unattributable
`STATUS_STACK_BUFFER_OVERRUN`, indistinguishable from a stack-cookie or CFG failure in the game,
and localisable only by bisecting.

`set_hook`'s hook runs at panic time, before any unwinding begins, so the message is written
whether the unwind is later caught or aborts. A logged message therefore does not imply the
process died, for two reasons: a panic on the stats reporter thread kills only that thread and
never reaches an `extern` boundary at all, and a panic in a hook is caught at that boundary and
answered with a status. Writes to `VFS_SHIM_PANIC_LOG`, else `<state dir>/shim-panic.log`, else a
fixed fallback: a panic here must never be silent for want of a path.

## Name-query consistency

`GetFinalPathNameByHandleW` builds its answer from `NtQueryObject` and two classes of
`NtQueryInformationFile`, and treats them as describing one file. The hooks answer all of them or none.

### `qif_hook_body`: classes 1, 9 and 48 describe one path

From `hook/file_info.rs`.

`NtQueryInformationFile` hook. Spoofs the two name classes, `FileNameInformation` (9) and
`FileNormalizedNameInformation` (48), on a redirected handle -> the virtual path, so
`GetFinalPathNameByHandleW` reports where the mod file appears to live. Everything else passes
through.

`GetFinalPathNameByHandleW` builds its answer from three sources and treats them as describing one
file:

1. `NtQueryObject(ObjectNameInformation)`: the full NT name;
2. `NtQueryInformationFile(FileNameInformation)` (class 9), used for its length only: the device
   prefix is taken to be `ObjectName[.. ObjectName.len - class9.len]`;
3. `NtQueryInformationFile(FileNormalizedNameInformation)` (class 48), appended to the drive
   letter that prefix maps to.

Spoof any one of those alone and the subtraction in (2) slices at the wrong offset, leaving a
"device" that maps to no drive, so the call fails with `ERROR_FILE_NOT_FOUND`.

The rule is therefore all three or none: classes 1, 9 and 48 describe the same path, and the
subtraction lands on the real device prefix because both operands move by the same amount.
`file_hooks/hook_identity.rs` holds `GetFinalPathNameByHandleW` to the virtual path.

### `qobj_hook_body`: the prefix convention, discovered

From `hook/file_info.rs`.

`NtQueryObject` hook. Answers `ObjectNameInformation` (class 1) for a handle the shim redirected ->
the VIRTUAL path, in the prefix convention this host uses. Every other class, and every handle we
do not track, passes through untouched: this API answers about events, mutexes, sections and
registry keys too, and inventing a name for one of those would break unrelated Windows APIs.

The prefix convention is the host's, not assumed: the trampoline runs first and its answer's
prefix is reused, so the virtual name is in whatever form the host gives a real file's.
`file_hooks/identity_objectname.rs` holds the virtual name and the host's size-probe contract.

## Child processes fail closed

The invariant is stated over "any process in the session". A process the shim cannot virtualise
must not run, so `CreateProcessInternalW` (hooked in `hook/process.rs`) has no failure mode that
resumes a child without the shim.

**The rule.** Every `CreateProcess*` under the shim funnels into the hook, which forces
`CREATE_SUSPENDED` and injects the child (`child::inject_child`: grow the primary stack, remote
`LoadLibrary` of the shim, whose `DllMain` bootstraps before it returns, then check the ready and
failed events). Any failure of that, whatever the step, ends in `refuse_child`:

- the child is terminated (and waited for briefly, so a caller that sees the failure sees no child
  either) and both handles are closed and cleared;
- the call returns `FALSE` with `ERROR_PROCESS_ABORTED`;
- `hookstats::child_inject_refused_count(<reason>)` is bumped, ungated, and the stats report prints
  a `CHILD PROCESSES REFUSED` section right after the banner and the caught-panics section, ahead
  of the counters;
- the child is never released: its primary thread was never resumed, so none of its own code ever
  runs;
- the refusal is appended as `<image> <reason>` to the file `VFS_CHILD_REFUSED_LOG` names (the
  ready file plus `.child-refused`, set by the injector and inherited), which the director can
  report.

The failures: the child's bitness differs from the shim's (`child-32bit` for a 32-bit child of a
64-bit process, `child-64bit` for a 64-bit child of a 32-bit one, checked first with
`IsWow64Process2`; a shim loads into its own bitness only, so it fails at once and is named, not
exempted), no `SELF_DLL` (the shim does not know its own DLL path, so it cannot inject), the child
exiting early, `LoadLibrary` not starting or not finishing within the timeout, the child's shim
reporting a bootstrap failure, and no ready signal once `LoadLibrary` has returned.

**Remote injection is the only activation.** The target and each child are created suspended, get
the shim by remote `LoadLibrary`, and only then run (or, for a child its caller created suspended,
are left suspended for the caller to resume). A caller that asked for a suspended child gets it
suspended, with the shim already in. No image is edited, on disk or in memory.

**Nothing is skipped on purpose.** The hook does not exempt system processes, helpers or anything
else; `VFS_INJECT_*` switches (`INJECT_CWD`, `INJECT_STEAM_HELPER`, `INJECT_NEW_CONSOLE`) belong to the top-level
injector, which starts the Steam helper itself, outside the shim. The only knob is
`VFS_CHILD_CWD_ROOT`, which changes the child's working directory, not whether it is injected. A
child that cannot be injected (a 32-bit image, for instance) therefore fails to start; if a case
like that needs to run, it needs an explicit, named exemption, not a silent resume.

**Children stay in the launch's job.** The hook creates every child with
`CREATE_BREAKAWAY_FROM_JOB` removed (`child_creation_flags`), so on Windows a child stays in the
launch's Job Object even when it asked to leave, and the launch waits for it and stops it like any
other. A child that escaped would keep doing file I/O through the VFS after the host saw the launch
end. The job allows no breakaway, so the flag would otherwise make the `CreateProcess` fail with
`ERROR_ACCESS_DENIED`; stripped, it cannot.

**What the child inherits.** After a shim has written its own ready state it drops
`VFS_SHIM_READY` from its environment (`finish_ready_handshake`), so descendants do not overwrite
the top-level ready file and boot log. A child does not need it: it answers its spawner by event.

**How the child tells the parent it failed.** The child's shim sets `Local\vfs_shim_ready_<pid>`
once its hooks are live. When its bootstrap fails it sets `Local\vfs_shim_failed_<pid>` instead
(`signal_bootstrap_failed`), and the parent waits on both events and on the child's process
handle, so a failed or crashed child is refused at once rather than after the timeout. A child that
never answers is refused at the timeout.

**The timeout.** The parent waits as long as the top-level launch did, for each of its two waits
(sentinel, ready). `run_target_with_shim` writes `RunConfig::ready_timeout` into
`VFS_READY_TIMEOUT_SECS` in the target's environment; the shim reads it back with
`aether_env::ready_timeout_secs()` (default `DEFAULT_READY_TIMEOUT_SECS`, 180), so a launch's own
timeout applies to every child it starts. A launcher that creates a child with an explicit environment block lacking the
variable gets the default (the same launcher would also lose `VFS_SHIM_CONFIG`).

**Tests.** `aether-hooks/tests/diagnostics/child_inject_fails_closed.rs`: the spawn fails, no child
remains, the child never ran.

## Lock semantics

`NtLockFile` on a synthetic handle is granted without being held. This is a known gap.

### `lock_hook_body`: a lock that is granted but not held

From `hook/file_io.rs`.

`NtLockFile` hook: grants byte-range locks on synthetic handles locally.

**Why this exists.** A synthetic handle is a tagged value in `synth_file`'s table, not a kernel
file object, so any NT call without a detour hands that value to the real kernel and gets
`STATUS_INVALID_HANDLE` back. A caller that locks a range before reading or writing it would fail
at the lock, and never read or write at all.

**The deliberate semantic gap.** This grants a lock that does not exist. Nothing is recorded,
nothing conflicts, and two callers asking for the same exclusive byte range both get
`STATUS_SUCCESS`. That is chosen, not overlooked:

- Inside a sealed managed root the director is the only route to the bytes, and there is no
  cross-process byte-range locking anywhere in the design, so there is no lock table for a real
  answer to consult.
- Refusing instead (`STATUS_LOCK_NOT_GRANTED`) would leave such a caller exactly as broken as an
  unhooked call does; it swaps a wrong status for a different wrong status.

**Do not read that as "there is only one writer".** There is not, by design: `cpiw_hook` propagates
injection into child processes, so a launcher and a game (or a game and a mod manager's helper) are
routinely in one session. A read-modify-write takes its lock to stop two writers losing each
other's updates; two injected writers on one file are both granted the same exclusive range, and
one update can disappear.

That is a real hole; it is accepted because the alternative is a file the caller cannot read at
all, not because it is harmless. Closing it needs a byte-range table in the
director, the only component both processes share. Meanwhile `hookstats::note_synthetic_lock`
counts every grant by path, so the contention shows up in a report instead of only in corrupted
settings.

**Which handles this answers.** Only ones [`open_synth`] resolves. The bit-47 tag test alone would
also catch `INVALID_HANDLE_VALUE` and any closed or never-issued synthetic handle, and answering
`STATUS_SUCCESS` for those would report a lock held on a file the caller never opened.

**Completion.** Answered synchronously: `STATUS_SUCCESS`, a completed `IO_STATUS_BLOCK`, `SetEvent`
if the caller supplied one and its APC queued to the calling thread if it supplied that, the same
shape `read_hook` and `write_hook` use, because a `ReadFileEx` caller sleeps alertably until the APC
runs however done the read is. `note_read_completion` classifies every synthetic lock by the
completion its caller expected, in the report's async section. A handle bound to a completion port
is the case still not delivered; `iocp_binds` counts those. `FailImmediately` needs no branch:
`false` means the caller is willing to block for the lock, and an immediate grant satisfies that
strictly better than waiting.

## Copying a file

`NtCopyFileChunk` with a director file at either end answers as it does for two real files.

### `copy_chunk_hook_body`: read and written here, by the read and write hooks' bodies

From `hook/file_io.rs`.

`CopyFile`, `CopyFileEx` and `CopyFile2` copy with this call since Windows 11 22H2. It takes two
handles, so NT refuses a synthetic one: `STATUS_INVALID_HANDLE`, which the program sees as the copy
failing. The export is absent on older hosts and under Wine, where a copy is reads and writes.

- **One code path for the bytes.** Each piece (1 MiB at most) goes through `read_hook_body` and
  `write_hook_body`, which take real handles and synthetic ones, so cache invalidation, the size a
  handle reports, append-only handles and a full disk are theirs.
- **A real handle may be asynchronous.** Its part is given an event of the shim's own and waited for.
  The event's low bit is set, so that a completion port the program bound to the file hears nothing of
  the parts. The program's own event is set once, at the end.
- **Measured on Windows 11** and compared in `tests/harness/copies.rs`: a copy that runs past the end
  of the source is shorter and succeeds, one that begins at the end or past it is
  `STATUS_END_OF_FILE` with a count of 0, one of no bytes succeeds, and a synchronous file's position
  is left after the last byte copied.

`CopyFile` of 1 MiB or more first asks both files for `FileVolumeNameInformation`, and trusts the
length. `fuse_query_information` answers it with the device of the drive the path is on.

**An information class nothing here knows is answered with zeros**, not with the caller's own
uninitialised buffer: a length among them is then 0.

## Flushing a mapped view

`NtFlushVirtualMemory` in a view of a director file answers as it does in a read-only view of a real
file. It never fills a page and never claims a write that was lost.

### `flush_view_hook_body`: NT first, then the views it does not know

From `hook/section.rs` and `synth_section.rs` (`flush_status`).

A view of a director file is private memory (filled whole) or a view of a pagefile section
(demand-paged). NT answers a flush in the first `STATUS_NOT_MAPPED_VIEW`, which `FlushViewOfFile`
reports as `ERROR_INVALID_ADDRESS`, and in the second `STATUS_NOT_MAPPED_DATA`, which it takes for
success. .NET flushes each view of a `MemoryMappedFile` as it is disposed, read-only ones too, and
throws on the error.

The real call goes first, and only those two statuses are looked at again. So NT itself checks the
process handle, the pointers and a length that wraps, rounds the base down to its page, and flushes a
real file's view; a real view's flush takes no lock of ours.

What NT answers for a read-only view of a real file, measured on Windows 11 and compared call by call
in `tests/harness/sections.rs`:

- A range inside the view, to the end of its last page: `STATUS_SUCCESS`, the base rounded down to its
  page, the size as it was given (0, "to the end of the view", stays 0), and an `IO_STATUS_BLOCK` of
  `STATUS_SUCCESS` and 0.
- A range that runs past the view: `STATUS_NOT_MAPPED_VIEW`, in the block too, the base rounded. The
  range runs from the address given, not from its page. The view is the one mapped, not the section's
  whole region: a window ends where the caller's view does.
- An image's view: `STATUS_NOT_MAPPED_DATA`. A served image's view is a real one, of the file the shim
  wrote for it; one the shim mapped itself gives the same answer from the table.

**A shared writable view is left to NT.** The shim maps one when asked, but what the program writes
there stays in its memory and never reaches the director. This is a known gap. A flush is where a
program learns whether its bytes were stored, so the shim does not answer success for it: the flush
fails as it would with no hook (a demand-paged view's is `STATUS_NOT_MAPPED_DATA`, which
`FlushViewOfFile` hides). A copy-on-write view's writes are the process's own, and its flush succeeds.
