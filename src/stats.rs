//! 统计数据的存储模型：总计 / 按天 / 按小时 三层桶 + JSON 持久化 + 超期清理。
//!
//! 与原版一致：鼠标各计数按“抬起”计次，键盘按“抬起”计次（仅物理输入）；
//! 鼠标移动先累计像素，显示时用屏幕物理宽度换算成米。
//!
//! 三层共用同一种桶（[`BucketStats`]）：`total`（全历史总计，含分时累计）、
//! `days[date]`（某天）、`days[date].hours[h]`（某天的某一小时）。
//! 小时明细只为“出现过输入”的小时建立，空闲小时不占空间。

use crate::keys::{N_KEYS, KEYS};
use chrono::{Duration, Local, Timelike};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

pub fn today_string() -> String {
    Local::now().format("%Y%m%d").to_string()
}

/// 一天中的小时数（分时统计的桶数）
pub const HOURS_PER_DAY: usize = 24;

#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct MouseStats {
    /// 鼠标移动累计像素
    #[serde(default)]
    pub move_px: f64,
    #[serde(default)]
    pub lb: u64,
    #[serde(default)]
    pub rb: u64,
    #[serde(default)]
    pub mb: u64,
    /// 侧键（X1/X2 合并）
    #[serde(default)]
    pub xb: u64,
    #[serde(default)]
    pub wheel: u64,
    #[serde(default)]
    pub hwheel: u64,
}

/// 一个统计桶：总计、某天、某小时共用同一形状
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct BucketStats {
    #[serde(default)]
    pub keystrokes: u64,
    /// 每个布局按键的计数，下标 = keys.rs 中的按键索引
    #[serde(default = "default_keys", with = "keys_compact")]
    pub keys: Box<[u64]>,
    /// 布局之外的按键（多媒体键、厂商自定义键等），键名 = "win:822" / "lin:114"
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub other: BTreeMap<String, u64>,
    #[serde(default)]
    pub mouse: MouseStats,
    /// 分时数据校验未通过（超过阈值）→ 该小时整体作废：
    /// 原始数值仍然保留在桶里（便于事后核对），但不再计入当日/总计。
    #[serde(default, skip_serializing_if = "is_false")]
    pub invalid: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_keys() -> Box<[u64]> {
    vec![0u64; N_KEYS].into_boxed_slice()
}

impl Default for BucketStats {
    fn default() -> Self {
        BucketStats {
            keystrokes: 0,
            keys: default_keys(),
            other: BTreeMap::new(),
            mouse: MouseStats::default(),
            invalid: false,
        }
    }
}

impl BucketStats {
    pub fn add_key(&mut self, idx: usize) {
        if idx < self.keys.len() {
            self.keys[idx] += 1;
        }
        self.keystrokes += 1;
    }

    pub fn add_other_key(&mut self, id: &str) {
        *self.other.entry(id.to_string()).or_insert(0) += 1;
        self.keystrokes += 1;
    }

    pub fn add_mouse(&mut self, ev: &MouseEv) {
        match *ev {
            MouseEv::LeftUp => self.mouse.lb += 1,
            MouseEv::RightUp => self.mouse.rb += 1,
            MouseEv::MiddleUp => self.mouse.mb += 1,
            MouseEv::XUp => self.mouse.xb += 1,
            MouseEv::Wheel => self.mouse.wheel += 1,
            MouseEv::HWheel => self.mouse.hwheel += 1,
            MouseEv::MovePx(d) => self.mouse.move_px += d,
        }
    }

    /// 键计数（越界返回 0）
    pub fn key_count(&self, idx: usize) -> u64 {
        self.keys.get(idx).copied().unwrap_or(0)
    }

    /// 鼠标按键次数（左 + 右 + 中 + 侧键，不含滚轮/横滚）
    pub fn mouse_clicks(&self) -> u64 {
        self.mouse.lb + self.mouse.rb + self.mouse.mb + self.mouse.xb
    }

    /// 从本桶里减去另一个桶（用于把作废的小时从当日/总计中扣回）
    pub fn subtract(&mut self, o: &BucketStats) {
        self.keystrokes = self.keystrokes.saturating_sub(o.keystrokes);
        for (i, n) in o.keys.iter().enumerate() {
            if let Some(v) = self.keys.get_mut(i) {
                *v = v.saturating_sub(*n);
            }
        }
        for (k, n) in &o.other {
            if let Some(v) = self.other.get_mut(k) {
                *v = v.saturating_sub(*n);
                if *v == 0 {
                    self.other.remove(k);
                }
            }
        }
        let m = &mut self.mouse;
        let o = &o.mouse;
        m.move_px = (m.move_px - o.move_px).max(0.0);
        m.lb = m.lb.saturating_sub(o.lb);
        m.rb = m.rb.saturating_sub(o.rb);
        m.mb = m.mb.saturating_sub(o.mb);
        m.xb = m.xb.saturating_sub(o.xb);
        m.wheel = m.wheel.saturating_sub(o.wheel);
        m.hwheel = m.hwheel.saturating_sub(o.hwheel);
    }
}

/// 分时校验阈值：某个小时超过阈值即整体作废（原始数值保留，但不计入当日/总计）。
/// 0 表示关闭该项校验。
#[derive(Clone, Copy, Debug, Default)]
pub struct HourLimits {
    /// 鼠标移动（像素；由配置里的公里数换算而来）
    pub move_px: f64,
    /// 鼠标点击总数（左+右+中+侧）
    pub clicks: u64,
    /// 键盘敲击总数
    pub keystrokes: u64,
}

impl HourLimits {
    /// 从配置构造：公里用界面同一套换算（米 = 像素 × 屏宽毫米 / 屏宽像素 / 1000）换成像素
    pub fn from_config(cfg: &crate::config::Config, px_per_meter: f64) -> HourLimits {
        HourLimits {
            move_px: if cfg.limit_move_km > 0.0 && px_per_meter > 0.0 {
                cfg.limit_move_km * 1000.0 * px_per_meter
            } else {
                0.0
            },
            clicks: cfg.limit_clicks,
            keystrokes: cfg.limit_keystrokes,
        }
    }

    fn exceeded(&self, b: &BucketStats) -> Option<&'static str> {
        if self.move_px > 0.0 && b.mouse.move_px > self.move_px {
            return Some("鼠标移动距离");
        }
        if self.clicks > 0 && b.mouse.lb + b.mouse.rb + b.mouse.mb + b.mouse.xb > self.clicks {
            return Some("鼠标点击次数");
        }
        if self.keystrokes > 0 && b.keystrokes > self.keystrokes {
            return Some("键盘敲击次数");
        }
        None
    }
}

/// 实时手速与当日峰值跟踪器（Actions Per Minute / 每分钟操作数）
#[derive(Debug)]
pub struct ApmTracker {
    /// 滑动窗口内的动作时间戳队列
    actions: VecDeque<Instant>,
    /// 今日峰值 APM
    today_peak: u32,
    /// 峰值对应的日期（YYYYMMDD）
    peak_date: String,
}

impl ApmTracker {
    pub fn new(today: &str, initial_peak: u32) -> Self {
        ApmTracker {
            actions: VecDeque::new(),
            today_peak: initial_peak,
            peak_date: today.to_string(),
        }
    }

    /// 记录一次动作（击键或鼠标点击），返回 (当前APM, 今日峰值)
    pub fn record(&mut self, date: &str, window_secs: u32) -> (u32, u32) {
        let now = Instant::now();
        self.actions.push_back(now);
        self.cleanup(now, date, window_secs);
        (self.calc_apm(), self.today_peak)
    }

    /// 获取当前实时 APM 与当日峰值
    pub fn get(&mut self, date: &str, window_secs: u32) -> (u32, u32) {
        let now = Instant::now();
        self.cleanup(now, date, window_secs);
        (self.calc_apm(), self.today_peak)
    }

    /// 清理滑动窗口外的过期动作，并维护跨天峰值
    fn cleanup(&mut self, now: Instant, date: &str, window_secs: u32) {
        if self.peak_date != date {
            self.peak_date = date.to_string();
            self.today_peak = 0;
            self.actions.clear();
            return;
        }
        let window = std::time::Duration::from_secs(window_secs.max(1) as u64);
        while let Some(&front) = self.actions.front() {
            if now.saturating_duration_since(front) > window {
                self.actions.pop_front();
            } else {
                break;
            }
        }
        let current = self.calc_apm();
        if current > self.today_peak {
            self.today_peak = current;
        }
    }

    /// 数值 = 滑动窗口内的动作数，**不做倍率外推**：
    /// - 60 秒窗口下就是标准 APM（点一次 = 1，不会像以前那样 ×12）；
    /// - 更长的窗口只是更平滑；
    /// - 窗口调短时也不会把单次动作放大（旧版 5 秒窗口 "点一次 +12" 就是这么来的）。
    fn calc_apm(&self) -> u32 {
        self.actions.len() as u32
    }

    #[allow(dead_code)]
    pub fn peak(&self) -> u32 {
        self.today_peak
    }

    pub fn reset_peak(&mut self) {
        self.today_peak = 0;
    }
}

/// osu-kps 的激活插值（`main.cpp` 的 `_interpolate` 的比值部分）：
/// `x < t1` 时 0（不激活），到 `t2` 时约 0.8，之后按 sigmoid 趋近 1。
/// 两条颜色动画（速度→颜色、松开→淡出）都用它，保证行为和原项目一致。
pub fn osu_ramp(x: f64, t1: f64, t2: f64) -> f32 {
    if x < t1 || t2 <= t1 {
        return 0.0;
    }
    let crt = x - t1;
    const RATIO_T2: f64 = 0.9; // 在 t2 处 sigmoid 取到 0.9（映射后约 0.8）
    let a = -(1.0 / RATIO_T2 - 1.0).ln() / (t2 - t1);
    let sigmoid = 1.0 / (1.0 + (-(a * crt)).exp());
    (((sigmoid - 0.5) * 2.0) as f32).clamp(0.0, 1.0)
}

/// 按键热度：按该键自己的 KPS 插值（对齐 osu-kps：阈值 2.0 / 4.0）
pub fn kps_key_heat(per_key_kps: f64) -> f32 {
    osu_ramp(per_key_kps, 2.0, 4.0)
}

/// 一组被一起统计的键（对齐 JipperKeyViewer 的 GroupId）：
/// 只看这几键的合计 KPS，用来分开看左手 / 右手、主键区 / 副键区。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KpsGroup {
    /// 组名（用户写 `左手=A,S,D,F` 时是 "左手"；只写 `A,S,D,F` 时自动取 "A,S,D,F"）
    pub name: String,
    /// 组内键名（原始写法，查询时再规范化）
    pub keys: Vec<String>,
}

/// 一组键的实时状态
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KpsGroupInfo {
    pub name: String,
    /// 组内累计击打次数
    /// 该组的累计击打次数。
    ///
    /// **HUD 上不再显示它**（用户要求分组行格式与总 KPS 一致：只留「组名 12 KPS」），
    /// 但保留在结构里：导出 / 分区统计都可能用到。
    #[allow(dead_code)]
    pub hits: u64,
    /// 组内合计 KPS（按当前计算方式与统计窗口）
    pub kps: f64,
}

/// 解析分组定义：一行一组，`组名=A,S,D,F` 或 `A,S,D,F`（组名省略时用键名拼出来）。
/// 空行 / 空组忽略；组名两侧空白去掉。
pub fn parse_kps_groups(spec: &str) -> Vec<KpsGroup> {
    let mut out: Vec<KpsGroup> = Vec::new();
    for line in spec.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (name, rest) = match line.split_once('=') {
            Some((n, r)) => (n.trim().to_string(), r),
            None => (String::new(), line),
        };
        let keys: Vec<String> = rest
            .split(',')
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if keys.is_empty() {
            continue;
        }
        let name = if name.is_empty() { keys.join(",") } else { name };
        out.push(KpsGroup { name, keys });
    }
    out
}

/// 监控按键的实时状态
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KpsKeyInfo {
    pub name: String,
    /// 累计击打次数
    pub hits: u64,
    /// 当前是否**按住中**（输入层的按住 / 松开事件维护；悬浮窗「长按保持点亮」用）
    pub held: bool,
    /// 该键自己的 KPS（按当前计算方式与统计窗口）
    pub kps: f64,
    /// 发光强度（0~1）：按住期间为 1；松开后沿 osu-kps 的 50→250ms 曲线淡出。
    /// （没有松开事件来源时，退回「按下窗口内满亮」的近似）
    pub glow: f32,
}

/// KPS 计算方式（对齐 osu-kps 的「硬算 / 灵敏」）
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum KpsMethod {
    /// 硬算：数统计窗口内的击键次数（稳定）
    #[default]
    Hard,
    /// 灵敏：对齐 osu-kps 的 `kps_implement_sensitive` —— 只看最近 2.5 秒的记录，
    /// 从新到旧累加次数 k，取 `min(k × 1.5, k / 距现在最远那次的时间)` 的最大值：
    /// 单次击键最多显示 1.5（不会虚高），连击时贴近真实速率，停下来后立刻往下掉。
    Sensitive,
}

impl KpsMethod {
    pub fn from_config(s: &str) -> Self {
        match s {
            "sensitive" => Self::Sensitive,
            _ => Self::Hard,
        }
    }
    pub fn as_config(self) -> &'static str {
        match self {
            Self::Hard => "hard",
            Self::Sensitive => "sensitive",
        }
    }
}

