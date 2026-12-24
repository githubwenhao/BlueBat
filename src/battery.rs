//! Windows 蓝牙电量读取。
//!
//! 数据来源分两层，各自只做一件明确的事：
//!
//! 1. **电量**：PnP 设备属性 `DEVPKEY_Bluetooth_Battery`
//!    (`{104EA319-6EE2-4701-BD47-8DDBF425BBE5}` 的 PID 2)。
//!    Windows 设置里蓝牙设备旁显示的电量就是这个数值。用 SetupAPI 在内存里
//!    枚举，只读、无管理员权限要求、无需保持后台 PowerShell 进程。
//! 2. **是否在线**：WinRT `BluetoothDevice` / `BluetoothLEDevice` 的
//!    “Connected” AQS 选择器。PnP 属性对已配对但未连接的设备也可能保留上次
//!    缓存值，不能只凭属性存在就展示。
//!
//! 只有“当前在线且电量可读”的节点才会进入界面快照。

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;

use windows::core::{GUID, PCWSTR};
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
    HDEVINFO, SP_DEVINFO_DATA,
};
use windows::Win32::Devices::Properties::{
    DEVPROPKEY, DEVPROPTYPE, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_FILETIME, DEVPROP_TYPE_GUID,
    DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST, DEVPROP_TYPE_UINT32,
};

// ---- DEVPROPKEY 定义（按 Windows SDK devpkey.h 的原始 GUID/PID）------------------

/// DEVPKEY_Bluetooth_Battery, PID 2. windows-rs 0.58 的绑定没有生成这一条。
const DEVPKEY_BLUETOOTH_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5),
    pid: 2,
};

/// DEVPKEY_Bluetooth_DeviceAddress, PID 1.
const DEVPKEY_BLUETOOTH_DEVICE_ADDRESS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a),
    pid: 1,
};

/// DEVPKEY_Bluetooth_LastConnectedTime, PID 11. 不是每个蓝牙节点都有。
const DEVPKEY_BLUETOOTH_LAST_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a),
    pid: 11,
};

/// DEVPKEY_Device_FriendlyName, PID 14.
const DEVPKEY_DEVICE_FRIENDLY_NAME: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// DEVPKEY_Device_ContainerId, PID 2. 把主设备与它的 HFP 端点等子节点归为同一容器。
const DEVPKEY_DEVICE_CONTAINER_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c),
    pid: 2,
};

/// DEVPKEY_DeviceContainer_Category, PID 90. 例：`Input.Mouse`、`Communication.Headset.Bluetooth`。
const DEVPKEY_DEVICE_CONTAINER_CATEGORY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57),
    pid: 90,
};

/// 弹窗里按设备类型画的小图标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Mouse,
    Keyboard,
    Headset,
    Phone,
    Other,
}

/// 一个“可读电量”的 PnP 节点（同一台设备可能有多个节点，后面会按地址去重）。
#[derive(Clone, Debug)]
pub struct BatteryNode {
    pub instance_id: String,
    pub name: String,
    pub address: Option<String>,
    pub percent: u8,
    pub last_connected_filetime: Option<u64>,
    pub kind: DeviceKind,
}

/// 展示给 UI 的一台当前在线蓝牙设备。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatteryDevice {
    /// 12 位大写十六进制蓝牙地址，无冒号，例如 `DF5D6C2ED368`。
    pub address: String,
    /// 来自 WinRT 设备名（和 Windows 设置里的名字一致，没有 `Hands-Free AG` 后缀）。
    pub name: String,
    /// 0–100；越界值会被丢弃。
    pub percent: u8,
    /// Windows `DEVPKEY_Bluetooth_LastConnectedTime` 的 FILETIME 原值（100ns，自 1601）。
    /// 不是所有设备都有；仅用于首次启动时给“最近连接”找依据。
    pub last_connected_filetime: Option<u64>,
    /// 来自 Windows `DEVPKEY_DeviceContainer_Category` 的类型，仅用于弹窗小图标。
    pub kind: DeviceKind,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// 当前已连接，并且 Windows 电量属性可读的设备；按名字排序，便于稳定显示。
    pub devices: Vec<BatteryDevice>,
    /// 本次扫描看到的“有电量属性”的 PnP 节点数（包含已断开的缓存节点，作诊断用）。
    pub readable_nodes: usize,
}

struct DevInfoSet(HDEVINFO);

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

