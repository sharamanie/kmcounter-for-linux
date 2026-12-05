//! 无 GPU 环境下的软件光栅化出图（编译需 `--features softshot`）。
//!
//! 用途：在没有可用 GL 的机器/CI 上生成 README 配图，也可作为界面回归的像素级检查手段。
//! 做法：离屏跑 `gui::App::draw`（不依赖 eframe/窗口），把 egui 的三角形网格
//! 按“顶点色 × 字体图集覆盖率”混合到一张 RGBA 画布上——与 egui 官方 shader 的合成一致。
//!
//! 用法：
//! ```bash
//! KMCOUNTER_SHOT_STATS=/tmp/demo/stats.json cargo test --release --features softshot \
//!     -- --ignored --nocapture render_readme_shots
//! ```

#![allow(dead_code)] // 该模块只在 --features softshot 下编译，主要经 #[ignore] 测试驱动

use crate::config::Config;
use crate::gui::App;
use crate::stats::{Shared, Store};
use eframe::egui;
use egui::{Color32, Pos2, Rect, TextureId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

thread_local! {
    /// 每个线程一条单调递增的虚拟时间轴。
    /// egui 在 debug 构建里会断言 “Time shouldn't move backwards”（release 下被编译掉），
    /// 所以每次 `ctx.run` 的时间必须严格递增——CI 跑的是 debug 构建，离屏测试曾经就炸在这里。
    static FRAME_TIME: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// 下一帧的虚拟时间（+0.2s，保证单调）
pub(crate) fn next_time() -> f64 {
    FRAME_TIME.with(|t| {
        let v = t.get() + 0.2;
        t.set(v);
        v
    })
}

/// RGBA 画布（预乘 alpha，与 egui 顶点色一致）
struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize, clear: Color32) -> Canvas {
        let [r, g, b, a] = clear.to_array();
        let mut px = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            px.extend_from_slice(&[r, g, b, a]);
        }
        Canvas { w, h, px }
    }

    /// 预乘 alpha 的 over 混合
    #[inline]
    fn blend(&mut self, x: usize, y: usize, src: [f32; 4]) {
        if x >= self.w || y >= self.h {
            return;
        }
        let sa = src[3];
        if sa <= 0.0 {
            return;
        }
        let i = (y * self.w + x) * 4;
        for c in 0..4 {
            let dst = self.px[i + c] as f32 / 255.0;
            let v = src[c] + dst * (1.0 - sa);
            self.px[i + c] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
    }

    /// P6 PPM（零依赖，外部可用 ImageMagick 转 PNG）
    fn save_ppm(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
        write!(f, "P6\n{} {}\n255\n", self.w, self.h)?;
        let mut buf = Vec::with_capacity(self.w * self.h * 3);
        for px in self.px.chunks_exact(4) {
            // 画布整体不透明，直接把预乘色当直通色写出
            buf.extend_from_slice(&px[..3]);
        }
        f.write_all(&buf)?;
        f.flush()
    }
}

/// 纹理（字体图集）：RGBA 预乘
struct Tex {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Tex {
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        // 空纹理（egui 正常不会产生，但尺寸来自外部数据）直接返回透明：
        // 否则下面的 clamp(0.0, w-1) 在 w/h 为 0 时 min > max 会 panic
        if self.w == 0 || self.h == 0 {
            return [0.0; 4];
        }
        // 双线性采样（图集边缘做钳制）
        let x = u * self.w as f32 - 0.5;
        let y = v * self.h as f32 - 0.5;
        let x0 = x.floor();
        let y0 = y.floor();
        let fx = x - x0;
        let fy = y - y0;
        let mut out = [0.0f32; 4];
        for (dx, dy, wgt) in [(0.0, 0.0, (1.0 - fx) * (1.0 - fy)), (1.0, 0.0, fx * (1.0 - fy)), (0.0, 1.0, (1.0 - fx) * fy), (1.0, 1.0, fx * fy)] {
            if wgt <= 0.0 {
                continue;
            }
            let xi = (x0 + dx).clamp(0.0, self.w as f32 - 1.0) as usize;
            let yi = (y0 + dy).clamp(0.0, self.h as f32 - 1.0) as usize;
            let i = (yi * self.w + xi) * 4;
            for c in 0..4 {
                out[c] += self.px[i + c] as f32 / 255.0 * wgt;
            }
        }
        out
    }
}

