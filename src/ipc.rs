//! 守护进程与 `--ui` 独立界面进程之间的本机 IPC 通道。
//!
//! - Linux：使用 `$XDG_RUNTIME_DIR/kmc-<pid>.sock`（回退 `/tmp`）Unix Domain Socket；
//! - Windows：使用 `127.0.0.1:0` 回环 TCP + 每次启动随机令牌握手校验；
//! - 两条连接：`rpc`（同步请求/响应，读取实时 APM/KPS 与增量历史快照、写配置、执行 KWin 操作）
//!   与 `notify`（守护进程单向实时推送唤醒 / 托盘显示 / 切换 HUD / 退出命令）。
//! 零额外三方依赖，仅用标准库 + 已有 `serde` / `serde_json`。

use crate::config::Config;
use crate::lang::Lang;
use crate::stats::{DayEntry, KpsGroupInfo, KpsKeyInfo, KpsMethod, Store};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::path::PathBuf;

/// 子进程启动方式：默认打开主窗口 / 设置面板 / 仅悬浮窗（不弹主窗口）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenTarget {
    Main,
    Settings,
    Hud,
}

impl OpenTarget {
    pub fn as_arg(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Settings => "settings",
            Self::Hud => "hud",
        }
    }

    pub fn from_arg(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "settings" => Self::Settings,
            "hud" => Self::Hud,
            _ => Self::Main,
        }
    }
}

/// 跨进程 KWin 操作（Linux KDE 会话由守护进程统一持有规则/脚本通道，避免双端写冲突）
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum KwinOp {
    ParkMain,
    UnparkMain { keep_on_top: bool },
    UnminimizeActivate { keep_on_top: bool },
    ClearKeepAbove,
    SetSkipTaskbar { skip: bool, hud_above: bool },
    SetHudAbove(bool),
    SyncHudListener {
        apm_clamp: bool,
        kps_clamp: bool,
        apm_pos: Option<(f32, f32)>,
        kps_pos: Option<(f32, f32)>,
    },
    SyncHudRules {
        apm_pos: Option<(f32, f32)>,
        kps_pos: Option<(f32, f32)>,
    },
}

/// 单帧 KPS 悬浮窗所需的全部实时统计（一次 IPC 往返拿齐，不含任何 UI 状态）
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveKpsData {
    pub cur_kps: f64,
    pub peak_kps: f64,
    pub avg_kps: f64,
    pub method: KpsMethod,
    pub key_infos: Vec<KpsKeyInfo>,
    pub rain: Vec<Vec<(f64, f64)>>,
    pub groups: Vec<KpsGroupInfo>,
    pub graph_bars: Option<Vec<f32>>,
}

/// `--ui` → 守护进程 请求
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UiReq {
    /// 握手：role = "rpc" | "notify"
    Handshake { auth: String, role: String },
    /// 拉取历史快照（支持仅回传 today + total 的增量，避免每次克隆 865 KB 全库）
    PollSnapshot {
        known_rev: u64,
        known_struct_rev: u64,
        known_today: String,
    },
    /// 拉取实时 APM/KPS 与 KWin HUD 上报状态
    PollLive {
        need_apm: bool,
        need_kps: bool,
        kps_keys: Vec<String>,
        kps_show_rain: bool,
        kps_show_groups: bool,
        kps_groups_spec: String,
        kps_rain_lifespan_s: f32,
        kps_graph_bars: Option<(u32, usize)>,
    },
    SetKpsCapture { active: bool },
    PollKpsCapture,
    ResetKps {
        peak: bool,
        counts: bool,
        graph: bool,
        all: bool,
    },
    ResetApmPeak,
    SetHudKpsActive(bool),
    SetUiHidden(bool),
    UpdateConfig {
        cfg: Box<Config>,
        save_disk: bool,
        sync_kwin_listener: bool,
        sync_kwin_rules: bool,
        sync_hud_above: Option<bool>,
        sync_hour_limits: bool,
        sync_lang: Option<Lang>,
        sync_hud_state: bool,
    },
    SaveNow,
    Kwin(KwinOp),
    ExitDaemon,
}

/// 守护进程 → `--ui` 响应
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UiResp {
    Hello {
        store: Store,
        store_rev: u64,
        structure_rev: u64,
        today: String,
        cfg: Config,
        first_run: bool,
        autostart: bool,
        tray_available: bool,
        input_ok: bool,
        input_msg: String,
        screen_px_w: u32,
        screen_w_mm: u32,
        screen_h_mm: u32,
    },
    NotifyReady,
    Snapshot {
        store_rev: u64,
        structure_rev: u64,
        today: String,
        full_store: Option<Store>,
        day_delta: Option<(String, DayEntry, DayEntry)>,
    },
    Live {
        today: String,
        input_ok: bool,
        input_msg: String,
        apm: Option<(u64, u64, f64, u32, u32)>,
        kps: Option<LiveKpsData>,
        kwin_pos_reports: [Option<(f32, f32, bool)>; 2],
        main_hidden_reported: bool,
    },
    Capture(Vec<String>),
    Ack,
    Err(String),
}

