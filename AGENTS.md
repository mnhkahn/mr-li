# AGENTS.md

本文件为在 `mr-li` 仓库协作的 AI Agent 提供快速导航与关键约定。

## 项目概览

`mr-li` 是基于 Rust（Axum）的个人家庭助手与智能家居控制服务，集成飞书/微信通道、本地语音唤醒与播报、Home Assistant 控制、摄像头/坐姿提醒、音乐控制以及越狱 Kindle 墨水屏家庭中控。

## Kindle 家庭中控（HA 智能设备控制面板）

当用户提到 **Kindle 电量、锁屏/屏保、无法休眠、家庭中控页面、HA 控制面板** 时，优先检查以下位置：

- **服务端与前端页面**：[src/kindle.rs](src/kindle.rs)
  - 路由：`/kindle`（HTML 页面）、`/kindle/api/state`、`/kindle/api/refresh`、`/kindle/api/action`、`/kindle/api/wallpapers.txt`、`/kindle/api/wallpapers/{name}`
  - 面向墨水屏与旧版 Kindle Mesquite/WebKit（ES5 JS、table 布局、无动画、字段级 DOM diff）
  - 低频短轮询（15 分钟 + 北京时间 `00:00–08:00` 静默时段）+ 唤醒后自动同步（`focus` / `visibilitychange`）
  - 动态壁纸：服务端自动拉取 **Bing 每日一图** 并转成 PW3 `1072×1448` 8-bit 灰度 PNG（存 `.data/kindle/wallpapers/00_bing_daily.png`），同时合并 `hardware/kindle/WebLaunch/screensavers/` 与 `MR_LI_KINDLE_WALLPAPERS_DIR`；`wallpaper_version` 变化时前端通知 Kindle 本地 `127.0.0.1:18999/sync-ss` 自动走 Wi-Fi 下载并热更新锁屏壁纸
  - 单元测试：`cargo test kindle`
- **Kindle 端 KUAL 插件与脚本**：[hardware/kindle/](hardware/kindle/README.md)
  - `hardware/kindle/install.sh`：一键同步到 USB 挂载的 `/Volumes/Kindle/extensions/WebLaunch/`
  - `hardware/kindle/WebLaunch/bin/start.sh`：启动全屏中控（`com.mrli.dashboard`），关闭前光与蓝牙，**保持 `preventScreenSaver 0`** 以允许原生合盖/短按电源键锁屏休眠
  - `hardware/kindle/WebLaunch/bin/helper.sh` + `handle.sh`：本地 `127.0.0.1:18999` 零 CPU 助手，提供 Kindle 电量（`/batt.js`）与退出回到书架（`/exit`）
  - `hardware/kindle/WebLaunch/bin/screensaver.sh` + `WebLaunch/screensavers/`：自定义锁屏壁纸（PW3 1072×1448 8-bit 灰度 PNG），通过 `/var/tmp/mrli_screensavers` bind-mount 到 `/usr/share/blanket/screensaver`，不动根分区、不阻塞 USB，支持每次锁屏轮播
  - `hardware/kindle/WebLaunch/bin/restore.sh`：停止中控并恢复正常阅读/休眠模式
- **已知注意事项**：
  - **禁止开启 `preventScreenSaver 1` 或恢复夜间休眠守护 `night_sleep.sh`**（已删除，`install.sh` 会清理设备上的旧文件，`start.sh`/`restore.sh`/退出时会按进程名清理所有残留实例），否则会屏蔽 Kindle 的合盖磁吸休眠与短按电源键锁屏，导致白天持续唤醒、电量大幅下降。

## 其他常用目录

- `src/download.rs` 与 `src/download/rpc.rs`：常驻 aria2 RPC 守护进程下载（仅绑 127.0.0.1 + 随机密钥，mr-li 重启后从 `<data_dir>/downloads.db` 恢复任务与完成通知）。命令保持精简：`start/list/status/pause/resume/cancel`（`pause`/`resume`/`cancel` 支持 `all`），`teacher_download` 与其同步；下载根目录与 `/downloads` 入口不变，`/downloads` 同时提供 HTML 列表、HTTP Range 与只读 WebDAV（支持访达挂载）。飞书直接发送 `.torrent` 文件会被 `parse_job` 转成 `/download --feishu-file`，经 `aria2.addTorrent` 下载种子内容，种子原件缓存在 `<data_dir>/torrents/` 供重启/重试使用；非种子文件回复提示而不入模型队列。aria2 RPC 端口不可绑到公网。
- `src/home_assistant.rs`：Home Assistant API 封装与设备控制
- `src/camera/`、`src/posture.rs`、`src/bin/pose.rs`：摄像头与坐姿检测
- `src/voice.rs`、`src/speech.rs`、`scripts/local-voice.*`：本地语音识别与 TTS 播报
- `src/feishu.rs`、`src/wechat.rs`、`src/inbox.rs`：飞书 / 微信消息通道与收件箱
- `hardware/`：Kindle、ESP32 等硬件端配套脚本与配置
