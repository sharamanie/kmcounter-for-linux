//! KMCounter-rs：用 Rust 重建的 KMCounter（键鼠使用统计 + 键盘热力图）
//! 支持 Windows（低级钩子）与 Linux/Arch（evdev，X11/Wayland 皆可）。

mod autostart;
mod chart;
mod config;
mod controller;
mod daemon;
mod export;
mod fonts;
mod fsutil;
mod gui;
mod import;
mod input;
mod ipc;
mod keys;
mod kwin;
mod lang;
#[cfg(feature = "softshot")]
mod softshot;
mod session;
mod stats;
mod tray;
mod trend;

use config::Config;
use lang::{strings, Lang};
use stats::{Shared, Store};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

const APP: &str = "KMCounter-rs";

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,kmcounter=info")).init();
    shorten_proc_title_to_ascii();

    let mut config_path: Option<PathBuf> = None;
    let mut export_path: Option<Option<PathBuf>> = None;
    let mut import_path: Option<PathBuf> = None;
    let mut ui_worker = false;
    let mut start_minimized = false;
    let mut open_target = ipc::OpenTarget::Main;
    let mut rest: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => {
                config_path = Some(take_value(&mut args, "--config"));
            }
            "--export" => {
                // 可跟路径；不带路径则导出到当前目录 kmcounter_export_日期.csv。
                // 用 peek 而不是 next+filter：`--export --stats` 里的 --stats 要留给主循环处理
                let p = match args.peek() {
                    Some(v) if !v.starts_with('-') => Some(PathBuf::from(args.next().unwrap())),
                    _ => None,
                };
                export_path = Some(p);
            }
            "--import" => {
                // 导入原版 KMCounter.ini
                import_path = Some(take_value(&mut args, "--import"));
            }
            "--ui" => {
                ui_worker = true;
            }
            "--minimized" => {
                start_minimized = true;
            }
            "--open" => {
                let v = take_value(&mut args, "--open");
                open_target = ipc::OpenTarget::from_arg(&v.to_string_lossy());
            }
            _ => rest.push(a),
        }
    }

    let dir = config::data_dir(config_path.clone());
    let cfg_path = if config_path.is_some() {
        config_path.unwrap()
    } else {
        dir.join("config.toml")
    };
    let stats_path = cfg_path.with_file_name("stats.json");

    for a in &rest {
        match a.as_str() {
            "--version" | "-V" => {
                println!("{APP} v{}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--stats" => {
                cmd_stats(&stats_path, &cfg_path);
                return;
            }
            "--reset" => {
                cmd_reset(&stats_path);
                return;
            }
            other => {
                eprintln!("未知参数: {other}\n");
                print_help();
                std::process::exit(2);
            }
        }
    }

    if let Some(path) = import_path {
        cmd_import(&stats_path, &cfg_path, path);
        return;
    }

    if let Some(path) = export_path {
        cmd_export(&stats_path, &cfg_path, path);
        return;
    }

    if ui_worker {
        run_ui_worker(cfg_path, stats_path, open_target);
        return;
    }

    run_app(cfg_path, stats_path, start_minimized);
}

/// 取一个选项值：缺参或下一个参数又是选项时报错退出（而不是静默忽略、直接启动 GUI）
fn take_value(args: &mut std::iter::Peekable<impl Iterator<Item = String>>, opt: &str) -> PathBuf {
    match args.peek() {
        Some(v) if !v.starts_with('-') => PathBuf::from(args.next().unwrap()),
        _ => {
            eprintln!("{opt} 缺少路径参数\n");
            print_help();
            std::process::exit(2);
        }
    }
}

/// Linux：程序所在路径含非 ASCII（比如 `/home/inui/项目/…`）时，把 `/proc/self/cmdline`
/// 里的 argv[0] 原地改写成纯 ASCII 的 `kmcounter`。
///
/// 为什么：`/proc` 里的字节本身是合法 UTF-8（`ps` 显示正常），但 KDE 系统监视器渲染
/// 命令行列时会把非 ASCII 解码成乱码。数据侧没问题、监视器侧我们改不了，唯一的程序侧
/// 办法就是别让路径进 cmdline —— 显示成 `kmcounter` 后任何监视器都不可能乱码。
/// 目录不用改名：`/proc/self/exe`、`current_exe()`、datadir.txt 解析都不受影响
/// （它们走另一条路，不读 argv）；autostart 的 .desktop 里仍是完整真实路径。
#[cfg(target_os = "linux")]
fn shorten_proc_title_to_ascii() {
    // glibc 把 argv[0] 的指针暴露在 program_invocation_name（指向栈上 argv 区同一块内存）；
    // 新标题更短时“原地覆盖 + NUL 填充”是经典 setproctitle 做法，安全
    extern "C" {
        static mut program_invocation_name: *mut libc::c_char;
    }
    unsafe {
        let p = program_invocation_name;
        if p.is_null() {
            return;
        }
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
        }
        // 只有路径里确实有非 ASCII 字节才改写；纯英文路径保持原样（ps 里还能看到完整路径）
        let orig = std::slice::from_raw_parts(p as *const u8, len);
        if orig.is_ascii() {
            return;
        }
        let title = b"kmcounter\0";
        debug_assert!(title.len() <= len, "argv[0] 比 kmcounter 还短，理论上不可能");
        for i in 0..len {
            *p.add(i) = if i < title.len() { title[i] as libc::c_char } else { 0 };
        }
        log::debug!("进程命令行已改写为 kmcounter（原路径含非 ASCII，避免系统监视器乱码）");
    }
}

