# Bringing the driver up on Windows 11

**Status: this document has never been executed.**  No Windows kernel has loaded `f2fs.sys`.  What follows
is a sequence assembled from what is *measured* about this driver and *documented* about Windows, marked at
each step with which of the two it is.  Treat it as a checklist to work through, not as a report of a run.

The ReactOS evidence is in `docs/vm-evidence.md`; this file exists because "does it work on Windows" is a
different question from "does it work on ReactOS", and the answer starts with getting it to load at all.

## 0. What must be true before starting

| requirement | state |
|---|---|
| An x86-64 image exists | **measured**: `./scripts/build-driver.sh x86_64` -> `DRIVER IMAGE OK`, PE32+, `machine=0x8664`, 17 `ntoskrnl` imports |
| Those imports exist on Windows | **checked by name, not by linking**: all 17 are exported by Windows `ntoskrnl.exe` (`DbgPrint`, the pool pair, `IoBuildSynchronousFsdRequest`, `IoCallDriver`, `IoCompleteRequest`, `IoCreateDevice`, `IoFreeIrp`, `IoGetFileObjectGenericMapping`, `IoRegisterFileSystem`, `IoRegisterShutdownNotification`, `KeInitializeEvent`, `KeSetEvent`, `KeWaitForSingleObject`, `SeAccessCheck`, `SeCaptureSubjectContext`, `SeReleaseSubjectContext`) |
| An INF exists | **in the tree** (`crates/f2fs-nt/f2fs.inf`), with the `FileSystem` class GUID, a `Group` and `[DefaultInstall.NTamd64]` / `.NTx86` sections.  Never processed by SetupAPI |
| A signed image | **not done**: no certificate, no catalog |
| An F2FS volume to claim | **host-side only**: `truncate` + `mkfs.f2fs -l VMVOL` + `sload.f2fs`, placed at LBA 2048 of an MBR disk |

## 1. Prepare the machine

x64 Windows 11 will not load an unsigned driver.  Three settings, all requiring a reboot and all reversible:

```powershell
# 1. Test signing.  Fails if Secure Boot is on -- turn that off in firmware first.
bcdedit /set testsigning on
# 2. Memory integrity (HVCI) refuses drivers it cannot attest; turn it off in
#    Windows Security > Device security > Core isolation.
# 3. Then reboot and confirm the desktop shows the test-mode watermark.
```

Unsigned-or-test-signed is the only choice here: the alternative is an attestation or WHQL signature from
Microsoft, which is a later conversation and not needed to answer "does it mount".

## 2. Sign it with a throwaway certificate

Elevated PowerShell.  The certificate must end up in **Trusted Root Certification Authorities** and
**Trusted Publishers**, or the loader rejects the image even in test mode.

```powershell
$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=f2fsnt test" `
          -CertStoreLocation Cert:\CurrentUser\My -KeyUsage DigitalSignature `
          -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3")
Export-Certificate -Cert $cert -FilePath C:\f2fs\test.cer
Import-Certificate -FilePath C:\f2fs\test.cer -CertStoreLocation Cert:\LocalMachine\Root
Import-Certificate -FilePath C:\f2fs\test.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher

signtool sign /fd sha256 /a /ac C:\f2fs\test.cer /s My C:\f2fs\f2fs.sys
signtool verify /pa /v C:\f2fs\f2fs.sys
```

If `verify` says the chain is untrusted, the root import did not take; if it says "no signatures found",
`signtool` signed the wrong file.

## 3. Install the service -- `sc create` first

The INF is the right long-term route, but the first bring-up should have as few moving parts as possible,
and a filesystem driver does not need the INF to be registered: it needs a service key and a device object.

```powershell
copy f2fs.sys C:\Windows\System32\drivers\f2fs.sys
sc create f2fs type= filesystem start= boot binPath= C:\Windows\System32\drivers\f2fs.sys
sc qc f2fs
```

`start= boot` matches the INF's `StartType = 0`, and the reason is worth restating because it is the one
place this driver departs from how NTFS is installed: a **demand-start** FSD is loaded by `fs_rec.sys`, which
recognises a volume by its boot sector and calls `ZwLoadDriver`.  F2FS has no signature that recogniser knows
(it puts its magic at byte 1024, not in the boot sector), so a demand-start F2FS driver would never be
started by anything.  Boot-start means it is loaded before volumes are offered, and it recognises its own.

`sc start f2fs` can be tried without rebooting; a boot-start driver that has already failed to load will not
start on demand, so a reboot is the honest test.

### The INF route, once the manual one works

```powershell
pnputil /add-driver C:\f2fs\f2fs.inf /install
```

