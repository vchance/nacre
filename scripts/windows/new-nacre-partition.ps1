<#
.SYNOPSIS
  Makes (or removes) the Nacre partition on the laptop's internal NVMe drive,
  in space freed by shrinking C:. docs/laptop-write-setup.md has the context.

.DESCRIPTION
  Run in an administrator PowerShell on the laptop (Windows PowerShell 5.1).
  With no switch it is a DRY RUN: it reads and prints what it would do, and
  changes nothing.

    -SizeGiB n         size of the Nacre partition (default 20)
    -Apply             do it: shrink C:, create the partition. Needs
    -ConfirmSerial s   the drive's serial number as the dry run prints it,
                       typed by you, so the wrong disk cannot be named by
                       accident.
    -Remove            delete the Nacre partition (only a partition of the
                       Nacre type, on that disk), then extend C: over the
                       space. Needs -ConfirmSerial too.

  It never touches any disk but the one internal NVMe drive that holds C:,
  never writes to a partition other than C: (a resize), and creates exactly
  one partition, of Nacre's type, with no drive letter and no file system.
  It stops at the first thing that is not as expected.
#>
[CmdletBinding(PositionalBinding=$false)]
param(
    [int]$SizeGiB = 20,
    [switch]$Apply,
    [switch]$Remove,
    [string]$ConfirmSerial = ''
)
$ErrorActionPreference = 'Stop'
$NacreType = '{48b6bc8e-8ee2-4916-8b74-dcfd944aabca}'
$GiB = [int64]1073741824
$MiB = [int64]1048576

# Output is flushed before exit: over SSH the last lines can otherwise be lost.
function Done($code) { [Console]::Out.Flush(); Start-Sleep -Milliseconds 500; exit $code }
function Stop-Here($why) { Write-Output "STOP: $why"; Done 1 }
function Say($text) { Write-Output $text }

# --- 1. where it is running --------------------------------------------------
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) { Stop-Here 'run this in an administrator PowerShell' }
if ($Apply -and $Remove) { Stop-Here '-Apply and -Remove are different actions; give one' }
if ($SizeGiB -lt 4 -or $SizeGiB -gt 400) { Stop-Here '-SizeGiB must be from 4 to 400' }

# --- 2. which disk: exactly one, the internal NVMe drive that holds C: ----------
$c = Get-Partition -DriveLetter C -ErrorAction SilentlyContinue
if (-not $c) { Stop-Here 'there is no C: partition' }
$disk = Get-Disk -Number $c.DiskNumber
$phys = Get-PhysicalDisk | Where-Object { $_.DeviceId -eq "$($disk.Number)" }
if (-not $phys) { Stop-Here "no physical disk for disk number $($disk.Number)" }
$nvme = @(Get-Disk | Where-Object { $_.BusType -eq 'NVMe' })
if ($nvme.Count -ne 1 -or $nvme[0].Number -ne $disk.Number) { Stop-Here "expected exactly one NVMe disk and it to hold C:; found $($nvme.Count)" }
if ($disk.PartitionStyle -ne 'GPT') { Stop-Here "disk $($disk.Number) is $($disk.PartitionStyle), not GPT" }
if ($disk.IsReadOnly -or $disk.IsOffline) { Stop-Here "disk $($disk.Number) is read-only or offline" }
$ls = [int64]$disk.LogicalSectorSize
if (@($phys).Count -ne 1) { Stop-Here "expected one physical disk for disk $($disk.Number)" }
$serial = ([string]$phys.SerialNumber).Trim()
if (-not $serial) { Stop-Here 'the drive reports no serial number, so it cannot be confirmed' }
if (([string]$disk.SerialNumber).Trim() -ne $serial) { Stop-Here 'Get-Disk and Get-PhysicalDisk disagree on the serial number; not sure which disk this is' }
Say "disk $($disk.Number): $($phys.FriendlyName), Windows' serial '$serial' (for NVMe this is the namespace identifier, not the controller serial the report stick prints), $([math]::Round($disk.Size / $GiB, 1)) GiB, $ls-byte blocks, $($disk.PartitionStyle)"

