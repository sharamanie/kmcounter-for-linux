//! 纯后台无头守护进程：只持有采集、统计、托盘、配置与系统级规则，不加载任何 GUI/EGL/OpenGL/字体栈。
//!
//! 当用户需要打开主窗口、设置面板或 APM/KPS 悬浮窗时，由 [`UiSupervisor`] 按需拉起 `<exe> --ui`
//! 子进程并通过 [`crate::ipc`] 同步状态；所有可视化窗口关闭后 `--ui` 完整退出释放全部 GPU/字体内存。

use crate::config::Config;
use crate::ipc::{
    read_msg, write_msg, DaemonPush, KwinOp, LiveKpsData, LocalListener, LocalStream, OpenTarget,
    UiReq, UiResp,
};
use crate::lang::Lang;
use crate::stats::Shared;
use crate::tray::{Tray, TrayCmd};
use parking_lot::Mutex;
use std::io::BufReader;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[cfg(unix)]
static UNIX_SOCKET_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

#[cfg(unix)]
pub(crate) fn cleanup_runtime_socket() {
    if let Some(m) = UNIX_SOCKET_PATH.get() {
        if let Some(p) = m.lock().take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn cleanup_runtime_socket() {}

struct UiSupervisor {
    child: Option<Child>,
    notify_stream: Option<LocalStream>,
    pending_pushes: Vec<DaemonPush>,
    exe_path: PathBuf,
    cfg_path: PathBuf,
    ipc_addr: String,
    auth_token: String,
    first_run_pending: bool,
    shutting_down: bool,
}

impl UiSupervisor {
    fn new(
        exe_path: PathBuf,
        cfg_path: PathBuf,
        ipc_addr: String,
        auth_token: String,
        first_run: bool,
    ) -> Self {
        Self {
            child: None,
            notify_stream: None,
            pending_pushes: Vec::new(),
            exe_path,
            cfg_path,
            ipc_addr,
            auth_token,
            first_run_pending: first_run,
            shutting_down: false,
        }
    }

    fn refresh_child_state(&mut self) {
        if let Some(c) = &mut self.child {
            match c.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    self.notify_stream = None;
                    self.pending_pushes.clear();
                }
                Ok(None) => {}
            }
        }
    }

    fn is_running(&mut self) -> bool {
        self.refresh_child_state();
        self.child.is_some()
    }

    fn push(&mut self, msg: DaemonPush) {
        if self.shutting_down {
            return;
        }
        self.refresh_child_state();
        if self.child.is_none() {
            return;
        }
        if let Some(s) = self.notify_stream.as_mut() {
            if write_msg(s, &msg).is_err() {
                self.notify_stream = None;
            }
        } else {
            self.pending_pushes.push(msg);
        }
    }

    fn attach_notify(&mut self, mut stream: LocalStream) {
        let pending = std::mem::take(&mut self.pending_pushes);
        for msg in &pending {
            if write_msg(&mut stream, msg).is_err() {
                self.notify_stream = None;
                return;
            }
        }
        self.notify_stream = Some(stream);
    }

    fn ensure_running(&mut self, open: OpenTarget, push_if_running: Option<DaemonPush>) {
        if self.shutting_down {
            return;
        }
        self.refresh_child_state();
        if self.child.is_some() {
            if let Some(msg) = push_if_running {
                if let Some(s) = self.notify_stream.as_mut() {
                    if write_msg(s, &msg).is_ok() {
                        return;
                    }
                    // 通知流写失败：旧 `--ui` 正在退出，等它结束再重新拉起
                    self.notify_stream = None;
                    if let Some(mut old) = self.child.take() {
                        let _ = old.wait();
                    }
                } else {
                    self.pending_pushes.push(msg);
                    return;
                }
            } else {
                return;
            }
        }

        self.notify_stream = None;
        self.pending_pushes.clear();
        let mut cmd = Command::new(&self.exe_path);
        cmd.arg("--ui")
            .arg("--open")
            .arg(open.as_arg())
            .arg("--config")
            .arg(&self.cfg_path)
            .env("KMCOUNTER_IPC", &self.ipc_addr)
            .env("KMCOUNTER_IPC_AUTH", &self.auth_token)
            .env(
                "KMCOUNTER_FIRST_RUN",
                if self.first_run_pending { "1" } else { "0" },
            )
            .stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        match cmd.spawn() {
            Ok(child) => {
                self.child = Some(child);
                self.first_run_pending = false;
                log::info!("已按需拉起 UI 进程（open={:?}）", open);
            }
            Err(e) => {
                log::error!("启动 UI 子进程失败: {e}");
            }
        }
    }

    fn shutdown_ui(&mut self) {
        self.shutting_down = true;
        if let Some(mut s) = self.notify_stream.take() {
            let _ = write_msg(&mut s, &DaemonPush::Quit);
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(600);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
    }
}

struct DaemonState {
    shared: Arc<Shared>,
    cfg_shared: Arc<Mutex<Config>>,
    cfg_path: PathBuf,
    stats_path: PathBuf,
    first_run: bool,
    autostart: Arc<AtomicBool>,
    tray_available: bool,
    tray_ctl: Option<Sender<TrayCmd>>,
    supervisor: Mutex<UiSupervisor>,
    exiting: AtomicBool,
}

impl DaemonState {
    fn save_all_now(&self) {
        self.shared.dirty.store(false, Ordering::Relaxed);
        let store = (*self.shared.store.lock()).clone();
        if let Err(e) = store.save(&self.stats_path) {
            log::error!("保存统计数据失败: {e}");
            self.shared.dirty.store(true, Ordering::Relaxed);
        }
        let cfg = self.cfg_shared.lock().clone();
        if let Err(e) = cfg.save(&self.cfg_path) {
            log::error!("保存配置失败: {e}");
        }
    }

    fn shutdown_and_exit(&self) -> ! {
        if self.exiting.swap(true, Ordering::AcqRel) {
            // 另一条线程已在收尾，短暂让出等待其完成 `_exit`
            std::thread::sleep(Duration::from_secs(2));
            crate::force_exit();
        }
        log::info!("正在保存数据并退出守护进程…");
        self.supervisor.lock().shutdown_ui();
        #[cfg(target_os = "linux")]
        crate::kwin::stop_hud_listener();
        cleanup_runtime_socket();
        self.save_all_now();
        crate::force_exit()
    }
}

/// 纯后台守护进程入口：不触碰 OpenGL / Wayland / eframe / 字体。
pub fn run(
    cfg_path: PathBuf,
    stats_path: PathBuf,
    show_request: PathBuf,
    start_minimized: bool,
) {
    let (cfg, first_run) = crate::Config::load(&cfg_path);
    let (mut store, loaded_existing) = crate::Store::load_with_status(&stats_path);

    let purged = store.purge(cfg.history_days_clamped());
    if purged > 0 {
        log::info!("已清理 {purged} 天过期历史数据");
    }
    if purged > 0 || !loaded_existing {
        if let Err(e) = store.save(&stats_path) {
            log::error!("统计数据保存失败: {e}");
        }
    }

    let (mm_w, mm_h) = crate::resolve_screen_mm(&cfg);
    let px_w = crate::resolve_screen_px_w(&cfg);
    let px_per_meter = if mm_w > 0 {
        1000.0 * px_w as f64 / mm_w as f64
    } else {
        0.0
    };
    store.limits = crate::stats::HourLimits::from_config(&cfg, px_per_meter);
    log::info!(
        "分时校验：鼠标移动超过 {} 公里/小时 即作废该小时；鼠标点击 {} 次/小时；键盘 {} 次/小时（0 = 关闭）",
        if cfg.limit_move_km > 0.0 {
            format!("{}", cfg.limit_move_km)
        } else {
            "∞".into()
        },
        if cfg.limit_clicks > 0 {
            cfg.limit_clicks.to_string()
        } else {
            "∞".into()
        },
        if cfg.limit_keystrokes > 0 {
            cfg.limit_keystrokes.to_string()
        } else {
            "∞".into()
        },
    );
    if cfg.limit_move_km > 0.0 && px_per_meter <= 0.0 {
        log::warn!(
            "未知显示器物理尺寸，鼠标移动阈值（{} 公里/小时）暂时无法换算，已忽略",
            cfg.limit_move_km
        );
    }

    let shared = Shared::new(store, mm_w, mm_h);
    shared.screen_px_w.store(px_w, Ordering::Relaxed);
    shared
        .apm_window_secs
        .store(cfg.apm_window_secs, Ordering::Relaxed);
    shared
        .kps_window_ms
        .store(cfg.kps_window_ms, Ordering::Relaxed);
    shared
        .hud_kps_active
        .store(cfg.hud_kps_show, Ordering::Relaxed);
    {
        let mut kps = shared.kps.lock();
        kps.set_monitored(&cfg.kps_key_layout().names());
        kps.set_method(crate::stats::KpsMethod::from_config(&cfg.kps_method));
    }

    crate::input::start(shared.clone());

    let tray_lang = Lang::resolve(&cfg.language);
    let tray: Option<Tray> = crate::tray::start(tray_lang, cfg.hud_apm_show, cfg.hud_kps_show);
    let autostart_state = Arc::new(AtomicBool::new(crate::autostart::is_enabled()));

    #[cfg(target_os = "linux")]
    {
        let skip = cfg.skip_taskbar;
        let hud_on_top = cfg.hud_always_on_top;
        let (ac, kc, ap, kp) = (
            cfg.apm_keep_in_screen,
            cfg.kps_keep_in_screen,
            cfg.apm_hud_pos,
            cfg.kps_hud_pos,
        );
        crate::kwin::set_skip_taskbar(skip, hud_on_top);
        crate::kwin::start_hud_pos_service();
        crate::kwin::sync_hud_listener(ac, kc, ap, kp);
        crate::kwin::sync_hud_rules(ap, kp);
        std::thread::Builder::new()
            .name("kmcounter-kwin".into())
            .spawn(move || {
                for _ in 0..3 {
                    std::thread::sleep(Duration::from_secs(2));
                    crate::kwin::enforce_skip_taskbar(skip, hud_on_top);
                }
            })
            .ok();
    }

    let cfg_shared = Arc::new(Mutex::new(cfg.clone()));

    let (listener, ipc_addr) = match LocalListener::bind_auto() {
        Ok(pair) => pair,
        Err(e) => {
            log::error!("启动本机 IPC 失败: {e}");
            std::process::exit(1);
        }
    };
    #[cfg(unix)]
    if let Some(p) = ipc_addr.strip_prefix("unix:") {
        let slot = UNIX_SOCKET_PATH.get_or_init(|| Mutex::new(None));
        *slot.lock() = Some(PathBuf::from(p));
    }
    let auth_token = crate::ipc::generate_auth_token();
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("kmcounter"));

    let tray_available = tray.is_some();
    let tray_ctl = tray.as_ref().map(|t| t.tx.clone());
    let tray_cmd_tx = tray.as_ref().map(|t| t.cmd_tx.clone());
    let tray_rx = tray.map(|t| t.rx);

    if let Ok(secs) = std::env::var("KMCOUNTER_AUTO_EXIT_SECS").map(|v| v.parse::<u64>()) {
        if let (Ok(secs), Some(tx)) = (secs, tray_cmd_tx) {
            log::info!("调试：{secs} 秒后自动发送退出命令");
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(secs));
                let _ = tx.send(TrayCmd::Exit);
            });
        }
    }

    let state = Arc::new(DaemonState {
        shared: shared.clone(),
        cfg_shared: cfg_shared.clone(),
        cfg_path: cfg_path.clone(),
        stats_path: stats_path.clone(),
        first_run,
        autostart: autostart_state,
        tray_available,
        tray_ctl,
        supervisor: Mutex::new(UiSupervisor::new(
            exe_path,
            cfg_path.clone(),
            ipc_addr,
            auth_token.clone(),
            first_run,
        )),
        exiting: AtomicBool::new(false),
    });

    // 输入唤醒回调：仅当 UI 子进程存在时才顺着推送通道唤醒，零轮询。
    {
        let st = state.clone();
        shared.set_wake(Box::new(move |target| {
            let msg = match target {
                crate::stats::WakeTarget::KpsHud => DaemonPush::WakeKps,
                crate::stats::WakeTarget::Root => DaemonPush::WakeRoot,
            };
            st.supervisor.lock().push(msg);
        }));
    }

    // 后台定时保存线程（30s）
    {
        let st = state.clone();
        std::thread::Builder::new()
            .name("kmcounter-saver".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(30));
                if st.shared.rollover_if_needed() {
                    let days = st.cfg_shared.lock().history_days_clamped();
                    st.shared.store.lock().purge(days);
                    st.shared.bump_structure_rev();
                }
                if st.shared.dirty.load(Ordering::Relaxed) {
                    st.save_all_now();
                }
            })
            .ok();
    }

    // 关机/重启/休眠/注销守卫
    crate::session::spawn_guard(
        shared.clone(),
        cfg_shared.clone(),
        stats_path.clone(),
        cfg_path.clone(),
    );

    // Ctrl+C / SIGTERM
    {
        let st = state.clone();
        std::thread::spawn(move || {
            if ctrlc::set_handler(move || {
                log::info!("收到退出信号，保存数据…");
                st.shutdown_and_exit();
            })
            .is_err()
            {
                log::warn!("无法注册 Ctrl+C 处理器");
            }
        });
    }

    // IPC 服务接受线程
    {
        let st = state.clone();
        let token = auth_token;
        std::thread::Builder::new()
            .name("kmcounter-ipc".into())
            .spawn(move || loop {
                match listener.accept() {
                    Ok(stream) => {
                        let st2 = st.clone();
                        let tok = token.clone();
                        std::thread::Builder::new()
                            .name("kmcounter-ipc-cli".into())
                            .spawn(move || handle_ipc_conn(st2, stream, tok))
                            .ok();
                    }
                    Err(e) => {
                        if st.exiting.load(Ordering::Relaxed) {
                            break;
                        }
                        log::warn!("IPC accept 失败: {e}");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .ok();
    }

    // 二次启动“叫回窗口”监听
    {
        let st = state.clone();
        std::thread::Builder::new()
            .name("kmcounter-showreq".into())
            .spawn(move || {
                let mut last = std::fs::metadata(&show_request)
                    .and_then(|m| m.modified())
                    .ok();
                loop {
                    std::thread::sleep(Duration::from_millis(700));
                    st.supervisor.lock().refresh_child_state();
                    let cur = std::fs::metadata(&show_request)
                        .and_then(|m| m.modified())
                        .ok();
                    let trigger = match (cur, last) {
                        (Some(a), Some(b)) => a != b,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if cur.is_some() {
                        last = cur;
                    }
                    if trigger {
                        log::info!("收到显示窗口请求（另一实例启动）");
                        st.supervisor
                            .lock()
                            .ensure_running(OpenTarget::Main, Some(DaemonPush::ShowMain));
                    }
                }
            })
            .ok();
    }

    // 启动 UI 策略：
    // - 正常启动：打开主界面（以及已开启的 HUD）；
    // - `--minimized` 且开着 HUD：只打开 HUD（主界面保持收起，不闪窗）；
    // - `--minimized` 且全关 HUD：不启动 UI 子进程，常驻约 6~10 MB。
    let debug_panels = std::env::var("KMCOUNTER_START_PANELS")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let any_hud = cfg.hud_apm_show || cfg.hud_kps_show;
    if !start_minimized || debug_panels {
        state.supervisor.lock().ensure_running(OpenTarget::Main, None);
    } else if any_hud {
        state.supervisor.lock().ensure_running(OpenTarget::Hud, None);
    } else {
        log::info!("已按 --minimized 纯后台启动（无界面/无显卡栈常驻）");
    }

    // 主线程：消费托盘菜单命令（无托盘时静默等待退出信号）
    if let Some(rx) = tray_rx {
        while let Ok(cmd) = rx.recv() {
            handle_tray_cmd(&state, cmd);
        }
    } else {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
}

fn handle_tray_cmd(state: &Arc<DaemonState>, cmd: TrayCmd) {
    match cmd {
        TrayCmd::Show => {
            log::info!("托盘：显示窗口");
            state
                .supervisor
                .lock()
                .ensure_running(OpenTarget::Main, Some(DaemonPush::ShowMain));
        }
        TrayCmd::Settings => {
            log::info!("托盘：显示窗口（打开设置）");
            state
                .supervisor
                .lock()
                .ensure_running(OpenTarget::Settings, Some(DaemonPush::ShowSettings));
        }
        TrayCmd::ToggleHud | TrayCmd::ToggleApmHud => {
            let mut sup = state.supervisor.lock();
            if sup.is_running() {
                sup.push(DaemonPush::ToggleApmHud);
            } else {
                let (apm_show, kps_show) = {
                    let mut cfg = state.cfg_shared.lock();
                    cfg.hud_apm_show = !cfg.hud_apm_show;
                    let _ = cfg.save(&state.cfg_path);
                    log::info!(
                        "托盘切换 APM 悬浮窗 → {}",
                        if cfg.hud_apm_show { "开" } else { "关" }
                    );
                    (cfg.hud_apm_show, cfg.hud_kps_show)
                };
                if let Some(tx) = &state.tray_ctl {
                    let _ = tx.send(TrayCmd::HudState {
                        apm: apm_show,
                        kps: kps_show,
                    });
                }
                if apm_show {
                    sup.ensure_running(OpenTarget::Hud, None);
                }
            }
        }
        TrayCmd::ToggleKpsHud => {
            let mut sup = state.supervisor.lock();
            if sup.is_running() {
                sup.push(DaemonPush::ToggleKpsHud);
            } else {
                let (apm_show, kps_show) = {
                    let mut cfg = state.cfg_shared.lock();
                    cfg.hud_kps_show = !cfg.hud_kps_show;
                    let _ = cfg.save(&state.cfg_path);
                    state
                        .shared
                        .hud_kps_active
                        .store(cfg.hud_kps_show, Ordering::Relaxed);
                    log::info!(
                        "托盘切换 KPS 悬浮窗 → {}",
                        if cfg.hud_kps_show { "开" } else { "关" }
                    );
                    (cfg.hud_apm_show, cfg.hud_kps_show)
                };
                if let Some(tx) = &state.tray_ctl {
                    let _ = tx.send(TrayCmd::HudState {
                        apm: apm_show,
                        kps: kps_show,
                    });
                }
                if kps_show {
                    sup.ensure_running(OpenTarget::Hud, None);
                }
            }
        }
        TrayCmd::ToggleAutostart => {
            let (new_state, cfg_copy) = {
                let mut cfg = state.cfg_shared.lock();
                let s = !cfg.autostart;
                match crate::autostart::set(s) {
                    Ok(_) => {
                        cfg.autostart = s;
                        let _ = cfg.save(&state.cfg_path);
                    }
                    Err(_) => {}
                }
                (cfg.autostart, cfg.clone())
            };
            state.autostart.store(new_state, Ordering::Relaxed);
            if let Some(tx) = &state.tray_ctl {
                let _ = tx.send(TrayCmd::AutostartState(new_state));
            }
            let mut sup = state.supervisor.lock();
            if sup.is_running() {
                sup.push(DaemonPush::AutostartState(new_state));
                sup.push(DaemonPush::ConfigSync(Box::new(cfg_copy)));
            }
        }
        TrayCmd::Exit => {
            state.shutdown_and_exit();
        }
        TrayCmd::AutostartState(_) | TrayCmd::HudState { .. } | TrayCmd::Language(_) => {}
    }
}

fn handle_ipc_conn(state: Arc<DaemonState>, mut stream: LocalStream, expected_auth: String) {
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let Ok(first) = read_msg::<UiReq, _>(&mut reader) else {
        return;
    };
    let UiReq::Handshake { auth, role } = first else {
        let _ = write_msg(&mut stream, &UiResp::Err("expected handshake".into()));
        return;
    };
    if auth != expected_auth {
        let _ = write_msg(&mut stream, &UiResp::Err("unauthorized".into()));
        return;
    }

    if role == "notify" {
        if write_msg(&mut stream, &UiResp::NotifyReady).is_err() {
            return;
        }
        state.supervisor.lock().attach_notify(stream);
        return;
    }

    if role != "rpc" {
        let _ = write_msg(&mut stream, &UiResp::Err(format!("unknown role: {role}")));
        return;
    }

    let hello = {
        let store = (*state.shared.store.lock()).clone();
        let cfg = state.cfg_shared.lock().clone();
        UiResp::Hello {
            store,
            store_rev: state.shared.store_rev(),
            structure_rev: state.shared.structure_rev(),
            today: state.shared.today.lock().clone(),
            cfg,
            first_run: state.first_run,
            autostart: state.autostart.load(Ordering::Relaxed),
            tray_available: state.tray_available,
            input_ok: state.shared.input_ok.load(Ordering::Relaxed),
            input_msg: state.shared.input_msg.lock().clone(),
            screen_px_w: state.shared.screen_px_w.load(Ordering::Relaxed),
            screen_w_mm: state.shared.screen_w_mm.load(Ordering::Relaxed),
            screen_h_mm: state.shared.screen_h_mm.load(Ordering::Relaxed),
        }
    };
    if write_msg(&mut stream, &hello).is_err() {
        return;
    }

    while let Ok(req) = read_msg::<UiReq, _>(&mut reader) {
        let resp = process_rpc(&state, req);
        if write_msg(&mut stream, &resp).is_err() {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(40));
    state.supervisor.lock().refresh_child_state();
}

fn process_rpc(state: &Arc<DaemonState>, req: UiReq) -> UiResp {
    match req {
        UiReq::PollSnapshot {
            known_rev,
            known_struct_rev,
            known_today,
        } => {
            if state.shared.rollover_if_needed() {
                let days = state.cfg_shared.lock().history_days_clamped();
                state.shared.store.lock().purge(days);
                state.shared.bump_structure_rev();
            }
            let rev = state.shared.store_rev();
            let srev = state.shared.structure_rev();
            let today = state.shared.today.lock().clone();
            if known_rev == rev && known_struct_rev == srev && known_today == today {
                UiResp::Snapshot {
                    store_rev: rev,
                    structure_rev: srev,
                    today,
                    full_store: None,
                    day_delta: None,
                }
            } else if known_struct_rev != srev || known_rev == 0 || known_today != today {
                let store = (*state.shared.store.lock()).clone();
                UiResp::Snapshot {
                    store_rev: rev,
                    structure_rev: srev,
                    today,
                    full_store: Some(store),
                    day_delta: None,
                }
            } else {
                let delta = {
                    let s = state.shared.store.lock();
                    let d = s.days.get(&today).cloned().unwrap_or_default();
                    let t = s.total.clone();
                    (today.clone(), d, t)
                };
                UiResp::Snapshot {
                    store_rev: rev,
                    structure_rev: srev,
                    today,
                    full_store: None,
                    day_delta: Some(delta),
                }
            }
        }
        UiReq::PollLive {
            need_apm,
            need_kps,
            kps_keys,
            kps_show_rain,
            kps_show_groups,
            kps_groups_spec,
            kps_rain_lifespan_s,
            kps_graph_bars,
        } => {
            let today = state.shared.today.lock().clone();
            let input_ok = state.shared.input_ok.load(Ordering::Relaxed);
            let input_msg = state.shared.input_msg.lock().clone();
            let apm = if need_apm {
                let (k, c, d) = {
                    let s = state.shared.store.lock();
                    if let Some(entry) = s.days.get(&today) {
                        (
                            entry.keystrokes,
                            entry.mouse_clicks(),
                            state.shared.px_to_meters(entry.mouse.move_px),
                        )
                    } else {
                        (0, 0, 0.0)
                    }
                };
                let w = state.shared.apm_window_secs.load(Ordering::Relaxed);
                let (cur, peak) = state.shared.apm.lock().get(&today, w);
                Some((k, c, d, cur, peak))
            } else {
                None
            };
            let kps = if need_kps {
                let kps_w = state.shared.kps_window_ms.load(Ordering::Relaxed);
                let now = Instant::now();
                let mut g = state.shared.kps.lock();
                let (cur_kps, peak_kps) = g.get(&today, kps_w);
                let key_infos = g.query_keys(&kps_keys, kps_w);
                let method = g.method();
                let avg_kps = g.avg();
                let rain = if kps_show_rain {
                    let span = Duration::from_secs_f32(kps_rain_lifespan_s.max(0.1));
                    g.rain_spans(&kps_keys, span, now)
                } else {
                    Vec::new()
                };
                let groups = if kps_show_groups {
                    let defs = crate::stats::parse_kps_groups(&kps_groups_spec);
                    g.query_groups(&defs, kps_w)
                } else {
                    Vec::new()
                };
                let graph_bars = kps_graph_bars.map(|(span_secs, bars)| {
                    g.history_bars(now, span_secs, bars)
                        .into_iter()
                        .map(|v| v as f32)
                        .collect()
                });
                Some(LiveKpsData {
                    cur_kps,
                    peak_kps,
                    avg_kps,
                    method,
                    key_infos,
                    rain,
                    groups,
                    graph_bars,
                })
            } else {
                None
            };
            #[cfg(target_os = "linux")]
            let (kwin_pos_reports, main_hidden_reported) = {
                let r = crate::kwin::hud_pos_reports();
                (
                    [
                        r[0].map(|x| (x.pos.0, x.pos.1, x.user_moved)),
                        r[1].map(|x| (x.pos.0, x.pos.1, x.user_moved)),
                    ],
                    crate::kwin::take_main_hidden(),
                )
            };
            #[cfg(not(target_os = "linux"))]
            let (kwin_pos_reports, main_hidden_reported) = ([None, None], false);

            UiResp::Live {
                today,
                input_ok,
                input_msg,
                apm,
                kps,
                kwin_pos_reports,
                main_hidden_reported,
            }
        }
        UiReq::SetKpsCapture { active } => {
            if active {
                state.shared.kps_capture_buf.lock().clear();
                state
                    .shared
                    .kps_capture_active
                    .store(true, Ordering::Relaxed);
            } else {
                state
                    .shared
                    .kps_capture_active
                    .store(false, Ordering::Relaxed);
                state.shared.kps_capture_buf.lock().clear();
            }
            UiResp::Ack
        }
        UiReq::PollKpsCapture => {
            let v = state.shared.kps_capture_buf.lock().clone();
            UiResp::Capture(v)
        }
        UiReq::ResetKps {
            peak,
            counts,
            graph,
            all,
        } => {
            let mut kps = state.shared.kps.lock();
            if all {
                kps.reset_all();
            } else {
                if counts {
                    kps.reset_counts();
                }
                if peak {
                    kps.reset_peak();
                }
                if graph {
                    kps.reset_graph();
                }
            }
            UiResp::Ack
        }
        UiReq::ResetApmPeak => {
            state.shared.apm.lock().reset_peak();
            UiResp::Ack
        }
        UiReq::SetHudKpsActive(active) => {
            state.shared.hud_kps_active.store(active, Ordering::Relaxed);
            UiResp::Ack
        }
        UiReq::SetUiHidden(hidden) => {
            state.shared.ui_hidden.store(hidden, Ordering::Relaxed);
            UiResp::Ack
        }
        UiReq::UpdateConfig {
            cfg,
            save_disk,
            sync_kwin_listener,
            sync_kwin_rules,
            sync_hud_above,
            sync_hour_limits,
            sync_lang,
            sync_hud_state,
        } => {
            {
                let mut g = state.cfg_shared.lock();
                *g = (*cfg).clone();
                if save_disk {
                    let _ = g.save(&state.cfg_path);
                }
            }
            state
                .shared
                .apm_window_secs
                .store(cfg.apm_window_secs, Ordering::Relaxed);
            state
                .shared
                .kps_window_ms
                .store(cfg.kps_window_ms, Ordering::Relaxed);
            state
                .shared
                .hud_kps_active
                .store(cfg.hud_kps_show, Ordering::Relaxed);
            {
                let mut kps = state.shared.kps.lock();
                kps.set_monitored(&cfg.kps_key_layout().names());
                kps.set_method(crate::stats::KpsMethod::from_config(&cfg.kps_method));
            }
            if sync_hour_limits {
                let (mm_w, mm_h) = crate::resolve_screen_mm(&cfg);
                let px_w = crate::resolve_screen_px_w(&cfg);
                state.shared.screen_w_mm.store(mm_w, Ordering::Relaxed);
                state.shared.screen_h_mm.store(mm_h, Ordering::Relaxed);
                state.shared.screen_px_w.store(px_w, Ordering::Relaxed);
                let ppm = if mm_w > 0 && px_w > 0 {
                    1000.0 * px_w as f64 / mm_w as f64
                } else {
                    0.0
                };
                state.shared.store.lock().limits =
                    crate::stats::HourLimits::from_config(&cfg, ppm);
                state.shared.bump_structure_rev();
            }
            if sync_hud_state {
                if let Some(tx) = &state.tray_ctl {
                    let _ = tx.send(TrayCmd::HudState {
                        apm: cfg.hud_apm_show,
                        kps: cfg.hud_kps_show,
                    });
                }
            }
            if let Some(lang) = sync_lang {
                if let Some(tx) = &state.tray_ctl {
                    let _ = tx.send(TrayCmd::Language(lang));
                }
            }
            #[cfg(target_os = "linux")]
            {
                if sync_kwin_listener {
                    crate::kwin::sync_hud_listener(
                        cfg.apm_keep_in_screen,
                        cfg.kps_keep_in_screen,
                        cfg.apm_hud_pos,
                        cfg.kps_hud_pos,
                    );
                }
                if sync_kwin_rules {
                    crate::kwin::sync_hud_rules(cfg.apm_hud_pos, cfg.kps_hud_pos);
                }
                if let Some(above) = sync_hud_above {
                    crate::kwin::set_hud_above_public(above);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (sync_kwin_listener, sync_kwin_rules, sync_hud_above);
            UiResp::Ack
        }
        UiReq::SaveNow => {
            state.save_all_now();
            UiResp::Ack
        }
        UiReq::Kwin(op) => {
            run_kwin_op(op);
            UiResp::Ack
        }
        UiReq::ExitDaemon => {
            let st = Arc::clone(state);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                st.shutdown_and_exit();
            });
            UiResp::Ack
        }
        UiReq::Handshake { .. } => UiResp::Err("already handshaked".into()),
    }
}

fn run_kwin_op(op: KwinOp) {
    #[cfg(target_os = "linux")]
    match op {
        KwinOp::ParkMain => {
            std::thread::spawn(|| {
                crate::kwin::park_main_window();
                crate::kwin::clear_keep_above();
            });
        }
        KwinOp::UnparkMain { keep_on_top } => {
            std::thread::spawn(move || {
                crate::kwin::unpark_main_window(keep_on_top);
            });
        }
        KwinOp::UnminimizeActivate { keep_on_top } => {
            std::thread::spawn(move || {
                crate::kwin::unminimize_activate(keep_on_top);
            });
        }
        KwinOp::ClearKeepAbove => {
            std::thread::spawn(|| {
                crate::kwin::clear_keep_above();
            });
        }
        KwinOp::SetSkipTaskbar { skip, hud_above } => {
            crate::kwin::set_skip_taskbar(skip, hud_above);
        }
        KwinOp::SetHudAbove(above) => {
            crate::kwin::set_hud_above_public(above);
        }
        KwinOp::SyncHudListener {
            apm_clamp,
            kps_clamp,
            apm_pos,
            kps_pos,
        } => {
            crate::kwin::sync_hud_listener(apm_clamp, kps_clamp, apm_pos, kps_pos);
        }
        KwinOp::SyncHudRules { apm_pos, kps_pos } => {
            crate::kwin::sync_hud_rules(apm_pos, kps_pos);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = op;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_target_roundtrip() {
        for t in [OpenTarget::Main, OpenTarget::Settings, OpenTarget::Hud] {
            assert_eq!(OpenTarget::from_arg(t.as_arg()), t);
        }
    }
}
