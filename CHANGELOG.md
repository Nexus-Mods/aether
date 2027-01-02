# Changelog

What each Aether release changes for a director or a program built on
Aether's crates. Newest first.

## Unreleased

### Fixed

- `CopyFile` and its kin failed with `ERROR_INVALID_HANDLE` on Windows 11 22H2
  and later when either file was a director's: they copy with
  `NtCopyFileChunk`, which the shim did not hook. Any program that copies a
  file under a root lost it, .NET's `File.Copy` included (SMAPI's backup of
  the saves, among others). The shim now copies such a file itself, with
  ordinary READs and WRITEs; two real files are still NT's to copy.
- `NtQueryInformationFile(FileVolumeNameInformation)` of a director file
  answered success and wrote nothing, and `CopyFile` of a file of 1 MiB or
  more then crashed on the length it read there. It names the volume of the
  file's path now. A class the shim does not know is answered with zeros.

## 1.2.2

### Fixed

- `FlushViewOfFile` of a view of a director file of up to 256 MiB failed
  with `ERROR_INVALID_ADDRESS`: such a view is the shim's own memory, and
  NT flushes only a file's. .NET flushes every view of a `MemoryMappedFile`
  as it is disposed, so a program that read a served file through one threw
  an `IOException` there (SMAPI's SpaceCore died on entry). The shim now
  hooks `NtFlushVirtualMemory` and answers for its views, demand-paged ones
  too, what NT answers for a read-only view of a real file; it reads and
  sends nothing. A shared writable view's flush still fails as before: what
  a program writes through one never reaches the director.

## 1.2.1

### Removed

- `VFS_FORCE_INJECTION` (`aether_env::FORCE_INJECTION`), a name the shim
  accepted and ignored since remote-thread injection became its only
  activation, is no longer a handshake name: it is gone from
  `contract/env.json`'s `config` table and from the docs. A director may
  stop setting it; one that still does is unaffected.

## 1.2.0

### Added

- The injector's early layer: what a program's static imports do in their
  `DllMain`, during process initialisation and so before the injector's
  remote thread would load the shim, goes through the VFS. A proxy DLL a
  mod ships beside the program (an ASI loader's `version.dll`, ReShade's
  `dxgi.dll`, RED4ext's `winmm.dll`) read its settings and listed its
  plugins on real disk, in the staged folder, and wrote its log there.
  Before the target runs, the injector maps a small import-free stub into
  it and points six ntdll exports at it; the first of those calls once
  kernel32 has initialised loads the shim right there, before any other
  DLL's `DllMain`, and the loader's own earlier probes are served by the
  injector from the director. A child the shim starts gets the stub too,
  so its static imports run with its shim live
  (`aether_inject::inject_dll_early_exit_code`). x64 and 32-bit (WOW64)
  targets, on Windows and Wine. `VFS_EARLY_LAYER=0` turns it off, `VFS_EARLY_SHIM=0` keeps
  only the serving, `VFS_EARLY_TRACE=1` reports what it did
  (`docs/architecture.md` 4.1).
- vproxy.dll's `VFS_FIXTURE_VPROXY_LIST` (its `DllMain` lists a pattern
  and reads each match) and `VFS_FIXTURE_VPROXY_WRITES` (it writes a file
  beside the program), for a director's tests of the above.

## 1.1.2

### Fixed

- Under Wine, a DLL loaded by its path under a root's backing directory
  (a plugin loader that builds paths from its own module name before the
  shim renamed it, such as RED4ext's plugins) failed to load with
  `STATUS_DLL_NOT_FOUND`, or loaded whatever followed the name in memory.
  The shim passes such a name on by the root's location, and that string
  had no NUL after it; Windows reads a DLL name to its `Length`, but Wine's
  `LdrLoadDll` reads it to its NUL. The respelled name is now NUL-terminated,
  with `MaximumLength` counting the NUL, as NT builds its own.
- A directory listing that finds nothing (an empty directory, or a search
  pattern that matches no entry) answered its first query with
  `STATUS_NO_MORE_FILES`, so `FindFirstFileExW` failed with
  `ERROR_NO_MORE_FILES`. NTFS answers that query `STATUS_NO_SUCH_FILE`
  (`ERROR_FILE_NOT_FOUND`), which Rust's `read_dir` and other callers take
  for an empty directory; the shim now does too, and a later query still
  ends with `STATUS_NO_MORE_FILES`. (Under Wine, redscript's compiler
  panicked listing an empty `r6\logs`.)

## 1.1.1

### Added

- A director that serves no registry says `"registry": false` in its mount
  answers, as one that serves no overlays says `"layers": false`, and
  refuses the mount of a tree with a registry layer. The run skips the
  scenarios with a registry layer or registry steps, generated cases,
  concurrent rounds, `--malformed` and `--limits` send no registry request,
  and the `reg_gen` rules are not checked for it (`docs/conformance.md`,
  "The adapter protocol"; `contract/scenarios/README.md`, "Registry").

### Fixed

- With `VFS_ROOT_BACKINGS` set, a child named by a relative name that the
  director does not have, such as `cmd /c exit 7` started with no
  application name in a working directory under a root, was refused with
  `ERROR_FILE_NOT_FOUND`. The shim now finds every child's image as
  `CreateProcess` does, seeing what the VFS sees, and hands the host the
  full path: an application name as given; a command line's program named
  by a path as written, then with `.exe`; a searched name with `.exe`
  added as the system adds it; unquoted names with spaces tried from the
  shortest; and the search in the system's order from the
  parent's current directory (not the child's), relative `PATH` entries
  included. A file outside the roots starts as it would without the VFS;
  one the director has is staged; a director that cannot stage it, or does
  not answer, refuses the start; and a start that finds nothing fails with
  the system's error rather than being left to the system's own search,
  which sees files only the VFS holds (`docs/wire.md` 3.4.14).

## 1.1.0

The wire is unchanged: the wire version (4), the golden vectors and
`contract/artifacts.json` are as in 1.0.0, and `contract/env.json` gains one
injector input (`VFS_INJECT_NEW_CONSOLE`, below). The shim
sends a director that follows `docs/wire.md` the same requests, except where
an entry below says otherwise (a `CreateDirectoryW` is a GETATTR then a
MKDIR, and starting a managed child process is two requests). What the shim
does when a director answers outside the contract is written down
(`docs/wire.md` 3.7), and several of the fixes below are what a program sees
when one does.

### Fixed

- `aether-registry`'s overlay, and with it the reference director, checks
  the key-name length and depth limits on every registry write
  (`docs/wire.md` 4.1, 4.3). REG_DELETE_VALUE and REG_DELETE_KEY created
  keys at any depth and with any name length, and REG_RENAME_KEY did not
  check its path's names or the depth of the keys it moves; each is now
  `ST_BAD_REQUEST`. Scenario `registry-write-depth` checks it.
- The shim, files and directories:
  - `CreateDirectoryW` of a directory that exists fails
    `ERROR_ALREADY_EXISTS`, and an open-if of one reports `FILE_OPENED`,
    whichever of `ST_OK` and `ST_EXISTS` the director answers to MKDIR
    (`docs/wire.md` 3.4.9). The shim asks GETATTR first, so a directory
    create is two requests.
  - A directory the shim creates has no handle at the director, so closing
    it sends no CLOSE. A director that issues handle 0 for a file keeps that
    file open when a program creates a directory.
  - A READDIR that fails, or whose listing does not fit `payload_cap`,
    fails the enumeration with `ERROR_GEN_FAILURE`, and the next query asks
    again. Only `ST_NOT_FOUND` is an empty directory (`docs/wire.md`
    3.4.2).
  - A write that fails part way reports the bytes that landed with the
    failure status, `STATUS_DISK_FULL` for `ST_NO_SPACE`, and leaves the
    file pointer where the call found it, as NTFS does.
  - A file's times agree across listings, path queries and handle queries;
    the first time query on a handle asks GETATTR, and a write drops the
    time every handle on the file kept (`docs/wire.md` 3.2).
  - A stored name that does not fold to the component asked about is
    ignored, not remembered as the file's spelling. A size or position set
    from a buffer that is not aligned is read where it lies.
  - Starting a managed child process costs two requests, GETATTR and
    STAGE_EXEC. The check of the child's backing directory reads the disk and
    asks the director nothing.
- The shim, mapped files:
  - A demand-paged section keeps its director handle until its file handle,
    the section and its views are all gone, so a mapping outlives the
    `CloseHandle` of its file. `UnmapViewOfFile` of a view of a director file
    succeeds (the shim hooks `NtUnmapViewOfSectionEx`).
  - A page fill that fails or comes back short is asked again, up to three
    more times, and then raises `STATUS_IN_PAGE_ERROR`; it is never filled
    with zeros. An eager section whose read fails or comes back short fails
    `STATUS_UNSUCCESSFUL`; a `SEC_IMAGE` section's read is asked again, up to
    three more times, before it does. A demand-paged chunk is
    readable only once its fill is in place, and a region whose own
    reservation cannot be had takes private memory (`docs/wire.md` 3.4.4).
  - A mapping larger than the address space of a 32-bit process fails
    `STATUS_SECTION_TOO_BIG`; sizes are 64-bit there.
- The ring: a header whose `payload_cap` is within 32 bytes of `2^32` is
  refused by a 32-bit client too (`docs/wire.md` 2.4). Its stride wrapped in
  32-bit arithmetic, so such a ring was opened with slots too small for the
  cap it stated.
- The shim, reads:
  - A bulk READ reply is copied only from its own slot's bank, found from
    `VFS_ARENA_OFFSET` (which the shim now reads, so it must be accurate
    when set: `docs/wire.md` 5.3), and only as many bytes as were asked; a
    reply that names other memory, or more bytes than the request, is a
    failed read and not file data.
  - An arena smaller than `docs/wire.md` 2.6 allows (256 KiB times the slot
    count) is not used: reads are inline and answered in full.
  - Nothing under a path the process deleted or renamed is cached again,
    whether it was opened before or not.
- The shim, the registry:
  - A key create the director answers `ST_EXISTS` looks the key up afresh.
  - A registry write finds a value as a read does.
  - A key whose overlay does not fit one reply (`ST_REPLY_TOO_LARGE`, or the
    ring's overflow) fails every read of it with
    `STATUS_REGISTRY_IO_FAILED` (`ERROR_REGISTRY_IO_FAILED`), and is not
    answered from the real key (`docs/wire.md` 4.4).
- `docs/wire.md` 3.7 is the table of what the shim does with each reply a
  director should not give, per operation: a status, a truncated, padded or
  oversize payload, a bulk reply out of place, a reply that is late or
  never comes.

### Added

- `VFS_INJECT_NEW_CONSOLE=1` makes `aether-injector` start its target with a
  console of its own (`CREATE_NEW_CONSOLE`). A console program that sets its
  title or reads keys fails without one, and the injector's, under Wine with
  its output piped, is no console. Unset, the target shares the injector's
  console as before. `aether_inject::RunConfig` gains the field `new_console`;
  `docs/wire.md` 5.2 and 5.3 list the variable and `contract/env.json` names it
  in its `inject` table.

- `aether-conform`, a tool that checks any director against the contract.
  `aether-conform run --director "<adapter command>"` mounts each scenario's
  tree through the director's adapter, attaches to its ring as the shim
  would, plays the requests and compares the answers. `--malformed` sends
  requests that are not valid ones, `--limits` sends requests sized from the
  director's own ring, `--generate` plays generated trees and operation
  sequences against the reference and shrinks the first failure into a
  scenario file, and `--concurrent N` plays N clients at once over every slot
  and bank. It also checks what the shim caches on a director's word (the
  `immutable` flag and `reg_gen`) and what the mount's environment says of
  its tree. `aether-conform reference-adapter` serves the reference director
  behind the adapter protocol, over a ring file or a section, with or without
  an arena. `--timeout` bounds each ring request; the adapter's own answers
  (mount, unmount) have `--adapter-timeout`, default 60 seconds, so a short
  `--timeout` does not fail a slow mount. `docs/conformance.md` describes the
  adapter protocol and every rule that relaxes equality.
- `contract/scenarios/`: what every director must do, as data, shipped in
  `contract.zip`.
- `contract/protocol.json`: the protocol table (opcodes, fields, statuses,
  flags and field types) as data.
- `aether-rpc`: typed ring ends, the `Client` the shim calls the director
  with and the `Director` trait a director in Rust implements.
  `aether_rpc::ReadSlot` carries `inline_cap`, the most an inline READ reply
  may hold.
- `aether-refdirector`: the reference director (an in-memory tree and
  registry overlay that answers as `docs/wire.md` says) and a null director.
- `aether-filering`: a ring in a memory-mapped file on any OS
  (`FileRing::create`, `FileRing::open`), the Wine arrangement of
  `docs/wire.md` 2.10 for a native tool. `create` replaces an existing file
  rather than truncating it.
- Releases carry `aether-conform-windows-x64.zip` and
  `aether-conform-linux-x64.tar.gz` (unsigned), listed in `SHA256SUMS`.
- `aether-conform bench --director "<adapter command>"` times a director on
  the workloads of `contract/workloads/` (shipped in `contract.zip`: launch
  storm, random small reads, large listings, saves, sequential bulk reads)
  through the same adapter as `run`, and reports each opcode's latency over
  the ring's floor, measured on `aether-conform null-adapter`, a director
  that answers every request with the smallest valid reply and each READ
  with the bytes the director's reply gave, in the same form. `--clients`,
  `--quick`, `--out`, `--baseline` and `--fail-over` are described in
  `docs/conformance.md` and `docs/benchmarks.md`.
- `aether-shimbench`, which times eight kinds of Win32 call natively and under
  the shim, and counts the requests and ring bytes per call
  (`docs/benchmarks.md`). Criterion benches of the codecs, the case fold,
  path resolution, the read cache and the ring
  (`cargo bench -p <crate> --bench <name>`).
- `crates/aether-hooks/tests/harness/costs.txt`, the requests, ring bytes and
  allocations of each hooked call, checked on every push;
  `AETHER_COSTS_UPDATE=1` rewrites it.
- `aether-fuzz` and `fuzz/`: cargo-fuzz targets for the reply and request
  decoders, the shim's config, the ring's header and response slot, directory
  records and the `VFS_*` environment, replayed on stable Rust on every push
  and fuzzed weekly by `fuzz.yml`. `bench.yml` compares a base commit with
  the head on one runner, by hand.
- `aether_rpc::Tap`, `TapAction`, `serve_tapped` and `serve_one_tapped`: a
  hook on the serve loop that sees each request and may answer it or change
  its reply before it is sent.
- `aether_refdirector::harness`: `Recorder` (what crossed the ring), `Faults`
  (replies a director should not give), `Override` (replies it may vary),
  `Geometry` and `serve_threads_of`, for testing a client against the
  reference.
- `aether_env::session`: the parsing of the `VFS_*` variables (the ring's
  size and cap, its source, the roots and their backings, the switches, the
  timeouts) as pure functions of their text. The shim and `aether-conform`'s
  attach check call them.
- `aether_casefold::eq_folded` compares two names by their fold without
  building either.

- `aether-conform soak --director "<adapter command>" --for 2h` plays
  generated cases and concurrent rounds in batches, each from a fresh seed,
  and writes every distinct shrunk failure as a scenario file with its seed
  and the command that replays it. The shim's generated fault properties have
  the same, set by `AETHER_FAULTS_SOAK` and its companions. Both run nightly
  in `.github/workflows/soak.yml`, never on a push (`docs/conformance.md`,
  "Soak runs"; `docs/benchmarks.md`).
- A scenario's `one_of` may carry a `choice` label, so that several steps
  show one of the outcomes `docs/wire.md` allows together (`overlay-rename-both`).
- The scenario tree format: a root may name `lower`, read-only layers beneath
  its writable upper (`contract/scenarios/README.md`, "Layers"). The JSON is
  backward compatible (absent, no layers; written only when there are some).
  `aether_refdirector::tree::Root` has a new public field, `lower`, so Rust
  code that builds a `Root` with a struct literal adds it (or uses
  `..Root::default()`), and an adapter built on an older crate refuses a tree
  that has one (unknown field), rather than mount it without its layers.
- The reference director serves a root with lower layers as an overlay
  (`docs/wire.md` 3.4.9), and the scenarios `overlay-*` and the generated
  cases check a director that does (`docs/conformance.md`, "Layered roots").
  A director that serves no overlays says `"layers": false` in its mount
  answers, and the run skips the layered scenarios and generates no layered
  roots for it (`docs/conformance.md`, "The adapter protocol").

### Changed

- `aether-protocol`'s API is one typed table: `Opcode`, `Status`,
  `OpenFlags` and `RequestFlags` (`ALL`, `name()`, `code()`, `TryFrom`), and
  `Request` and `Reply`, which encode into any `Buf` and decode borrowing
  from a payload. The numeric constants (`OP_*`, `ST_*`, `OPEN_*`,
  `FLAG_READ_BULK`, `OPEN_RESP_IMMUTABLE`), the `OPCODES` and `STATUSES`
  tables, the per-message structs and the `encode_*`/`decode_*` functions for
  ring messages are gone; `shimcfg::encode_config` and `decode_config` stay.
  `aether_ipc::layout` re-exports `Opcode`, and
  `aether_ntlayout::open_create_flags` returns `OpenFlags`.
- The shim's `FuseClient` and `RegClient` methods return `Status` as their
  error, except `FuseClient::delete` (`CallError`, which separates a
  director's refusal from a call no director answered),
  `FuseClient::read_fragmented` (the `i32` of the bulk read) and
  `FuseClient::read_cached` (`Option<usize>`).
- `docs/wire.md` says where directors may differ and which answers each
  rule allows.
- `aether_ipc::ReadPlan` has two more public fields, `arena_len` and
  `arena_offset`, so that a bulk reply is checked against its own bank. Code
  that builds a `ReadPlan` sets them.
- `aether-refdirector` mounts a file of up to 512 MiB (a write still stops at
  64 MiB).
- The natives' sources change (the shim compiles in `aether-rpc`), so the
  next release signs new natives. The natives key leaves out the crates no
  native depends on, and releases check that exclusion with
  `bin/natives-key.tests.ps1`.
- `docs/wire.md` 3.4.7: RENAME of a directory that an overlay's upper and a
  lower both hold may be refused with `ST_IO_ERROR` or moved whole, never in
  part. 3.4.9: MKDIR of a directory only a lower holds is `ST_OK` or
  `ST_EXISTS`, and its listing is unchanged (no longer `ST_READ_ONLY`).
  `rename-x-same-root` accepts `ST_IO_ERROR` as well as `ST_BAD_REQUEST` for
  the root at an end, as `rename-root` does.
- `docs/wire.md` 3.4.9: the general rules stay allowed answers for a
  lower-only name (conformance accepts both); a copy-up keeps a file's
  identity, so a handle opened before it without `immutable` reads the copy
  (3.4.4); a read open of a lower-only file may answer `immutable`, such a
  handle keeps the lower's bytes while it is open, and once the file has been
  copied up or a write open of it succeeded no read open of it does (3.4.3).
  The reference opens lower-only files immutable, so the shim's read cache
  serves a writable root's game files.

## 1.0.0

The first release. The prerelease tag `v1.0.1-rc.1` is the same commit,
made to check that a release whose natives are unchanged reuses 1.0.0's
signed ones.

- **The shim**, `aether_shim.dll` (x64) and `aether_shim32.dll` (x86): NT
  file and registry detours that answer every operation under a managed root
  from a director over a shared-memory ring, follow the program into its
  child processes, and fail closed.
- **The injector**, `aether-injector.exe` (x64) and `aether-injector32.exe`
  (x86): starts the target suspended, loads the shim by remote-thread
  `LoadLibrary` (the only activation), and waits for the whole process tree.
- **The contract**: `docs/wire.md` (wire version 4), `contract/env.json` (the
  handshake environment), `contract/artifacts.json` (the natives' names) and
  the protocol's golden vectors, shipped in `contract.zip`.
- **Signed natives**: the four natives, signed and built with the C runtime
  linked in, in `natives.zip`, with `natives-key.txt` and `SHA256SUMS`; the
  test fixtures in `fixtures.zip`.
- The crates the natives are built from: `aether-hooks`, `aether-shim`,
  `aether-inject`, `aether-ipc`, `aether-protocol`, `aether-env`,
  `aether-casefold`, `aether-redirect`, `aether-ntlayout`, `aether-registry`,
  `aether-win` and `aether-pe`.
