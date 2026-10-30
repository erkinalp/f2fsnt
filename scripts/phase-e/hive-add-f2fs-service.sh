#!/bin/bash
# Adds the F2FS service key to a *built* hive, for measurements only.
#
# The release path is `boot/bootdata/hivesys.inf` in the LiberNT source, which puts the entry into the hive when
# the image is built (`ninja livecd_hives`).  This script exists for the case that full build cannot run -- it
# writes the same five values into an existing hive with hivexsh, so a medium can be tested without rebuilding
# the tree.  The values are the ones hivesys.inf produces: the shape `ntfs.sys` uses.
#
# Usage: hive-add-f2fs-service.sh <path-to-system-hive>
set -euo pipefail
hive=${1:?usage: hive-add-f2fs-service.sh <system hive>}
if ! command -v hivexsh >/dev/null; then
    echo "hivexsh is not installed (apt install libhivex-bin)" >&2
    exit 1
fi
cp -- "$hive" "$hive.before-f2fs"
hivexsh -w "$hive" <<'COMMANDS'
cd \ControlSet001\Services
add f2fs
cd \ControlSet001\Services\f2fs
setval 5
ErrorControl
dword:00000001
Group
string:Boot File System
ImagePath
string:system32\drivers\f2fs.sys
Start
dword:00000001
Type
dword:00000002
commit
quit
COMMANDS
printf 'cd \\ControlSet001\\Services\\f2fs\nlsval\n' | hivexsh "$hive"