# --- 3. what is on it --------------------------------------------------------
$parts = @(Get-Partition -DiskNumber $disk.Number | Sort-Object Offset)
Say 'partitions now:'
foreach ($p in $parts) {
    Say ("  {0}  {1,-9} {2,8:N2} GiB  offset {3,14}  type {4}  letter '{5}'" -f $p.PartitionNumber, $p.Type, ($p.Size / $GiB), $p.Offset, $p.GptType, $p.DriveLetter)
}
$existing = @($parts | Where-Object { [guid]$_.GptType -eq [guid]$NacreType })
$bl = Get-BitLockerVolume -MountPoint 'C:'
Say "BitLocker on C:: $($bl.VolumeStatus), protection $($bl.ProtectionStatus), $($bl.EncryptionMethod)"
if ($bl.VolumeStatus -ne 'FullyEncrypted' -and $bl.VolumeStatus -ne 'FullyDecrypted') { Stop-Here "BitLocker on C: is $($bl.VolumeStatus); wait until it is not converting" }

if ($Remove) {
    # --- removal: only a Nacre-type partition, then C: grows back ---------------
    if ($existing.Count -ne 1) { Stop-Here "expected exactly one partition of the Nacre type, found $($existing.Count)" }
    $n = $existing[0]
    if ($n.DriveLetter) { Stop-Here 'the Nacre partition has a drive letter; something else has been using it' }
    $before = $parts | Where-Object { $_.Offset -lt $n.Offset } | Select-Object -Last 1
    if ($before.PartitionNumber -ne $c.PartitionNumber) { Stop-Here 'the partition before the Nacre one is not C:, so C: cannot simply be extended over it' }
    Say "would delete partition $($n.PartitionNumber) (type Nacre, $([math]::Round($n.Size / $GiB, 2)) GiB) and extend C: over it"
    if (-not $ConfirmSerial) { Say 'DRY RUN (give -Remove -ConfirmSerial <serial> to do it). Nothing was changed.'; Done 0 }
    if ($ConfirmSerial -cne $serial) { Stop-Here "-ConfirmSerial must equal the serial printed above ('$serial')" }
    try {
        $n = Get-Partition -DiskNumber $disk.Number -PartitionNumber $n.PartitionNumber
        if ([guid]$n.GptType -ne [guid]$NacreType) { Stop-Here 'that partition is no longer of the Nacre type; nothing deleted' }
        $n | Remove-Partition -Confirm:$false
        Say 'removed the Nacre partition'
        $max = (Get-PartitionSupportedSize -DriveLetter C).SizeMax
        Resize-Partition -DriveLetter C -Size $max
        Say 'C: extended over the space'
    } catch {
        Say "FAILED: $($_.Exception.Message)"
        Say 'Look at the partitions in Disk Management (diskmgmt.msc) before running anything else.'
        Done 3
    }
    Done 0
}

# --- 4. checks before making one ---------------------------------------------
if ($existing.Count -ne 0) { Stop-Here "a partition of the Nacre type already exists (number $($existing[0].PartitionNumber)); nothing to do (use -Remove to delete it)" }
$want = [int64]$SizeGiB * $GiB
$limits = Get-PartitionSupportedSize -DriveLetter C
$newC = $c.Size - $want
$margin = 2 * $GiB
if ($newC -lt ($limits.SizeMin + $margin)) {
    Stop-Here ("Windows can shrink C: to {0:N1} GiB at least; shrinking by {1} GiB would leave {2:N1} GiB, under a {3} GiB margin" -f ($limits.SizeMin / $GiB), $SizeGiB, ($newC / $GiB), ($margin / $GiB))
}
if (($newC % $MiB) -ne 0) { $newC = $newC - ($newC % $MiB) }
Say ("C: is {0:N1} GiB; it would become {1:N1} GiB, freeing {2:N1} GiB; the new partition would be {3} GiB" -f ($c.Size / $GiB), ($newC / $GiB), (($c.Size - $newC) / $GiB), $SizeGiB)
$after = $parts | Where-Object { $_.Offset -gt $c.Offset } | Select-Object -First 1
if ($after) { Say "next partition after C: is number $($after.PartitionNumber) ($($after.Type)); the new one would sit between them" }

