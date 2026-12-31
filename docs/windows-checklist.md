# Windows 验证清单（0.3，Rust 版）

自动测试（`cargo test --workspace`：协议 golden 向量、与 C# 0.2.4 的逐字节对照、模拟对称型 NAT 的打洞、假路由器上的 UPnP、
真 ffmpeg / 真 mpv / 真信令服务器的全栈测试、真显示器上的采集）跑通之后，下面是要在真机和真网络上看的部分，按顺序执行，每一步都写了预期结果。

环境：Windows 11 + RTX 4090 + AW3225QF（4K HDR），`HdrCast-<版本>.zip` 解压到任意目录（解压出的文件夹就叫 `HdrCast\`，不带版本号）。

> **2026-10-13 在主播这台机器上已经实测过的**（同一台电脑上开两个互相隔离的实例 + 本机信令服务器，见文末"单机回环"）：
> 第 1–4 步（工具、显示器列表、selftest、采集落盘，均与 0.2.4 的 exe 对比过）、第 6–7 步的出画面与统计（1080p SDR 和 4K HDR 两条链路、
> mpv HDR 直通）、第 9 步远程控制的请求 / 允许 / 收回和键鼠事件转发。**还没测的**：真实路由器上的 UPnP 转发、防火墙 **放行…**（要 UAC）、
> 跨网络的朋友（第 5 步后半）、长时间 4K60（第 8 步）。
> **2026-10-19（0.3.1）同样用单机回环实测过**第 9 步的：在线列表与设备码、请求 → 总是允许 → 按需开始采集（点连接到连上约 1.3 s）、20 s 无人自动停、
> "我的电脑"不弹窗直接连上并自动获得控制（模拟注入）、看的过程中放宽规则 10 s 内生效、断开后一分钟连不回、禁止 / 拒绝 / 两分钟内不再问、
> 有请求时开始直播自动放行、停止后回到在线。没测的：0.3.0 的 exe 当观众（只在代码层面测过不带签名的加入）、跨网络。

## 0. 准备

- [ ] Windows HDR 已打开（`Win + Alt + B`，或 设置 → 显示 → 使用 HDR）。
- [ ] **工具**：发行包的 `tools\` 里已带 BtbN 的 ffmpeg win64-gpl（含 nvenc/amf/qsv、libsrt）和 zhongfly 的 mpv（含 libsrt），版本见 `tools\README.txt`。
  用 `--no-tools` 打的小包才需要双击 `scripts\get-tools.cmd`：它下载到 `HdrCast\tools\`，装完自己验证 srt 支持并列出可用编码器。`get-tools.cmd force` 强制重下。
- [ ] 界面用系统自带的 WebView2（Windows 11 自带；Windows 10 没有的话装 "WebView2 Runtime"）。
- [ ] 信令服务器在线（已部署在腾讯云）：浏览器打开 <http://101.43.23.94:18650/v1/health> 显示 `{"ok":true,"v":1}`。
- 命令行模式的注意点：`HdrCast.exe` 是窗口程序，在交互式终端里直接敲 `HdrCast.exe list-outputs` 时终端不会等它结束（输出会和提示符混在一起）。
  用 `HdrCast.exe list-outputs | more`，或者用下面的两个脚本。

## 1. `scripts\check-tools.cmd`

双击运行。预期：

```
app       : ...\HdrCast.exe
ffmpeg    path/version
srt       : yes (libsrt)
hevc_nvenc: listed, test encode 8-bit=ok 10-bit=ok
hevc_amf  : listed, FAIL                                   ← 没有 AMD 卡，FAIL 正常
hevc_qsv  : listed, FAIL                                   ← 没有 Intel 核显，FAIL 正常
mpv       version 0.40+ 或 git 日期，srt : yes
displays  list-outputs 的输出（见下一步）
```

`srt : NO` 说明下错了构建；`hevc_nvenc ... 10-bit=FAIL` 先更新 NVIDIA 驱动。

## 2. `HdrCast.exe list-outputs | more`

预期每个显示器一行，例如：

```
idx  device         name                      size        pos          hz     hdr  colorspace  bits  maxnit  maxffl  minnit  adapter
0    \\.\DISPLAY2   AW3225QF                  3840x2160   0,0          239.99 on   12          10    500     ...
1    \\.\DISPLAY1   DELL AW2523HF             1920x1080   3840,0       360    off  8           8     ...
```

- [ ] HDR 显示器那一行 `hdr = on`（`colorspace = 12` 即 DXGI `RGB_FULL_G2084_NONE_P2020`）。关掉 Windows HDR 再跑一次应变成 `off`。
- [ ] `--json` 也能输出同样内容。应用里 **开播 → 显示器** 的卡片就是它（HDR 的带 `HDR` 徽标）。

## 3. `HdrCast.exe capture --selftest | more`

不需要显示器，只跑 compute shader，把 GPU 的结果和参考实现逐个比对，末尾打印 PASS / FAIL。
预期退出码 0、每行 `ok`。参考值（sdr-white 80，limited range 10 bit，程序内允许 ±2）：

| scRGB 输入 | 亮度 | 期望 Y10 |
|---|---|---|
| 0.0 | 0 nit | 64 |
| 0.5 | 40 nit | 431 |
| 1.0 | 80 nit | 490 |
| 2.5 | 200 nit | 571 |
| 12.5 | 1000 nit | 723 |
| 125 | 10000 nit | 940（限幅） |

- [ ] 中性灰的 Cb/Cr ≈ 512。
- [ ] 0.3.3 起 PASS 前多两行 `zero copy: the shader writing the encoder's p010 surface gives the same frame`（nv12 一行同样）：零拷贝写 NVENC 纹理的
      shader 和读回内存的结果逐字节相同（design.md §2.8）。显卡或驱动做不了时这两行写 `zero copy: … not checked on this GPU (原因)`，不算失败。

## 4. `scripts\dump-check.cmd`

