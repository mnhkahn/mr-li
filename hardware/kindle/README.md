# Kindle 家庭中控客户端（KUAL / WebLaunch）

本目录保存越狱 Kindle 上的 KUAL 插件（`WebLaunch`）与一键安装脚本，配合服务端 [src/kindle.rs](../../src/kindle.rs) 提供全屏 E-Ink 家庭中控面板。

## 目录结构

- `install.sh`：一键同步到 USB 挂载的 `/Volumes/Kindle/extensions/WebLaunch/`
- `WebLaunch/menu.json`：KUAL 菜单项（启动中控 / 恢复阅读模式）
- `WebLaunch/url.txt`：服务端地址（默认 `http://192.168.1.12:18081/kindle`）
- `WebLaunch/bin/start.sh`：启动前自检 Wi-Fi 与服务连通性、写 `debug.log`、拉起本地电量/退出助手、保持系统原生锁屏与休眠（允许合盖/短按电源键直接进入锁屏休眠）、规避 KUAL 退出竞态启动全屏中控
- `WebLaunch/bin/index.html`：启动过渡页与自检报错展示（失败时 5 秒自动重试，支持现场修改地址）
- `WebLaunch/bin/helper.sh` + `handle.sh`：基于 POSIX `mkfifo` + `nc` 的 0% CPU 待机本地服务（`127.0.0.1:18999`），提供 Kindle 实时电量/充电状态（`/batt.js`）与干净退出（`/exit`）
- `WebLaunch/bin/screensaver.sh`：自定义锁屏壁纸管理脚本，支持本地应用与 `sync` 模式（通过 Wi-Fi 从 `mr-li` 服务端 `/kindle/api/wallpapers.txt` 校验版本并下载最新壁纸，含每日自动更新的 Bing 灰度壁纸），复制到 `/var/tmp/mrli_screensavers` 后以只读无侵入方式 `mount -o bind` 到 `/usr/share/blanket/screensaver`（不改系统分区、不阻塞 USB 挂载，每次锁屏自动轮播）
- `WebLaunch/screensavers/`：Kindle PW3 专用自定义锁屏壁纸目录
- 夜间休眠守护 `night_sleep.sh` 已移除（改用系统原生合盖/短按电源键锁屏休眠）；`install.sh` 会清理设备上的旧脚本，`start.sh`/`restore.sh` 启动时会清理所有残留的 `night_sleep` 进程并恢复 `preventScreenSaver 0`
- `WebLaunch/bin/restore.sh`：停止中控与夜间休眠守护，恢复正常阅读/休眠模式

## 安装与更新

将 Kindle 通过 USB 连接到 Mac，待 `/Volumes/Kindle` 挂载后执行：

```bash
hardware/kindle/install.sh
```

如需指定自定义地址：

```bash
hardware/kindle/install.sh /Volumes/Kindle http://192.168.1.12:18081/kindle
```

安装完成后在访达推出 Kindle，拔线并在 KUAL 中点击 **HA Dashboard (Fullscreen)**。
