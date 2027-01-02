//! Session-bound Agent tools backed by the same queue as user slash commands.
use crate::{bridge::Bridge, config::Config, opencode::OpenCode, store::Job};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn data_dir(cfg: &Config) -> Result<PathBuf> {
    Ok(if cfg.data_dir.is_absolute() {
        cfg.data_dir.clone()
    } else {
        std::env::current_dir()?.join(&cfg.data_dir)
    })
}
pub fn mcp_acp(cfg: &Config) -> Result<Value> {
    Ok(
        json!({"name":"teacher","command":std::env::current_exe()?,"args":["builtin-mcp"],"env":[{"name":"MR_LI_DATA_DIR","value":data_dir(cfg)?}]}),
    )
}
fn mcp_local(cfg: &Config) -> Result<Value> {
    Ok(
        json!({"type":"local","command":[std::env::current_exe()?,"builtin-mcp"],"environment":{"MR_LI_DATA_DIR":data_dir(cfg)?},"disabled":false,"timeout":{"startup":20000,"execution":240000}}),
    )
}
pub async fn maintain(cfg: &Config, oc: &OpenCode) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    let mut first = true;
    loop {
        interval.tick().await;
        let result: Result<()> = async {
            let connected = |v: &Value| {
                v.as_array().is_some_and(|a| {
                    a.iter()
                        .any(|s| s["name"] == "teacher" && s["status"]["status"] == "connected")
                })
            };
            if first || !connected(&oc.get("/api/mcp").await?) {
                oc.request(
                    reqwest::Method::PUT,
                    "/api/experimental/mcp/teacher",
                    Some(json!({"config":mcp_local(cfg)?})),
                    Duration::from_secs(25),
                )
                .await?;
                ensure!(
                    connected(&oc.get("/api/mcp").await?),
                    "OpenCode 未连接李老师内置工具"
                );
                tracing::info!("李老师内置工具已接入 OpenCode");
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => first = false,
            Err(e) => tracing::warn!(error=%e,"李老师内置工具接入失败，将重试"),
        }
    }
}