/// 读取一个 DEVPROPKEY 的原始字节。属性不存在时返回 None。
fn read_prop(
    devset: HDEVINFO,
    devinfo: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
    buf: &mut [u8],
) -> Option<(DEVPROPTYPE, usize)> {
    let mut ty = DEVPROPTYPE::default();
    let mut needed = 0u32;
    unsafe {
        SetupDiGetDevicePropertyW(
            devset,
            devinfo,
            key,
            &mut ty,
            Some(buf),
            Some(&mut needed),
            0,
        )
        .ok()?;
    }
    Some((ty, needed as usize))
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn utf16_from_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = words.iter().position(|&c| c == 0).unwrap_or(words.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&words[..end]).trim().to_string()).filter(|s| !s.is_empty())
}

/// `DEVPKEY_DeviceContainer_Category` 是 REG_MULTI_SZ 风格的 UTF-16 字符串列表。
#[allow(clippy::chunks_exact_to_as_chunks)]
fn utf16_list_from_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let mut words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    while words.last() == Some(&0) {
        words.pop();
    }
    // 简化：category 通常只有一项；若有多项（中间用 NUL 分隔）拼起来交给分类器。
    let s = String::from_utf16_lossy(&words);
    let joined = s
        .split('\0')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(";");
    (!joined.is_empty()).then_some(joined)
}

fn kind_for_category(category: &str) -> DeviceKind {
    let c = category.to_ascii_lowercase();
    if c.contains("mouse") {
        DeviceKind::Mouse
    } else if c.contains("keyboard") {
        DeviceKind::Keyboard
    } else if c.contains("headset") || c.contains("headphone") || c.contains("audio") {
        DeviceKind::Headset
    } else if c.contains("phone") {
        DeviceKind::Phone
    } else {
        DeviceKind::Other
    }
}

fn normalize_address(s: &str) -> Option<String> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() == 12 {
        Some(hex.to_ascii_uppercase())
    } else {
        None
    }
}

fn address_from_instance_id(instance_id: &str) -> Option<String> {
    let upper = instance_id.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    for (i, w) in bytes.windows(12).enumerate() {
        if w.iter().all(|b| b.is_ascii_hexdigit()) {
            let before_ok = i == 0 || matches!(bytes[i - 1], b'_' | b'&' | b'-');
            let after_ok = i + 12 == bytes.len() || matches!(bytes[i + 12], b'\\' | b'_');
            if before_ok && after_ok {
                return std::str::from_utf8(w).ok().map(|s| s.to_ascii_uppercase());
            }
        }
    }
    None
}

