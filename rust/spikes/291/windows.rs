//! The pipe carries fixed observations only, never commands or PTY input.
use super::*;
use std::{
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, LocalFree, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, TokenLogonSid, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::{
        Pipes::*,
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{GetCurrentProcess, GetProcessHandleCount, OpenProcessToken},
    },
};
pub type Link = fs::File;
fn pipe(run: Uuid, i: usize) -> String {
    format!(r"\\.\pipe\bt291-{run}-{i}")
}

// The logon SID, not the user's persistent SID. Never fall back to a
// default or user-wide DACL when this token cannot supply a logon SID.
fn logon_sid() -> io::Result<String> {
    // SAFETY: GetTokenInformation returns TOKEN_GROUPS and its backing SID
    // in aligned storage kept alive through the conversion. LocalFree owns
    // the resulting wide string.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        GetTokenInformation(token, TokenLogonSid, null_mut(), 0, &mut n);
        let mut data = vec![0u64; (n as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, TokenLogonSid, data.as_mut_ptr().cast(), n, &mut n);
        let err = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        require(n as usize >= size_of::<TOKEN_GROUPS>(), "no logon SID")?;
        let groups = &*data.as_ptr().cast::<TOKEN_GROUPS>();
        require(groups.GroupCount == 1, "expected one logon SID")?;
        let mut text = null_mut();
        if ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub fn connect(run: Uuid, i: usize, pid: u32) -> io::Result<Link> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe(run, i))?;
    let mut actual = 0;
    // SAFETY: a live client handle and writable PID.
    let ok = unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut actual) };
    require(ok != 0 && pid == actual, "unexpected pipe server")?;
    Ok(file)
}

pub fn serve(run: Uuid, i: usize, mut session: impl FnMut(&mut Link, u32)) -> io::Result<()> {
    let name: Vec<_> = pipe(run, i).encode_utf16().chain([0]).collect();
    let dacl: Vec<_> = format!("D:P(A;;GA;;;{})", logon_sid()?)
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: nul-terminated strings and live local buffers. The descriptor
    // is needed only for CreateNamedPipeW. File then owns the pipe handle.
    unsafe {
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            dacl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            131072,
            4096,
            1000,
            &sa,
        );
        let err = io::Error::last_os_error();
        LocalFree(sd);
        if h == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        let mut file = fs::File::from_raw_handle(h);
        loop {
            if ConnectNamedPipe(h, null_mut()) == 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error().map(|n| n as u32) {
                    Some(ERROR_NO_DATA) => {
                        DisconnectNamedPipe(h);
                        continue;
                    }
                    Some(ERROR_PIPE_CONNECTED) => {}
                    _ => return Err(err),
                }
            }
            let mut peer = 0;
            if GetNamedPipeClientProcessId(h, &mut peer) != 0 {
                session(&mut file, peer);
            }
            DisconnectNamedPipe(h);
        }
    }
}

pub fn resources() -> io::Result<(u64, u32)> {
    // SAFETY: the current process pseudo handle, counters of the specified size.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = zeroed();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut handles = 0;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) == 0
            || GetProcessHandleCount(GetCurrentProcess(), &mut handles) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((counters.WorkingSetSize as u64, handles))
    }
}