#[cfg(not(target_os = "linux"))]
fn shorten_proc_title_to_ascii() {}

fn print_help() {
    println!(
        "{APP} v{} — 键鼠使用统计 + 键盘热力图（Rust 重建版 KMCounter）

用法:
  kmcounter               常驻运行（托盘 + 统计窗口）
  kmcounter --minimized   静默后台运行（仅托盘/悬浮窗，关闭主窗口后释放 GUI 内存）
  kmcounter --stats       在终端查看今日/总计统计
  kmcounter --export [路径]  导出每日数据 CSV（同目录另存 *_hourly.csv 分时明细）
                             默认 ./kmcounter_export_日期.csv
  kmcounter --reset       重置数据（询问 today/all）
  kmcounter --import INI   导入原版 KMCounter 的 KMCounter.ini 数据
  kmcounter --config PATH 指定配置文件路径（stats.json 存放在同目录）
  kmcounter --version     显示版本

参数:
  -c, --config <PATH>     配置文件路径
  -h, --help              显示本帮助",
        env!("CARGO_PKG_VERSION")
    );
}

/// 导出每日数据 CSV（按日期升序；只含有数据的天）
fn cmd_export(stats_path: &Path, cfg_path: &Path, out: Option<PathBuf>) {
    let store = Store::load(stats_path);
    if store.days.is_empty() {
        println!("没有可导出的数据。");
        return;
    }

    // 与 --stats 相同的换算参数
    let cfg = Config::load_readonly(cfg_path);
    let mm_w = resolve_screen_mm(&cfg).0 as f64;
    let px_w = resolve_screen_px_w(&cfg) as f64;
    let px_to_m = |px: f64| px * mm_w / px_w / 1000.0;

    let out = out.unwrap_or_else(|| PathBuf::from(format!("kmcounter_export_{}.csv", stats::today_string())));
    // 实际导出统一走 export 模块（与设置面板的「导出数据…」按钮同一份实现）
    match export::export_to(&store, &cfg, &out, px_to_m) {
        Ok(e) => {
            println!("已导出 {} 天的数据（{} 个小时明细）", e.days, e.hours);
            for f in &e.files {
                println!("  → {}", f.display());
            }
        }
        Err(e) => {
            eprintln!("导出失败: {e}");
            std::process::exit(1);
        }
    }
}

