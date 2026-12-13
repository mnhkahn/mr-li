//! Manual text-to-speech on the deployment Mac. Text is stdin, never shell code or options.
use crate::{config::Config, inbox};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// Bumping the generation of a speaker (keyed by its data dir, like the audio
// lock) tells every in-process playback loop on that speaker to stop, so a wake
// prompt can never queue behind a long broadcast holding the speaker lock.
fn generations() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static PLAYBACK_GENERATIONS: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    PLAYBACK_GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn interrupt_playback(cfg: &Config) {
    let mut map = generations().lock().expect("playback generations");
    let next = map.get(&cfg.data_dir).copied().unwrap_or(0) + 1;
    map.insert(cfg.data_dir.clone(), next);
}

fn capture_playback_generation(cfg: &Config) -> u64 {
    generations()
        .lock()
        .expect("playback generations")
        .get(&cfg.data_dir)
        .copied()
        .unwrap_or(0)
}

fn playback_interrupted(cfg: &Config, started: u64) -> bool {
    capture_playback_generation(cfg) != started
}

const SYSTEM_PROGRAM: &str = "/usr/bin/say";
const CLONE_SCRIPT: &str = "local-voice.sh";

// Phrases that repeat verbatim every session speak through pre-generated
// clone-voice audio under resource/voice/ (scripts/generate-voice-assets.sh);
// everything else takes the system voice, which needs no per-utterance synthesis.
pub(crate) const RATE_LIMIT_REPLY: &str = "我听到了，但当前模型限流了，请稍后再试。";
pub(crate) const FAILURE_REPLY: &str = "我听到了，但这次处理失败了，请稍后再试。";
pub(crate) const WELCOME_HOME: &str = "欢迎回家，一路辛苦了！忙了一整天，到这里就先把工作放下吧。先喝口水，换双鞋，好好歇一歇。孩子今天的表现我都记着呢，想听汇报随时叫我。家里一切都好，安心休息。";

fn canned_asset(text: &str) -> Option<&'static str> {
    const PHRASES: &[(&str, &str)] = &[
        ("我在，请说。", "wake.wav"),
        ("好的，再见。", "goodbye.wav"),
        (RATE_LIMIT_REPLY, "rate-limited.wav"),
        (FAILURE_REPLY, "failure.wav"),
        ("私人通知。", "private-notice.wav"),
        ("系统新闻。", "system-news.wav"),
        (WELCOME_HOME, "welcome-home.wav"),
    ];
    let trimmed = text.trim();
    PHRASES
        .iter()
        .find(|(phrase, _)| *phrase == trimmed)
        .map(|(_, file)| *file)
}

#[derive(Clone, Copy)]
enum Voice {
    TingTing,
    Clone,
}

impl Voice {
    fn key(self) -> &'static str {
        match self {
            Self::TingTing => "tingting",
            Self::Clone => "clone",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::TingTing => "系统 Ting-Ting",
            Self::Clone => "本地克隆音色",
        }
    }

    fn program(self, cfg: &Config) -> &Path {
        match self {
            Self::TingTing => Path::new(SYSTEM_PROGRAM),
            Self::Clone if Path::new(&cfg.speech_program).ends_with(CLONE_SCRIPT) => {
                Path::new(&cfg.speech_program)
            }
            Self::Clone => Path::new("scripts/local-voice.sh"),
        }
    }
}

fn selection_path(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("speech-voice")
}

