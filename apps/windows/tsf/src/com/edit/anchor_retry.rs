//! 补报候选窗位置：组句刚起的那一拍量不到可信矩形时（Firefox 返回 `TS_E_NOLAYOUT`、
//! AutoCAD 返回 1×1 的点），由轮询定时器隔一拍开只读会话重测一次并重发位置，
//! 此时布局通常已算完（#167）。
//!
//! 只做「测量 + 发位置」：只读会话中不改文档，也不创建进程内候选窗
//!（系统界面宿主的候选窗由下一次按键创建），避免在他人编辑会话中做窗口操作。

use std::rc::Rc;

use windows::Win32::UI::TextServices::{
    ITfContext, ITfEditSession, ITfEditSession_Impl, TF_ES_READ,
};
use windows::core::{Result, implement};

use crate::com::composition::Shared;
use crate::com::log::log;
use crate::com::service::SharedClient;

use super::anchor::{caret_rect, last_line_height, measured_rect, plausible};

#[implement(ITfEditSession)]
pub(crate) struct AnchorRetry {
    /// 目标文档上下文。
    context: ITfContext,

    /// 引擎层：量到之后重发位置。
    engine: SharedClient,

    /// 组句状态：读组句范围、记下新锚点。
    shared: Rc<Shared>,
}

impl ITfEditSession_Impl for AnchorRetry_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 已补报成功，或新一键已量到：本拍无需重试。
        if !self.shared.anchor_retry() {
            return Ok(());
        }
        // 组句已结束（上屏或应用终止）则不再补报；标记留待下一段由 `reset` 清除。
        let measured = match self.shared.composition() {
            Some(composition) => {
                let Ok(range) = (unsafe { composition.GetRange() }) else {
                    return Ok(());
                };
                measured_rect(&self.context, ec, &range)
            }
            None if self.shared.composing() => caret_rect(&self.context, ec),
            None => None,
        };
        let trusted =
            measured.filter(|rect| plausible(*rect, self.shared.anchor(), last_line_height()));
        let Some(rect) = trusted else {
            return Ok(());
        };
        self.shared.set_anchor(Some(rect));
        self.shared.set_anchor_retry(false);
        log(&format!(
            "候选锚点 来源=补报 rect=({},{},{},{})",
            rect.left, rect.top, rect.right, rect.bottom
        ));
        if let Ok(mut guard) = self.engine.try_borrow_mut()
            && let Some(client) = guard.as_mut()
            && let Err(error) = client.position_candidates(rect)
        {
            log(&format!("补报候选位置失败: {error}"));
        }
        Ok(())
    }
}

/// 申请一个只读会话补测一次；`Ok` 只说明已受理。
pub(crate) fn request_anchor_retry(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
) -> Result<()> {
    let session = AnchorRetry {
        context: context.clone(),
        engine,
        shared,
    };
    super::update::request(context, client_id, session.into(), TF_ES_READ)
}
