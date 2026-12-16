pub use crunch_mouse_runtime::cdp::{validate_loopback_host, CdpBackend, CdpEndpointConfig};

use crate::window_discovery::{get_process_exe_name, get_process_start_time_100ns};

/// Match only a single IPv4 loopback listener. Never infer an endpoint from a title.
fn chrome_listener(port: u16) -> Option<(u32, u64)> {
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut u32,
            size: *mut u32,
            sort: i32,
            family: u32,
            class: u32,
            reserved: u32,
        ) -> u32;
    }
    let mut size = 0;
    // AF_INET, TCP_TABLE_OWNER_PID_LISTENER. The table starts with a DWORD count,
    // followed by MIB_TCPROW_OWNER_PID rows of six DWORDs each.
    if unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, 2, 3, 0) } != 122 {
        return None;
    }
    let mut table = vec![0u32; (size as usize).div_ceil(4)];
    if unsafe { GetExtendedTcpTable(table.as_mut_ptr(), &mut size, 0, 2, 3, 0) } != 0 {
        return None;
    }
    let (&count, rows) = table.split_first()?;
    let mut hits = rows
        .get(..(count as usize).checked_mul(6)?)?
        .as_chunks::<6>()
        .0
        .iter()
        .filter(|row| {
            row[1].to_ne_bytes() == [127, 0, 0, 1] && u16::from_be(row[2] as u16) == port
        });
    let pid = hits.next()?[5];
    let start = get_process_start_time_100ns(pid);
    (hits.next().is_none()
        && start != 0
        && get_process_exe_name(pid).eq_ignore_ascii_case("chrome.exe"))
    .then_some((pid, start))
}

/// Explicit startup opt-in for clients which cannot call register_cdp_endpoint.
pub fn register_chrome_port(
    runtime: &crate::Win32Runtime,
    raw: &str,
) -> Result<(), crunch_mouse_core::CoreError> {
    let port = raw
        .trim()
        .parse::<u16>()
        .map_err(|_| crunch_mouse_core::CoreError::TargetMismatch)?;
    runtime.register_process_cdp_endpoint(
        CdpEndpointConfig {
            endpoint_id: format!("chrome-local-{port}"),
            host: "127.0.0.1".into(),
            port,
            matched_apps: vec!["chrome.exe".into()],
            title_filter: None,
        },
        chrome_listener,
    )?;
    Ok(())
}
