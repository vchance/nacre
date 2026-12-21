# Preparing the laptop's drive for the first writes

Owner's decision of 2026-12-21 (`design-nvme.md` decision 4c): the first writes
on real hardware go to a Nacre partition made in Windows, in space freed by
shrinking C:. Nacre does not write the partition table, here or later.

**Do these in order. Stop at any step that does not look as written.**

## 0. Before anything

1. The read-only report stick (`laptop-measurements.md`, "The NVMe report
   stick") has run, and `NVMEREPORT-<rev>.TXT` shows the drive's serial
   number, block size and partition table. Keep that file.
2. A full backup of what matters on the laptop, to something that is not on
   it.
3. The BitLocker recovery key is saved somewhere other than the laptop
   (`manage-bde -protectors -get C:` as administrator shows it; so does the
   Microsoft account page). Suspending BitLocker is not needed.
4. The laptop is on mains power and will not be used for anything else while
   this runs.

## 1. Shrink C:

Disk Management (`diskmgmt.msc`), right-click C:, Shrink Volume, and shrink by
the size you want for Nacre (20480 MB, 20 GiB, is plenty to start). Windows may
offer less than you ask for when files sit at the end of the volume; take what
it offers (at least 10 GiB), or stop. Nothing else is changed. The space now
shows as **Unallocated**, after C: (a recovery partition may follow it; that is
fine).

## 2. Make the partition (administrator command prompt)

    diskpart
    list disk
    select disk <N>

Choose `<N>` as the disk that matches the report (the same size as the
report's namespace, and the internal drive; it is normally Disk 0). Then:

    list partition
    detail disk

`detail disk` must show the C: volume on it. If it does not, `exit` and stop.
The unallocated space is not listed as a partition. Then:

    create partition primary size=<the MB you freed>
    set id=48b6bc8e-8ee2-4916-8b74-dcfd944aabca
    gpt attributes=0x8000000000000000
    list partition
    detail partition
    exit

- `set id=` gives the partition Nacre's type, so Windows treats it as unknown
  and offers nothing for it.
- `gpt attributes=0x8000000000000000` is "no default drive letter".
- `detail partition` must show the Nacre type and **no** volume or letter. If
  Windows assigned a letter, run `remove` while the partition is selected. If
  Windows asks to format a disk at any point, answer **Cancel**.

Do not create a filesystem on it, and do not touch the other partitions.

## 3. Read it back with the report stick

Boot the NVMe report stick again. The report now lists the new partition
(type `48b6bc8e-...`, first and last block). Those two numbers, with the
drive's serial number and block size, are what the write stick is built
for. Send the new file; the write stick is built only from it.

## 4. What Nacre will and will not do with it

- The write stick's driver is compiled for that serial number, block size,
  first block and count, and refuses any command outside it in every build
  (`design-nvme.md` section 5.2). The window cannot cover LBA 0 to 33.
- The partition holds old encrypted data from C:, so `files` refuses to
  format it (correct). Nacre zeroes the window once, under a separate
  one-time build flag, inside the gate (decision 5), and only if the window
  is exactly the partition read in step 3.
- Windows updates and firmware updates do not touch a partition of an
  unknown type (typical; unverified here).
- To undo: delete the partition in Disk Management (it shows as "Healthy,
  Unknown Partition"), then Extend Volume on C:.
