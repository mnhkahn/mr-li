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

- `src/download.rs` 与 `src/download/rpc.rs`：常驻 aria2 RPC 守护进程下载（仅绑 127.0.0.1 + 随机密钥，mr-li 重启后从 `<data_dir>/downloads.db` 恢复任务与完成通知）。命令保持精简：`start/list/status/pause/resume/cancel`（`pause`/`resume`/`cancel` 支持 `all`）与 `search <关键词>`（内置斜杠命令 `/search <关键词>` 及别名 `/torrents` 为等价入口，基于 torrentGalaxy JSON 接口 `/get-posts/order:-se:keywords:<q>/?format=json` 与 TheRarBg 开发者 JSON API `/api/v1/search/` 并行聚合搜索磁力链接（弱依赖：任一站点成功即视为成功，仅双站均失败时报错；按 infohash 去重并按做种数降序排序，支持 IMDb ID 查询、可选 `MR_LI_THERARBG_API_KEY`，外网走 Clash 代理；`teacher_download` 的 `search` action 与其同步）），`teacher_download` 与其同步；下载根目录与 `/downloads` 入口不变，`/downloads` 同时提供 HTML 列表、HTTP Range 与只读 WebDAV（支持访达挂载）。飞书直接发送 `.torrent` 文件（含 `post` 富文本中附带的种子文件）会被 `parse_job` 转成 `/download --feishu-file`，经 `aria2.addTorrent` 下载种子内容，种子原件缓存在 `<data_dir>/torrents/` 供重启/重试使用；非种子文件回复提示而不入模型队列。aria2 RPC 端口不可绑到公网。
- `src/jellyfin.rs` 与 `scripts/jellyfin.sh`：可选原生 macOS 家庭影院（Jellyfin）集成；`MR_LI_JELLYFIN_ENABLED=true` 时由 `scripts/service.sh` / `scripts/boot-start.sh` 纳入 `launchd` 托管，下载完成自动触发媒体库刷新并在 `/downloads` 与通知中提供影院入口，飞书支持 `/cinema [status|refresh|recent]`。
- `src/tv.rs` 与 `hardware/xgimi-launcher/`：极米投影仪超轻量原生 Android TV 桌面（`com.mrli.launcher`，约 45 KB，纯 Java + Android SDK 零第三方库，接入 `https://www.cyeam.com/bing` 自适应亮暗壁纸、半透明玻璃卡片、全宽铺满、按启动次数自动排序、原地抽屉式展开全部应用与设置、无缩放动画、RGB_565 4MB 海报缓存、分区 diff 更新与后台异步加载）。服务端提供 `/tv/api/home`（HA 15s + 影院 5min 内存缓存）、`/tv/api/refresh`、`/tv/api/action`（含一键「观影模式」关灯+关窗帘）、`/tv/api/play`（Jellyfin Sessions `PlayNow`）、`/tv/api/poster/{id}`（分级白名单代理 200×300 WebP 缩略图）与 `/tv/api/wallpaper`（6h 缓存代理 Bing 壁纸）；默认静默过滤 `MR_LI_TV_MAX_RATING=PG-13`（含 `TV-14`）、`MR_LI_TV_ALLOW_UNRATED=true`（无条件屏蔽 R/NC-17/TV-MA/15+/16+/18+/显式 Unrated/恐怖/成人题材，页面不展示分级文案），不展示下载进度。构建：`hardware/xgimi-launcher/build.sh`；无线推送安装：`hardware/xgimi-launcher/install.sh [--host IP]`；单元测试：`cargo test tv::tests`。
- `scripts/xgimi-push-apk.py` 与 `scripts/test-xgimi-push-apk.py`：极米投影仪局域网推送安装/启动 APK（无需 U 盘、无需开 ADB；纯标准库，macOS 请直接用系统 `/usr/bin/python3` 运行，避免第三方 Homebrew Python 被本地网络隐私权限拦截）。命令：`discover`、`list [--host IP] [--user-only]`、`install <apk路径或URL> [--host IP] [--package 包名] [--url 下载URL] [--launch]`、`launch <包名> [--host IP]`。原理（源自官方 `com.xgimi.zhushou` APK）：`action=30200` JSON 发 UDP `16750`，`customPlay.playlist[]` 里放 `{mimetype: ".apk", packagename, url, title, issearch: false}`，投影仪自行通过 HTTP 拉取 APK 安装并回调 UDP `16751`（`30234` 下载进度、`30231/30232` `installInfo.stat=1` 成功）；已装应用列表查 `http://<IP>:16741/data/data/com.xgimi.vcontrol/app_appDatas/list`（URL 编码 JSON）；启动应用发 `action=20000`、`controlCmd={mode:7,type:1,delayTime:0,data:包名}`。**注意：安装指令只发一次（8 秒无回调最多补发一次），切勿并发连发多条，否则投影仪并发下载同一文件会互相冲突卡死**；DLNA（1600）只能投音视频，不能传 APK。单元测试：`/usr/bin/python3 scripts/test-xgimi-push-apk.py`。
- `src/home_assistant.rs`：Home Assistant API 封装与设备控制
- `src/camera/`、`src/posture.rs`、`src/bin/pose.rs`：摄像头与坐姿检测
- `src/voice.rs`、`src/speech.rs`、`scripts/local-voice.*`：本地语音识别与 TTS 播报
- `src/feishu.rs`、`src/wechat.rs`、`src/inbox.rs`：飞书 / 微信消息通道与收件箱
- `hardware/`：Kindle、ESP32 等硬件端配套脚本与配置