fn apply_textures(store: &mut HashMap<TextureId, Tex>, delta: &egui::TexturesDelta) {
    for (id, d) in &delta.set {
        let (w, h, px) = match &d.image {
            egui::ImageData::Color(img) => {
                let mut v = Vec::with_capacity(img.pixels.len() * 4);
                for p in &img.pixels {
                    v.extend_from_slice(&p.to_array());
                }
                (img.size[0], img.size[1], v)
            }
            egui::ImageData::Font(f) => {
                let mut v = Vec::with_capacity(f.pixels.len() * 4);
                for c in &f.pixels {
                    let b = (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    v.extend_from_slice(&[b, b, b, b]); // 白色 × 覆盖率（预乘）
                }
                (f.size[0], f.size[1], v)
            }
        };
        match d.pos {
            None => {
                store.insert(*id, Tex { w, h, px });
            }
            Some([ox, oy]) => {
                if let Some(t) = store.get_mut(id) {
                    for row in 0..h {
                        for col in 0..w {
                            if ox + col >= t.w || oy + row >= t.h {
                                continue;
                            }
                            let si = (row * w + col) * 4;
                            let di = ((oy + row) * t.w + ox + col) * 4;
                            t.px[di..di + 4].copy_from_slice(&px[si..si + 4]);
                        }
                    }
                }
            }
        }
    }
    for id in &delta.free {
        store.remove(id);
    }
}

#[inline]
fn edge(a: Pos2, b: Pos2, x: f32, y: f32) -> f32 {
    (x - a.x) * (b.y - a.y) - (y - a.y) * (b.x - a.x)
}

fn draw_mesh(canvas: &mut Canvas, tex: Option<&Tex>, mesh: &egui::Mesh, clip: Rect, ppp: f32) {
    let to_px = |p: Pos2| (p.x * ppp, p.y * ppp);
    let (cmin, cmax) = (to_px(clip.min), to_px(clip.max));
    let clip_px = Rect::from_min_max(Pos2::new(cmin.0, cmin.1), Pos2::new(cmax.0, cmax.1));
    for tri in mesh.indices.chunks_exact(3) {
        let vs = [
            mesh.vertices[tri[0] as usize],
            mesh.vertices[tri[1] as usize],
            mesh.vertices[tri[2] as usize],
        ];
        let p: [(f32, f32); 3] = [to_px(vs[0].pos), to_px(vs[1].pos), to_px(vs[2].pos)];
        // 与 edge() 同一套符号约定，保证三角形内部的三个权重同号
        let area = edge(Pos2::new(p[0].0, p[0].1), Pos2::new(p[1].0, p[1].1), p[2].0, p[2].1);
        if area.abs() < 1e-6 {
            continue;
        }
        let minx = p[0].0.min(p[1].0).min(p[2].0).max(clip_px.left()).max(0.0);
        let maxx = p[0].0.max(p[1].0).max(p[2].0).min(clip_px.right()).min(canvas.w as f32);
        let miny = p[0].1.min(p[1].1).min(p[2].1).max(clip_px.top()).max(0.0);
        let maxy = p[0].1.max(p[1].1).max(p[2].1).min(clip_px.bottom()).min(canvas.h as f32);
        if maxx <= minx || maxy <= miny {
            continue;
        }
        let cols = [
            vs[0].color.to_array(),
            vs[1].color.to_array(),
            vs[2].color.to_array(),
        ];
        for yi in miny.floor() as usize..(maxy.ceil() as usize).min(canvas.h) {
            for xi in minx.floor() as usize..(maxx.ceil() as usize).min(canvas.w) {
                let cx = xi as f32 + 0.5;
                let cy = yi as f32 + 0.5;
                let w0 = edge(Pos2::new(p[1].0, p[1].1), Pos2::new(p[2].0, p[2].1), cx, cy) / area;
                let w1 = edge(Pos2::new(p[2].0, p[2].1), Pos2::new(p[0].0, p[0].1), cx, cy) / area;
                let w2 = edge(Pos2::new(p[0].0, p[0].1), Pos2::new(p[1].0, p[1].1), cx, cy) / area;
                // 允许极小负值，避免相邻三角形之间的缝
                if w0 < -1e-3 || w1 < -1e-3 || w2 < -1e-3 {
                    continue;
                }
                let (w0, w1, w2) = (w0.max(0.0), w1.max(0.0), w2.max(0.0));
                let mut col = [0.0f32; 4];
                for c in 0..4 {
                    col[c] = (w0 * cols[0][c] as f32 + w1 * cols[1][c] as f32 + w2 * cols[2][c] as f32) / 255.0;
                }
                let uv = (
                    w0 * vs[0].uv.x + w1 * vs[1].uv.x + w2 * vs[2].uv.x,
                    w0 * vs[0].uv.y + w1 * vs[1].uv.y + w2 * vs[2].uv.y,
                );
                if let Some(t) = tex {
                    let s = t.sample(uv.0, uv.1);
                    for c in 0..4 {
                        col[c] *= s[c];
                    }
                }
                canvas.blend(xi, yi, col);
            }
        }
    }
}

/// 离屏渲染 App：先跑 `settle` 帧让布局稳定，再参考布局锚点确定画布高度，
/// 最后把目标帧光栅化到 PPM。
/// `setup` 在建好 App 后立即调用：截图的各种状态（展开面板/指定页/选中小时…）
/// 走 debug 入口配置，不再依赖进程级环境变量（并行测试会互相串）。
pub struct Shot {
    pub ppm: PathBuf,
    pub w: usize,
    pub h: usize,
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    store: Store,
    cfg: Config,
    cfg_dir: &Path,
    out_prefix: &str,
    width: f32,
    ppp: f32,
    setup: impl FnOnce(&mut App),
) -> std::io::Result<Vec<Shot>> {
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(ppp);
    let shared = Shared::new(store, cfg.screen_w_mm.max(527), cfg.screen_h_mm.max(296));
    // 离屏渲染不启动输入捕获，别把“权限未就绪”的告警画进配图
    shared.set_input_status(true, String::new());
    shared.screen_px_w.store(crate::resolve_screen_px_w(&cfg), Ordering::Relaxed);
    let cfg_shared = Arc::new(parking_lot::Mutex::new(cfg.clone()));
    let mut app = App::new(
        &ctx,
        shared,
        cfg_shared,
        cfg_dir.join("config.toml"),
        cfg_dir.join("stats.json"),
        cfg_dir.join("show.request"),
        false,
        None,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    setup(&mut app);

    let mut textures: HashMap<TextureId, Tex> = HashMap::new();
    let mut last: Option<Vec<egui::ClippedPrimitive>> = None;
    let mut canvas_h = 0.0f32;

    for frame in 0..8 {
        // 前几帧给足高度，之后按布局锚点（内容高度 + 展开面板高度）定画布
        let h = if frame < 3 { 1400.0 } else { canvas_h };
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, h)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        apply_textures(&mut textures, &out.textures_delta);
        let (base_h, panel_extra, content_bottom, bottom_top) = app.debug_layout();
        if panel_extra > 0.0 || base_h > 0.0 {
            canvas_h = (base_h + panel_extra).ceil();
        }
        if frame == 5 {
            eprintln!(
                "[geo] ==== 最终帧 canvas_h={canvas_h:.1} base_h={base_h:.1} panel_extra={panel_extra:.1} content_bottom={content_bottom:.1} bottom_top={bottom_top:.1} ===="
            );
        }
        last = Some(ctx.tessellate(out.shapes, ppp));
        // 面板高度需要两帧才稳定（首帧用估算值），第三帧起画布高度可靠
        if frame >= 5 {
            break;
        }
    }

    let prims = last.unwrap_or_default();
    {
        let mut tris = 0usize;
        let mut bb = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &prims {
            if let egui::epaint::Primitive::Mesh(m) = &p.primitive {
                tris += m.indices.len() / 3;
                for v in &m.vertices {
                    bb.0 = bb.0.min(v.pos.x);
                    bb.1 = bb.1.min(v.pos.y);
                    bb.2 = bb.2.max(v.pos.x);
                    bb.3 = bb.3.max(v.pos.y);
                }
            }
        }
        eprintln!(
            "[softshot] 图元 {} 个 / 三角形 {} 个，内容包围盒 ({:.1},{:.1})-({:.1},{:.1})，画布 {}x{} @{}x",
            prims.len(),
            tris,
            bb.0,
            bb.1,
            bb.2,
            bb.3,
            width,
            canvas_h,
            ppp
        );
    }
    let mut canvas = Canvas::new((width * ppp).round() as usize, (canvas_h * ppp).round() as usize, crate::gui::BG);
    for prim in &prims {
        if let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive {
            let tex = mesh.texture_id;
            draw_mesh(&mut canvas, textures.get(&tex), mesh, prim.clip_rect, ppp);
        }
    }
    let ppm = PathBuf::from(format!("{out_prefix}.ppm"));
    canvas.save_ppm(&ppm)?;
    Ok(vec![Shot { ppm, w: canvas.w, h: canvas.h }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::MouseEv;

    /// 收集一帧里所有文字（galley），用来断言界面文案
    fn frame_texts(ctx: &egui::Context, app: &mut App, width: f32, height: f32) -> Vec<String> {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut texts = Vec::new();
        let mut push_shape = |sh: &egui::Shape| {
            match sh {
                egui::Shape::Text(t) => texts.push(t.galley.text().to_string()),
                egui::Shape::Vec(v) => {
                    for s in v {
                        if let egui::Shape::Text(t) = s {
                            texts.push(t.galley.text().to_string());
                        }
                    }
                }
                _ => {}
            }
        };
        for cs in &out.shapes {
            push_shape(&cs.shape);
        }
        texts
    }

    /// 离屏跑若干帧；`events` 是最后一帧要注入的输入事件
    fn drive(app: &mut App, ctx: &egui::Context, width: f32, height: f32, frames: usize, events: Vec<egui::Event>) {
        for i in 0..frames {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
            raw.time = Some(next_time());
            if i + 1 == frames {
                raw.events = events.clone();
            }
            let _out = ctx.run(raw, |ctx| app.draw(ctx));
        }
    }

    fn click_at(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// 右键（次级键）按下/抬起：悬浮窗用右键打开自己的设置窗口
    fn right_click_at(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn headless_app(store: Store) -> (App, egui::Context) {
        headless_app_with_cfg(store, Config::default())
    }

    /// 独立临时目录的离屏 App：观察配置文件写入行为的测试用它，
    /// 避免与同进程其他测试共用 kmc_ui_test_<pid> 目录而互相污染。
    fn headless_app_isolated(tag: &str, store: Store) -> (App, egui::Context) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kmc_iso_{tag}_{}_{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::default();
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.0);
        let (mm_w, mm_h) = crate::resolve_screen_mm(&cfg);
        let shared = Shared::new(store, mm_w, mm_h);
        shared.set_input_status(true, String::new());
        shared.screen_px_w.store(crate::resolve_screen_px_w(&cfg), Ordering::Relaxed);
        let cfg_shared = Arc::new(parking_lot::Mutex::new(cfg));
        let app = App::new(
            &ctx,
            shared,
            cfg_shared,
            dir.join("config.toml"),
            dir.join("stats.json"),
            dir.join("show.request"),
            false,
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        (app, ctx)
    }

    /// 指定配置构造离屏 App。刻意不读环境变量：进程级环境变量在并行测试里会互相串
    /// （调用方需要演示配置时自己加载好传进来）。
    fn headless_app_with_cfg(store: Store, cfg: Config) -> (App, egui::Context) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.0);
        // 与真实程序一致：配置里的屏幕参数
        let (mm_w, mm_h) = crate::resolve_screen_mm(&cfg);
        let shared = Shared::new(store, mm_w, mm_h);
        shared.set_input_status(true, String::new());
        shared.screen_px_w.store(crate::resolve_screen_px_w(&cfg), Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kmc_ui_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_shared = Arc::new(parking_lot::Mutex::new(cfg));
        let app = App::new(
            &ctx,
            shared,
            cfg_shared,
            dir.join("config.toml"),
            dir.join("stats.json"),
            dir.join("show.request"),
            false,
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        (app, ctx)
    }

    /// 阈值作废：界面要能看出来（提示行出现「已作废」，且该小时不再画热力）
    #[test]
    fn voided_hour_is_visible_in_ui() {
        // 9 时正常、10 时鼠标距离越限（阈值 1 km）
        let mut store = Store::default();
        let date = crate::stats::today_string();
        store.limits = crate::stats::HourLimits { move_px: 1000.0, clicks: 0, keystrokes: 0 };
        for _ in 0..60 {
            store.bump_key(&date, 9, 30);
        }
        store.bump_mouse(&date, 9, &MouseEv::MovePx(500.0));
        for _ in 0..60 {
            store.bump_key(&date, 10, 30);
        }
        for _ in 0..5 {
            store.bump_mouse(&date, 10, &MouseEv::MovePx(500.0)); // 2500 > 1000
        }
        assert!(store.hour(&date, 10).unwrap().invalid, "10 时应当已作废");
        assert!(!store.hour(&date, 9).unwrap().invalid);

        let (mut app, ctx) = headless_app(store);
        // 作废是「某天的某小时」的属性：要在当天视图里看（总计视图里该小时是跨天的有效累计，没有作废一说）
        app.debug_set_view_idx(1);
        app.debug_set_hour(Some(10));
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        // 文案随语言变（CI 上 LANG=C 会回退英文），所以按文案表匹配而不是硬编码中文
        let invalid_mark = app.debug_strings().hour_invalid;
        assert!(
            texts.iter().any(|t| t.contains(invalid_mark.trim_end_matches('）').trim_end_matches(')'))),
            "提示行应说明该小时已作废：{texts:?}"
        );
        // 切到 9 时（未作废）就不该再有作废提示
        let (mut app9, ctx9) = headless_app({
            let mut s = Store::default();
            let d = crate::stats::today_string();
            for _ in 0..60 {
                s.bump_key(&d, 9, 30);
            }
            s.bump_mouse(&d, 9, &MouseEv::MovePx(500.0));
            s
        });
        app9.debug_set_view_idx(1);
        app9.debug_set_hour(Some(9));
        drive(&mut app9, &ctx9, 1260.0, 900.0, 3, vec![]);
        let texts9 = frame_texts(&ctx9, &mut app9, 1260.0, 900.0);
        assert!(!texts9.iter().any(|t| t.contains(invalid_mark)), "9 时未作废，不应有提示");
    }

    /// 托盘呼出 → 视图切回今日；日历里点某天 → 直接切过去（没数据的天不生效）
    #[test]
    fn show_today_and_goto_day() {
        // 造三天数据：今天、前天、以及一个月前
        let mut store = Store::default();
        let today = chrono::Local::now().date_naive();
        let days = [
            today,
            today - chrono::Duration::days(2),
            today - chrono::Duration::days(40),
        ];
        for d in days {
            let key = d.format("%Y%m%d").to_string();
            for _ in 0..120 {
                store.bump_key(&key, 10, 30);
            }
        }
        let (mut app, ctx) = headless_app(store);
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert_eq!(app.debug_view_label(), app.debug_strings().total_label, "初始视图是总计");

        // 托盘呼出标志 → 下一帧切到今日
        app.debug_flags().show_today.store(true, Ordering::Relaxed);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        assert_eq!(app.debug_view_label(), today.format("%Y%m%d").to_string());

        // 日历点某天（有数据 → 生效；没数据 → 不动）
        let older = (today - chrono::Duration::days(40)).format("%Y%m%d").to_string();
        assert!(app.debug_goto_day(&older));
        assert_eq!(app.debug_view_label(), older);
        assert!(!app.debug_goto_day("19990101"), "没数据的日子不该跳过去");
        assert_eq!(app.debug_view_label(), older);
    }

    /// 日历弹窗：打开后能看到月份、星期表头与「今天/总计」入口，且默认收起
    #[test]
    fn calendar_popup_renders() {
        let mut store = Store::default();
        let today = chrono::Local::now().date_naive();
        for d in [today, today - chrono::Duration::days(1)] {
            let key = d.format("%Y%m%d").to_string();
            for _ in 0..150 {
                store.bump_key(&key, 12, 30);
            }
        }
        let (mut app, ctx) = headless_app(store);
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert!(!app.debug_calendar_open(), "默认不开日历");

        // 打开日历（等同点日期标题）
        let (mut app2, ctx2) = headless_app({
            let mut s = Store::default();
            let key = today.format("%Y%m%d").to_string();
            for _ in 0..150 {
                s.bump_key(&key, 12, 30);
            }
            s
        });
        app2.debug_open_calendar();
        drive(&mut app2, &ctx2, 1260.0, 900.0, 3, vec![]);
        assert!(app2.debug_calendar_open());
        let texts = frame_texts(&ctx2, &mut app2, 1260.0, 900.0);
        let month = today.format("%Y / %m").to_string();
        assert!(texts.iter().any(|t| t == &month), "应显示月份 {month}：{texts:?}");
        for wd in app.debug_strings().weekdays.split(' ') {
            assert!(texts.iter().any(|t| t == wd), "缺少星期表头 {wd}");
        }
        for want in [app.debug_strings().cal_today, app.debug_strings().total_label] {
            assert!(texts.iter().any(|t| t == want), "缺少「{want}」入口");
        }
        // 日期格子：本月 1 号与今天的日号都应出现
        assert!(texts.iter().any(|t| t.trim() == "1"), "缺少年历格子");
        assert!(texts.iter().any(|t| t.trim() == today.format("%d").to_string().trim_start_matches('0') || t.trim() == today.format("%d").to_string()));
    }

    /// 趋势页的日期导航要和热力图页一样：滚轮/上下键翻日期、点标题开日历
    #[test]
    fn trend_page_nav_row_works_like_heatmap() {
        let mut store = Store::default();
        let today = chrono::Local::now().date_naive();
        for d in [today, today - chrono::Duration::days(1), today - chrono::Duration::days(2)] {
            let key = d.format("%Y%m%d").to_string();
            for _ in 0..150 {
                store.bump_key(&key, 12, 30);
            }
            store.bump_mouse(&key, 12, &MouseEv::MovePx(5000.0));
        }
        let (mut app, ctx) = headless_app(store);
        app.debug_set_trend_page();
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);
        let total = app.debug_view_label();
        assert_ne!(total, today.format("%Y%m%d").to_string(), "初始应停在「{}」视图", total);

        // ① 滚轮翻页（指针在图表区域，不在底部面板）
        let in_chart = Pos2::new(600.0, 260.0);
        let wheel = |dy: f32| {
            vec![
                egui::Event::PointerMoved(in_chart),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, dy),
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };
        drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel(-40.0));
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        let today_key = today.format("%Y%m%d").to_string();
        assert_eq!(app.debug_view_label(), today_key, "趋势页向下滚应翻到最近一天");
        // 曲线跟着切：日粒度横轴末端就是这一天
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let last_label = today.format("%m-%d").to_string();
        assert!(texts.iter().any(|t| t == &last_label), "趋势横轴应出现 {last_label}：{texts:?}");
        drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel(40.0));
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        assert_eq!(app.debug_view_label(), total, "趋势页向上滚应回到「{total}」");

        // ② 上下键翻页
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        assert_eq!(app.debug_view_label(), today_key, "趋势页按 ↓ 应翻到最近一天");

        // ③ 点日期标题 → 日历真的画出来（与热力图页同一条路径）
        let title = app.debug_nav_title_rect();
        assert!(title.width() > 100.0, "导航行日期标题应有固定宽度: {title:?}");
        let p = title.center();
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p), click_at(p, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p, false)]);
        assert!(app.debug_calendar_open(), "点趋势页的日期标题应打开日历");
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let month = today.format("%Y / %m").to_string();
        assert!(texts.iter().any(|t| t == &month), "趋势页日历应显示月份 {month}");
        for want in [app.debug_strings().cal_today, app.debug_strings().total_label] {
            assert!(texts.iter().any(|t| t == want), "趋势页日历缺少「{want}」入口");
        }
        // 再点一次标题 → 收起
        let p2 = app.debug_nav_title_rect().center();
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p2), click_at(p2, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p2, false)]);
        assert!(!app.debug_calendar_open(), "再点一次标题应收起日历");
    }

    /// 造一段「连续 N 天都有数据」的历史，方便验证按周/月/年翻页
    fn store_with_days(n: i64) -> Store {
        let mut store = Store::default();
        let today = chrono::Local::now().date_naive();
        for k in 0..n {
            let key = (today - chrono::Duration::days(k)).format("%Y%m%d").to_string();
            for _ in 0..120 {
                store.bump_key(&key, 12, 5);
            }
            store.bump_mouse(&key, 12, &MouseEv::MovePx(5_000.0));
        }
        store
    }

    /// 趋势页滚轮翻页要跟着粒度走：周/月/年粒度滚一格就是一周/一月/一年
    #[test]
    fn trend_wheel_steps_by_granularity() {
        let today = chrono::Local::now().date_naive();
        let key = |d: chrono::NaiveDate| d.format("%Y%m%d").to_string();
        for (gran, step_days, use_months) in [
            (crate::trend::Granularity::Daily, 1i64, false),
            (crate::trend::Granularity::Weekly, 7, false),
            (crate::trend::Granularity::Monthly, 0, true),
            (crate::trend::Granularity::Yearly, 0, true),
        ] {
            let (mut app, ctx) = headless_app(store_with_days(500));
            app.debug_set_trend_page();
            app.debug_goto_day(&key(today));
            app.debug_set_granularity(gran);
            drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);
            assert_eq!(app.debug_view_label(), key(today), "起点应是今天");

            // 向下滚一格（往更早翻）
            let in_chart = Pos2::new(600.0, 260.0);
            let wheel = vec![
                egui::Event::PointerMoved(in_chart),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -40.0),
                    modifiers: egui::Modifiers::default(),
                },
            ];
            drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel);
            drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
            let expect = if use_months {
                let n = if gran == crate::trend::Granularity::Monthly { 1 } else { 12 };
                today.checked_sub_months(chrono::Months::new(n)).unwrap()
            } else {
                today - chrono::Duration::days(step_days)
            };
            assert_eq!(
                app.debug_view_label(),
                key(expect),
                "{gran:?} 粒度下滚一格应到 {expect}（按 {:?} 为单位）",
                gran
            );
        }
    }

    /// 左键点趋势图上的点 → 直接跳到那一天（周/月/年粒度跳到该桶里有数据的那天）
    #[test]
    fn clicking_chart_jumps_to_that_day() {
        let today = chrono::Local::now().date_naive();
        let key = |d: chrono::NaiveDate| d.format("%Y%m%d").to_string();
        let (mut app, ctx) = headless_app(store_with_days(60));
        app.debug_set_trend_page();
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);

        // 日粒度：60 天数据 → 60 个桶，点第 10 个桶应跳到 today-49
        let rect = app.debug_chart_rect();
        assert!(rect.width() > 800.0, "趋势图区域异常: {rect:?}");
        let n = 60usize;
        let idx = 10usize;
        let x = crate::chart::bucket_center_x(rect, n, idx);
        let p = Pos2::new(x, rect.center().y);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p), click_at(p, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p, false)]);
        let want = today - chrono::Duration::days((n - 1 - idx) as i64);
        assert_eq!(app.debug_view_label(), key(want), "点第 {idx} 个桶应跳到 {want}");

        // 周粒度：点某个周桶应跳到「那一周里有数据的那天」
        app.debug_goto_day(&key(today)); // 回到今天（上一步把视图跳到了 49 天前）
        app.debug_set_granularity(crate::trend::Granularity::Weekly);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let rect = app.debug_chart_rect();
        let first = today - chrono::Duration::days(59);
        let bs = |d| crate::trend::Granularity::Weekly.bucket_start(d);
        let n_weeks = ((bs(today) - bs(first)).num_days() / 7 + 1) as usize;
        let widx = n_weeks - 2; // 倒数第二个周桶
        let x = crate::chart::bucket_center_x(rect, n_weeks, widx);
        let p = Pos2::new(x, rect.center().y);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p), click_at(p, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p, false)]);
        let got = chrono::NaiveDate::parse_from_str(&app.debug_view_label(), "%Y%m%d").expect("周粒度点击后应跳到某一天");
        let bucket_start = bs(today) - chrono::Duration::days(7 * (n_weeks - 1 - widx) as i64);
        assert!(
            got >= bucket_start && got <= bucket_start + chrono::Duration::days(6),
            "点第 {widx}/{n_weeks} 个周桶应落在 {bucket_start} 那一周内，实际 {got}"
        );
    }

    /// 调试用：按 y 顺序打印一帧里的所有文案（排查设置面板排版）
    /// 设置窗**自己**的背景不透明度不能跟着 HUD 的不透明度走 —— 主人报过：
    /// 拖"不透明度"时设置窗自己变透明了，既看不清也以为改错了对象。
    #[test]
    fn settings_window_stays_opaque_when_hud_opacity_is_low() {
        let mut cfg = Config::default();
        cfg.kps_hud_opacity = 20; // 悬浮窗本体很透明
        cfg.hud_kps_show = false; // 关掉悬浮窗本体，画面里只剩设置窗
        cfg.hud_apm_show = false;
        let (mut app, ctx) = headless_app_with_cfg(Store::default(), cfg);
        app.debug_open_hud_settings("kps");

        let frame = |app: &mut App, ctx: &egui::Context| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1260.0, 900.0)));
            raw.time = Some(next_time());
            ctx.run(raw, |ctx| app.draw(ctx)).shapes
        };
        let _ = frame(&mut app, &ctx); // 第一帧建视口
        let shapes = frame(&mut app, &ctx);

        // 设置窗背景 = (16,18,24) 的圆角矩形。kps_hud_opacity=20 时它的 alpha 仍必须是 255
        let mut alphas: Vec<u8> = Vec::new();
        fn visit(sh: &egui::Shape, out: &mut Vec<u8>) {
            match sh {
                egui::Shape::Rect(r) if r.fill.r() == 16 && r.fill.g() == 18 && r.fill.b() == 24 => {
                    out.push(r.fill.a())
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                _ => {}
            }
        }
        for cs in &shapes {
            visit(&cs.shape, &mut alphas);
        }
        assert!(!alphas.is_empty(), "没找到设置窗背景矩形");
        assert!(
            alphas.iter().all(|a| *a == 255),
            "设置窗背景不该跟着 kps_hud_opacity 变透明：{alphas:?}"
        );
    }

    /// 清屏色必须是**全透明**（eframe 的 clear_color）。
    ///
    /// 来历：不透明度调到 0 时悬浮窗底板还在 —— 真凶不是 CentralPanel，
    /// 而是 eframe 给**每个**视口铺的清屏色（默认 rgba(12,12,12,180)）；
    /// egui 对全透明填充不产生图元，于是露出那层灰。
    /// **软件渲染不走 eframe 的清屏路径，所以当时怎么截图都看不出问题，只有真机暴露。**
    #[test]
    fn clear_color_is_fully_transparent() {
        let (app, _ctx) = headless_app(Store::default());
        let c = eframe::App::clear_color(&app, &egui::Visuals::dark());
        assert_eq!(
            c,
            [0.0, 0.0, 0.0, 0.0],
            "清屏色必须全透明，否则 HUD 不透明度调到 0 仍有底色"
        );
    }

    /// **位置记忆回归**：从托盘关掉 HUD 时，必须先把**当前位置**写进配置。
    ///
    /// 曾经的 bug：位置是「安静 1.2 秒后才写盘」的防抖式，而关窗后渲染回调不再跑，
    /// 防抖永远不会到期 —— 于是「拖完立即关掉」的新位置丢了，重开又回到旧位置。
    #[test]
    fn closing_hud_persists_current_position() {
        let (mut app, _ctx) = headless_app(Store::default());
        app.hud_kps_show = true;
        // 假装窗口现在在 (250, 340)（与配置里的旧值不同）
        app.debug_set_hud_seen(false, (250.0, 340.0));
        assert_ne!(
            app.debug_hud_pos(false),
            Some((250.0, 340.0)),
            "前提：配置里应该还不是这个位置"
        );
        // 关掉（等于托盘取消勾选）
        app.toggle_kps_hud();
        assert!(!app.hud_kps_show, "应已关闭");
        assert_eq!(
            app.debug_hud_pos(false),
            Some((250.0, 340.0)),
            "关闭时必须把当前位置落盘，否则重开会回到旧位置"
        );
    }

    /// APM 侧同样必须在关闭时落盘当前位置。
    #[test]
    fn closing_apm_hud_persists_current_position() {
        let (mut app, _ctx) = headless_app(Store::default());
        app.hud_apm_show = true;
        app.debug_set_hud_seen(true, (88.0, 999.0));
        app.toggle_apm_hud();
        assert!(!app.hud_apm_show);
        assert_eq!(app.debug_hud_pos(true), Some((88.0, 999.0)));
    }

    /// 拖动 HUD 数值设置只标脏，不能在每一帧都创建/重写配置文件。
    #[test]
    fn hud_slider_changes_are_debounced_before_persisting() {
        let (mut app, _ctx) = headless_app_isolated("debounce", Store::default());
        assert!(!app.debug_apply_hud_cfg_and_check_saved(77), "dirty 帧不应立即写盘");
        assert_eq!(app.debug_shared_apm_window_secs(), 77, "运行值应立即同步到共享配置");
        let (consumed, text) = app.debug_tick_hud_persist(false);
        assert!(!consumed, "500ms 未到仍应保持待保存状态");
        assert!(text.is_none(), "防抖期间仍不应写盘");

        // 测试不能真的拖 500ms：把截止时间拨到过去，模拟拖动停止后的帧。
        let (consumed, text) = app.debug_tick_hud_persist(true);
        assert!(consumed, "到期后应消费待保存状态");
        let saved = text.expect("到期后应补一次落盘");
        assert!(saved.contains("apm_window_secs = 77"), "落盘值应是最新设置");
        // 到点后再查一次不应重复写（防抖状态已消费）
        let (consumed_again, _) = app.debug_tick_hud_persist(false);
        assert!(consumed_again, "没有新的待保存状态");
    }

    /// 退出/关窗强制保存时，不能用过期的 App 配置覆盖刚写入的 HUD 位置。
    #[test]
    fn hud_forced_flush_preserves_new_position() {
        let (mut app, _ctx) = headless_app_isolated("flush", Store::default());
        app.hud_kps_show = true;
        app.debug_set_hud_seen(false, (250.0, 340.0));
        app.toggle_kps_hud(); // 独立位置路径已把新位置写进 cfg_shared
        assert_eq!(app.debug_hud_pos(false), Some((250.0, 340.0)), "前提：位置已落盘");
        // 制造一笔待保存的数值改动：此时 self.cfg 比 cfg_shared 旧（位置在后者里更新过）。
        app.debug_apply_hud_cfg_and_check_saved(66);
        assert_eq!(app.debug_shared_apm_window_secs(), 66, "内存里应已生效");
        // 强制 flush 会先用 cfg_shared 刷新 self.cfg，绝不能用旧位置盖掉新位置。
        app.debug_save_all();
        assert_eq!(app.debug_hud_pos(false), Some((250.0, 340.0)), "flush 不得覆盖新位置");
        assert_eq!(app.debug_shared_apm_window_secs(), 66);
    }

    /// 量一下 104 真实布局下的 KPS 悬浮窗尺寸（每行 21 个键 + 宽键）。
    #[test]
    fn measure_kps_size_for_104_layout() {
        use crate::gui::kps_hud_metrics;
        let mut cfg = Config::default();
        cfg.kps_keys = Config::kps_keys_text_for_layout("104");
        cfg.kps_key_count = 104;
        cfg.kps_scale = 90;
        cfg.kps_show_rain = true;
        cfg.kps_show_graph = true;
        let layout = cfg.kps_key_layout();
        let m = kps_hud_metrics(&cfg, &layout);
        println!("行数={} 列数={} 宽={} 高={}", m.rows, m.cols, m.w, m.h);
        assert!(m.rows == 6, "应是 6 行，实际 {}", m.rows);
    }

    /// 分组 KPS 行应在**数据胶囊内**，且不压到下面的 KPS 图。
    ///
    /// 用户反馈：分组文本卡在 KPS 图里。根因是高度被算了两次
    /// （胶囊一次 + graph_top 又加一次），整体下移后正好压在图顶。
    #[test]
    fn group_row_sits_inside_meter_not_on_graph() {
        use crate::gui::kps_hud_metrics;
        let mut cfg = Config::default();
        cfg.kps_show_groups = true;
        cfg.kps_groups = "左手=A,S,D,F\n右手=J,K,L".into();
        cfg.kps_show_stats = true;
        cfg.kps_show_graph = true;
        let layout = cfg.kps_key_layout();
        let m = kps_hud_metrics(&cfg, &layout);

        // 一、分组行有高度，且宽度同数据行
        assert!(m.group_h > 0.0, "开了分组就该有高度");
        assert!(m.group_w > 0.0, "分组行应有可用宽度");

        // 二、胶囊高度已含分组行（group_h 不在别处重复加）
        assert!(
            m.top_h > m.group_h,
            "胶囊高度 {} 应包含分组行 {} 的高度",
            m.top_h,
            m.group_h
        );

        // 三、关掉分组时高度不同（说明确实参与了布局）
        let mut cfg2 = cfg.clone();
        cfg2.kps_show_groups = false;
        let m2 = kps_hud_metrics(&cfg2, &layout);
        assert!(
            m.top_h > m2.top_h,
            "开分组时的胶囊（{}）应高于不开时（{}）",
            m.top_h,
            m2.top_h
        );
    }

    /// 不透明度可以调到 **0**：底板与外框彻底消失，但键格等内容的文字仍然画出来。
    ///
    /// 主人明确要求过「不透明度必须能到 0」（此前一度把下限卡在 20，被否）。
    /// 这里用图元层面量化：0% 时**不能**再出现 (16,18,24) 的底板矩形，
    /// 而键格/文字的图元必须还在 —— 否则就是"整个 HUD 消失了"，不是"只剩内容"。
    #[test]
    fn hud_opacity_zero_hides_panel_but_keeps_content() {
        fn shapes_of(cfg: Config) -> Vec<egui::epaint::ClippedShape> {
            let (mut app, ctx) = headless_app_with_cfg(store_with_days(2), cfg);
            app.hud_kps_show = true;
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 600.0)));
            raw.time = Some(next_time());
            let _ = ctx.run(raw, |ctx| app.draw(ctx));
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 600.0)));
            raw.time = Some(next_time());
            ctx.run(raw, |ctx| app.draw(ctx)).shapes
        }

        fn count_panel_and_mesh(shapes: &[egui::epaint::ClippedShape]) -> (usize, usize, usize) {
            let mut panel = 0usize;
            let mut mesh = 0usize;
            let mut text = 0usize;
            fn visit(sh: &egui::Shape, panel: &mut usize, mesh: &mut usize, text: &mut usize) {
                match sh {
                    // 悬浮窗底板 = (16,18,24) 的圆角矩形
                    egui::Shape::Rect(r) if r.fill.r() == 16 && r.fill.g() == 18 && r.fill.b() == 24 => {
                        *panel += 1;
                    }
                    egui::Shape::Mesh(_) => *mesh += 1,
                    egui::Shape::Text(_) => *text += 1,
                    egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, panel, mesh, text)),
                    _ => {}
                }
            }
            for cs in shapes {
                visit(&cs.shape, &mut panel, &mut mesh, &mut text);
            }
            (panel, mesh, text)
        }

        let mut opaque = Config::default();
        opaque.kps_show_rain = true;
        opaque.kps_hud_opacity = 100;
        let (p100, _, t100) = count_panel_and_mesh(&shapes_of(opaque));

        let mut clear = Config::default();
        clear.kps_show_rain = true;
        clear.kps_hud_opacity = 0;
        let (p0, _, t0) = count_panel_and_mesh(&shapes_of(clear));

        assert!(p100 > 0, "100% 时应有悬浮窗底板矩形");
        assert!(t100 > 0, "100% 时应有文字");
        assert_eq!(p0, 0, "不透明度 0 时底板必须完全消失，实际还有 {p0} 个");
        assert!(t0 > 0, "不透明度 0 时文字内容仍应保留，实际 {t0}");
    }

    /// 进帮助页要收起底部「展开更多」（否则窗口停在展开后的高度）—— 用户第三十七轮
    #[test]
    fn entering_help_collapses_panel() {
        let (mut app, ctx) = headless_app(Store::default());
        app.debug_open_panel();
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert!(app.debug_more_open(), "前提：面板已展开");

        // 点一下 "?"（与真实点击同一份 `toggle_help`）
        app.debug_toggle_help();
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert!(app.debug_help_open(), "应该进了帮助页");
        assert!(!app.debug_more_open(), "进帮助页要收起「展开更多」");

        // 退出帮助页：保持收起状态（不自动弹回去）
        app.debug_toggle_help();
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert!(!app.debug_help_open() && !app.debug_more_open());
    }

    /// 帮助页是**独立页面**：滚轮只滚它自己，不该把日期翻走；
    /// 退出帮助页后滚轮恢复翻日期。（用户第三十四轮报的 bug）
    #[test]
    fn help_page_owns_wheel_and_hides_chrome() {
        // 要有两天以上的数据，翻页才有东西可翻（空 store 时 nav_history 直接 return）
        let mut store = Store::default();
        for (d, k) in [("20261012", 100u64), ("20261013", 200u64)] {
            let mut day = crate::stats::DayEntry::default();
            day.bucket.keystrokes = k;
            store.days.insert(d.to_string(), day);
        }
        let (mut app, ctx) = headless_app(store);
        // 向下滚 = 往更早的日期翻（"总计"视角向上滚本来就是空操作，测不出东西）
        let wheel = vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -80.0),
            modifiers: Default::default(),
        }];

        // 先进帮助页，再滚 —— 日期必须纹丝不动
        app.debug_open_help();
        drive(&mut app, &ctx, 1260.0, 500.0, 3, vec![]);
        let before = app.debug_nav_label();
        drive(&mut app, &ctx, 1260.0, 500.0, 2, wheel.clone());
        drive(&mut app, &ctx, 1260.0, 500.0, 2, wheel.clone());
        assert_eq!(app.debug_nav_label(), before, "帮助页里滚轮不该翻日期");

        // 退出帮助页后，同样的滚轮要能翻
        app.debug_close_help();
        drive(&mut app, &ctx, 1260.0, 500.0, 2, vec![]);
        drive(&mut app, &ctx, 1260.0, 500.0, 2, wheel.clone());
        drive(&mut app, &ctx, 1260.0, 500.0, 2, wheel);
        assert_ne!(app.debug_nav_label(), before, "普通页面里滚轮应该照旧翻日期");
    }

    #[test]
    #[ignore]
    fn dump_frame_texts() {
        // 有 KMCOUNTER_SHOT_STATS 时用真实/演示数据，便于核对界面数字
        let stats = std::env::var("KMCOUNTER_SHOT_STATS").ok();
        let store = stats.as_ref().map(|p| Store::load(Path::new(p))).unwrap_or_default();
        let cfg = stats
            .as_ref()
            .map(|p| Config::load(&Path::new(p).with_file_name("config.toml")).0)
            .unwrap_or_default();
        let (mut app, ctx) = headless_app_with_cfg(store, cfg);
        // 面板/页面走 debug 入口，不设置进程级环境变量（并行测试会互相串）
        let panels = std::env::var("KMCOUNTER_DUMP_PANELS").unwrap_or_else(|_| "both".into());
        if panels.contains("stats") || panels.contains("settings") || panels.contains("both") {
            app.debug_open_panel();
        }
        if panels.contains("kpscfg") || panels.contains("apmcfg") {
            app.debug_open_hud_settings(&panels);
        }
        if panels.contains("help") {
            app.debug_open_help();
        } else if panels.contains("trend") {
            app.debug_set_trend_page();
        } else if panels.contains("rank") {
            app.debug_open_rank_page();
        }
        if let Ok(code) = std::env::var("KMCOUNTER_DUMP_LANG") {
            app.debug_set_language(&code);
        }
        drive(&mut app, &ctx, 1260.0, 1400.0, 3, vec![]);
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1260.0, 1400.0)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut items: Vec<(f32, f32, String)> = Vec::new();
        let mut walk = |sh: &egui::Shape| match sh {
            egui::Shape::Text(t) => items.push((t.pos.y, t.pos.x, t.galley.text().to_string())),
            egui::Shape::Vec(v) => {
                for s in v {
                    if let egui::Shape::Text(t) = s {
                        items.push((t.pos.y, t.pos.x, t.galley.text().to_string()));
                    }
                }
            }
            _ => {}
        };
        for cs in &out.shapes {
            walk(&cs.shape);
        }
        items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let min_y = std::env::var("KMCOUNTER_DUMP_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        for (y, x, t) in items.iter().filter(|(y, _, _)| *y >= min_y) {
            println!("[text] y={y:7.1} x={x:7.1} {t}");
        }
    }

    /// 指定颜色、落在 `area` 内的折线点位（核对折线是否真有起伏）
    fn frame_path_points_of(
        ctx: &egui::Context,
        app: &mut App,
        width: f32,
        height: f32,
        area: Rect,
        want: Color32,
    ) -> Vec<Pos2> {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut pts: Vec<Pos2> = Vec::new();
        let mut push = |sh: &egui::Shape| {
            if let egui::Shape::Path(p) = sh {
                if let egui::epaint::ColorMode::Solid(c) = p.stroke.color {
                    if c == want && p.points.iter().any(|q| area.contains(*q)) {
                        pts.extend(p.points.iter().copied());
                    }
                }
            }
        };
        for cs in &out.shapes {
            push(&cs.shape);
            if let egui::Shape::Vec(v) = &cs.shape {
                for s in v {
                    push(s);
                }
            }
        }
        pts
    }

    /// 一帧里所有矩形的 (位置, 填充色)——用来核对热力配色
    fn frame_rect_fills(ctx: &egui::Context, app: &mut App, width: f32, height: f32) -> Vec<(Rect, Color32)> {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut out_rects: Vec<(Rect, Color32)> = Vec::new();
        let mut push = |sh: &egui::Shape| {
            if let egui::Shape::Rect(r) = sh {
                out_rects.push((r.rect, r.fill));
            }
        };
        for cs in &out.shapes {
            push(&cs.shape);
            if let egui::Shape::Vec(v) = &cs.shape {
                for s in v {
                    push(s);
                }
            }
        }
        out_rects
    }

    /// 一帧里落在 `area` 内的折线颜色（趋势图三条曲线用）
    fn frame_path_colors(ctx: &egui::Context, app: &mut App, width: f32, height: f32, area: Rect) -> Vec<Color32> {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut colors: Vec<Color32> = Vec::new();
        let mut push = |sh: &egui::Shape| {
            if let egui::Shape::Path(p) = sh {
                // egui 0.29 的描边颜色是 ColorMode（通常为 Solid）
                if let egui::epaint::ColorMode::Solid(c) = p.stroke.color {
                    if p.points.iter().any(|q| area.contains(*q)) && c != Color32::TRANSPARENT {
                        colors.push(c);
                    }
                }
            }
        };
        for cs in &out.shapes {
            push(&cs.shape);
            if let egui::Shape::Vec(v) = &cs.shape {
                for s in v {
                    push(s);
                }
            }
        }
        colors
    }

    /// 一帧里所有文字及其**视觉**位置（排查“标签 - 数值”对应关系用）。
    /// 返回 `(行中心 y, 左边缘 x, 宽度, 文字)`：右对齐的标签 `TextShape.pos.x` 是右边缘，
    /// 直接用 `pos` 会算错，所以这里取 galley 的 mesh_bounds。
    fn frame_texts_pos(ctx: &egui::Context, app: &mut App, width: f32, height: f32) -> Vec<(f32, f32, f32, String)> {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height)));
        raw.time = Some(next_time());
        let out = ctx.run(raw, |ctx| app.draw(ctx));
        let mut items: Vec<(f32, f32, f32, String)> = Vec::new();
        let mut push = |t: &egui::epaint::TextShape| {
            let b = t.galley.mesh_bounds.translate(t.pos.to_vec2());
            // 空文本（例如统计表里占位的空格子）没有网格包围盒，退回 pos
            let (y, left, w) = if b.is_finite() {
                (b.center().y, b.left(), b.width())
            } else {
                (t.pos.y, t.pos.x, 0.0)
            };
            items.push((y, left, w, t.galley.text().to_string()));
        };
        let mut walk = |sh: &egui::Shape| match sh {
            egui::Shape::Text(t) => push(t),
            egui::Shape::Vec(v) => {
                for s in v {
                    if let egui::Shape::Text(t) = s {
                        push(t);
                    }
                }
            }
            _ => {}
        };
        for cs in &out.shapes {
            walk(&cs.shape);
        }
        items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        items
    }

    /// 补上的三个系统键要画在导航区顶部；统计表要按四个键盘分区统计（键盘敲击的细分项）
    #[test]
    fn system_keys_drawn_and_zones_counted() {
        let idx = |n: &str| crate::keys::idx_by_name(n).unwrap();
        let d = crate::stats::today_string();
        let mut store = Store::default();
        let counts = [("Space", 5u64), ("F1", 3), ("Insert", 2), ("Num1", 4), ("PrtScr", 7)];
        for (name, n) in counts {
            for _ in 0..n {
                store.bump_key(&d, 12, idx(name));
            }
        }
        store.bump_other_key(&d, 12, "win:822"); // 布局外按键：不计入任何分区

        let (mut app, ctx) = headless_app(store);
        app.debug_open_panel();
        drive(&mut app, &ctx, 1260.0, 1400.0, 4, vec![]);

        // ① 热力图上画出三个新键
        let texts = frame_texts(&ctx, &mut app, 1260.0, 1400.0);
        for want in ["PrtSc", "ScrLk", "Pause"] {
            assert!(texts.iter().any(|t| t == want), "热力图缺少新键「{want}」");
        }
        // ② 分布条只剩数字键盘上方那一块（导航区顶部被新键占用了）
        let strip = app.debug_strip_rect();
        assert!(strip.left() > 900.0, "分布条应移到数字键盘上方: {strip:?}");
        assert!(strip.width() < 260.0, "分布条应只剩一个数字键盘宽: {strip:?}");

        // ③ 统计表：四个分区行，数值 = 该分区各键之和（总计视图只有一列数字）
        let items = frame_texts_pos(&ctx, &mut app, 1260.0, 1400.0);
        let value_of = |label: &str| -> Option<u64> {
            let (ly, lx) = items.iter().find(|(_, _, _, t)| t == label).map(|(y, x, _, _)| (*y, *x))?;
            items
                .iter()
                .filter(|(y, x, _, t)| (y - ly).abs() < 4.0 && *x > lx + 10.0 && t.parse::<u64>().is_ok())
                .map(|(_, _, _, t)| t.parse::<u64>().unwrap())
                .next()
        };
        let s = app.debug_strings();
        // 「退出」只在设置面板里出现（底部按钮行不再放，避免误触）
        let items2 = frame_texts_pos(&ctx, &mut app, 1260.0, 1400.0);
        let exits: Vec<f32> = items2
            .iter()
            .filter(|(_, _, _, t)| t == s.menu_exit)
            .map(|(_, x, _, _)| *x)
            .collect();
        assert_eq!(exits.len(), 1, "「退出」应只出现一次（设置面板里）：{items2:?}");
        // 统计列宽 468.7（x 8..476.7），设置面板在它右边；旧的底部按钮行在 x≈98
        assert!(exits[0] > 480.0, "「退出」应在设置面板里（不是底部按钮行），实际 x={}", exits[0]);
        assert_eq!(value_of(s.zone_main), Some(5), "主键盘区应为 Space 的 5 次");
        assert_eq!(value_of(s.zone_function), Some(3), "功能键区应为 F1 的 3 次");
        assert_eq!(value_of(s.zone_control), Some(9), "控制键区应为 Insert + PrtScr = 9 次");
        assert_eq!(value_of(s.zone_numpad), Some(4), "数字键区应为 Num1 的 4 次");
        assert_eq!(value_of(s.keystrokes), Some(22), "键盘敲击合计（含布局外的 1 次）");

        // ④ 分区行是「键盘敲击」的细分项：排在它下面，且比它缩进
        let y_of = |label: &str| items.iter().find(|(_, _, _, t)| t == label).map(|(y, _, _, _)| *y).unwrap();
        let x_of = |label: &str| items.iter().find(|(_, _, _, t)| t == label).map(|(_, x, _, _)| *x).unwrap();
        let ks_y = y_of(s.keystrokes);
        for z in [s.zone_main, s.zone_function, s.zone_control, s.zone_numpad] {
            assert!(y_of(z) > ks_y, "「{z}」应排在「{}」下方", s.keystrokes);
            assert!(x_of(z) > x_of(s.keystrokes), "「{z}」应缩进显示");
        }
    }

    /// 方向键上方那 5 个鼠标热力键：画得出来、悬停有数值；分时折线悬停显示三个数据
    #[test]
    fn mouse_keys_and_hour_lines_render() {
        let d = crate::stats::today_string();
        let mut store = Store::default();
        for h in [3u8, 9, 15] {
            for _ in 0..120 {
                store.bump_key(&d, h, 5);
            }
            store.bump_mouse(&d, h, &MouseEv::LeftUp);
            store.bump_mouse(&d, h, &MouseEv::RightUp);
            store.bump_mouse(&d, h, &MouseEv::Wheel);
            store.bump_mouse(&d, h, &MouseEv::MovePx(4_000.0));
        }
        let (mut app, ctx) = headless_app(store);
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);

        // ① 5 个鼠标键的短标签都画出来了
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let s = app.debug_strings();
        for want in [s.mkey_l, s.mkey_m, s.mkey_r, s.mkey_wheel, s.mkey_side] {
            assert!(texts.iter().any(|t| t == want), "键盘上应画出鼠标键「{want}」：{texts:?}");
        }

        // ② 悬停分时折线：提示里同时有三个数据（键盘 / 鼠标按键 / 鼠标移动）
        let strip = app.debug_strip_rect();
        let p = Pos2::new(strip.left() + strip.width() * (15.5 / 24.0), strip.center().y);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p)]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let tip = texts.iter().find(|t| {
            t.contains(s.keystrokes) && t.contains(s.mouse_clicks) && t.contains(s.mouse_move)
        });
        assert!(tip.is_some(), "悬停小时应同时显示三个数值：{texts:?}");
        let tip = tip.unwrap();
        // 三个数值按「键盘 / 鼠标按键 / 鼠标移动」的顺序出现，且各带着自己的数字与单位
        let after_keys = tip.split(s.keystrokes).nth(1).unwrap_or("");
        assert!(after_keys.trim_start().starts_with("120"), "键盘敲击应为 120：{tip}");
        let after_clicks = tip.split(s.mouse_clicks).nth(1).unwrap_or("");
        assert!(after_clicks.trim_start().starts_with('2'), "鼠标按键应为 2（左+右，滚轮不算）：{tip}");
        let after_move = tip.split(s.mouse_move).nth(1).unwrap_or("");
        assert!(after_move.contains(s.unit_m.trim()), "鼠标移动应带单位：{tip}");

        // ③ 悬停鼠标键（滚轮那一格）：显示该键的计数
        let rect = app.debug_kbd_rect();
        let (u, pitch, gap) = app.debug_metrics();
        let mk = Pos2::new(rect.left() + (crate::keys::MAIN_UNITS * u + gap) + 0.5 * u, rect.top() + 4.5 * pitch);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(mk)]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        assert!(texts.iter().any(|t| t.contains(s.mkey_wheel) && t.contains('3')), "滚轮键悬停应显示计数：{texts:?}");

        // ④ 配色：分时折线三条线都在（红/绿/蓝）
        let strip = app.debug_strip_rect();
        let colors = frame_path_colors(&ctx, &mut app, 1260.0, 900.0, strip);
        for (name, c) in [
            ("键盘(红)", crate::gui::KEY_COLOR),
            ("鼠标按键(绿)", crate::gui::CLICK_COLOR),
            ("鼠标移动(蓝)", crate::gui::MOUSE_COLOR),
        ] {
            assert!(colors.contains(&c), "分时折线缺少{name}：{colors:?}");
            // 折线要有起伏：说明确实画的是这一天各小时的数据，而不是一条压平的直线
            let pts = frame_path_points_of(&ctx, &mut app, 1260.0, 900.0, strip, c);
            let ys: Vec<f32> = pts.iter().map(|p| p.y).collect();
            let span = ys.iter().cloned().fold(f32::MIN, f32::max) - ys.iter().cloned().fold(f32::MAX, f32::min);
            assert!(span > 4.0, "{name} 折线应随小时变化（实际高度差 {span:.1}px）");
        }

        // ⑤ 鼠标五键用绿色系、键盘用红色系（同一帧里各自的热力色）
        let fills = frame_rect_fills(&ctx, &mut app, 1260.0, 900.0);
        let fill_of = |r: Rect| fills.iter().find(|(rr, _)| *rr == r).map(|(_, c)| *c);
        let kbd = app.debug_kbd_rect();
        let (u, pitch, gap) = app.debug_metrics();
        let nav_x = crate::keys::MAIN_UNITS * u + gap;
        let spacing = 2.0_f32; // 测试用默认配置（key_spacing = 2）
        let key_rect_at = |x: f32, y: f32| {
            Rect::from_min_size(
                Pos2::new(kbd.left() + nav_x + x * u, kbd.top() + y * pitch),
                egui::vec2(u - spacing, pitch - spacing),
            )
        };
        let m_l = fill_of(key_rect_at(0.0, 3.0)).expect("左键那一格应有底色");
        assert!(m_l.g() >= m_l.r(), "鼠标左键热力应是绿色系：{m_l:?}");
        let m_wheel = fill_of(key_rect_at(0.0, 4.0)).expect("滚轮那一格应有底色");
        assert!(m_wheel.g() >= m_wheel.r(), "滚轮热力应是绿色系：{m_wheel:?}");
        // 键盘里最常按的键（演示数据里是 Space 附近）应是红色系：取键盘区里颜色最深的一格
        // 只看主键区（导航区那 5 格是鼠标键，属于绿色池）
        let main_right = kbd.left() + crate::keys::MAIN_UNITS * u;
        let kbd_keys: Vec<Color32> = fills
            .iter()
            .filter(|(r, c)| {
                kbd.contains(r.center())
                    && r.center().x < main_right
                    && r.width() > 20.0
                    && r.height() > 20.0
                    && c.a() == 255
            })
            .map(|(_, c)| *c)
            .collect();
        let deepest = kbd_keys
            .into_iter()
            .min_by_key(|c| c.r() as u32 + c.g() as u32 + c.b() as u32)
            .expect("键盘区应有按键底色");
        assert!(deepest.r() > deepest.g(), "键盘最深的一格应是红色系：{deepest:?}");
    }

    /// 多配列切换测试：87 / 60 / 64 配列切换后，窗口默认宽度自适应、24h分时条移至顶部导航行、按键正确渲染
    #[test]
    fn layout_switching_and_rendering() {
        let store = Store::default();
        let (mut app, ctx) = headless_app(store);
        let cfg = Config::default();

        // ① 87 键（TKL）
        app.debug_set_layout("87");
        let w_87 = crate::gui::default_width_for_layout("87", &cfg.layout);
        assert_eq!(w_87, 990.0);
        drive(&mut app, &ctx, w_87, 500.0, 2, vec![]);
        let strip_87 = app.debug_strip_rect();
        // 87 配列的分时条在顶部导航行：顶部 y 应小于 100px，且紧跟钟点控件（不偏离漂移到最右端）
        assert!(strip_87.top() < 100.0, "87 配列分时条应在顶部导航行: {strip_87:?}");
        assert!(strip_87.left() > 300.0 && strip_87.left() < 700.0, "87 配列分时条应紧跟钟点选择控件: {strip_87:?}");

        // ② 60 键（Poker）
        app.debug_set_layout("60");
        let w_60 = crate::gui::default_width_for_layout("60", &cfg.layout);
        assert_eq!(w_60, 860.0);
        drive(&mut app, &ctx, w_60, 500.0, 2, vec![]);
        let strip_60 = app.debug_strip_rect();
        assert!(strip_60.top() < 100.0, "60 配列分时条应在顶部导航行: {strip_60:?}");
        assert!(strip_60.left() > 300.0 && strip_60.left() < 700.0, "60 配列分时条应紧跟钟点选择控件: {strip_60:?}");

        // ③ 64 键（带独立方向键）
        app.debug_set_layout("64");
        let w_64 = crate::gui::default_width_for_layout("64", &cfg.layout);
        assert_eq!(w_64, 860.0);
        drive(&mut app, &ctx, w_64, 500.0, 2, vec![]);
        let texts_64 = frame_texts(&ctx, &mut app, w_64, 500.0);
        assert!(texts_64.iter().any(|t| t == "Esc"), "64 配列应渲染 Esc 标签");
        assert!(texts_64.iter().any(|t| t == "Fn"), "64 配列应渲染 Fn 标签");
        let s = app.debug_strings();
        assert!(texts_64.iter().any(|t| t == s.mkey_l), "64 配列应渲染鼠标键");

        // 验证 64 配列 Up 键与 RShift 键位置：Up 键应在 x=13.0 与 Down 键对齐，RShift 键在 x=12.0
        let up_k = crate::keys::layout_profile("64").keys.iter().find(|k| k.idx == 80).expect("64 应有 Up");
        let shift_k = crate::keys::layout_profile("64").keys.iter().find(|k| k.idx == 65).expect("64 应有 RShift");
        let down_k = crate::keys::layout_profile("64").keys.iter().find(|k| k.idx == 82).expect("64 应有 Down");
        assert_eq!(up_k.x, 13.0, "64 配列 Up 键 x 应为 13.0（与 Down 垂直对齐）");
        assert_eq!(shift_k.x, 12.0, "64 配列 RShift 键 x 应为 12.0");
        assert_eq!(up_k.x, down_k.x, "64 配列 Up 键应与 Down 键同 x 轴对齐");

        // 验证导航行分时折线图高度：应达到 48px，拥有充足的纵向波形解析度
        let strip_64 = app.debug_strip_rect();
        assert_eq!(strip_64.height(), 48.0, "导航行分时折线图高度应为 48px: {strip_64:?}");

        // 验证 Fn 键悬停提示：鼠标指针移至 Fn 键时提示硬件级功能键
        let items_pos = frame_texts_pos(&ctx, &mut app, w_64, 500.0);
        let fn_item = items_pos.iter().find(|(_, _, _, t)| t == "Fn").expect("64 界面应有 Fn 标签");
        let fn_center = Pos2::new(fn_item.1 + fn_item.2 * 0.5, fn_item.0);
        drive(&mut app, &ctx, w_64, 500.0, 1, vec![egui::Event::PointerMoved(fn_center)]);
        let hover_texts = frame_texts(&ctx, &mut app, w_64, 500.0);
        assert!(
            hover_texts.iter().any(|t| t.contains(s.fn_key_hint)),
            "悬停 Fn 键时应提示无法捕获硬件按压: {hover_texts:?}"
        );

        // 验证点击 Fn 键：选中提示行应显示「Fn」而非「Menu」
        drive(&mut app, &ctx, w_64, 500.0, 1, vec![egui::Event::PointerMoved(fn_center), click_at(fn_center, true)]);
        drive(&mut app, &ctx, w_64, 500.0, 1, vec![click_at(fn_center, false)]);
        let click_texts = frame_texts(&ctx, &mut app, w_64, 500.0);
        assert!(click_texts.iter().any(|t| t.contains("Fn") && t.contains(s.sel_prefix)), "点击 Fn 键时提示行应显示 Fn 而非 Menu: {click_texts:?}");
        assert!(!click_texts.iter().any(|t| t.contains("Menu")), "点击 Fn 键时绝不应显示 Menu: {click_texts:?}");
        // 再次点击取消选中
        drive(&mut app, &ctx, w_64, 500.0, 1, vec![egui::Event::PointerMoved(fn_center), click_at(fn_center, true)]);
        drive(&mut app, &ctx, w_64, 500.0, 1, vec![click_at(fn_center, false)]);

        // ④ 展开面板：紧凑配列（860px）下自适应为 2 栏，设置项全部正常渲染无截断
        app.debug_open_panel();
        drive(&mut app, &ctx, w_64, 900.0, 2, vec![]);
        let panel_items = frame_texts_pos(&ctx, &mut app, w_64, 900.0);
        let find_x = |label: &str| panel_items.iter().find(|(_, _, _, t)| t == label).map(|(_, x, _, _)| *x);
        let x_hist = find_x(s.settings_history).expect("应有历史数据");
        let x_layout = find_x(s.settings_layout).expect("应有键盘布局");
        let x_limits = find_x(s.settings_limits).expect("应有数据校验");
        // 紧凑两栏排布：键盘布局与数据校验在第 2 栏（x 相同），历史数据在第 1 栏（x 更小）
        assert!(x_hist < x_layout - 50.0, "第 1 栏与第 2 栏应错开");
        assert!((x_layout - x_limits).abs() < 4.0, "键盘布局与数据校验应在同一列（2 栏布局）");
        assert!(panel_items.iter().any(|(_, _, _, t)| t == s.settings_save), "应渲染保存按钮");

        // 验证展开面板内的所有文本元素均严格限制在窗口可视边界以内（至少预留 10px 边距），绝不溢出或被裁切
        for (y, x, w, t) in &panel_items {
            if *y > 350.0 && !t.trim().is_empty() {
                assert!(
                    *x + *w <= w_64 - 10.0,
                    "文本 '{}' (右边缘 {:.1}) 超出窗口安全边界 ({:.1})",
                    t,
                    *x + *w,
                    w_64 - 10.0
                );
            }
        }

        // ⑤ 98 键（紧凑全键）
        app.debug_set_layout("98");
        let w_98 = crate::gui::default_width_for_layout("98", &cfg.layout);
        assert_eq!(w_98, 1140.0);
        drive(&mut app, &ctx, w_98, 500.0, 2, vec![]);
        let strip_98 = app.debug_strip_rect();
        assert!(strip_98.top() < 100.0, "98 配列分时条应在顶部导航行: {strip_98:?}");
        let texts_98 = frame_texts(&ctx, &mut app, w_98, 500.0);
        assert!(texts_98.iter().any(|t| t == "NumLock"), "98 配列应渲染 NumLock 标签");
        assert!(texts_98.iter().any(|t| t == "Fn"), "98 配列应渲染 Fn 标签");
        // 98 键宽窗口（1140px）：展开面板应维持 3 栏排布
        drive(&mut app, &ctx, w_98, 900.0, 2, vec![]);
        let panel_98 = frame_texts_pos(&ctx, &mut app, w_98, 900.0);
        let find_x_98 = |label: &str| panel_98.iter().find(|(_, _, _, t)| t == label).map(|(_, x, _, _)| *x);
        let x_hist_98 = find_x_98(s.settings_history).expect("98 展开应有历史数据");
        let x_layout_98 = find_x_98(s.settings_layout).expect("98 展开应有键盘布局");
        let x_limits_98 = find_x_98(s.settings_limits).expect("98 展开应有数据校验");
        assert!(x_hist_98 < x_layout_98 - 50.0, "98 配列历史数据与键盘布局应分栏");
        assert!(x_layout_98 < x_limits_98 - 50.0, "98 配列宽窗口下应呈三栏排布");
        for (y, x, w, t) in &panel_98 {
            if *y > 350.0 && !t.trim().is_empty() {
                assert!(*x + *w <= w_98 - 10.0, "98 文本 '{}' 超出窗口安全边界", t);
            }
        }

        // ⑥ 75% 配列（84 键）
        app.debug_set_layout("75");
        let w_75 = crate::gui::default_width_for_layout("75", &cfg.layout);
        assert_eq!(w_75, 940.0);
        drive(&mut app, &ctx, w_75, 500.0, 2, vec![]);
        let strip_75 = app.debug_strip_rect();
        assert!(strip_75.top() < 100.0, "75 配列分时条应在顶部导航行: {strip_75:?}");
        let texts_75 = frame_texts(&ctx, &mut app, w_75, 500.0);
        assert!(texts_75.iter().any(|t| t == "F1"), "75 配列应渲染 F1 标签");
        assert!(texts_75.iter().any(|t| t == "Delete"), "75 配列应渲染 Delete 标签");
        // 75 键紧凑窗口（940px）：展开面板应自适应为 2 栏排布
        drive(&mut app, &ctx, w_75, 900.0, 2, vec![]);
        let panel_75 = frame_texts_pos(&ctx, &mut app, w_75, 900.0);
        let find_x_75 = |label: &str| panel_75.iter().find(|(_, _, _, t)| t == label).map(|(_, x, _, _)| *x);
        let x_layout_75 = find_x_75(s.settings_layout).expect("75 展开应有键盘布局");
        let x_limits_75 = find_x_75(s.settings_limits).expect("75 展开应有数据校验");
        assert!((x_layout_75 - x_limits_75).abs() < 4.0, "75 配列应为两栏布局");
        for (y, x, w, t) in &panel_75 {
            if *y > 350.0 && !t.trim().is_empty() {
                assert!(*x + *w <= w_75 - 10.0, "75 文本 '{}' 超出窗口安全边界", t);
            }
        }

        // ⑦ 68 键（65% 配列）
        app.debug_set_layout("68");
        let w_68 = crate::gui::default_width_for_layout("68", &cfg.layout);
        assert_eq!(w_68, 940.0);
        drive(&mut app, &ctx, w_68, 500.0, 2, vec![]);
        let strip_68 = app.debug_strip_rect();
        assert!(strip_68.top() < 100.0, "68 配列分时条应在顶部导航行: {strip_68:?}");
        let texts_68 = frame_texts(&ctx, &mut app, w_68, 500.0);
        assert!(texts_68.iter().any(|t| t == "PageUp"), "68 配列应渲染 PageUp 标签");
        assert!(texts_68.iter().any(|t| t == "PageDown"), "68 配列应渲染 PageDown 标签");
        // 68 键紧凑窗口（940px）：展开面板应自适应为 2 栏排布
        drive(&mut app, &ctx, w_68, 900.0, 2, vec![]);
        let panel_68 = frame_texts_pos(&ctx, &mut app, w_68, 900.0);
        let find_x_68 = |label: &str| panel_68.iter().find(|(_, _, _, t)| t == label).map(|(_, x, _, _)| *x);
        let x_layout_68 = find_x_68(s.settings_layout).expect("68 展开应有键盘布局");
        let x_limits_68 = find_x_68(s.settings_limits).expect("68 展开应有数据校验");
        assert!((x_layout_68 - x_limits_68).abs() < 4.0, "68 配列应为两栏布局");
        for (y, x, w, t) in &panel_68 {
            if *y > 350.0 && !t.trim().is_empty() {
                assert!(*x + *w <= w_68 - 10.0, "68 文本 '{}' 超出窗口安全边界", t);
            }
        }
    }

    /// 从托盘呼出（解除停放）后：窗口高度回到内容高度，且不被误判成「用户手动缩放」
    #[test]
    fn unpark_restores_content_height() {
        let (mut app, ctx) = headless_app(store_with_days(5));

        // 模拟 WM：把窗口尺寸调成 App 下发的目标（尺寸到位后目标才会清空）
        let mut w = 1260.0f32;
        let mut h = 900.0f32;
        let settle = |app: &mut App, ctx: &egui::Context, frames: usize, w: &mut f32, h: &mut f32| {
            for _ in 0..frames {
                drive(app, ctx, *w, *h, 1, vec![]);
                if let Some(t) = app.debug_resize_target() {
                    *h = t;
                }
                if let Some(t) = app.debug_resize_target_w() {
                    *w = t;
                }
            }
        };
        settle(&mut app, &ctx, 8, &mut w, &mut h);
        let (base_h, _, _, _) = app.debug_layout();
        assert!(base_h > 200.0 && base_h < 700.0, "基准高度应贴合内容：{base_h}");
        assert!((h - base_h).abs() < 2.0, "稳定后窗口高度应等于基准高度：{h} vs {base_h}");
        assert!(app.debug_resize_target().is_none(), "尺寸到位后不该还有待下发的目标");
        assert!(!app.debug_user_sized(), "初始不该被判定为用户缩放");

        // 收起到托盘：Wayland 下是「停放」——窗口被压到 32px，但保持 mapped
        app.debug_set_ui_hidden(true);
        drive(&mut app, &ctx, 32.0, 32.0, 3, vec![]);
        let (base_while_parked, _, _, _) = app.debug_layout();
        assert!(
            (base_while_parked - base_h).abs() < 2.0,
            "停放期间基准高度不该被压扁的布局改写：{base_h} → {base_while_parked}"
        );

        // 呼出：第一帧窗口还是停放时的尺寸（WM 与 KWin 脚本还没恢复）。
        // 宽度先摆回正常值，好让「用户手动缩放」的判定只剩高度这一条会误触发
        app.debug_set_ui_hidden(false);
        drive(&mut app, &ctx, w, 32.0, 1, vec![]);
        assert!(!app.debug_user_sized(), "解除停放那一帧不该被当成用户手动缩放");
        let w0 = w;
        let h0 = h;
        w = 32.0;
        h = 32.0;
        settle(&mut app, &ctx, 8, &mut w, &mut h);
        let (base_h2, _, _, _) = app.debug_layout();
        assert!(!app.debug_user_sized(), "解除停放不该被当成用户手动缩放（自适应会永久停摆）");
        assert!((base_h2 - base_h).abs() < 2.0, "呼出后基准高度应回到内容高度：{base_h} → {base_h2}");
        assert!(
            (h - base_h).abs() < 2.0,
            "呼出后窗口高度应回到内容高度 {base_h}，实际 {h}（以前会被撑到 BASE_H=500）"
        );
        let _ = (w0, h0);
    }

    /// 排行页：列出名次、点某一行跳到热力图并选中该键
    #[test]
    fn rank_page_lists_and_jumps() {
        let d = crate::stats::today_string();
        let mut store = Store::default();
        let space = crate::keys::idx_by_name("Space").unwrap();
        let f1 = crate::keys::idx_by_name("F1").unwrap();
        for _ in 0..30 {
            store.bump_key(&d, 12, space);
        }
        for _ in 0..10 {
            store.bump_key(&d, 12, f1);
        }
        let (mut app, ctx) = headless_app(store);
        app.debug_open_rank_page();
        app.debug_set_rank(
            crate::gui::RankRange::Day,
            &crate::gui::ALL_SCOPES,
            crate::gui::RankMetric::Count,
            true,
        );
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);

        // 聚合结果：Space 30 第一、F1 10 第二
        let rows = app.debug_rank_rows();
        assert_eq!(rows[0].0, "Space");
        assert_eq!(rows[0].1, 30);
        assert_eq!(rows[1].0, "F1");
        assert_eq!(rows[1].1, 10);

        // 界面：页签、键名、次数都在
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let s = app.debug_strings();
        assert!(texts.iter().any(|t| t == s.tab_rank), "应有「排行」页签：{texts:?}");
        assert!(texts.iter().any(|t| t == "Space"), "列表里应有 Space");
        assert!(texts.iter().any(|t| t == "30"), "应显示次数 30");

        // 点第二行（F1）→ 跳到热力图并选中 F1
        let list = app.debug_rank_rect();
        assert!(list.height() > 20.0, "排行列表应有可见高度: {list:?}");
        let p = Pos2::new(list.left() + 60.0, list.top() + crate::gui::RANK_ROW_H * 1.5);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p), click_at(p, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p, false)]);
        assert!(!app.debug_page_is_rank(), "点行后应跳到热力图页");
        assert_eq!(app.debug_selected(), vec![f1], "应选中被点击的那一行对应的键");
    }

    /// 「当前显示数据」在当周/当月/当年（以及排行页的非单日区间）下显示成起止区间
    #[test]
    fn nav_label_shows_range_for_periods() {
        use chrono::Datelike;
        let today = chrono::Local::now().date_naive();
        let (mut app, ctx) = headless_app(store_with_days(400));
        app.debug_set_trend_page();
        app.debug_goto_day(&today.format("%Y%m%d").to_string());
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);

        // 每小时 / 每日：还是单日
        for g in [crate::trend::Granularity::Hourly, crate::trend::Granularity::Daily] {
            app.debug_set_granularity(g);
            drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
            let label = app.debug_nav_label();
            assert!(!label.contains('~'), "{g:?} 应显示单日：{label}");
            assert_eq!(label, today.format("%Y%m%d").to_string());
        }
        // 起点对齐到自然周期、止于今天；但**区间退化成一天时按设计照旧显示单日**
        // （例如周一：本周就是今天这一天；每月 1 号、1 月 1 日同理），所以期望值按同一条规则算
        let expect_range = |first: chrono::NaiveDate| -> String {
            if first >= today {
                today.format("%Y%m%d").to_string()
            } else {
                format!("{}~{}", first.format("%Y%m%d"), today.format("%Y%m%d"))
            }
        };
        let week_start = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);

        // 每周：本周周一到今天
        app.debug_set_granularity(crate::trend::Granularity::Weekly);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let label = app.debug_nav_label();
        assert_eq!(label, expect_range(week_start), "当周应显示 周一~今天（退化成一天时显示单日）：{label}");
        if label.contains('~') {
            let parts: Vec<&str> = label.split('~').collect();
            assert_eq!(parts.len(), 2);
            let f = chrono::NaiveDate::parse_from_str(parts[0], "%Y%m%d").unwrap();
            let t = chrono::NaiveDate::parse_from_str(parts[1], "%Y%m%d").unwrap();
            assert_eq!(f.weekday().num_days_from_monday(), 0, "区间应从周一开始：{label}");
            assert_eq!(t, today, "止日期应截到今天：{label}");
        }
        // 每月：本月 1 号到今天
        app.debug_set_granularity(crate::trend::Granularity::Monthly);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let label = app.debug_nav_label();
        assert_eq!(label, expect_range(today.with_day(1).unwrap()), "当月应显示 1 号~今天：{label}");
        // 每年：今年 1 月 1 日到今天
        app.debug_set_granularity(crate::trend::Granularity::Yearly);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let label = app.debug_nav_label();
        let jan1 = chrono::NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap();
        assert_eq!(label, expect_range(jan1), "当年应显示 1 月 1 日~今天：{label}");

        // 排行页同理：当周显示区间、当日显示单日
        app.debug_open_rank_page();
        app.debug_set_rank(crate::gui::RankRange::Week, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let label = app.debug_nav_label();
        assert_eq!(label, expect_range(week_start), "排行页当周应与趋势页同一形态：{label}");
        app.debug_set_rank(crate::gui::RankRange::Day, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let label = app.debug_nav_label();
        assert_eq!(label, today.format("%Y%m%d").to_string(), "排行页当日还是单日：{label}");
    }

    /// 小时选择：趋势页在每日/每周/每月/每年粒度下置灰；每小时粒度、热力图页、排行页都能用
    #[test]
    fn hour_controls_disabled_on_non_hourly_trends() {
        let (mut app, ctx) = headless_app(store_with_days(30));
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert!(app.debug_hour_controls_enabled(), "热力图页应能用小时选择");
        app.debug_set_trend_page();
        for (g, want) in [
            (crate::trend::Granularity::Hourly, true),
            (crate::trend::Granularity::Daily, false),
            (crate::trend::Granularity::Weekly, false),
            (crate::trend::Granularity::Monthly, false),
            (crate::trend::Granularity::Yearly, false),
        ] {
            app.debug_set_granularity(g);
            drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
            assert_eq!(app.debug_hour_controls_enabled(), want, "{g:?} 粒度下小时选择可用性不对");
        }
        // 排行页：保留「看某个钟点」的功能，任何区间都能用（钟点栏只有导航行那一个）
        app.debug_open_rank_page();
        for (r, want) in [
            (crate::gui::RankRange::Day, true),
            (crate::gui::RankRange::Week, true),
            (crate::gui::RankRange::Month, true),
            (crate::gui::RankRange::Year, true),
            (crate::gui::RankRange::All, true),
        ] {
            app.debug_set_rank(r, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
            drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
            assert_eq!(app.debug_hour_controls_enabled(), want, "排行页 {r:?} 区间下小时选择可用性不对");
        }
    }

    /// 导航标题宽度固定：单日与区间两种形态都用同一个容器宽度，且区间文字放得下
    #[test]
    fn nav_title_width_is_fixed() {
        let today = chrono::Local::now().date_naive();
        let (mut app, ctx) = headless_app(store_with_days(400));
        app.debug_set_trend_page();
        app.debug_goto_day(&today.format("%Y%m%d").to_string());
        let w = app.debug_nav_title_w();
        let s = app.debug_strings();
        let key = today.format("%Y%m%d").to_string();

        // 单日形态（每日粒度）：标题就是那一天的日期，「当前显示数据」单独作为前面的小标签
        app.debug_set_granularity(crate::trend::Granularity::Daily);
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let items = frame_texts_pos(&ctx, &mut app, 1260.0, 900.0);
        assert!(
            items.iter().any(|(_, _, _, t)| t == s.view_date_prefix),
            "「{}」应作为独立小标签出现：{items:?}",
            s.view_date_prefix
        );
        let single = items
            .iter()
            .find(|(_, _, _, t)| *t == key)
            .map(|(_, _, tw, _)| *tw)
            .expect("应有单日标题");
        assert!(single < w, "单日标题应放得下：{single:.0} < {w:.0}");

        // 区间形态（每周粒度）：同一个宽度，也要放得下。
        // 锚点落在**上一周**：当前这一周若退化成一天（例如今天是周一），导航行按设计显示单日，
        // 就没有区间形态可测了；上一周永远是完整的周一到周日。
        let past = today - chrono::Duration::days(7);
        app.debug_goto_day(&past.format("%Y%m%d").to_string());
        app.debug_set_granularity(crate::trend::Granularity::Weekly);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let items = frame_texts_pos(&ctx, &mut app, 1260.0, 900.0);
        let range = items
            .iter()
            .find(|(_, _, _, t)| t.contains('~'))
            .map(|(_, _, tw, _)| *tw)
            .expect("区间形态应有起止日期");
        assert!(range < w, "区间标题也要放得下（容器宽度 {w:.0}）：{range:.0}");
        assert!(range > single, "区间文字本来就比单日长（说明两者确实不同形态）");
    }

    /// 去过排行页之后，趋势页的滚轮翻页不能失效（rank_rect 是上一帧榜单的位置，别把它当成全局禁区）
    #[test]
    fn wheel_still_works_on_trends_after_visiting_rank() {
        let today = chrono::Local::now().date_naive();
        let (mut app, ctx) = headless_app(store_with_days(30));
        // 先去排行页逛一圈（此时会记下榜单矩形）
        app.debug_open_rank_page();
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let list = app.debug_rank_rect();
        assert!(list.height() > 50.0, "排行列表应有高度: {list:?}");

        // 切到趋势页，把指针放在趋势图正中（正好落在旧榜单矩形里）
        app.debug_set_trend_page();
        app.debug_goto_day(&today.format("%Y%m%d").to_string());
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let before = app.debug_view_label();
        let pos = Pos2::new(list.center().x, list.center().y);
        assert!(list.contains(pos));
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -40.0),
                modifiers: egui::Modifiers::default(),
            },
        ]);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert_ne!(app.debug_view_label(), before, "趋势页滚轮应仍然能翻页（旧榜单矩形不该挡）");
    }

    /// 排行页：区间跟着「当日/当周/当月/当年/全部」走，且对齐到自然周期
    #[test]
    fn rank_ranges_and_total_coupling() {
        let today = chrono::Local::now().date_naive();
        let (mut app, ctx) = headless_app(store_with_days(400));
        app.debug_open_rank_page();
        app.debug_goto_day(&today.format("%Y%m%d").to_string());
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);

        use chrono::Datelike;
        let expect = |f: chrono::NaiveDate, t: chrono::NaiveDate| (f, t);
        app.debug_set_rank(crate::gui::RankRange::Day, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert_eq!(app.debug_rank_window(), expect(today, today), "当日 = 那一天");

        app.debug_set_rank(crate::gui::RankRange::Week, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let (f, t) = app.debug_rank_window();
        assert_eq!(f.weekday().num_days_from_monday(), 0, "当周应从周一开始：{f}~{t}");
        assert_eq!(t, today, "当周应截到今天（未来没有数据，不能算进区间）：{f}~{t}");
        assert!((t - f).num_days() <= 6, "当周区间不该超过 7 天：{f}~{t}");

        app.debug_set_rank(crate::gui::RankRange::Month, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let (f, t) = app.debug_rank_window();
        // 不再断言“整个自然月”（那会把未来几天算进区间，且在不同月份长度不同）
        assert_eq!((f.month(), f.day()), (today.month(), 1), "当月应从 1 号开始：{f}~{t}");
        assert_eq!(t, today, "当月应截到今天：{f}~{t}");

        app.debug_set_rank(crate::gui::RankRange::Year, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let (f, t) = app.debug_rank_window();
        assert_eq!((f.month(), f.day()), (1, 1), "当年应从 1 月 1 日开始：{f}~{t}");
        assert_eq!(t, today, "当年应截到今天：{f}~{t}");

        // 切到「总计」时区间自动变成全部
        app.debug_set_rank(crate::gui::RankRange::Day, &crate::gui::ALL_SCOPES, crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        // 注意：指针要放在排行列表之外——列表里的滚轮按设计用来滚动列表，不翻日期
        let in_filters = Pos2::new(200.0, 70.0);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![
            egui::Event::PointerMoved(in_filters),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 40.0),
                modifiers: egui::Modifiers::default(),
            },
        ]);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert_eq!(app.debug_view_label(), app.debug_strings().total_label, "向上滚应到总计");
        let (f, t) = app.debug_rank_window();
        assert!(f.year() <= 2024 || (t - f).num_days() > 30, "总计视图下区间应变成「全部」：{f}~{t}");
    }

    /// 排行页：右侧三列（占比/日均/次数）都在，右上角有分时折线图且能点选小时
    #[test]
    fn rank_columns_and_hour_chart() {
        let d = crate::stats::today_string();
        let mut store = Store::default();
        let space = crate::keys::idx_by_name("Space").unwrap(); // 主键盘区，配合下面的 Main 范围
        for h in [3u8, 15] {
            for _ in 0..50 {
                store.bump_key(&d, h, space);
            }
            store.bump_mouse(&d, h, &MouseEv::LeftUp);
        }
        let (mut app, ctx) = headless_app(store);
        app.debug_open_rank_page();
        app.debug_set_rank(crate::gui::RankRange::Day, &[crate::gui::RankScope::Main], crate::gui::RankMetric::Count, true);
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);

        // 三列数值都在（占比带 %、日均带单位）
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let s = app.debug_strings();
        assert!(texts.iter().any(|t| t.ends_with('%')), "应有占比列：{texts:?}");
        assert!(texts.iter().any(|t| t.contains(s.rank_per_day)), "应有日均列：{texts:?}");
        assert!(texts.iter().any(|t| t == "100"), "应有次数列 100（3 时 + 15 时 各 50）");
        // 指标不再占一行选项：行里只有 降序/升序 两个排序按钮
        assert!(texts.iter().any(|t| t == s.rank_desc) && texts.iter().any(|t| t == s.rank_asc));
        assert_eq!(
            texts.iter().filter(|t| *t == s.rank_metric_count || *t == s.rank_metric_share || *t == s.rank_metric_day).count(),
            3,
            "三个指标名只应出现在表头（各一次）"
        );

        // 页面上只有一个钟点栏（导航行那一个），筛选行里不再重复
        assert_eq!(
            texts.iter().filter(|t| *t == s.all_day).count(),
            1,
            "排行页只应有一个钟点栏：{texts:?}"
        );

        // 右上角分时折线图：非空，点某个小时会选中该小时
        let chart = app.debug_rank_chart_rect();
        assert!(chart.width() > 200.0 && chart.height() > 30.0, "排行页右上角应有分时折线图: {chart:?}");
        let p = Pos2::new(chart.left() + chart.width() * (15.5 / 24.0), chart.center().y);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p), click_at(p, true)]);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![click_at(p, false)]);
        assert_eq!(app.debug_hour_sel(), Some(15), "点折线图的第 15 小时应筛选该小时");
    }

    /// 趋势页：小时粒度下，历史某天也画「以该天结尾的最近 72 小时」（与今天一致）
    #[test]
    fn trend_hourly_window_is_consistent() {
        let today = chrono::Local::now().date_naive();
        let past = (today - chrono::Duration::days(3)).format("%Y%m%d").to_string();
        let (mut app, ctx) = headless_app(store_with_days(10));
        app.debug_set_trend_page();
        app.debug_set_granularity(crate::trend::Granularity::Hourly);
        app.debug_set_hour(Some(12));
        app.debug_goto_day(&past);
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        // 横轴标签形如「10-03 12」，统计出现的不同日期数
        let mut dates: Vec<&str> = texts
            .iter()
            .filter(|t| t.len() == 8 && t.as_bytes()[2] == b'-' && t.as_bytes()[5] == b' ')
            .map(|t| &t[..5])
            .collect();
        dates.sort();
        dates.dedup();
        assert!(dates.len() >= 3, "历史某天的小时粒度也应跨 3 天（72 小时），实际标签日期：{dates:?}");
    }

    /// 趋势页「今日」视图下，小时粒度滚轮必须让曲线跟着走（以前曲线锁在当前钟点不动）
    #[test]
    fn trend_hourly_follows_hour_on_today() {
        let today = chrono::Local::now().date_naive();
        let (mut app, ctx) = headless_app(store_with_days(5));
        app.debug_set_trend_page();
        app.debug_set_granularity(crate::trend::Granularity::Hourly);
        app.debug_goto_day(&today.format("%Y%m%d").to_string()); // 明确停在「今日」
        app.debug_set_hour(Some(12));
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);

        // 悬停最后一个时间桶，工具提示的第一行是「YYYY-MM-DD HH:00–HH:00」
        let hover_last = |app: &mut App, ctx: &egui::Context| -> String {
            let rect = app.debug_chart_rect();
            let n = crate::trend::HOURLY_WINDOW as usize;
            let p = Pos2::new(crate::chart::bucket_center_x(rect, n, n - 1), rect.center().y);
            drive(app, ctx, 1260.0, 900.0, 1, vec![egui::Event::PointerMoved(p)]);
            let texts = frame_texts(ctx, app, 1260.0, 900.0);
            texts
                .iter()
                .find(|t| t.contains(":00–"))
                .cloned()
                .unwrap_or_else(|| panic!("悬停最后一个桶应显示完整标签：{texts:?}"))
        };
        let day = today.format("%Y-%m-%d").to_string();
        let t = hover_last(&mut app, &ctx);
        assert!(t.contains(&format!("{day} 12:00–13:00")), "末端应是 12 点：{t}");

        // 滚轮退一格 → 末端变 11 点（曲线跟着动）
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![
            egui::Event::PointerMoved(Pos2::new(600.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -40.0),
                modifiers: egui::Modifiers::default(),
            },
        ]);
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert_eq!(app.debug_hour_sel(), Some(11));
        let t = hover_last(&mut app, &ctx);
        assert!(t.contains(&format!("{day} 11:00–12:00")), "滚轮后末端应变成 11 点：{t}");
    }

    /// 趋势页：小时粒度下滚轮一次走一小时
    #[test]
    fn trend_wheel_steps_one_hour() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        app.debug_set_trend_page();
        app.debug_set_granularity(crate::trend::Granularity::Hourly);
        app.debug_set_hour(Some(12));
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        assert_eq!(app.debug_hour_sel(), Some(12));

        let wheel = |dy: f32| {
            vec![
                egui::Event::PointerMoved(Pos2::new(600.0, 200.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, dy),
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };
        drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel(-40.0));
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        assert_eq!(app.debug_hour_sel(), Some(11), "向下滚一格应退到 11 时");
        drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel(40.0));
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        assert_eq!(app.debug_hour_sel(), Some(12), "向上滚一格应回到 12 时");

        // 0 时再往前 → 23 时，并且日期退一天
        app.debug_set_hour(Some(0));
        let before = app.debug_view_label();
        drive(&mut app, &ctx, 1260.0, 900.0, 1, wheel(-40.0));
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        assert_eq!(app.debug_hour_sel(), Some(23), "0 时退一格应到前一天 23 时");
        assert_ne!(app.debug_view_label(), before, "跨天时显示日期应退一天");
    }

    /// 趋势页：三条曲线（键盘敲击红 / 鼠标按键绿 / 鼠标移动蓝）都在，图例与配色正确
    #[test]
    fn trend_has_three_series() {
        let (mut app, ctx) = headless_app(store_with_days(30));
        app.debug_set_trend_page();
        drive(&mut app, &ctx, 1260.0, 900.0, 4, vec![]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let s = app.debug_strings();
        assert!(texts.iter().any(|t| t == s.keystrokes), "图例应有键盘敲击：{texts:?}");
        assert!(texts.iter().any(|t| t == s.mouse_clicks), "图例应有鼠标按键：{texts:?}");
        assert!(
            texts.iter().any(|t| t.starts_with(s.trend_mouse_distance)),
            "图例应有鼠标移动距离：{texts:?}"
        );

        // 图表区域里三条曲线的颜色都要出现
        let rect = app.debug_chart_rect();
        let colors = frame_path_colors(&ctx, &mut app, 1260.0, 900.0, rect);
        for (name, c) in [
            ("键盘(红)", crate::gui::KEY_COLOR),
            ("鼠标按键(绿)", crate::gui::CLICK_COLOR),
            ("鼠标移动(蓝)", crate::gui::MOUSE_COLOR),
        ] {
            assert!(colors.contains(&c), "图表里缺少{name}曲线：{colors:?}");
        }
    }

    /// 屏幕尺寸固定落在「总计」列：视图列数变化（总计 → 今日 → 该小时+今日）时不能跳列
    #[test]
    fn monitor_size_stays_in_total_column() {
        let d = crate::stats::today_string();
        let yest = (chrono::Local::now().date_naive() - chrono::Duration::days(1)).format("%Y%m%d").to_string();
        let mut store = Store::default();
        for date in [d.clone(), yest] {
            for _ in 0..300 {
                store.bump_key(&date, 12, 5);
            }
            store.bump_mouse(&date, 12, &MouseEv::MovePx(10_000.0));
        }
        let (mut app, ctx) = headless_app(store);
        app.debug_set_screen_mm(340, 220); // 15.9 寸，屏幕尺寸一行有确定数值
        app.debug_open_panel();
        drive(&mut app, &ctx, 1260.0, 1400.0, 4, vec![]);
        let views: [(&str, Option<String>, Option<u8>); 3] = [
            ("总计", None, None),
            ("今日", Some(d.clone()), None),
            ("该小时+今日", Some(d.clone()), Some(12)),
        ];
        for (name, day, hour) in views {
            if let Some(day) = day {
                app.debug_goto_day(&day);
            }
            app.debug_set_hour(hour);
            drive(&mut app, &ctx, 1260.0, 1400.0, 2, vec![]);
            let items = frame_texts_pos(&ctx, &mut app, 1260.0, 1400.0);
            let s = app.debug_strings();
            // 屏幕尺寸那一行的值（形如 “15.9 寸”）
            let found = items
                .iter()
                .find(|(_, _, _, t)| t.ends_with(s.unit_inch) && t.chars().next().map_or(false, |c| c.is_ascii_digit()))
                .unwrap_or_else(|| panic!("{name} 视图里找不到屏幕尺寸数值：{items:?}"));
            let (my, mx, mw, _) = found.clone();
            let mright = mx + mw;
            // 「总计」列数值的右边缘 = 「键盘敲击」那一行最右文字（本表数值列右对齐）
            let ks_y = items.iter().find(|(_, _, _, t)| t == s.keystrokes).map(|(y, _, _, _)| *y).unwrap();
            let total_right = items
                .iter()
                .filter(|(y, _, _, t)| (y - ks_y).abs() < 4.0 && t.parse::<u64>().is_ok())
                .map(|(_, x, w, _)| x + w)
                .fold(f32::MIN, f32::max);
            assert!(
                (mright - total_right).abs() < 3.0,
                "{name} 视图：屏幕尺寸右边缘 {mright:.1} 应贴齐总计列 {total_right:.1}（行 y={my:.1}）"
            );
        }
        app.debug_set_hour(None);
    }

    /// 语言切换：设置里选中文/English 并保存后，界面文案整体跟着变
    #[test]
    fn language_switch_changes_all_ui_text() {
        // 展开面板，设置区的文案才会出现在这一帧里
        let (mut app, ctx) = headless_app(Store::default());
        app.debug_open_panel();
        drive(&mut app, &ctx, 1260.0, 1400.0, 3, vec![]);

        // 切到英文（与点“保存”同路径）。英文不依赖字体，任何环境都能切
        assert_eq!(app.debug_set_language("en"), "en");
        let en = frame_texts(&ctx, &mut app, 1260.0, 1400.0);
        for want in ["Setting", "Language", "Layout", "Follow system"] {
            assert!(en.iter().any(|t| t == want), "英文界面缺少「{want}」：{en:?}");
        }
        // English 选项任何环境都在；「中文」在没有中文字体的机器上按设计不提供（选了也会回退英文），
        // Ubuntu CI runner 就是这种情况，所以这里要分开断言
        assert!(en.iter().any(|t| t == "English"), "语言选项应列出 English");
        if app.debug_has_cjk() {
            assert!(en.iter().any(|t| t == "中文"), "有中文字体时应列出「中文」选项");
        } else {
            assert!(!en.iter().any(|t| t == "中文"), "没有中文字体时不应提供「中文」选项");
        }

        // 中文：只有系统里真的有中文字体时才切得过去（没有字体时程序会回退英文）
        if app.debug_has_cjk() {
            assert_eq!(app.debug_set_language("zh"), "zh");
            let zh = frame_texts(&ctx, &mut app, 1260.0, 1400.0);
            for want in ["设置", "语言", "键盘布局", "跟随系统"] {
                assert!(zh.iter().any(|t| t == want), "中文界面缺少「{want}」：{zh:?}");
            }
            assert!(!zh.iter().any(|t| t == "Setting"), "中文界面不应出现英文文案");
            // 再切回英文同样生效
            assert_eq!(app.debug_set_language("en"), "en");
            let back = frame_texts(&ctx, &mut app, 1260.0, 1400.0);
            assert!(back.iter().any(|t| t == "Setting"), "切回英文应立刻生效");
        } else {
            println!("[softshot] 系统没有中文字体，跳过中文界面断言");
        }
    }

    /// 点击键盘右上角的分布条 → 选中该小时；再点一次 → 回到全天；
    /// 点击按键区域仍然只选按键（分布条优先，不误选到键）
    #[test]
    fn clicking_strip_selects_hour_not_keys() {
        // 造数据：9 时 100 次、15 时 500 次（其余小时 0）
        let mut store = Store::default();
        let date = crate::stats::today_string();
        for _ in 0..100 {
            store.bump_key(&date, 9, 5);
        }
        for _ in 0..500 {
            store.bump_key(&date, 15, 7);
        }
        store.bump_mouse(&date, 15, &MouseEv::MovePx(1234.0));

        let (mut app, ctx) = headless_app(store);
        // 先稳定布局（画布用布局锚点高度）
        drive(&mut app, &ctx, 1260.0, 1400.0, 4, vec![]);
        let (base_h, panel_extra, _c, _b) = app.debug_layout();
        let h = (base_h + panel_extra).ceil();
        drive(&mut app, &ctx, 1260.0, h, 3, vec![]);

        let strip = app.debug_strip_rect();
        assert!(strip.width() > 200.0 && strip.height() > 20.0, "分布条尺寸异常: {strip:?}");
        // 位置与尺寸：键盘右上角那块空白（一个键位高、宽度横跨导航区+数字键盘区）
        assert!((40.0..=50.0).contains(&strip.height()), "分布条应正好一个键位高: {strip:?}");
        assert!(strip.left() > 700.0, "分布条应在 F 行右侧: {strip:?}");

        let slot = strip.width() / 24.0;
        let nine = Pos2::new(strip.left() + 9.5 * slot, strip.center().y);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(nine), click_at(nine, true)]);
        assert_eq!(app.debug_hour_sel(), None, "仅按下不应触发选中");
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(nine, false)]);
        assert_eq!(app.debug_hour_sel(), Some(9), "点击 9 时柱子应选中 9 时");
        assert!(app.debug_selected().is_empty(), "点击分布条不应选中按键");

        // 再点一次同一根柱子 → 取消（回到全天）
        let again = Pos2::new(strip.left() + 9.2 * slot, strip.center().y);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(again), click_at(again, true)]);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(again, false)]);
        assert_eq!(app.debug_hour_sel(), None, "再次点击应取消选中");

        // 点 15 时柱子 → 选中 15 时
        let fifteen = Pos2::new(strip.left() + 15.5 * slot, strip.center().y);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(fifteen), click_at(fifteen, true)]);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(fifteen, false)]);
        assert_eq!(app.debug_hour_sel(), Some(15));

        // 点键盘上的 F1（第一行主键区）→ 只选按键，不动小时
        let f1 = Pos2::new(1260.0 * 0.5, 0.0);
        let _ = f1;
        let key_pos = Pos2::new(strip.left() - 30.0, strip.center().y); // F 行右侧附近的键位（F12 附近）
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(key_pos), click_at(key_pos, true)]);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(key_pos, false)]);
        assert_eq!(app.debug_hour_sel(), Some(15), "点击按键不应改变小时选择");
        assert_eq!(app.debug_selected().len(), 1, "点击按键应选中该键");

        // 最右边的 23 时也要点得到：分布条右缘与键盘右缘对齐（多算一个区域间距会伸出键盘矩形，
        // 而点击只在整个键盘的响应区里生效，最右边一截就点不到了）
        let twenty_three = Pos2::new(strip.left() + 23.5 * slot, strip.center().y);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(twenty_three), click_at(twenty_three, true)]);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(twenty_three, false)]);
        assert_eq!(app.debug_hour_sel(), Some(23), "最右边的 23 时也应能点选");
        // 再点一次取消，回到全天
        drive(&mut app, &ctx, 1260.0, h, 1, vec![egui::Event::PointerMoved(twenty_three), click_at(twenty_three, true)]);
        drive(&mut app, &ctx, 1260.0, h, 1, vec![click_at(twenty_three, false)]);
        assert_eq!(app.debug_hour_sel(), None);
    }

    /// 滚轮平滑滚动微增量防抖与历史日期边界防回绕测试
    #[test]
    fn wheel_jitter_and_boundary_clamping() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        drive(&mut app, &ctx, 1260.0, 500.0, 3, vec![]);
        // 初始为今日 (view_idx = 1)
        app.debug_set_view_idx(1);
        let today_label = app.debug_view_label();

        let center = Pos2::new(600.0, 200.0);
        let wheel = |dy: f32| {
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, dy),
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };

        // ① 微增量防抖：单次小滚动 5.0 不应触发日期跳跃
        drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(5.0));
        assert_eq!(app.debug_view_label(), today_label, "微增量 5.0 不应触发跳跃");

        // 再次小滚动 10.0，累积 15.0 仍未达到 20.0 阈值
        drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(10.0));
        assert_eq!(app.debug_view_label(), today_label, "累积 15.0 仍不应触发跳跃");

        // 补足 6.0，总累积达到 21.0 >= 20.0，应正好跳一步到「总计」
        drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(6.0));
        assert_eq!(app.debug_view_label(), app.debug_strings().total_label, "累积满阈值应步进到总计");

        // ② 边界防回绕：在总计（最顶端）继续往未来向上滚动，绝不能跳到最老的历史天
        drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(40.0));
        assert_eq!(app.debug_view_label(), app.debug_strings().total_label, "在总计往上滚应钳位在总计，不得回绕到最老历史天");

        // ③ 向下滚动至最远历史天，到达后继续往下滚，绝不能回绕到总计
        for _ in 0..10 {
            drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(-40.0));
        }
        let oldest_label = app.debug_view_label();
        assert_ne!(oldest_label, app.debug_strings().total_label, "已滚动至历史最早一天");
        drive(&mut app, &ctx, 1260.0, 500.0, 1, wheel(-40.0));
        assert_eq!(app.debug_view_label(), oldest_label, "在最早历史天继续向下滚应停在最早一天，不得回绕到总计");
    }

    /// 统一键盘配列名称格式测试：所有配列均为“xx 键 (别名)”格式
    #[test]
    fn layout_names_unified_format() {
        // 按语言直接取文案表，不要依赖运行环境的语言回退：
        // CI（LANG=C + 无中文字体）下界面会回退英文，硬编码中文必挂
        let zh = crate::lang::strings(crate::lang::Lang::Zh);
        let en = crate::lang::strings(crate::lang::Lang::En);
        assert_eq!(zh.layout_104, "104 键 (全尺寸)");
        assert_eq!(zh.layout_98, "98 键 (紧凑全键)");
        assert_eq!(zh.layout_87, "87 键 (TKL)");
        assert_eq!(zh.layout_75, "84 键 (75%)");
        assert_eq!(zh.layout_68, "68 键 (65%)");
        assert_eq!(zh.layout_64, "64 键 (独立方向键)");
        assert_eq!(zh.layout_60, "60 键 (Poker)");

        assert_eq!(crate::keys::layout_profile("75").name_zh, zh.layout_75);
        assert_eq!(crate::keys::layout_profile("75").name_en, en.layout_75);
        assert_eq!(crate::keys::layout_profile("68").name_zh, zh.layout_68);
        assert_eq!(crate::keys::layout_profile("68").name_en, en.layout_68);

        assert_eq!(en.layout_75, "84-Key (75%)");
        assert_eq!(en.layout_68, "68-Key (65%)");
    }

    /// 84 / 68 紧凑配列下展开设置第三栏数据校验右侧留白充足
    #[test]
    fn limits_section_right_margin_in_compact_layout() {
        let (mut app, ctx) = headless_app(Store::default());
        app.debug_open_panel();
        app.debug_set_layout("75");
        let w = crate::gui::default_width_for_layout("75", &Config::default().layout);
        assert_eq!(w, 940.0);
        drive(&mut app, &ctx, w, 900.0, 3, vec![]);
        let panel = frame_texts_pos(&ctx, &mut app, w, 900.0);
        // 校验数据校验副文本与单位文本均在安全右边界以内。
        // 副文本按**当前语言**的文案表取开头几个字（长文本会被换行切开，只能按前缀找）；
        // 硬编码中文在 CI（LANG=C + 无中文字体，界面回退英文）上必挂 —— 这是本项目的经典坑
        let sub = app.debug_strings().settings_limits_sub;
        let head: String = sub.chars().take(6).collect();
        let limits_sub = panel.iter().find(|(_, _, _, t)| t.contains(&head));
        assert!(limits_sub.is_some(), "应渲染数据校验副文本（找「{head}」）");
        for (y, x, text_w, t) in &panel {
            if *y > 350.0 && !t.trim().is_empty() {
                assert!(*x + *text_w <= w - 12.0, "文本 '{t}' 超出安全留白边界: x={x}, w={text_w}, max={}", w - 12.0);
            }
        }
    }

    #[test]
    fn test_98_en_layout_save_button_not_clipped() {
        for w in [1008.0, 1140.0] {
            let (mut app, ctx) = headless_app(Store::default());
            app.debug_open_panel();
            app.debug_set_layout("98");
            app.debug_set_language("en");
            drive(&mut app, &ctx, w, 900.0, 3, vec![]);
            let panel = frame_texts_pos(&ctx, &mut app, w, 900.0);
            let save_btn = panel.iter().find(|(_, _, _, t)| t.trim() == "Save");
            assert!(save_btn.is_some(), "宽度 {w} 下应渲染 Save 按钮");
            let (_, save_x, save_w, _) = save_btn.unwrap();
            assert!(*save_x + *save_w <= w - 20.0, "宽度 {w} 下 Save 按钮右侧必须留有充足呼吸留白（距离右边框 >= 20px），当前 x+w={}, max={}", *save_x + *save_w, w - 20.0);

            for (y, x, text_w, t) in &panel {
                if *y > 430.0 && !t.trim().is_empty() {
                    assert!(*x + *text_w <= w - 16.0, "宽度 {w} 下文本 '{t}' 超出安全留白边界: x={x}, w={text_w}, right={}, max={}", *x + *text_w, w - 16.0);
                }
            }
        }
    }

    #[test]
    fn hud_mode_and_apm_badge_render() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        let today = chrono::Local::now().format("%Y%m%d").to_string();

        // 产生几次动作增加 APM
        for _ in 0..10 {
            app.debug_record_apm_action(&today);
        }

        // 常规窗口下：页签行包含 APM 文本和 HUD 按钮
        drive(&mut app, &ctx, 1260.0, 900.0, 2, vec![]);
        let texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        let s = app.debug_strings();
        assert!(texts.iter().any(|t| t.contains("APM")), "页签右侧应有 APM 徽章：{texts:?}");
        assert!(texts.iter().any(|t| t.contains(s.hud_mode_btn)), "页签右侧应有 HUD 按钮：{texts:?}");

        // 切到 HUD 模式
        app.debug_toggle_hud();
        assert!(app.debug_is_hud());
        drive(&mut app, &ctx, crate::gui::HUD_W, crate::gui::HUD_H, 2, vec![]);
        let hud_texts = frame_texts(&ctx, &mut app, crate::gui::HUD_W, crate::gui::HUD_H);
        assert!(hud_texts.iter().any(|t| t.contains("APM")), "HUD 模式应显示 APM：{hud_texts:?}");
        assert!(hud_texts.iter().any(|t| t.contains("⌨")), "HUD 模式应显示键盘按键图标：{hud_texts:?}");
        assert!(hud_texts.iter().any(|t| t.contains("🖱")), "HUD 模式应显示鼠标点击图标：{hud_texts:?}");
        assert!(hud_texts.iter().any(|t| t.contains("📏")), "HUD 模式应显示距离图标：{hud_texts:?}");
        assert!(
            !hud_texts.iter().any(|t| t.contains('⤢') || t.contains('✕')),
            "HUD 胶囊条上不应再有 ✕ / ⤢ 按钮（操作都在右键设置窗口里）：{hud_texts:?}"
        );

        // 再次切换退出 HUD 模式
        app.debug_toggle_hud();
        assert!(!app.debug_is_hud());
    }

    /// 悬浮窗设置改版（需求 1/2/3/4/5）：
    /// - 主设置面板里不再有 APM/KPS 设置段（都搬进悬浮窗自己的设置窗口）
    /// - 右键悬浮窗打开**独立视口**的设置窗口（第二行不会被 340×32 裁掉）
    /// - KPS 设置窗口里有平均 KPS、没有 osu!/4K/FPS 预设按钮
    #[test]
    fn hud_settings_windows_replace_old_panel_section() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        let s = app.debug_strings();

        // 1) 主设置面板里不该再出现悬浮窗设置项
        app.debug_open_panel();
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let panel = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        assert!(
            !panel.iter().any(|t| t.contains(s.settings_apm_window)),
            "主面板不该再有「{}」：{panel:?}",
            s.settings_apm_window
        );
        assert!(
            !panel.iter().any(|t| t.contains(s.settings_kps_keys)),
            "主面板不该再有「{}」",
            s.settings_kps_keys
        );
        assert!(
            !panel.iter().any(|t| t.contains("osu!") || t.contains("4K")),
            "预设按钮应已移除：{panel:?}"
        );

        // 2) 打开 APM 悬浮窗 → 右键 → 出现 APM 设置窗口，字段齐全（含两个操作按钮）
        app.debug_toggle_hud();
        drive(&mut app, &ctx, 900.0, 600.0, 2, vec![]);
        // 离屏环境里多视口是"内嵌"渲染的（没有真窗口），悬浮窗挂在父窗口左上角、且在
        // 主界面控件**下面**，所以右键要点在「胶囊条内 + 主界面没有控件的空白处」。
        // 胶囊条宽度现在贴合内容（比旧的固定 340 窄），点位由实测宽度推算：
        // 贴右上内缘（x 内缩 12 避开内边距；y=6 在主界面页签行上方，两种语言都空）。
        // 真机上悬浮窗是自己的窗口，右键点它任意位置都会走到同一条路径。
        let (cap_w, _) = app.debug_apm_hud_size();
        assert!(cap_w > 100.0, "应先量出胶囊条宽度：{cap_w}");
        let pos = Pos2::new(cap_w - 12.0, 6.0);
        drive(&mut app, &ctx, 900.0, 600.0, 1, vec![egui::Event::PointerMoved(pos), right_click_at(pos, true)]);
        drive(&mut app, &ctx, 900.0, 600.0, 1, vec![right_click_at(pos, false)]);
        let texts = frame_texts(&ctx, &mut app, 900.0, 600.0);
        assert!(
            texts.iter().any(|t| t.contains(s.apm_cfg_title)),
            "右键应打开 APM 设置窗口：{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains(s.settings_apm_window)), "应有统计窗口项");
        assert!(texts.iter().any(|t| t == s.hud_opacity), "应有不透明度项");
        assert!(texts.iter().any(|t| t == s.hud_open_main), "应有呼出主程序按钮");
        assert!(texts.iter().any(|t| t == s.hud_reset_peak), "应有重置按钮");

        // 3) KPS 设置窗口：有平均 KPS、没有游戏预设
        app.hud_apm_show = false;
        app.hud_kps_show = true;
        app.debug_set_cfg_open(false, true);
        drive(&mut app, &ctx, 900.0, 600.0, 2, vec![]);
        let s = app.debug_strings();
        let texts = frame_texts(&ctx, &mut app, 900.0, 600.0);
        assert!(texts.iter().any(|t| t.contains(s.kps_cfg_title)), "应显示 KPS 设置窗口：{texts:?}");
        assert!(texts.iter().any(|t| t.contains(s.settings_kps_keys)), "应有监控按键项");
        assert!(texts.iter().any(|t| t == s.kps_show_avg), "应有「{}」显示项", s.kps_show_avg);
        assert!(texts.iter().any(|t| t == s.settings_kps_show_hits), "应有击打次数显示项");
        assert!(
            !texts.iter().any(|t| t.contains("osu!") || t.contains("4K") || t.contains("FPS")),
            "KPS 设置里不该再有游戏预设按钮：{texts:?}"
        );

        // 4) KPS 悬浮窗上显示平均 KPS 读数
        let hud = frame_texts(&ctx, &mut app, 900.0, 600.0);
        assert!(
            hud.iter().any(|t| t.contains(s.avg_label)),
            "KPS 悬浮窗第二行应出现「{}」：{hud:?}",
            s.avg_label
        );
    }

    /// KPS 悬浮窗的缩放 / 分行 / 显示项开关（分行由键表里的换行决定）
    #[test]
    fn kps_hud_scale_rows_and_toggles() {
        use crate::gui::kps_hud_metrics;
        let mut cfg = Config::default();
        // 键表里写换行 = 分行
        cfg.kps_keys = "A, B\nC, D".into();
        let layout = cfg.kps_key_layout();
        assert_eq!(layout.rows.len(), 2);
        let m = kps_hud_metrics(&cfg, &layout);
        assert_eq!(m.rows, 2, "两行键格：{m:?}");
        cfg.kps_keys = "A\nB\nC\nD".into();
        let m4 = kps_hud_metrics(&cfg, &cfg.kps_key_layout());
        assert_eq!(m4.rows, 4);
        assert!(m4.h > m.h, "行数变多应该更高：{} → {}", m.h, m4.h);
        assert_eq!(m4.w, m.w, "宽度由 KPS 图决定，分行不影响它");
        // 缩放：200% 明显更大
        cfg.kps_keys = "A, B".into();
        let layout = cfg.kps_key_layout();
        let m100 = kps_hud_metrics(&cfg, &layout);
        cfg.kps_scale = 200;
        let m200 = kps_hud_metrics(&cfg, &layout);
        assert!(m200.w > m100.w * 1.8 && m200.h > m100.h * 1.8, "200% 应整体放大");
        // 上限到 400%（设置里可拉到）：再放大一倍
        cfg.kps_scale = 400;
        let m400 = kps_hud_metrics(&cfg, &layout);
        assert!(m400.w > m200.w * 1.8, "400% 应比 200% 还大：{} → {}", m200.w, m400.w);
        // 图整宽、且够大；关掉它高度明显下降
        cfg.kps_scale = 100;
        let with_graph = kps_hud_metrics(&cfg, &layout);
        assert!(with_graph.graph_h > 40.0, "KPS 图应该够大：{with_graph:?}");
        assert!(
            with_graph.graph_w >= with_graph.w - 2.0 * with_graph.pad - 1.0,
            "图应该是整宽的：{with_graph:?}"
        );
        // 三栏竖排（键位 / 数据 / 图）：高度 = 内边距 + 三块 + 各一个间距
        let keys_h = with_graph.rows as f32 * with_graph.box_h
            + (with_graph.rows as f32 - 1.0) * with_graph.gap;
        let expect = with_graph.pad * 2.0
            + keys_h
            + with_graph.pad
            + with_graph.top_h
            + with_graph.pad
            + with_graph.graph_h;
        assert!(
            (with_graph.h - expect).abs() < 1.5,
            "三栏竖排高度不对：{} vs {}（{with_graph:?}）",
            with_graph.h,
            expect
        );
        assert!(with_graph.top_h > 15.0, "数据行要有高度：{with_graph:?}");
        cfg.kps_show_graph = false;
        let no_graph = kps_hud_metrics(&cfg, &layout);
        assert!(no_graph.h < with_graph.h - 40.0, "关掉 KPS 图高度应明显下降");
        // 三块全关 → 基本只剩内边距（宽度保留最小一格，避免出现负尺寸）
        cfg.kps_show_stats = false;
        cfg.kps_show_buttons = false;
        let empty = kps_hud_metrics(&cfg, &layout);
        assert!(
            empty.w <= 2.0 * empty.pad + empty.box_w + 1.0,
            "全关应该基本只剩内边距：{empty:?}"
        );
        assert!(empty.h <= 2.0 * empty.pad + 1.0, "全关应该只有内边距那么高：{empty:?}");
    }

    /// 键行对称（用户第二十四轮第 2 条）：所有缝隙（含左右两侧边距）等宽，右侧不再空一大块
    #[test]
    fn kps_hud_key_row_is_symmetric() {
        use crate::gui::{key_rows_layout, kps_hud_metrics};
        let mut cfg = Config::default();
        cfg.kps_keys = "Q, W, E, R".into();
        let layout = cfg.kps_key_layout();
        let m = kps_hud_metrics(&cfg, &layout);
        let pos = key_rows_layout(&layout.rows, m.box_w, m.graph_w);
        let r = &pos[0];
        assert_eq!(r.len(), 4, "默认 4 个键应铺成一行：{r:?}");
        assert!((r[0].1 - m.box_w).abs() < 0.01, "格宽不变：{} vs {}", r[0].1, m.box_w);
        let left = r[0].0;
        let right = m.graph_w - (r.last().unwrap().0 + r.last().unwrap().1);
        assert!((left - right).abs() < 0.05, "左右边距应相等：{left} vs {right}");
        assert!(left > 1.0, "左侧不该贴边（应与键缝同宽）：{left}");
        for w in r.windows(2) {
            let g = w[1].0 - (w[0].0 + w[0].1);
            assert!((g - left).abs() < 0.05, "键缝应与边距等宽：{g} vs {left}");
        }
    }

    /// APM 胶囊条宽度贴合内容（用户第二十五轮）：明显窄于旧的固定 340，且关项会变窄
    #[test]
    fn apm_hud_width_fits_items() {
        use crate::gui::apm_hud_measure;
        let (mut app, ctx) = headless_app(store_with_days(5));
        drive(&mut app, &ctx, 900.0, 600.0, 1, vec![]); // 先跑一帧让字体就绪
        let items: Vec<String> = vec![
            "⌨ 749".into(),
            "🖱 94".into(),
            "📏 21.1m".into(),
            "⚡ 11 APM".into(),
        ];
        let w4 = apm_hud_measure(&ctx, &items, 1.0);
        assert!(
            w4 > 150.0 && w4 < 340.0,
            "宽度应贴合内容（旧的固定值 340 会空一大块）：{w4}"
        );
        let w3 = apm_hud_measure(&ctx, &items[..3], 1.0);
        assert!(w3 < w4, "少一项应更窄：{w3} vs {w4}");
        // 缩放：200% 明显更宽（APM 缩放，用户第二十六轮）
        let w4b = apm_hud_measure(&ctx, &items, 2.0);
        assert!(w4b > w4 * 1.8, "200% 应整体放大：{w4} → {w4b}");
    }

    /// 长按：按住期间键格保持点亮（旧实现在 ~380ms 内就灭了）——按住 300ms 后仍是满亮
    #[test]
    fn kps_hud_held_key_survives_long_press() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        app.hud_kps_show = true;
        app.debug_set_cfg_open(false, false);
        app.debug_set_kps_held("Q", true);
        drive(&mut app, &ctx, 900.0, 600.0, 2, vec![]);
        // 等 300ms 再查：旧实现的点亮会在 ~380ms 内衰减到 0，这里应保持满亮
        std::thread::sleep(std::time::Duration::from_millis(300));
        drive(&mut app, &ctx, 900.0, 600.0, 1, vec![]);
        let (held, glow) = app.debug_kps_key_state("Q");
        assert!(held, "长按 300ms 后应仍处于按住状态");
        assert!(glow >= 0.999, "按住期间应保持满亮：{glow}");
        // 松开后转为淡出（刚开始仍是亮的）
        app.debug_set_kps_held("Q", false);
        let (held, glow) = app.debug_kps_key_state("Q");
        assert!(!held, "松开后不应再是按住状态");
        assert!(glow > 0.9, "刚松开仍在亮：{glow}");
    }

    /// 单键 KPS 与 KPS 图都画在悬浮窗上（离屏帧里能找到对应文本）
    #[test]
    fn kps_hud_shows_per_key_kps_and_graph() {
        let (mut app, ctx) = headless_app(store_with_days(5));
        let today = chrono::Local::now().format("%Y%m%d").to_string();
        app.hud_kps_show = true;
        app.debug_set_cfg_open(false, false);
        // 喂 13 次击键：硬算 + 1000ms 窗口 → 总 KPS 与单键 KPS 都是 13
        // （默认键位是 Q/W/E/R，喂第一个 Q；用 13 是因为两位数正好能验"数字与标签不挤"）
        for _ in 0..13 {
            app.debug_record_kps_key(&today, "Q");
        }
        drive(&mut app, &ctx, 900.0, 600.0, 2, vec![]);
        let s = app.debug_strings();
        let texts = frame_texts(&ctx, &mut app, 900.0, 600.0);
        assert!(texts.iter().any(|t| t.contains(s.kps_label)), "应显示 KPS 读数：{texts:?}");
        assert!(
            texts.iter().any(|t| t == "13 · 13"),
            "键格第二行应是「计数 · 该键 KPS」= 13 · 13：{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains(s.kps_max_label)), "数据行应有 Max：{texts:?}");
        // 两位数时数字与 "KPS" 标签不能挤在一起：标签起点要在数字右边缘之后
        let pos = frame_texts_pos(&ctx, &mut app, 900.0, 600.0);
        let num = pos
            .iter()
            .find(|(_, _, _, t)| t == "13")
            .expect("应有两根位的当前 KPS 数字");
        let unit_label = pos
            .iter()
            .find(|(_, _, _, t)| t == s.kps_label)
            .expect("应有 KPS 标签");
        assert!(
            unit_label.1 >= num.1 + num.2 - 0.5,
            "KPS 标签不该压在数字上：数字 x={:.0} w={:.0}，标签 x={:.0}",
            num.1,
            num.2,
            unit_label.1
        );
    }

    /// 生成 README 配图（默认 ignore；用 --ignored 跑）
    /// 环境变量：KMCOUNTER_SHOT_STATS 指定演示数据；KMCOUNTER_SHOT_DIR 指定输出目录
    /// 各种界面状态通过 debug 入口配置（不设进程级环境变量，避免与并行测试互相串）
    #[test]
    #[ignore]
    fn render_readme_shots() {
        let stats = std::env::var("KMCOUNTER_SHOT_STATS").expect("需要 KMCOUNTER_SHOT_STATS 指向演示 stats.json");
        let dir = std::env::var("KMCOUNTER_SHOT_DIR").unwrap_or_else(|_| "/tmp/kmc-softshot".into());
        std::fs::create_dir_all(&dir).unwrap();
        let (cfg, _) = Config::load(&Path::new(&stats).with_file_name("config.toml"));

        // 点选按键用真实高频键（演示数据里次数最多的三个），出图更直观
        let top3: Vec<usize> = {
            let store = Store::load(Path::new(&stats));
            let day = store.day(&crate::stats::today_string()).cloned().unwrap_or_default();
            let mut v: Vec<(usize, u64)> = (0..crate::keys::KEYS.len()).map(|i| (i, day.key_count(i))).collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            v.iter().take(3).map(|(i, _)| *i).collect()
        };
        type Setup = Box<dyn FnOnce(&mut App)>;
        let shots: Vec<(&str, Setup)> = vec![
            ("shot-heatmap", Box::new(|_| {})),
            ("shot-expand", Box::new(|a: &mut App| a.debug_open_panel())),
            ("shot-hour", Box::new(|a: &mut App| a.debug_set_hour(Some(3)))),
            (
                "shot-hour-panel",
                Box::new(|a: &mut App| {
                    a.debug_open_panel();
                    a.debug_set_hour(Some(3));
                }),
            ),
            (
                "shot-hour-today",
                Box::new(|a: &mut App| {
                    a.debug_set_hour(Some(3));
                    a.debug_set_view_idx(1);
                    a.debug_open_panel();
                }),
            ),
            (
                "shot-select",
                Box::new(move |a: &mut App| {
                    a.debug_set_select(&top3);
                }),
            ),
            ("shot-calendar", Box::new(|a: &mut App| a.debug_open_calendar())),
            ("shot-trend", Box::new(|a: &mut App| a.debug_set_trend_page())),
            (
                "shot-trend-panel",
                Box::new(|a: &mut App| {
                    a.debug_set_trend_page();
                    a.debug_open_panel();
                }),
            ),
            (
                "shot-trend-hour",
                Box::new(|a: &mut App| {
                    a.debug_set_trend_page();
                    a.debug_set_granularity(crate::trend::Granularity::Hourly);
                }),
            ),
            ("shot-rank", Box::new(|a: &mut App| a.debug_open_rank_page())),
        ];
        for (name, setup) in shots {
            let store = Store::load(Path::new(&stats));
            let out = format!("{dir}/{name}");
            let dir_of_stats = Path::new(&stats).parent().unwrap_or(Path::new("."));
            let width: f32 = std::env::var("KMCOUNTER_SHOT_W").ok().and_then(|v| v.parse().ok()).unwrap_or(1260.0);
            let made = render(store, cfg.clone(), dir_of_stats, &out, width, 1.25, setup).unwrap();
            for s in made {
                println!("[softshot] {name} → {} ({}x{})", s.ppm.display(), s.w, s.h);
            }
        }

        // 英文界面（配置文件里 language = "en"）：展示设置里的语言选项
        {
            let mut cfg_en = cfg.clone();
            cfg_en.language = "en".into();
            let store = Store::load(Path::new(&stats));
            let out = format!("{dir}/shot-settings-en");
            let dir_of_stats = Path::new(&stats).parent().unwrap_or(Path::new("."));
            let setup: Setup = Box::new(|a: &mut App| a.debug_open_panel());
            for s in render(store, cfg_en, dir_of_stats, &out, 1260.0, 1.25, setup).unwrap() {
                println!("[softshot] settings-en → {} ({}x{})", s.ppm.display(), s.w, s.h);
            }
        }
    }

    /// KPS 悬浮窗特写截图（默认 ignore）：视觉抽查键格对称排布与「冷热」配色。
    /// 运行：`KMCOUNTER_HUD_SHOT_DIR=/tmp/kmc-hud cargo test --release --features softshot render_kps_hud_shot -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn render_kps_hud_shot() {
        let dir = std::env::var("KMCOUNTER_HUD_SHOT_DIR").unwrap_or_else(|_| "/tmp/kmc-hud-shot".into());
        std::fs::create_dir_all(&dir).unwrap();
        // 这个场景顺带把分组 KPS 也打开：分组行现在是数据胶囊的第二行，
        // 得有图才看得出它没压到下面的 KPS 图。
        let mut boot = Config::default();
        // README 的并排表格里 104 键全景缩到一行宽会把字糊成一片，
        // 所以主图仍是 4 键特写，全景另出一张 kps-hud-full（见本函数末尾）。
        boot.kps_keys = "Q, W, E, R".into();
        boot.kps_key_count = 4;
        boot.kps_show_groups = true;
        boot.kps_groups = "左手=A,S,D,F\n右手=J,K,L".to_string();
        let (mut app, ctx) = headless_app_with_cfg(store_with_days(5), boot);
        let today = chrono::Local::now().format("%Y%m%d").to_string();
        app.hud_kps_show = true;
        app.debug_set_cfg_open(false, false);
        // capture 的循环跑的是**真实时间**（软光栅化每帧几十到几百毫秒），所以场景必须
        // **每帧重建一次**：不重建的话雨滴早飘出雨区（block/both 一片空白），
        // 而重复喂击键又会让 KPS 时间轴越叠越高（踩过：KPS 虚高到 112、最新一根柱顶满）。
        // 顺序固定：清空 → 键格基础打点 → 图的历史柱 → 键雨的击键。
        let today_feed = today.clone();
        // 多个场景闭包各持一份，避免 move 之后互相抢所有权
        let today_rows = today.clone();
        let feed_scene = move |app: &mut App| {
            app.debug_reset_kps();
            // 键格的冷热（Q 最热 → 青绿边框）
            for _ in 0..9 {
                app.debug_record_kps_key(&today_feed, "Q");
            }
            for _ in 0..3 {
                app.debug_record_kps_key(&today_feed, "W");
            }
            app.debug_record_kps_key(&today_feed, "E");
            // 图的历史柱：300 秒跨度，从「稀疏」渐强到「密集」再回落，
            // 「只开图」的那张才看得出柱形（图是现算的，没有历史就真没有柱子）。
            // 时间片 ≈ 2.48 秒/根（与 GUI 的 bars 同量级），115 根 ≈ 285 秒，留在 300 秒窗口内。
            // 只动图的时间轴（debug_push_kps_hist），不碰键格次数与单键 KPS。
            let period_ms = 2_480.0_f64;
            for i in 0..115u64 {
                let frac = i as f64 / 114.0;
                // 中段最密、两端稀疏：像一段练习里的「热身 → 高潮 → 收尾」
                let swell = 1.0 - (frac * 2.0 - 0.72).abs().min(1.0);
                let jitter = ((i.wrapping_mul(2_654_435_761) >> 11) % 100) as f64 / 100.0;
                let n = (1.0 + swell * 15.0 * (0.55 + 0.75 * jitter)).round() as u64;
                for k in 0..n {
                    let base = (114 - i) as f64 * period_ms;
                    let age = (base + k as f64 * period_ms / (n as f64 + 1.0)) as u64;
                    app.debug_push_kps_hist(age);
                }
            }
            // 键雨喂**按压区间**：(按下距今 ms, 松开距今 ms)。None = 还按着。
            // 速度 1200ms/轨道（96px ≈ 80px/s），跑完一条轨道 1.2 秒。
            // 场景覆盖三种形态：
            //   Q 按住 3 秒仍不松 —— 前沿早已出顶，整条轨道被「已发射」的块铺满；
            //   W 长按 1.4 秒、0.3 秒前松手 —— 长度定格，整串继续上飘（就是「松手不消失」）；
            //   E 短击 0.1 秒、0.15 秒前松手 —— 一小段串在半空上飘。
            for (key, start, end) in [
                ("Q", 3000u64, None),
                ("W", 1400, Some(300)),
                ("E", 250, Some(150)),
            ] {
                app.debug_push_hold(key, start, end);
            }
        };

        // —— 截图助手：离屏跑几帧 → 把「悬浮窗前缀」挪到最后（主窗口先画）→ 光栅化到 PPM ——
        let dir_for_cap = dir.clone();
        // **两张截图共用一张纹理表**：egui 只在纹理「首用」时发全量图集，
        // 之后都是增量补丁 —— 每张截图各开一张新表的话，第二张会丢掉字体图集，
        // 字形全变成实心色块（踩过：APM 截图就是这么变成一片白条的）。
        let mut shot_textures: HashMap<TextureId, Tex> = HashMap::new();
        // 每张图都裁到悬浮窗自己的尺寸：清屏色取面板底色，圆角处不会露浅灰。
        let hud_spec = |app: &App| app.debug_hud_shot_spec();
        let capture = move |app: &mut App,
                            ctx: &egui::Context,
                            textures: &mut HashMap<TextureId, Tex>,
                            name: &str,
                            animate: bool,
                            feed: &dyn Fn(&mut App),
                            under: bool,
                            hud_spec: &dyn Fn(&App) -> ((f32, f32), Color32)|
              -> PathBuf {
            // 先按当前状态重建一遍，保证这张图不是上一张留下的现场
            feed(app);
            let ppp = 2.0;
            ctx.set_pixels_per_point(ppp);
            // 一帧探测：悬浮窗的「贴合内容」尺寸要实测文字宽度，跑过一帧才拿得到。
            // 先按整块画布跑，读出目标尺寸再按它重建 —— 否则画布四周会留一大圈清屏灰
            //（直接进 README 很难看），APM 的垂直居中也会偏到画布正中间。
            let probe = |app: &mut App, textures: &mut HashMap<TextureId, Tex>, w: f32, h: f32| {
                let mut raw = egui::RawInput::default();
                raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h)));
                raw.time = Some(next_time());
                let out = ctx.run(raw, |ctx| app.draw(ctx));
                apply_textures(textures, &out.textures_delta);
                out.shapes
            };
            let _ = probe(app, textures, 620.0, 420.0);
            let ((tw, th), clear) = hud_spec(app);
            // 面板描边（rounding 6.0 + stroke 1.0）压在边界上，留 2px 免得被裁掉一圈。
            let (w, h, clear) = if tw > 0.0 && th > 0.0 {
                (tw + 2.0, th + 2.0, clear)
            } else {
                (620.0, 420.0, crate::gui::BG)
            };
            let mut last_shapes = None;
            for _ in 0..4 {
                if animate {
                    feed(app);
                }
                last_shapes = Some(probe(app, textures, w, h));
            }
            let shapes = last_shapes.unwrap_or_default();
            // 绘制顺序：悬浮窗视口在主窗口**之前**画（主窗口随后会把它整个盖住）。
            // 找主窗口的第一笔（铺满屏幕的浅色面板底），把「悬浮窗前缀」挪到最后再画。
            let mut cut = shapes.len();
            for (i, cs) in shapes.iter().enumerate() {
                if let egui::Shape::Rect(r) = &cs.shape {
                    let f = r.fill;
                    if r.rect.width() > w * 0.8
                        && r.rect.height() > h * 0.8
                        && f.a() == 255
                        && f.r() >= 220
                        && f.g() >= 220
                        && f.b() >= 220
                    {
                        cut = i;
                        break;
                    }
                }
            }
            println!("[softshot] {name}：主窗口起点 = {cut}（共 {} 图元）", shapes.len());
            // under=true：主窗口先画、悬浮窗后画（浮在上面，能看出它叠在界面上的样子）。
            // under=false：只画悬浮窗那段前缀，主窗口整块丢掉 —— 特写图才干净。
            let mut ordered: Vec<egui::epaint::ClippedShape> = Vec::with_capacity(shapes.len());
            if under {
                ordered.extend(shapes[cut..].iter().cloned());
                ordered.extend(shapes[..cut].iter().cloned());
            } else {
                ordered.extend(shapes[..cut].iter().cloned());
            }
            let prims = ctx.tessellate(ordered, ppp);
            let mut canvas = Canvas::new((w * ppp) as usize, (h * ppp) as usize, clear);
            for prim in &prims {
                if let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive {
                    let tex = mesh.texture_id;
                    draw_mesh(&mut canvas, textures.get(&tex), mesh, prim.clip_rect, ppp);
                }
            }
            let ppm = PathBuf::from(format!("{dir_for_cap}/{name}.ppm"));
            canvas.save_ppm(&ppm).unwrap();
            println!("[softshot] {name} → {} ({}x{})", ppm.display(), canvas.w, canvas.h);
            ppm
        };

        // —— 三种组合：图/雨 各自独立开关（产品的差异点，必须每种都看得见）——
        // 1) 只有图（等价 osu-kps 的观感）
        app.debug_set_kps_rain(false, true, 1200);
        let p1 = capture(&mut app, &ctx, &mut shot_textures, "kps-hud", false, &feed_scene, false, &hud_spec);
        assert!(p1.exists());

        // 2) 只有雨（等价 JipperKeyViewer 的观感）
        app.debug_set_kps_rain(true, false, 1200);
        let p2 = capture(&mut app, &ctx, &mut shot_textures, "kps-rain-trail", true, &feed_scene, false, &hud_spec);
        assert!(p2.exists());

        // 3) 图 + 雨同开（本项目的组合）
        app.debug_set_kps_rain(true, true, 1200);
        let p4 = capture(&mut app, &ctx, &mut shot_textures, "kps-rain-both", true, &feed_scene, false, &hud_spec);
        assert!(p4.exists());

        // 4) 四排键同时按：验证「第一排保持原宽、第 2 排起逐排变窄变淡、第 3 排起换色相」
        //    —— 用户报的 bug 是两排同列同时按时第一排的雨被挤窄；这里四排每次都按满，
        //    第一排 Q/W/E 必须保持原宽原色，后三排依次变窄、变淡、换色。
        app.debug_set_kps_keys("Q, W, E\nA, S, D\nZ, X, C\nT, Y, U");
        {
            let feed_rows = move |app: &mut App| {
                app.debug_reset_kps();
                for (a, b, c, d) in [("Q", "A", "Z", "T"), ("W", "S", "X", "Y"), ("E", "D", "C", "U")]
                {
                    for k in [a, b, c, d] {
                        app.debug_record_kps_key(&today_rows, k);
                    }
                }
                // 四排同列同时按住，看宽度 / 不透明度 / 色相是否逐排递进
                for (key, start, end) in [
                    ("Q", 3000u64, None),
                    ("A", 3000, None),
                    ("Z", 3000, None),
                    ("T", 3000, None),
                    ("W", 2000, Some(600)),
                    ("S", 2000, Some(600)),
                    ("X", 2000, Some(600)),
                    ("Y", 2000, Some(600)),
                    ("E", 900, Some(400)),
                    ("D", 900, Some(400)),
                    ("C", 900, Some(400)),
                    ("U", 900, Some(400)),
                ] {
                    app.debug_push_hold(key, start, end);
                }
            };
            let p5 = capture(
                &mut app,
                &ctx,
                &mut shot_textures,
                "kps-rain-rows",
                true,
                &feed_rows,
                false,
                &hud_spec,
            );
            assert!(p5.exists());
        }
        app.debug_set_kps_keys("Q, W, E, R");

        // 5) 104 键全景：用户看到的真实默认外观（键雨 + KPS 图同开）。
        //    与上面几张不并排，README 里单独占一行，宽度不受表格挤压。
        app.debug_set_kps_keys(crate::config::DEFAULT_KPS_KEYS_104);
        app.debug_set_kps_rain(true, true, 1200);
        let p6 = capture(
            &mut app,
            &ctx,
            &mut shot_textures,
            "kps-hud-full",
            true,
            &feed_scene,
            false,
            &hud_spec,
        );
        assert!(p6.exists());

        // —— 再拍一张 APM 胶囊条特写（宽度贴合内容）——
        app.hud_kps_show = false;
        app.hud_apm_show = true;
        app.debug_set_cfg_open(false, false);
        for _ in 0..30 {
            app.debug_record_apm_action(&today);
        }
        let apm_ppm = capture(&mut app, &ctx, &mut shot_textures, "apm-hud", false, &feed_scene, false, &hud_spec);
        assert!(apm_ppm.exists());
    }

    /// KPS 设置窗口的离屏截图。
    /// 存在意义只有一个：**把「下拉框 / 数值框的文字看不看得清」变成可量化的像素指标**
    /// （白字画在浅色主题的按钮底上＝几乎不可见，这个坑踩过两次）。
    #[test]
    #[ignore]
    fn render_kps_settings_shot() {
        let dir = std::env::var("KMCOUNTER_HUD_SHOT_DIR").unwrap_or_else(|_| "/tmp/kmc-hud-shot".into());
        std::fs::create_dir_all(&dir).unwrap();
        // 把键雨打开：设置窗里的「键雨宽度 / 速度 / 高度 / 不透明度 / 颜色」整组都出现，
        // 才算把「下拉框、数值框、颜色按钮的文字看不看得清」一起覆盖到。
        let mut cfg = Config::default();
        cfg.kps_show_rain = true;
        let (mut app, ctx) = headless_app_with_cfg(store_with_days(5), cfg);
        app.hud_kps_show = false;
        app.debug_set_cfg_open(false, true);
        let s: &'static crate::lang::Strings = crate::lang::strings(crate::lang::Lang::En);
        let ppp = 2.0;
        ctx.set_pixels_per_point(ppp);
        // 画布必须等于设置窗的真实内高（430x588）：分四组后内容变高，
        // 仍按旧的 486 渲染会把底栏（打开主程序 / 显示悬浮窗 / 重置）整条截掉。
        let (w, h) = (430.0_f32, 620.0_f32);
        let mut textures: HashMap<TextureId, Tex> = HashMap::new();
        let mut last = Vec::new();
        for _ in 0..4 {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h)));
            raw.time = Some(next_time());
            let out = ctx.run(raw, |ctx| app.show_kps_settings(ctx, s));
            apply_textures(&mut textures, &out.textures_delta);
            last = out.shapes;
        }
        println!("[softshot] kps-settings：{} 图元", last.len());
        let prims = ctx.tessellate(last, ppp);
        let mut canvas = Canvas::new(
            (w * ppp) as usize,
            (h * ppp) as usize,
            Color32::from_rgb(0x14, 0x16, 0x1C),
        );
        for prim in &prims {
            if let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive {
                let tex = mesh.texture_id;
                draw_mesh(&mut canvas, textures.get(&tex), mesh, prim.clip_rect, ppp);
            }
        }
        let ppm = std::path::PathBuf::from(&dir).join("kps-settings.ppm");
        canvas.save_ppm(&ppm).unwrap();
        println!("[softshot] → {} ({}x{})", ppm.display(), canvas.w, canvas.h);
    }

    #[test]
    fn parked_skips_heavy_ui_and_defers_snapshot_until_unparked() {
        let (mut app, ctx) = headless_app(store_with_days(3));
        app.hud_apm_show = false;
        app.hud_kps_show = false;
        drive(&mut app, &ctx, 1260.0, 900.0, 3, vec![]);
        let visible_texts = frame_texts(&ctx, &mut app, 1260.0, 900.0);
        assert!(!visible_texts.is_empty(), "正常显示时应绘制主界面文案");
        assert_eq!(
            app.next_root_repaint_interval(&ctx, false),
            std::time::Duration::from_millis(500)
        );

        // 停放（收起到托盘）：不画重界面、空闲刷新间隔拉长到 60s
        app.debug_set_ui_hidden(true);
        drive(&mut app, &ctx, 32.0, 32.0, 2, vec![]);
        let parked_texts = frame_texts(&ctx, &mut app, 32.0, 32.0);
        assert!(parked_texts.is_empty(), "停放期间不应绘制主界面文案：{parked_texts:?}");
        assert_eq!(
            app.next_root_repaint_interval(&ctx, true),
            std::time::Duration::from_secs(60)
        );

        // 停放期间有新输入写入 Store：不克隆整份 Store
        let shared = app.debug_shared();
        let today = crate::stats::today_string();
        shared.store.lock().bump_key(&today, 10, 5);
        shared.bump_store_rev();
        drive(&mut app, &ctx, 32.0, 32.0, 2, vec![]);
        let (snap_rev, live_rev) = app.debug_snap_revs();
        assert_ne!(snap_rev, live_rev, "停放期间不应克隆 Store 快照");

        // 呼出（解除停放）：立即补齐最新快照并恢复绘制
        app.debug_set_ui_hidden(false);
        drive(&mut app, &ctx, 1260.0, 900.0, 1, vec![]);
        let (snap_rev2, live_rev2) = app.debug_snap_revs();
        assert_eq!(snap_rev2, live_rev2, "解除停放那一帧应立即同步最新 Store");
        assert!(!frame_texts(&ctx, &mut app, 1260.0, 900.0).is_empty());
    }
}
