//! 组句 preedit：把 Server 回的拼音行经 TSF 组句（[`ITfComposition`]）显示在文档光标处（对应 macOS 的内联 marked text）。
//! 只放最朴素的一行拼音；富样式的拼音行在候选窗口里另画。所有写操作都在异步读写编辑会话里做（理由见 `edit_session`）。

mod caret;
mod control;
mod shared;
mod sink;

use std::mem::ManuallyDrop;
use std::rc::Rc;

use windows::Win32::UI::TextServices::{
    INSERT_TEXT_AT_SELECTION_FLAGS, ITfComposition, ITfCompositionSink, ITfContext,
    ITfContextComposition, ITfContextView, ITfInsertAtSelection, ITfRange, TF_AE_END,
    TF_ANCHOR_END, TF_IAS_QUERYONLY, TF_SELECTION, TF_SELECTIONSTYLE,
};
use windows::core::{Interface, Result};

use qingjian_platform::protocol::{CaretEdit, Frame, PreeditKind};

pub(crate) use self::shared::Shared;
use self::sink::CompositionSink;
use super::edit::{
    AnchorSource, InputContext, caret_rect, input_context, last_line_height, measured_rect,
    mouse_screen_rect, pick_anchor, plausible,
};
use super::key::inject::{caret_by_keys, press_arrow, transitory};
use super::service::SharedClient;

/// 内联要显示的拼音行（跳过被纠错划掉的原字母）；空串表示没有组句内容。
pub(crate) fn preedit_string(frame: &Frame) -> String {
    frame
        .preedit
        .iter()
        .filter(|segment| segment.kind != PreeditKind::Corrected)
        .map(|segment| segment.text.as_str())
        .collect()
}

/// 在编辑会话回调（持写锁 `ec`）里调：先落定 `commit`，再按 `preedit` 起 / 改 / 收组句，最后把光标位置报给 Server。
/// 新起一段组句时顺手判输入框私密不私密（变了就告诉 Server）、把光标前的文字送给 Server（本地整句模型的前文）。
/// `caret` 是成对符号要做的光标编辑（见 [`CaretEdit`]），在上屏这一步里一起做。
pub(crate) fn apply(
    shared: &Rc<Shared>,
    engine: &SharedClient,
    context: &ITfContext,
    ec: u32,
    commit: Option<&str>,
    preedit: &str,
    caret: Option<CaretEdit>,
) -> Result<()> {
    match (commit, caret) {
        // 最后一个字是补上过的右半边：前面的照常上屏，光标后面正是它就跳过、不是就照常插入
        (Some(text), Some(CaretEdit::Skip(closer))) if text.ends_with(closer) => {
            let head = &text[..text.len() - closer.len_utf8()];
            if !head.is_empty() || shared.has_composition() {
                commit_text(shared, context, ec, head)?;
            }
            if caret::next_is(context, ec, closer)
                || (transitory(context) && control::next_char() == Some(closer))
            {
                move_caret(shared, context, ec, 1)?;
            } else {
                commit_text(shared, context, ec, closer.encode_utf8(&mut [0; 4]))?;
            }
        }
        (Some(text), caret) => {
            commit_text(shared, context, ec, text)?;
            if let Some(CaretEdit::Back(back)) = caret {
                move_caret(shared, context, ec, -(back as i32))?;
            }
        }
        (None, _) => {}
    }
    // 一段组句里只问一次输入框状态。行内模式看组句刚起；`preedit = window` 模式应用里根本没有组句，
    // 得另用一个标记，否则每敲一键都要重读一遍光标前文、重报一次私密状态。
    let report_input = !shared.has_composition() && !shared.context_reported();
    if report_input {
        shared.set_context_reported(true);
    }
    let input = report_input.then(|| input_context(context, ec));
    // 段首种子：组句文字尚未写入文档时先量一次插入点，作为本段的初始锚点。
    // Firefox 对「修改起点及其右侧」的 GetTextExt 返回 TS_E_NOLAYOUT，首键量组句范围必然失败；
    // 此刻插入点尚未进入改动区，可以正常量到（#167）。
    shared.reset_anchor_retry();
    if !preedit.is_empty() && !shared.has_composition() && shared.preedit().is_empty() {
        let seed = caret_rect(context, ec)
            .filter(|rect| plausible(*rect, shared.anchor(), last_line_height()));
        if let Some(rect) = seed {
            super::log::log(&format!(
                "候选锚点 来源=种子 rect=({},{},{},{})",
                rect.left, rect.top, rect.right, rect.bottom
            ));
            shared.set_anchor(Some(rect));
        }
    }
    // 行内拼音写不进去（个别系统界面宿主拒绝组句范围）不能连累候选窗口：记一笔照常往下走，
    // 候选照旧按帧画，只是应用里看不到行内拼音。
    let inline = if preedit.is_empty() {
        end_composition(shared, ec)
    } else {
        update_preedit(shared, context, ec, preedit)
    };
    if let Err(error) = inline {
        super::log::log(&format!("inline preedit failed, candidates go on: {error}"));
    }
    shared.set_preedit(preedit);
    if let Some(InputContext { private, before }) = input {
        shared.set_private(private);
        report_privacy(engine, private);
        if let Some(before) = before {
            report_surrounding(engine, before);
        }
    }
    report_caret(shared, engine, context, ec);
    Ok(())
}

