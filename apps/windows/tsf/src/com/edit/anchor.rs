//! 候选窗口的定位锚点：组句起点 / 选区在屏幕上的矩形，拿不到时退到鼠标位置。
//! 组句期间量不到时不再逐键跟随鼠标，改由调用方沿用同一输入框先前的锚点
//! （见 `composition::report_caret`）。
//!
//! 选择顺序与可信性判据集中在 [`pick_anchor`] 与 [`plausible`]。#167 涉及三种失败形态：
//! Firefox 首键返回 `TS_E_NOLAYOUT`（量不到）、AutoCAD 首键给一个 1×1 的点（量到假的）、
//! 全屏游戏不支持 `GetTextExt`（始终量不到，只能跟随鼠标）。
//!
//! 微信 4.x 对「非空范围」的 GetTextExt 只回终点处 1 像素残片（首键却给整行高，实测
//! (…,1062,…,1082) 对 (…,1063,…,1064)），锚点因此逐键跳、贴下方还盖住输入行——组句
//! 一律折叠到起点再量（对齐 weasel），残片按上次的正常行高补回整行。

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicI32, Ordering};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
use windows::Win32::UI::TextServices::{
    ITfContext, ITfRange, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::BOOL;

use qingjian_platform::protocol::ScreenRect;

/// `range` 的屏幕矩形，拿不到（有些应用给全零 / 空矩形）退到鼠标处；残片矩形补回整行。
pub(crate) fn anchor_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> ScreenRect {
    measured_rect(context, ec, range).unwrap_or_else(|| {
        crate::com::log::log("候选锚点 来源=鼠标回退");
        mouse_screen_rect()
    })
}

/// `range` 的屏幕矩形，拿不到（有些应用给全零 / 空矩形）为 `None`；残片矩形补回整行。
/// 每次量都留一行日志：候选框「上下乱跳」的排查全靠它（微信首键矩形坏掉一类的应用怪癖要有数据才能定）。
pub(crate) fn measured_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<ScreenRect> {
    // 两种测量（折叠到起点、量整段）都要求矩形「像一行字」，且判断必须在 `repair_degenerate`
    // 之前：AutoCAD 对折叠 / 空范围不看布局是否算完，直接回屏幕角的 (x,y,x,y)
    // （首键实测 (2559,1399,2560,1399)，宽 1 高 0），绕过了空矩形判据；先补行高则会被补成
    // 1×17 的残片，之后无法与真实光标区分（#167）。
    let (mut rect, source) = collapsed_rect(context, ec, range)
        .filter(|rect| has_layout(*rect))
        .map(|rect| (rect, "起点"))
        .or_else(|| {
            range_rect(context, ec, range)
                .filter(|rect| has_layout(*rect))
                .map(|rect| (rect, "整段"))
        })?;
    let repaired = repair_degenerate(&mut rect);
    crate::com::log::log(&format!(
        "候选锚点 来源={source} rect=({},{},{},{}){}",
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        if repaired {
            "（残片已补整行）"
        } else {
            ""
        },
    ));
    Some(to_screen(rect))
}

/// 组句**起点**的矩形：克隆范围折叠到起点再量。组句期间起点不动，锚点逐键稳定；
/// 微信对空范围（光标点）的 GetTextExt 正常，正好绕开非空范围的残片实现（小狼毫
/// Composition.cpp 同款策略）。克隆再折叠，不动组句本体的范围。
fn collapsed_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<RECT> {
    let clone = unsafe { range.Clone() }.ok()?;
    unsafe { clone.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    range_rect(context, ec, &clone)
}

/// 插入点（没有选区时是光标，有选区时是选区）的屏幕矩形，量不到为 `None`。「只在候选窗口」模式应用里不放 marked text，
/// 没有组句范围可量，就用它给候选窗口定位。
pub(crate) fn caret_rect(context: &ITfContext, ec: u32) -> Option<ScreenRect> {
    measured_rect(context, ec, &selection_range(context, ec)?)
}

/// 当前选区的范围；`GetSelection` 移交所有权，由调用方释放。
pub(crate) fn selection_range(context: &ITfContext, ec: u32) -> Option<ITfRange> {
    let mut selection = [TF_SELECTION::default()];
    let mut fetched = 0u32;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
            .ok()?;
    }
    if fetched == 0 {
        return None;
    }
    unsafe { ManuallyDrop::take(&mut selection[0].range) }
}

/// 没有可量的范围时的锚点：鼠标处一个零宽、约一行高的矩形。
pub(crate) fn mouse_screen_rect() -> ScreenRect {
    to_screen(mouse_anchor())
}

/// 上一条正常锚点矩形量到的行高（物理像素），见 `repair_degenerate`。
static LAST_LINE_HEIGHT: AtomicI32 = AtomicI32::new(0);

/// 行高的可信区间：低于下限的是光标残片，高于上限的多半是整个编辑框，都不能当「一行」记。
const MIN_LINE_HEIGHT: i32 = 8;
const MAX_LINE_HEIGHT: i32 = 200;

/// 还没量到过正常行高时的估算值：只用于 `plausible` 的距离阈值，不参与摆放。
const GUESS_LINE_HEIGHT: i32 = 20;

/// `TS_E_NOLAYOUT`：应用声明这段文字的布局尚未算完。Firefox 的 TSF 文本存区在组句刚建立、
/// 文字刚改动的那一拍，对「修改起点及其右侧」的范围都返回此错误
/// （`TSFTextStore::GetTextExt` → `Content::IsLayoutChangedAt`），几十毫秒后恢复（#167）。
const TS_E_NOLAYOUT: i32 = 0x8004_0206u32 as i32;

/// 上一次量到的正常行高；没量到过按 [`GUESS_LINE_HEIGHT`] 估。
pub(crate) fn last_line_height() -> i32 {
    let remembered = LAST_LINE_HEIGHT.load(Ordering::Relaxed);
    if remembered >= MIN_LINE_HEIGHT {
        remembered
    } else {
        GUESS_LINE_HEIGHT
    }
}

/// 这个矩形是否具备一行文字的形状：高必须为正（AutoCAD 对折叠 / 空范围返回 `(x,y,x,y)`，高 0），
/// 宽高都不超过 1 像素的同样视为未给出排版（其返回的 1×1 点）。两者都不可能是光标位置。
pub(crate) fn has_layout(rect: RECT) -> bool {
    rect.bottom > rect.top && (rect.right - rect.left > 1 || rect.bottom - rect.top > 1)
}

/// 这次量到的矩形是否可信。
///
/// 正常锚点由组句起点折叠得到，同一段内逐键几乎不动；应用在组句刚建、尚拿不出真矩形时
/// 会返回一个「点」——宽高均不足 2 像素，位置常是系统光标或屏幕角落（AutoCAD 首键为
/// 1×0 @ 屏幕右下角，真实插入点在一千多像素外）。
///
/// 两层判据：先看形状（[`has_layout`]，高 0 / 1×1 点一律不认，无参照时也不认，对应 AutoCAD
/// 首键「返回成功但不是文字」的情况）；再看位置（点型矩形与上次可信位置相距超过三行才不认，
/// 正常零宽光标与微信 1 像素残片不受影响）。
pub(crate) fn plausible(rect: ScreenRect, remembered: Option<ScreenRect>, line: i32) -> bool {
    if !has_layout(to_rect(rect)) {
        return false;
    }
    if rect.right - rect.left >= 2 || rect.bottom - rect.top >= 2 {
        return true;
    }
    let Some(previous) = remembered else {
        return true;
    };
    let reach = i64::from(line.max(MIN_LINE_HEIGHT)) * 3;
    (i64::from(rect.left) - i64::from(previous.left)).abs() <= reach
        && (i64::from(rect.top) - i64::from(previous.top)).abs() <= reach
}

/// 锚点来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnchorSource {
    /// 本次量到且可信。
    Measured,
    /// 该输入框上一次可信的位置（含组句写前量到的段首种子）。
    Remembered,
    /// 最后兜底：鼠标处一个零宽、一行高的矩形。
    Mouse,
}

