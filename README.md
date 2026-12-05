# KMCounter-rs

用 Rust 重建的 [KMCounter](https://github.com/telppa/KMCounter)（原版为 AutoHotkey，仅限 Windows）——使用**键盘热力图**显示鼠标与键盘使用情况的工具。本版本 **Windows 与 Linux（Arch 等）双平台原生支持**，Linux 下 X11 与 Wayland 均可使用。

| 热力图 | 趋势（时/日/周/月/年） |
| --- | --- |
| ![热力图](docs/screenshot-heatmap.png) | ![趋势](docs/screenshot-trend.png) |

「**展开更多**」固定在窗口底部，点击后统计与设置在下方**左右并排**展开（同一套浅色风格），窗口向下生长、主内容位置始终不变：

| 展开更多（统计 + 设置） | 分时筛选（今日 3 时） |
| --- | --- |
| ![展开更多](docs/screenshot-expand.png) | ![分时筛选](docs/screenshot-hour.png) |

| 点选按键查看计数 | 趋势 · 每小时（最近 72 小时） |
| --- | --- |
| ![点选按键](docs/screenshot-select.png) | ![每小时趋势](docs/screenshot-trend-hour.png) |

点击「当前显示数据 - …」打开**日历**，有数据的日子可直接选（无需逐天翻阅）；设置里的「语言」可切换 **跟随系统 / 中文 / English**，保存后界面与托盘菜单立即切换：

| 日历切换日期 | English 界面 |
| --- | --- |
| ![日历](docs/screenshot-calendar.png) | ![English](docs/screenshot-english.png) |

| 排行（区间 / 键区 / 钟点 / 指标筛选） |
| --- |
| ![排行](docs/screenshot-rank.png) |

**KPS 手速悬浮窗**：按键雨与 KPS 图是两个独立开关，三种组合都能用——只开图是 osu-kps 式的柱状图，只开键雨是纯击键轨迹，两者都开则同时看到瞬时与趋势：

| 只开 KPS 图 | 只开按键雨 |
| --- | --- |
| ![KPS 图](docs/screenshot-kps-graph.png) | ![键雨](docs/screenshot-kps-rain-trail.png) |

| 键雨 + KPS 图（两者同时开启） | APM 胶囊悬浮窗 |
| --- | --- |
| ![键雨与 KPS 图](docs/screenshot-kps-rain-both.png) | ![APM 胶囊条](docs/screenshot-apm-hud.png) |

多排键同时按住时的分排效果——几排共用同一条轨道，靠**宽度收窄 + 不透明度递升**区分层级（越靠后的排越窄越实，一眼能数出压着几排）：

![键雨分排](docs/screenshot-kps-rain-rows.png)

按默认的 104 配列铺满整块键盘时是下面这样（键雨与 KPS 图同开）：

![KPS 悬浮窗全景](docs/screenshot-kps-hud-full.png)

## 功能

- **键盘热力图**：复刻原版布局（主键区 + 导航区 + 数字键盘区），并补上原版缺的 **PrtSc / ScrLk / Pause** 三个系统键——它们**按控制键区管理**（画在控制键区顶部一行，统计也计入控制键区）；按键越常按颜色越深（莫兰迪渐变 `#EEEEEE → #B26C65`）；鼠标悬停按键显示当日敲击次数。**方向键上方空着的 5 个格子**画了鼠标左/中/右键与滚轮/侧键：它们用**独立的绿色计数池**（量程只看这五个键，与键盘的红系互不影响，所以滚轮 5000 次和键盘最多 100 次可以各自到最深色），悬停显示各自计数
- **统计信息**：鼠标移动（米）、键盘敲击、左/右/中键点击、滚轮滚动、滚轮横滚、侧键点击、屏幕尺寸；其中「键盘敲击」下方按**四个键盘分区**细分——**主键盘区 / 功能键区 / 控制键区 / 数字键区**（只统计布局内的按键，缩进显示为从属项）。默认「今日 / 总计」两列对照，选中某小时后变成「该小时 / 该日 / 总计」三列（查看「总计」时不再重复两列相同的数字）。窗口底部固定「展开更多」按钮，点击后在下方**左右并排**展开统计列表与设置表单（同一套浅色风格），窗口自动向下生长——主内容与按钮位置始终不变，展开面板不遮挡键盘（小键盘也完整可见）
- **分时数据校验**：可给「每小时」设上限——鼠标移动距离（默认 **20 公里/小时**）、鼠标点击总数、键盘敲击总数（后两项默认关闭）。某小时越限即**整小时作废**：原始数值仍记录在案并打上标记，但不再计入当日与总计（界面里该小时的热力不画、24 小时分布条画成灰色、提示行说明「已作废」，悬停可看原始值；这些标记属于「某天的某小时」，总计视图下该小时是各天有效数据的累计，不单独标作废）。采集出现异常时，这层校验可把失真数据挡在统计之外
- **分时统计（每小时）**：键盘/鼠标/每个按键都按小时单独记录。热力图页的第二个「◀ ▶」可把视图切到任意整点（「全天」⇄ 0–23 时循环），热力图、统计列表、选中按键计数会一起跟着变。键盘右上角那块原本空着的区域（**F12 右侧、小键盘上方**，正好一个键位高）放了一张 **24 小时分时折线图**：三条曲线分别是**键盘敲击（红）/ 鼠标按键（绿）/ 鼠标移动（蓝）**，各自按自己的量程归一化（三者量级差很多，共用一根轴会互相压平），共用下面的小时刻度；悬停显示该小时的三项数值，**点击即只看该小时**（再次点击回到全天；强调描边表示当前选中，浅色底表示当前所在小时），不额外占用界面空间
- **趋势图表**：**键盘敲击（红）/ 鼠标按键（绿）/ 鼠标移动距离（蓝）** 三条平滑曲线——前两条同为「次数」共用左轴（可直接比较），距离走右轴；横轴可切换 **每小时（最近 72 小时）/ 每日/每周/每月/每年**；曲线采用单调三次插值（Fritsch–Carlson），平滑但不会越过数据范围变出负数；悬停查看任意时间桶的具体数值，**左键点击某一点直接跳到那一天**（周/月/年粒度跳到该桶里有数据的那天；每小时粒度连那个小时一起选中）。三个页面共用同一条**日期导航行**（小标签「当前显示数据」+ `◀ ▶` + 小标签「钟点」+ 全天/整点，标签都在各自箭头前面）——滚轮 / 上下键 / 翻页键翻日期、点日期标题开日历，两个页面完全一致；**翻页步长跟着粒度走**：周/月/年粒度下滚一格就是一星期/一个月/一年，日与小时粒度仍按天；选定某一天后曲线就切到那一天：每小时粒度看**以该点结尾的最近 72 小时**（今天画到当前钟点，历史某天画到「该小时」，切到任意一天行为一致），每日/每周/每月/每年同样以该点为末端。**「当前显示数据」会跟着粒度变成区间**：每周/每月/每年显示成 `20261005~20261006` 这样的起止（当前这一段还没走完时止于今天，往回滚就是完整的上周/上月/上年）；这些粒度下用不到「小时」选择，它会**置灰**（只有每小时粒度才按小时看）；标题容器是**固定宽度**，单日与区间两种形态下长度一致；底部同样提供「展开更多」（「退出」在设置面板里）
- **环比卡片**：趋势页顶部按「键盘敲击 / 鼠标移动」两行展示 **本小时/本周/本月** 的数据，分别对比昨日同一小时/上周同期/上月同期（等长窗口，避免与不完整周期对比造成偏差），涨跌用百分比与颜色标注；卡片的对照对象跟着导航行选定的日期走（看历史某天时标题变为「该小时 / 该周 / 该月」）
- **排行页**：在某段时间里按按键排榜。筛选条件：**区间**（当日 / 当周 / 当月 / 当年 / 全部——对齐到自然周期，当周就是所在那一周；锚点是导航行选中的那天，翻页步长跟着区间走；**切到「总计」时区间自动变成全部**，且区间直接显示在「当前显示数据」里，不再另起一行）、**键位范围**（可**多选**：主键盘区 / 功能键区 / 控制键区 / 数字键区 / 鼠标 / 布局外，点「全部」一键全选或全不选）、**钟点**（全天或某个整点，用导航行那一栏；跨天也能统计某个钟点）、**只看已选按键**（沿用热力图页的多选）。每行显示名次、按键、条形，右侧三列是 **占比 / 日均 / 次数**（点表头即按该列排序，**降序 / 升序**可切）；键盘行红条、鼠标行绿条，悬停给明细，**点击某一行直接跳到热力图并选中该键**。页面右上角还有一张与热力图同款的 **24 小时分时折线图**，方便一边看榜一边挑小时
- **CSV 导出**：`kmcounter --export [路径]` 把每日数据（日期、键盘敲击、鼠标移动像素/米、各键计数、滚轮）导出为 CSV，同目录另存一份 `*_hourly.csv` 分时明细（日期、小时、键盘、鼠标、各键计数），便于用 Excel 或其他工具继续分析
- **点选按键查看计数**：点击热力图上的按键即可选中（可多选，再次点击取消；右上角「清空选择」可一次清空），信息行显示每个选中键的按压次数与合计——计数随当前查看的**日期与小时**变化：选中某小时后只看该小时，查看「总计」时显示记录以来的累计次数
- **常驻系统托盘**：点击窗口关闭按钮收起窗口，后台继续统计。Windows/X11 直接隐藏（任务栏条目消失）；**KDE Wayland** 下程序会自动写入 KWin 窗口规则（跳过任务栏与 Alt-Tab）并最小化窗口，效果同样是「屏幕上没有、任务栏没有、只在托盘」。点击托盘图标（或托盘菜单「统计」、或再次运行程序）即可重新显示窗口——KDE 下由 KWin 脚本取消最小化并激活，**呼出时自动切回「今日」**，并默认**不置顶**（`keep_on_top = false`，窗口正常参与窗口层级；若被其他窗口遮挡，点击窗口或再次点击托盘即可）。需要呼出后始终置顶时可设为 `true`。其他 Wayland 桌面请点任务栏条目，这是系统限制
- **明确的退出方式**：**设置面板左下角的「退出」**（页面底部的按钮行只留「展开更多 / 收起」，避免误触），或托盘菜单「退出」——该路径由独立控制线程处理，窗口最小化/隐藏时同样可靠。`close_to_tray = false` 可让关闭按钮直接退出程序
- **不挡关机/重启/注销**：点击 × 是「收起托盘」，但关机、重启、注销时桌面发送的是同样的关闭请求，一律取消会阻塞桌面流程。程序通过四路信号识别会话结束，任一命中即保存并退出（休眠只保存）：
  1. logind `PrepareForShutdown`（关机/重启）；
  2. logind 会话属性 `State == "closing"`（会话正在终止）；
  3. 用户总线上 `org.kde.LogoutPrompt` 被拉起（Plasma 注销时必然出现）；
  4. **KDE 会话管理器（ksmserver）报告「正在关闭会话」**（`org.kde.KSMServerInterface.isShuttingDown` 轮询）——窗口收起成「仅托盘」（最小化）时，桌面在注销流程里发的关闭请求到不了窗口，会一直等到超时（实测约 20 秒）再强杀；这一路与窗口是否显示无关，用户取消注销时桌面会把状态复位，不会误退。
  并且窗口关闭回调会读这个标记：确实要注销就直接退出，不再收起托盘；若桌面已经弹出「正在等待 KMCounter-rs 关闭」，若此前那次关闭请求是被本程序取消的，也会立刻保存退出（避免桌面等待）
- **历史数据**：按天（+ 按小时）存储，`◀ ▶` 按钮、上下/翻页键或鼠标滚轮翻看历史与总计（与原版一致，只显示有数据的天）；**点击「当前显示数据 - …」打开日历**，按月份铺开，有数据的日子可点，另附「今天 / 总计」快捷键（历史较长时无需逐天翻阅）
- **设置**：历史保留天数、显示器物理尺寸、热力图键宽/键高/间距、**界面语言（跟随系统 / 中文 / English）**、窗口行为与**分时阈值**，保存立即生效（与统计列表同一套浅色风格，左右并排展开；设置表单按「历史数据 + 屏幕尺寸 / 键盘布局 / 语言 + 窗口 + 数据校验」**分三栏**排列，展开后高度更紧凑）；切换语言会同时更新窗口标题与托盘菜单，没有中文字体时中文自动回退英文并给出提示
- **主流多配列键盘支持**：除标准 104 键外，原生支持 **98键（紧凑全尺寸）、87键（TKL）、84键（75%）、68键（65%）、64键（GK64）、60键** 等主流键盘配列切换与自适应画布，小配列下分时折线图与钟点控制紧凑排布；为 Fn 键分配独立按键定义（`FN_INDEX 104`），彻底解除与 Menu 键的绑定冲突；设置面板自适应防溢出，在各类小配列及中英双语下保持整洁排版
- **实时 APM 与独立 HUD 胶囊悬浮窗**：高精度实时 APM 统计（滑动窗口 5~300 秒可调，**数值 = 窗口内的动作数**：60 秒窗口下点一次就是 1 APM，窗口调短也不会放大倍率）；采用独立多视口架构打造 **32 高、宽度贴合内容的超紧凑无边框置顶暗黑胶囊条**（显示项越多越宽，右侧不再留空），可与主程序无缝并存；显示实时 APM、今日最高峰值 APM 与今日敲击数（键盘 / 鼠标点击 / 移动距离三项可在设置里逐项开关）。**胶囊条本身只有数据、没有任何按钮**：按住拖动移动、双击呼出主程序、**右键打开它自己的设置窗口**（统计窗口长度、显示项、**缩放 60~400%**、**限制在屏幕内**、不透明度、重置峰值、呼出主程序、关闭悬浮窗）。**KDE 下「置顶」由自动写入的 KWin 规则强制生效**（Wayland 没有置顶协议，winit 的 `always_on_top` 是空实现），非 KDE 的 Wayland 桌面只能保持普通窗口层级
- **KPS 手速与按键发光监控悬浮窗**：参照 `osu-kps` 与 `KeysPerSecond` 实现的独立置顶透明悬浮窗；**KPS 速率只统计设置里监控的那些键**（打字与其它按键不会把数字抬起来，单键累计次数照旧各键各记）；提供**按住保持点亮 + 松开 50→250ms 淡出**的按键发光反馈（对齐 osu-kps 的 down/up 动画，**长按期间不会中途熄灭**）、**每个键格同时显示该键的累计次数与它自己的 KPS**、实时 KPS 速率、Max 峰值、平均 KPS（自上次重置起的会话平均，对齐 KeysPerSecond 的 AVG 计数器）与动态速率变色阶（**键格颜色对齐 osu-kps 的两条动画**：边框色相按该键自己的 KPS 经 2→4 次/秒的 sigmoid 插值渐入，按压频率降下来时沿原路缓慢退回；底板在按下瞬间亮起、随后 50→250ms 淡出——慢速按下闪浅灰、高速按下闪青绿）。**布局是可自由组合的几块 —— 键雨 / 键位 / 数据 / 分组 / 图**：最上面是**按键雨**（对齐 JipperKeyViewer 的 RainLayer，但这里是**无状态几何重建**：每帧从「每个键的按压区间」直接算出整条雨，按住期间**持续发射**、松手即停，已发射出去的部分**不停下**——长度定格后整条继续按原速上飘，前沿越过轨道顶后改从**底部**被逐段裁掉，直到整条出顶才消失（对齐 JipperKeyViewer 的 `sizeY = FinalSize.y - dropY + height`）；竖条从键格顶边向上长成连续一根，**条宽默认键格宽的 72%**（略窄于键格，两侧各留约 14% 的边，可在 20~100% 之间调）；渐隐是**面板上方一块固定的「滤镜区」**：轨道顶部往下、占轨道高度的一段（默认 25%，可在 5~90% 之间调）—— 位置与高度都是固定的，不随任何一条雨的长度、寿命、列号移动。雨条**进入这块区域的部分**才开始变淡，越靠上越透明、到轨道顶恰好消失；**区域下方一律完全实心**，所以刚长出来的短雨是干净的实心柱，条升到顶继续上飘时也只是从底部被裁、滤镜区始终钉在顶部不动（曲线用 smoothstep，两端导数为 0，不会有横向的折痕）；速度配置的是**走完整个轨道要多少毫秒**（200~20000，默认 1200 —— 换轨道高度不改观感）、轨道高度 16~1200 像素（默认 96）、键雨不透明度 0~100%，多排键位时所有排共用同一条轨道、**一层套一层**：宽度第 1 排原始、之后逐排 ×0.70 / ×0.49 / ×0.34 收窄，不透明度第 1 排刻意压到 0.35（明显淡于实心）后逐排抬到 0.72 / 0.92 / 1.00，**第 3 排起再换色相**（青 → 紫），第 5 排起完全不画 —— 因为各排共用同一条竖线、窄条落在宽条中心，必须让后面的排最实、最窄，中心才会呈现后面的颜色，否则第一排一实心就把整条糊成纯白、换色也看不出来；这样多排同列同时按下时，看到的是「淡而宽的底条 + 实而彩的窄心」，一眼数得出几排同时按着；**雨条颜色是固定的**（默认纯白，设置窗口里可取色自定义），**不随 KPS 热度变色** —— 雨是这一次按压的运动轨迹，跟着热度变色会让人误以为自己按得很快，也会和键格本身的发光混在一起看不出层次），再下面是键格（可多行；**每行缝隙等宽、按键左右对称**——两侧边距与键缝一样宽，右侧不会空出一大块；**按压弹跳**让按下的键格瞬间放大 7.5% 再回弹，对齐 JipperKeyViewer 的 KeyShapeLayer），中间一行数据（**当前 KPS · Max · 平均**，数字按实测宽度往后排，KPS 到两三位数也不会和标签挤在一起），**分组 KPS 行**（把键位任意拆组、逐组显示「组名 速率 KPS (次数)」，例如左手 A,S,D,F、右手 J,K,L,；——对齐 JipperKeyViewer 的 GroupId；写法是一行一组 `组名=键1,键2`，组名可省略），最下面是**整宽的 KPS 图**（KPS 与 APM 定位不同，窗口比胶囊条大得多）。**键雨与 KPS 图是两个互相独立的开关，三种组合都成立**：只开图 = osu-kps 式的经典柱状图；只开键雨 = JipperKeyViewer 式的纯击键轨迹；两者都开则既有瞬时轨迹也有历史趋势（信息量最高，是本项目的差异点）；都关则只留键格与数字，压缩成一条极简计时条。**KPS 图**（参照 osu-kps）：按**整秒分桶**的历史柱状图（每秒一根柱，峰值一秒后自然左移消失，不会拖尾）、叠一条平均线，悬停显示该时段内的最大 KPS，图时长可调（10~300 秒，默认 300）；**计算方式**可选 `硬算`（严格数统计窗口内的次数，稳定）或 `灵敏`（对齐 osu-kps：只看最近 2.5 秒、单次击键最多算 1.5，连击时贴近真实速率、停下来立刻回落）；**键格布局直接写在「监控按键」里**（零学习成本的一套小语法，设置窗口里是多行输入框）：**换行 = 分行**（不写换行时每行最多 12 个自动换行）；**空项 = 空位**（`,,H,J` 把 H、J 挪到第 3、4 列）；**数字前缀 = 宽度倍数**（`1.5H` 让 H 占 1.5 格、`4H` 占 4 格）；**自适应键宽**（可勾选开关）让**每一行各自平分整行宽度**（行内各键等宽）—— 如 5 格宽的行上放 `H,J`，两者各 2.5 格宽；哪一行写了宽度倍数则跳过那一行。**缩放**（60~400%）、**限制在屏幕内**、**固定位置**（开启后禁止拖动，默认关）、**始终置顶**（默认开；关掉后悬浮窗会像普通窗口一样被其他窗口盖住）都在**它自己的设置窗口**里（右键悬浮窗打开）；**键位设置**参照 osu-kps：填「键数」N 后点「设置键位」，程序会依次记录你按下的 N 个键作为监控键（默认键位是 `qwertyuiopasdfghjklzxcvbnm` 的前 N 个，如 6 键 = q,w,e,r,t,y，也可以点「默认键位」一键恢复）；按键格子 / 统计信息 / KPS 图 / 按键雨 / 分组 KPS 五块可分别开关；**重置**是个下拉菜单（对齐 osu-kps）：可分别清空**按键总次数 / 最大 KPS / KPS 图**，或一键**以上所有**（平均 KPS 也从头算）。两个悬浮窗都会**静默记忆上次拖放的位置**（写进配置文件，重启 / 重新登录后回到原位，无设置项；「限制在屏幕内」开启时恢复的位置若在屏幕外会被自动推回）。位置记忆与屏幕内限制在 Windows / X11 / KDE Wayland 上可用（KDE 走 KWin 脚本通道），其它 Wayland 桌面因协议限制不可用。悬浮窗与其设置窗口的文字都是白色，深色底上看得清；不读取任何其它程序的窗口状态
- **托盘常驻**：统计 / 设置 / 开机启动 / 退出；点击托盘图标打开统计窗口
- **只统计物理输入**：Windows 忽略注入输入（LLKHF_INJECTED），Linux 跳过 uinput 虚拟设备（与原版"区分真实模拟"一致）
- **开机启动**：Windows 写注册表 Run 键，Linux 写 `~/.config/autostart/*.desktop`
- **中英双语**：跟随系统语言，也可在设置里随时切换（或写进配置固定）
- **不向系统其他位置写文件**：只有配置与统计两个文件，删除即完成卸载

## 构建与安装

### Arch Linux

```bash
# 构建依赖：base-devel（系统一般自带）；运行依赖常见桌面已自带
cargo build --release
# 产物：target/release/kmcounter
```

**权限**：Linux 读取键盘需要 `input` 组权限：

```bash
sudo usermod -aG input $USER   # 然后重新登录
```

### Windows

```bash
cargo build --release
# 产物：target/release/kmcounter.exe（无需任何运行时依赖）
```

或直接在 GitHub Actions（push 后自动运行）下载构建产物。

在 Linux 上交叉编译 Windows 版（无需 sudo，用 llvm-mingw）：

```bash
# 1) 用户级 rustup + Windows 目标
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --no-modify-path
~/.cargo/bin/rustup target add x86_64-pc-windows-gnu

# 2) llvm-mingw 工具链（解压即用），并补上 rustc 需要的 libgcc/libgcc_eh
mkdir -p ~/opt && cd ~/opt
curl -LO https://github.com/mstorsjo/llvm-mingw/releases/download/20260922/llvm-mingw-20260922-ucrt-ubuntu-22.04-x86_64.tar.xz
tar -xf llvm-mingw-*.tar.xz && rm llvm-mingw-*.tar.xz && ln -sfn llvm-mingw-2026* llvm-mingw
mkdir -p ~/opt/mingw-compat && cd ~/opt/mingw-compat
ln -sf ~/opt/llvm-mingw/lib/clang/*/lib/windows/libclang_rt.builtins-x86_64.a libgcc.a
ln -sf ~/opt/llvm-mingw/x86_64-w64-mingw32/lib/libunwind.a libgcc_eh.a

# 3) 编译（产物 target/x86_64-pc-windows-gnu/release/kmcounter.exe）
cd /path/to/kmcounter
TC=~/.rustup/toolchains/stable-x86_64-unknown-linux-gnu
PATH="$HOME/opt/llvm-mingw/bin:$PATH" RUSTC="$TC/bin/rustc" RUSTFLAGS="-L $HOME/opt/mingw-compat" \
  "$TC/bin/cargo" build --release --target x86_64-pc-windows-gnu
```

产物只依赖 Windows 自带的系统 DLL（`kernel32`/`user32`/`gdi32`/`opengl32`…），不需要 VC++ 运行库。
在 Windows 本机上按同一路线构建时另有两个坑（已在真机验证）：① cargo 若继承了 `127.0.0.1` 的代理会连不上 crates.io，用 `cargo --config "http.proxy=''" fetch` 或把 `HTTPS_PROXY` 指到真实代理；② 主机工具链要用 **gnullvm/gnu**（自带或配合 llvm-mingw 的链接器），用默认的 MSVC 主机工具链编 GNU 目标会因为缺 `link.exe`（没装 VS）直接失败；
Cargo 特性开关：Linux 侧 `cargo build --features softshot` 可在无 GPU 环境离屏出图（见文末调试辅助）。

### 运行

```bash
kmcounter              # 常驻运行（托盘 + 统计窗口）
kmcounter --minimized  # 静默纯后台守护（仅托盘/悬浮窗，关闭主窗口后释放 GUI/显卡内存）
```

## 命令行

```text
kmcounter --stats        终端查看今日/总计统计、今日分时与最常用按键
kmcounter --export [路径]  导出每日数据 CSV（默认 ./kmcounter_export_日期.csv）
                             分时明细另存为 *_hourly.csv
kmcounter --import INI   导入原版 KMCounter 的 KMCounter.ini（UTF-16/UTF-8 均可）
                            按键按扫描码对应，鼠标距离按本机屏幕换算回像素；
                            已存在的日期不会覆盖，原版 [total] 与逐日数据不一致时不采用
kmcounter --reset        重置数据（1=仅今日 2=清空全部）
kmcounter --config PATH  指定配置文件路径（stats.json 存放在同目录）
kmcounter --minimized    启动为纯后台守护进程，不主动弹出主界面
kmcounter --version      显示版本
kmcounter --help         显示帮助
```

从原版迁移：把原版目录里的 `KMCounter.ini` 拷过来，退出正在运行的本程序后执行
`kmcounter --import KMCounter.ini`，即可把按天数据（含每个按键的计数）与鼠标统计导入
`stats.json`；原版的 `[history] storage`（保留天数）大于当前设置时会自动同步，避免旧数据被清理。

## 数据与配置

### 原版数据里的“几百公里”鼠标距离

原版的鼠标距离累加有个 bug（光标被程序强行挪动、或它每 10 分钟重载钩子时“上一次坐标”过期，
会把整屏跨度当成一次真实位移累加），少数日子会记成 200~500 km，而正常日子只有 0.4~1.4 km，
这些尖峰会把总计与趋势图彻底带偏。用 `tools/fix_move_outliers.py` 只清这几项：

```bash
python3 tools/fix_move_outliers.py stats.json --dry-run   # 先看要改哪些天
python3 tools/fix_move_outliers.py stats.json             # 实际写入（自动备份为 .bak）
```

它只把超阈值那几天的「鼠标移动距离」置 0（键盘敲击、每个按键计数、鼠标按键/滚轮全都不动），
总计里的鼠标距离同步扣减，写回时保持程序用的紧凑格式（`keys` 数组单行）。


数据默认就放在**程序所在目录**（`config.toml` 与 `stats.json`，和原版 KMCounter 一样是绿色便携式）：程序、配置、统计三者在一起，拷到哪台机器/哪块盘都能直接用；双系统共用同一块盘时，两个系统各放一份可执行文件、共用同一份数据即可。

| 情况 | 位置 |
| --- | --- |
| 默认（程序目录可写） | 可执行文件同级目录：`config.toml`、`stats.json` |
| 程序旁有 `datadir.txt` | 取该文件里写的目录（一行路径，支持 `~/`，`#` 注释）——适合「程序放系统盘、数据放移动盘/双系统共享盘」 |
| `--config PATH` | 以指定路径为准（`stats.json` 放在同目录） |
| 程序目录不可写（如装到 `/usr/bin`、`Program Files`） | 自动回退：Linux `~/.config/kmcounter/`，Windows `%APPDATA%\kmcounter\` |

首次切到程序目录时会**自动迁移**旧位置的数据（迁移动作写进日志；老版本升级无缝衔接）。用 `datadir.txt` 指定了目录时不做迁移，原位置的数据原样保留。

例如把程序放在系统盘、数据放共享盘（双系统各放一份可执行文件、共用同一个数据目录）：

```text
/tmp/kmc/datadir.txt        →  一行：/mnt/item/项目/run/KMCounter
/tmp/kmc/kmcounter          # Linux 程序
D:\KMCounter\datadir.txt     →  一行：E:\项目\run\KMCounter
D:\KMCounter\kmcounter.exe   # Windows 程序
```

注意程序目录里的数据会随 `cargo clean` 之类操作一起消失，长期使用建议放到固定文件夹（例如 `D:\KMCounter\`）。

`stats.json` 是「总计 + 按天 + 按小时」三层结构：每天一条汇总，外加**只在实际有输入的小时**建立的分时明细。按键计数写成单行数组（101 个数字铺成 101 行会让文件大十倍），实测一年约 **3–5 MB**（每天 8–13 KiB，视活跃小时数而定），超过 `history_days` 的旧数据（连同其分时明细）会自动删除，所以体积会稳定在这个量级不再增长。

`config.toml`（首次运行自动生成，全部可省略）：

```toml
language = "auto"      # auto | zh | en
history_days = 365     # 历史数据保留天数（上限 10000）
close_to_tray = true   # 点窗口关闭按钮：true=收起窗口继续统计，false=直接退出
skip_taskbar = true    # (Linux/KDE) 自动写入 KWin 规则：不在任务栏/Alt-Tab 显示，只留托盘
keep_on_top = false    # (Linux/KDE) 从托盘呼出时是否置顶；false 时靠激活置前，可能被其他窗口挡住
screen_w_mm = 0        # 显示器物理宽度（毫米），0 = 自动检测
screen_h_mm = 0        # 显示器物理高度（毫米），0 = 自动检测
screen_px_w = 0        # 主显示器像素宽度，0 = 自动（Linux 从 DRM 首选分辨率读，Windows 用 GetSystemMetrics）
hud_apm_show = false   # 是否显示独立 APM 胶囊悬浮窗
apm_window_secs = 60   # APM 滑动窗口大小（秒，5~300）。数值 = 窗口内动作数，不做倍率外推
hud_kps_show = false   # 是否显示独立 KPS 手速悬浮窗
kps_window_ms = 1000   # KPS 滑动窗口大小（毫秒，200~5000）。数值 = 窗口内监控键次数 ÷ 秒数
kps_keys = "Q, W, E, R" # KPS 监控按键（逗号分隔，速率只统计这些键）。
                       # 换行 = 分行；空项 = 空位；数字前缀 = 宽度倍数（1.5H、4H）
                       # 例：  E,R,Q,W,T,\nY,U,I,O,P,\nA,S,D,F,G,\nH,J
kps_key_count = 4      # 监控键数量（1~104）；支持按数量记忆自定义键表，命中标准配列键数时自动切布局
kps_show_hits = true   # KPS 悬浮窗是否显示按键累计敲击次数
kps_show_max = true    # KPS 悬浮窗是否显示 Max 峰值手速
kps_show_avg = true    # KPS 悬浮窗是否显示平均 KPS（自上次重置起）
kps_show_key_kps = true # 每个键格也显示该键自己的 KPS
kps_scale = 100        # KPS 悬浮窗缩放（60~400，%）
apm_scale = 100        # APM 胶囊条缩放（60~400，%）
apm_keep_in_screen = true   # APM：拖出屏幕自动推回
kps_keep_in_screen = true   # KPS：同上
kps_auto_width = false # KPS 键格自适应键宽：每一行各自平分整行宽度（如 H,J → 各 2.5 格；含显式宽度倍数的行跳过）
kps_method = "hard"    # KPS 计算方式：hard（硬算）| sensitive（灵敏，对齐 osu-kps）
kps_show_buttons = true # 显示按键格子
kps_show_stats = true  # 显示统计信息（当前 / Max / 平均）
kps_show_graph = true  # 显示 KPS 图
kps_graph_secs = 300   # KPS 图时长（10~300 秒）
kps_show_rain = false  # 按键雨：每次击键在键格上方升起一条轨迹（与 KPS 图互相独立，可只开其一）
kps_rain_width_pct = 72 # 键雨条宽占键格宽的百分比（20~100；默认 72 = 略窄于键格）
kps_rain_speed = 1200  # 键雨走完整个轨道要多少毫秒（200~20000）；改轨道高度不影响观感
kps_rain_height = 96   # 键雨轨道高度（像素，16~1200；0 = 自动取 96）
kps_rain_opacity = 85  # 键雨不透明度（0~100）
kps_rain_fade_pct = 25  # 滤镜区占轨道高度的百分比（5~90）：固定钉在轨道顶部，雨进入后越靠上越透明
kps_rain_color = [255, 255, 255] # 键雨颜色（RGB）。不随 KPS 热度变色，恒定一种颜色
kps_key_bounce = true  # 键格按压弹跳：按下瞬间放大再回弹（对齐 JipperKeyViewer 的 KeyShapeLayer）
kps_groups = ""        # 分组 KPS：一行一组，格式 组名=A,S,D,F（组名可省略）
kps_show_groups = false # KPS 悬浮窗是否显示分组 KPS 行
hud_lock_pos = false     # 固定位置：开启后禁止拖动悬浮窗（默认关）
hud_always_on_top = true  # 始终置顶：关掉后 HUD 可被其他窗口盖住（默认开）
apm_hud_opacity = 94   # APM 悬浮窗背景不透明度（0~100；0 = 底板与外框消失，只剩文字）
kps_hud_opacity = 94   # KPS 悬浮窗背景不透明度（0~100；0 = 底板与外框消失，只剩键格与文字）
apm_show_keys = true   # APM 悬浮窗显示键盘敲击数
apm_show_clicks = true # APM 悬浮窗显示鼠标点击数
apm_show_dist = true   # APM 悬浮窗显示鼠标移动距离
limit_move_km = 20     # 某小时鼠标移动超过该值（公里）则该小时作废（原始值仍记录，只是不计入当日/总计；0 = 关闭）
limit_clicks = 0       # 某小时鼠标点击总数（左+右+中+侧）超过该值则作废（0 = 关闭）
limit_keystrokes = 0   # 某小时键盘敲击总数超过该值则作废（0 = 关闭）
font_path = ""         # 中文字体文件路径，留空自动查找
autostart = false      # 开机启动（托盘菜单管理）

[layout]
key_w = 52             # 键宽（像素）
key_h = 45             # 键高（像素）
key_spacing = 2        # 键间距（像素）
h_spacing = 10         # 区域水平间距（像素）
keyboard_layout = "104" # 键盘配列: "104" | "98" | "87" | "75" | "68" | "64" | "60"
```

配置文件解析失败时会先备份为 `config.toml.bak` 再用默认值运行（不会当成首次运行，也不会静默丢掉你手改的内容）。

## 调试辅助

> 提示：如果用**另一个目录**里的副本（默认配置 `skip_taskbar = false`）做测试，它会顺带把 KDE 的 KWin「跳过任务栏」规则删掉 —— 正式运行的那份配置里是 `true`，再启动一次正式副本即可恢复；测试副本请把它自己的 `skip_taskbar` 也设为 `true` 以免互相影响。

以下环境变量用于界面调试与自动化截图（普通使用无需关心）：

```bash
# 启动时展开底部面板 / 指定起始页 / 启动后收起（可逗号组合）：
#   stats | settings | both  → 展开底部面板；trend → 起始页为趋势；min → 启动后收起
KMCOUNTER_START_PANELS=stats,trend kmcounter

# 启动后自动连拍 3 张窗口截图（PPM 格式，可用 ImageMagick 转 PNG）
KMCOUNTER_SCREENSHOT=/tmp/shot kmcounter   # 生成 /tmp/shot-1.ppm 等

# N 秒后模拟托盘“退出”命令（验证退出与保存路径）
KMCOUNTER_AUTO_EXIT_SECS=10 kmcounter

# N 秒后模拟“系统关机”（验证关机前保存并主动退出）
KMCOUNTER_FAKE_SHUTDOWN_AFTER_SECS=10 kmcounter

# N 秒后模拟“KDE 会话管理器报告会话正在关闭”（验证窗口在托盘状态也能及时保存退出）
KMCOUNTER_FAKE_SHUTTINGDOWN_AFTER_SECS=10 kmcounter

# N 秒后模拟“桌面开始注销”（不真的注销；配合 KMCOUNTER_FAKE_CLOSE_AFTER_SECS 可验证
# 「注销时的关闭请求应直接退出而不是收起托盘」）
KMCOUNTER_FAKE_LOGOUT_AFTER_SECS=5 KMCOUNTER_FAKE_CLOSE_AFTER_SECS=10 kmcounter

# N 秒后模拟“点击窗口关闭按钮”（可逗号分隔多次，验证收起/呼出循环）
KMCOUNTER_FAKE_CLOSE_AFTER_SECS=8,24 kmcounter

# N 秒后自动切到另一个页面 / 打印布局锚点数值（排查布局位移）
KMCOUNTER_SWITCH_PAGE_AFTER_SECS=6 KMCOUNTER_LAYOUT_LOG=1 kmcounter

# 打开即选中某小时 / 某个历史视图（0=总计 1=今日 2=昨天…）、趋势页初始粒度
KMCOUNTER_HOUR=9 KMCOUNTER_VIEW_IDX=1 KMCOUNTER_GRAN=hour kmcounter

# 打印各容器（卡片/图表/两块面板）的矩形，排查对齐问题
KMCOUNTER_GEO_LOG=1 kmcounter
```

没有可用 GPU 的机器（CI、纯远程）可以用软件光栅化直接出图——不依赖窗口系统与 OpenGL：

```bash
python3 tools/demo_stats.py /tmp/demo            # 生成 76 天演示数据（不含任何真实数据）
KMCOUNTER_SHOT_STATS=/tmp/demo/stats.json KMCOUNTER_SHOT_DIR=/tmp/shots \
  cargo test --release --features softshot -- --ignored --nocapture render_readme_shots
# KMCOUNTER_SHOT_W 可指定窗口宽度（默认 1260），会输出 8 张 PPM（heatmap/expand/hour/…/trend）
```

## 平台说明

### Linux

- 输入捕获使用 **evdev**（`/dev/input/event*`），在 X11 与 Wayland 下都能全局统计，并支持设备热插拔
- 托盘使用 **StatusNotifierItem**（DBus）：KDE、Cinnamon、XFCE、Hyprland+waybar 等开箱即用；GNOME 需要安装 AppIndicator 支持扩展。托盘不可用时程序自动退化为普通窗口模式（关闭窗口即退出）
- **Wayland 的窗口限制**（winit 平台限制，非本程序可绕过）：程序无法隐藏窗口，点关闭按钮改为最小化。在 **KDE** 上程序会配合自动写入的 KWin 规则（`skip_taskbar = true`）实现「只在托盘」：窗口不进任务栏、不进 Alt-Tab，托盘点击/二次启动时用 KWin 脚本自动恢复窗口。非 KDE 的 Wayland 桌面没有可用的「跳过任务栏」协议，窗口会留在任务栏，恢复请点任务栏条目
- 规则写入 `~/.config/kwinrulesrc`（首次修改前备份为 `.bak`，只增删带 `KMCounter-rs (auto)` / `KMCounter-rs HUD (auto)` 标记的两条规则，不影响你的其他规则）；关闭 `skip_taskbar` 即两条一起自动移除。HUD 那条规则（标题含 `KMC -` 的窗口）额外带 `above=true` **强制置顶**，弥补 Wayland 下 winit 的 `always_on_top` 空实现；两个悬浮窗的设置窗口标题同样是 `KMC - …`，因此也跟随这条规则（置顶、不进任务栏/Alt-Tab）；呼出/收起窗口的 KWin 脚本只作用于**主窗口**，不会去动悬浮窗与设置窗口
- 显示器物理尺寸从 DRM 的 EDID 自动读取，无法读取时可在设置中手动指定
- 统计界面按需独立运行在 `--ui` 子进程中（基于 OpenGL / eframe/glow）：仅打开主界面或悬浮窗时按需启动，关闭即释放显卡驱动栈与中文字库；守护进程端纯无头常驻（可搭配 `--minimized` 实现无界面后台统计，常驻仅约十余 MB RSS）

### Windows

- 输入捕获使用 **WH_KEYBOARD_LL / WH_MOUSE_LL** 低级钩子，逻辑与原版逐条对应（抬起计次、忽略注入输入、滚轮每条消息计 1）
- 托盘为原生 `Shell_NotifyIconW` 实现（`NOTIFYICON_VERSION_3`）：左键点击打开统计窗口，右键弹菜单；
  处理了 Explorer 重启广播（`TaskbarCreated`）——否则任务栏重启后图标会残留但点击无响应
- 点 × 收起窗口后，从托盘呼出**不依赖渲染循环**：直接 `ShowWindow`/`SetForegroundWindow`（隐藏窗口在 Windows 上收不到重绘，egui 的 Viewport 命令可能无人处理）。主窗口按确定特征识别（winit 窗口类 `Window Class` 或标题前缀 `KMCounter-rs`），并跳过 OpenGL 驱动的像素格式假窗口（`NVOpenGLPbuffer`）、winit 消息窗口、输入法窗口；句柄使用后自检，识别错误时丢弃并重新查找——否则会出现日志显示成功、窗口却未出现的情况
- 托盘左键同时接受 `WM_LBUTTONUP` 与 `NIN_SELECT`/`NIN_KEYSELECT`（键盘或部分系统位置只发后者）
- 从终端启动时保留控制台（`GetConsoleProcessList` 判断），双击/自启才隐藏黑窗口，便于 `RUST_LOG=kmcounter=debug` 排查

## 与原版的主要差异

| 项目 | 原版 (AHK) | 本版本 |
| --- | --- | --- |
| 平台 | Windows | Windows + Linux |
| 数据存储 | `KMCounter.ini`（按天 INI 节） | `stats.json`（按天 JSON） |
| 键盘布局 | 无 PrtSc / ScrLk / Pause 三个键 | 补齐这三个键（历史统计里记在“布局外”的计数会在启动时自动迁回） |
| 统计窗口列 | 今日/本周/本月/总计（仅今日与总计有数据） | 今日/总计 + 键盘四分区细分 |
| 跨夜处理 | 重启进程 | 进程内自动滚动，无需重启 |
| 键盘布局定制 | 修改代码 LoadControlList | 配置文件 `[layout]` 尺寸（行列结构内置） |
| 每日数据不足 100 键时 | 弹窗提示 | 界面内常驻提示 |
| 钩子每 10 分钟重载 | 有（对抗 AHK 按键映射） | 无（Linux 不需要；Windows 钩子次序问题在实践中少见） |
| `--stats` / `--reset` | 无 | 有（终端查看与重置） |
| 趋势图表（时/日/周/月/年曲线） | 无 | 有（趋势页，双 Y 轴平滑曲线 + 每小时粒度） |
| 分时统计 | 无 | 有（按小时明细：整点筛选、24 小时分布条、本小时环比、`--stats` 分时、`--export` 分时 CSV） |
| 环比汇总 / CSV 导出 | 无 | 有（等长窗口对比 + `--export`） |
| 关闭按钮 | 隐藏到托盘（Windows） | 隐藏到托盘（Win/X11）；KDE Wayland 下配合 KWin 规则实现同样的「只在托盘」 |

## 附：Windows 侧排查工具

`tools/windows/` 下是从 Windows 真机排查「托盘呼出失败」时留下的脚本与结论（PowerShell，需在 Windows 上跑）：

| 文件 | 用途 |
| --- | --- |
| `WINDOWS-NOTES.md` | 该问题的完整排查报告（复现步骤、根因、改动、真机验证结果） |
| `winscan.ps1` | 列出某进程所有顶层窗口（类名/标题/可见性/矩形），确认主窗口是哪一只 |
| `probe.ps1` | 向窗口发 `WM_APP_TRAY`（模拟托盘左键）或 `WM_CLOSE`（模拟点 ×） |
| `trayrect.ps1` | 用 `Shell_NotifyIconGetRect` 问 shell 要托盘图标位置 |
| `realmouse.ps1` | DPI 感知的真实鼠标移动/点击 |
| `cycle.ps1` | 自动跑 N 轮「点 × → 托盘呼出」并打印主窗口可见性 |
| `simfind.ps1` | 复现主窗口识别逻辑（与程序内判据一致） |

## 许可

本项目以 **GPL-3.0** 授权（见 [`LICENSE`](LICENSE)，`Cargo.toml` 中同样声明为 `GPL-3.0`）。

## 致谢

- 原版 [KMCounter](https://github.com/telppa/KMCounter) by telppa（本项目为其行为在 Rust 上的重建实现，配色与交互均参照原版）
- 原版热力图思路源自 [fwt](https://www.autoahk.com/archives/35133)