/// KPS 图的历史条数上限（一秒一条）——对齐 osu-kps 的 300 条（近 5 分钟）
pub const KPS_HISTORY_MAX: usize = 300;
/// 「灵敏」方式只看最近这么长的记录（对齐 osu-kps 的 considered_length = 2.5s）
const SENSITIVE_CONSIDERED: std::time::Duration = std::time::Duration::from_millis(2500);

/// 键名归一后的"规范名"：左右修饰键合并到 shift / ctrl / alt。
/// 监控列表、单键计数、单键 KPS 都用这个口径，避免"监控 Shift 却按了 LShift 不算"。
fn canonical_kps_key(norm: &str) -> String {
    match norm {
        "lshift" | "rshift" => "shift".into(),
        "lctrl" | "rctrl" => "ctrl".into(),
        "lalt" | "ralt" => "alt".into(),
        _ => norm.to_string(),
    }
}

/// KPS (Keys Per Second / 按键每秒) 跟踪器（参照 osu-kps 与 KeysPerSecond）
/// 把时刻**向下取整到 `period` 的网格**（相位取自挂钟；`Instant` 没有纪元）。
///
/// KPS 图的渲染契约是"一个时间片内图形完全静止"，所以网格必须锚在挂钟上：
/// 同一个片内两次调用得到同一个 `end` → 命中缓存；跨片则整体左移一根柱。
fn grid_floor(now: Instant, period: std::time::Duration) -> Instant {
    let pn = period.as_nanos().max(1);
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let rem = (unix % pn) as u64;
    now.checked_sub(std::time::Duration::from_nanos(rem))
        .unwrap_or(now)
}

pub struct KpsTracker {
    actions: VecDeque<Instant>,
    today_peak: f64,
    peak_date: String,
    /// 监控键最近按下的时间戳（用于界面发光点亮反馈）
    recent_presses: BTreeMap<String, Instant>,
    /// 当前**按住中**的键（输入层的按住 / 松开事件维护；与计次解耦）——「长按保持点亮」用
    held: BTreeSet<String>,
    /// 各键最近一次**松开**的时刻 —— 松开后 50→250ms 淡出用
    recent_releases: BTreeMap<String, Instant>,
    /// 键雨：每个键的按压区间队列（按下时刻, 松开时刻；None = 还按着）。
    /// 渲染层按住期间以固定距离间隔持续发射短条、松手即停 ——
    /// 区间彼此独立，快速连击是两串而不是连成一串。
    press_spans: BTreeMap<String, VecDeque<(Instant, Option<Instant>)>>,
    /// 监控键累计按压次数
    key_hits: BTreeMap<String, u64>,
    /// 每个监控键自己的击键时刻（单键 KPS 用）
    key_times: BTreeMap<String, VecDeque<Instant>>,
    /// 监控键集合（规范化后的键名）。**速率只统计这些键**，与 osu-kps / KeysPerSecond
    /// 一致：否则打字时的普通按键也会把 KPS 抬起来；
    /// 空集合 = 不过滤（兜底，保持没有配置监控键时的旧行为）。
    monitored: BTreeSet<String>,
    /// 本次会话（自上次重置 / 跨天）起算的监控键动作数，用于平均 KPS
    session_actions: u64,
    /// 上面那个计数的起点时刻
    session_start: Instant,
    /// 计算方式（硬算 / 灵敏）
    method: KpsMethod,
    /// KPS 图：**不攒采样**，按"固定像素宽的时间片"从按键记录现算（见 `history_bars`）。
    /// 只缓存"当前片"的结果，片内重复取用不重算。
    graph_cache: Option<(Instant, Vec<f64>)>,
    /// 「重置 → KPS 图」的清零点：早于它的柱子一律画 0
    graph_reset_at: Option<Instant>,
}

/// 某规范修饰键名（`shift` / `ctrl` / `alt`）下是否仍有任一侧物理键处于按住状态。
fn any_canonical_side_held(held: &BTreeSet<String>, canon: &str) -> bool {
    match canon {
        "shift" => held.contains("lshift") || held.contains("rshift"),
        "ctrl" => held.contains("lctrl") || held.contains("rctrl"),
        "alt" => held.contains("lalt") || held.contains("ralt"),
        _ => held.contains(canon),
    }
}

impl KpsTracker {
    pub fn new(today: &str) -> Self {
        KpsTracker {
            actions: VecDeque::new(),
            today_peak: 0.0,
            peak_date: today.to_string(),
            recent_presses: BTreeMap::new(),
            held: BTreeSet::new(),
            recent_releases: BTreeMap::new(),
            press_spans: BTreeMap::new(),
            key_hits: BTreeMap::new(),
            key_times: BTreeMap::new(),
            monitored: BTreeSet::new(),
            session_actions: 0,
            session_start: Instant::now(),
            method: KpsMethod::Hard,
            graph_cache: None,
            graph_reset_at: None,
        }
    }

    /// 设置计算方式（配置变化时调用）
    pub fn set_method(&mut self, method: KpsMethod) {
        self.method = method;
    }

    pub fn method(&self) -> KpsMethod {
        self.method
    }

    /// 更新监控键列表（配置变化 / 启动时调用）。键名按 [`normalize_kps_key`] 归一，空项忽略。
    pub fn set_monitored(&mut self, keys: &[String]) {
        let set: BTreeSet<String> = keys
            .iter()
            .map(|k| normalize_kps_key(k))
            .filter(|k| !k.is_empty())
            .collect();
        if set != self.monitored {
            log::debug!("KPS 监控键更新为 {set:?}");
            self.monitored = set;
        }
    }

    /// 记录一次动作（击键或鼠标），key_id 比如 "Z", "Space", "M1"。
    /// 返回 (当前 KPS, 今日峰值)，两个都是 f64（灵敏方式是小数）。
    pub fn record(&mut self, date: &str, key_id: &str, window_ms: u32) -> (f64, f64) {
        let now = Instant::now();
        let norm = normalize_kps_key(key_id);
        let canon = canonical_kps_key(&norm);
        // 速率只统计监控键（未配置监控键时退化为统计全部动作）
        let counted =
            self.monitored.is_empty() || self.monitored.contains(&norm) || self.monitored.contains(&canon);
        if counted {
            self.actions.push_back(now);
            self.session_actions += 1;
            if !norm.is_empty() {
                self.key_times.entry(norm.clone()).or_default().push_back(now);
                if canon != norm {
                    self.key_times.entry(canon.clone()).or_default().push_back(now);
                }
            }
        }
        if !norm.is_empty() {
            self.recent_presses.insert(norm.clone(), now);
            *self.key_hits.entry(norm.clone()).or_insert(0) += 1;
            if canon != norm {
                self.recent_presses.insert(canon.clone(), now);
                *self.key_hits.entry(canon.clone()).or_insert(0) += 1;
            }
        }
        self.cleanup(now, date, window_ms);
        (self.calc_kps(&self.actions, now, window_ms), self.today_peak)
    }

    /// 更新某键的「按住」状态（输入层在按下 / 松开时调用）。
    /// 与 [`record`](Self::record) 完全解耦：不计次、不动 KPS、不落盘 ——
    /// 悬浮窗的「长按保持点亮」靠它 + `recent_releases` 实现。
    /// 测试专用：把一次击键按「距今 age」写入时间轴（键雨截图要层次，不能全顶在最底下）。
    /// 走插入排序保持队列升序 —— `recent_hits` / `calc_kps` 都依赖这个前提。
    #[cfg(feature = "softshot")]
    pub fn debug_push_key_aged(&mut self, key_id: &str, age: std::time::Duration) {
        let now = Instant::now();
        let t = now.checked_sub(age).unwrap_or(now);
        let norm = normalize_kps_key(key_id);
        let canon = canonical_kps_key(&norm);
        if !norm.is_empty() {
            let q = self.key_times.entry(norm.clone()).or_default();
            let pos = q.iter().position(|x| *x > t).unwrap_or(q.len());
            q.insert(pos, t);
            *self.key_hits.entry(norm.clone()).or_insert(0) += 1;
            if canon != norm {
                let cq = self.key_times.entry(canon.clone()).or_default();
                let cpos = cq.iter().position(|x| *x > t).unwrap_or(cq.len());
                cq.insert(cpos, t);
                *self.key_hits.entry(canon).or_insert(0) += 1;
            }
        }
        let pos = self.actions.iter().position(|x| *x > t).unwrap_or(self.actions.len());
        self.actions.insert(pos, t);
    }

    /// 测试专用：只往 KPS 图的动作时间轴补一条「距今 age」的记录，
    /// **不动**键格的次数 / 单键 KPS（截图要给历史图铺数据，又不希望键格数字失真）。
    #[cfg(feature = "softshot")]
    pub fn debug_push_action_aged(&mut self, age: std::time::Duration) {
        let now = Instant::now();
        let t = now.checked_sub(age).unwrap_or(now);
        let pos = self.actions.iter().position(|x| *x > t).unwrap_or(self.actions.len());
        self.actions.insert(pos, t);
        self.graph_cache = None;
    }

    /// 测试专用：清空 KPS 的全部时间轴（动作 / 单键时间 / 次数）与图缓存。
    /// 截图脚本每帧要「重建同一场景」，不清就会一帧叠一帧，KPS 越拍越高。
    #[cfg(feature = "softshot")]
    pub fn debug_reset_kps(&mut self) {
        self.actions.clear();
        self.key_times.clear();
        self.key_hits.clear();
        self.press_spans.clear();
        // 按下/松开时刻也要清：query_keys 在没有任何时间轴信息时会退回用它算 glow，
        // 不清就会出现「键格已被这一次 reset 清空、却仍有几个格子亮着」的残影
        //（踩过：104 键全景图里 T/Y/U/A/S/D/Z/X/C 亮着，是上一个四排同按场景留下的）。
        self.recent_presses.clear();
        self.recent_releases.clear();
        self.held.clear();
        self.graph_cache = None;
    }

    /// 测试专用：按「距今 start_age_ms 按下、距今 end_age_ms 松开」喂一段按压区间
    /// （end 为 None 表示还按着）。键雨截图的现场铺设用。
    #[cfg(feature = "softshot")]
    pub fn debug_push_hold_aged(&mut self, key_id: &str, start_age_ms: u64, end_age_ms: Option<u64>) {
        let now = Instant::now();
        let norm = normalize_kps_key(key_id);
        if norm.is_empty() {
            return;
        }
        let canon = canonical_kps_key(&norm);
        let start = now
            .checked_sub(std::time::Duration::from_millis(start_age_ms))
            .unwrap_or(now);
        let end = end_age_ms.map(|ms| {
            now.checked_sub(std::time::Duration::from_millis(ms))
                .unwrap_or(now)
        });
        self.press_spans
            .entry(norm.clone())
            .or_default()
            .push_back((start, end));
        if canon != norm {
            self.press_spans
                .entry(canon)
                .or_default()
                .push_back((start, end));
        }
    }

    pub fn set_held(&mut self, key_id: &str, down: bool) {
        let now = Instant::now();
        let norm = normalize_kps_key(key_id);
        if norm.is_empty() {
            return;
        }
        let canon = canonical_kps_key(&norm);
        let distinct = canon != norm;
        if down {
            let already_held = self.held.contains(&norm);
            let canon_already_held = self.held.contains(&canon);
            self.held.insert(norm.clone());
            if distinct {
                self.held.insert(canon.clone());
            }
            // 键雨：若已处于按住中（如 Windows 下自动重复发送 WM_KEYDOWN），不重复开启新区间！
            // 否则连发的 (now, None) 在松手时只有一个能被闭合，前面的全成了永久未闭合的孤儿幽灵雨。
            if !already_held {
                self.press_spans.entry(norm.clone()).or_default().push_back((now, None));
            }
            if distinct && !canon_already_held {
                self.press_spans.entry(canon).or_default().push_back((now, None));
            }
        } else {
            // 松开：先清具体键 norm，再看合并名 canon 下是否另一侧修饰键仍按着。
            self.held.remove(&norm);
            self.recent_releases.insert(norm.clone(), now);
            // 键雨：闭合最近的未闭合区间（没有起点就忽略 —— 程序启动前就按着的键）
            if let Some(spans) = self.press_spans.get_mut(&norm) {
                if let Some(last) = spans.back_mut() {
                    if last.1.is_none() {
                        last.1 = Some(now);
                    }
                }
            }
            if distinct && !any_canonical_side_held(&self.held, &canon) {
                self.held.remove(&canon);
                self.recent_releases.insert(canon.clone(), now);
                if let Some(spans) = self.press_spans.get_mut(&canon) {
                    if let Some(last) = spans.back_mut() {
                        if last.1.is_none() {
                            last.1 = Some(now);
                        }
                    }
                }
            }
        }
    }

    /// 获取当前实时 KPS 与今日峰值
    pub fn get(&mut self, date: &str, window_ms: u32) -> (f64, f64) {
        let now = Instant::now();
        self.cleanup(now, date, window_ms);
        (self.calc_kps(&self.actions, now, window_ms), self.today_peak)
    }