/// 守护进程 → `--ui` 推送通知通道消息
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DaemonPush {
    ShowMain,
    ShowSettings,
    ToggleApmHud,
    ToggleKpsHud,
    WakeKps,
    WakeRoot,
    ConfigSync(Box<Config>),
    AutostartState(bool),
    Quit,
}

pub enum LocalStream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl LocalStream {
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }
}

impl io::Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl io::Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

pub enum LocalListener {
    #[cfg(unix)]
    Unix {
        listener: std::os::unix::net::UnixListener,
        path: PathBuf,
    },
    #[cfg(not(unix))]
    Tcp {
        listener: std::net::TcpListener,
    },
}

impl LocalListener {
    pub fn bind_auto() -> io::Result<(Self, String)> {
        #[cfg(unix)]
        {
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(std::env::temp_dir);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = dir.join(format!("kmcounter-{}-{stamp}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let listener = std::os::unix::net::UnixListener::bind(&path)?;
            let addr = format!("unix:{}", path.display());
            Ok((Self::Unix { listener, path }, addr))
        }
        #[cfg(not(unix))]
        {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            Ok((Self::Tcp { listener }, format!("tcp:127.0.0.1:{port}")))
        }
    }

    pub fn accept(&self) -> io::Result<LocalStream> {
        match self {
            #[cfg(unix)]
            Self::Unix { listener, .. } => listener.accept().map(|(s, _)| LocalStream::Unix(s)),
            #[cfg(not(unix))]
            Self::Tcp { listener } => {
                let (s, _) = listener.accept()?;
                let _ = s.set_nodelay(true);
                Ok(LocalStream::Tcp(s))
            }
        }
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let Self::Unix { path, .. } = self;
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn connect_endpoint(addr: &str) -> io::Result<LocalStream> {
    #[cfg(unix)]
    if let Some(p) = addr.strip_prefix("unix:") {
        let s = std::os::unix::net::UnixStream::connect(p)?;
        return Ok(LocalStream::Unix(s));
    }
    if let Some(host_port) = addr.strip_prefix("tcp:") {
        let s = std::net::TcpStream::connect(host_port)?;
        let _ = s.set_nodelay(true);
        return Ok(LocalStream::Tcp(s));
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, format!("无效 IPC 地址: {addr}")))
}

/// 生成进程级高熵随机数作为本机回环认证令牌
pub fn generate_auth_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let stack_hint = (&nanos as *const u128) as usize as u128;
    let mut x = nanos ^ pid.rotate_left(37) ^ stack_hint.rotate_left(13) ^ 0x9e37_79b9_7f4a_7c15;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    format!("{x:032x}")
}

pub fn write_msg<T: Serialize, W: Write>(w: &mut W, msg: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *w, msg).map_err(io::Error::other)?;
    w.write_all(b"\n")?;
    w.flush()
}

pub fn read_msg<T: DeserializeOwned, R: BufRead>(r: &mut R) -> io::Result<T> {
    let mut line = String::new();
    let n = r.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC 通道已关闭"));
    }
    serde_json::from_str(line.trim_end_matches(['\r', '\n'])).map_err(io::Error::other)
}

struct RpcConn {
    reader: BufReader<LocalStream>,
    writer: LocalStream,
}

/// `--ui` 端线程安全的同步 RPC 客户端
pub struct UiRpc {
    conn: Mutex<RpcConn>,
}

