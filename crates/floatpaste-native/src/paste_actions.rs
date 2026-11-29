//! 上屏动作目录到 Slint 菜单模型的共同投影。
use std::rc::Rc;

use floatpaste_core::{
    domain::clip_item::{available_paste_modes, ClipItemSummary, PasteMode},
    services::clip_display::PasteActionSummary,
};
use slint::{ModelRc, VecModel};

use crate::PasteActionItem;

pub(crate) fn offers_named_file(item: &ClipItemSummary, skip_naming: bool) -> bool {
    skip_naming && available_paste_modes(item).contains(&PasteMode::TextFile)
}

pub(crate) fn paste_menu_count(item: &ClipItemSummary, skip_naming: bool) -> usize {
    available_paste_modes(item).len() + usize::from(offers_named_file(item, skip_naming))
}

pub(crate) fn append_named_file(
    item: &ClipItemSummary,
    skip_naming: bool,
    actions: &mut Vec<PasteActionSummary>,
) {
    if offers_named_file(item, skip_naming) {
        if let Some(index) = available_paste_modes(item)
            .iter()
            .position(|mode| *mode == PasteMode::TextFile)
        {
            actions[index].label = "粘贴为文件".into();
        }
        actions.push(PasteActionSummary {
            label: "命名后粘贴为文件…".into(),
            shortcut: String::new(),
        });
    }
}

pub(crate) fn action_items(summaries: &[PasteActionSummary]) -> ModelRc<PasteActionItem> {
    let items: Vec<PasteActionItem> = summaries
        .iter()
        .map(|summary| PasteActionItem {
            label: summary.label.clone().into(),
            shortcut: summary.shortcut.clone().into(),
        })
        .collect();
    ModelRc::new(Rc::new(VecModel::from(items)))
}
