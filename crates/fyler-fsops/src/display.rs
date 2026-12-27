//! ディスプレイ(モニタ)構成の判定(issue #38「remember window position」)。
//!
//! window位置の復元時、保存先モニタが切断されている可能性がある。この
//! モジュールは`MonitorFromRect(..., MONITOR_DEFAULTTONULL)`で「矩形がどの
//! モニタとも交差しないか」を判定する。Win32 APIに触れてよいのは
//! `fyler-fsops`だけ(AGENTS.md 絶対ルール3周辺の境界)なので、fyler-appは
//! この関数を通してのみオフスクリーン判定を行う。

use fyler_core::window::PhysicalRect;

/// 矩形(物理px、仮想デスクトップ座標系)がどのモニタとも交差しないかどうかを判定する。
///
/// `true`を返したら、呼び出し側は保存位置を使わずサイズ・maximizedだけを
/// 復元すること(DESIGN.md「オフスクリーンガード」)。
pub fn is_offscreen(rect: PhysicalRect) -> bool {
    intersecting_monitor(rect).is_none()
}

/// Current-process identifier (never persisted) and monitor width in device
/// pixels. GPUI's pinned Windows backend uses the HMONITOR value as DisplayId.
pub fn intersecting_monitor(rect: PhysicalRect) -> Option<(u64, i32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};

    let win_rect = RECT {
        left: rect.x,
        top: rect.y,
        right: rect.x.saturating_add(rect.width),
        bottom: rect.y.saturating_add(rect.height),
    };
    let monitor = unsafe { MonitorFromRect(&raw const win_rect, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return None;
    }
    let width = info.rcMonitor.right.checked_sub(info.rcMonitor.left)?;
    (width > 0).then_some((monitor.0 as u64, width))
}

/// The monitor of the foreground window at request receipt, not the pointer's
/// monitor. Never persisted or accepted as a caller-controlled location.
pub fn foreground_monitor() -> Option<u64> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return None;
    }
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    (!monitor.is_invalid()).then_some(monitor.0 as u64)
}

// 実際のモニタ配置を伴う検証(複数モニタ・DPI混在)はWindows実機側の責務。
// ここではWindows専用APIをcfg(windows)クロスコンパイル配下でも保守しやすい
// 形にすることだけを目的とする最小テストを置く(CIのWindows GNUクロスは
// clippyのみでtestは実行しない)。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absurdly_large_rect_is_offscreen() {
        assert!(is_offscreen(PhysicalRect {
            x: i32::MAX / 2,
            y: i32::MAX / 2,
            width: 10,
            height: 10,
        }));
    }
}