fn selection(cfg: &Config) -> Result<Option<Voice>> {
    match fs::read_to_string(selection_path(cfg)) {
        Ok(value) => match value.trim() {
            "tingting" => Ok(Some(Voice::TingTing)),
            "clone" => Ok(Some(Voice::Clone)),
            _ => anyhow::bail!("语音设置无效，可用 /voice tingting 或 /voice clone 重新选择"),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法读取语音设置"),
    }
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn select(cfg: &Config, voice: Voice) -> Result<()> {
    let program = voice.program(cfg);
    match voice {
        Voice::TingTing => ensure!(executable(program), "系统语音程序不可用"),
        Voice::Clone => {
            let root = program
                .parent()
                .and_then(Path::parent)
                .context("克隆脚本路径无效")?;
            let assets = root.join(".data/local-tts");
            ensure!(
                executable(program)
                    && executable(&root.join(".data/voice/venv/bin/python"))
                    && executable(&assets.join("bin/mr-li-local-voice"))
                    && [
                        "config.json",
                        "reference.wav",
                        "reference.txt",
                        "models/encoder.int8.onnx",
                        "models/decoder.int8.onnx",
                        "vocos_24khz.onnx",
                    ]
                    .iter()
                    .all(|file| assets.join(file).is_file()),
                "本地克隆音色需先安装脚本、运行环境和模型"
            );
        }
    }

    fs::create_dir_all(&cfg.data_dir).context("无法创建语音设置目录")?;
    let temp = cfg
        .data_dir
        .join(format!(".speech-voice-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        writeln!(file, "{}", voice.key())?;
        file.sync_all()?;
        fs::rename(&temp, selection_path(cfg))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.context("无法保存语音设置")
}

pub fn voice_command(cfg: &Config, args: &str) -> Result<String> {
    const USAGE: &str = "/voice tingting 全部使用系统 Ting-Ting\n/voice clone 克隆音色：固定短语播预生成音频，动态文字离线合成较慢";
    let voice = match args {
        "" | "status" => {
            let current = match selection(cfg)? {
                Some(voice) => voice.label().to_owned(),
                None if cfg.speech_program == SYSTEM_PROGRAM => {
                    format!("系统语音（{}）", cfg.speak_voice)
                }
                None if Path::new(&cfg.speech_program).ends_with(CLONE_SCRIPT) => {
                    Voice::Clone.label().to_owned()
                }
                None => "部署配置中的语音".to_owned(),
            };
            return Ok(format!("Mac mini 当前语音：{current}\n{USAGE}"));
        }
        "tingting" => Voice::TingTing,
        "clone" => Voice::Clone,
        _ => anyhow::bail!("用法：/voice [status|tingting|clone]"),
    };
    select(cfg, voice)?;
    Ok(format!(
        "Mac mini 已切换到{}，从下一条播报起生效。",
        voice.label()
    ))
}

// Keep the tail (where workers print their final error) while draining the pipe so
// verbose dependencies cannot block the child or consume unbounded memory.
async fn diagnostics(mut input: tokio::process::ChildStderr) -> Result<Vec<u8>> {
    let mut tail = Vec::new();
    let mut buffer = [0u8; 2048];
    loop {
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            return Ok(tail);
        }
        tail.extend_from_slice(&buffer[..n]);
        if tail.len() > 8192 {
            tail.drain(..tail.len() - 8192);
        }
    }
}
fn playback_error(stderr: &[u8]) -> &'static str {
    let detail = String::from_utf8_lossy(stderr).to_lowercase();
    if detail.contains("zerogpu") && detail.contains("quota") {
        "音色合成服务的免费额度已耗尽，暂时无法合成新文字；已有缓存仍可播放。请等待额度恢复，或配置 Hugging Face 登录凭证。"
    } else if detail.contains("no module named") {
        "语音程序缺少 Python 依赖，请检查它使用的独立运行环境"
    } else if detail.contains("tts api http 402") {
        "语音合成服务账户余额不足（HTTP 402），新文字尚未生成"
    } else if detail.contains("tts api http 401") {
        "语音合成服务凭证无效（HTTP 401），请检查API密钥"
    } else if detail.contains("tts api http 429") {
        "语音合成服务限流（HTTP 429），请稍后再试"
    } else if detail.contains("tts api") {
        "语音合成服务调用失败，请检查模型、音色、API额度与网络；喇叭播放尚未开始"
    } else {
        "语音播放失败，请检查 Mac mini 的语音程序和喇叭输出设备"
    }
}

pub fn is_command(text: &str) -> bool {
    text.split_whitespace().next() == Some("/speak")
}
pub fn is_stop(text: &str) -> bool {
    let mut words = text.split_whitespace();
    words.next() == Some("/speak") && words.next() == Some("stop") && words.next().is_none()
}
pub fn text(text: &str) -> Option<&str> {
    let text = text.trim();
    let (command, args) = text.split_once(char::is_whitespace)?;
    let args = args.trim();
    (command == "/speak" && !args.is_empty() && args != "stop").then_some(args)
}
pub enum Delivery {
    Played,
    Queued(i64),
}

pub async fn speak(cfg: &Config, text: &str, scope: Option<&str>) -> Result<Delivery> {
    broadcast(cfg, text, scope, Duration::from_secs(180)).await
}
pub async fn speak_news(cfg: &Config, text: &str) -> Result<Delivery> {
    broadcast(cfg, text, None, Duration::from_secs(360)).await
}
pub async fn play_news_audio(cfg: &Config, audio: &Path, text: &str) -> Result<Delivery> {
    validate_text(text)?;
    ensure!(audio.is_absolute() && audio.is_file(), "早间新闻音频不存在");
    let queue = || inbox::enqueue(cfg, None, text).map(Delivery::Queued);
    if !inbox::focus(cfg).allows_speech() {
        return queue();
    }
    let _lock = match tokio::time::timeout(Duration::from_secs(3), audio_lock(cfg, true)).await {
        Ok(result) => result?,
        Err(_) => return queue(),
    };
    if !inbox::focus(cfg).allows_speech() {
        return queue();
    }
    let generation = capture_playback_generation(cfg);
    let mut child = tokio::process::Command::new("/usr/bin/afplay")
        .arg(audio)
        .kill_on_drop(true)
        .spawn()
        .context("无法播放早间新闻音频")?;
    let status = tokio::time::timeout(Duration::from_secs(240), async {
        loop {
            tokio::select! {
                status = child.wait() => break status.map(Some),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if playback_interrupted(cfg, generation) {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        break Ok(None);
                    }
                }
            }
        }
    })
    .await
    .context("早间新闻播放超时")??;
    let Some(status) = status else {
        return Ok(Delivery::Played);
    };
    ensure!(status.success(), "早间新闻播放器退出：{status}");
    Ok(Delivery::Played)
}
pub async fn speak_progress(cfg: &Config, text: &str) -> Result<()> {
    speak_shared(cfg, text, Duration::from_secs(20)).await?;
    Ok(())
}
fn posture_audio(cfg: &Config) -> Config {
    let mut cfg = cfg.clone();
    cfg.speak_voice = cfg.posture_voice.clone();
    cfg.speak_audio_device = cfg.posture_audio_device.clone();
    cfg
}
pub async fn speak_posture(cfg: &Config, text: &str, scope: &str) -> Result<()> {
    broadcast(
        &posture_audio(cfg),
        text,
        Some(scope),
        Duration::from_secs(20),
    )
    .await?;
    Ok(())
}
pub async fn speak_wake(cfg: &Config) -> Result<()> {
    let cfg = posture_audio(cfg);
    if !inbox::focus(&cfg).allows_speech() {
        return Ok(());
    }
    // The wake prompt is a barge-in: cut whatever plays, then never queue behind
    // a stale lock holder (an external CLI speak) — overlap for one phrase instead.
    interrupt_playback(&cfg);
    let lock = match tokio::time::timeout(Duration::from_millis(800), audio_lock(&cfg, false)).await
    {
        Ok(result) => Some(result?),
        Err(_) => None,
    };
    // A floor only: play_asset grants the asset's real duration plus a startup allowance.
    let outcome = play_if_allowed(&cfg, "我在，请说。", Duration::from_secs(2)).await;
    drop(lock);
    outcome.map(|_| ())
}

pub(crate) async fn audio_lock(cfg: &Config, exclusive: bool) -> Result<fs::File> {
    fs::create_dir_all(&cfg.data_dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(cfg.data_dir.join("voice-answer.lock"))?;
    loop {
        let result = if exclusive {
            fs2::FileExt::try_lock_exclusive(&lock)
        } else {
            fs2::FileExt::try_lock_shared(&lock)
        };
        match result {
            Ok(()) => return Ok(lock),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error).context("无法锁定语音设备"),
        }
    }
}

async fn broadcast(
    cfg: &Config,
    text: &str,
    scope: Option<&str>,
    timeout: Duration,
) -> Result<Delivery> {
    match speak_shared(cfg, text, timeout).await? {
        // An interrupted playback was superseded by a wake; it must not resurface
        // from the inbox, so it still counts as played.
        None | Some(true) => Ok(Delivery::Played),
        Some(false) => Ok(Delivery::Queued(inbox::enqueue(cfg, scope, text)?)),
    }
}

async fn speak_shared(cfg: &Config, text: &str, timeout: Duration) -> Result<Option<bool>> {
    validate_text(text)?;
    if !inbox::focus(cfg).allows_speech() {
        return Ok(Some(false));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let _lock = tokio::time::timeout_at(deadline, audio_lock(cfg, false))
        .await
        .context("喇叭正在播放其他内容或等待语音回答")??;
    play_if_allowed(
        cfg,
        text,
        deadline.saturating_duration_since(tokio::time::Instant::now()),
    )
    .await
}

pub async fn ask_aloud(cfg: &Config, question: &str) -> Result<fs::File> {
    ensure!(
        inbox::focus(cfg).allows_speech(),
        "当前禁止语音播报，请用文字询问"
    );
    let lock = tokio::time::timeout(Duration::from_secs(20), audio_lock(cfg, true))
        .await
        .context("喇叭忙，无法播报问题")??;
    // A wake interrupting the question still lets the caller proceed to record.
    ensure!(
        !matches!(
            play_if_allowed(cfg, &format!("请回答。{question}"), Duration::from_secs(95)).await?,
            Some(false)
        ),
        "当前禁止语音播报，请用文字询问"
    );
    // Keep ordinary broadcasts quiet until the caller finishes recording.
    Ok(lock)
}

// The caller holds the audio lock. Dropping the player stops its audio child.
pub(crate) async fn play_if_allowed(
    cfg: &Config,
    text: &str,
    timeout: Duration,
) -> Result<Option<bool>> {
    if !inbox::focus(cfg).allows_speech() {
        return Ok(Some(false));
    }
    let generation = capture_playback_generation(cfg);
    let player = speak_with_selection(cfg, text, timeout);
    tokio::pin!(player);
    loop {
        tokio::select! {
            result = &mut player => return result.map(|_| Some(true)),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if playback_interrupted(cfg, generation) {
                    // A wake superseded this playback; dropping the player kills its
                    // audio child at once and the content must not resurface.
                    return Ok(None);
                }
                if !inbox::focus(cfg).allows_speech() {
                    // Focus (sleep/quiet) still queues the message for later replay.
                    return Ok(Some(false));
                }
            }
        }
    }
}

async fn speak_with_selection(cfg: &Config, text: &str, timeout: Duration) -> Result<()> {
    // Fixed phrases replay pre-generated clone audio from resource/voice;
    // dynamic replies keep the configured voice so they stay interactive.
    if let Some(file) = canned_asset(text)
        && !matches!(selection(cfg)?, Some(Voice::TingTing))
    {
        let asset = cfg.resource_dir.join("voice").join(file);
        if asset.is_file() {
            return play_asset(Path::new("/usr/bin/afplay"), &asset, timeout).await;
        }
    }
    let (program, voice) = match selection(cfg)? {
        Some(Voice::TingTing) => (Voice::TingTing.program(cfg), "Ting-Ting"),
        Some(voice) => (voice.program(cfg), cfg.speak_voice.as_str()),
        None => (Path::new(&cfg.speech_program), cfg.speak_voice.as_str()),
    };
    play(program, voice, cfg, text, timeout).await
}

fn wav_duration(path: &Path) -> Result<Duration> {
    let bytes = fs::read(path).context("无法读取预生成语音")?;
    let word = |at: usize| -> Result<u32> {
        Ok(u32::from_le_bytes(
            bytes
                .get(at..at + 4)
                .context("预生成语音不是有效的 WAV")?
                .try_into()?,
        ))
    };
    ensure!(
        bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE".as_slice()),
        "预生成语音不是有效的 WAV"
    );
    let (mut byte_rate, mut data_size) = (0, 0);
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = word(at + 4)? as usize;
        let id = bytes.get(at..at + 4).context("预生成语音不是有效的 WAV")?;
        if id == b"fmt " {
            byte_rate = word(at + 16)?;
        } else if id == b"data" {
            data_size = size;
        }
        at += 8 + size + size % 2;
    }
    ensure!(byte_rate > 0 && data_size > 0, "预生成语音不是有效的 WAV");
    Ok(Duration::from_secs_f64(data_size as f64 / byte_rate as f64))
}