    /// 查询监控按键列表的当前状态（名称、命中次数、是否刚按下、该键自己的 KPS）。
    ///
    /// 注意：写入侧（[`record`] / [`set_held`]）在收到 `LCtrl` 等具体修饰键时，已经同时写入了
    /// `norm`（`"lctrl"`）与 `canon`（`"ctrl"`）两份记录。
    /// 因此读取侧**只查 `norm`**：
    /// - 键表写 `"LCtrl"` / `"RCtrl"` 时各查各的，绝不互串；
    /// - 键表写合并名 `"Ctrl"` / `"Shift"` / `"Alt"` 时，`norm` 本身就是 `"ctrl"`，自动命中合并记录。
    pub fn query_keys(&self, keys: &[String], window_ms: u32) -> Vec<KpsKeyInfo> {
        let now = Instant::now();
        let active_duration = std::time::Duration::from_millis(130);
        keys.iter()
            .map(|k| {
                let norm = normalize_kps_key(k);
                let hits = self.key_hits.get(&norm).copied().unwrap_or(0);
                let held = self.held.contains(&norm);
                let empty = VecDeque::new();
                let times = self.key_times.get(&norm).unwrap_or(&empty);
                // 发光（底板亮度）：按住期间保持满亮（对齐 osu-kps 的 down 状态）；
                // 松开后沿 50→250ms 曲线渐近淡出（250ms 处约 80%）；没有松开信息时退回
                // 「按下窗口内满亮」的近似
                let glow = if held {
                    1.0
                } else if let Some(r) = self.recent_releases.get(&norm) {
                    1.0 - osu_ramp(now.saturating_duration_since(*r).as_secs_f64(), 0.05, 0.25)
                } else {
                    self.recent_presses
                        .get(&norm)
                        .map(|t| {
                            let dt = now.saturating_duration_since(*t).as_secs_f64();
                            let win = active_duration.as_secs_f64(); // 按下窗口（无松开信息时的近似）
                            if dt < win {
                                1.0
                            } else {
                                1.0 - osu_ramp(dt - win, 0.05, 0.25)
                            }
                        })
                        .unwrap_or(0.0)
                };
                KpsKeyInfo {
                    name: k.trim().to_string(),
                    hits,
                    held,
                    kps: self.calc_kps(times, now, window_ms),
                    glow,
                }
            })
            .collect()
    }

    /// （已由 rain_spans 取代，保留骨架仅作参考 —— 2026-11 键雨 v2）
    #[allow(dead_code)]
    pub fn recent_hits(
        &self,
        keys: &[String],
        within: std::time::Duration,
        now: Instant,
    ) -> Vec<Vec<f64>> {
        let within_s = within.as_secs_f64();
        keys.iter()
            .map(|k| {
                let norm = normalize_kps_key(k);
                let Some(times) = self.key_times.get(&norm) else {
                    return Vec::new();
                };
                // 队列按时间升序：从新往旧扫，超出窗口就停
                let mut ages: Vec<f64> = Vec::new();
                for t in times.iter().rev() {
                    if *t > now {
                        continue;
                    }
                    let age = now.saturating_duration_since(*t).as_secs_f64();
                    if age > within_s {
                        break;
                    }
                    ages.push(age);
                }
                ages.reverse(); // 由旧到新，画的时候后画的压在上面
                ages
            })
            .collect()
    }

    /// 每个键**最近的按压区间**（键雨用）：返回 `(按下距今秒, 松开距今秒)`，
    /// 松开距今 = 0 表示**还按着**（渲染层的串前沿贴在键格上、持续发射）。
    ///
    /// 区间按时间升序；整段都超出 `within` 的丢弃（已经飘出轨道）。
    /// 返回值与入参 `keys` 一一对应。
    ///
    /// 注意：同 [`Self::query_keys`]，这里只按 `norm` 查询，**不回退到 `canon`**：
    /// 否则按 `LCtrl` 会写入 `"lctrl"` 与 `"ctrl"`，而未按过的 `RCtrl` 查不到 `"rctrl"`
    /// 就会回退命中 `"ctrl"`，导致按 `LCtrl` 时 `RCtrl` 跟着下键雨。
    pub fn rain_spans(
        &self,
        keys: &[String],
        within: std::time::Duration,
        now: Instant,
    ) -> Vec<Vec<(f64, f64)>> {
        let within_s = within.as_secs_f64();
        keys.iter()
            .map(|k| {
                let norm = normalize_kps_key(k);
                let empty = VecDeque::new();
                let spans = self.press_spans.get(&norm).unwrap_or(&empty);
                let mut out: Vec<(f64, f64)> = Vec::new();
                for (start, end) in spans.iter().rev() {
                    if *start > now {
                        continue;
                    }
                    let start_age = now.saturating_duration_since(*start).as_secs_f64();
                    // 还按着（end = None）的区间必须保留：长按要能看到整条串铺满轨道，
                    // 否则按超过取样窗口就"雨突然消失"。只有已松开的才按窗口截断。
                    let still_held = end.is_none();
                    if !still_held && start_age > within_s {
                        break;
                    }
                    // 兜底：按住不放到极端的（异常未闭合）也只保留 within 的 20 倍
                    if still_held && start_age > within_s * 20.0 {
                        break;
                    }
                    let end_age = end
                        .filter(|e| *e <= now)
                        .map(|e| now.saturating_duration_since(e).as_secs_f64())
                        .unwrap_or(0.0);
                    out.push((start_age, end_age));
                }
                out.reverse(); // 由旧到新，后画的串压在上面
                out
            })
            .collect()
    }

    /// 分组 KPS：组内各键合计（对齐 JipperKeyViewer 的组队列）。
    /// 与单键 KPS 同一口径 —— 组 KPS = 组内击键数 ÷ 窗口秒数（硬算）或灵敏方式现算。
    pub fn query_groups(&self, groups: &[KpsGroup], window_ms: u32) -> Vec<KpsGroupInfo> {
        let now = Instant::now();
        groups
            .iter()
            .map(|g| {
                let mut hits = 0u64;
                // 若组内同时写了合并名（如 "Shift"）和具体名（如 "LShift"），
                // 以合并名为准去重，避免同一次击键被算两遍；
                // 但若只写了 "LShift"，则只统计 "lshift" 自己的次数与速率，不把 "RShift" 混进来。
                let norms: Vec<String> = g.keys.iter().map(|k| normalize_kps_key(k)).collect();
                let has_canon: BTreeSet<String> = norms
                    .iter()
                    .filter(|n| canonical_kps_key(n) == **n)
                    .cloned()
                    .collect();
                let mut seen: BTreeSet<String> = BTreeSet::new();
                let mut v: Vec<Instant> = Vec::new();
                for norm in norms {
                    if norm.is_empty() {
                        continue;
                    }
                    let canon = canonical_kps_key(&norm);
                    if canon != norm && has_canon.contains(&canon) {
                        continue;
                    }
                    if !seen.insert(norm.clone()) {
                        continue;
                    }
                    hits += self.key_hits.get(&norm).copied().unwrap_or(0);
                    if let Some(times) = self.key_times.get(&norm) {
                        v.extend(times.iter().copied());
                    }
                }
                // 合并后按时间升序（calc_kps 依赖有序）
                v.sort_unstable();
                let merged: VecDeque<Instant> = v.into();
                KpsGroupInfo {
                    name: g.name.clone(),
                    hits,
                    kps: self.calc_kps(&merged, now, window_ms),
                }
            })
            .collect()
    }

    /// 平均 KPS：自上次重置 / 跨天以来的监控键动作数 ÷ 经过秒数。
    /// 参照 KeysPerSecond 的 "AVG" 计数器 —— 统计的是**会话平均**，不是滑动窗口速率。
    pub fn avg(&self) -> f64 {
        let secs = self.session_start.elapsed().as_secs_f64();
        if self.session_actions == 0 || secs < 1.0 {
            0.0
        } else {
            self.session_actions as f64 / secs
        }
    }

    /// 今日峰值（设置窗口的重置按钮 / 测试用）
    #[allow(dead_code)]
    pub fn peak(&self) -> f64 {
        self.today_peak
    }

    /// KPS 图的历史（每秒一条，最新在末尾）
    /// KPS 图数据：把 `span_secs` 均分成 `bars` 根柱子，每根 = 该时间片内的**平均 KPS**，
    /// 从旧到新（最后一个是最新片）。
    ///
    /// 渲染契约（主人定的）：
    /// - **柱宽固定像素**，柱数由图的实际像素宽决定（`bars = 宽 / 柱宽`）；
    /// - 每根柱子分到 `span_secs / bars` 秒，值 = 这段时间里的平均每秒按键数；
    /// - 图形**每片才更新一次**：网格锚在挂钟上，同一个片内重复调用返回完全相同的缓存 ——
    ///   整幅图在一个片内完全静止，片结束整体左移一根柱。视觉上就是干净的平移，
    ///   不再出现"间距忽有忽无 / 图在变形"。
    ///
    /// 尝试过的两种语义都不理想：日历秒计数会把跨秒的爆发切成两根 ✗；
    /// 每秒滑动窗口在爆发密集时依然逐秒跳变 ✗。固定时间片 + 片内取平均是稳的。
    pub fn history_bars(&mut self, now: Instant, span_secs: u32, bars: usize) -> Vec<f64> {
        let bars = bars.max(1).min(span_secs.max(1) as usize); // 每根柱子至少 1 秒
        let period_s = span_secs as f64 / bars as f64;
        let period = std::time::Duration::from_secs_f64(period_s);
        let end = grid_floor(now, period); // 当前片的对齐右边界（挂钟相位）
        if let Some((cached_end, series)) = &self.graph_cache {
            if *cached_end == end && series.len() == bars {
                return series.clone();
            }
        }
        let window_ms = (period_s * 1000.0).round() as u32;
        let floor = self.graph_reset_at;
        let mut out: Vec<f64> = Vec::with_capacity(bars);
        for i in 0..bars {
            let at = end.checked_sub(period * (bars - 1 - i) as u32);
            let v = match at {
                Some(at) if floor.map_or(true, |f| at >= f) => {
                    self.calc_kps(&self.actions, at, window_ms)
                }
                _ => 0.0,
            };
            out.push(v);
        }
        self.graph_cache = Some((end, out.clone()));
        out
    }

    fn cleanup(&mut self, now: Instant, date: &str, window_ms: u32) {
        if self.peak_date != date {
            self.peak_date = date.to_string();
            self.today_peak = 0.0;
            self.actions.clear();
            self.key_hits.clear();
            self.recent_presses.clear();
            self.recent_releases.clear();
            self.key_times.clear();
            self.press_spans.clear();
            self.graph_cache = None;
            self.graph_reset_at = None;
            self.session_actions = 0;
            self.session_start = now;
            return;
        }
        // 保留长度：至少覆盖统计窗口；灵敏方式还要 2.5 秒
        // 保留长度：至少覆盖统计窗口；灵敏方式要 2.5 秒；KPS 图要整整 300 秒
        let keep = std::time::Duration::from_millis(window_ms.max(100) as u64)
            .max(SENSITIVE_CONSIDERED)
            .max(std::time::Duration::from_secs(KPS_HISTORY_MAX as u64));
        while let Some(&front) = self.actions.front() {
            if now.saturating_duration_since(front) > keep {
                self.actions.pop_front();
            } else {
                break;
            }
        }
        for q in self.key_times.values_mut() {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) > keep {
                    q.pop_front();
                } else {
                    break;
                }
            }
        }
        // 键雨区间：已闭合且整段超出保留窗的弹掉（还按着的 / 仍压窗内的留下）
        for q in self.press_spans.values_mut() {
            while let Some(&(start, end)) = q.front() {
                let done = end
                    .filter(|e| now.saturating_duration_since(*e) > keep)
                    .is_some()
                    && now.saturating_duration_since(start) > keep;
                let stale_orphan = end.is_none() && now.saturating_duration_since(start) > keep.saturating_mul(5);
                if done || stale_orphan {
                    q.pop_front();
                } else {
                    break;
                }
            }
        }
        let current = self.calc_kps(&self.actions, now, window_ms);
        if current > self.today_peak {
            self.today_peak = current;
        }
        // KPS 图：每秒采一条「该秒内的最大值」（对齐 osu-kps 一秒一条的历史）
        // KPS 图不在这里攒采样 —— 见 `history_bars`：固定像素宽的时间片、片内取平均，
        // 图形一个片才更新一次（网格锚在挂钟上，片内完全静止、跨片整体左移一根柱）。
    }

    /// 按当前计算方式算 KPS（`times` 是该口径下的击键时刻表）
    fn calc_kps(&self, times: &VecDeque<Instant>, now: Instant, window_ms: u32) -> f64 {
        match self.method {
            KpsMethod::Hard => {
                let window = std::time::Duration::from_millis(window_ms.max(100) as u64);
                // 从最新往回扫。**不能用 take_while 挡"未来的击键"**：它一遇到 false 就整体
                // 停止，而回放历史时刻时最前面几条恰恰都是"未来"的 —— 会直接把整格算成 0。
                // 必须逐条跳过。
                let mut n = 0usize;
                for t in times.iter().rev() {
                    if *t > now {
                        continue; // 比现在这一刻还新的击键：不算
                    }
                    if now.saturating_duration_since(*t) > window {
                        break; // 队列按时间升序，更旧的都在窗口外
                    }
                    n += 1;
                }
                let sec = (window_ms.max(100) as f64 / 1000.0).max(1.0);
                n as f64 / sec
            }
            KpsMethod::Sensitive => {
                let mut best = 0.0f64;
                let mut count = 0u32;
                for t in times.iter().rev() {
                    if *t > now {
                        continue; // 未来的击键不算（KPS 图会回放历史时刻）
                    }
                    let dt = now.saturating_duration_since(*t);
                    if dt > SENSITIVE_CONSIDERED {
                        break;
                    }
                    count += 1;
                    let elapsed = dt.as_secs_f64().max(0.001);
                    let cur = ((count as f64) * 1.5).min(count as f64 / elapsed);
                    if cur >= best {
                        best = cur;
                    } else {
                        break;
                    }
                }
                best
            }
        }
    }

    /// 只清今日峰值（设置窗口「重置 → 最大 KPS」）
    pub fn reset_peak(&mut self) {
        self.today_peak = 0.0;
    }

    /// 只清按键总次数（每个键的累计击打数；「重置 → 按键总次数」）
    pub fn reset_counts(&mut self) {
        self.key_hits.clear();
    }

    /// 只清 KPS 图的历史（「重置 → KPS 图」）
    pub fn reset_graph(&mut self) {
        // 图是现算的，"清空图"就是记一个清零点：早于它的柱子画 0
        self.graph_reset_at = Some(Instant::now());
        self.graph_cache = None;
    }

    /// 全部清零（「重置 → 以上所有」）：峰值 + 按键总次数 + KPS 图 + 平均 KPS 的起算点
    pub fn reset_all(&mut self) {
        self.reset_peak();
        self.reset_counts();
        self.reset_graph();
        self.session_actions = 0;
        self.session_start = Instant::now();
        // 长按状态也归零（清掉可能残留的点亮）
        self.held.clear();
        self.recent_releases.clear();
    }
}


