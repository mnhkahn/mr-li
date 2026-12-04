# ESP32 硬件接入

智能台灯的 ESP32 固件、接线图、配网工具、USB MCP 适配器和 Home Assistant 包在 ESP32 Toolbox 维护。从那里构建或更新板子的固件。 [固件与接线](https://github.com/mnhkahn/esp32-toolbox/tree/main/firmware/desk-lamp)

麦克风输入通过局域网 HTTP 连接板子。原位置 `hardware/esp32/.local/` 可继续保存本机的连接文件。新接入也可以把连接文件放在 `.data/esp32/connection.json`，在 Mr-li 的 `.env` 中把 `MR_LI_VOICE_ESP32_CONFIG` 设为该文件的绝对路径，再从仓库根目录运行 `scripts/run.sh voice-check`。

升级时选择原板型的固件并保留 NVS。已配置设备的 token 和地址可继续沿用。使用 USB MCP 时，把 MCP 客户端里的脚本和 Python 路径改为 Toolbox 的 `firmware/desk-lamp` 下的对应文件。 [已有设备接入](https://github.com/mnhkahn/esp32-toolbox/tree/main/firmware/desk-lamp#从原-mr-li-接入)

ESP32-S3 配好 MQTT 后会向 Home Assistant 自动注册四个设备。台灯支持开关和灯效，窗帘支持打开、关闭和停止，投影开机提供开机按钮，麦克风显示当前状态和最近的唤醒事件。Mr-li 通过已有的 HA 连接调用灯、窗帘和投影。桥接自动寻找名称含“台灯”或实体 ID 含 `desk_lamp` 且提供阅读、音乐律动两种效果的灯。多盏灯或自定义名称时，在 `.env` 中用 `MR_LI_DESK_LAMP_ENTITY` 指定实际的 `light.*`。

Mr-li 桥接从 2026 年 11 月 30 日起，每晚北京时间 22:00 切到暖白阅读灯。如果桥接在当晚 22:00 后重启，会补执行当晚的任务。Mac 进入勿扰或睡眠专注时关灯。专注期间错过的阅读灯在退出后保持关闭。可在 `/cron list` 查看定时安排。

使用 Mr-li 本地播放器或配置的音乐 App 播放音乐时，桥接自动切到音乐律动。对 ESP32 说“你好小李”唤醒或进入录音（板载蓝灯/绿灯）期间，桥接同样会自动切到音乐律动（模式 5），唤醒或录音结束后恢复原来的灯效。灯环用板载麦克风采集扬声器的声音，按七个频段显示强弱。暂停或播放结束后恢复原来的灯效。如果期间到了 22:00，则恢复阅读灯。勿扰和睡眠专注期间保持熄灯。

将台灯和场景公开给中文 Assist 后，可以说“打开台灯”“关闭台灯”或使用场景别名“打开音乐律动”。对 ESP32 麦克风说“你好小李”，等主机回应后，再说“把台灯切到阅读模式”。ESP32 在板上识别唤醒词，直接通知 Mr-li 并提供本轮录音。Home Assistant 离线时仍可唤醒 Agent，涉及 HA 设备的指令需要 HA 在线。音乐播放期间手动改灯效或关灯，当前一轮播放会保留这次选择。安装步骤见 [Toolbox 台灯接入说明](https://github.com/mnhkahn/esp32-toolbox/tree/main/firmware/desk-lamp#home-assistant-自动发现与语音控制)。