/// 枚举当前所有带 `DEVPKEY_Bluetooth_Battery` 字节值的 PnP 节点。
///
/// 注意：这个集合包含已断开设备的缓存值。最终给 UI 用请调用 `scan_snapshot`。
pub fn enumerate_readable_battery_nodes() -> Result<Vec<BatteryNode>, String> {
    let mut out = Vec::new();
    // 电量节点的 HFP 端点自身常常没有 Category；用 ContainerId 去同一台设备的
    // 主节点上找 `Input.Mouse` / `Communication.Headset.Bluetooth` 等类型。
    let mut categories: HashMap<[u8; 16], String> = HashMap::new();
    let mut pending_container_keys: Vec<Option<[u8; 16]>> = Vec::new();
    let devset = unsafe {
        SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
    }
    .map_err(|e| format!("SetupDiGetClassDevsW 失败: {e}"))?;
    let _guard = DevInfoSet(devset);

    let mut index = 0u32;
    loop {
        let mut info = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(devset, index, &mut info) }.is_err() {
            break;
        }
        index += 1;

        let mut cbuf = [0u8; 16];
        let container_key = read_prop(devset, &info, &DEVPKEY_DEVICE_CONTAINER_ID, &mut cbuf)
            .filter(|(ty, n)| *ty == DEVPROP_TYPE_GUID && *n >= 16)
            .and_then(|_| <[u8; 16]>::try_from(&cbuf[..16]).ok());
        if let Some(key) = container_key {
            if let std::collections::hash_map::Entry::Vacant(entry) = categories.entry(key) {
                let mut kb = [0u8; 1024];
                if let Some((ty, n)) =
                    read_prop(devset, &info, &DEVPKEY_DEVICE_CONTAINER_CATEGORY, &mut kb)
                {
                    if ty == DEVPROP_TYPE_STRING_LIST || ty == DEVPROP_TYPE_STRING {
                        if let Some(category) = utf16_list_from_bytes(&kb[..n]) {
                            entry.insert(category);
                        }
                    }
                }
            }
        }

        let mut buf = [0u8; 2048];
        let percent = match read_prop(devset, &info, &DEVPKEY_BLUETOOTH_BATTERY, &mut buf) {
            Some((ty, n)) if ty == DEVPROP_TYPE_BYTE && n >= 1 => Some(buf[0]),
            Some((ty, n)) if ty == DEVPROP_TYPE_UINT32 && n >= 4 => {
                Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u8)
            }
            _ => None,
        };
        let Some(percent) = percent.filter(|p| *p <= 100) else {
            continue;
        };

        let mut idbuf = [0u16; 1024];
        let instance_id =
            match unsafe { SetupDiGetDeviceInstanceIdW(devset, &info, Some(&mut idbuf), None) } {
                Ok(()) => {
                    let len = idbuf.iter().position(|&c| c == 0).unwrap_or(idbuf.len());
                    String::from_utf16_lossy(&idbuf[..len])
                }
                Err(_) => continue,
            };

        let mut buf = [0u8; 2048];
        let name = read_prop(devset, &info, &DEVPKEY_DEVICE_FRIENDLY_NAME, &mut buf)
            .and_then(|(ty, n)| {
                (ty == DEVPROP_TYPE_STRING)
                    .then(|| utf16_from_bytes(&buf[..n]))
                    .flatten()
            })
            .unwrap_or_else(|| "(未命名蓝牙设备)".to_string());

        let mut buf = [0u8; 2048];
        let address = read_prop(devset, &info, &DEVPKEY_BLUETOOTH_DEVICE_ADDRESS, &mut buf)
            .and_then(|(ty, n)| {
                (ty == DEVPROP_TYPE_STRING)
                    .then(|| utf16_from_bytes(&buf[..n]))
                    .flatten()
                    .and_then(|s| normalize_address(&s))
            })
            .or_else(|| address_from_instance_id(&instance_id));

        let mut buf = [0u8; 16];
        let last_connected_filetime =
            read_prop(devset, &info, &DEVPKEY_BLUETOOTH_LAST_CONNECTED, &mut buf)
                .filter(|(ty, n)| *ty == DEVPROP_TYPE_FILETIME && *n >= 8)
                .map(|_| {
                    u64::from_le_bytes([
                        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
                    ])
                });

        out.push(BatteryNode {
            instance_id,
            name,
            address,
            percent,
            last_connected_filetime,
            kind: DeviceKind::Other, // filled below once every container's Category was seen
        });
        pending_container_keys.push(container_key);
    }

    // 主节点的 Category 可能在 HFP 子节点之后才被枚举到，所以类别要等整轮结束再补。
    for (node, key) in out.iter_mut().zip(pending_container_keys) {
        if let Some(category) = key.and_then(|k| categories.get(&k)) {
            node.kind = kind_for_category(category);
        }
    }

    out.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    Ok(out)
}

fn address_from_device_id(id: &str) -> Option<String> {
    if id.len() < 17 {
        return None;
    }
    let tail = &id[id.len() - 17..];
    let plain: String = tail.chars().filter(|c| *c != ':').collect();
    (plain.len() == 12 && plain.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| plain.to_ascii_uppercase())
}

/// 用 WinRT 的连接状态选择器，仅返回当前处于 Connected 状态的蓝牙地址 -> 设备名。
///
/// 两个选择器缺一不可：经典蓝牙用 `BluetoothDevice`（如 HFP 耳机），BLE 用
/// `BluetoothLEDevice`（如 Logi M750 L 鼠标）。它们只返回系统当前报告在线的设备。
pub fn connected_bluetooth_devices() -> Result<HashMap<String, String>, String> {
    let selectors = [
        BluetoothDevice::GetDeviceSelectorFromConnectionStatus(
            BluetoothConnectionStatus::Connected,
        )
        .map_err(|e| format!("BluetoothDevice 选择器失败: {e}"))?,
        BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
            BluetoothConnectionStatus::Connected,
        )
        .map_err(|e| format!("BluetoothLEDevice 选择器失败: {e}"))?,
    ];

    let mut out = HashMap::new();
    for selector in &selectors {
        let infos = DeviceInformation::FindAllAsyncAqsFilter(selector)
            .map_err(|e| format!("FindAllAsync 失败: {e}"))?
            .get()
            .map_err(|e| format!("等待连接设备枚举失败: {e}"))?;
        for info in &infos {
            let id = info
                .Id()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string();
            let name = info
                .Name()
                .unwrap_or_default()
                .to_string_lossy()
                .trim()
                .to_string();
            if let Some(addr) = address_from_device_id(&id) {
                out.insert(addr, name);
            }
        }
    }
    Ok(out)
}