pub fn normalize_kps_key(k: &str) -> String {
    let s = k.trim().to_lowercase();
    // 键名有两套口径：用户在「监控按键」里写的是**键面上的字符**，
    // 而输入层上报的是 `KEYS[i].name` 的内部名（BracketL / Semicolon / Quote …）。
    // 两者对不上就是「无法映射」。这里把各种写法归一到内部名。
    //
    // 覆盖三类：
    // 1. **同一颗键的所有字符形态**——上排数字键及其 Shift 符号（1 与 !）、
    //    下排标点及其 Shift 符号（, 与 <，还有中文全角《）、括号的三种形态（[ { 【）…
    //    用户写哪个都指向同一颗物理键，这正是他要的「& * ) 【 [ { 这种也一样」。
    // 2. **英文全名**（BracketL / Semicolon / Comma …），照旧可用。
    // 3. **鼠标键与 D1..D0 老写法**。
    //
    // 注意：逗号是**分隔符**，所以逗号键本身必须写 `<` 或 `《`（见 parse_kps_cell 的说明）；
    // 句号键可以直接写 `.` / `>` / `》`。
    let canon: Option<&str> = match s.as_str() {
        // ---- 鼠标键 ----
        "m1" | "mouse1" | "lbutton" => Some("m1"),
        "m2" | "mouse2" | "rbutton" => Some("m2"),
        "m3" | "mouse3" | "middle" | "mbutton" => Some("m3"),
        "m4" | "mouse4" | "side" | "xbutton" | "xb1" => Some("m4"),
        "m5" | "mouse5" | "extra" | "xb2" => Some("m5"),

        // ---- 下排标点：本形 + Shift 形态 + 对应中文全角 ----
        // 方括号 [ ] 与 { } 与 【 】
        "[" | "{" | "【" | "｛" | "bracketl" | "leftbracket" | "lbracket" => Some("bracketl"),
        "]" | "}" | "】" | "｝" | "bracketr" | "rightbracket" | "rbracket" => Some("bracketr"),
        // 分号 ; 与 : 与 ；
        ";" | ":" | "；" | "semicolon" => Some("semicolon"),
        // 引号 ' 与 " 与 ‘ ’ “
        "'" | "\"" | "‘" | "’" | "“" | "”" | "quote" | "apostrophe" => Some("quote"),
        // 逗号键（不能直接写 , —— 那是分隔符）与 《 》 及英文全名
        "<" | "《" | "〈" | "comma" => Some("comma"),
        // 句号键 . 与 > 与 》 与 。
        "." | ">" | "》" | "〉" | "。" | "period" | "dot" => Some("period"),
        // 斜杠 / 与 ? 与 ？ 与 ÷
        "/" | "?" | "？" | "slash" => Some("slash"),
        // 反斜杠 \ 与 | 与 ｜
        "\\" | "|" | "｜" | "backslash" => Some("backslash"),
        // 减号 - 与 _ 与 — –
        "-" | "_" | "—" | "–" | "minus" | "hyphen" => Some("minus"),
        // 等号 = 与 + 与 ＝
        "=" | "+" | "＝" | "equal" | "equals" => Some("equal"),
        // 反引号 ` 与 ~ 与 ～
        "`" | "~" | "～" | "backquote" | "grave" => Some("backquote"),

        // ---- 上排数字键与它们的 Shift 符号 ----
        "1" | "!" | "！" | "d1" => Some("1"),
        "2" | "@" | "＠" | "d2" => Some("2"),
        "3" | "#" | "＃" | "d3" => Some("3"),
        "4" | "$" | "＄" | "d4" => Some("4"),
        "5" | "%" | "％" | "d5" => Some("5"),
        "6" | "^" | "＾" | "d6" => Some("6"),
        "7" | "&" | "＆" | "d7" => Some("7"),
        "8" | "*" | "＊" | "d8" => Some("8"),
        "9" | "(" | "（" | "d9" => Some("9"),
        "0" | ")" | "）" | "d0" => Some("0"),

        // ---- 小键盘：与主键盘同形但要区分开 ----
        "num/" | "numslash" => Some("numslash"),
        "num*" | "numasterisk" => Some("numasterisk"),
        "num-" | "numminus" => Some("numminus"),
        "num+" | "numplus" => Some("numplus"),
        "num." | "numperiod" | "numdot" => Some("numperiod"),

        _ => None,
    };
    match canon {
        Some(c) => c.to_string(),
        None => s,
    }
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// 一天的数据：当天汇总（扁平字段，与旧版文件兼容）+ 各小时明细
#[derive(Clone, Default, Serialize, Deserialize, Debug)]
pub struct DayEntry {
    #[serde(flatten)]
    pub bucket: BucketStats,
    /// 当日峰值 APM（每分钟操作数）
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub peak_apm: u32,
    /// 小时（0-23）→ 该小时明细；只存有数据的小时
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hours: BTreeMap<u8, BucketStats>,
}

// 让 `day.keystrokes` / `day.keys` / `day.mouse` 这类读取保持简洁
impl std::ops::Deref for DayEntry {
    type Target = BucketStats;
    fn deref(&self) -> &BucketStats {
        &self.bucket
    }
}

impl std::ops::DerefMut for DayEntry {
    fn deref_mut(&mut self) -> &mut BucketStats {
        &mut self.bucket
    }
}

/// 一个小时里的三项数据（键盘上方那条分时折线图用），各自独立量程
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct HourPoint {
    /// 键盘敲击次数
    pub keystrokes: u64,
    /// 鼠标按键次数（左 + 右 + 中 + 侧键）
    pub clicks: u64,
    /// 鼠标移动像素
    pub move_px: f64,
}

impl DayEntry {
    /// 取某小时的桶（不存在则创建）
    pub fn hour_mut(&mut self, h: u8) -> &mut BucketStats {
        self.hours.entry(h.min(HOURS_PER_DAY as u8 - 1)).or_default()
    }

    pub fn hour(&self, h: u8) -> Option<&BucketStats> {
        self.hours.get(&h)
    }

    /// 视图取值：None = 整天/总计，Some(h) = 该小时（无数据时返回空桶）。
    /// 作废的小时按 0 计（原始数值仍留在桶里，只有明确要看证据时才直接读 `hour()`）。
    pub fn view(&self, hour: Option<u8>) -> BucketStats {
        match hour {
            None => self.bucket.clone(),
            Some(h) => self.hours.get(&h).filter(|u| !u.invalid).cloned().unwrap_or_default(),
        }
    }

    /// 某小时是否被判定作废（无该小时 = false）
    pub fn hour_invalid(&self, h: u8) -> bool {
        self.hours.get(&h).map(|u| u.invalid).unwrap_or(false)
    }

    /// 24 小时分时曲线（键盘敲击、鼠标按键、鼠标移动），无数据的小时为 0
    pub fn hour_profile(&self) -> Vec<HourPoint> {
        let mut out = vec![HourPoint::default(); HOURS_PER_DAY];
        for (h, u) in &self.hours {
            if let Some(slot) = out.get_mut(*h as usize) {
                *slot = HourPoint { keystrokes: u.keystrokes, clicks: u.mouse_clicks(), move_px: u.mouse.move_px };
            }
        }
        out
    }
}

/// `keys` 的单行紧凑序列化：101 个数字若按 pretty 缩进会铺成 101 行，
/// 再乘以 24 个小时会让文件膨胀十倍，因此写成一行 `[0,0,3,…]`（仍是标准 JSON 数组）。
mod keys_compact {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(keys: &[u64], ser: S) -> Result<S::Ok, S::Error> {
        let mut s = String::with_capacity(keys.len() * 3 + 2);
        s.push('[');
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&k.to_string());
        }
        s.push(']');
        // RawValue：原样写入，不会被 pretty 打印器展开成 101 行
        let raw = serde_json::value::RawValue::from_string(s)
            .map_err(<S::Error as serde::ser::Error>::custom)?;
        raw.serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Box<[u64]>, D::Error> {
        // 单行与缩进展开两种写法解析结果一致（标准 JSON 忽略空白）
        Ok(Vec::<u64>::deserialize(de)?.into_boxed_slice())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum MouseEv {
    LeftUp,
    RightUp,
    MiddleUp,
    XUp,
    Wheel,
    HWheel,
    MovePx(f64),
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Store {
    #[serde(default = "default_version")]
    pub version: u32,
    /// 日期 "YYYYMMDD" → 当日数据（含分时明细）
    #[serde(default)]
    pub days: BTreeMap<String, DayEntry>,
    /// 全历史总计（不随过期清理而减少，与原版一致）；其 hours 为“一天中各小时的累计”
    #[serde(default)]
    pub total: DayEntry,
    /// 分时校验阈值（运行时设置，不写进文件）
    #[serde(skip)]
    pub limits: HourLimits,
}

fn default_version() -> u32 {
    1
}

impl Default for Store {
    fn default() -> Self {
        Store { version: default_version(), days: BTreeMap::new(), total: DayEntry::default(), limits: HourLimits::default() }
    }
}

/// 容错：确保 keys 数组长度正确（布局升级 / 旧数据 / 手改文件），
/// 并把早期版本记在 `other` 里的系统键计数搬回按键槽位。
fn normalize(b: &mut BucketStats) {
    let mut v = std::mem::take(&mut b.keys).into_vec();
    v.resize(N_KEYS, 0);
    b.keys = v.into_boxed_slice();
    migrate_other_system_keys(b);
}

/// 早期版本的键盘布局里没有 PrtScr / ScrollLock / Pause，这几个键的计数记在 `other`
/// （`"win:311"` 这种 ID）。布局补上这三个键后把历史计数搬回按键槽位：
/// 搬过的从 `other` 删除，所以重复执行无副作用；其他布局外按键保持不动。
fn migrate_other_system_keys(b: &mut BucketStats) {
    const MOVES: [(&str, &str); 6] = [
        ("win:311", "PrtScr"),
        ("lin:99", "PrtScr"),
        ("win:70", "ScrollLock"),
        ("lin:70", "ScrollLock"),
        ("win:69", "Pause"),
        ("lin:119", "Pause"),
    ];
    for (id, name) in MOVES {
        // 只有确实存在目标槽位时才搬走计数；找不到槽位就留在 other 里，
        // 不能白白删掉（布局再变时这条计数还能显示出来）
        if let Some(i) = crate::keys::idx_by_name(name) {
            if let Some(n) = b.other.remove(id) {
                b.keys[i] = b.keys[i].saturating_add(n);
            }
        }
    }
}

impl Store {
    pub fn load(path: &Path) -> Store {
        Self::load_with_status(path).0
    }

    /// 除加载 Store 外，还返回是否成功读取并解析了既有存档。
    /// 启动方据此保留「首次运行 / 损坏恢复立即写回」的既有行为，同时避免每次启动
    /// 都把完全未变的正常存档重写一遍。
    pub fn load_with_status(path: &Path) -> (Store, bool) {
        crate::fsutil::clean_stale_tmp(path);
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Store>(&bytes) {
                Ok(mut s) => {
                    for d in s.days.values_mut() {
                        for h in d.hours.values_mut() {
                            normalize(h);
                        }
                        normalize(&mut d.bucket);
                    }
                    normalize(&mut s.total.bucket);
                    for h in s.total.hours.values_mut() {
                        normalize(h);
                        // 旧版本把「某天某小时作废」的标记误打在了跨天累计桶上，
                        // 读进来时清掉，否则总计视图里该小时会被永久画成作废
                        h.invalid = false;
                    }
                    (s, true)
                }
                Err(e) => {
                    // 损坏留档（带时间戳，不覆盖以前的留档）后重新开始统计
                    match crate::fsutil::quarantine_corrupt(path) {
                        Some(bak) => log::warn!(
                            "统计数据解析失败({e})，原文件已留档为 {}，从头开始统计",
                            bak.display()
                        ),
                        None => log::warn!("统计数据解析失败({e})，且留档失败，从头开始统计"),
                    }
                    (Store::default(), false)
                }
            },
            Err(_) => (Store::default(), false),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // 临时名带 pid/序号：GUI、后台 saver、信号处理等多个写入方可能同时保存，
        // 固定名会互相覆盖、落盘出无法解析的 stats.json（启动时会被当成损坏文件清空）
        let tmp = crate::fsutil::unique_tmp(path);
        let written = (|| -> std::io::Result<()> {
            let f = std::fs::File::create(&tmp)?;
            let mut w = std::io::BufWriter::new(f);
            serde_json::to_writer_pretty(&mut w, self)?;
            w.flush()?;
            w.get_ref().sync_all().ok();
            Ok(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// 获取（或创建）某日数据
    #[allow(dead_code)] // 主流程走 bump_*，此接口供测试/工具使用
    pub fn day_mut(&mut self, date: &str) -> &mut DayEntry {
        self.days.entry(date.to_string()).or_insert_with(DayEntry::default)
    }

    pub fn day(&self, date: &str) -> Option<&DayEntry> {
        self.days.get(date)
    }

    /// 某日峰值 APM
    pub fn day_peak_apm(&self, date: &str) -> u32 {
        self.days.get(date).map(|d| d.peak_apm).unwrap_or(0)
    }

    /// 某日某小时（只读）
    pub fn hour(&self, date: &str, hour: u8) -> Option<&BucketStats> {
        self.days.get(date).and_then(|d| d.hour(hour))
    }

    /// 清理超期历史数据，返回删除的天数（小时明细随天一起删除）
    pub fn purge(&mut self, history_days: u32) -> usize {
        let cutoff = (Local::now().date_naive() - Duration::days(history_days as i64))
            .format("%Y%m%d")
            .to_string();
        let before = self.days.len();
        self.days.retain(|d, _| d.as_str() >= cutoff.as_str());
        before - self.days.len()
    }

    /// 按索引给键计次（该小时 + 当日 + 总计 + 总计分时）。
    /// 若该小时已被判定作废，则只累加它自己的原始数值，不再计入当日/总计。
    pub fn bump_key(&mut self, date: &str, hour: u8, idx: usize) {
        let limits = self.limits;
        let d = self.days.entry(date.to_string()).or_default();
        let h = d.hour_mut(hour);
        h.add_key(idx);
        if h.invalid {
            return;
        }
        d.bucket.add_key(idx);
        self.total.bucket.add_key(idx);
        self.total.hour_mut(hour).add_key(idx);
        self.check_limits(date, hour, limits);
    }

    pub fn bump_other_key(&mut self, date: &str, hour: u8, id: &str) {
        let limits = self.limits;
        let d = self.days.entry(date.to_string()).or_default();
        let h = d.hour_mut(hour);
        h.add_other_key(id);
        if h.invalid {
            return;
        }
        d.bucket.add_other_key(id);
        self.total.bucket.add_other_key(id);
        self.total.hour_mut(hour).add_other_key(id);
        self.check_limits(date, hour, limits);
    }

    pub fn bump_mouse(&mut self, date: &str, hour: u8, ev: &MouseEv) {
        let limits = self.limits;
        let d = self.days.entry(date.to_string()).or_default();
        let h = d.hour_mut(hour);
        h.add_mouse(ev);
        if h.invalid {
            return;
        }
        d.bucket.add_mouse(ev);
        self.total.bucket.add_mouse(ev);
        self.total.hour_mut(hour).add_mouse(ev);
        self.check_limits(date, hour, limits);
    }

    /// 校验某个小时是否越限；越限则把它整小时从当日/总计里扣回并打上标记
    fn check_limits(&mut self, date: &str, hour: u8, limits: HourLimits) {
        let Some(reason) = self
            .days
            .get(date)
            .and_then(|d| d.hour(hour))
            .and_then(|h| if h.invalid { None } else { limits.exceeded(h) })
        else {
            return;
        };
        let Some(hour_bucket) = self.days.get(date).and_then(|d| d.hour(hour)).cloned() else {
            return;
        };
        if let Some(d) = self.days.get_mut(date) {
            d.bucket.subtract(&hour_bucket);
            if let Some(h) = d.hours.get_mut(&hour) {
                h.invalid = true; // 原始数值保留，只打标记
            }
        }
        self.total.bucket.subtract(&hour_bucket);
        // total.hours 是「所有天该小时的累计」，作废的是「某天的某小时」：
        // 只把这一份从累计里扣掉，不能给累计桶打 invalid —— 否则其它天同一小时的有效数据
        // 会被永久隐藏（标记没有任何地方会复位）。
        if let Some(h) = self.total.hours.get_mut(&hour) {
            h.subtract(&hour_bucket);
            h.invalid = false; // 兼容旧文件里被误打在累计桶上的标记
        }
        log::warn!(
            "{} {hour} 时{reason}超过阈值，该小时已作废（原始数值保留，不计入当日/总计）",
            date
        );
    }

    /// 重置某日数据（总计不回退，与原版无重置功能的行为差异见 README）
    pub fn reset_day(&mut self, date: &str) {
        self.days.remove(date);
    }
}

/// 输入事件触发的界面唤醒目标：区分独立 KPS 悬浮窗与主窗口，避免后台空烧 ROOT 重绘。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeTarget {
    /// 主窗口（仅在主窗口未收起或键位捕获中时唤醒，非捕获态自带节流）
    Root,
    /// KPS 悬浮窗独立视口（键雨/按住发光动画 0 延迟起步，不拖主窗口重绘）
    KpsHud,
}

fn monotonic_ms_nonzero() -> u64 {
    static BOOT: OnceLock<Instant> = OnceLock::new();
    let base = BOOT.get_or_init(Instant::now);
    base.elapsed().as_millis() as u64 + 1
}

/// 输入线程与 GUI 之间的共享状态
pub struct Shared {
    pub store: Mutex<Store>,
    /// Store 内容版本号：每次写入统计或清理后自增，GUI 据此判断是否有新数据需要克隆快照
    pub store_rev: AtomicU64,
    /// Store 结构版本号（全天清理 / 重置某日 / 阈值变化时自增，提示远端 UI 拉全量快照而非增量）
    pub structure_rev: AtomicU64,
    /// 当前日期（跨夜由任意一方滚动）
    pub today: Mutex<String>,
    /// 当前小时 0-23（随每次输入事件刷新，供分时统计落桶）
    pub hour: AtomicU32,
    /// 有新数据未显示/未保存
    pub dirty: AtomicBool,
    /// 实时手速跟踪器（滑动窗口 + 当日峰值）
    pub apm: Mutex<ApmTracker>,
    /// KPS 跟踪器（键位实时发光与按键每秒）
    pub kps: Mutex<KpsTracker>,
    /// APM 滑动窗口大小（秒），默认 60
    pub apm_window_secs: AtomicU32,
    /// KPS 滑动窗口大小（毫秒），默认 1000
    pub kps_window_ms: AtomicU32,
    /// 「设置键位」捕获模式：为 true 时输入线程把每个动作的键名推进 `kps_capture_buf`
    pub kps_capture_active: AtomicBool,
    /// KPS 悬浮窗当前是否显示（供输入线程按需只唤醒 KPS 视口）
    pub hud_kps_active: AtomicBool,
    /// 捕获到的键名（按发生顺序，最多留 26 个）
    pub kps_capture_buf: Mutex<Vec<String>>,
    /// 主显示器宽度（像素），用于像素→米换算
    pub screen_px_w: AtomicU32,
    /// 主显示器物理宽度（毫米），启动时解析
    pub screen_w_mm: AtomicU32,
    pub screen_h_mm: AtomicU32,
    /// 窗口是否处于“收起”状态（Wayland 下 32x32 停放）
    pub ui_hidden: AtomicBool,
    /// 输入捕获是否正常工作
    pub input_ok: AtomicBool,
    /// 输入捕获的状态说明（警告信息）
    pub input_msg: Mutex<String>,
    /// 日期字符串缓存：同一秒内的输入事件复用日期，避免每事件 chrono 格式化。
    date_cache: Mutex<(i64, String)>,
    /// 上一次以非紧急方式唤醒主窗口的单调时间戳（ms，用于对快速连击节流）
    last_root_wake_ms: AtomicU64,
    /// 输入事件到 GUI 的唤醒回调：仅在有可见接收端且非纯鼠标移动时触发。
    wake: Mutex<Option<Box<dyn Fn(WakeTarget) + Send>>>,
    /// `--ui` 独立界面进程连回后台守护进程的 RPC 客户端；单进程/离屏测试为 None。
    pub ipc: OnceLock<Arc<crate::ipc::UiRpc>>,
    /// `--ui` 模式下从守护进程同步到的 KWin HUD 坐标上报与主窗最小化标记。
    pub remote_kwin_reports: Mutex<[Option<(f32, f32, bool)>; 2]>,
    pub remote_main_hidden: AtomicBool,
    /// `--ui` 模式下缓存的最新实时 APM 摘要：(today_keys, today_clicks, today_dist_m, cur_apm, peak_apm)
    pub remote_apm_live: Mutex<(u64, u64, f64, u32, u32)>,
}

impl Shared {
    pub fn new(store: Store, screen_w_mm: u32, screen_h_mm: u32) -> Arc<Shared> {
        let today = today_string();
        let initial_peak = store.day_peak_apm(&today);
        Arc::new(Shared {
            today: Mutex::new(today.clone()),
            hour: AtomicU32::new(Local::now().hour()),
            apm: Mutex::new(ApmTracker::new(&today, initial_peak)),
            kps: Mutex::new(KpsTracker::new(&today)),
            apm_window_secs: AtomicU32::new(60),
            kps_window_ms: AtomicU32::new(1000),
            kps_capture_active: AtomicBool::new(false),
            hud_kps_active: AtomicBool::new(false),
            kps_capture_buf: Mutex::new(Vec::new()),
            store: Mutex::new(store),
            store_rev: AtomicU64::new(0),
            structure_rev: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            screen_px_w: AtomicU32::new(0),
            screen_w_mm: AtomicU32::new(screen_w_mm),
            screen_h_mm: AtomicU32::new(screen_h_mm),
            ui_hidden: AtomicBool::new(false),
            input_ok: AtomicBool::new(false),
            input_msg: Mutex::new(String::new()),
            date_cache: Mutex::new((0, today.clone())),
            last_root_wake_ms: AtomicU64::new(0),
            wake: Mutex::new(None),
            ipc: OnceLock::new(),
            remote_kwin_reports: Mutex::new([None, None]),
            remote_main_hidden: AtomicBool::new(false),
            remote_apm_live: Mutex::new((0, 0, 0.0, 0, initial_peak)),
        })
    }

    pub fn set_input_status(&self, ok: bool, msg: String) {
        self.input_ok.store(ok, Ordering::Relaxed);
        *self.input_msg.lock() = msg;
    }

    /// `--ui` 子进程接入后绑定 RPC 客户端（只初始化一次，无锁读取）。
    pub fn set_rpc(&self, rpc: Arc<crate::ipc::UiRpc>) {
        let _ = self.ipc.set(rpc);
    }

    /// 若当前处于 `--ui` 独立界面进程，返回到守护进程的 RPC 句柄。
    pub fn rpc(&self) -> Option<&Arc<crate::ipc::UiRpc>> {
        self.ipc.get()
    }

    /// 记录统计变更版本号（供渲染线程判断是否需要刷新 Store 快照）
    pub fn bump_store_rev(&self) {
        self.store_rev.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录结构变更版本号（跨夜清理 / 重置日期 / 阈值变更时触发全量快照同步）
    pub fn bump_structure_rev(&self) {
        self.structure_rev.fetch_add(1, Ordering::Relaxed);
        self.store_rev.fetch_add(1, Ordering::Relaxed);
    }

    /// 读取当前统计变更版本号
    pub fn store_rev(&self) -> u64 {
        self.store_rev.load(Ordering::Relaxed)
    }

    pub fn structure_rev(&self) -> u64 {
        self.structure_rev.load(Ordering::Relaxed)
    }

    /// 主窗口取得 egui::Context 后注册唤醒回调。
    pub fn set_wake(&self, f: Box<dyn Fn(WakeTarget) + Send>) {
        *self.wake.lock() = Some(f);
    }

    /// 输入事件按需唤醒 UI：
    /// - 纯鼠标移动 / 滚轮 (`affects_kps == false`) 绝不唤醒（避免高回报率鼠标空烧渲染线程）；
    /// - 仅 KPS HUD 显示中且无主窗口/捕获需求时，只唤醒独立 KPS 视口，不惊动主窗口；
    /// - 主窗口收起且无 KPS HUD / 捕获需求时，直接无锁返回（0 次重绘）。
    pub fn wake_for_input(&self, affects_kps: bool) {
        if !affects_kps {
            return;
        }
        let kps_on = self.hud_kps_active.load(Ordering::Relaxed);
        let capturing = self.kps_capture_active.load(Ordering::Relaxed);
        let main_visible = !self.ui_hidden.load(Ordering::Relaxed);
        if !kps_on && !capturing && !main_visible {
            return;
        }
        if kps_on {
            self.wake_target(WakeTarget::KpsHud, true);
        }
        if capturing {
            self.wake_target(WakeTarget::Root, true);
        } else if main_visible {
            self.wake_target(WakeTarget::Root, false);
        }
    }

    fn wake_target(&self, target: WakeTarget, force: bool) {
        if target == WakeTarget::Root && !force {
            let now = monotonic_ms_nonzero();
            let prev = self.last_root_wake_ms.load(Ordering::Relaxed);
            if prev != 0 && now.saturating_sub(prev) < 150 {
                return;
            }
            self.last_root_wake_ms.store(now, Ordering::Relaxed);
        }
        if let Some(f) = &*self.wake.lock() {
            f(target);
        }
    }

    /// 跨夜/跨小时滚动：刷新 today 与 hour（输入线程每收到一个事件调用一次）。
    /// 返回日期是否变化（跨夜需要清理与整轮快照刷新）。
    pub fn rollover_if_needed(&self) -> bool {
        // 同一秒内的重复事件直接复用缓存的日期串，不再每事件做 chrono 换算 + 分配。
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut cache = self.date_cache.lock();
        if cache.0 != epoch {
            let now = Local::now();
            *cache = (epoch, now.format("%Y%m%d").to_string());
            self.hour.store(now.hour(), Ordering::Relaxed);
        }
        let date = cache.1.clone();
        drop(cache);
        let mut t = self.today.lock();
        if *t != date {
            *t = date.clone();
            let apm_w = self.apm_window_secs.load(Ordering::Relaxed);
            let kps_w = self.kps_window_ms.load(Ordering::Relaxed);
            self.apm.lock().cleanup(Instant::now(), &date, apm_w);
            self.kps.lock().cleanup(Instant::now(), &date, kps_w);
            self.dirty.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// 当前小时（供输入线程落桶；GUI 需要“此刻”时直接读系统时钟）
    pub fn current_hour(&self) -> u8 {
        self.hour.load(Ordering::Relaxed).min(HOURS_PER_DAY as u32 - 1) as u8
    }

    /// 像素 → 米
    pub fn px_to_meters(&self, px: f64) -> f64 {
        let mm = self.screen_w_mm.load(Ordering::Relaxed) as f64;
        let pxw = self.screen_px_w.load(Ordering::Relaxed) as f64;
        if mm <= 0.0 || pxw <= 0.0 {
            return 0.0;
        }
        px * mm / pxw / 1000.0
    }
}

/// 布局外按键的 ID 前缀
#[allow(dead_code)] // 仅 Windows 捕获使用
pub fn other_key_id_win(sc: u16) -> String {
    format!("win:{sc}")
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn other_key_id_lin(code: u16) -> String {
    format!("lin:{code}")
}

/// 布局外按键的显示名
pub fn other_key_label(id: &str) -> String {
    if let Some(code) = id.strip_prefix("win:") {
        format!("Win sc{}", code)
    } else if let Some(code) = id.strip_prefix("lin:") {
        format!("Lin code{}", code)
    } else {
        id.to_string()
    }
}

/// 按键索引 → 内部名
#[allow(dead_code)]
pub fn key_name(idx: usize) -> &'static str {
    KEYS[idx].name
}

#[cfg(test)]
mod tests {
    /// 端到端：输入层上报 "BracketL"，用户在键表里写 "["，两者的归一化结果必须一致，
    /// 否则 record() 会认为它不在监控列表里，KPS 永远为 0。
    #[test]
    fn bracket_press_counts_when_user_writes_symbol() {
        let mut kps = KpsTracker::new("20261105");
        kps.set_monitored(&["[".to_string(), "]".to_string()]);
        // 输入层上报的是内部名
        kps.record("20261105", "BracketL", 1000);
        kps.record("20261105", "BracketR", 1000);
        let infos = kps.query_keys(&["[".to_string(), "]".to_string()], 1000);
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].hits, 1, "写 [ 应能统计到 BracketL 的按下");
        assert_eq!(infos[1].hits, 1, "写 ] 应能统计到 BracketR 的按下");
        assert!(
            infos[0].kps > 0.0 || infos[1].kps > 0.0,
            "KPS 不应为 0：{:?}",
            infos.iter().map(|i| i.kps).collect::<Vec<_>>()
        );
    }
    /// **方向键 Left / Right 不能被当成鼠标左右键。**
    ///
    /// 曾经把 "left" / "right" 归一到 m1/m2，而键盘上方向键的内部名
    /// 恰好就是 Left / Right —— 于是按方向键的数据跑到了鼠标上，
    /// 键盘图上的 ← → 也不亮（用户反馈「还有鼠标左右键」）。
    #[test]
    fn arrow_keys_do_not_collide_with_mouse() {
        assert_eq!(normalize_kps_key("Left"), "left", "Left 应保留为方向键");
        assert_eq!(normalize_kps_key("Right"), "right", "Right 应保留为方向键");
        assert_eq!(normalize_kps_key("Up"), "up");
        assert_eq!(normalize_kps_key("Down"), "down");
        // 鼠标只认这些无歧义写法
        assert_eq!(normalize_kps_key("M1"), "m1");
        assert_eq!(normalize_kps_key("mouse1"), "m1");
        assert_eq!(normalize_kps_key("LButton"), "m1");
        assert_eq!(normalize_kps_key("M2"), "m2");
        assert_eq!(normalize_kps_key("RButton"), "m2");
    }

    /// 同一颗物理键的各种字符形态都必须归一到同一个内部名。
    ///
    /// 用户原话：「, 和《和< 这三个代表逗号，。和》和> 一样，其他类似 & * ) 【 [ { 这种也一样」
    #[test]
    fn same_physical_key_many_spellings() {
        let groups: &[(&str, &[&str])] = &[
            ("bracketl", &["[", "{", "【", "｛", "BracketL"]),
            ("bracketr", &["]", "}", "】", "｝", "BracketR"]),
            ("semicolon", &[";", ":", "；", "Semicolon"]),
            ("quote", &["'", "‘", "’", "Quote"]),
            ("comma", &["<", "《", "〈", "comma"]),
            ("period", &[".", ">", "》", "〉", "。", "period"]),
        ];
        for (want, spellings) in groups {
            for sp in *spellings {
                assert_eq!(
                    normalize_kps_key(sp),
                    *want,
                    "写法 {sp:?} 应归一为 {want}"
                );
            }
        }
        // 数字键与上排符号
        for (want, spellings) in [
            ("1", &["1", "!", "！", "D1"][..]),
            ("2", &["2", "@", "＠", "D2"][..]),
            ("7", &["7", "&", "＆", "D7"][..]),
            ("9", &["9", "(", "（", "D9"][..]),
            ("0", &["0", ")", "）", "D0"][..]),
        ] {
            for sp in spellings {
                assert_eq!(normalize_kps_key(sp), want, "写法 {sp:?} 应归一为 {want}");
            }
        }
        // 减号/等号/斜杠/反斜杠/反引号
        for (want, spellings) in [
            ("minus", &["-", "_", "—"][..]),
            ("equal", &["=", "+"][..]),
            ("slash", &["/", "?", "？"][..]),
            ("backslash", &["|", "｜"][..]),
            ("backquote", &["~", "～"][..]),
        ] {
            for sp in spellings {
                assert_eq!(normalize_kps_key(sp), want, "写法 {sp:?} 应归一为 {want}");
            }
        }
    }

    /// Windows 下按住不放会频繁重发 WM_KEYDOWN（连发 down: true）：
    /// 只能有 1 个开着的按压区间，不能积攒出几十个无法闭合的孤儿幽灵雨。
    #[test]
    fn autorepeat_does_not_spawn_multiple_open_spans() {
        let mut tracker = KpsTracker::new("20261106");
        // 模拟长按：连续收到 10 次按下事件
        for _ in 0..10 {
            tracker.set_held("A", true);
        }
        let spans = tracker.press_spans.get("a").expect("应有 a 的记录");
        assert_eq!(spans.len(), 1, "自动重复不应反复开启新区间，实际 len={}", spans.len());
        assert!(spans[0].1.is_none(), "长按中应保持未闭合状态");

        // 一次抬起事件：该区间必须闭合
        tracker.set_held("A", false);
        let spans = tracker.press_spans.get("a").unwrap();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].1.is_some(), "抬起后该区间必须正确闭合");
    }

    /// 用户在 KPS 配置里写通用修饰键（"Shift" / "Ctrl" / "Alt"）时，
    /// 按下 LShift/LCtrl 也必须能查到雨条区间。
    #[test]
    fn rain_spans_supports_generic_modifier_names() {
        let mut tracker = KpsTracker::new("20261106");
        tracker.set_held("LShift", true);
        let now = Instant::now();
        let query_keys = vec!["Shift".to_string(), "LCtrl".to_string()];
        let res = tracker.rain_spans(&query_keys, std::time::Duration::from_secs(10), now);
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].len(), 1, "查询 Shift 应能拿到 LShift 的雨条区间");
        assert_eq!(res[0][0].1, 0.0, "长按中 end_age 应为 0.0");
        assert!(res[1].is_empty(), "未按下的 LCtrl 区间应为空");

        tracker.set_held("LShift", false);
        let res_after = tracker.rain_spans(&query_keys, std::time::Duration::from_secs(10), now);
        assert_eq!(res_after[0].len(), 1);
    }

    #[test]
    fn unmapped_key_name_normalized_to_lowercase() {
        assert_eq!(normalize_kps_key("F5"), "f5");
    }
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kmcounter_test_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    use std::path::PathBuf;

    /// 布局外记在 other 里的 PrtScr / ScrollLock / Pause 应搬回按键槽位（幂等）
    #[test]
    fn migrates_system_keys_from_other() {
        let name = |n: &str| crate::keys::idx_by_name(n).unwrap();
        let mut b = BucketStats::default();
        b.other.insert("win:311".into(), 5); // PrintScreen（Windows 扫描码）
        b.other.insert("win:70".into(), 3); // ScrollLock
        b.other.insert("lin:119".into(), 2); // Pause（Linux evdev 119）
        b.other.insert("lin:114".into(), 99); // 音量键：不是布局内的键，不该被动
        normalize(&mut b);
        assert_eq!(b.key_count(name("PrtScr")), 5);
        assert_eq!(b.key_count(name("ScrollLock")), 3);
        assert_eq!(b.key_count(name("Pause")), 2);
        assert_eq!(b.other.get("lin:114"), Some(&99), "布局外按键应原样保留");
        assert!(!b.other.contains_key("win:311"), "搬过的条目应删除");
        // 再跑一次不会重复累加
        normalize(&mut b);
        assert_eq!(b.key_count(name("PrtScr")), 5);
        assert_eq!(b.key_count(name("ScrollLock")), 3);
    }

    /// keys 数组长度按当前布局补齐（布局升级后旧文件仍是 101 长度）
    #[test]
    fn normalize_pads_keys_to_layout_len() {
        let mut b = BucketStats::default();
        b.keys = vec![1u64; 101].into_boxed_slice();
        normalize(&mut b);
        assert_eq!(b.keys.len(), crate::keys::N_KEYS);
        assert!(b.keys[..101].iter().all(|v| *v == 1));
        assert!(b.keys[101..].iter().all(|v| *v == 0));
    }

    #[test]
    fn store_roundtrip_with_hours() {
        let mut s = Store::default();
        let d = today_string();
        s.bump_key(&d, 9, 5);
        s.bump_key(&d, 9, 5);
        s.bump_key(&d, 14, 5);
        s.bump_other_key(&d, 14, "win:822"); // 布局外的键（PrtSc 之类现在已在布局里）
        s.bump_mouse(&d, 14, &MouseEv::LeftUp);
        s.bump_mouse(&d, 14, &MouseEv::MovePx(123.0));

        // 分时：9 时两次、14 时一次
        assert_eq!(s.hour(&d, 9).unwrap().key_count(5), 2);
        assert_eq!(s.hour(&d, 9).unwrap().keystrokes, 2);
        assert_eq!(s.hour(&d, 14).unwrap().keystrokes, 2); // 一次按键 + 一次布局外按键
        assert_eq!(s.hour(&d, 14).unwrap().mouse.move_px, 123.0);
        assert!(s.hour(&d, 10).is_none(), "没有输入的小时不应建桶");
        // 总计分时与该小时一致
        assert_eq!(s.total.hour(14).unwrap().key_count(5), 1);
        assert_eq!(s.total.hour(9).unwrap().mouse.lb, 0);

        let dir = tmp_dir("roundtrip");
        let path = dir.join("stats.json");
        s.save(&path).unwrap();

        // 单行紧凑键数组：101 个数字不铺行
        let text = std::fs::read_to_string(&path).unwrap();
        let keys_lines = text.lines().filter(|l| l.trim_start().starts_with("\"keys\":")).count();
        assert!(keys_lines >= 3, "预期 daily/hourly/total 都有 keys 字段");
        for l in text.lines().filter(|l| l.trim_start().starts_with("\"keys\":")) {
            assert!(l.trim_end().trim_end_matches(',').ends_with(']'), "keys 必须是单行数组: {l}");
        }

        let s2 = Store::load(&path);
        assert_eq!(s2.days[&d].key_count(5), 3);
        assert_eq!(s2.days[&d].keystrokes, 4); // 三次按键 + 一次布局外按键
        assert_eq!(s2.total.mouse.lb, 1);
        assert_eq!(s2.days[&d].other["win:822"], 1);
        assert_eq!(s2.hour(&d, 9).unwrap().key_count(5), 2);
        assert_eq!(s2.hour(&d, 14).unwrap().mouse.move_px, 123.0);
        assert_eq!(s2.days[&d].hours.len(), 2, "只保留有数据的小时");
        std::fs::remove_dir_all(dir).ok();
    }

    /// 旧文件把作废标记打在跨天累计桶 `total.hours` 上：读取时清掉，
    /// 否则总计视图里该小时会被永久画成作废（标记没有任何地方会复位）
    #[test]
    fn legacy_total_hour_invalid_flag_is_cleared_on_load() {
        let json = "{\"version\":1,\"days\":{},\"total\":{\"hours\":{\"10\":{\"keystrokes\":5,\"invalid\":true}}}}";
        let dir = tmp_dir("legacy_total_invalid");
        let path = dir.join("stats.json");
        std::fs::write(&path, json).unwrap();
        let s = Store::load(&path);
        assert!(!s.total.hours[&10].invalid, "累计桶上的旧作废标记应被清掉");
        assert_eq!(s.total.hours[&10].keystrokes, 5, "数值本身保留");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn loads_legacy_day_without_hours() {
        // 旧版（无 hours、keys 缩进展开）文件必须能读
        let mut day = String::from("{\"keystrokes\": 7, \"keys\": [");
        for i in 0..N_KEYS {
            if i > 0 {
                day.push(',');
            }
            day.push(if i == 3 { '5' } else { '0' });
        }
        day.push_str("], \"mouse\": {\"move_px\": 10.0, \"lb\": 1}}");
        let json = format!("{{\"version\":1,\"days\":{{\"20260101\":{day}}},\"total\":{day}}}");
        let dir = tmp_dir("legacy");
        let path = dir.join("stats.json");
        std::fs::write(&path, json).unwrap();
        let s = Store::load(&path);
        assert_eq!(s.days["20260101"].key_count(3), 5);
        assert_eq!(s.days["20260101"].keystrokes, 7);
        assert!(s.days["20260101"].hours.is_empty());
        assert_eq!(s.total.mouse.lb, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn short_keys_array_is_resized() {
        let json = "{\"version\":1,\"days\":{\"20260101\":{\"keystrokes\":1,\"keys\":[1,2]}},\"total\":{\"keys\":[]}}";
        let dir = tmp_dir("resize");
        let path = dir.join("stats.json");
        std::fs::write(&path, json).unwrap();
        let s = Store::load(&path);
        assert_eq!(s.days["20260101"].keys.len(), N_KEYS);
        assert_eq!(s.days["20260101"].key_count(1), 2);
        assert_eq!(s.total.keys.len(), N_KEYS);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn hour_profile_and_view() {
        let mut s = Store::default();
        let d = today_string();
        s.bump_key(&d, 8, 1);
        s.bump_key(&d, 8, 2);
        s.bump_key(&d, 20, 3);
        // 鼠标：8 时左键 3 次 + 滚轮 9 次（滚轮不算「鼠标按键」），20 时移动 500px
        for _ in 0..3 {
            s.bump_mouse(&d, 8, &MouseEv::LeftUp);
        }
        for _ in 0..9 {
            s.bump_mouse(&d, 8, &MouseEv::Wheel);
        }
        s.bump_mouse(&d, 20, &MouseEv::MovePx(500.0));
        let day = s.day(&d).unwrap();
        let prof = day.hour_profile();
        assert_eq!(prof.len(), 24);
        assert_eq!((prof[8].keystrokes, prof[8].clicks, prof[8].move_px), (2, 3, 0.0));
        assert_eq!(prof[20].keystrokes, 1);
        assert_eq!(prof[20].move_px, 500.0);
        assert_eq!(prof[20].clicks, 0);
        assert_eq!(prof[21].keystrokes, 0);
        // 滚轮不计入 mouse_clicks
        assert_eq!(day.view(Some(8)).mouse_clicks(), 3);
        assert_eq!(day.view(Some(8)).mouse.wheel, 9);
        // 视图：整天 / 指定小时 / 无数据小时
        assert_eq!(day.view(None).keystrokes, 3);
        assert_eq!(day.view(Some(8)).keystrokes, 2);
        assert_eq!(day.view(Some(8)).key_count(3), 0);
        assert_eq!(day.view(Some(23)).keystrokes, 0);
    }

    #[test]
    fn hour_limits_void_the_hour_only() {
        let mut s = Store::default();
        let d = today_string();
        // 阈值：鼠标 1 km（换算成像素）、点击 10 次、键盘 100 次
        s.limits = HourLimits { move_px: 1000.0, clicks: 10, keystrokes: 100 };

        // 9 时：鼠标只走 800 px（未越限）→ 正常计入
        s.bump_mouse(&d, 9, &MouseEv::MovePx(800.0));
        assert!(!s.hour(&d, 9).unwrap().invalid);
        assert_eq!(s.days[&d].mouse.move_px, 800.0);
        assert_eq!(s.total.mouse.move_px, 800.0);

        // 10 时：越限 → 该小时作废，原始值保留，当日/总计不含它
        s.bump_mouse(&d, 10, &MouseEv::MovePx(600.0));
        s.bump_mouse(&d, 10, &MouseEv::MovePx(600.0)); // 1200 > 1000
        let h10 = s.hour(&d, 10).unwrap();
        assert!(h10.invalid, "越限的小时应被标记作废");
        assert_eq!(h10.mouse.move_px, 1200.0, "原始数值应保留在案");
        assert_eq!(s.days[&d].mouse.move_px, 800.0, "作废小时不计入当日");
        assert_eq!(s.total.mouse.move_px, 800.0, "作废小时不计入总计");
        // 总计分时桶：要扣掉作废的这一份，但不能被标记作废
        //（它是跨天累计，打了标记就再也不会复位，其它天同一小时会被永久隐藏）
        assert_eq!(s.total.hour(10).unwrap().mouse.move_px, 0.0, "作废小时从总计分时里扣回");
        assert!(!s.total.hour(10).unwrap().invalid, "跨天累计桶不应带作废标记");
        assert_eq!(s.total.hour(9).unwrap().mouse.move_px, 800.0);
        assert_eq!(s.day(&d).unwrap().view(Some(10)).mouse.move_px, 0.0, "视图里作废小时按 0 显示");

        // 之后再动鼠标：只进该小时自己的桶（继续留证据），不再影响当日/总计
        s.bump_mouse(&d, 10, &MouseEv::MovePx(500.0));
        assert_eq!(s.hour(&d, 10).unwrap().mouse.move_px, 1700.0);
        assert_eq!(s.days[&d].mouse.move_px, 800.0);
        assert_eq!(s.total.mouse.move_px, 800.0);
        assert_eq!(s.total.hour(10).unwrap().mouse.move_px, 0.0, "作废后不再累加进总计分时");

        // 键盘越限（100 次/小时）
        for i in 0..101 {
            s.bump_key(&d, 11, i % N_KEYS);
        }
        assert!(s.hour(&d, 11).unwrap().invalid);
        assert_eq!(s.hour(&d, 11).unwrap().keystrokes, 101, "原始敲击数保留");
        assert!(s.days[&d].keystrokes + s.hour(&d, 11).unwrap().keystrokes <= 0 + 0 + 101);
        assert_eq!(s.days[&d].keystrokes, 0, "作废小时的整体不计入当日");

        // 点击越限（10 次/小时）
        for _ in 0..11 {
            s.bump_mouse(&d, 12, &MouseEv::LeftUp);
        }
        assert!(s.hour(&d, 12).unwrap().invalid);
        assert_eq!(s.hour(&d, 12).unwrap().mouse.lb, 11);
        assert_eq!(s.days[&d].mouse.lb, 0);

        // 关闭阈值（0）后一切照常计入
        s.limits = HourLimits::default();
        s.bump_mouse(&d, 13, &MouseEv::MovePx(99999.0));
        assert!(!s.hour(&d, 13).unwrap().invalid);
        assert_eq!(s.days[&d].mouse.move_px, 800.0 + 99999.0);
    }

    #[test]
    fn limits_from_config_converts_km_to_pixels() {
        let mut cfg = crate::config::Config::default();
        assert_eq!(cfg.limit_move_km, 20.0, "默认 20 公里/小时");
        assert_eq!((cfg.limit_clicks, cfg.limit_keystrokes), (0, 0), "点击/键盘阈值默认关闭");
        // 本机比例：340mm / 2560px → 每米 7529 像素
        let ppm = 1000.0 * 2560.0 / 340.0;
        let l = HourLimits::from_config(&cfg, ppm);
        assert!((l.move_px - 20.0 * 1000.0 * ppm).abs() < 1.0);
        // 屏幕尺寸未知（ppm = 0）→ 距离阈值无法换算，自动忽略
        assert_eq!(HourLimits::from_config(&cfg, 0.0).move_px, 0.0);
        cfg.limit_move_km = 0.0;
        assert_eq!(HourLimits::from_config(&cfg, ppm).move_px, 0.0);
    }

    #[test]
    fn rollover_tracks_current_hour() {
        let shared = Shared::new(Store::default(), 0, 0);
        shared.hour.store(0, Ordering::Relaxed);
        shared.rollover_if_needed();
        assert_eq!(shared.current_hour() as u32, Local::now().hour());
        assert!(!shared.rollover_if_needed(), "同一天不应重复触发跨夜");
    }

    #[test]
    fn purge_keeps_recent() {
        let mut s = Store::default();
        let old = (Local::now().date_naive() - Duration::days(100)).format("%Y%m%d").to_string();
        s.day_mut(&old).hour_mut(3).add_key(1);
        s.day_mut(&today_string());
        assert_eq!(s.purge(30), 1);
        assert_eq!(s.days.len(), 1);
        assert!(s.day(&old).is_none(), "过期天连同小时明细一起删除");
    }

    #[test]
    fn apm_tracker_sliding_window_and_peak() {
        let mut tracker = ApmTracker::new("20261013", 0);
        assert_eq!(tracker.peak(), 0);
        let (apm, peak) = tracker.get("20261013", 60);
        assert_eq!(apm, 0);
        assert_eq!(peak, 0);

        // 单次操作绝不放大：点 1 次必须是 1 APM
        tracker.record("20261013", 5);
        let (apm1, _) = tracker.get("20261013", 5);
        assert_eq!(apm1, 1, "单次点击绝不能放大为 12");

        // 数值就是"窗口内的动作数"：窗口调短也不会放大（旧版 5 秒窗口点 5 次会显示 60）
        for _ in 1..5 {
            tracker.record("20261013", 5);
        }
        let (apm, peak) = tracker.get("20261013", 5);
        assert_eq!(apm, 5, "窗口内动作数原样呈现，不乘 60/窗口");
        let (apm30, _) = tracker.get("20261013", 30);
        assert_eq!(apm30, 5, "换窗口长度只影响平滑程度，不改数值");
        assert_eq!(peak, 5);
        assert_eq!(tracker.peak(), 5);

        // 跨天重置
        let (apm_next, peak_next) = tracker.get("20261014", 5);
        assert_eq!(apm_next, 0);
        assert_eq!(peak_next, 0);
    }

    #[test]
    fn kps_tracker_sliding_window_and_hits() {
        let mut tracker = KpsTracker::new("20261013");
        let (kps, peak) = tracker.get("20261013", 1000);
        assert_eq!((kps, peak), (0.0, 0.0));

        tracker.record("20261013", "Z", 1000);
        tracker.record("20261013", "X", 1000);
        tracker.record("20261013", "M1", 1000);
        let (kps, peak) = tracker.get("20261013", 1000);
        assert_eq!((kps, peak), (3.0, 3.0));

        let query =
            tracker.query_keys(&["Z".into(), "X".into(), "C".into(), "M1".into(), "M2".into()], 1000);
        assert_eq!(query.len(), 5);
        assert_eq!(query[0].name, "Z");
        assert_eq!(query[0].hits, 1);
        assert!(query[0].glow > 0.9, "刚按过应点亮");
        assert!(!query[0].held, "没送按住事件时 held 应为 false");
        assert_eq!(query[0].kps, 1.0, "单键也带自己的 KPS");
        assert_eq!(query[1].hits, 1);
        assert!(query[1].glow > 0.9);
        assert_eq!(query[2].hits, 0);
        assert_eq!(query[2].glow, 0.0, "没按过不亮");
        assert_eq!(query[2].kps, 0.0);
        assert_eq!(query[3].hits, 1);
        assert!(query[3].glow > 0.9);
        assert_eq!(query[4].hits, 0);
        assert_eq!(query[4].glow, 0.0);

        // KPS 历史：第一次取值就落一条采样（之后每秒一条），重置时清空
        // KPS 图：柱数/片宽由渲染端决定；这里用 30 秒 / 10 根 → 每片 3 秒
        let series = tracker.history_bars(Instant::now(), 30, 10);
        assert_eq!(series.len(), 10);
        // 给 KPS 图补一次击键。注入点必须同时满足两个条件，且与跑到的时刻无关：
        // ① 落在图的最新柱内：柱的统计窗口是 (片起点-3s, 片起点]，动作晚于片起点就哪根柱都进不了
        //    （之前取「now-2s」，跑到片内第 2 秒之后注入点就晚于片起点，柱子全空——偶发失败）；
        // ② 落在 1 秒 KPS 窗口外：否则「当前 KPS」的断言会把这次注入也算进去。
        // 「片起点往前 1.5 秒」两者兼得：∈ (片起点-3s, 片起点]，且距 now 至少 1.5 秒。
        let at = grid_floor(Instant::now(), std::time::Duration::from_secs(3))
            .checked_sub(std::time::Duration::from_millis(1500))
            .unwrap();
        // 注入后要失效图的缓存：片内缓存是设计如此（同一片内重复取返回同一份），
        // 不失效的话"先取图、再补击键"在同一片内永远看不到新柱子（这条断言以前就是这么挂的）
        tracker.actions.push_front(at);
        tracker.graph_cache = None;
        assert!(
            tracker.history_bars(Instant::now(), 30, 10).iter().any(|v| *v > 0.0),
            "有击键，图上应该有柱子"
        );
        tracker.reset_all();
        assert!(
            tracker.history_bars(Instant::now(), 30, 10).iter().all(|v| *v == 0.0),
            "重置要把 KPS 图一起清掉"
        );
    }

    /// 重置菜单的四个选项各管各的（对齐 osu-kps：按键总次数 / 最大 KPS / KPS 图 / 以上所有）
    #[test]
    fn kps_reset_options_are_independent() {
        let mut t = KpsTracker::new("20261013");
        t.set_monitored(&["Z".into()]);
        for _ in 0..3 {
            t.record("20261013", "Z", 1000);
        }
        assert_eq!(t.peak(), 3.0);
        assert_eq!(t.query_keys(&["Z".into()], 1000)[0].hits, 3);
        // 给 KPS 图补一次击键。注入点必须同时满足两个条件，且与跑到的时刻无关：
        // ① 落在图的最新柱内：柱的统计窗口是 (片起点-3s, 片起点]，动作晚于片起点就哪根柱都进不了
        //    （之前取「now-2s」，跑到片内第 2 秒之后注入点就晚于片起点，柱子全空——偶发失败）；
        // ② 落在 1 秒 KPS 窗口外：否则「当前 KPS」的断言会把这次注入也算进去。
        // 「片起点往前 1.5 秒」两者兼得：∈ (片起点-3s, 片起点]，且距 now 至少 1.5 秒。
        let at = grid_floor(Instant::now(), std::time::Duration::from_secs(3))
            .checked_sub(std::time::Duration::from_millis(1500))
            .unwrap();
        // 注入的时间戳比已有的更早 → 必须放队首：`actions` 的约定是「队尾最新」，
        // 从队尾往回扫到第一条超窗的就停；放在队尾会让扫描立刻 break，KPS 恒为 0
        t.actions.push_front(at);
        t.graph_cache = None; // 同上：注入后必须失效片内缓存
        assert!(
            t.history_bars(Instant::now(), 30, 10).iter().any(|v| *v > 0.0),
            "有击键，图上应该有柱子"
        );

        // 只清最大 KPS
        t.reset_peak();
        assert_eq!(t.peak(), 0.0, "峰值被清零");
        assert_eq!(t.query_keys(&["Z".into()], 1000)[0].hits, 3, "计数不受影响");
        // 给 KPS 图补一次击键。注入点必须同时满足两个条件，且与跑到的时刻无关：
        // ① 落在图的最新柱内：柱的统计窗口是 (片起点-3s, 片起点]，动作晚于片起点就哪根柱都进不了
        //    （之前取「now-2s」，跑到片内第 2 秒之后注入点就晚于片起点，柱子全空——偶发失败）；
        // ② 落在 1 秒 KPS 窗口外：否则「当前 KPS」的断言会把这次注入也算进去。
        // 「片起点往前 1.5 秒」两者兼得：∈ (片起点-3s, 片起点]，且距 now 至少 1.5 秒。
        let at = grid_floor(Instant::now(), std::time::Duration::from_secs(3))
            .checked_sub(std::time::Duration::from_millis(1500))
            .unwrap();
        t.actions.push_front(at);
        t.graph_cache = None;
        assert!(
            t.history_bars(Instant::now(), 30, 10).iter().any(|v| *v > 0.0),
            "图不受影响（图是现算的）"
        );

        // 只清按键总次数
        t.reset_counts();
        assert_eq!(t.query_keys(&["Z".into()], 1000)[0].hits, 0);
        assert_eq!(t.get("20261013", 1000).0, 3.0, "当前 KPS 不受影响");

        // 只清 KPS 图
        t.reset_graph();
        assert!(
        t.history_bars(Instant::now(), 30, 10).iter().all(|v| *v == 0.0),
        "历史被清掉（清零点之后的柱子才有数据）"
        );

        // 以上所有：连平均的起算点一起归零
        t.record("20261013", "Z", 1000);
        t.reset_all();
        assert_eq!(t.peak(), 0.0);
        assert_eq!(t.query_keys(&["Z".into()], 1000)[0].hits, 0);
        assert!(t.history_bars(Instant::now(), 30, 10).iter().all(|v| *v == 0.0));
    }

    /// KPS 图的**一致性**：稳定 2 次/秒的节奏下，每根柱子（3 秒/根）都该是 2 —— 不能忽高忽低。
    #[test]
    fn kps_graph_is_flat_for_steady_rhythm() {
        let mut t = KpsTracker::new("20261013");
        t.set_monitored(&["Z".into()]);
        let now = Instant::now();
        // 过去 30 秒、每 500ms 一次 = 稳定 2 KPS（直接塞时间戳，模拟真实节奏）
        for i in 0..60u64 {
            let dt = std::time::Duration::from_millis(30_000 - i * 500);
            t.actions.push_back(now.checked_sub(dt).expect("测试时间戳不该越过进程启动"));
        }
        let series = t.history_bars(now, 30, 10);
        assert_eq!(series.len(), 10);
        // 跳过最旧/最新各 1 根（相位/边界），中间的柱子高度必须完全一致
        let mid = &series[1..9];
        let first = mid[0];
        assert!(
            mid.iter().all(|v| (*v - first).abs() < 1e-9),
            "稳定节奏应该画成平的一条：{series:?}"
        );
        assert!((2.0..=2.5).contains(&first), "数值该在 2 上下：{first}");
    }


    /// 计算方式的配置映射可来回转换（from_config / as_config）
    #[test]
    fn kps_method_config_roundtrip() {
        for m in [KpsMethod::Hard, KpsMethod::Sensitive] {
            assert_eq!(KpsMethod::from_config(m.as_config()), m);
        }
        assert_eq!(KpsMethod::from_config("别的值"), KpsMethod::Hard, "未知值退回硬算");
    }

    /// 灵敏方式（对齐 osu-kps）：单次击键被限制在 1.5 以内，连击时贴近真实速率
    #[test]
    fn kps_sensitive_caps_single_press() {
        let mut t = KpsTracker::new("20261013");
        t.set_method(KpsMethod::Sensitive);
        let (kps, _) = t.record("20261013", "Z", 1000);
        assert!((1.0..=1.5).contains(&kps), "单次击键最多 1.5（不虚高），实际 {kps}");
        for _ in 0..5 {
            t.record("20261013", "Z", 1000);
        }
        let (kps, _) = t.get("20261013", 1000);
        assert!(kps > 1.5, "连击时数值应该上去：{kps}");
        // 同批记录在硬算模式下就是"窗口内次数"
        t.set_method(KpsMethod::Hard);
        assert_eq!(t.get("20261013", 1000).0, 6.0);
    }

    /// KPS 速率只统计监控键：打字时的普通按键不该把 KPS 抬起来（对齐 osu-kps / KeysPerSecond）
    #[test]
    fn kps_rate_only_counts_monitored_keys() {
        let mut tracker = KpsTracker::new("20261013");
        tracker.set_monitored(&["Z".into(), "X".into(), "M1".into()]);
        tracker.record("20261013", "Z", 1000);
        tracker.record("20261013", "A", 1000); // 不在监控列表 → 不计入速率
        tracker.record("20261013", "Space", 1000); // 同上
        tracker.record("20261013", "M1", 1000);
        let (kps, peak) = tracker.get("20261013", 1000);
        assert_eq!((kps, peak), (2.0, 2.0), "只有 Z 与 M1 计入 KPS（A / Space 不算）");

        // 单键计数照旧按"每个键各数各的"记：把某键加进监控列表后能立刻看到已有次数
        let q = tracker.query_keys(&["Z".into(), "A".into(), "M1".into()], 1000);
        assert_eq!((q[0].hits, q[1].hits, q[2].hits), (1, 1, 1));
        assert_eq!(q[0].kps, 1.0, "Z 自己的 KPS");
        assert_eq!(q[1].kps, 0.0, "没被监控的 A，速率永远是 0");

        // 空列表 = 不过滤（兜底行为，配置为空时不至于永远 0）
        let mut t2 = KpsTracker::new("20261013");
        t2.record("20261013", "Q", 1000);
        t2.record("20261013", "W", 1000);
        assert_eq!(t2.get("20261013", 1000).0, 2.0, "未配置监控键时统计全部动作");
        assert_eq!(t2.record("20261013", "Q", 1000).0, 3.0, "空监控列表不做过滤");
    }

    /// 长按：按住期间保持满亮（旧实现在 ~380ms 内就灭了），松开后 50→250ms 淡出
    #[test]
    fn kps_set_held_keeps_key_lit_until_release() {
        let mut t = KpsTracker::new("20261014");
        // 按住
        t.set_held("Q", true);
        let q = &t.query_keys(&["Q".into()], 1000)[0];
        assert!(q.held, "按下后应处于按住状态");
        assert_eq!(q.glow, 1.0, "按住期间应满亮");
        // 按住 220ms（比旧的 130ms 激活窗更久）仍是满亮 —— 这正是旧实现的短板
        std::thread::sleep(std::time::Duration::from_millis(220));
        let q = &t.query_keys(&["Q".into()], 1000)[0];
        assert!(q.held && q.glow == 1.0, "长按中途不该灭：{q:?}");
        // 松开：先亮着走淡出，250ms 后完全熄灭
        t.set_held("Q", false);
        let q = &t.query_keys(&["Q".into()], 1000)[0];
        assert!(!q.held);
        assert!(q.glow > 0.9, "刚松开仍在亮：{q:?}");
        // osu-kps 的淡出是**渐近**的（250ms 处约到 80%，之后趋近 0，不精确归零）：
        // 320ms 时应已基本熄灭（<0.15）
        std::thread::sleep(std::time::Duration::from_millis(320));
        let q = &t.query_keys(&["Q".into()], 1000)[0];
        assert!(q.glow < 0.15, "松开后应基本熄灭：{q:?}");
        // 修饰键别名：LShift 的按住会合并到 shift 口径
        t.set_held("LShift", true);
        let q = &t.query_keys(&["Shift".into()], 1000)[0];
        assert!(q.held, "LShift 按住应在 Shift 口径上可见");
    }

    /// 回归测试：按住 LCtrl 时，RCtrl 绝不能跟着下键雨、发光或加单键 KPS；
    /// 同时合并名 Ctrl 仍能收到 LCtrl 与 RCtrl 的按压与键雨。
    #[test]
    fn kps_left_right_modifiers_do_not_bleed_into_each_other() {
        let mut t = KpsTracker::new("20261106");
        let keys = vec!["LCtrl".to_string(), "RCtrl".to_string(), "Ctrl".to_string()];
        t.set_monitored(&keys);
        t.set_held("LCtrl", true);
        t.record("20261106", "LCtrl", 1000);

        let now = Instant::now();
        let spans = t.rain_spans(&keys, std::time::Duration::from_secs(5), now);
        assert_eq!(spans[0].len(), 1, "LCtrl 应有一条键雨区间");
        assert!(spans[1].is_empty(), "按住 LCtrl 时 RCtrl 绝不能下键雨: {:?}", spans[1]);
        assert_eq!(spans[2].len(), 1, "合并名 Ctrl 应收到 LCtrl 的键雨区间");

        let info = t.query_keys(&keys, 1000);
        // LCtrl
        assert_eq!(info[0].hits, 1);
        assert!(info[0].held);
        assert_eq!(info[0].glow, 1.0);
        assert_eq!(info[0].kps, 1.0);
        // RCtrl 必须全部为 0 / false
        assert_eq!(info[1].hits, 0);
        assert!(!info[1].held, "按住 LCtrl 时 RCtrl 不应处于 held 状态");
        assert_eq!(info[1].glow, 0.0, "按住 LCtrl 时 RCtrl 不应发光");
        assert_eq!(info[1].kps, 0.0, "按住 LCtrl 时 RCtrl 的单键 KPS 应为 0");
        // 合并名 Ctrl
        assert_eq!(info[2].hits, 1);
        assert!(info[2].held);
        assert_eq!(info[2].glow, 1.0);
        assert_eq!(info[2].kps, 1.0);

        // 同时按住 RCtrl，再松开 LCtrl：LCtrl 应灭，RCtrl 与合并名 Ctrl 仍保持 held
        t.set_held("RCtrl", true);
        t.set_held("LCtrl", false);
        let info2 = t.query_keys(&keys, 1000);
        assert!(!info2[0].held, "LCtrl 松开后应不再 held");
        assert!(info2[1].held, "RCtrl 仍按着");
        assert!(info2[2].held, "RCtrl 仍按着时合并名 Ctrl 应保持 held");
    }

    #[test]
    fn wake_for_input_filters_idle_and_mouse_move_events() {
        let shared = Shared::new(Store::default(), 0, 0);
        let calls: Arc<Mutex<Vec<WakeTarget>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let calls = calls.clone();
            shared.set_wake(Box::new(move |target| calls.lock().push(target)));
        }

        // 1. 停放且无 KPS HUD 时，按键与鼠标移动都不应唤醒任何视口
        shared.ui_hidden.store(true, Ordering::Relaxed);
        shared.hud_kps_active.store(false, Ordering::Relaxed);
        shared.wake_for_input(false);
        shared.wake_for_input(true);
        assert!(calls.lock().is_empty(), "后台停放且无 HUD 时不应触发重绘");

        // 2. 仅开启 KPS HUD 时：鼠标移动不唤醒，按键只唤醒 KpsHud 不唤醒 Root
        shared.hud_kps_active.store(true, Ordering::Relaxed);
        shared.wake_for_input(false);
        assert!(calls.lock().is_empty(), "纯鼠标移动不应唤醒 KPS HUD");
        shared.wake_for_input(true);
        assert_eq!(*calls.lock(), vec![WakeTarget::KpsHud]);

        // 3. 键位捕获开启时应立即唤醒 Root
        calls.lock().clear();
        shared.hud_kps_active.store(false, Ordering::Relaxed);
        shared.kps_capture_active.store(true, Ordering::Relaxed);
        shared.wake_for_input(true);
        assert_eq!(*calls.lock(), vec![WakeTarget::Root]);

        // 4. 主窗口可见（非捕获态）时连续按键只节流唤醒一次 Root
        calls.lock().clear();
        shared.kps_capture_active.store(false, Ordering::Relaxed);
        shared.ui_hidden.store(false, Ordering::Relaxed);
        shared.wake_for_input(true);
        shared.wake_for_input(true);
        assert_eq!(calls.lock().len(), 1, "连续按键对可见主窗口应节流唤醒");
    }
}

