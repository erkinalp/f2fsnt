# [COMCTL32] LISTVIEW_GetItemMetrics divides by a zero text metric (explorer crash-loops with c0000094)

Prepared 2026-11-16 by the f2fsnt/LiberNT work.  ReactOS tracks bugs in JIRA
(<https://jira.reactos.org>), not in GitHub issues, so this note is the report text to paste there.
The local fix is commit `e4faf1e95b` in `~/libernt-src`
(`dll/win32/comctl32/listview.c`).

## Symptom

On an installed ReactOS-based system, `explorer.exe` crash-looped with
`STATUS_INTEGER_DIVIDE_BY_ZERO` (`c0000094`) every 60-100 s while building the taskbar.  The desktop was
usable only between restarts (8-9 faults per boot, each restart at a new ASLR base).

The exception log names the instruction:

```
ExceptionCode: c0000094
CS:EIP 1b:6e4dba0d
Address:
<comctl32.dll:4ba0d> (...\winsxs\x86_microsoft.windows.common-controls_6595b64144ccf1df_6.0.2600.2982_none_deadbeef\comctl32.dll@6E490000)
Frames:
<comctl32.dll:5a95f>
<comctl32.dll:5edb1>
<comctl32.dll:61d03>
<user32.dll:77c1a> ...
<shell32.dll:87a4e> ...
```

Resolving those offsets against `symbols/comctl32.dll` (ImageBase `0x6ff00000`, `.text` at
`0x6ff01000`):

```
0x4ba0d -> LISTVIEW_GetItemMetrics    dll/win32/comctl32/listview.c:2669
0x5a95f -> LISTVIEW_DrawItemPart      listview.c:4923
0x5edb1 -> LISTVIEW_RefreshList       listview.c:5506
0x61d03 -> LISTVIEW_WMPaint           listview.c:11250
```

so the fault is in the listview paint path, and `0x4ba0d` is exactly this instruction:

```c
labelSize.cy /= infoPtr->ntmHeight;
```

## Cause

`LISTVIEW_SaveTextMetrics()` sets `infoPtr->ntmHeight` only when the metrics query succeeds:

```c
if (GetTextMetricsW(hdc, &tm))
{
    infoPtr->ntmHeight = tm.tmHeight;
    ...
}
```

When `GetTextMetricsW` fails (NULL DC, unusable font), `ntmHeight` stays 0 and
`LISTVIEW_GetItemMetrics` divides by it in the label round-up.  The guard
(`!oversizedBox && labelSize.cy > infoPtr->ntmHeight`) is true for any positive `labelSize.cy` when the
metric is 0, so the division always executes.

## Suggested fix

Skip the round-up when the metric is unknown.  It only rounds a multi-line label up to a whole number of
text lines, so skipping it is safe:

```c
if (!oversizedBox && infoPtr->ntmHeight > 0 && labelSize.cy > infoPtr->ntmHeight)
{
    labelSize.cy = min(Box.bottom - Label.top, labelSize.cy);
    labelSize.cy /= infoPtr->ntmHeight;
    labelSize.cy = max(labelSize.cy, 1);
    labelSize.cy *= infoPtr->ntmHeight;
}
```

Optionally, give `LISTVIEW_SaveTextMetrics` a fallback when the query fails, so
`nItemHeight = ntmHeight` does not become 0 either.

## Verification

With that one-line guard in a rebuilt `comctl32_v6` (the winsxs 6.0 copy), an installed system that
previously logged 8-9 `c0000094` exceptions per boot logged **zero** in the same ~20-minute window, and the
taskbar stayed up instead of being torn down by a restart every minute or so.  The rebuilt DLL is
byte-size identical (1,651,336 B) and was swapped into the installed volume's winsxs directory for the
measurement.