impl UiRpc {
    pub fn connect(addr: &str, auth: &str) -> io::Result<(Self, UiResp)> {
        let mut writer = connect_endpoint(addr)?;
        let reader_stream = writer.try_clone()?;
        let mut reader = BufReader::new(reader_stream);
        write_msg(
            &mut writer,
            &UiReq::Handshake {
                auth: auth.to_string(),
                role: "rpc".to_string(),
            },
        )?;
        let hello: UiResp = read_msg(&mut reader)?;
        if let UiResp::Err(e) = &hello {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, e.clone()));
        }
        Ok((
            Self {
                conn: Mutex::new(RpcConn { reader, writer }),
            },
            hello,
        ))
    }

    pub fn call(&self, req: &UiReq) -> io::Result<UiResp> {
        let mut g = self.conn.lock();
        write_msg(&mut g.writer, req)?;
        read_msg(&mut g.reader)
    }

    pub fn poll_snapshot(
        &self,
        known_rev: u64,
        known_struct_rev: u64,
        known_today: &str,
    ) -> Option<(u64, u64, String, Option<Store>, Option<(String, DayEntry, DayEntry)>)> {
        match self.call(&UiReq::PollSnapshot {
            known_rev,
            known_struct_rev,
            known_today: known_today.to_string(),
        }) {
            Ok(UiResp::Snapshot {
                store_rev,
                structure_rev,
                today,
                full_store,
                day_delta,
            }) => Some((store_rev, structure_rev, today, full_store, day_delta)),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn poll_live(
        &self,
        need_apm: bool,
        need_kps: bool,
        kps_keys: &[String],
        kps_show_rain: bool,
        kps_show_groups: bool,
        kps_groups_spec: &str,
        kps_rain_lifespan_s: f32,
        kps_graph_bars: Option<(u32, usize)>,
    ) -> Option<UiResp> {
        self.call(&UiReq::PollLive {
            need_apm,
            need_kps,
            kps_keys: kps_keys.to_vec(),
            kps_show_rain,
            kps_show_groups,
            kps_groups_spec: kps_groups_spec.to_string(),
            kps_rain_lifespan_s,
            kps_graph_bars,
        })
        .ok()
    }

    pub fn set_hud_kps_active(&self, active: bool) {
        let _ = self.call(&UiReq::SetHudKpsActive(active));
    }

    pub fn set_ui_hidden(&self, hidden: bool) {
        let _ = self.call(&UiReq::SetUiHidden(hidden));
    }

    pub fn set_kps_capture(&self, active: bool) {
        let _ = self.call(&UiReq::SetKpsCapture { active });
    }

    pub fn poll_kps_capture(&self) -> Vec<String> {
        match self.call(&UiReq::PollKpsCapture) {
            Ok(UiResp::Capture(v)) => v,
            _ => Vec::new(),
        }
    }

    pub fn reset_kps(&self, peak: bool, counts: bool, graph: bool, all: bool) {
        let _ = self.call(&UiReq::ResetKps {
            peak,
            counts,
            graph,
            all,
        });
    }

    pub fn reset_apm_peak(&self) {
        let _ = self.call(&UiReq::ResetApmPeak);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_config(
        &self,
        cfg: Config,
        save_disk: bool,
        sync_kwin_listener: bool,
        sync_kwin_rules: bool,
        sync_hud_above: Option<bool>,
        sync_hour_limits: bool,
        sync_lang: Option<Lang>,
        sync_hud_state: bool,
    ) {
        let _ = self.call(&UiReq::UpdateConfig {
            cfg: Box::new(cfg),
            save_disk,
            sync_kwin_listener,
            sync_kwin_rules,
            sync_hud_above,
            sync_hour_limits,
            sync_lang,
            sync_hud_state,
        });
    }

    pub fn save_now(&self) {
        let _ = self.call(&UiReq::SaveNow);
    }

    pub fn kwin(&self, op: KwinOp) {
        let _ = self.call(&UiReq::Kwin(op));
    }

    pub fn exit_daemon(&self) {
        let _ = self.call(&UiReq::ExitDaemon);
    }
}

/// 连接并握手单向推送通知流
pub fn connect_notify(addr: &str, auth: &str) -> io::Result<BufReader<LocalStream>> {
    let mut stream = connect_endpoint(addr)?;
    let reader_stream = stream.try_clone()?;
    let mut reader = BufReader::new(reader_stream);
    write_msg(
        &mut stream,
        &UiReq::Handshake {
            auth: auth.to_string(),
            role: "notify".to_string(),
        },
    )?;
    let ack: UiResp = read_msg(&mut reader)?;
    match ack {
        UiResp::NotifyReady => Ok(reader),
        UiResp::Err(e) => Err(io::Error::new(io::ErrorKind::PermissionDenied, e)),
        other => Err(io::Error::other(format!("意外握手响应: {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_listener_roundtrip_and_auth_check() {
        let (listener, addr) = LocalListener::bind_auto().unwrap();
        let token = generate_auth_token();
        let token_srv = token.clone();

        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut stream = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let req: UiReq = read_msg(&mut reader).unwrap();
                match req {
                    UiReq::Handshake { auth, role } if auth == token_srv && role == "rpc" => {
                        write_msg(
                            &mut stream,
                            &UiResp::Hello {
                                store: Store::default(),
                                store_rev: 1,
                                structure_rev: 1,
                                today: "20261205".into(),
                                cfg: Config::default(),
                                first_run: false,
                                autostart: false,
                                tray_available: true,
                                input_ok: true,
                                input_msg: String::new(),
                                screen_px_w: 1920,
                                screen_w_mm: 340,
                                screen_h_mm: 220,
                            },
                        )
                        .unwrap();
                        let next: UiReq = read_msg(&mut reader).unwrap();
                        assert!(matches!(next, UiReq::SaveNow));
                        write_msg(&mut stream, &UiResp::Ack).unwrap();
                    }
                    _ => {
                        write_msg(&mut stream, &UiResp::Err("unauthorized".into())).unwrap();
                    }
                }
            }
        });

        // 错误令牌必须被拒绝
        let bad = UiRpc::connect(&addr, "wrong-token");
        assert!(bad.is_err());

        // 正确令牌成功握手并完成 RPC 往返
        let (rpc, hello) = UiRpc::connect(&addr, &token).unwrap();
        assert!(matches!(hello, UiResp::Hello { store_rev: 1, .. }));
        assert!(matches!(rpc.call(&UiReq::SaveNow).unwrap(), UiResp::Ack));

        srv.join().unwrap();
    }
}