/// 插入点挪 `delta` 个字（负数往回）。Chromium 系应用与系统代管的老控件不认输入法经 TSF 改的选区，改发方向键（见 [`caret_by_keys`]）；
/// 方向键排在输入队列里，等这次会话结束、应用落下上屏文字之后才处理。
fn move_caret(shared: &Shared, context: &ITfContext, ec: u32, delta: i32) -> Result<()> {
    if !caret_by_keys(context) {
        return caret::move_caret(context, ec, delta);
    }
    shared.ignore_shift_events(press_arrow(delta > 0, delta.unsigned_abs()));
    Ok(())
}

/// 告诉 Server 输入框私密与否（客户端只在变了时真发）；引擎正被别处借着（罕见）就算了，下段组句再报。
fn report_privacy(engine: &SharedClient, private: bool) {
    if let Ok(mut guard) = engine.try_borrow_mut()
        && let Some(client) = guard.as_mut()
        && let Err(error) = client.set_private(private)
    {
        super::log::log(&format!("报私密状态失败: {error}"));
    }
}

/// 把光标前文送给 Server；引擎正被别处借着（罕见）就算了，Server 退回会话历史。
fn report_surrounding(engine: &SharedClient, before: String) {
    let chars = before.chars().count();
    if let Ok(mut guard) = engine.try_borrow_mut()
        && let Some(client) = guard.as_mut()
    {
        match client.surrounding(before) {
            Ok(()) => super::log::log(&format!("送光标前文 {chars} 字")),
            Err(error) => super::log::log(&format!("送光标前文失败: {error}")),
        }
    }
}

/// 组句进行中才报位置；组句已收 Server 会按空帧 / `Commit` 自行收窗口。
///
/// 选择顺序见 [`pick_anchor`]：本次量到且可信 → 同一输入框上一次可信位置（2 秒内）→ 鼠标。
/// 两者都不可用时置 [`Shared::anchor_retry`]，由轮询定时器隔一拍补量：Firefox 的
/// `TS_E_NOLAYOUT`、AutoCAD 的 1×1 点都要等布局算完才给出真矩形（#167）。
/// 兜底位置不写回锚点，避免污染下一次「沿用」。
/// 应用（全屏游戏）自己画候选时也不报：Server 没收到位置就不画候选窗。
///
/// 宿主是系统界面（开始屏幕 / 任务栏搜索 / 商店应用）时改由**本进程**画候选窗：那些宿主的 z-band
/// 比普通顶层窗高，Server 自绘窗会被盖住，而 DLL 进程里 owner 设成宿主窗口的分层窗跟宿主同带。
fn report_caret(shared: &Shared, engine: &SharedClient, context: &ITfContext, ec: u32) {
    if shared.candidate_list().app_draws() {
        shared.hide_remote_candidates();
        return;
    }
    let measured = match shared.composition() {
        Some(composition) => {
            let Ok(range) = (unsafe { composition.GetRange() }) else {
                return;
            };
            measured_rect(context, ec, &range)
        }
        // 「只在候选窗口」模式应用里不放行内拼音：没有组句范围可量，量插入点。
        None if shared.composing() => caret_rect(context, ec),
        None => return,
    };
    // 判断「点」型矩形是否可信需要参照：过期的 `anchor` 仍可作参照，兜底位置只取新鲜的。
    let remembered = shared.anchor();
    let fallback = shared.anchor_fresh();
    // 只接受「像一段文字」的矩形：应用在组句刚建时会返回 1×1 的点（AutoCAD 在屏幕角），
    // 与上次可信位置相距一屏以上的点一律不认，宁可沿用上次位置（#167）。
    let trusted = measured.filter(|rect| plausible(*rect, remembered, last_line_height()));
    let (rect, source) = pick_anchor(trusted, fallback, mouse_screen_rect);
    // 系统界面宿主：候选窗在本进程画，不报位置（报了 Server 那扇也是被盖住，白白多一扇窗）。
    // 窗建不出来时仍退回 Server 那条路：宁可被盖住，也好过完全没有候选。
    let host = context_window(context);
    let immersive = host != 0 && super::candidates::immersive_host(host);
    match source {
        AnchorSource::Measured => {
            shared.set_anchor(Some(rect));
            shared.set_anchor_retry(false);
        }
        // 本拍未量到可信矩形：先按兜底摆放，再由轮询定时器隔一拍补量（布局通常几十毫秒完成）。
        // 兜底位置不写入锚点：鼠标点与过期位置都不能污染下一次「沿用」。
        AnchorSource::Remembered => {
            super::log::log("候选锚点 来源=沿用本段");
            shared.set_anchor_retry(true);
        }
        // 仅剩鼠标可退：普通宿主本拍不报位置。首键量不到真矩形的宿主（Firefox 的 TS_E_NOLAYOUT、
        // AutoCAD 的屏幕角残片）几十毫秒后即可量到，等补报后再画，避免候选窗先在鼠标处闪一下
        // 再跳回光标（#167）。补报用尽仍失败时由轮询以鼠标位置兜最后一次；系统界面宿主的
        // 进程内候选窗无法延后创建，仍按原方式先画。
        AnchorSource::Mouse => {
            if immersive {
                super::log::log("候选锚点 来源=鼠标回退");
            } else {
                super::log::log("候选锚点 来源=鼠标回退（先不画，等补报）");
                shared.set_anchor_retry(true);
                return;
            }
            shared.set_anchor_retry(true);
        }
    }
    if immersive {
        shared.show_remote_candidates(rect, host);
    }
    if shared.remote_active() {
        return;
    }
    // 普通宿主：收起进程内候选窗，仍由 Server 摆它自绘的那扇。
    shared.hide_remote_candidates();
    // 引擎正被别处借着（罕见）就跳过这拍，Server 保持上次位置。
    if let Ok(mut guard) = engine.try_borrow_mut()
        && let Some(client) = guard.as_mut()
        && let Err(error) = client.position_candidates(rect)
    {
        super::log::log(&format!("上报候选窗口位置失败: {error}"));
    }
}

