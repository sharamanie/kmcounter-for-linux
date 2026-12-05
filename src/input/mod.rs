//! 输入捕获层。生产者（平台钩子/evdev）把原始事件发给 applier 线程，
//! applier 统一写入共享统计（加锁、跨夜滚动）。

#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod linux;

use crate::stats::{MouseEv, Shared};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

#[derive(Debug)]
pub enum InEvent {
    /// 布局内按键（索引）
    Key(usize),
    /// 布局外按键
    KeyOther(String),
    Mouse(MouseEv),
    /// 按住 / 松开（悬浮窗「长按保持点亮」用；只更新状态，不计次、不落盘）
    Hold { name: String, down: bool },
}

/// 启动 applier 线程，返回生产者用的发送端
pub fn spawn_applier(shared: Arc<Shared>) -> Sender<InEvent> {
    let (tx, rx): (Sender<InEvent>, Receiver<InEvent>) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("kmcounter-applier".into())
        .spawn(move || {
            while let Ok(ev) = rx.recv() {
                // 纯鼠标移动/滚轮不影响 KPS 键雨或按键发光，绝不抢着唤醒渲染线程
                let affects_kps = matches!(
                    &ev,
                    InEvent::Hold { .. }
                        | InEvent::Key(_)
                        | InEvent::KeyOther(_)
                        | InEvent::Mouse(
                            MouseEv::LeftUp
                                | MouseEv::RightUp
                                | MouseEv::MiddleUp
                                | MouseEv::XUp
                        )
                );
                shared.wake_for_input(affects_kps);
                // 「按住 / 松开」：只更新悬浮窗的长按点亮状态 —— 不计次、不落盘、不触发跨夜滚动
                if let InEvent::Hold { name, down } = &ev {
                    shared.kps.lock().set_held(name, *down);
                    continue;
                }
                shared.rollover_if_needed();
                let date = shared.today.lock().clone();
                let hour = shared.current_hour();
                let (is_action, kps_name) = match &ev {
                    // Hold 已在上面拦截（这里只为穷尽性，不会执行）
                    InEvent::Hold { .. } => (false, None),
                    InEvent::Key(idx) => {
                        let name = crate::keys::KEYS.get(*idx).map(|k| k.name).unwrap_or("");
                        (true, Some(name.to_string()))
                    }
                    InEvent::KeyOther(id) => (true, Some(id.clone())),
                    InEvent::Mouse(m) => match m {
                        MouseEv::LeftUp => (true, Some("M1".into())),
                        MouseEv::RightUp => (true, Some("M2".into())),
                        MouseEv::MiddleUp => (true, Some("M3".into())),
                        MouseEv::XUp => (true, Some("M4".into())),
                        _ => (false, None),
                    },
                };
                // 「设置键位」捕获模式：把每个动作的键名按顺序记下来（GUI 侧读取，最多留 26 个）
                if is_action
                    && shared
                        .kps_capture_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    if let Some(name) = kps_name.as_ref() {
                        let mut buf = shared.kps_capture_buf.lock();
                        if buf.len() < 26 {
                            buf.push(name.clone());
                        }
                    }
                }
                let mut store = shared.store.lock();
                match ev {
                    InEvent::Key(idx) => store.bump_key(&date, hour, idx),
                    InEvent::KeyOther(id) => store.bump_other_key(&date, hour, &id),
                    InEvent::Mouse(m) => store.bump_mouse(&date, hour, &m),
                    // Hold 在上面已 continue（这里只为穷尽性，不会执行）
                    InEvent::Hold { .. } => {}
                }
                if is_action {
                    let apm_w = shared.apm_window_secs.load(std::sync::atomic::Ordering::Relaxed);
                    let (_, peak) = shared.apm.lock().record(&date, apm_w);
                    let kps_w = shared.kps_window_ms.load(std::sync::atomic::Ordering::Relaxed);
                    shared.kps.lock().record(&date, kps_name.as_deref().unwrap_or(""), kps_w);
                    if let Some(day) = store.days.get_mut(&date) {
                        if peak > day.peak_apm {
                            day.peak_apm = peak;
                        }
                    }
                }
                drop(store);
                shared.bump_store_rev();
                shared.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
        .expect("无法启动 applier 线程");
    tx
}

/// 启动平台输入捕获
pub fn start(shared: Arc<Shared>) {
    #[cfg(windows)]
    windows::start(shared);
    #[cfg(target_os = "linux")]
    linux::start(shared);
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        shared.set_input_status(false, "此平台暂不支持输入捕获".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::Store;
    use std::time::Duration;

    /// 端到端：事件经 applier 落库时同时写进“该小时”桶与总计分时桶
    #[test]
    fn applier_writes_hour_buckets() {
        let shared = Shared::new(Store::default(), 0, 0);
        let tx = spawn_applier(shared.clone());
        tx.send(InEvent::Key(5)).unwrap();
        tx.send(InEvent::Mouse(MouseEv::MovePx(10.0))).unwrap();
        drop(tx); // 关闭通道，applier 处理完剩余事件后退出

        for _ in 0..100 {
            if shared.store.lock().total.mouse.move_px >= 10.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let store = shared.store.lock();
        let today = shared.today.lock().clone();
        let hour = shared.current_hour();
        assert_eq!(store.day(&today).expect("应有今日数据").key_count(5), 1);
        assert_eq!(store.hour(&today, hour).expect("应有该小时数据").key_count(5), 1);
        assert_eq!(store.hour(&today, hour).unwrap().mouse.move_px, 10.0);
        assert_eq!(store.total.hour(hour).expect("总计也应有分时").keystrokes, 1);
        // 只有一个小时桶有数据，其它小时不应凭空建桶
        assert_eq!(store.day(&today).unwrap().hours.len(), 1);
    }

    /// 「按住 / 松开」事件只更新悬浮窗状态：能查到按住，且不产生任何计数
    #[test]
    fn hold_event_updates_held_without_counting() {
        let shared = Shared::new(Store::default(), 0, 0);
        let tx = spawn_applier(shared.clone());
        tx.send(InEvent::Hold { name: "Q".into(), down: true }).unwrap();
        for _ in 0..100 {
            if shared.kps.lock().query_keys(&["Q".into()], 1000)[0].held {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(shared.kps.lock().query_keys(&["Q".into()], 1000)[0].held, "应按住中");
        tx.send(InEvent::Hold { name: "Q".into(), down: false }).unwrap();
        for _ in 0..100 {
            if !shared.kps.lock().query_keys(&["Q".into()], 1000)[0].held {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!shared.kps.lock().query_keys(&["Q".into()], 1000)[0].held, "应已松开");
        // 计数不受影响：Hold 不写任何统计
        let store = shared.store.lock();
        let today = shared.today.lock().clone();
        let total = store.day(&today).map(|d| d.keystrokes).unwrap_or(0);
        assert_eq!(total, 0, "Hold 不该产生击键计数");
        drop(store);
        drop(tx);
    }
}