This requires `f2fs.cat` to exist and be signed -- `inf2cat /os:10_X64 /driver:C:\f2fs` then `signtool sign`
on the `.cat` -- and the INF's `[DefaultInstall.NTamd64]` section is what SetupAPI resolves on x64.  Without
the catalog, `pnputil` refuses with a signature error and the `sc create` route above is the way round it.

## 4. Give it a volume

The driver claims a volume by **probing**, not by boot-sector signature: `verify_volume` reads the block at
1024 and looks for the F2FS magic.  So any disk with a partition whose first block holds a valid superblock
will do, and an MBR disk built on the host is fine:

```sh
truncate -s 256M disk.img
sfdisk disk.img <<< 'label: dos
,,'
truncate -s 261120K vol.img
mkfs.f2fs -l VMVOL vol.img
dd if=vol.img of=disk.img bs=512 seek=2048 conv=notrunc
# and prove the partition really holds the volume, before blaming the driver:
dd if=disk.img of=back.img bs=512 skip=2048 count=522240
cmp vol.img back.img
```

That sequence is verified on the host, not on Windows: `sfdisk` reports `start= 2048, size= 522240` (255 MiB),
`mkfs.f2fs` succeeds, and the last two lines compare clean.  A first version of this file wrote `,2048,` for
the partition line, which `sfdisk` reads as *size* 2048 sectors -- a 1 MiB partition with the volume written
over the rest of the disk.  The driver would then correctly refuse to mount something the reader would have
blamed it for.

Attach it in Windows as a second disk (physical, VHD or a USB stick), then `dir D:`.

## 5. What each failure means

This is the part worth having written down before starting, because the symptoms are similar and the causes
are not.

| symptom | most likely cause |
|---|---|
| No drive letter, no bugcheck, `dir D:` says "The device is not ready" | The driver loaded but did not claim the volume: either `verify_volume` rejected the superblock (check the partition really starts at LBA 2048 and the image is not a `.img` of the whole disk inside a partition) or it never received `IRP_MN_MOUNT_VOLUME`.  The ReactOS trace has a line per mount attempt; Windows has no equivalent and needs a debugger |
| `sc start` -> error 577 / `0xC0000428` | Signature.  The chain is not trusted, or HVCI is still on |
| Bugcheck `0x7B` (`INACCESSIBLE_BOOT_DEVICE`) | A boot-start FSD failed early.  **This is the risk of `start= boot`** -- see the recovery note below |
| `dir D:` -> "The disk structure is corrupted and unreadable" | The driver claimed the volume and then failed a read: that is a real driver bug and the ReactOS paths are the reference |
| Everything works, writes fail with "Incorrect function" | The ReactOS history, exactly: `STATUS_NOT_IMPLEMENTED` from a path that refused.  `docs/vm-evidence.md` has the four causes found there |

**Recovery, before it is needed:** a boot-start driver that bugchecks the machine can make Windows unbootable
in a loop.  From WinRE, `regedit` -> load the offline `SYSTEM` hive -> `ControlSet001\Services\f2fs` ->
`Start = 4` (disabled) -> unload -> reboot.  Do that rather than fighting the boot menu.

## 6. What is *not* expected to work, so it is not mistaken for a bug

* **Writes**: they work on ReactOS and are write-through -- one checkpoint per request.  That is slower than
  any benchmark can paper over, which is why `docs/roadmap.md` makes write-back a prerequisite for numbers.
* **Renaming**: served since `26c0908`, never run on any kernel.
* **Security**: `IRP_MJ_QUERY/SET_SECURITY` now ask `SeAccessCheck` and have never executed.  `SET_SECURITY`
  is expected to be refused for ordinary user-mode callers, by design -- the DACL the driver reports comes
  from POSIX mode bits, and `FILE_PERSISTENT_ACLS` is deliberately not advertised.
* **Directories over 64 KiB** and **reads over 64 KiB** are unmeasured everywhere.
* **Roll-forward recovery** after an unclean shutdown is not implemented; the volume is checkpointed clean on
  shutdown, and a dirty one is repaired by refusing writes rather than recovering.

## 7. The first thing that will probably break

Windows's I/O manager is stricter than ReactOS's about the volume parameter block and the `\FileSystem\`
registration.  If the driver loads and never sees a mount, that is where to look, and the ReactOS source is
the reference for what a successful `IRP_MN_MOUNT_VOLUME` looks like from the driver's side
(`reactos ntoskrnl/io/iomgr/volume.c`).  Everything in this tree about mounting is measured against
ReactOS 0.4.16 and nothing against Windows.