/// 导入原版 KMCounter（AHK）的 KMCounter.ini
fn cmd_import(stats_path: &Path, cfg_path: &Path, ini_path: PathBuf) {
    let ini = match import::read_ini(&ini_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("无法解析 {}：{e}", ini_path.display());
            std::process::exit(1);
        }
    };

    let mut store = Store::load(stats_path);
    let before_days = store.days.len();

    // 鼠标“米 → 像素”换算：用本机屏幕的比例，这样界面显示的距离与原版一致
    let cfg = Config::load_readonly(cfg_path);
    let mm_w = resolve_screen_mm(&cfg).0;
    let px_w = resolve_screen_px_w(&cfg);
    let px_per_meter = if mm_w > 0 { 1000.0 * px_w as f64 / mm_w as f64 } else { 0.0 };

    let rep = import::import(&ini, &mut store, px_per_meter);

    println!("── 导入结果 ──");
    println!("数据区间    {} → {}", rep.first_day, rep.last_day);
    println!("导入天数    {}（原有 {} 天，现有 {} 天）", rep.days_imported, before_days, store.days.len());
    if !rep.days_skipped.is_empty() {
        println!("跳过天数    {}（新版本已有当天数据，保持不动）：{}", rep.days_skipped.len(), rep.days_skipped.join(", "));
    }
    println!("键盘敲击    {} 次（布局内 {} / 布局外 {}）", rep.keystrokes, rep.keys_in_layout, rep.keys_outside);
    println!(
        "鼠标移动    {:.2} 米 → 存储为 {:.0} 像素（按 {}毫米 / {}像素 换算）",
        rep.move_meters, rep.move_px, mm_w.max(1), px_w
    );
    if !rep.other_keys.is_empty() {
        let list: Vec<String> = rep.other_keys.iter().take(8).map(|(sc, n)| format!("sc{sc}×{n}")).collect();
        println!("布局外按键  {}（{}）", if rep.other_keys.len() > 8 { "部分" } else { "全部" }, list.join(" "));
    }
    if rep.days_adjusted > 0 {
        let (d, declared, actual) = rep.max_deviation.clone().unwrap_or_default();
        println!(
            "数据修正    {} 天的 keystrokes 与逐键合计不符，已按逐键合计修正（最多 {d}: 原版 {declared} → {actual}）",
            rep.days_adjusted
        );
    }
    println!("全历史总计  已按导入的天数汇总（原版 [total] 节声明 {} 次，与逐日数据本身不一致，未直接采用）", rep.ini_total_keystrokes);
    if let Some((w, h)) = rep.ini_screen_mm {
        println!("原版屏幕    物理 {w}×{h} 毫米（可在设置里填入“屏幕尺寸”）");
    }
    if let Some(l) = rep.ini_layout {
        println!("原版布局    键宽 {} 键高 {} 键间距 {} 水平间距 {} 垂直间距 {}", l[0], l[1], l[2], l[3], l[4]);
    }

    if let Err(e) = store.save(stats_path) {
        eprintln!("保存失败: {e}");
        std::process::exit(1);
    }
    println!("已写入 {}", stats_path.display());

    // 导入的历史可能早于 history_days：不改大一点，程序启动时会把它们清理掉
    if let Some(storage) = rep.ini_history_days {
        let mut cfg = Config::load_readonly(cfg_path);
        if storage > cfg.history_days {
            let old = cfg.history_days;
            cfg.history_days = storage;
            if let Err(e) = cfg.save(cfg_path) {
                eprintln!("更新 history_days 失败: {e}");
            } else {
                println!("历史保留天数 {} → {}（原版设置为 {storage}，否则旧数据会被自动清理）", old, storage);
            }
        }
    }
    println!("提示：程序正在运行时导入无效（它会在保存时覆盖），请先退出再导入。");
}

fn cmd_reset(stats_path: &Path) {
    println!("1) 仅重置今日数据  2) 清空全部历史数据");
    print!("请选择 [1/2]: ");
    use std::io::Write;
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    match line.trim() {
        "1" => {
            let mut store = Store::load(stats_path);
            let today = stats::today_string();
            store.reset_day(&today);
            store.save(stats_path).ok();
            println!("已重置今日数据（总计不受影响）。");
        }
        "2" => {
            let _ = std::fs::remove_file(stats_path);
            println!("已清空全部数据。");
        }
        _ => println!("已取消。"),
    }
}