fn clean_fallback_name(name: &str) -> String {
    let mut n = name.trim();
    for suffix in [
        " Hands-Free AG",
        " Hands-Free",
        " Hands-Free AG Audio",
        " Avrcp 传输",
    ] {
        if let Some(stripped) = n.strip_suffix(suffix) {
            n = stripped;
        }
    }
    n.trim().to_string()
}

/// 正式界面快照：当前在线 && 系统能报电量的设备。
pub fn scan_snapshot() -> Result<Snapshot, String> {
    let nodes = enumerate_readable_battery_nodes()?;
    let connected = connected_bluetooth_devices()?;
    let readable_nodes = nodes.len();

    let mut by_addr: BTreeMap<String, BatteryDevice> = BTreeMap::new();
    for node in nodes {
        let Some(addr) = node.address.clone() else {
            continue;
        };
        let Some(win_name) = connected.get(&addr) else {
            continue;
        };
        let name = if win_name.trim().is_empty() {
            clean_fallback_name(&node.name)
        } else {
            win_name.trim().to_string()
        };
        let candidate = BatteryDevice {
            address: addr.clone(),
            name,
            percent: node.percent,
            last_connected_filetime: node.last_connected_filetime,
            kind: node.kind,
        };
        // 同一地址偶尔会有多个节点都带电量；保留更“新”的那个，相同则保留字典序靠前的。
        by_addr
            .entry(addr)
            .and_modify(|cur| {
                let better = match (
                    candidate.last_connected_filetime,
                    cur.last_connected_filetime,
                ) {
                    (Some(a), Some(b)) => a > b,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => candidate.percent > cur.percent,
                };
                if better {
                    *cur = candidate.clone();
                }
            })
            .or_insert(candidate);
    }

    let mut devices: Vec<BatteryDevice> = by_addr.into_values().collect();
    devices.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.address.cmp(&b.address))
    });

    Ok(Snapshot {
        devices,
        readable_nodes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_address_from_various_ids() {
        assert_eq!(
            address_from_device_id("BluetoothLE#BluetoothLEc8:8a:9a:16:98:23-df:5d:6c:2e:d3:68"),
            Some("DF5D6C2ED368".into())
        );
        assert_eq!(
            address_from_device_id("Bluetooth#Bluetoothc8:8a:9a:16:98:23-49:2a:d1:94:00:93"),
            Some("492AD1940093".into())
        );
        assert_eq!(address_from_device_id("not a bluetooth id"), None);
    }

    #[test]
    fn address_from_instance_id_prefers_bt_mac() {
        assert_eq!(
            address_from_instance_id("BTHLE\\DEV_DF5D6C2ED368\\7&202568D3&0&DF5D6C2ED368"),
            Some("DF5D6C2ED368".into())
        );
        assert_eq!(
            address_from_instance_id("BTHENUM\\{0000111E-0000-1000-8000-00805F9B34FB}_VID&000105D6_PID&000A\\7&824B879&0&492AD1940093_C00000000"),
            Some("492AD1940093".into())
        );
    }

    #[test]
    fn trims_hfp_suffixes() {
        assert_eq!(
            clean_fallback_name("sanag A31S Pro Max Hands-Free AG"),
            "sanag A31S Pro Max"
        );
    }

    #[test]
    fn classifies_windows_container_categories() {
        assert_eq!(kind_for_category("Input.Mouse"), DeviceKind::Mouse);
        assert_eq!(kind_for_category("Input.Keyboard"), DeviceKind::Keyboard);
        assert_eq!(
            kind_for_category("Communication.Headset.Bluetooth"),
            DeviceKind::Headset
        );
        assert_eq!(kind_for_category("Phone.Bluetooth"), DeviceKind::Phone);
        assert_eq!(kind_for_category(""), DeviceKind::Other);
    }

    #[test]
    fn parses_utf16_string_list() {
        let mut bytes: Vec<u8> = "Input.Mouse"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            utf16_list_from_bytes(&bytes).as_deref(),
            Some("Input.Mouse")
        );
    }
}