先用记事本把脚本开头的 `OUTPUT` 改成第 2 步的索引，`SIZE` 改成该显示器的原生分辨率（如 `3840x2160`）。运行后在 `scripts\dump\` 生成：

- [ ] `frames.p010` 大小 = W×H×3 字节 × 帧数（4K：24 883 200 B/帧 × 30 fps × 3 s ≈ 2.2 GB；嫌大就先用 `SIZE=1920x1080` 测）。
- [ ] 终端打印 `YMIN/YAVG/YMAX`：普通桌面（白色窗口）`YMAX ≈ 490`，屏幕上有 HDR 内容时才会 > 500；`YMIN` 接近 64。若 `YMAX` 总是 940 或全部相同 → 转换错了。
- [ ] `frame1-pq-raw.png`：整体发灰、发平——**正常**，这是 PQ 编码直接当 sRGB 看的效果。
- [ ] `frame1-sdr-tonemapped.png`：看起来就是你的桌面，颜色不偏，鼠标指针在正确位置。
- [ ] 把 `FORMAT` 改成 `nv12` 再跑一次（可先关闭 Windows HDR），`frame1-sdr.png` 应同样正确。
- [ ] 结束后删掉 `scripts\dump\frames.*`。

## 5. 建组、加入、打洞

先在两台自己的电脑上测（同一局域网即可），再测外网。

- [ ] 第一次打开 `HdrCast.exe` 是欢迎页 → **新建群组** → 填组名和名字 → 提示邀请已复制；粘贴出来是一行说明加一行 `hdrcast:…`（约 200 字符）。
      `%APPDATA%\HdrCast\group.json` 已生成。（从 0.2 升级的电脑直接进主界面，组还在。）
- [ ] 另一台电脑复制这条消息后打开 HdrCast：弹"剪贴板里有邀请码" → 加入… → 填名字 → 左下角显示组名。点"以后再说"的话，同一个邀请不应再问第二次。
- [ ] **开播 → 开始直播**：**日志** 页有 `[p2p] candidates: [2400:…]:NNNNN, 192.168.x.x:NNNNN`。IPv6 必须是**稳定地址**：
      PowerShell 里 `Get-NetIPAddress -AddressFamily IPv6 | ft IPAddress,PrefixOrigin,SuffixOrigin,AddressState`，
      日志里的地址那一行 SuffixOrigin 应为 **Link**（不是 Random = 临时地址）。
- [ ] 信令服务器的 UDP 18651 放行后，日志还有 `[p2p] public IPv4 mapping: …`（没有也不影响 IPv6）。
- [ ] **防火墙** 一栏（开播 → 观众，或 设置 → 网络）：新目录第一次打开是 `Only replies get in…` 加 **放行…** 按钮。
      第一次开播程序会问一次是否放行 → 放行 → Windows UAC 确认 → 变成 `Friends can reach this PC through Windows Firewall.`；
      Windows 防火墙高级设置的入站规则里多了 "HdrCast"（程序 = 这个 exe，UDP，所有配置文件）。
- [ ] 升级：托盘图标 → **Quit HdrCast**，把下一个版本的 zip 解压覆盖到同一个位置（`HdrCast\` 里的文件被替换）。
      再打开：**防火墙** 一栏直接是 `Friends can reach this PC…`，不再问；**设置** 里 **Start HdrCast when I sign in** 仍然打开。
- [ ] 开播几秒内日志有 `[p2p] router: UDP NNNNN forwarded to this PC (XG-100NE, internet address …:NNNNN)`；
      停止后有 `[p2p] router: forward of UDP NNNNN removed`（路由器 UPnP 页面里 HdrCast 那条也消失）。
      路由器关了 UPnP 时是 `could not forward UDP … no UPnP router answered`，面板说明 IPv4 没打开缺什么。
- [ ] 没有 IPv6 的朋友（对称型 NAT，例如江苏电信）点观看：主播日志 `connected via IPv4 …:端口 (a port their router picked for this PC …)`。
- [ ] 反过来让这位朋友开播、这边看（这边也要 **放行…**）：日志 `connected to … (a port the host's router picked …)`。
- [ ] **观看** 页 10 s 内出现主播 → **观看** → 面板 `Connected to …（IPv6 [2400:…]:NNNNN, ping N ms）` → mpv 出画面；
      主播的"正在观看"列表显示这位观众（IPv6 / ping / 延迟）。
- [ ] **外网**：笔记本连手机热点（确认 test-ipv6.com 有 IPv6），不改任何路由器设置，能连上。
- [ ] **新旧互通**：朋友还在用 0.2.4 的 `HdrCastReceiver.exe` 看这边的 0.3 开播，以及反过来，都能出画面（协议没变）。
- [ ] 关掉 mpv 窗口：约 10 s 内自动重连出画面（主播端日志会看到那位观众的 remux 子进程重启）。
- [ ] 主播 **停止**：观众显示 `The stream ended - waiting …`；再开播，观众自动重新接上。
- [ ] **同时观看人数** 设 1：第二个观众显示 `… is full`。
- [ ] 上行估算：码率 40、3 人、我的上行带宽 100 → 提示变红。
- [ ] 朋友（中国 / 澳洲）按 `README.md` 操作，地区预设按 `docs/network.zh-CN.md` §3；连不上时把面板原话和两边 test-ipv6.com 的结果记下来（**日志 → 复制**）。

## 6. 开播端：画面与统计

**开播** 页：选第 2 步那块显示器（卡片带 HDR，HDR 选"自动"）；编码器 NVENC，40 Mbps，60 fps，分辨率先选 1440p；声音开。开始直播后让一台观众连上。

- [ ] 任务管理器里 `HdrCast.exe` ×2（应用 + 采集引擎）+ 编码 `ffmpeg.exe` + 每位观众一个 remux `ffmpeg.exe`；几秒内面板开始刷新。
- [ ] 采集 ≈ 60 fps；桌面静止时"重复帧"增长是**正常的**（没有新帧就重发上一帧，保证恒定帧率）。
- [ ] 编码 ≈ 60 fps，speed ≈ 1.0×，丢帧不持续增长（开播头几秒编码器初始化时丢几十帧属正常）；GPU 转换耗时 4K 下 < 8 ms。
      码率在画面静止时远低于目标是正常的（桌面内容好压）。
- [ ] 点 **停止**：所有子进程都消失；直接关窗口也一样（先向观众和信令服务器告别，几秒后退出）。
- [ ] 任务管理器里结束编码 `ffmpeg.exe`：3 s 内自动重启，观众几秒内恢复，不需要重新点观看。

## 7. 观众端：画面

- [ ] 面板：硬解 `d3d11va`；下面一行 source 为 `bt.2020 / pq / …`；HDR 屏且 Windows HDR 已开时"丢帧"格下面显示 **HDR 直通**；
      缓冲在设定值附近波动；丢帧不持续增长。
- [ ] 画面亮度与主播一致：白色窗口不刺眼（80 nit 规范值），HDR 视频高光正常。发灰 → 观众端 Windows HDR 没开或输出选了 SDR。
- [ ] **全屏** 按钮可用，全屏时显示器 OSD 应显示 HDR 模式。
- [ ] SDR 屏（或把 Windows HDR 关掉）：输出选"SDR"，画面正常但高光被压缩，不应该发灰或过曝。
- [ ] 声音同步：主播播放一段有节奏的视频，观众端口型 / 节拍对得上（延迟约 3.5 s 是设计值）。
- [ ] 点 **停止**：mpv 进程消失，主播端这位观众离开。
- [ ] 设置 → 播放方式 选"ffmpeg 管道 → mpv"也能出画面（mpv 的 srt 支持坏掉时的备胎）。

## 8. 4K60 压力

- [ ] 分辨率"原生"（3840×2160）、80 Mbps、60 fps 推 10 分钟：采集稳定 60 fps，GPU 转换 < 8 ms，编码 speed ≥ 1.0×。
- [ ] 120 fps 档位：采集能到 120 说明 DXGI 帧率跟得上；否则退回 60。
- [ ] 两三位观众同时看时主播上行够不够："正在观看"上方的上行估算 vs 实际上行。

## 9. 随时连接与远程控制（0.3.1）

两台都是 0.3.1、在同一个组。"主播"不点开始直播。

- [ ] 主播的开播页顶部是"可被连接"和设备码；观众的观看页 10 s 内列出主播，标"在线"、同一个设备码，按钮是 **连接**。
- [ ] 观众点 **连接**：观众面板变成"等待同意"；主播弹出"某某想观看这台电脑"（带观众的设备码，和观众"设置 → 这台电脑"里显示的一致），
      侧边栏"开播"上有数字。**这时主播还没开始采集**（开播页没有面板，任务管理器里没有 ffmpeg）。
- [ ] 主播点 **总是允许**：开始采集，几秒内观众出画面；主播面板标题"按需分享中"；"谁可以连接"里多了观众那台电脑（观看：直接允许）。
- [ ] 观众点 **停止**：约 20 s 后主播停止采集（日志 `nobody is watching: stopping the stream`），回到"可被连接"。
- [ ] 主播在"谁可以连接"里把观众那台电脑的 **控制** 设成"自动获得"。观众再连接：主播那边**不弹任何东西**，观众连上即显示"你正在控制 …"，
      播放窗口里移动鼠标、点击、打字、滚轮都作用到主播的那块显示器上；主播的观众列表里带"控制中"。
- [ ] 观众点 **只看不控**：输入不再转发，按住的键在主播端不会卡住；**接管控制** 又恢复。
- [ ] 观众正在看时，主播把它的控制从"不允许"改成"自动获得"：10 s 内观众变成控制状态（不用重连）。
- [ ] 主播点观众旁边的 **断开**：观众 5 s 后显示"… did not let you in"，一分钟内连不回来。
- [ ] 主播把"组里其他人"的观看设成"询问我"，另一台没加规则的电脑来连接 → 弹出请求 → **拒绝**：对方显示"did not let you in"、不再重试；
      两分钟内再连直接被拒、不再弹。没人回答时 50 s 后对方显示"Nobody at … answered your request"。
- [ ] 有请求在等时主播点 **开始直播**：请求自动放行，观看列表里主播变成 LIVE。**停止** 后所有观众断开，主播回到"在线"。
- [ ] 主播点 **开始直播**，观众看了一会儿后点 **停止**：约 2 s 后直播自动结束（"正在观看"里先闪过倒计时；日志
      `everyone who watched has left: the broadcast ended`），主播页面提示一次、回到"可被连接"，观众的列表里主播变回"在线"。
      观众随后再点 **连接**：主播那边不弹请求（3 分钟内看过），几秒后出画面，主播面板是"按需分享中"。观众在悬浮窗里改延迟：直播不结束。
      开播后一直没人来：不会结束。关掉 **观众 → 观众都离开后结束直播**：没人看也一直播。
- [ ] 关掉 **开放连接**：主播从观众的列表里消失（10 s 内），正在按需观看的人被断开。
- [ ] `Ctrl + Alt + Enter` 只切换观众自己的全屏，不会发给主播。
- [ ] 主播点 **收回**：观众面板变成"主播不允许"，输入不再转发；观众按住的键在主播端不会卡住。
- [ ] 观众掉线（拔网线）：1.5 s 内主播端松开他按着的所有键和鼠标按钮。
- [ ] 0.3.0 的观众连 0.3.1 的主播：按"组里其他人"的规则（默认询问我），请求里写"旧版 HdrCast，无法核实是哪台电脑"，没有"总是允许"。
- 局限：以管理员身份运行的窗口不接受注入，除非打开设置里的 **控制以管理员身份运行的程序**（下一组）；Win 键、`Alt + Tab`、`Ctrl + Alt + Del` 被观众自己的系统拦下，发不过去。
  锁屏 / UAC 安全桌面时桌面复制拿不到画面，输入也进不去。主播的 HdrCast 要在运行（窗口可以关，见下）。

输入服务（0.3.6，主播这台；设计见 design.md §9.1；**第一条用探针在本机量过，第二条只在浏览器预览里看过；服务本身（注册、普通权限启动、SYSTEM 进程在你的会话里注入）还没有在真机上装过，从第三条起都是第一次**）：

- [ ] 以管理员身份运行一个带输入框的程序（比如"以管理员身份运行"的记事本）放到最前面。**先不打开开关**：观众（控制中）在上面点击、打字没有反应，
      主播日志约 2 s 后写 `Windows refuses the viewer's mouse and keyboard right now: …switch on "Control programs that run as administrator" in Settings…`
      （之后至少隔 2 分钟才再写）。普通窗口在前面时不写。
- [ ] 设置 → 通用 → **控制以管理员身份运行的程序**：开关是关的，下面写着它做什么（一个 Windows 服务，系统权限，只在有人控制时），Windows 会问一次。
- [ ] 打开开关：Windows 弹出权限确认（程序 `HdrCastInput.exe`）→ 允许 → 开关变成开，说明变成 "On. …"。核对：
      `C:\Program Files\HdrCast\Input\` 里有 `HdrCastInput.exe` 和 `protocol`；`sc qc HdrCastInput` 里启动类型是 DEMAND_START、SERVICE_START_NAME 是 LocalSystem、BINARY_PATH_NAME 带引号并以 `service --user S-1-5-21-…` 结尾；
      `sc sdshow HdrCastInput` 的最后一项是你自己的 SID，权限里有 `RP`（启动）、没有 `WP`（停止）和 `SD`（删除）；`sc query HdrCastInput` 是 STOPPED（它按需启动）。
- [ ] **在普通（非管理员）命令行里**运行 `sc start HdrCastInput`（或者直接让观众控制）：不弹权限确认；任务管理器"详细信息"里出现两个 `HdrCastInput.exe`：
      一个在会话 0（服务），一个在你的会话里、用户名 SYSTEM；约 45 s 后后者自己消失，服务回到 STOPPED。
      （方案成不成立靠这一条：提示"拒绝访问"是服务的访问控制没给你启动权；服务一启动就停了，看 `%ProgramData%\HdrCast\input-helper.log`。）
- [ ] 观众开始控制：主播日志 `input goes through the HdrCast input service`；上面那个管理员窗口现在能点、能打字，指针也到位。观众收回控制 / 离开：按住的键都松开，约 45 s 后进程和服务都停了。
- [ ] 输入进程在运行时在任务管理器里结束它：下一次输入时日志 `the HdrCast input service went away: injecting without it`，约 5 s 内自动再拉起，再写 `input goes through the HdrCast input service`。
- [ ] 观众正按着一个键时，在管理员命令行里运行 `sc stop HdrCastInput`：键被松开（不会卡住），日志 `service: stopped on request`，输入进程消失。
- [ ] 注销再登录、锁屏再解锁：服务按需再起，不残留 SYSTEM 进程。
- [ ] 解压新版覆盖 `D:\HdrCast`：不受影响（服务的程序在 Program Files 里，不占用 HdrCast 文件夹里的文件）。只有协议号变了，设置页才会显示"重新设置"。
- [ ] 关掉开关：权限确认一次，`C:\Program Files\HdrCast` 和服务都消失（`sc query HdrCastInput` 说没有这个服务）。`%ProgramData%\HdrCast\input-helper.log` 留着（它是日志）。
- [ ] Windows 安全中心（Defender）没有把 `HdrCastInput.exe` 标成威胁。标了的话：不要点"允许在设备上"，把它的名字和提示发回来，要判断是误报还是要改写法。
- 局限：UAC 提示和锁屏不在内（有意的：见 design.md §9.1）。

托盘与登录时启动（主播这台；Windows 11 新图标默认在任务栏的隐藏区里，可以在"任务栏设置 → 其他系统托盘图标"里让 HdrCast 常显）：

- [ ] 开放连接打开时点窗口的关闭：窗口消失、托盘里有图标（悬停显示"HdrCast – Available to connect"），观众的列表里仍是"在线"。
      单击托盘图标：窗口回来并在最前面；右键菜单 **打开 HdrCast** 同样。
- [ ] 窗口收在托盘里时观众点 **连接**：主播窗口自己出来（在其他窗口上面，任务栏按钮闪烁），弹出 **拒绝** / **允许**。
      主播这时正在别的程序里打字的话，键盘不应被抢走。观众请求控制（规则"询问我"）时也一样。
- [ ] 有人在看时托盘图标右下角有红点，悬停显示"Sharing this screen"；最后一个人离开约 20 s 后红点消失。
- [ ] 右键菜单 **退出 HdrCast**（有人在看时）：日志 `quitting`、`leaving the group session`，观众几秒内看到主播离开；任务管理器里 HdrCast / ffmpeg 全部消失。
- [ ] 关掉开放连接后点关闭：直接退出（和 0.3.0 一样）。
- [ ] 设置 → 通用 → **登录时自动启动 HdrCast**：`reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v HdrCast` 显示 `"…\HdrCast.exe" --background`；
      关掉后这个值消失。在任务管理器"启动应用"里把 HdrCast 禁用，再打开设置页：开关显示关，并写"已在任务管理器的'启动应用'里被关闭"；在这里打开即恢复。
- [ ] 打开它后注销再登录：没有窗口弹出，托盘里有图标，观众那边 10 s 内看到主播在线；登录后立刻打字（开始菜单搜索）不会丢字。
- [ ] HdrCast 已在运行（托盘里）时再双击 `HdrCast.exe`：不会出现第二个进程，原来的窗口出来；日志 `HdrCast was started again: showing the window`。

## 10. 只有在分享「旋转过的显示器」时才需要看

shader 里 90° 与 270° 的映射（`desk_to_src`）互为逆运算，DXGI 文档没写清 `DXGI_MODE_ROTATION_ROTATE90` 到底对应哪一个，只能实测：

- [ ] 把某块屏在 Windows 显示设置里转成 90°/270°，用 `scripts\dump-check.cmd` 抓一帧看 `frame1-sdr-tonemapped.png`。
- [ ] 画面方向正确即可；若转了 180° 的样子，把 `crates/capture/src/hdrcast_convert.hlsl` 里 `desk_to_src` 的 `rotation == 1` 与 `rotation == 3` 两行对调。

## 11. 出问题时看哪里

- 日志：应用里的 **日志** 页（**复制** 得到的内容已打码，可以直接发人），文件在 `%APPDATA%\HdrCast\logs\hdrcast-yyyyMMdd.log`。
  `[p2p]` 开头的行是打洞与信令，`[remux 名字]` 是那位观众的 ffmpeg，`[capture]` 是采集引擎，`[mpv]` / `[ipc]` 是播放器，`[control]` 是远程控制，
  `[net]` 是线路丢包统计（0.3.2，两端都有），`[guard]` 是观众端拦下受损画面的记录（0.3.2），`[keyframe]` 是按需关键帧（0.3.3，两端都有）。
- 配置：`%APPDATA%\HdrCast\sender.json`、`receiver.json`、`app.json`（删掉即恢复默认）、`group.json`（组和密钥，删掉即退出组）。
- 连不上：先看观看页面板的原话，对照 `docs/network.zh-CN.md` §1.2；画面卡顿 / 断线的排查顺序见 `docs/faq.zh-CN.md`。

## 12. 丢包时画面定格、线路统计（0.3.2）

主播和中国的朋友都装 0.3.2。单机回环（2026-10-23）已经核对过：旧的 `sender.json`（2 s / 2 s、没有 `settingsVersion`）读入后编码器参数是 `-bufsize 10000k -g 60`（40 Mbps、60 fps），
remux 子进程的 `inputbw=5465531`，观众走 `ffmpeg -f data` → 守卫 → mpv，d3d11va 硬解、HDR 直通。没有真实跨境线路，下面这些要和朋友一起看：

- [ ] 主播日志里 `[run]` 的 ffmpeg 命令行有 `-bufsize` = 码率的四分之一、`-g` = 帧率（关键帧 1 s）。
- [ ] 观众日志里有 `[app] ffmpeg receives the stream and HdrCast passes it on to mpv`；**设置 → 播放方式** 是 **自动（有 ffmpeg 就用）**。
- [ ] 看 15 s 后两边日志各有一行 `[net]`；之后丢包时每 30 s 一行。记下高峰时段（晚上）的 `lost on the way` 和观众那行的 `never recovered in time`。
- [ ] 线路丢包时观众的画面**停住**（最多约 1 s），然后从关键帧继续，**不再出现满屏色块**；声音不断。观看页显示"传输丢失 n 次 · 已拦下 n 帧受损画面 · 定格 n 次"，
      日志有 `[guard]` 行。主播 **开播** 页这位观众的一行显示"途中丢包 x %"。
- [ ] 经常定格时：观众把延迟改成 **中国**（3.5 s）或自定义加 500～1000 ms，看 `never recovered` 是否降到 0；还多就降码率（比如 40 → 25 Mbps）再看。
- [ ] 把观众的播放方式改成 **mpv 直接播放** 对比：丢包时又出现色块（守卫只在 ffmpeg 管道里起作用）。

## 13. 按需关键帧（0.3.3）

主播在 **开播 → 更多选项** 打开 **按需关键帧**（只有编码器是 NVENC 时才有这一项；打开后"前瞻"变灰），观众装 0.3.3（旧版本观众照常能看，只是不会请求）。
单机回环（2026-10-24，下文"单机回环"的做法，观众另设 `HDRCAST_SIMULATE_LOSS=4:30`、延迟 1500 ms）已经核对过：从模拟的丢包到强制的 IDR 离开编码器
72～99 ms（1080p60 HDR），画面停住 166～183 ms 的流内时间；同样的丢包关掉开关时每次停 1.0～1.5 s。4K60 HDR 40 Mbps 时停 200～233 ms，采集与封装 60 fps 不丢帧。
细节见 `docs/design.md` §2.8、§8.12。要和朋友一起看的：

- [ ] 主播日志有 `capture: encoding here: NVENC on …` 和 `[run] sending … (encoded by HdrCast itself: keyframes on request)`；ffmpeg 的命令行是
      `-f mpegts … -c:v copy`。没有这两行而有 `ffmpeg encodes instead` 时，引擎前面几行写着为什么（驱动太旧、不是 NVIDIA…），画面照常，只是没有按需关键帧。
- [ ] 观众加入时主播日志有 `[keyframe] <名字>: its stream started: a keyframe now`：画面出来得比以前快（不用等下一个定时关键帧）。
- [ ] 线路丢包时观众日志有 `[keyframe] asked the host for a keyframe: part of the stream is still missing on the way (… ms ago)`、
      `[keyframe] the host is making a keyframe`，稍后 `[keyframe] the picture moves again: it held … ms of the stream`。记下中国线路上的这个毫秒数
      （预计 300～500 ms，主要是发现丢包要等两轮重发），和关掉开关时的 `[guard]` 汇总比较。
- [ ] 主播日志的 `[keyframe] a keyframe went out … ms after …`：4K60 一般 20～40 ms。`… more lines like the ones above were left out` 很多时，说明丢包很频繁，
      这时更该降码率。
- [ ] 画质：打开前后看同一段画面（开关只去掉了前瞻，本机合成内容的 PSNR 只差 0.01 dB）。

## 14. 悬浮窗、播放窗口、分享中改设置（0.3.3）

观众端（design.md §3.1、§3.3）：

- [ ] 画面出来后右上角有个半透明小圆按钮（150 % 缩放时 60 px，离画面边 18 px），鼠标移上去变实。mpv 窗口没有因此失去焦点（远程控制时键盘照常给主播）。
- [ ] 单击按钮：展开成面板，按钮在右上时向左下展开。数据（分辨率 / 帧率 / 码率 / Ping / 丢包 / 解码）会动。标题栏的"—"、`Esc`、播放窗口里的
      `Ctrl+Alt+O`、观看页的 **悬浮窗** 按钮都能收起 / 展开。
- [ ] **拖动**（只有这项还没在真机上用鼠标试过）：拖按钮到画面左下角，松手后它留在那里；展开时面板向右上展开。拖面板的标题栏也行，收起后按钮在面板的角上。
      退出 HdrCast 再观看，按钮还在左下（配置目录的 `overlay.json`）。拖到画面外松手，按钮回到画面边上。拖完按钮后键盘回到播放器（全屏时任务栏不留在上面）。
- [ ] 拖动 / 改大小 mpv 窗口、切全屏：按钮跟着走，在画面上的相对位置不变。
- [ ] 切到别的程序：按钮和面板一起藏起来；点回播放器又出现。点 HdrCast 主窗口时还在。
- [ ] 面板里 **静音** / **取消静音** 立即生效；改延迟后 **应用**：几秒后用新延迟继续播放，面板一直在，"当前"变成新值，静音保持。
      **解码方式** 立即切换（日志 `[app] decoder: no, switched while playing`）。
- [ ] 播放窗口里的滚轮、空格、`q`、`m`、`9` / `0`、`f`、双击都没有反应；`Ctrl+Alt+Enter` 切全屏，`Esc` 退出全屏；把文件拖进播放窗口不会替换直播；
      拖画面不会移动窗口。点播放窗口的关闭按钮 = 停止观看（日志 `[app] the player window was closed`、`[app] stopped watching`），不会 3 s 后又弹出来。
- [ ] 远程控制中：除了 `Ctrl+Alt+Enter` / `Ctrl+Alt+O`，`Esc` 和其他键都到了主播那边；点悬浮窗不会把点击发给主播。
- [ ] 面板最下面的 **断开连接**（0.3.9）：播放器和悬浮窗一起关掉，观看页回到未在观看，日志 `[app] stopped watching`。
- [ ] 切换显示器（0.3.9，design §9.2；主播有两块以上的屏）：控制着主播时面板里有 **显示器** 一栏，正在分享的那块高亮；点另一块，显示"正在切换…"，
      一两秒后画面换成那块屏。主播日志 `[control] <名字> switched the shared display to <名字> (宽x高)`，主播开播页选中的显示器跟着变，
      之后改别的设置不会把它改回去；控制模式下指针落在新的屏上。只看不控时这一栏消失；主播是 0.3.8 时没有这一栏。

主播端（design.md §2.7）：

- [ ] 开播后开播页的设置不再变灰，画面一节下有"分享中改设置会立刻生效"的说明。改分辨率 / 帧率：日志 `the stream's settings changed: starting capture
      and encoder again (viewers stay connected)`，观众停一秒左右继续看，不用重新加入。连续拖码率滑块只重启一次。
- [ ] 打开 **按需关键帧** 后改码率：日志 `bitrate now … Mbps: the running encoder took it, no restart`，观众不中断。
- [ ] 码率调得比观众加入时更高（例如 25 → 40）：主播日志 `<名字>: the bitrate went up to 40 Mbps, more than their connection was set up for: it starts again`，
      观众约 10 s 后继续播放；调低时没有这一行。

## 15. 控制模式（0.3.7）

- [ ] 主播（有 NVIDIA 显卡）：**开播 → 控制模式** 里 **提供控制模式** 默认开着，下面是码率和帧率；没有 NVIDIA 显卡的电脑上显示"不提供"。
- [ ] 观众：**观看 → 连接 → 模式** 选 **控制**：延迟预设消失；在线列表里这台主播带"控制模式"，按钮是 **控制**。不提供的主播按钮照旧是 **观看 / 连接**，
      连上后观众日志 `this host does not offer control mode: watching with the usual delay`。
- [ ] 连上：主播日志 `[p2p] <名字> is joining in control mode`、`[ll] streaming: Streaming`、
      `[ll-capture] … capture: control mode: GPU scheduling class high, GPU thread priority 7`（不是管理员时可能是 unchanged）、
      `encoding here: NVENC … P1 ultra-low latency … keyframes on request`；观众日志 `control mode: HdrCast hands mpv each picture …`，mpv `Using hardware decoding`。
- [ ] 观看页面板：**延迟**（主播从采集到发出 + 半个往返）几毫秒到十几毫秒、帧率接近设定值、码率、**丢失的画面**；悬浮窗同样，没有延迟预设。
      开播页这位观众一行带"控制模式"、ping、Mbps。
- [ ] 鼠标、键盘照控制规则工作（§9）；声音从观众的默认输出出来，静音按钮有效。
- [ ] 指针落点：观众把指针依次放到画面的四个角和正中，主播的指针每次都在共享显示器的同一个位置（不是缩在左上角那一块里）。主播日志有
      `[control] a viewer's pointer moves on \\.\DISPLAYn: 宽x高 at (x, y)`，宽高是那块显示器此刻的分辨率；控制中改它的分辨率，一秒内日志再说一次，指针仍然对得上。
- [ ] 最后一位控制模式观众走后 10 s：主播日志 `nobody is in control mode: stopping its stream until somebody connects`。
- [ ] 开播页改控制模式的码率：`control mode now at … Mbps: the running encoder took it`；改帧率：`control mode's settings changed: starting its capture and encoder again`，
      观众停顿一下后继续。关掉 **提供控制模式**：控制模式的观众被断开。
- [ ] 丢包（单机回环，观众那份加 `set HDRCAST_SIMULATE_LOSS=3:40:2`：每 3 s 连丢 40 个控制模式的数据报，另外随机丢 2 %）：观众日志
      `[test] lost 40 datagrams …`，画面只停一两帧；面板的 **丢失的画面** 和 **FEC 补回** 增加。
- [ ] 延迟（可选，单机）：`cargo build --release -p hdrcast-capture --example latprobe`，然后
      `latprobe clock --x <主播采集的屏左上角> --y … --cell 24 --seconds 60`、`latprobe place --rect …`（把观众的 mpv 放到一块 SDR 屏上，打印画面区域）、
      `latprobe read --output <那块屏的序号> --region <mpv 里条码的位置> --seconds 20`（design §11.5；2026-10-30 本机 1080p120 中位 14.5 ms，4K HDR 21.3 ms）。

## 16. 连接测试、播放器缓冲（0.3.10；观看模式，design §5.1）

- [ ] 观看页每台在线电脑旁边有 **测试**（选了控制模式时没有；正在观看时是灰的）。点开：面板说明测试做什么；**开始测试** 后依次是连接、稳定、
      测量（倒计时 20 s，往返 / 丢包 / 最晚的包随时更新）。主播那边和有观众加入一样（要同意的会问）。
- [ ] 测完：建议的延迟、播放器缓冲、重传余量和结论（好 / 一般 / 差 / 不能用），下面是往返、丢包、最晚的包、延迟包含哪几段、测试期间的码率；
      观众日志 `[probe] <名字>: … -> delay … ms (planned for … resend(s), by …), buffer … s, headroom … % (…)`；按钮上显示建议的延迟。
      **使用这些设置**：**观看 → 连接** 的延迟、播放器缓冲、重传余量变成建议值，**比直播晚** 跟着变。
- [ ] 用建议值观看至少 5 分钟（主播放视频或游戏）：不卡。缓冲 0.3 s 时观众日志开头几秒有 `[ipc] cache 0.5 s > target: catching up at 1.05x`、
      `[ipc] back at 1.0x`。卡了就把延迟加一半再试，记下测试结果和 `[net]` 行。
- [ ] 测试中点 **观看**：测试停下，照常观看。
- [ ] 真实网络上（日本、澳洲、中国的观众各测一次）：记下建议值和实际稳得住的值，用来校准 `srt_advice` 的余量（× 1.15 + 10 ms）和缓冲档位
      （0.3 / 0.8 / 1.5 s）。单机回环 2026-11-14：建议 90 ms、0.3 s，看了十多次不卡；画面晚 1.19 s（主播编码预设 **均衡**）/ 0.84 s（**速度**）。

## 17. 停帧后的音画同步（0.3.10；观看模式，design §3.2）

- [ ] 单机回环（见下），观众那份设 `HDRCAST_SIMULATE_LOSS=10:30`；主播 **开播 → 更多选项** 的 **关键帧间隔** 调到 4 s，**按需关键帧** 关着。
      停帧时声音不停，画面恢复时和声音对齐；观众日志有一行 `[ipc] while the guard holds the picture mpv does not stop to buffer: …`；
      悬浮窗里的缓冲一直在设定值附近，不越涨越多。
- [ ] 关键帧间隔 8 s 再看几次（停帧会超过 5 s）：画面恢复时可以先早一点、慢放两三秒后对齐，不能差十几秒。
- [ ] 真实网络（中国的观众，**中国** 预设）：看 10 分钟以上。`[guard]` 汇总里的停帧再长，声音也不停，之后没有几秒的音画差；记下最长的一次停帧。

## 18. 观众要求降码率（0.3.10；design §8.13）

- [ ] 主播 **开播 → 画面** 里 **允许观众调低** 默认开着。观众连上后 **观看** 页有一行"按主播的设置：… Mbps"和 **码率上限**（选项是主播的设置、
      以及低于它的几档）；悬浮窗有 **码率上限** 一栏。
- [ ] 观众选 8 Mbps：几百毫秒内说"主播按你的要求发 8 Mbps（主播设的是 … Mbps）"，悬浮窗"当前 8 Mbps"；观众日志 `[bitrate] asked the host for at most 8 Mbps`、
      `[bitrate] the host's stream runs at 8 Mbps, as asked …`。主播日志 `[bitrate] <名字> asks for at most 8 Mbps: the stream runs at 8 Mbps (the setting is … Mbps), as <名字> asked`，
      码率一格下面"8 Mbps（<名字> 要求的）"、实际码率降到 8 左右，正在观看里这位观众后面"要求 ≤ 8 Mbps"。
      **按需关键帧** 开着时 `bitrate now 8 Mbps: the running encoder took it, no restart`，画面不中断；关着时编码器重启一次，观众停一秒左右继续。
- [ ] 第二位观众要 5 Mbps：两位都变成 5 Mbps，第一位的观看页说"另一位观众要了更低的"；第二位停止观看后回到 8 Mbps。
- [ ] 选回 **主播的设置**：回到主播的码率，主播日志 `<名字> no longer asks for a lower bitrate`。观众连接都不重建（没有 `it starts again`）。
- [ ] 观众停止后再连同一位主播：一开始就是上次选的码率（主播日志 `<名字> joins asking for at most …`）。
- [ ] 主播关掉 **允许观众调低**：码率回到设置，观众那边"主播没有允许观众调低码率"；再打开，又按观众要的来。
- [ ] 控制模式的观众也能选，限制的是控制模式的码率（主播日志 `control mode's stream runs at …`），观看模式的观众不受影响。
- [ ] 一边是 0.3.9：观众是新版本时观看页说"主播的 HdrCast 版本太旧"；主播是新版本时旧观众照常看，正在观看里那一行没有"要求"。

## 19. 手动转发的固定端口（0.3.11；design §8.7，network.zh-CN.md §1.1 第 3 条）

- [ ] **设置 → 网络** 里有 **固定端口**（防火墙那一行照旧只在需要时出现），默认关着，下面一行说"路由器的 UPnP 不好用时：…"。打开后端口是 18652
      （1024～65535 可改），那一行写"请在路由器里把 UDP 18652 转发到 <本机局域网地址>…"，网络一节下面的说明换成"放行之后，再在路由器里转发好固定端口…"。
      `sender.json` 里是 `"fixedPort": 18652`，关掉是 0。
- [ ] 在线、没人在看时打开：几秒内主播日志 `[app] the fixed port is UDP 18652 now: joining the group again on it`，然后
      `[p2p] fixed port: UDP 18652; the router must forward it to this PC (<局域网地址>) (set up by hand, so UPnP is not asked)`、
      `[p2p] public IPv4 mapping: <公网地址>:18652`（路由器改了端口时多一行 `… viewers also get <公网地址>:18652, the port forwarded by hand`）；
      没有 `[p2p] router: …` 行。那一行变成"开播和观看都用 UDP 18652…"。再关掉：`[app] the fixed port is off now: …`，又用 UPnP。
- [ ] 有人在看时改端口或关掉：那一行写"没人在看时改用 UDP …"（关掉时"没人在看时关闭。"），观众不断；观众都停了以后才重新加入组。
- [ ] 端口被占：先占住 UDP 18652（`python -c "import socket,time; s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.bind(('0.0.0.0',18652)); time.sleep(600)"`），
      再启动 HdrCast：日志 `[p2p] fixed port: UDP 18652 could not be used (…), so this time it is UDP … and the router is asked as usual (UPnP)…`，
      那一行"UDP 18652 被别的程序占用了，这次开播改用 UDP …（UPnP）"。
- [ ] 单机回环（见下）主播那份打开固定端口：观众照常连上（观众那份没设，用任意端口）。
- [ ] 真实网络：路由器里加好转发（UDP 18652 → 本机局域网地址的 18652；先在路由器的 DHCP 设置里固定本机地址；NTT 的家庭网关上是 静的IPマスカレード），
      请没有 IPv6、路由器会改端口的朋友加入：主播日志 `connected via IPv4 …`。还是连不上时主播日志写
      `nothing of theirs arrived on UDP 18652: check that the router forwards …`：先看路由器里的转发是不是还指向本机地址。

## 20. 远程控制时共享剪贴板（0.3.12；design §9.3）

- [ ] **设置 → 通用** 最下面有 **远程控制时共享剪贴板**，默认开着；`app.json` 里是 `"clipboardSync": true`。关掉 / 打开时日志
      `[clipboard] sharing the clipboard while a viewer controls is off` / `… is on`。
- [ ] 单机回环（见下，两份都是 0.3.12，观众接管控制）：两份共用一个系统剪贴板，所以只看日志：主播在记事本里复制一段文字后，主播日志
      `[clipboard] shared with <观众>`、`[clipboard] text (N bytes) to <观众>`，观众日志 `[clipboard] text (N bytes) from the host`；之后不来回重复发。
      观众在别的程序里复制、再点回播放窗口：观众日志 `… to the host`。日志里从不出现复制的内容本身。
- [ ] 两台电脑（观众是 Windows 或 Mac）：控制着主播时主播复制文字（带中文、emoji）→ 观众那边粘贴出一模一样的；观众在别的程序里复制 → 回到播放窗口后主播粘贴得出来。
      `Win+Shift+S` 截一块屏，两个方向都能粘贴进画图；一张 4K 截图几秒内到（日志 `a picture (… MB)`）。
- [ ] 不该传的不传：控制开始前主播剪贴板里已有的；**只看不控** 之后复制的；任一边关掉设置后复制的（另一边日志 `[clipboard] not shared: … has it switched off`）；复制的文件（对方剪贴板不变）。
- [ ] 一边是 0.3.11：控制照常；新版本那边 5 s 后日志 `[clipboard] not shared: … runs a version without it`。

## 21. 单独点一下 Shift（0.3.13；design §9 "单独点一下 Shift"）

观众要 0.3.13，主播 0.3.12 或更新就行。

- [ ] 单机回环（见下，观众接管控制，主播是 dry run）：在观众的播放窗口里单独点一下 `Shift`：主播日志 `[control] (dry run) <观众>: Shift down`
      紧跟 `… Shift up`，中间没有别的；观众日志第一次有 `[control] a Shift pressed by itself went to the host (input methods switch language on it)`。
      `Shift+a`（主播日志只有 `a character key down` / `up`）、`Ctrl+Shift`（什么都没有）、按住 `Shift` 点一下（`Shift down` 和鼠标键在一起）：都没有单独的一对 Shift。
- [ ] 两台电脑（主播用微软拼音或搜狗，单按 `Shift` 切中英文）：控制着主播、主播开着记事本，观众单独点一下 `Shift`：主播的输入法在中、英之间切换，再点切回来。
      点完马上打字：先切换再打字。`Shift+字母` 打大写、按住 `Shift` 点选一段字、按住 `Shift` 滚轮：都不切换；`Ctrl+Shift`、`Alt+Shift` 不切换主播的键盘布局。
- [ ] 按住 `Shift` 去点别的窗口再松开、按住 `Shift` 点回播放窗口再松开：主播的都不切换。
- [ ] 主播是 0.3.11：单点 `Shift` 没反应（和以前一样），别的键照常。

## 22. Mac 观众的 Caps Lock（0.3.14，管理员窗口 0.3.18；design §9 "Caps Lock"、§9.1 "同一协议里后加的帧"）

Windows 这边当主播，观众是 Mac（Mac 那边的步骤见 macos-checklist 第 21 步），两边都要 0.3.14。

- [ ] Mac 上每按一次 `Caps Lock`，主播的 `Caps Lock` 跟着切一次（屏幕上的大写指示 / 输入法的"A"），记事本里打出的字母大小写跟着变。
- [ ] 打开"控制以管理员身份运行的程序"（服务是 0.4.1 起设置的；0.3.18 时是 0.3.18 起）后，前台是管理员窗口（管理员身份的记事本、这台电脑上的 Claude 桌面版）时按
      `Caps Lock`：主播的照样切换，管理员窗口里打出的字母大小写跟着变（0.3.18）。
- [ ] 服务是更早设置的（0.4.1 起：0.3.18 及以前；0.3.18 时：0.3.17 及以前）：设置页显示"这个服务来自旧版 HdrCast：除了 Caps Lock……"和"重新设置"按钮。前台是管理员窗口时按 `Caps Lock`：
      主播的不切换，日志有一句
      `[control] the viewer's Caps Lock does not reach a window of a program run as administrator: the HdrCast input service is from an older HdrCast and cannot press it (set it up again in Settings)`；
      其它键照常，换回普通窗口再按照常切换。点"重新设置"（Windows 权限确认）：设置页回到"已打开"，`C:\ProgramData\HdrCast\input-helper.log`
      里输入进程开始监听那行末尾是 `(HdrCastInput revision 3)`（0.3.18 设置的是 `revision 2`，0.4.1 起也算旧的），之后管理员窗口里也能切换。
- [ ] 快速打字中途按 `Caps Lock`（`ab` 然后 Caps 然后 `cd`）：`ab` 是原来的大小写，`cd` 是切换后的，顺序不乱。
- [ ] 主播是 0.3.13：Mac 按 `Caps Lock` 没反应（和以前一样），别的键照常。

## 23. 断开后再次连接（0.3.15，design §8.7）

- [ ] 两端先正常连接，观众关闭播放器，立即改用控制模式连接，再换回观看模式。主播保持在线，正常断开不触发换端口。
- [ ] 旧端口无法打通时，让观众自动重试。两端日志记录打洞收发计数。主播在空闲时换端口后应出现 `changed UDP port`，随后观众可通过新端口连入。
- [ ] 另有观众、正在等待批准、设置了固定端口或 UPnP 已正常转发时，失败重试不会换掉主播的端口。

## 24. 控制模式声音（0.3.15，design §11.4）

- [ ] 主播播放音乐或连续测试音。观众在控制模式下切换静音，声音应平滑过渡。让主播切换分辨率重启采集，声音应自动恢复。
- [ ] 在独立测试配置中模拟随机丢包和短突发丢包，听是否还有连续爆音。检查观众日志的 `[ll] audio` 和会话结束时的合计。长时间丢包可以短暂静音。
- [ ] 结束后再次连接，让新会话从较小的音频包序号开始。声音应在缓冲填满后恢复，旧会话的统计不带到新会话。

## 25. 虚拟显示器（0.3.16，design §9.4；主播是装了 SudoVDA 的 Windows，观众 0.3.16）

会重新排列主播的显示器：先关掉别的串流程序（Vibepollo / Apollo 不要在串流），记下现在的排列（设置 → 系统 → 屏幕的截图）。

> **2026-12-17 用单机回环实测过**（主播和观众同机，`HDRCAST_CONTROL_DRY_RUN=1`）：驱动、做出来（日志、主屏、隔离排列、150 %、HDR、全屏、NVIDIA 在画）、
> 选回物理屏、再选回来、交还控制 15 s 后移除和复原、移窗工具。**2026-12-18 从 Mac 实测过**：做出来（3024x1964、120 Hz、200 %、HDR）、鼠标、
> 移窗工具（以管理员身份运行的程序的窗口除外）；观众断开后要等 15 s 才移除、误点"断开"后的提示这两处在 0.3.17 改了（见"离开"和 §26）。
> **还没测的**：换屏、崩溃、别的程序在用、两个观众、旧观众、HDR 亮度。

- [ ] **驱动**：开播 → 控制模式 → **虚拟显示器** 下面写 `已安装 SudoVDA 0.x`。没装时写需要 SudoVDA，开关灰着。
- [ ] **做出来**：打开开关。观众用控制模式连上、拿到控制权：几秒内主播多出一块显示器，设置 → 屏幕里它是主屏，分辨率、刷新率、缩放和观众的屏幕一样，
      观众的屏幕开着 HDR 时它也开着 HDR；原来的显示器在它右下方只碰一个角。观众的播放器自动全屏，画面清楚、不缩放。主播日志有
      `[virtual] making a virtual display for <观众>`、`[virtual] the virtual display is drawn by NVIDIA ...`、`[control] <观众> switched the shared display to a virtual display like their screen (...)`；
      观众日志有 `[control] the player is on a screen of ...`、`[control] the host shares a virtual display like this screen`。
      主播日志里不应有 `Windows draws the virtual display on ...`（那是别的显卡在画它，画面要跨显卡拷贝）。
- [ ] **鼠标**：指针只在虚拟屏里（移到边上过不去），点击位置准确；开始菜单、新开的窗口都在虚拟屏上。
- [ ] **换屏**：观众把播放器拖到另一块不同分辨率的屏上（先退出全屏）：约 1 s 后主播重做虚拟屏，按新屏的大小。
- [ ] **选回物理屏**：悬浮窗的显示器那一栏点主播的一块真显示器：流先切过去，然后虚拟屏消失，主播的排列和开始前一样（对比截图），主屏也回到原来那块。
      再点 **虚拟显示器**：又做出来，全屏。
- [ ] **离开**：观众（0.3.17）点 **停止**、关掉播放器窗口或退出 HdrCast，或被主播断开：1 s 内虚拟屏消失、排列复原（主播日志
      `[p2p] <观众> left (the other side ended the session for good)` 或 `(the host disconnected you)`，之后马上是 `[virtual] removing ...`）。
      观众在悬浮窗里改延迟（先离开再加入）：虚拟屏不重做，回来还是同一块。观众点 **只看不控** 交还控制、或拔掉观众的网线：15 s 后消失；
      15 s 内拿回控制：直接回到同一块虚拟屏。旧观众（0.3.16）停止：15 s 后消失。关掉主播的开关：马上移除。停止分享、退出 HdrCast：移除并复原。
- [ ] **崩溃**：做出虚拟屏后在任务管理器里结束 HdrCast：几秒内虚拟屏消失（驱动的看门狗），排列复原；再打开 HdrCast 时日志里不应有错误。
- [ ] **别的程序在用**：Vibepollo 正在串流（它的虚拟屏亮着）时观众要：不做，悬浮窗写"主播电脑上另一个程序的虚拟显示器正在使用"，主播日志 `[virtual] no virtual display for ...: ... is on`。
- [ ] **两个观众**：第二个观众也开着开关并拿到控制权时：被拒绝（`taken`），第一个观众的虚拟屏不受影响。
- [ ] **HDR 亮度**：虚拟屏开着 HDR 时，观众那边桌面不偏暗也不发白；不合适就在主播的 设置 → 系统 → 屏幕 → HDR 里给这块屏调"SDR 内容亮度"。
      断开 15 s 以上再连回来（虚拟屏重做）：亮度还是调过的那样。
- [ ] **移窗工具**：主播上开着在虚拟屏上放按钮的移窗工具（按设备路径里的 `#SMK` 认虚拟屏）时，虚拟屏出现时它的按钮出现在那块屏上，移除后消失；
      在原来的屏上开一个窗口，用它拉到虚拟屏上，观众能看到、能操作。以管理员身份运行的程序的窗口：移窗工具以普通权限运行时拉不过来（Windows 的 UIPI），
      以管理员身份运行时拉得过来。
- [ ] **旧观众**（0.3.15）：显示器那一栏里虚拟屏是一块叫 "Virtual display" 的普通显示器，能选。

## 26. 断开观众（0.3.17，design §9、§8.10）

- [ ] **先确认**：开播页"正在观看"里点一个观众的 **断开**：弹出"断开 <观众>？"，写着对方一分钟内不能再连；观众控制着这台电脑时还提示只收回鼠标和键盘用"收回"。
      点 **取消** 或按 Esc：什么都不变。点 **断开**：观众断开。
- [ ] **观众知道要等多久**：被断开的观众（0.3.17）约 5 s 后自己再连一次，被拒，状态写 `<主播> disconnected you a moment ago: you can connect again in N s`，
      之后不再自动重试；主播日志 `[app] <观众> was disconnected a moment ago: refused, N s to go`。一分钟后手动连接：按规则连上（或弹出请求）。
- [ ] **旧观众**（0.3.16）：照旧写 `<主播> did not let you in`。

## 27. Mac 观众的 Shift+Caps Lock 和 Win+空格（0.4.1，design §9 "带着修饰键按"、"`Control+Space`"）

Windows 这边当主播，观众是 Mac（Mac 那边的步骤见 macos-checklist 第 23 步），两边都要 0.4.1。这台电脑的输入法里有微软日语输入法，
日语的"硬件键盘布局"是英语键盘（101/102 键：`HKLM\SYSTEM\CurrentControlSet\Services\i8042prt\Parameters` 的 `LayerDriver JPN` 是 `kbd101.dll`）。

- [ ] 当前是日语输入法：Mac 上 `Shift+Caps Lock`：输入法在あ和 A 之间切（和这台电脑自己的键盘按 `Shift+Caps Lock` 一样），大写锁定不变；单按 `Caps Lock`：大写锁定开关。
- [ ] 当前是英语 / 中文输入法：`Shift+Caps Lock` 只开关大写锁定；单独点 `Shift` 照常切中英文，`Shift+Caps Lock` 里的 Shift 不切。
- [ ] Mac 上 `Control+空格`：这台电脑的输入法切换（Win+空格的切换提示），连按往下切，松开停住；不打开开始菜单。
- [ ] 输入服务是 0.4.1 起设置的（`input-helper.log` 里 `(HdrCastInput revision 3)`）：前台是管理员窗口时上面两项一样。
      0.3.18 设置的（`revision 2`）：设置页显示"重新设置"，管理员窗口里 `Caps Lock` 没反应、日志有 Caps Lock 的那句旧服务提示；普通窗口照常。
- [ ] 主播是 0.3.18、观众是 0.4.1：`Shift+Caps Lock` 只开关大写锁定（和以前一样），别的照常。

## 28. 路由器会改端口时也能连（0.4.2，design §8.6、§8.7）

对方：没有 IPv6，路由器会改端口（对方的日志里 `public IPv4 mapping` 的端口和 `this PC offers` 里局域网地址的端口不一样）。先看看对方用的是哪个版本，再开始。

- [ ] **观看也用固定端口**：这边打开固定端口（路由器里转发好了），对方开播，这边观看：几秒内连上，这边日志
      `[p2p] this PC offers: …; UDP 18652 is the port forwarded by hand`，没有 `[p2p] router: …` 行。对方是 0.4.1 也行。
- [ ] **边分享边观看**：对方正在看这边时，这边再去看对方：两边的画面都正常，日志里没有 `could not be used`。这边停止观看，对方那边不断；
      再看一次又能连上。对方先断开、这边继续看也一样。
- [ ] 正在观看时做连接测试：测试照常出结果，日志 `[p2p] fixed port: UDP 18652 could not be used (another connection of HdrCast is using it), so this time it is UDP …`，正在看的不断。
- [ ] **没有转发**：这边关掉固定端口，路由器里的转发也先停用（UPnP 本来就能用的路由器先关掉 UPnP），两边互相各看一次：能连上。
      对方也更新了的话，对方当主播时，对方日志 `[p2p] this PC's router changes ports: <这边> is told to expect …`。
- [ ] 连不上时：两边的失败日志里有 `other ports tried=32`（收到过对方的包就没有）；观众下一次加入前写 `[p2p] trying again from another UDP port: … -> …`，
      播放器窗口不用重开。固定端口开着时没有这一行。
- [ ] 双方的路由器都保持端口，或者都有 IPv6：和以前一样几秒内连上，没有 `is told to expect`。

## 单机回环（不碰真实群组、路由器和朋友）

开发时在一台电脑上同时跑主播和观众：

```bat
rem 本机信令服务器
python signal\hdrcast_signal.py --listen 127.0.0.1:28650 --echo-port 28651 --state-dir %TEMP%\hdrcast-signal

rem 两个互相隔离的配置目录（各放一份 group.json：同一个 gid / key，signal 写 http://127.0.0.1:28650，peer 和 me 不同）
set HDRCAST_NO_ROUTER=1            & rem 不做 UPnP
set HDRCAST_CONTROL_DRY_RUN=1      & rem 远程控制只写日志，不真的注入（同一台电脑上真注入会自己套住自己）
set HDRCAST_DATA_ROOT=D:\tmp\host   & start HdrCast.exe
rem 试按需关键帧时，观众那份先加上这一行：每 4 s 把 30 个 SRT 包连同它们的全部重发丢掉
set HDRCAST_SIMULATE_LOSS=4:30
set HDRCAST_DATA_ROOT=D:\tmp\viewer & start HdrCast.exe
```
