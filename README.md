# f2fsnt

An F2FS filesystem for Windows NT and ReactOS, written from scratch in
idiomatic Rust against the Linux reference implementation.

See `docs/nt-integration.md` for the driver, partition/volume and
ReactOS-`\WINDOWS` design, and `docs/verification.md` for what is verified and
what is not.  Licensing and attribution: see `NOTICE`.

## Crates

| Crate | Role |
| --- | --- |
| `f2fs-core` | the port itself: format, checksums, NAT/SIT/SSA, nodes, inodes, directories, file data. `no_std` + `alloc`, zero dependencies, `forbid(unsafe_code)`. |
| `f2fs-host` | host block devices: image files and raw volumes. |
| `f2fs-cli` | `f2fsnt` inspection tooling. |

## Verify it yourself

```sh
oracle/build-image.sh   # mkfs.f2fs + sload.f2fs + fsck.f2fs + dump.f2fs
cargo test --workspace
```

The oracle test compares every superblock and checkpoint field against
dump.f2fs, and compares every path, type, size, symlink target and byte of a
27 MB fixture tree against an image built by the official f2fs-tools.