/// 候选锚点的取用顺序：本次量到 → 上次可信 → 鼠标。纯函数形式便于单测覆盖顺序本身。
pub(crate) fn pick_anchor(
    measured: Option<ScreenRect>,
    remembered: Option<ScreenRect>,
    mouse: impl FnOnce() -> ScreenRect,
) -> (ScreenRect, AnchorSource) {
    match (measured, remembered) {
        (Some(rect), _) => (rect, AnchorSource::Measured),
        (None, Some(rect)) => (rect, AnchorSource::Remembered),
        (None, None) => (mouse(), AnchorSource::Mouse),
    }
}

/// 残片矩形按「顶边＝行顶、行高＝上次的正常行高」补回整行：同一行内摆放不再翻转，
/// 残片底边也不会把窗口顶进输入行。返回是否补过。
fn repair_degenerate(rect: &mut RECT) -> bool {
    let height = rect.bottom - rect.top;
    if (MIN_LINE_HEIGHT..=MAX_LINE_HEIGHT).contains(&height) {
        LAST_LINE_HEIGHT.store(height, Ordering::Relaxed);
        return false;
    }
    let remembered = LAST_LINE_HEIGHT.load(Ordering::Relaxed);
    if height < MIN_LINE_HEIGHT && remembered >= MIN_LINE_HEIGHT {
        rect.bottom = rect.top + remembered;
        return true;
    }
    false
}