fn cmd_stats(stats_path: &Path, cfg_path: &Path) {
    let lang = strings(Lang::resolve("auto"));
    let store = Store::load(stats_path);
    let today = stats::today_string();
    let cfg = Config::load_readonly(cfg_path);
    let mm_w = crate::resolve_screen_mm(&cfg).0 as f64;
    let px_w = resolve_screen_px_w(&cfg) as f64;

    let show = |title: &str, d: Option<&stats::BucketStats>| {
        let d = d.cloned().unwrap_or_default();
        println!("── {title} ──");
        println!(
            "{:<10} {:.2} {}",
            lang.mouse_move,
            d.mouse.move_px * mm_w / px_w / 1000.0,
            lang.unit_m
        );
        println!("{:<10} {} {}", lang.keystrokes, d.keystrokes, lang.unit_times.trim());
        // 键盘分区：键盘敲击的细分（只算布局内的按键）
        for z in keys::ZONES {
            let name = match z {
                keys::Zone::Main => lang.zone_main,
                keys::Zone::Function => lang.zone_function,
                keys::Zone::Control => lang.zone_control,
                keys::Zone::Numpad => lang.zone_numpad,
            };
            println!("  {:<8} {}", name, keys::zone_sum(z, |i| d.key_count(i)));
        }
        println!(
            "{:<10} L={} R={} M={} X={} W={} H={}",
            lang.lbutton, d.mouse.lb, d.mouse.rb, d.mouse.mb, d.mouse.xb, d.mouse.wheel, d.mouse.hwheel
        );
    };
    show(&format!("{} ({today})", lang.col_today), store.day(&today).map(|d| &d.bucket));
    show(lang.total_label, Some(&store.total.bucket));

    // 分时：今日各小时（只列有数据的小时）+ 最活跃时段
    if let Some(entry) = store.day(&today) {
        if !entry.hours.is_empty() {
            println!("── {} ──", lang.hour_dist);
            let mut hours: Vec<(u8, u64, f64)> = entry
                .hours
                .iter()
                .map(|(h, u)| (*h, u.keystrokes, u.mouse.move_px * mm_w / px_w / 1000.0))
                .collect();
            hours.sort_by_key(|(h, _, _)| *h);
            for (h, ks, mv) in &hours {
                let bad = entry.hour_invalid(*h);
                println!(
                    "{}{}   {} {} {}   {} {:.2} {}{}",
                    h,
                    lang.hour_suffix,
                    lang.keystrokes,
                    ks,
                    lang.unit_times.trim(),
                    lang.mouse_move,
                    mv,
                    lang.unit_m,
                    if bad { "   [已作废，未计入当日/总计]" } else { "" }
                );
            }
            if let Some((h, ks, _)) = hours.iter().max_by_key(|(_, k, _)| *k) {
                println!("{}: {}{} ({ks} {})", lang.hour_peak, h, lang.hour_suffix, lang.unit_times.trim());
            }
        }
    }

    // 最常用按键
    let day = store.day(&today).cloned().unwrap_or_default();
    let mut kv: Vec<(String, u64)> = keys::KEYS
        .iter()
        .enumerate()
        .map(|(i, k)| (k.name.to_string(), day.keys.get(i).copied().unwrap_or(0)))
        .filter(|(_, c)| *c > 0)
        .collect();
    for (id, c) in &day.other {
        kv.push((stats::other_key_label(id), *c));
    }
    kv.sort_by(|a, b| b.1.cmp(&a.1));
    if !kv.is_empty() {
        println!("── {} ──", lang.top_keys);
        for (name, c) in kv.iter().take(15) {
            println!("{:<12} {}", name, c);
        }
    }
}

fn run_app(cfg_path: PathBuf, stats_path: PathBuf, start_minimized: bool) {
    // Windows 双击/开机启动会给控制台程序分配一个黑窗口：守护/GUI 模式下摘掉它
    //（--stats 等命令行模式在这之前就已返回，输出不受影响）
    #[cfg(windows)]
    detach_console();

    let show_request = config::data_dir(None).join("show.request");

    // 单实例：已在运行则请求它显示窗口（而不是干巴巴报错）
    if let Err(msg) = acquire_single_instance() {
        match std::fs::write(&show_request, b"show\n") {
            Ok(_) => {
                eprintln!("{APP}: {msg}\n已请求正在运行的实例显示窗口。");
                #[cfg(target_os = "linux")]
                if !kwin::is_kde() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    eprintln!("提示：当前 Wayland 会话不支持程序自行恢复窗口，若窗口已最小化请点击任务栏条目。");
                }
            }
            Err(_) => eprintln!("{APP}: {msg}"),
        }
        std::process::exit(0);
    }

    daemon::run(cfg_path, stats_path, show_request, start_minimized);
}

