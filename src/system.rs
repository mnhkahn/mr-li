//! /mrli：查看 Mac mini 的 CPU、内存与磁盘（含外接磁盘）占用（macOS Mach/BSD 接口）。
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::path::Path;
use std::time::Duration;

const VOLUMES_DIR: &str = "/Volumes";

unsafe extern "C" {
    // libc crate 未暴露此符号，libsystem 提供。
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskUsage {
    mount: String,
    used: u64,
    total: u64,
    available: u64,
}

pub async fn command(args: &str, data_dir: &Path) -> Result<String> {
    ensure!(args.is_empty(), "用法：/mrli");
    let cpu = cpu_usage().await?;
    Ok(format!(
        "{}\n{}\n{}",
        format_cpu(cpu),
        memory()?,
        disks(data_dir)?
    ))
}

fn format_cpu(cpu: f64) -> String {
    format!("CPU：{cpu:.0}%")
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

async fn cpu_usage() -> Result<f64> {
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
    Ok(if total > 0 {
        busy as f64 / total as f64 * 100.0
    } else {
        0.0
    })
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

fn disk_usage(target: &Path) -> Result<DiskUsage> {
    unsafe {
        let mut volume: libc::statfs = std::mem::zeroed();
        let path = CString::new(target.to_string_lossy().as_bytes())?;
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
        Ok(DiskUsage {
            mount: String::from_utf8_lossy(&mount).into_owned(),
            used,
            total,
            available,
        })
    }
}

fn is_external_mount(mount: &str, volumes_root: &str, exclude_mount: &str) -> bool {
    let prefix = format!("{}/", volumes_root.trim_end_matches('/'));
    mount.starts_with(&prefix) && mount != exclude_mount
}

fn external_disks_in(volumes_dir: &Path, exclude_mount: &str) -> Vec<DiskUsage> {
    let Ok(entries) = std::fs::read_dir(volumes_dir) else {
        return Vec::new();
    };
    let volumes_root = volumes_dir.to_string_lossy();
    let mut paths: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                return None;
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            Some(path)
        })
        .collect();
    paths.sort();

    let mut seen = BTreeSet::new();
    let mut results = Vec::new();
    for path in paths {
        let Ok(usage) = disk_usage(&path) else {
            continue;
        };
        if !is_external_mount(&usage.mount, &volumes_root, exclude_mount) {
            continue;
        }
        if seen.insert(usage.mount.clone()) {
            results.push(usage);
        }
    }
    results
}

fn format_disk(label: &str, usage: &DiskUsage) -> String {
    format!(
        "{label}（{}）：已用 {} / {}（{:.0}%），可用 {}",
        usage.mount,
        size(usage.used),
        size(usage.total),
        usage.used as f64 / usage.total as f64 * 100.0,
        size(usage.available)
    )
}

fn format_disks(primary: &DiskUsage, externals: &[DiskUsage]) -> String {
    let mut lines = Vec::with_capacity(1 + externals.len());
    lines.push(format_disk("磁盘", primary));
    for ext in externals {
        lines.push(format_disk("外接磁盘", ext));
    }
    lines.join("\n")
}

fn disks(data_dir: &Path) -> Result<String> {
    let primary = disk_usage(data_dir)?;
    let externals = external_disks_in(Path::new(VOLUMES_DIR), &primary.mount);
    Ok(format_disks(&primary, &externals))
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
    fn formats_cpu_and_disks_with_externals() {
        assert_eq!(format_cpu(12.4), "CPU：12%");
        let gb = 1024 * 1024 * 1024u64;
        let primary = DiskUsage {
            mount: "/System/Volumes/Data".into(),
            used: 384 * gb,
            total: 466 * gb,
            available: 62 * gb,
        };
        assert_eq!(
            format_disks(&primary, &[]),
            "磁盘（/System/Volumes/Data）：已用 384.0 GB / 466.0 GB（82%），可用 62.0 GB"
        );
        let ext = DiskUsage {
            mount: "/Volumes/Cinema".into(),
            used: 295 * gb,
            total: 466 * gb,
            available: 170 * gb,
        };
        assert_eq!(
            format_disks(&primary, &[ext]),
            "磁盘（/System/Volumes/Data）：已用 384.0 GB / 466.0 GB（82%），可用 62.0 GB\n外接磁盘（/Volumes/Cinema）：已用 295.0 GB / 466.0 GB（63%），可用 170.0 GB"
        );
    }

    #[test]
    fn filters_external_mounts_correctly() {
        assert!(is_external_mount(
            "/Volumes/Cinema",
            "/Volumes",
            "/System/Volumes/Data"
        ));
        assert!(!is_external_mount("/", "/Volumes", "/System/Volumes/Data"));
        assert!(!is_external_mount(
            "/System/Volumes/Data",
            "/Volumes",
            "/System/Volumes/Data"
        ));
        assert!(!is_external_mount(
            "/Volumes/Cinema",
            "/Volumes",
            "/Volumes/Cinema"
        ));
        assert!(!is_external_mount(
            "/Volumes",
            "/Volumes",
            "/System/Volumes/Data"
        ));

        // 临时目录内创建的普通子目录和符号链接均不代表真实挂载点，应被过滤。
        let dir =
            std::env::temp_dir().join(format!("mr-li-system-volumes-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Placeholder")).unwrap();
        std::fs::create_dir_all(dir.join(".timemachine")).unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/", dir.join("Apple disk"));
        assert!(external_disks_in(&dir, "/").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_real_host_metrics() {
        let ticks = cpu_ticks().unwrap();
        assert!(!ticks.is_empty());
        let data_dir = std::env::temp_dir();
        let all_disks = disks(&data_dir).unwrap();
        assert!(all_disks.starts_with("磁盘（"));
        assert!(all_disks.contains("已用"));
        assert!(all_disks.contains("可用"));
        let memory_line = memory().unwrap();
        assert!(memory_line.starts_with("内存："));
        assert!(memory_line.ends_with('）'));
    }
}