/// 编辑上下文所属的宿主窗口句柄；取不到返回 0。
///
/// 系统界面宿主的判定（[`super::candidates::immersive_host`]）与进程内候选窗的 owner 都要它：
/// owner 是宿主窗口，候选窗才能继承宿主那条 z-band。
fn context_window(context: &ITfContext) -> u64 {
    unsafe {
        context
            .GetActiveView()
            .ok()
            .and_then(|view: ITfContextView| view.GetWnd().ok())
            .map_or(0, |hwnd| hwnd.0 as u64)
    }
}

/// 有组句就把组句范围替换成 `text` 再结束组句，否则在选区插入。
fn commit_text(shared: &Shared, context: &ITfContext, ec: u32, text: &str) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    match shared.composition() {
        Some(composition) => {
            let range = unsafe { composition.GetRange()? };
            unsafe { range.SetText(ec, 0, &utf16)? };
            move_selection_to_end(context, ec, &range)?;
            unsafe { composition.EndComposition(ec)? };
            shared.set_composition(None);
        }
        None => {
            let insert: ITfInsertAtSelection = context.cast()?;
            // 标志不能用 NOQUERY：它不回传 range，windows-rs 会把 NULL 当失败。
            let range = unsafe {
                insert.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &utf16)?
            };
            // 不移光标的话下一次插入又落在原处，字会从右往左堆。
            move_selection_to_end(context, ec, &range)?;
        }
    }
    Ok(())
}

fn update_preedit(shared: &Rc<Shared>, context: &ITfContext, ec: u32, preedit: &str) -> Result<()> {
    let composition = match shared.composition() {
        Some(composition) => composition,
        None => start_composition(shared, context, ec)?,
    };
    let utf16: Vec<u16> = preedit.encode_utf16().collect();
    let range = unsafe { composition.GetRange()? };
    unsafe { range.SetText(ec, 0, &utf16)? };
    super::display_attribute::mark(context, ec, &range);
    move_selection_to_end(context, ec, &range)
}

/// 在当前选区处起一个空组句；组句 sink 交给框架持有。
fn start_composition(shared: &Rc<Shared>, context: &ITfContext, ec: u32) -> Result<ITfComposition> {
    let insert: ITfInsertAtSelection = context.cast()?;
    let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
    let context_composition: ITfContextComposition = context.cast()?;
    let sink: ITfCompositionSink = CompositionSink::new(shared.clone()).into();
    let composition = unsafe { context_composition.StartComposition(ec, &range, &sink)? };
    shared.set_composition(Some(composition.clone()));
    Ok(composition)
}

/// 清空组句文本再结束，避免残留拼音。
fn end_composition(shared: &Shared, ec: u32) -> Result<()> {
    if let Some(composition) = shared.take_composition() {
        let range = unsafe { composition.GetRange()? };
        unsafe { range.SetText(ec, 0, &[])? };
        unsafe { composition.EndComposition(ec)? };
    }
    Ok(())
}

fn move_selection_to_end(context: &ITfContext, ec: u32, range: &ITfRange) -> Result<()> {
    let end = unsafe { range.Clone()? };
    unsafe { end.Collapse(ec, TF_ANCHOR_END)? };
    let selection = TF_SELECTION {
        range: ManuallyDrop::new(Some(end)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_END,
            fInterimChar: false.into(),
        },
    };
    // SetSelection 不接管 range 的所有权，之后手动释放。
    let result = unsafe { context.SetSelection(ec, std::slice::from_ref(&selection)) };
    drop(ManuallyDrop::into_inner(selection.range));
    result
}
