# Upstream code

## smolvm

- Source: https://github.com/smol-machines/smolvm, version 1.40.12
- Commit: `a9b2588380d7828fa2673cd334a9b09eb381aa16` (2026-12-30)
- License: Apache-2.0, `LICENSE` is its file. Every crate taken declares it in
  `Cargo.toml`. No file has a license header of its own, and none names another
  owner. There is no upstream `NOTICE`.

| Here | There | State |
|---|---|---|
| `crates/cuda-host` | `crates/smolvm-cuda` | changed, see below. Package name kept |
| `crates/cuda-shim` | `crates/smolvm-cuda-shim` | verbatim but for the path in `Cargo.toml` |
| `crates/cudart-shim` | `crates/smolvm-cudart-shim` | verbatim but for the path in `Cargo.toml` |
| `crates/nvml-shim` | `crates/smolvm-nvml-shim` | verbatim |

Not taken: every other crate, among them `smolvm-cuda-codegen`, which writes the
`src/generated/*` files; `src/cuda_daemon.rs`, which is tied to their VM; all
examples of `smolvm-cuda` but `shim_server.rs`.

### Changed in `crates/cuda-host`

`proto.rs`, `client.rs`, `ring.rs`, `shm.rs` and `generated/` are untouched.

- `Cargo.toml`: `serde` and `serde_json` for the snapshot catalog.
- `src/host.rs`:
  - `Session` is public and holds the deferred error, the request count and the
    last reply; `Session::execute` is the body of the old connection loop, which
    `serve` still uses;
  - `dispatch` gives out stable names for modules, functions, streams and events
    when the session is to be saved. smolvm's own mode is unchanged;
  - `Backend` has `arena`, `arena_fd`, `arena_read`, `arena_write`;
  - `CpuBackend` keeps device memory in a flat arena, checks every address, and
    emulates VMM, module variables and library objects. Three of its tests were
    adapted to that.
- `src/host/gpu.rs`: with an open arena, memory calls go to it and addresses are
  checked. Without one nothing changes.
- New: `src/host/arena.rs` (the allocator), `src/host/session.rs` (save and
  restore), `src/host/gpu/arena.rs` (the arena in managed memory).