if (-not $Apply) { Say 'DRY RUN. Nothing was changed. To do it: -Apply -ConfirmSerial ''<the serial above>'''; Done 0 }
if (-not $ConfirmSerial -or $ConfirmSerial -cne $serial) { Stop-Here "-ConfirmSerial must equal the serial printed above ('$serial')" }

# --- 5. do it ----------------------------------------------------------------
# If an earlier run shrank C: and then failed, the space is already free: do not
# shrink again.
$gapStart = $c.Offset + $c.Size
$gapEnd = if ($after) { $after.Offset } else { $disk.Size }
$gap = $gapEnd - $gapStart
try {
    if ($gap -ge $want) {
        Say ("{0:N1} GiB is already free after C:; not shrinking" -f ($gap / $GiB))
        $c2 = $c
    } else {
        Say 'shrinking C: ...'
        Resize-Partition -DriveLetter C -Size $newC
        $c2 = Get-Partition -DriveLetter C
        Say ("C: is now {0:N1} GiB" -f ($c2.Size / $GiB))
    }
    $at = $c2.Offset + $c2.Size
    Say 'creating the Nacre partition ...'
    $new = New-Partition -DiskNumber $disk.Number -Size $want -Offset $at -GptType $NacreType
} catch {
    Say "FAILED: $($_.Exception.Message)"
    Say 'C: may have been shrunk and no partition made. Nothing is damaged and Windows still boots. Look in Disk Management (diskmgmt.msc); running this again will not shrink C: a second time.'
    Done 3
}
try { Set-Partition -DiskNumber $disk.Number -PartitionNumber $new.PartitionNumber -NoDefaultDriveLetter $true } catch { Say "note: $($_.Exception.Message)" }
$new = Get-Partition -DiskNumber $disk.Number -PartitionNumber $new.PartitionNumber

# --- 6. read it back and check ------------------------------------------------
$parts = @(Get-Partition -DiskNumber $disk.Number | Sort-Object Offset)
$bad = @()
if ([guid]$new.GptType -ne [guid]$NacreType) { $bad += "type is $($new.GptType)" }
if ($new.DriveLetter) { $bad += "it has the drive letter $($new.DriveLetter)" }
if ($new.Size -ne $want) { $bad += "size is $($new.Size), not $want" }
if ($new.Offset -ne $at) { $bad += 'it does not start right after C:' }
if (($new.Offset % $ls) -ne 0 -or ($new.Size % $ls) -ne 0) { $bad += 'it is not aligned to the block size' }
$over = @($parts | Where-Object { $_.PartitionNumber -ne $new.PartitionNumber -and $_.Offset -lt ($new.Offset + $new.Size) -and ($_.Offset + $_.Size) -gt $new.Offset })
if ($over.Count) { $bad += 'it overlaps another partition' }
$first = [int64]($new.Offset / $ls)
$last = [int64](($new.Offset + $new.Size) / $ls) - 1
if ($bad.Count) { Say ('PROBLEM: ' + ($bad -join '; ') + '. Do not use this partition; look in Disk Management.'); Done 2 }
Say ''
Say 'THE NACRE PARTITION'
Say "  disk serial:   '$serial'"
Say "  block size:    $ls"
Say "  partition no.: $($new.PartitionNumber) (Windows' number; it can change; the blocks are what count)"
Say "  partition id:  $($new.Guid)"
Say "  type:          $($new.GptType)"
Say "  first block:   $first"
Say "  last block:    $last"
Say "  block count:   $($last - $first + 1)"
Say 'ok. Boot the NVMe report stick to see the same numbers from the drive.'