/// `--ui` 按需界面子进程：仅在需要展示主窗口 / 设置 / 悬浮窗时由守护进程拉起，
/// 关闭全部窗口后彻底退出释放 OpenGL/EGL/Mesa/字体栈内存。
fn run_ui_worker(cfg_path: PathBuf, stats_path: PathBuf, open_target: ipc::OpenTarget) {
    #[cfg(windows)]
    detach_console();

    let Ok(ipc_addr) = std::env::var("KMCOUNTER_IPC") else {
        log::error!("--ui 模式缺少 KMCOUNTER_IPC 环境变量");
        std::process::exit(2);
    };
    let auth = std::env::var("KMCOUNTER_IPC_AUTH").unwrap_or_default();
    let first_run = std::env::var("KMCOUNTER_FIRST_RUN").map(|v| v == "1").unwrap_or(false);

    let (rpc, hello) = match ipc::UiRpc::connect(&ipc_addr, &auth) {
        Ok(pair) => pair,
        Err(e) => {
            log::error!("连接守护进程 IPC 失败: {e}");
            std::process::exit(1);
        }
    };
    let notify_reader = match ipc::connect_notify(&ipc_addr, &auth) {
        Ok(r) => r,
        Err(e) => {
            log::error!("连接守护进程推送通道失败: {e}");
            std::process::exit(1);
        }
    };

    let ipc::UiResp::Hello {
        store,
        store_rev,
        structure_rev,
        today,
        cfg,
        first_run: hello_first_run,
        autostart: _,
        tray_available,
        input_ok,
        input_msg,
        screen_px_w,
        screen_w_mm,
        screen_h_mm,
    } = hello
    else {
        log::error!("无效 Hello 响应");
        std::process::exit(1);
    };

    let rpc = Arc::new(rpc);
    let shared = Shared::new(store, screen_w_mm, screen_h_mm);
    shared.store_rev.store(store_rev, Ordering::Relaxed);
    shared.structure_rev.store(structure_rev, Ordering::Relaxed);
    *shared.today.lock() = today;
    shared.screen_px_w.store(screen_px_w, Ordering::Relaxed);
    shared.apm_window_secs.store(cfg.apm_window_secs, Ordering::Relaxed);
    shared.kps_window_ms.store(cfg.kps_window_ms, Ordering::Relaxed);
    shared.hud_kps_active.store(cfg.hud_kps_show, Ordering::Relaxed);
    shared.set_input_status(input_ok, input_msg);
    shared.set_rpc(rpc.clone());
    if open_target == ipc::OpenTarget::Hud {
        shared.ui_hidden.store(true, Ordering::Relaxed);
    }

    let cfg_shared = Arc::new(parking_lot::Mutex::new(cfg.clone()));
    let flags = Arc::new(controller::UiFlags::default());
    if open_target == ipc::OpenTarget::Settings {
        flags.want_settings.store(true, Ordering::Relaxed);
        flags.show_today.store(true, Ordering::Relaxed);
    }

    let debug_panels = std::env::var("KMCOUNTER_START_PANELS").map(|v| !v.is_empty()).unwrap_or(false);
    let hud_only = open_target == ipc::OpenTarget::Hud && !debug_panels;
    let initial_w = if hud_only {
        crate::gui::window::PARK_SIZE
    } else {
        crate::gui::default_width_for_layout(&cfg.layout.keyboard_layout, &cfg.layout)
    };
    let initial_h = if hud_only {
        crate::gui::window::PARK_SIZE
    } else {
        500.0
    };
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([initial_w, initial_h])
        .with_min_inner_size(if hud_only {
            [crate::gui::window::PARK_SIZE, crate::gui::window::PARK_SIZE]
        } else {
            [crate::gui::MAIN_MIN_W, crate::gui::MAIN_MIN_H]
        });
    if hud_only && !crate::gui::window::is_wayland() {
        viewport = viewport.with_visible(false);
    }
    if (cfg.keep_on_top && !hud_only) || debug_panels {
        viewport = viewport.with_always_on_top();
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };

    let show_request = cfg_path.with_file_name("show.request");
    let first_run = first_run || hello_first_run;

    let result = eframe::run_native(
        APP,
        options,
        Box::new(move |cc| {
            let notify_ctx = cc.egui_ctx.clone();
            let notify_flags = flags.clone();
            let notify_cfg = cfg_shared.clone();
            let kps_vp_id = eframe::egui::ViewportId::from_hash_of("kmc_kps_hud");
            std::thread::Builder::new()
                .name("kmcounter-ui-notify".into())
                .spawn(move || {
                    let mut reader = notify_reader;
                    loop {
                        match ipc::read_msg::<ipc::DaemonPush, _>(&mut reader) {
                            Ok(push) => match push {
                                ipc::DaemonPush::WakeKps => {
                                    notify_ctx.request_repaint_of(kps_vp_id);
                                }
                                ipc::DaemonPush::WakeRoot => {
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::ShowMain => {
                                    notify_flags.show_today.store(true, Ordering::Relaxed);
                                    notify_flags.show_main.store(true, Ordering::Relaxed);
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::ShowSettings => {
                                    notify_flags.want_settings.store(true, Ordering::Relaxed);
                                    notify_flags.show_today.store(true, Ordering::Relaxed);
                                    notify_flags.show_main.store(true, Ordering::Relaxed);
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::ToggleApmHud => {
                                    notify_flags.toggle_apm_hud.store(true, Ordering::Relaxed);
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::ToggleKpsHud => {
                                    notify_flags.toggle_kps_hud.store(true, Ordering::Relaxed);
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::ConfigSync(c) => {
                                    *notify_cfg.lock() = *c.clone();
                                    *notify_flags.cfg_sync.lock() = Some(*c);
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::AutostartState(b) => {
                                    notify_cfg.lock().autostart = b;
                                    notify_ctx.request_repaint();
                                }
                                ipc::DaemonPush::Quit => {
                                    notify_flags.quit_from_daemon.store(true, Ordering::Relaxed);
                                    notify_ctx.request_repaint();
                                    break;
                                }
                            },
                            Err(_) => {
                                // 守护进程已退出或断开：界面子进程随之安全退出，不留孤儿窗口
                                notify_flags.quit_from_daemon.store(true, Ordering::Relaxed);
                                notify_ctx.request_repaint();
                                break;
                            }
                        }
                    }
                })
                .ok();

            Ok(Box::new(gui::App::new_worker(
                &cc.egui_ctx,
                shared,
                cfg_shared,
                cfg_path,
                stats_path,
                show_request,
                first_run,
                flags,
                tray_available,
                open_target,
            )))
        }),
    );
    if let Err(e) = result {
        log::error!("GUI 进程运行失败: {e}");
        std::process::exit(1);
    }
}

/// Windows：双击/开机启动时隐藏并释放控制台黑窗口；
/// 但如果是从终端里启动的（控制台里还有别的进程），就保留控制台以便看到 RUST_LOG 日志。
#[cfg(windows)]
fn detach_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.is_null() {
            return; // 没有控制台（例如已是 GUI 子系统启动）
        }
        // 控制台里只有自己 → 是双击/自启拉起的，藏起来；还有别的进程 → 从终端启动，保留输出
        let mut list = [0u32; 4];
        let n = GetConsoleProcessList(list.as_mut_ptr(), list.len() as u32);
        if n > 1 {
            log::debug!("从终端启动，保留控制台输出");
            return;
        }
        ShowWindow(hwnd, SW_HIDE);
        FreeConsole();
    }
}

/// 屏幕物理尺寸：配置覆盖 > 平台自动检测 > 兜底估计
pub fn resolve_screen_mm(cfg: &Config) -> (u32, u32) {
    let (auto_w, auto_h) = auto_screen_mm();
    let w = if cfg.screen_w_mm > 0 { cfg.screen_w_mm } else { auto_w };
    let h = if cfg.screen_h_mm > 0 { cfg.screen_h_mm } else { auto_h };
    (w, h)
}

/// 信号处理器 / 控制线程中的立即退出：跳过 atexit/析构，避免与 GUI 线程的 GL 清理竞态
#[cfg(target_os = "linux")]
pub(crate) fn force_exit() -> ! {
    // SAFETY: _exit 是异步信号安全的立即终止
    unsafe { libc::_exit(0) }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn force_exit() -> ! {
    std::process::exit(0)
}

#[cfg(windows)]
fn auto_screen_mm() -> (u32, u32) {
    unsafe {
        let hdc = windows_sys::Win32::Graphics::Gdi::GetDC(std::ptr::null_mut());
        if !hdc.is_null() {
            let w = windows_sys::Win32::Graphics::Gdi::GetDeviceCaps(hdc, 4) as u32; // HORZSIZE
            let h = windows_sys::Win32::Graphics::Gdi::GetDeviceCaps(hdc, 6) as u32; // VERTSIZE
            windows_sys::Win32::Graphics::Gdi::ReleaseDC(std::ptr::null_mut(), hdc);
            if w > 0 && h > 0 {
                return (w, h);
            }
        }
    }
    (527, 296)
}

#[cfg(target_os = "linux")]
fn auto_screen_mm() -> (u32, u32) {
    // 从 DRM 的 EDID 读取物理尺寸（字节 21/22，单位厘米），显示服务器无关。
    // 有效性看 EDID 头部 00 FF FF FF FF FF FF 00（早先误判成版本字节，导致一直用兜底值）
    let mut best: (u32, u32) = (0, 0);
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for e in entries.flatten() {
            let data = match std::fs::read(e.path().join("edid")) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if data.len() < 128 || data[..8] != [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00] {
                continue;
            }
            let w = data[21] as u32 * 10;
            let h = data[22] as u32 * 10;
            if w > 0 && h > 0 && w * h > best.0 * best.1 {
                best = (w, h);
            }
        }
    }
    if best.0 > 0 && best.1 > 0 {
        return best;
    }
    // 兜底：24" 16:9
    (527, 296)
}

/// 主显示器像素宽度：配置 > 自动检测 > 1920（GUI 与命令行共用，保证“米”的换算一致）
pub fn resolve_screen_px_w(cfg: &Config) -> u32 {
    if cfg.screen_px_w > 0 {
        return cfg.screen_px_w;
    }
    auto_screen_px_w().unwrap_or(1920)
}

/// 从 DRM 首选分辨率读取物理像素宽（与桌面缩放无关）
#[cfg(target_os = "linux")]
fn auto_screen_px_w() -> Option<u32> {
    let mut best: Option<u32> = None;
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for e in entries.flatten() {
        let dir = e.path();
        // 只看已连接输出的 modes（第一行是首选模式）
        if dir.join("modes").exists() {
            let connected = std::fs::read_to_string(dir.join("status")).map(|s| s.trim() == "connected").unwrap_or(false);
            if !connected {
                continue;
            }
            if let Ok(modes) = std::fs::read_to_string(dir.join("modes")) {
                if let Some(w) = modes.lines().next().and_then(|l| l.split_once('x')).and_then(|(w, _)| w.trim().parse::<u32>().ok()) {
                    best = Some(best.map_or(w, |b: u32| b.max(w)));
                }
            }
        }
    }
    best
}

#[cfg(windows)]
fn auto_screen_px_w() -> Option<u32> {
    unsafe {
        let w = windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSCREEN);
        (w > 0).then_some(w as u32)
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn auto_screen_px_w() -> Option<u32> {
    None
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn auto_screen_mm() -> (u32, u32) {
    (527, 296)
}

/// 单实例守护：Windows 命名互斥体，Linux flock 锁文件
fn acquire_single_instance() -> Result<(), String> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name: Vec<u16> = "KMCounter-rs-SingleInstance\0".encode_utf16().collect();
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            return Err("创建单实例互斥体失败".into());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err("另一个 KMCounter-rs 实例已在运行".into());
        }
        // 句柄故意不关闭（不调用 CloseHandle），随进程退出释放
        let _ = handle;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let dir = config::data_dir(None);
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("kmcounter.lock");
        let file = std::fs::OpenOptions::new().create(true).write(true).open(path).map_err(|e| format!("无法创建锁文件: {e}"))?;
        #[allow(deprecated)] // flock 简单够用
        match nix::fcntl::flock(file.as_raw_fd(), nix::fcntl::FlockArg::LockExclusiveNonblock) {
            Ok(_) => {
                // file 必须保持存活；泄漏之，进程退出自动释放
                std::mem::forget(file);
                Ok(())
            }
            Err(_) => Err("另一个 KMCounter-rs 实例已在运行".into()),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod proc_title_tests {
    use super::*;

    /// 改写后 /proc/self/cmdline 必须是纯 ASCII（系统监视器不再有乱码的机会）。
    /// cargo 测试进程的 argv[0] 通常也含中文路径（“项目”），正好走改写分支；
    /// 若在纯英文路径下跑则函数是 no-op，断言“全 ASCII”同样成立。
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_cmdline_is_ascii_after_shorten() {
        shorten_proc_title_to_ascii();
        let after = std::fs::read("/proc/self/cmdline").unwrap();
        assert!(
            after.iter().all(|b| b.is_ascii()),
            "改写后 cmdline 仍含非 ASCII：{after:?}"
        );
        let first: Vec<u8> = after.iter().take_while(|&&b| b != 0).copied().collect();
        assert!(!first.is_empty(), "cmdline 第一条参数不应为空：{after:?}");
    }
}