fn range_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<RECT> {
    let mut rect = RECT::default();
    let mut clipped = BOOL(0);
    let view = unsafe { context.GetActiveView() }.ok()?;
    match unsafe { view.GetTextExt(ec, range, &mut rect, &mut clipped) } {
        Ok(()) => {}
        // 布局未算完，不代表应用不支持 GetTextExt：调用方会先用可用锚点摆放或等补报，
        // 再由轮询定时器隔一拍补量。
        Err(error) if error.code().0 == TS_E_NOLAYOUT => {
            crate::com::log::log("GetTextExt 返回 TS_E_NOLAYOUT，布局未就绪，稍后补量");
            return None;
        }
        Err(error) => {
            crate::com::log::log(&format!("GetTextExt 失败: {error}"));
            return None;
        }
    }
    if rect.right <= rect.left && rect.bottom <= rect.top {
        return None;
    }
    // 不实现真文本 store 的应用（部分全屏游戏）GetTextExt 会「成功」返回屏幕外假矩形
    // （Dota2 进程里实测拿到 (-1000,-1000,…)）。这种锚点会把候选窗钉到错误的屏幕角落，
    // 一律视为拿不到，退回鼠标位置——游戏里跟随鼠标总比固定在屏幕外好。
    if !rect_on_real_monitor(&rect) {
        crate::com::log::log(&format!(
            "GetTextExt 返回屏幕外矩形 ({},{},{},{})，退回鼠标定位",
            rect.left, rect.top, rect.right, rect.bottom
        ));
        return None;
    }
    Some(rect)
}

/// 矩形是否落在真实显示器上：以中心点命中哪块屏判定。多屏副屏负坐标是合法的，
/// 只有完全在所有显示器之外（如 (-1000,-1000) 这类假 store 返回值）才判无效。
fn rect_on_real_monitor(rect: &RECT) -> bool {
    let center = POINT {
        x: rect.left + (rect.right - rect.left) / 2,
        y: rect.top + (rect.bottom - rect.top) / 2,
    };
    unsafe { !MonitorFromPoint(center, MONITOR_DEFAULTTONULL).is_invalid() }
}

fn mouse_anchor() -> RECT {
    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    RECT {
        left: point.x,
        top: point.y,
        right: point.x,
        bottom: point.y + 16,
    }
}