// afplay spends roughly 0.3s beyond the audio itself on startup and output drain,
// and more while the Mac mini is busy.
const ASSET_PLAYBACK_ALLOWANCE: Duration = Duration::from_millis(1500);

async fn play_asset(program: &Path, path: &Path, timeout: Duration) -> Result<()> {
    let cap = wav_duration(path).map_or(timeout, |duration| {
        timeout.max(duration + ASSET_PLAYBACK_ALLOWANCE)
    });
    let mut child = tokio::process::Command::new(program)
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("无法播放预生成语音")?;
    match tokio::time::timeout(cap, child.wait()).await {
        Ok(status) => ensure!(
            status.context("等待预生成语音播放失败")?.success(),
            "预生成语音播放失败"
        ),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("播报超过 {} 秒，已停止", cap.as_secs());
        }
    }
    Ok(())
}
fn validate_text(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "用法：/speak 要播报的文字");
    ensure!(
        text.chars().count() <= 500 && !text.contains('\0'),
        "播报文字最多 500 字，不能包含空字符"
    );
    Ok(())
}
async fn play(
    program: &Path,
    voice: &str,
    cfg: &Config,
    text: &str,
    timeout: Duration,
) -> Result<()> {
    validate_text(text)?;
    let mut child = tokio::process::Command::new(program)
        .args(["-v", voice, "-a", &cfg.speak_audio_device, "-r", "180"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("无法启动 Mac mini 本地语音合成")?;
    let mut input = child.stdin.take().context("无法打开语音输入")?;
    input
        .write_all(text.as_bytes())
        .await
        .context("写入播报文字失败")?;
    drop(input);
    let stderr = child.stderr.take().context("无法读取语音程序诊断")?;
    let (status, stderr) = match tokio::time::timeout(timeout, async {
        tokio::try_join!(
            async { child.wait().await.map_err(anyhow::Error::from) },
            diagnostics(stderr)
        )
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("播报超过 {} 秒，已停止", timeout.as_secs());
        }
    };
    if !status.success() {
        let reason = playback_error(&stderr);
        tracing::warn!(exit_code=?status.code(),reason,"语音程序执行失败");
        anyhow::bail!("{reason}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[tokio::test]
    async fn quota_failure_is_reported_without_blame_on_audio_device_and_stderr_is_drained()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-quota-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let program = dir.join("worker");
        std::fs::write(
            &program,
            "#!/bin/sh\ncat >/dev/null\n/usr/bin/head -c 131072 /dev/zero >&2\nprintf 'You have exceeded your ZeroGPU quota (90s requested vs. 0s left)' >&2\nexit 1\n",
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let error = play(
            &program,
            "Ting-Ting",
            &Config::fixture(),
            "测试",
            Duration::from_secs(10),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("免费额度已耗尽"));
        assert!(!error.contains("喇叭"));
        assert!(playback_error(b"No module named 'gradio_client'").contains("Python 依赖"));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn parses_multiline_text_without_treating_stop_as_an_utterance() {
        assert_eq!(text("/speak 你好\n请坐直"), Some("你好\n请坐直"));
        assert_eq!(text("/speak stop"), None);
        assert!(is_stop("/speak   stop \n"));
        assert!(!is_stop("/speak stop talking"));
        assert_eq!(text("/speak"), None);
        assert_eq!(text("/speaker hello"), None);
        assert_eq!(text("/speak stop talking"), Some("stop talking"));
    }
    #[tokio::test]
    async fn wake_cuts_a_running_playback_and_never_queues_behind_a_busy_speaker() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-wake-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.join("data");
        cfg.speech_program = dir.join("worker").display().to_string();
        let spoken = dir.join("spoken");
        std::fs::write(
            &dir.join("worker"),
            format!(
                "#!/bin/sh\ntext=$(cat)\ncase \"$text\" in *很长*) sleep 30 ;; esac\necho \"$text\" >> '{}'\n",
                spoken.display()
            ),
        )?;
        std::fs::set_permissions(&dir.join("worker"), std::fs::Permissions::from_mode(0o700))?;

        let playback_cfg = cfg.clone();
        let playback = tokio::spawn(async move {
            play_if_allowed(&playback_cfg, "早间新闻正文很长", Duration::from_secs(120)).await
        });
        let holder = tokio::spawn({
            let cfg = cfg.clone();
            async move {
                let _lock = audio_lock(&cfg, true).await;
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        speak_wake(&cfg).await?;
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(3), "wake took {elapsed:?}");

        let interrupted = playback.await.expect("playback task")?;
        assert_eq!(interrupted, None, "interrupted playback must not complete");
        let spoken = std::fs::read_to_string(dir.join("spoken"))?;
        assert!(spoken.contains("我在，请说。"));
        assert!(!spoken.contains("很长"));
        holder.abort();
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    fn wav(
        sample_rate: u32,
        channels: u16,
        data_bytes: usize,
        odd_chunk_before_data: bool,
    ) -> Vec<u8> {
        fn le16(out: &mut Vec<u8>, value: u16) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        fn le32(out: &mut Vec<u8>, value: u32) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        let block_align = channels * 2;
        let mut body = Vec::new();
        body.extend_from_slice(b"fmt ");
        le32(&mut body, 16);
        le16(&mut body, 1);
        le16(&mut body, channels);
        le32(&mut body, sample_rate);
        le32(&mut body, sample_rate * block_align as u32);
        le16(&mut body, block_align);
        le16(&mut body, 16);
        if odd_chunk_before_data {
            body.extend_from_slice(b"LIST");
            le32(&mut body, 5);
            body.extend_from_slice(b"INFO\0");
            body.push(0); // RIFF pads odd-sized chunks to an even offset.
        }
        body.extend_from_slice(b"data");
        le32(&mut body, data_bytes as u32);
        body.resize(body.len() + data_bytes, 0);
        let mut bytes = b"RIFF".to_vec();
        le32(&mut bytes, body.len() as u32 + 4);
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(&body);
        bytes
    }
    #[test]
    fn wav_duration_is_the_data_chunk_size_over_the_header_byte_rate() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-wav-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let stereo = dir.join("stereo.wav");
        std::fs::write(&stereo, wav(44100, 2, 88_200, false))?;
        assert_eq!(wav_duration(&stereo)?, Duration::from_millis(500));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn wav_duration_skips_odd_sized_chunks_before_the_data_chunk() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-wav-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let listed = dir.join("listed.wav");
        std::fs::write(&listed, wav(24000, 1, 96_000, true))?;
        assert_eq!(wav_duration(&listed)?, Duration::from_secs(2));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn wav_duration_rejects_a_file_that_is_not_a_wav() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-wav-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let broken = dir.join("broken.wav");
        std::fs::write(&broken, b"RIFF\0\0\0\0WAVEfmt ")?;
        assert!(wav_duration(&broken).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn canned_audio_is_not_cut_off_by_a_cap_shorter_than_its_playback() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-asset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let asset = dir.join("prompt.wav");
        std::fs::write(&asset, wav(24000, 1, 96_000, false))?;
        let player = dir.join("player");
        std::fs::write(&player, "#!/bin/sh\nsleep 0.3\n")?;
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o700))?;
        let started = std::time::Instant::now();
        play_asset(&player, &asset, Duration::from_millis(100)).await?;
        assert!(started.elapsed() >= Duration::from_millis(300));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn stuck_canned_player_is_stopped_after_duration_plus_allowance() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-stuck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let asset = dir.join("prompt.wav");
        std::fs::write(&asset, wav(24000, 1, 14_400, false))?;
        let player = dir.join("player");
        std::fs::write(&player, "#!/bin/sh\nexec sleep 30\n")?;
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o700))?;
        let started = std::time::Instant::now();
        let error = play_asset(&player, &asset, Duration::from_millis(500))
            .await
            .unwrap_err()
            .to_string();
        let elapsed = started.elapsed();
        assert!(error.contains("已停止"));
        assert!(elapsed >= Duration::from_millis(1700), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn fixed_phrases_resolve_to_pregenerated_assets_while_dynamic_text_does_not() {
        let canned = [
            ("我在，请说。", "wake.wav"),
            ("好的，再见。", "goodbye.wav"),
            (RATE_LIMIT_REPLY, "rate-limited.wav"),
            (FAILURE_REPLY, "failure.wav"),
            ("私人通知。", "private-notice.wav"),
            ("系统新闻。", "system-news.wav"),
            (WELCOME_HOME, "welcome-home.wav"),
        ];
        for (phrase, file) in canned {
            assert_eq!(canned_asset(phrase), Some(file));
            assert_eq!(canned_asset(&format!("  {phrase} ")), Some(file));
        }
        assert_eq!(canned_asset("我在，请说"), None);
        assert_eq!(canned_asset("今天天气不错，适合出去玩。"), None);
    }
    #[tokio::test]
    async fn text_is_literal_stdin_and_not_options_or_shell() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let program = dir.join("say");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncat > '{}'\nprintf '%s\\n' \"$@\" > '{}'\n",
                dir.join("text").display(),
                dir.join("args").display()
            ),
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let cfg = Config::fixture();
        let text = format!(
            "-v ? ; $(touch '{}')\n你好，李老师。",
            dir.join("SHOULD_NOT_EXIST").display()
        );
        play(
            &program,
            &cfg.speak_voice,
            &cfg,
            &text,
            Duration::from_secs(10),
        )
        .await?;
        assert_eq!(std::fs::read_to_string(dir.join("text"))?, text);
        assert_eq!(
            std::fs::read_to_string(dir.join("args"))?,
            format!(
                "-v\n{}\n-a\n{}\n-r\n180\n",
                cfg.speak_voice, cfg.speak_audio_device
            )
        );
        assert!(!dir.join("SHOULD_NOT_EXIST").exists());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn manual_and_posture_share_configured_backend_and_stdin() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-voice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let program = dir.join("voice");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncat > '{}'\nprintf '%s\\n' \"$@\" > '{}'\n",
                dir.join("text").display(),
                dir.join("args").display()
            ),
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.join("data");
        cfg.speech_program = program.to_string_lossy().into_owned();
        speak(&cfg, "新闻内容", None).await?;
        assert_eq!(std::fs::read_to_string(dir.join("text"))?, "新闻内容");
        cfg.posture_voice = "posture-voice".into();
        cfg.posture_audio_device = "posture-output".into();
        speak_posture(&cfg, "坐直一点", "test").await?;
        assert_eq!(std::fs::read_to_string(dir.join("text"))?, "坐直一点");
        assert!(std::fs::read_to_string(dir.join("args"))?.contains("posture-output"));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn voice_selection_persists_and_applies_to_later_playback() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-voice-mode-{}", uuid::Uuid::new_v4()));
        let mut cfg = Config::fixture();
        cfg.data_dir = dir.join("data");
        let program = dir.join("scripts/local-voice.sh");
        cfg.speech_program = program.display().to_string();
        assert!(voice_command(&cfg, "status")?.contains("本地克隆音色"));
        assert!(voice_command(&cfg, "clone").is_err());
        assert!(selection(&cfg)?.is_none());
        assert!(voice_command(&cfg, "clone /bin/sh").is_err());

        for relative in [
            "scripts/local-voice.sh",
            ".data/voice/venv/bin/python",
            ".data/local-tts/bin/mr-li-local-voice",
            ".data/local-tts/config.json",
            ".data/local-tts/reference.wav",
            ".data/local-tts/reference.txt",
            ".data/local-tts/models/encoder.int8.onnx",
            ".data/local-tts/models/decoder.int8.onnx",
            ".data/local-tts/vocos_24khz.onnx",
        ] {
            let path = dir.join(relative);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, "#!/bin/sh\ncat >/dev/null\n")?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        fs::write(
            &program,
            format!("#!/bin/sh\ncat > '{}'\n", dir.join("spoken").display()),
        )?;
        assert!(voice_command(&cfg, "clone")?.contains("已切换到本地克隆音色"));
        let reloaded = cfg.clone();
        assert!(matches!(selection(&reloaded)?, Some(Voice::Clone)));
        speak_progress(&reloaded, "继续处理").await?;
        assert_eq!(fs::read_to_string(dir.join("spoken"))?, "继续处理");

        if executable(Path::new(SYSTEM_PROGRAM)) {
            assert!(voice_command(&cfg, "tingting")?.contains("已切换到系统 Ting-Ting"));
            assert!(voice_command(&reloaded, "")?.contains("当前语音：系统 Ting-Ting"));
            assert!(program.is_file());
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn cancellation_kills_the_speech_child() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mr-li-speech-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("say");
        let pid_file = dir.join("pid");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
                pid_file.display()
            ),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let task = tokio::spawn(async move {
            play(
                &path,
                "Ting-Ting",
                &Config::fixture(),
                "测试",
                Duration::from_secs(60),
            )
            .await
        });
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = value.trim().parse::<u32>()
                {
                    break pid.to_string();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = tokio::process::Command::new("/bin/kill")
                    .args(["-0", &pid])
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .unwrap();
                if !status.success() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn rejects_long_text_and_stops_a_timed_out_process() -> Result<()> {
        let cfg = Config::fixture();
        assert!(
            play(
                Path::new("/nonexistent"),
                "Ting-Ting",
                &cfg,
                &"字".repeat(501),
                Duration::from_millis(20)
            )
            .await
            .is_err()
        );
        let path = std::env::temp_dir().join(format!("mr-li-speech-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, "#!/bin/sh\nexec /bin/sleep 30\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let started = std::time::Instant::now();
        let result = play(&path, "Ting-Ting", &cfg, "测试", Duration::from_millis(50)).await;
        assert!(result.unwrap_err().to_string().contains("已停止"));
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_file(path)?;
        Ok(())
    }
}
