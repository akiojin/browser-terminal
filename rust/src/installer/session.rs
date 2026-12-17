//! A switch run inside the Node version's own terminal would kill its
//! installer at step 4 (BT-007 FR-9, FR-10). An ancestor that serves on
//! the configured port is grounds to refuse, never authority to stop it.

use std::path::Path;

/// Check only the supplied server pids. Another Node process or a
/// server on a different port can be an ancestor of a local terminal.
pub(super) fn hosted_by(servers: &[u32]) -> bool {
    if servers.is_empty() {
        return false;
    }
    #[cfg(windows)]
    let parent = {
        use crate::update::process;
        let parents = process::Parents::now();
        move |child| {
            let pid = parents.parent_of(child)?;
            // Windows keeps a dead parent's pid even after it is
            // reused. The process now at that number must be old enough.
            older_parent(pid, process::created_at(pid), process::created_at(child))
        }
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let parent = |_| None; // The switch is not available here.
    has_ancestor(std::process::id(), servers, parent)
}

#[cfg(any(windows, test))]
fn older_parent(pid: u32, parent_time: Option<u64>, child_time: Option<u64>) -> Option<u32> {
    (parent_time? <= child_time?).then_some(pid)
}

#[cfg(target_os = "macos")]
fn parent(pid: u32) -> Option<u32> {
    // macOS reparents orphans. The short form gives the current parent
    // even across a login or su owned by root, where the full BSD info
    // (including creation time) may be inaccessible.
    // SAFETY: the output is a plain struct and the exact size is passed.
    unsafe {
        let mut info: libc::proc_bsdshortinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let n = libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDT_SHORTBSDINFO, 0, (&mut info as *mut libc::proc_bsdshortinfo).cast(), size);
        (n == size && info.pbsi_pid == pid).then_some(info.pbsi_ppid)
    }
}

fn has_ancestor(mut child: u32, servers: &[u32], mut parent: impl FnMut(u32) -> Option<u32>) -> bool {
    let mut visited = std::collections::HashSet::from([child]);
    for _ in 0..64 {
        let Some(pid) = parent(child) else { break };
        if pid == 0 || !visited.insert(pid) {
            break;
        }
        if servers.contains(&pid) {
            return true;
        }
        child = pid;
    }
    false
}

#[cfg(unix)]
pub(super) fn listeners(port: u16) -> Result<Vec<u32>, String> {
    let listed = std::process::Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("who holds the port cannot be found out (lsof): {e}"))?;
    Ok(String::from_utf8_lossy(&listed.stdout).lines().filter_map(|line| line.trim().parse().ok()).collect())
}

#[cfg(windows)]
pub(super) fn listeners(port: u16) -> Result<Vec<u32>, String> {
    use std::mem::{offset_of, size_of};
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    let mut pids = Vec::new();
    for family in [AF_INET, AF_INET6] {
        // DWORD storage for both tables. Use the SDK layout for the
        // variable-length rows, keeping all indexing within the buffer.
        let (start, stride, local, owner) = if family == AF_INET {
            (
                offset_of!(MIB_TCPTABLE_OWNER_PID, table),
                size_of::<MIB_TCPROW_OWNER_PID>(),
                offset_of!(MIB_TCPROW_OWNER_PID, dwLocalPort),
                offset_of!(MIB_TCPROW_OWNER_PID, dwOwningPid),
            )
        } else {
            (
                offset_of!(MIB_TCP6TABLE_OWNER_PID, table),
                size_of::<MIB_TCP6ROW_OWNER_PID>(),
                offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalPort),
                offset_of!(MIB_TCP6ROW_OWNER_PID, dwOwningPid),
            )
        };
        let mut table = vec![0u32; 1024];
        for _ in 0..3 {
            let mut bytes = std::mem::size_of_val(&table[..]) as u32;
            // SAFETY: writable DWORD-aligned storage of the indicated size.
            let result = unsafe { GetExtendedTcpTable(table.as_mut_ptr().cast(), &mut bytes, 0, family.into(), TCP_TABLE_OWNER_PID_LISTENER, 0) };
            if result == ERROR_INSUFFICIENT_BUFFER {
                table.resize((bytes as usize).div_ceil(4), 0);
                continue;
            }
            if result == NO_ERROR {
                for row in table[start / 4..].chunks_exact(stride / 4).take(table[0] as usize) {
                    if u16::from_be(row[local / 4] as u16) == port {
                        pids.push(row[owner / 4]);
                    }
                }
            }
            break;
        }
    }
    Ok(pids)
}

pub(super) fn warning(tree: &Path, recorded: bool) -> String {
    let (en, ja) = if recorded {
        ("Run the same command again from a local terminal outside bt to resume the switch.", "同じコマンドを再実行すると、続きから再開できます。")
    } else {
        ("Nothing was changed. Run the same command from a local terminal outside bt.", "何も変更していません。")
    };
    format!(
        "WARNING: Stopping the Node version of bt would disconnect this terminal and interrupt the switch.\n\
         The Node version was not stopped. {en}\n\
         警告：切り替え対象の Node 版 bt のセッション内で実行しています。\n\
         このターミナルが切断され、切り替えが途中で止まるため、Node 版を停止せずに中止しました。\n\
         bt の外のローカルターミナルから実行してください。{ja}\n\
         macOS Terminal.app / Windows PowerShell / SSH (outside bt)\n\
         Node directory (--from-node)  {}",
        tree.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_server_in_the_parent_chain_counts() {
        let parent = |pid| match pid {
            9 => Some(8),
            8 => Some(6),
            6 => Some(1),
            _ => None,
        };
        assert!(has_ancestor(9, &[8], parent));
        assert!(has_ancestor(9, &[32, 6], parent));
        assert!(!has_ancestor(9, &[0, 9, 7], parent));
        assert!(!has_ancestor(9, &[6], |_| None));
        assert!(!has_ancestor(9, &[6], |pid| Some(if pid == 9 { 8 } else { 9 })));
        assert!(!has_ancestor(9, &[1000], |pid| Some(pid + 1)));
    }

    #[test]
    fn a_reused_parent_number_or_unknown_age_is_not_evidence_on_windows() {
        assert_eq!(older_parent(8, Some(10), Some(11)), Some(8));
        assert_eq!(older_parent(8, Some(10), Some(10)), Some(8));
        assert_eq!(older_parent(8, Some(11), Some(10)), None);
        assert_eq!(older_parent(8, None, Some(10)), None);
        assert_eq!(older_parent(8, Some(10), None), None);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_system_names_the_owner_of_a_listening_port() {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let listener = std::net::TcpListener::bind(address).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(listeners(port).unwrap().contains(&std::process::id()), "{address}");
        }
    }
}