fn to_screen(rect: RECT) -> ScreenRect {
    ScreenRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

fn to_rect(rect: ScreenRect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    /// 各测试都读写全局的 `LAST_LINE_HEIGHT`，并行跑会互相踩，拿这把锁排队。
    fn serial() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn rect(top: i32, bottom: i32) -> RECT {
        RECT {
            left: 100,
            top,
            right: 103,
            bottom,
        }
    }

    // 微信输入框实测形状：首键整行高 20，之后每键 1 像素残片；补回后同一行底边一致，
    // 摆放判定不再翻转。
    #[test]
    fn fragment_is_repaired_to_last_line_height() {
        let _serial = serial();
        LAST_LINE_HEIGHT.store(0, Ordering::Relaxed);
        let mut orphan = rect(1063, 1064);
        assert!(!repair_degenerate(&mut orphan)); // 还没记过行高，照用残片
        assert_eq!(orphan.bottom, 1064);

        let mut first = rect(1062, 1082);
        assert!(!repair_degenerate(&mut first)); // 整行高，记下不补
        assert_eq!(first.bottom, 1082);

        let mut later = rect(1063, 1064);
        assert!(repair_degenerate(&mut later)); // 同行的残片补回整行
        assert_eq!(later.bottom, 1083);
    }

    // 整框矩形（整个编辑框那么高）不能当行高记，也不许被补。
    #[test]
    fn oversized_rect_is_neither_stored_nor_repaired() {
        let _serial = serial();
        LAST_LINE_HEIGHT.store(0, Ordering::Relaxed);
        let mut whole = rect(0, 900);
        assert!(!repair_degenerate(&mut whole));
        assert_eq!(whole.bottom, 900);
        assert_eq!(LAST_LINE_HEIGHT.load(Ordering::Relaxed), 0);
    }

    fn screen(left: i32, top: i32, width: i32, height: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    // AutoCAD 首键返回屏幕角的 1×1 点，真实插入点在近两千像素外（#167）。
    #[test]
    fn point_far_from_the_last_caret_is_rejected() {
        assert!(!plausible(
            screen(2559, 1399, 1, 1),
            Some(screen(946, 821, 17, 17)),
            17
        ));
    }

    // 点型矩形即使位于上次位置附近也拒绝：1×1 说明应用没有给出排版。
    #[test]
    fn point_next_to_the_last_caret_is_still_rejected() {
        assert!(!plausible(
            screen(960, 821, 1, 1),
            Some(screen(946, 821, 17, 17)),
            17
        ));
    }

    // 正常矩形一律可信，与距参照的远近无关；零宽整行高的光标同样可信。
    #[test]
    fn real_rect_is_always_trusted() {
        let last = Some(screen(946, 821, 17, 17));
        assert!(plausible(screen(2559, 1399, 17, 17), last, 17));
        assert!(plausible(screen(50, 1359, 0, 19), last, 17));
    }

    // 无参照时形状判据仍然生效：高 0 与 1×1 一律拒绝；形状正常的矩形即使远离也接受，
    // 否则锚点会退化为始终跟随鼠标。
    #[test]
    fn shapeless_rect_is_rejected_without_reference() {
        assert!(!plausible(screen(2559, 1399, 1, 0), None, 17)); // 1×0 @ 屏幕右下角
        assert!(!plausible(screen(2559, 1399, 1, 1), None, 17));
        assert!(plausible(screen(305, 265, 17, 17), None, 17));
    }

    #[test]
    fn anchor_prefers_measurement_then_memory_then_mouse() {
        let measured = screen(1, 2, 30, 20);
        let remembered = screen(5, 6, 17, 17);
        assert_eq!(
            pick_anchor(Some(measured), Some(remembered), || screen(9, 10, 0, 16)).1,
            AnchorSource::Measured
        );
        assert_eq!(
            pick_anchor(None, Some(remembered), || screen(9, 10, 0, 16)).1,
            AnchorSource::Remembered
        );
        assert_eq!(
            pick_anchor(None, None, || screen(9, 10, 0, 16)).1,
            AnchorSource::Mouse
        );
    }
}