pub fn tools() -> Value {
    let mut tools = json!([
        {"name":"teacher_speak","description":"通过 Mac mini 喇叭说话，或停止当前会话语音。沿用现有音色；text 最多500字。若返回已存入播报收件箱，表示等待退出免打扰后补播。超时先查任务，不要重复播报。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["say","stop"]},"text":{"type":"string","minLength":1,"maxLength":500}},"required":["action"]}},
        {"name":"teacher_ask_user_question","description":"Ask User Question：用喇叭问用户一个简短问题，播完后打开绑定的麦克风录制一次回答。工具结果 answer 是用户回答的本地转写。只在确实需要用户补充或选择时调用。直接传完整问题，不要先另行播报。","inputSchema":{"type":"object","properties":{"question":{"type":"string","minLength":1,"maxLength":100}},"required":["question"]}},
        {"name":"teacher_camera","description":"摄像头拍照或录制1–30秒视频，结果直接发到发起请求的飞书聊天。返回状态不代表你已看过画面，不得编造画面内容。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["photo","video"]},"seconds":{"type":"integer","minimum":1,"maximum":30}},"required":["action"]}},
        {"name":"teacher_reframe","description":"用户要求调整学习摄像头构图或追踪写作业的人时调用。本地识别唯一人体，上下左右逐步移动云台，直至进入画面中心区域或达到单次调整上限。无人或多人时停止。返回文字结果。","inputSchema":{"type":"object","properties":{},"required":[]}},
        {"name":"teacher_file","description":"将Agent工作目录内已有的普通文件作为附件发送到当前飞书聊天，支持PDF、Word、表格、压缩包等。先生成并保存文件，再传相对工作目录的路径或目录内绝对路径；可用file_name设置接收者看到的文件名。单文件非空且不超过30MB，目录需先压缩。上传完成不代表已发送，应检查file_delivery或用teacher_query查询原任务；重试沿用operation_id。","inputSchema":{"type":"object","properties":{"path":{"type":"string","minLength":1,"maxLength":4096},"file_name":{"type":"string","minLength":1,"maxLength":200}},"required":["path"]}},
        {"name":"teacher_image","description":"将Agent工作目录内已有的PNG、JPEG、GIF、WebP图片以原生图片消息发送到当前飞书聊天。先生成并保存文件，再传相对工作目录的路径或目录内绝对路径；可用file_name设置接收者看到的文件名。图片必须非空且小于10MB；其他格式请用teacher_file作为附件发送。上传完成不代表已发送，应检查file_delivery或用teacher_query查询原任务；重试沿用operation_id。","inputSchema":{"type":"object","properties":{"path":{"type":"string","minLength":1,"maxLength":4096},"file_name":{"type":"string","minLength":1,"maxLength":200}},"required":["path"]}},
        {"name":"teacher_posture","description":"单次坐姿检测并发送标注图，或开启/停止当前聊天的定时坐姿监测。定时监测跟随平板作业计时，默认每60秒采样、每10分钟汇总；interval_seconds支持30–3600。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["check","start","stop"]},"interval_seconds":{"type":"integer","minimum":30,"maximum":3600}},"required":["action"]}},
        {"name":"teacher_notice","description":"给学习平板首页发送文字通知，或取消当前用户在当前聊天尚未送达的通知。保存/排队不代表送达；用teacher_query notices查询确认。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["send","cancel"]},"text":{"type":"string","minLength":1,"maxLength":2000},"device_id":{"type":"string"},"notice_id":{"type":"string"}},"required":["action"]}},
        {"name":"teacher_proxy","description":"查询Mac mini代理节点、按国家/地区筛选、测试延迟或按用户要求切换。status/countries/list为查询；test无country测当前节点，有country批量测3次并排名（all为全部）；auto按country测速并切换最低延迟节点，未指定国家时比较全部节点。延迟不是下载带宽，国家按节点名称识别。set需要node唯一名称或关键字。仅在用户要求切换时使用set/auto。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["status","list","countries","test","set","auto"]},"country":{"type":"string","minLength":1,"maxLength":80},"node":{"type":"string","minLength":1,"maxLength":200}},"required":["action"]}},
        {"name":"teacher_download","description":"后台文件下载、种子链接搜索、画质截图预览、迅雷中文字幕补齐与下载进度查询（常驻 aria2 引擎，默认16线程，任务重启自动恢复；影片/剧集下载完成后会自动调用迅雷接口补齐中文字幕并刷新 Jellyfin）。外网链接默认自动走本地 Clash/Mihomo 代理，内网/国内自动直连；proxy 可强制 on/off。start 提交链接开始下载（支持 http/https/ftp/sftp/magnet，或直接传最近一次 search 结果的编号如 1、2），大文件后台下载并完成后自动通知；下载电影请传 sub_dir=\"movies\"，下载电视剧/剧集请传 sub_dir=\"tv\"（省略 sub_dir 时系统也会按种子分类与片名自动分流到 movies/ 或 tv/，普通非影视文件留在根目录）。status 查下载进度/速度（不填 task_id 列出所有进行中下载），list 列下载任务。用户问“下载好了吗/下载进度/下载速度/播报下载进度/还剩多少/有没有在下东西”时必须先调用本工具 status 或 list，不要用 teacher_query status/tasks 代替（后者只是 Agent 命令和语音队列状态，/download 命令 done 只代表已提交不代表下完）。search 用 query 关键词并行聚合搜索 torrentGalaxy 与 TheRarBg 的种子磁力链接（弱依赖：任一站点成功即返回，按 infohash 去重并按做种数排序，返回编号、标题、大小、做种数、来源和磁力链接），用户想找电影/剧集资源、搜种子或要磁力链接时用 search；搜到后用户选定（如“就第一个吧”）直接把对应编号（如 1）或磁力链接传给 start 下载。preview 查看最近搜索结果某一项的画质截图与实测编码参数（分辨率/HDR/音轨/字幕），url 填搜索结果编号如 \"1\"，在飞书会自动发送带实拍截图与一键下载按钮的预览卡片。subtitles 扫描下载目录（可传 sub_dir 如 \"tv\" 或 \"movies\"）并用迅雷接口补齐/修复中文字幕。tidy 按 Jellyfin 标准自动规范 movies/ 与 tv/ 下不规范的影片和剧集命名。pause 暂停；resume 继续暂停任务或重试失败/已取消任务；cancel 取消任务。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["start","status","list","search","preview","subtitles","tidy","pause","resume","cancel"]},"query":{"type":"string","minLength":1,"maxLength":150,"description":"search 时的搜索关键词（支持中英文标题或 IMDb 编号）"},"url":{"type":"string","minLength":1,"maxLength":4096,"description":"start 时必填（下载链接或最近搜索结果的编号如 1）；preview 时必填（最近搜索结果的编号如 1）"},"proxy":{"type":"string","enum":["auto","on","off"],"description":"代理策略：auto（默认，外网自动走Clash）、on（强制Clash）、off（强制直连）"},"file_name":{"type":"string","minLength":1,"maxLength":200,"description":"可选，自定义保存文件名（仅单链接有效）"},"sub_dir":{"type":"string","minLength":1,"maxLength":200,"description":"可选，保存到下载目录下的相对子目录：电影填 movies（如 movies 或 movies/片名 (年份)），电视剧/剧集填 tv（如 tv 或 tv/剧名 (年份)），普通文件留空；省略时系统也会自动分流电影到 movies/、剧集到 tv/"},"connections":{"type":"integer","minimum":1,"maximum":16,"description":"可选，单文件并发连接数（1-16，默认16）"},"task_id":{"type":"string","minLength":1,"maxLength":80,"description":"任务ID（支持前缀或 all）；status 可选；pause/resume 省略时为 all；cancel 必填"}},"required":["action"]}},
        {"name":"teacher_music","description":"控制 Mac mini 音乐 App。play 开始或恢复播放，也可传歌曲名（命令行播放模式）或资料库歌曲 ID（音乐 App 模式）；artist 按歌手名随机播放资料库中的一首歌；random 随机播放资料库中的一首歌；playlist 按名称顺序播放本地歌单；album 按曲序播放本地专辑；playlists 列出本地歌单；pause 暂停；next 下一首；prev 上一首；status 查看当前歌曲和播放状态；search 在线搜歌，find 搜索资料库；list 列出资料库歌曲，可传页码；open 用 Apple Music 歌曲链接打开歌曲页。parameter 按操作传歌曲 ID、关键词、页码或链接。打开歌曲页后需要在 App 点播放。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["play","artist","random","playlist","playlists","album","pause","next","prev","status","search","find","list","open"]},"parameter":{"type":"string","minLength":1,"maxLength":1024}},"required":["action"]}},
        {"name":"teacher_memory","description":"保存、更新或忘记一条长期记忆。只在当前用户明确要求时操作；同标签保存会更新已有内容。删除前调用 teacher_query memory 核对标签。","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["save","forget"]},"label":{"type":"string","minLength":1,"maxLength":100},"value":{"type":"string","minLength":1,"maxLength":2000,"description":"保存或更新时必填"}},"required":["action","label"]}},
        {"name":"teacher_query","description":"只读查询当前会话 Agent 任务、命令状态、设备入口、定时任务、通知送达、语音播报收件箱、已保存的长期记忆、技能或MCP连接。task需要task_id。注意：status 只含 Agent 执行与语音播报队列（不含下载进度），tasks 里的 /download 状态 done 仅代表已提交；查询文件下载进度/速度请用 teacher_download status。","inputSchema":{"type":"object","properties":{"kind":{"type":"string","enum":["tasks","task","status","channel","cron","posture","notices","inbox","memory","skills","mcp","help"]},"task_id":{"type":"string"}},"required":["kind"]},"annotations":{"readOnlyHint":true}}
    ]);
    for tool in tools.as_array_mut().unwrap() {
        let query = tool["name"] == "teacher_query";
        tool["inputSchema"]["additionalProperties"] = json!(false);
        tool["inputSchema"]["properties"]["request_token"] = json!({"type":"string","description":"仅使用当前请求中提供的上下文token，不复用历史值，不向用户展示"});
        tool["inputSchema"]["required"]
            .as_array_mut()
            .unwrap()
            .push(json!("request_token"));
        if !query {
            tool["inputSchema"]["properties"]["operation_id"] = json!({"type":"string","description":"本次用户请求内此操作的唯一标识，例如speak-1。同一操作重试必须沿用原标识，不能换标识重复执行","minLength":1,"maxLength":80});
            tool["inputSchema"]["required"]
                .as_array_mut()
                .unwrap()
                .push(json!("operation_id"));
            tool["annotations"] =
                json!({"readOnlyHint":false,"idempotentHint":true,"destructiveHint":false});
        }
    }
    tools
}
fn argument<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args[name]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("缺少参数 {name}"))
}
fn identifier(args: &Value, name: &str) -> Result<String> {
    let value = argument(args, name)?;
    ensure!(
        value.len() <= 200
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-:.".contains(c)),
        "标识格式无效：{name}"
    );
    Ok(value.into())
}
fn number(args: &Value, name: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let n = match args.get(name) {
        None => default,
        Some(v) => v.as_u64().context("参数必须是非负整数")?,
    };
    ensure!((min..=max).contains(&n), "{name} 支持 {min}–{max}");
    Ok(n)
}
fn validate(name: &str, args: &Value) -> Result<()> {
    let tools = tools();
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .context("未知内置工具")?;
    let obj = args.as_object().context("工具参数必须是对象")?;
    let schema = &tool["inputSchema"];
    for key in schema["required"].as_array().unwrap() {
        argument(args, key.as_str().unwrap())?;
    }
    for (key, value) in obj {
        let prop = schema["properties"].get(key).context("未知工具参数")?;
        if let Some(options) = prop["enum"].as_array() {
            ensure!(options.contains(value), "参数选项无效：{key}");
        }
        match prop["type"].as_str() {
            Some("string") => {
                let s = value.as_str().context("参数必须是文字")?;
                let n = s.chars().count() as u64;
                ensure!(
                    !s.contains('\0')
                        && prop["minLength"].as_u64().is_none_or(|min| n >= min)
                        && prop["maxLength"].as_u64().is_none_or(|max| n <= max),
                    "文字长度无效：{key}"
                );
            }
            Some("integer") => {
                number(
                    args,
                    key,
                    0,
                    prop["minimum"].as_u64().unwrap_or(0),
                    prop["maximum"].as_u64().unwrap_or(u64::MAX),
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}
async fn command(bridge: &Bridge, name: &str, args: &Value) -> Result<String> {
    let action = args["action"].as_str().unwrap_or("");
    Ok(match name {
        "teacher_image" => {
            crate::files::image_command(argument(args, "path")?, args["file_name"].as_str())?
        }
        "teacher_file" => {
            crate::files::command(argument(args, "path")?, args["file_name"].as_str())?
        }
        "teacher_query" => match argument(args, "kind")? {
            "task" => format!("/task {}", identifier(args, "task_id")?),
            "cron" => "/cron list".into(),
            "posture" => "/posture status".into(),
            "notices" => "/notify list".into(),
            "channel" => "/tablet".into(),
            kind @ ("tasks" | "status" | "inbox" | "memory" | "skills" | "mcp" | "help") => {
                format!("/{kind}")
            }
            _ => bail!("未知查询类型"),
        },
        "teacher_memory" => {
            let label = argument(args, "label")?.trim();
            ensure!(
                !label.chars().any(char::is_control),
                "记忆标签不能包含控制字符"
            );
            match action {
                "save" => format!("/memory save {}", json!([label, argument(args, "value")?])),
                "forget" => format!("/memory forget {label}"),
                _ => bail!("未知记忆操作"),
            }
        }
        "teacher_music" => {
            let parameter = args["parameter"].as_str().unwrap_or("").trim();
            ensure!(
                !parameter.chars().any(char::is_control),
                "音乐命令参数不能含控制字符"
            );
            format!("/music {action} {parameter}").trim_end().to_owned()
        }
        "teacher_download" => match action {
            "list" => "/download list".into(),
            "search" => {
                let q = argument(args, "query")?.trim();
                ensure!(
                    !q.is_empty() && !q.chars().any(char::is_control),
                    "搜索关键词不能为空且不能包含控制字符"
                );
                format!("/download search {q}")
            }
            "preview" => {
                let raw = args["url"]
                    .as_str()
                    .or_else(|| args["query"].as_str())
                    .or_else(|| args["task_id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("preview 需要传入最近搜索结果的编号（如 1）")?;
                let idx = crate::torrent_search::parse_index(raw)
                    .context("preview 编号无效，请传入 1–10 之间的搜索结果序号")?;
                format!("/download preview {idx}")
            }
            "subtitles" => {
                let dir = args["sub_dir"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(dir) = dir {
                    ensure!(!dir.chars().any(char::is_control), "子目录不能包含控制字符");
                    format!("/download subs {dir}")
                } else {
                    "/download subs".into()
                }
            }
            "tidy" => "/download tidy".into(),
            "status" => match args["task_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(_) => format!("/download status {}", identifier(args, "task_id")?),
                None => "/download status".into(),
            },
            "cancel" => format!("/download cancel {}", identifier(args, "task_id")?),
            "pause" | "resume" => {
                let id = match args["task_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(_) => identifier(args, "task_id")?,
                    None => "all".into(),
                };
                format!("/download {action} {id}")
            }
            "start" => {
                let url = argument(args, "url")?.trim();
                ensure!(
                    !url.chars().any(char::is_control),
                    "下载链接不能包含控制字符"
                );
                let mut parts = vec!["/download".to_owned(), url.to_owned()];
                match args["proxy"].as_str().unwrap_or("auto") {
                    "on" => parts.push("--proxy".into()),
                    "off" => parts.push("--direct".into()),
                    _ => {}
                }
                if let Some(name) = args["file_name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    crate::files::validate_name(name)?;
                    parts.push("--name".into());
                    parts.push(format!("\"{}\"", name.replace('"', "\\\"")));
                }
                if let Some(dir) = args["sub_dir"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ensure!(!dir.chars().any(char::is_control), "子目录不能包含控制字符");
                    parts.push("--dir".into());
                    parts.push(format!("\"{}\"", dir.replace('"', "\\\"")));
                }
                if args.get("connections").is_some() {
                    let conns = number(args, "connections", 16, 1, 16)?;
                    parts.push("-x".into());
                    parts.push(conns.to_string());
                }
                parts.join(" ")
            }
            _ => bail!("未知下载操作"),
        },
        "teacher_proxy" => {
            let country = args["country"].as_str().unwrap_or("").trim();
            let node = args["node"].as_str().unwrap_or("").trim();
            ensure!(
                !country.chars().chain(node.chars()).any(char::is_control),
                "代理参数不能含控制字符"
            );
            ensure!(
                country.is_empty() || matches!(action, "list" | "test" | "auto"),
                "此操作不支持country参数"
            );
            ensure!(node.is_empty() || action == "set", "node仅用于set操作");
            if action == "set" {
                ensure!(!node.is_empty(), "set需要node参数");
            }
            format!(
                "/proxy {action} {}",
                if action == "set" { node } else { country }
            )
            .trim_end()
            .to_owned()
        }
        "teacher_speak" => match action {
            "stop" => "/speak stop".into(),
            "say" => {
                let text = argument(args, "text")?.trim();
                ensure!(text != "stop", "播报文字不能是保留命令 stop");
                format!("/speak {text}")
            }
            _ => bail!("未知语音操作"),
        },
        "teacher_camera" => match action {
            "photo" => "/photo".into(),
            "video" => format!("/video {}", number(args, "seconds", 10, 1, 30)?),
            _ => bail!("未知摄像头操作"),
        },
        "teacher_reframe" => "/reframe".into(),
        "teacher_posture" => match action {
            "check" => "/posture".into(),
            "start" => format!(
                "/posture start {}",
                number(args, "interval_seconds", 60, 30, 3600)?
            ),
            "stop" => "/posture stop".into(),
            _ => bail!("未知坐姿操作"),
        },
        "teacher_notice" => match action {
            "cancel" => format!("/notify cancel {}", identifier(args, "notice_id")?),
            "send" => {
                let text = argument(args, "text")?;
                let tablet = bridge.tablet.as_ref().context("平板网关未启用")?;
                let devices = tablet.devices_status()?;
                let id = if args.get("device_id").is_some() {
                    identifier(args, "device_id")?
                } else {
                    ensure!(devices.len() == 1, "请指定已配对平板的 device_id");
                    devices[0]["id"].as_str().context("设备ID缺失")?.into()
                };
                ensure!(devices.iter().any(|d| d["id"] == id), "设备尚未配对");
                format!("/notify send --device {id} {text}")
            }
            _ => bail!("未知通知操作"),
        },
        _ => bail!("未知内置工具"),
    })
}
fn origin(bridge: &Bridge, token: &str) -> Result<Job> {
    let j = bridge
        .store
        .builtin_origin(token)?
        .context("工具上下文已失效，请使用本次请求的 request_token")?;
    let key: Vec<String> = serde_json::from_str(&j.key)?;
    let wechat_user = crate::wechat::key_is_wechat(&j.key)
        && bridge
            .cfg
            .wechat
            .as_ref()
            .is_some_and(|w| w.allowed.contains(&key[1]));
    ensure!(
        key.len() == 4
            && key[0] == bridge.cfg.workspace.to_string_lossy()
            && (bridge.cfg.allowed.contains(&key[1]) || wechat_user),
        "用户或工作目录无权限"
    );
    ensure!(
        key[3].is_empty()
            || bridge.cfg.allowed_chats.is_empty()
            || bridge.cfg.allowed_chats.contains(&key[2]),
        "聊天无权限"
    );
    Ok(j)
}
fn operation_job(parent: &Job, operation: &str, text: String) -> Job {
    // Stable within the original user request, including when a transport call is retried.
    let id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        json!([parent.id, operation]).to_string().as_bytes(),
    );
    Job {
        id: format!("builtin:{id}"),
        key: parent.key.clone(),
        message_id: parent.message_id.clone(),
        text,
        result: String::new(),
        sent: 0,
    }
}
async fn call(bridge: &Bridge, name: &str, args: &Value) -> Result<Value> {
    validate(name, args)?;
    let token = argument(args, "request_token")?;
    let parent = origin(bridge, token)?;
    let asking = name == "teacher_ask_user_question";
    let text = if asking {
        crate::voice::question_command(&parent, argument(args, "question")?)?
    } else {
        command(bridge, name, args).await?
    };
    if name == "teacher_query"
        || (name == "teacher_music"
            && matches!(
                args["action"].as_str(),
                Some("status" | "search" | "list" | "find" | "playlists")
            ))
        || (name == "teacher_proxy" && !matches!(args["action"].as_str(), Some("set" | "auto")))
        || (name == "teacher_download"
            && matches!(args["action"].as_str(), Some("status" | "list" | "search")))
    {
        let mut j = parent.clone();
        j.text = text;
        let result = bridge.command(&j, Some(&parent)).await?;
        return Ok(json!({"text":result}));
    }
    let j = operation_job(&parent, argument(args, "operation_id")?, text);
    if let Some(existing) = bridge.store.command_task(&j.key, &j.id)? {
        ensure!(
            existing["text"] == j.text,
            "operation_id 已用于不同操作，请勿混用"
        );
    } else {
        bridge.store.insert(&j)?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(195);
    loop {
        let task = bridge
            .store
            .command_task(&j.key, &j.id)?
            .context("任务不存在")?;
        let state = task["status"].as_str().unwrap_or("");
        if state == "done" || state == "replying" {
            let text = task["result"].as_str().unwrap_or("");
            ensure!(
                ![
                    "操作失败：",
                    "播报失败：",
                    "提问失败：",
                    "摄像头操作失败：",
                    "文件发送失败：",
                    "任务失败："
                ]
                .iter()
                .any(|s| text.starts_with(s)),
                "{text}"
            );
            if task["kind"] == "file_attachment" {
                let file: Value = serde_json::from_str(text)?;
                return Ok(
                    json!({"task_id":j.id,"execution":"completed","file_delivery":if state=="done" {"sent"} else {"pending"},"message_type":file["msg_type"],"file_name":file["file_name"],"size":file["size"],"message":"文件或图片通过飞书原生消息发送到当前聊天。pending只表示已上传并等待发送，不得宣称已送达；请查询原任务，不要重复发送。"}),
                );
            }
            if task["kind"] == "camera_media" {
                let media: Value = serde_json::from_str(text)?;
                let mut notes = Vec::new();
                if let Some(rows) = media["content"]["zh_cn"]["content"].as_array() {
                    for row in rows {
                        if let Some(tags) = row.as_array() {
                            for tag in tags {
                                if let Some(t) = tag["text"].as_str() {
                                    notes.push(t);
                                }
                            }
                        }
                    }
                }
                if notes.is_empty()
                    && let Some(note) = media["note"].as_str().filter(|s| !s.is_empty())
                {
                    notes.push(note);
                }
                return Ok(
                    json!({"task_id":j.id,"execution":"completed","media_delivery":if state=="done" {"sent"} else {"pending"},"note":notes.join("\n"),"message":"图片或视频通过原命令的发送流程发到当前聊天；未向Agent提供画面，不得编造画面内容。"}),
                );
            }
            if task["kind"] == "rich_reply" {
                let out: Value = serde_json::from_str(text)?;
                let summary = out["fallback"].as_str().unwrap_or("已生成交互卡片。");
                return Ok(json!({
                    "task_id": j.id,
                    "execution": "completed",
                    "card_delivery": if state == "done" { "sent" } else { "pending" },
                    "text": summary,
                    "message": "带截图和按钮的交互卡片已通过飞书原生发送流程发出，请结合 text 里的画质参数简洁回复，不要重复发图或再重复输出同样表格。"
                }));
            }
            let cancelled = [
                "语音播报已停止。",
                "语音任务已取消。",
                "摄像头任务已停止。",
                "文件上传已停止。",
                "任务已由 /stop 取消。",
                "来源任务已结束，操作已取消。",
            ]
            .contains(&text);
            if asking && !cancelled {
                let answer: Value = serde_json::from_str(text).context("提问没有取得回答")?;
                return Ok(
                    json!({"task_id":j.id,"execution":"completed","answer":answer["answer"]}),
                );
            }
            return Ok(
                json!({"task_id":j.id,"execution":if cancelled {"cancelled"} else {"completed"},"text":text}),
            );
        }
        if origin(bridge, token).is_err() {
            if state == "queued" {
                bridge.store.finish(&j.id, "来源任务已结束，操作已取消。")?;
            }
            bail!("来源任务已结束；已开始的操作状态请查看任务 {id}", id = j.id);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(
                json!({"task_id":j.id,"execution":state,"message":"等待超时，结果未确认。请查询此任务，不要重新执行；重试必须沿用 operation_id。"}),
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
fn content(result: Result<Value>) -> Value {
    match result {
        Ok(v) => json!({"content":[{"type":"text","text":v.to_string()}],"isError":false}),
        Err(e) => json!({"content":[{"type":"text","text":e.to_string()}],"isError":true}),
    }
}
struct Endpoint {
    bridge: Arc<Bridge>,
    secret: String,
}
pub struct Server {
    listener: tokio::net::TcpListener,
    state: Arc<Endpoint>,
}
impl Server {
    pub async fn bind(bridge: Arc<Bridge>) -> Result<Self> {
        let dir = data_dir(&bridge.cfg)?.join("builtin");
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let secret = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let endpoint =
            json!({"url":format!("http://{}/rpc",listener.local_addr()?),"secret":secret});
        let temp = dir.join("endpoint.next");
        std::fs::write(&temp, endpoint.to_string())?;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(temp, dir.join("endpoint.json"))?;
        Ok(Self {
            listener,
            state: Arc::new(Endpoint { bridge, secret }),
        })
    }
    pub async fn serve(self) -> Result<()> {
        let app = Router::new()
            .route("/rpc", post(http_call))
            .layer(DefaultBodyLimit::max(32 * 1024))
            .with_state(self.state);
        axum::serve(self.listener, app).await?;
        Ok(())
    }
}
async fn http_call(
    State(state): State<Arc<Endpoint>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let expected = format!("Bearer {}", state.secret);
    let actual = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if actual.len() != expected.len()
        || actual
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |a, (b, c)| a | (b ^ c))
            != 0
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(content(
        call(
            &state.bridge,
            request["name"].as_str().unwrap_or(""),
            &request["arguments"],
        )
        .await,
    )))
}
async fn remote_call(dir: &std::path::Path, params: &Value) -> Result<Value> {
    let endpoint: Value = serde_json::from_slice(
        &std::fs::read(dir.join("builtin/endpoint.json")).context("李老师桥接尚未启动")?,
    )?;
    let url = reqwest::Url::parse(argument(&endpoint, "url")?)?;
    ensure!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/rpc"
            && url.query().is_none()
            && url.fragment().is_none(),
        "内置工具地址无效"
    );
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(url)
        .bearer_auth(argument(&endpoint, "secret")?)
        .json(params)
        .timeout(Duration::from_secs(205))
        .send()
        .await
        .context("内置工具连接失败；副作用结果未知，请查询任务，勿重复执行")?
        .error_for_status()?
        .json()
        .await?;
    Ok(response)
}
pub async fn stdio() -> Result<()> {
    let dir = PathBuf::from(std::env::var("MR_LI_DATA_DIR").context("缺少 MR_LI_DATA_DIR")?);
    let mut input = tokio::io::BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    loop {
        let mut line = Vec::new();
        let count = tokio::io::AsyncReadExt::take(&mut input, 32 * 1024 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            break;
        }
        ensure!(line.len() <= 32 * 1024, "MCP请求过大");
        let request: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(_) => {
                output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"Parse error\"}}\n").await?;
                output.flush().await?;
                continue;
            }
        };
        if request.get("id").is_none() {
            continue;
        }
        let id = &request["id"];
        let result = match request["method"].as_str().unwrap_or("") {
            "initialize" => {
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mr-li-teacher","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools":tools()}),
            "tools/call" => remote_call(&dir, &request["params"])
                .await
                .unwrap_or_else(|e| content(Err(e))),
            _ => {
                let reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unknown method"}});
                output.write_all(format!("{reply}\n").as_bytes()).await?;
                output.flush().await?;
                continue;
            }
        };
        let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
        output.write_all(format!("{reply}\n").as_bytes()).await?;
        output.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent::AgentHub, feishu::Feishu, store::Store};
    struct Fixture {
        dir: PathBuf,
        bridge: Arc<Bridge>,
        parent: Job,
        token: String,
    }
    impl Fixture {
        fn new() -> Result<Self> {
            let dir = std::env::temp_dir().join(format!("mr-li-builtin-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir)?;
            let mut cfg = Config::fixture();
            cfg.data_dir = dir.clone();
            let cfg = Arc::new(cfg);
            let store = Arc::new(Store::open(std::path::Path::new(":memory:"))?);
            let parent = Job {
                id: "parent-request".into(),
                key: json!([cfg.workspace, "ou_owner", "oc_chat", "root"]).to_string(),
                message_id: "om_parent".into(),
                text: "请说话".into(),
                result: String::new(),
                sent: 0,
            };
            store.insert(&parent)?;
            store.status(&parent.id, "running")?;
            let token = store.builtin_context(&parent.id)?;
            let bridge = Arc::new(Bridge {
                cfg: cfg.clone(),
                store,
                agents: Arc::new(AgentHub::new(cfg.clone())?),
                feishu: Arc::new(Feishu::new(cfg)?),
                tablet: None,
            });
            Ok(Self {
                dir,
                bridge,
                parent,
                token,
            })
        }
        fn args(&self) -> Value {
            json!({"request_token":self.token,"operation_id":"say-1","action":"say","text":"你好\n/stop; $(touch /tmp/do-not-run)"})
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    #[tokio::test]
    async fn queued_actions_bind_origin_deduplicate_and_keep_literal_text() -> Result<()> {
        let f = Fixture::new()?;
        let args = f.args();
        let bridge = f.bridge.clone();
        let a = args.clone();
        let running = tokio::spawn(async move { call(&bridge, "teacher_speak", &a).await });
        let child = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(j) = f.bridge.store.jobs("queued")?.first() {
                    break Ok::<_, anyhow::Error>(j.clone());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(child.key, f.parent.key);
        assert_eq!(child.message_id, f.parent.message_id);
        assert_eq!(
            child.text,
            format!("/speak {}", args["text"].as_str().unwrap())
        );
        f.bridge.store.status(&child.id, "running")?;
        f.bridge
            .store
            .finish(&child.id, "已通过 Mac mini 连接的喇叭播报。")?;
        assert_eq!(running.await??["execution"], "completed");
        assert!(
            f.bridge.store.jobs("replying")?.is_empty(),
            "tool text must not create duplicate Feishu replies"
        );
        assert_eq!(
            call(&f.bridge, "teacher_speak", &args).await?["task_id"],
            child.id
        );
        assert!(f.bridge.store.jobs("queued")?.is_empty());
        let mut changed = args.clone();
        changed["text"] = json!("另一句话");
        assert!(
            call(&f.bridge, "teacher_speak", &changed)
                .await
                .unwrap_err()
                .to_string()
                .contains("不同操作")
        );
        f.bridge.store.finish(&f.parent.id, "finished")?;
        assert!(call(&f.bridge, "teacher_speak", &args).await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn ask_user_question_returns_the_answer_to_the_same_operation() -> Result<()> {
        let f = Fixture::new()?;
        let args =
            json!({"request_token":f.token,"operation_id":"question-1","question":"几点出发？"});
        let bridge = f.bridge.clone();
        let request = args.clone();
        let pending =
            tokio::spawn(async move { call(&bridge, "teacher_ask_user_question", &request).await });
        let child = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(child) = f.bridge.store.jobs("queued")?.into_iter().next() {
                    break Ok::<_, anyhow::Error>(child);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert!(crate::voice::is_question(&child));
        assert_eq!(child.key, f.parent.key);
        f.bridge.store.finish(
            &child.id,
            &json!({"answer":"/stop 是我要说的话"}).to_string(),
        )?;
        let result = pending.await??;
        assert_eq!(result["answer"], "/stop 是我要说的话");
        assert_eq!(result["execution"], "completed");
        assert_eq!(
            call(&f.bridge, "teacher_ask_user_question", &args).await?,
            result
        );
        assert!(f.bridge.store.jobs("queued")?.is_empty());
        assert!(f.bridge.store.jobs("replying")?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn queries_are_scoped_and_expired_or_unlisted_origins_are_rejected() -> Result<()> {
        let f = Fixture::new()?;
        let other = Job {
            id: "other-task".into(),
            key: "other-scope".into(),
            text: "private-other-task".into(),
            ..f.parent.clone()
        };
        f.bridge.store.insert(&other)?;
        let result = call(
            &f.bridge,
            "teacher_query",
            &json!({"request_token":f.token,"kind":"tasks"}),
        )
        .await?;
        assert!(!result.to_string().contains("private-other-task"));
        assert!(
            call(
                &f.bridge,
                "teacher_query",
                &json!({"request_token":f.token,"kind":"task","task_id":"other-task"})
            )
            .await
            .is_err()
        );
        assert!(
            call(
                &f.bridge,
                "teacher_query",
                &json!({"request_token":"forged","kind":"status"})
            )
            .await
            .is_err()
        );
        let bad = Job {
            id: "unlisted".into(),
            key: json!([f.bridge.cfg.workspace, "ou_intruder", "oc_chat", "root"]).to_string(),
            ..f.parent.clone()
        };
        f.bridge.store.insert(&bad)?;
        f.bridge.store.status(&bad.id, "running")?;
        let token = f.bridge.store.builtin_context(&bad.id)?;
        assert!(origin(&f.bridge, &token).is_err());
        f.bridge.store.revoke_builtin_context(&f.token)?;
        assert!(origin(&f.bridge, &f.token).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn tools_validate_parameters_and_never_expose_approval_or_session_control() -> Result<()>
    {
        let f = Fixture::new()?;
        for (name, extra, expected) in [
            ("teacher_camera", json!({"action":"photo"}), "/photo"),
            ("teacher_reframe", json!({}), "/reframe"),
            ("teacher_proxy", json!({"action":"status"}), "/proxy status"),
            (
                "teacher_proxy",
                json!({"action":"list","country":"JP"}),
                "/proxy list JP",
            ),
            (
                "teacher_proxy",
                json!({"action":"test","country":"日本"}),
                "/proxy test 日本",
            ),
            (
                "teacher_proxy",
                json!({"action":"auto","country":"香港"}),
                "/proxy auto 香港",
            ),
            (
                "teacher_proxy",
                json!({"action":"set","node":"HK-1"}),
                "/proxy set HK-1",
            ),
            (
                "teacher_download",
                json!({"action":"start","url":"https://github.com/a/b.tar.gz","proxy":"on","connections":16}),
                "/download https://github.com/a/b.tar.gz --proxy -x 16",
            ),
            (
                "teacher_download",
                json!({"action":"list"}),
                "/download list",
            ),
            (
                "teacher_download",
                json!({"action":"search","query":"Pirates Caribbean 2017"}),
                "/download search Pirates Caribbean 2017",
            ),
            (
                "teacher_download",
                json!({"action":"subtitles"}),
                "/download subs",
            ),
            (
                "teacher_download",
                json!({"action":"subtitles","sub_dir":"tv"}),
                "/download subs tv",
            ),
            (
                "teacher_download",
                json!({"action":"tidy"}),
                "/download tidy",
            ),
            (
                "teacher_download",
                json!({"action":"cancel","task_id":"dl-12345678"}),
                "/download cancel dl-12345678",
            ),
            (
                "teacher_download",
                json!({"action":"pause","task_id":"dl-12345678"}),
                "/download pause dl-12345678",
            ),
            (
                "teacher_download",
                json!({"action":"resume"}),
                "/download resume all",
            ),
            (
                "teacher_download",
                json!({"action":"resume","task_id":"dl-12345678"}),
                "/download resume dl-12345678",
            ),
            (
                "teacher_camera",
                json!({"action":"video","seconds":30}),
                "/video 30",
            ),
            (
                "teacher_posture",
                json!({"action":"start","interval_seconds":45}),
                "/posture start 45",
            ),
            ("teacher_posture", json!({"action":"stop"}), "/posture stop"),
            ("teacher_posture", json!({"action":"check"}), "/posture"),
            ("teacher_speak", json!({"action":"stop"}), "/speak stop"),
            (
                "teacher_notice",
                json!({"action":"cancel","notice_id":"notice-123"}),
                "/notify cancel notice-123",
            ),
            (
                "teacher_memory",
                json!({"action":"save","label":"饮食","value":"无糖"}),
                r#"/memory save ["饮食","无糖"]"#,
            ),
        ] {
            let mut args = extra;
            args["request_token"] = json!(f.token);
            args["operation_id"] = json!("operation");
            validate(name, &args)?;
            assert_eq!(command(&f.bridge, name, &args).await?, expected);
        }
        for (name, extra) in [
            ("teacher_camera", json!({"action":"video","seconds":31})),
            ("teacher_camera", json!({"action":"video","seconds":1.5})),
            (
                "teacher_posture",
                json!({"action":"start","interval_seconds":29}),
            ),
            (
                "teacher_speak",
                json!({"action":"say","text":"字".repeat(501)}),
            ),
            (
                "teacher_speak",
                json!({"action":"say","text":"hello","chat_id":"other"}),
            ),
            (
                "teacher_notice",
                json!({"action":"send","text":"a".repeat(2001)}),
            ),
            ("teacher_query", json!({"kind":"approve"})),
        ] {
            let mut args = extra;
            args["request_token"] = json!(f.token);
            if name != "teacher_query" {
                args["operation_id"] = json!("op");
            }
            assert!(validate(name, &args).is_err());
        }
        assert!(
            command(
                &f.bridge,
                "teacher_notice",
                &json!({"action":"cancel","notice_id":"x\n/approve y"})
            )
            .await
            .is_err()
        );
        for args in [
            json!({"action":"set"}),
            json!({"action":"status","country":"JP"}),
            json!({"action":"test","node":"HK-1"}),
            json!({"action":"set","node":"HK-1\n/stop"}),
        ] {
            assert!(command(&f.bridge, "teacher_proxy", &args).await.is_err());
        }
        assert_eq!(tools().as_array().unwrap().len(), 13);
        let music = json!({"action":"find","parameter":"周杰伦 晴天"});
        assert_eq!(
            command(&f.bridge, "teacher_music", &music).await?,
            "/music find 周杰伦 晴天"
        );
        assert!(!tools().to_string().contains("teacher_approve"));
        let config = mcp_acp(&f.bridge.cfg)?;
        assert!(!config.to_string().contains(&f.bridge.cfg.app_secret));
        Ok(())
    }
    #[tokio::test]
    async fn file_tool_deduplicates_and_reports_upload_separately_from_delivery() -> Result<()> {
        attachment_tool("teacher_file").await
    }
    #[tokio::test]
    async fn image_tool_deduplicates_and_reports_upload_separately_from_delivery() -> Result<()> {
        attachment_tool("teacher_image").await
    }
    async fn attachment_tool(tool: &str) -> Result<()> {
        let f = Fixture::new()?;
        let args = json!({"request_token":f.token,"operation_id":"file-1","path":"成果/report 1.pdf","file_name":"中文报告.pdf"});
        validate(tool, &args)?;
        let text = command(&f.bridge, tool, &args).await?;
        let request = crate::files::parse(&text)?;
        assert_eq!(request.path, "成果/report 1.pdf");
        assert_eq!(request.image, tool == "teacher_image");
        let j = operation_job(&f.parent, "file-1", text);
        f.bridge.store.insert(&j)?;
        f.bridge.store.finish_output(&j.id, "file_attachment", &json!({"msg_type":"file","content":{"file_key":"private-upload-key"},"file_name":"中文报告.pdf","size":123}))?;
        let result = call(&f.bridge, tool, &args).await?;
        assert_eq!(result["file_delivery"], "pending");
        assert_eq!(result["file_name"], "中文报告.pdf");
        assert!(!result.to_string().contains("private-upload-key"));
        f.bridge.store.status(&j.id, "done")?;
        let sent = call(&f.bridge, tool, &args).await?;
        assert_eq!(sent["task_id"], j.id);
        assert_eq!(sent["file_delivery"], "sent");
        let mut changed = args.clone();
        changed["path"] = json!("another.txt");
        assert!(call(&f.bridge, tool, &changed).await.is_err());
        let mut forged = args.clone();
        forged["chat_id"] = json!("other-chat");
        assert!(validate(tool, &forged).is_err());
        f.bridge.store.finish(&f.parent.id, "finished")?;
        assert!(call(&f.bridge, tool, &args).await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn media_status_does_not_claim_delivery_or_visual_inspection() -> Result<()> {
        let f = Fixture::new()?;
        let args = json!({"request_token":f.token,"operation_id":"photo-1","action":"photo"});
        let j = operation_job(&f.parent, "photo-1", "/photo".into());
        f.bridge.store.insert(&j)?;
        f.bridge.store.finish_output(
            &j.id,
            "camera_media",
            &json!({"msg_type":"image","content":{"image_key":"img_uploaded"}}),
        )?;
        let result = call(&f.bridge, "teacher_camera", &args).await?;
        assert_eq!(result["media_delivery"], "pending");
        assert!(!result.to_string().contains("img_uploaded"));
        f.bridge.store.status(&j.id, "done")?;
        assert_eq!(
            call(&f.bridge, "teacher_camera", &args).await?["media_delivery"],
            "sent"
        );
        assert!(f.bridge.store.jobs("queued")?.is_empty());
        Ok(())
    }
    #[tokio::test]
    async fn notice_tool_preserves_reserved_words_and_uses_owned_queue() -> Result<()> {
        let f = Fixture::new()?;
        let tablet = crate::tablet::Gateway::open(f.bridge.cfg.clone())?;
        let db = rusqlite::Connection::open(f.dir.join("tablet/teacher-devices-v1.sqlite3"))?;
        db.execute(
            "INSERT INTO devices(id,name,token) VALUES ('tablet-1','test','fake-test-token')",
            [],
        )?;
        let b = Bridge {
            cfg: f.bridge.cfg.clone(),
            store: f.bridge.store.clone(),
            feishu: f.bridge.feishu.clone(),
            agents: f.bridge.agents.clone(),
            tablet: Some(tablet),
        };
        let args = json!({"action":"send","text":"list\n/stop"});
        let cmd = command(&b, "teacher_notice", &args).await?;
        assert_eq!(cmd, "/notify send --device tablet-1 list\n/stop");
        let j = operation_job(&f.parent, "notice-1", cmd);
        let result = b.command(&j, Some(&f.parent)).await?;
        assert!(result.contains("等待平板确认送达"));
        let mut query = f.parent.clone();
        query.text = "/notify list".into();
        let listing = b.command(&query, Some(&f.parent)).await?;
        assert!(listing.contains("list"));
        query.key = json!([b.cfg.workspace, "ou_other", "oc_chat", "root"]).to_string();
        assert!(!b.command(&query, Some(&query)).await?.contains("notice-"));
        Ok(())
    }
    #[tokio::test]
    async fn loopback_endpoint_authenticates_and_queries_current_context() -> Result<()> {
        let f = Fixture::new()?;
        let server = Server::bind(f.bridge.clone()).await?;
        let url = format!("http://{}/rpc", server.listener.local_addr()?);
        let task = tokio::spawn(server.serve());
        let request =
            json!({"name":"teacher_query","arguments":{"request_token":f.token,"kind":"status"}});
        let http = reqwest::Client::builder().no_proxy().build()?;
        assert_eq!(
            http.post(&url).json(&request).send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let result = remote_call(&f.dir, &request).await?;
        assert_eq!(result["isError"], false);
        assert!(result.to_string().contains("执行中：true"));
        let mode = std::fs::metadata(f.dir.join("builtin/endpoint.json"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        task.abort();
        let _ = task.await;
        Ok(())
    }
}
