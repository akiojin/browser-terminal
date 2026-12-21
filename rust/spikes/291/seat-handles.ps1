# Capture handle numbers, types and process IDs. Do not request object names,
# keep duplicate handles alive, suspend the holder or read its memory.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class SeatSnapshot {
    [DllImport("kernel32.dll")] static extern int PssCaptureSnapshot(IntPtr p, uint flags, uint context, out IntPtr snapshot);
    [DllImport("kernel32.dll")] static extern int PssWalkMarkerCreate(IntPtr allocator, out IntPtr marker);
    [DllImport("kernel32.dll")] static extern int PssWalkSnapshot(IntPtr snapshot, int kind, IntPtr marker, IntPtr entry, uint size);
    [DllImport("kernel32.dll")] static extern int PssWalkMarkerFree(IntPtr marker);
    [DllImport("kernel32.dll")] static extern int PssFreeSnapshot(IntPtr process, IntPtr snapshot);
    static void Check(int code) { if (code != 0) throw new Win32Exception(code); }
    public sealed class Entry {
        public long Number;
        public string Kind;
        public int Target;
        public int Flags;
        public int? TypeBytes;
        public string Failure;
    }
    // Never dereference a pointer without type information. A missing
    // validity bit also means the length is not a trustworthy measurement.
    public static Entry Describe(IntPtr buf) {
        int flags = Marshal.ReadInt32(buf, 8);
        var e = new Entry {
            Number = Marshal.ReadIntPtr(buf).ToInt64(), Flags = flags, Kind = "Unknown"
        };
        if ((flags & 1) == 0) {
            e.Failure = "no-type-flag";
            return e;
        }
        int len = (ushort)Marshal.ReadInt16(buf, 56);
        e.TypeBytes = len;
        var name = Marshal.ReadIntPtr(buf, 64);
        if (name == IntPtr.Zero) e.Failure = "null-type-pointer";
        else if (len == 0) e.Failure = "zero-length";
        else if (len > 256) e.Failure = "over-limit";
        else if (len % 2 != 0) e.Failure = "odd-length";
        else {
            string type = Marshal.PtrToStringUni(name, len / 2).TrimEnd('\0');
            if (String.IsNullOrEmpty(type) || type == "Unknown") e.Failure = "unidentified-type";
            else e.Kind = type;
        }
        if ((flags & 8) != 0 && Marshal.ReadInt32(buf, 12) == 1)
            e.Target = Marshal.ReadInt32(buf, 116); // Process.ProcessId
        return e;
    }
    public static Entry[] Read(IntPtr process) {
        var values = new List<Entry>();
        IntPtr snap, marker;
        Check(PssCaptureSnapshot(process, 4 | 16 | 32, 0, out snap));
        try {
            Check(PssWalkMarkerCreate(IntPtr.Zero, out marker));
            try {
                // PSS_HANDLE_ENTRY starts with HANDLE and is 136 bytes on x64.
                if (IntPtr.Size != 8) throw new PlatformNotSupportedException();
                IntPtr buf = Marshal.AllocHGlobal(136);
                try {
                    while (true) {
                        int code = PssWalkSnapshot(snap, 2, marker, buf, 136);
                        if (code == 259) break; // ERROR_NO_MORE_ITEMS
                        Check(code);
                        // x64 PSS_HANDLE_ENTRY. Copy the type while the walk marker lives.
                        values.Add(Describe(buf));
                    }
                } finally { Marshal.FreeHGlobal(buf); }
            } finally { Check(PssWalkMarkerFree(marker)); }
        } finally { Check(PssFreeSnapshot(new IntPtr(-1), snap)); }
        return values.ToArray();
    }
}
'@

# Group only status metadata. Do not serialize raw pointers or object names.
function Get-UnknownGroups($Entries) {
    $Entries | Where-Object Kind -eq 'Unknown' | Group-Object Flags,TypeBytes,Failure | ForEach-Object {
        $entry = $_.Group[0]
        [ordered]@{flags=$entry.Flags; typeBytes=$entry.TypeBytes; reason=$entry.Failure
            numbers=@($_.Group | ForEach-Object Number)}
    }
}

# A slot number is evidence only in this holder and only for the recorded
# lifetime. A matching number and type cannot prove object identity.
function Get-SeatHandleReview($Owner, $Phase, $Entries) {
    $roles = [ordered]@{input='File'; output='File'; shell='Process'; job='Job'}
    $seen = @{}
    $result = [ordered]@{}
    foreach ($role in $roles.Keys) {
        $number = [long]$Owner.roles.$role
        if ($number -le 0 -or $seen.ContainsKey($number)) { throw 'Invalid seat handle' }
        $seen[$number] = $true
        $matchesForRole = @($Entries | Where-Object Number -eq $number)
        if ($matchesForRole.Count -gt 1) { throw 'Duplicate snapshot entry' }
        $state = 'missing'
        if ($matchesForRole.Count) {
            $entry = $matchesForRole[0]
            $state = if (!$entry.Kind -or $entry.Kind -eq 'Unknown') { 'unknown' }
                elseif ($entry.Kind -cne $roles[$role]) { 'different-type' }
                elseif ($role -eq 'shell' -and !$entry.Target) { 'unknown' }
                elseif ($role -eq 'shell' -and $entry.Target -ne $Owner.shell.pid) { 'different-process' }
                else { 'same-number-and-type' }
        }
        if ($Phase -ne 'after' -and $state -ne 'same-number-and-type') {
            throw 'Unverified seat handle'
        }
        $result[$role] = $state
    }
    return $result
}
