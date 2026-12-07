//! Isolated process-group worker kept for `mr-li agent-worker` CLI mode.
//! Core NDJSON JSON-RPC transport now lives in `cli_hub_core::agent::rpc`.

use anyhow::{Context, Result, bail, ensure};
pub use cli_hub_core::agent::rpc::Rpc;
use std::process::Stdio;
use tokio::process::Command;

/// The worker owns the CLI's process group. Parent pipe EOF (including a bridge
/// crash) terminates the whole group, so a restarted bridge cannot orphan tools.
pub async fn worker() -> Result<()> {
    ensure!(
        std::env::args().nth(2).as_deref() == Some("--"),
        "内部 Agent worker 参数无效"
    );
    let args: Vec<_> = std::env::args_os().skip(3).collect();
    let program = args.first().context("内部 Agent worker 缺少程序")?;
    ensure!(
        unsafe { libc::getpgrp() == libc::getpid() || libc::setpgid(0, 0) == 0 },
        "无法隔离 Agent 进程组"
    );
    let mut child = Command::new(program)
        .args(&args[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("stdin")?;
    let mut output = child.stdout.take().context("stdout")?;
    let mut errors = child.stderr.take().context("stderr")?;
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    tokio::select! {
        _ = tokio::io::copy(&mut stdin, &mut input) => {},
        _ = tokio::io::copy(&mut output, &mut stdout) => {},
        _ = tokio::io::copy(&mut errors, &mut stderr) => {},
        _ = child.wait() => {},
    }
    // The worker is also killed here. This ensures grandchildren cannot outlive
    // a lost transport, even if the CLI ignores EOF or cancellation.
    unsafe {
        libc::kill(-libc::getpgrp(), libc::SIGKILL);
    }
    bail!("Agent worker 无法停止进程组")
}
