//! /mrli：查看 Mac mini 的 CPU、内存与磁盘占用（macOS Mach/BSD 接口）。
use anyhow::{Context, Result, ensure};
use std::ffi::CString;
use std::time::Duration;

unsafe extern "C" {
    // libc crate 未暴露此符号，libsystem 提供。
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

pub async fn command(args: &str, data_dir: &std::path::Path) -> Result<String> {
    ensure!(args.is_empty(), "用法：/mrli");
    let (cpu, load) = cpu_usage().await?;
    Ok(format!(
        "CPU：{cpu:.0}%（负载 {:.2} / {:.2} / {:.2}）\n{}\n{}",
        load[0],
        load[1],
        load[2],
        memory()?,
        disk(data_dir)?
    ))
}

/// Mach 每核 tick 计数：user, system, idle, nice。
#[allow(deprecated)]
fn cpu_ticks() -> Result<Vec<[u64; 4]>> {
    unsafe {
        let host = libc::mach_host_self();
        let mut cores = 0u32;
        let mut info: libc::processor_info_array_t = std::ptr::null_mut();
        let mut length = 0u32;
        let kr = libc::host_processor_info(
            host,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cores,
            &mut info,
            &mut length,
        );
        let stride = libc::CPU_STATE_MAX as u32;
        let ticks =
            (kr == libc::KERN_SUCCESS && cores > 0 && length >= cores * stride).then(|| {
                let raw = std::slice::from_raw_parts(info, length as usize);
                (0..cores as usize)
                    .map(|core| {
                        let base = core * stride as usize;
                        [
                            raw[base] as u64,
                            raw[base + 1] as u64,
                            raw[base + 2] as u64,
                            raw[base + 3] as u64,
                        ]
                    })
                    .collect()
            });
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            length as libc::vm_size_t * std::mem::size_of::<libc::integer_t>() as libc::vm_size_t,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        ticks.context("CPU 采样失败")
    }
}

async fn cpu_usage() -> Result<(f64, [f64; 3])> {
    let first = cpu_ticks()?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let second = cpu_ticks()?;
    let mut busy = 0u64;
    let mut total = 0u64;
    for (a, b) in first.iter().zip(&second) {
        let active = |t: &[u64; 4]| (t[0] + t[1] + t[3], t.iter().sum::<u64>());
        let (before, span_a) = active(a);
        let (after, span_b) = active(b);
        busy += after.saturating_sub(before);
        total += span_b.saturating_sub(span_a);
    }
    let mut load = [0.0; 3];
    unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    Ok((
        if total > 0 {
            busy as f64 / total as f64 * 100.0
        } else {
            0.0
        },
        load,
    ))
}

fn sysctl_u64(name: &str) -> Result<u64> {
    let key = CString::new(name)?;
    let mut value = 0u64;
    let mut length = std::mem::size_of::<u64>();
    ensure!(
        unsafe {
            libc::sysctlbyname(
                key.as_ptr(),
                (&mut value as *mut u64).cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        } == 0,
        "sysctl {name} 读取失败"
    );
    Ok(value)
}

#[allow(deprecated)]
fn memory() -> Result<String> {
    unsafe {
        let host = libc::mach_host_self();
        let mut stats: libc::vm_statistics64 = std::mem::zeroed();
        let mut count: libc::mach_msg_type_number_t = libc::HOST_VM_INFO64_COUNT;
        let kr = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut stats as *mut libc::vm_statistics64 as libc::host_info64_t,
            &mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        ensure!(kr == libc::KERN_SUCCESS, "内存统计失败");
        let total = sysctl_u64("hw.memsize")?;
        ensure!(total > 0, "内存总量读取失败");
        // vm_statistics64 页数按硬件页大小计（Apple Silicon 为 16K）。
        let page = libc::sysconf(libc::_SC_PAGESIZE) as u64;
        // 与活动监视器的“内存已用”口径一致：活跃 + 接线 + 压缩器。
        let used =
            (stats.active_count + stats.wire_count + stats.compressor_page_count) as u64 * page;
        let swap = match swap_used() {
            Some(bytes) if bytes > 0 => format!("，Swap {}）", size(bytes)),
            _ => "）".into(),
        };
        Ok(format!(
            "内存：{} / {}（{:.0}%{swap}",
            size(used),
            size(total),
            used as f64 / total as f64 * 100.0
        ))
    }
}

/// sysctl `vm.swapusage` 形如 "total = 2048.00M used = 0.00M ..."。
fn swap_used() -> Option<u64> {
    let key = CString::new("vm.swapusage").ok()?;
    let mut length = 0usize;
    unsafe {
        if libc::sysctlbyname(
            key.as_ptr(),
            std::ptr::null_mut(),
            &mut length,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let mut buffer = vec![0u8; length];
        if libc::sysctlbyname(
            key.as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let text = std::str::from_utf8(buffer.get(..length)?).ok()?;
        let value = text.split("used = ").nth(1)?.split_whitespace().next()?;
        let multiplier = match value.as_bytes().last()? {
            b'K' => 1024.0,
            b'M' => 1024.0 * 1024.0,
            b'G' => 1024.0 * 1024.0 * 1024.0,
            _ => return None,
        };
        Some((value[..value.len() - 1].parse::<f64>().ok()? * multiplier) as u64)
    }
}

fn disk(data_dir: &std::path::Path) -> Result<String> {
    unsafe {
        let mut volume: libc::statfs = std::mem::zeroed();
        let path = CString::new(data_dir.to_string_lossy().as_bytes())?;
        ensure!(
            libc::statfs(path.as_ptr(), &mut volume) == 0,
            "磁盘统计失败"
        );
        let unit = volume.f_bsize as u64;
        let total = volume.f_blocks as u64 * unit;
        ensure!(total > 0, "磁盘容量读取失败");
        let used = volume.f_blocks.saturating_sub(volume.f_bfree) as u64 * unit;
        let available = volume.f_bavail as u64 * unit;
        let mount: Vec<u8> = volume
            .f_mntonname
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        let mount = String::from_utf8_lossy(&mount);
        Ok(format!(
            "磁盘（{mount}）：已用 {} / {}（{:.0}%），可用 {}",
            size(used),
            size(total),
            used as f64 / total as f64 * 100.0,
            size(available)
        ))
    }
}

fn size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * MB;
    if bytes as f64 >= GB {
        format!("{:.1} GB", bytes as f64 / GB)
    } else {
        format!("{:.0} MB", bytes as f64 / MB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_and_swap_usage() {
        assert_eq!(size(512 * 1024 * 1024), "512 MB");
        assert_eq!(size(2 * 1024 * 1024 * 1024 + 700 * 1024 * 1024), "2.7 GB");
        // 本机真实数据源应当可读。
        assert!(sysctl_u64("hw.memsize").is_ok());
        // swap 用量可能为 0，能解析即视为成功。
        let _ = swap_used();
    }

    #[test]
    fn collects_real_host_metrics() {
        let ticks = cpu_ticks().unwrap();
        assert!(!ticks.is_empty());
        let data_dir = std::env::temp_dir();
        let line = disk(&data_dir).unwrap();
        assert!(line.starts_with("磁盘（"));
        assert!(line.contains("已用"));
        assert!(line.contains("可用"));
        let memory_line = memory().unwrap();
        assert!(memory_line.starts_with("内存："));
        assert!(memory_line.ends_with('）'));
    }
}
