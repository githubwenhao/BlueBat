//! “最后连接的设备”选择器（纯逻辑，便于单测）。
//!
//! 没有单一 Windows API 能精确告诉你“现在已连接的设备谁最后连上来”。
//! 因此采用组合规则：
//!   1. 首次启动：有上次保存的选择（本程序上次运行期间观察到的最后连接）就沿用；
//!      否则用 `DEVPKEY_Bluetooth_LastConnectedTime` 最大的在线设备；
//!   2. 运行期间：每次轮询比较在线集合。谁新出现（prev → now），谁就是刚刚连上来的；
//!      同时记录它成为最新；
//!   3. 选中的设备断开：回退到当前在线设备里“最近一次被观察到连上”的那台；没有就空。
//!
//! 注意：这里只处理已经过滤为“在线 + 电量可读”的设备列表。

use std::collections::{HashMap, HashSet};

use crate::battery::BatteryDevice;

pub struct Tracker {
    initialized: bool,
    previous: HashSet<String>,
    observed_order: HashMap<String, u64>,
    sequence: u64,
    selected: Option<String>,
    saved: Option<String>,
}

impl Tracker {
    pub fn new(saved: Option<String>) -> Self {
        Self {
            initialized: false,
            previous: HashSet::new(),
            observed_order: HashMap::new(),
            sequence: 0,
            selected: None,
            saved,
        }
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    fn bump(&mut self, addr: &str) {
        self.sequence += 1;
        self.observed_order.insert(addr.to_string(), self.sequence);
    }

    /// 传入本次扫到的在线可读设备，返回应当显示在托盘里的设备地址。
    pub fn update(&mut self, devices: &[BatteryDevice]) -> Option<String> {
        let current: HashSet<String> = devices.iter().map(|d| d.address.clone()).collect();

        if !self.initialized {
            self.initialized = true;
            // 用 Windows 的 last-connected 字段给它们排一个“初始观察顺序”。
            let mut initial: Vec<&BatteryDevice> = devices.iter().collect();
            initial.sort_by(|a, b| {
                a.last_connected_filetime
                    .unwrap_or(0)
                    .cmp(&b.last_connected_filetime.unwrap_or(0))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    .then_with(|| a.address.cmp(&b.address))
            });
            for d in initial {
                self.bump(&d.address);
            }

            let saved = self.saved.take().filter(|a| current.contains(a));
            let by_time = devices
                .iter()
                .filter(|d| d.last_connected_filetime.is_some())
                .max_by_key(|d| d.last_connected_filetime.unwrap_or(0))
                .map(|d| d.address.clone());
            let by_order = self
                .observed_order
                .iter()
                .max_by_key(|(_, seq)| **seq)
                .map(|(a, _)| a.clone());
            self.selected = saved.or(by_time).or(by_order);
        } else {
            let mut newly: Vec<&BatteryDevice> = devices
                .iter()
                .filter(|d| !self.previous.contains(&d.address))
                .collect();
            if !newly.is_empty() {
                // 一次心跳看到多台“同时新连上”时，按系统时间戳排在最后的算最后。
                newly.sort_by(|a, b| {
                    a.last_connected_filetime
                        .unwrap_or(0)
                        .cmp(&b.last_connected_filetime.unwrap_or(0))
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                for d in newly {
                    self.bump(&d.address);
                    self.selected = Some(d.address.clone());
                }
            } else {
                let still_here = self.selected.as_ref().is_some_and(|a| current.contains(a));
                if !still_here {
                    self.selected = self
                        .observed_order
                        .iter()
                        .filter(|(addr, _)| current.contains(*addr))
                        .max_by_key(|(_, seq)| **seq)
                        .map(|(addr, _)| addr.clone());
                }
            }

            // 如果之前一个都没有，现在有设备了，也把它当最新。
            if self.selected.is_none() && !current.is_empty() {
                self.selected = devices
                    .iter()
                    .max_by_key(|d| {
                        (
                            d.last_connected_filetime.unwrap_or(0),
                            self.observed_order.get(&d.address).copied().unwrap_or(0),
                        )
                    })
                    .map(|d| d.address.clone());
            }
        }

        self.previous = current;
        self.selected.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(addr: &str, name: &str, pct: u8, last: Option<u64>) -> BatteryDevice {
        BatteryDevice {
            address: addr.into(),
            name: name.into(),
            percent: pct,
            last_connected_filetime: last,
            kind: crate::battery::DeviceKind::Other,
        }
    }

    #[test]
    fn first_run_uses_latest_last_connected_time() {
        let a = dev("AAAA", "A", 80, None);
        let b = dev("BBBB", "B", 90, Some(200));
        let mut t = Tracker::new(None);
        assert_eq!(t.update(&[a, b]).as_deref(), Some("BBBB"));
    }

    #[test]
    fn new_connection_becomes_default() {
        let a = dev("AAAA", "A", 80, None);
        let b = dev("BBBB", "B", 90, Some(200));
        let c = dev("CCCC", "C", 55, None);
        let mut t = Tracker::new(None);
        assert_eq!(t.update(&[a.clone(), b.clone()]).as_deref(), Some("BBBB"));
        assert_eq!(t.update(&[a.clone(), b.clone()]).as_deref(), Some("BBBB"));
        assert_eq!(t.update(&[a, b, c]).as_deref(), Some("CCCC"));
    }

    #[test]
    fn disconnect_falls_back_to_previous_online_device() {
        let a = dev("AAAA", "A", 80, None);
        let b = dev("BBBB", "B", 90, Some(200));
        let c = dev("CCCC", "C", 55, None);
        let mut t = Tracker::new(None);
        t.update(&[a.clone(), b.clone()]);
        t.update(&[a.clone(), b.clone(), c.clone()]);
        // C 断开后应回到在它之前最后连接的那台 B；再断开 B 才轮到 A。
        assert_eq!(t.update(&[a.clone(), b]).as_deref(), Some("BBBB"));
        assert_eq!(t.update(&[a]).as_deref(), Some("AAAA"));
        assert_eq!(t.update(&[]).as_deref(), None);
    }

    #[test]
    fn saved_choice_wins_on_first_poll_when_still_connected() {
        let a = dev("AAAA", "A", 80, Some(100));
        let b = dev("BBBB", "B", 90, Some(200));
        let mut t = Tracker::new(Some("AAAA".into()));
        assert_eq!(t.update(&[a, b]).as_deref(), Some("AAAA"));
    }
}
