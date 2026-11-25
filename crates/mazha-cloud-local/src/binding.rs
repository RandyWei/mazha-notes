//! 首次把本地文件绑定到云文档时的三选一决策。
//!
//! 本模块是**纯函数**：只生成可直接展示给用户的中文计划，绝不读写或覆盖任何文件。
//! 是否执行、何时执行由调用方在拿到显式确认后决定，避免"选错了还静默改文件"。

use serde::{Deserialize, Serialize};

/// 首次绑定时用户可选的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BindingDecision {
    /// 导入本地：保留本地正文，并把它作为新帧推送到云端。
    ImportLocal,
    /// 采用云端：本地文件将被云端正文替换，必须显式确认。
    AdoptCloud,
    /// 保留副本：本地文件原样不动，云端正文另存为一个副本。
    KeepCopy,
}

/// 可展示的绑定计划；所有布尔标记供 UI 直接控制按钮与确认弹窗。
///
/// 这里刻意保留扁平的布尔字段（而不是拆成状态机枚举）：计划要被直接序列化给 UI
/// 控制按钮禁用与二次确认弹窗，扁平字段让调用方零转换即可使用。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingPlan {
    /// 用户所选决策，便于回显与测试。
    pub decision: BindingDecision,
    /// 动作标题，例如"采用云端内容覆盖本地"。
    pub action: String,
    /// 详细说明，包含是否覆盖、是否推送与副本去向。
    pub detail: String,
    /// 是否需要二次确认；仅采用云端为 `true`。
    pub requires_confirmation: bool,
    /// 计划是否覆盖本地文件；本模块自身永不执行覆盖。
    pub overwrites_local: bool,
    /// 计划是否把本地正文作为新帧推送。
    pub pushes_local: bool,
    /// 保留副本时的目标文件名；其它决策为 `None`。
    pub copy_path: Option<String>,
    /// 本地与云端正文当前是否完全一致，供 UI 提示"其实无需选择"。
    pub same_content: bool,
}

/// 生成三选一计划；不执行任何文件操作。
///
/// `local_path` 为工作区相对路径，仅用于拼出副本名；`local_text`/`cloud_text`
/// 只参与一致性提示，不做合并、不写回，也不把正文塞进计划文案。
#[must_use]
pub fn binding_plan(
    decision: BindingDecision,
    local_path: &str,
    local_text: &str,
    cloud_text: &str,
) -> BindingPlan {
    let same_content = local_text == cloud_text;
    let copy_path = format_copy_path(local_path);
    let (action, detail, requires_confirmation, overwrites_local, pushes_local, copy) =
        match decision {
            BindingDecision::ImportLocal => (
                "导入本地内容到云端",
                if same_content {
                    "本地与云端正文当前一致；仍保留本地正文并作为新帧推送，本地文件不会被覆盖。"
                        .to_owned()
                } else {
                    "保留本地正文，并将其作为新帧推送到云端；本地文件不会被覆盖。".to_owned()
                },
                false,
                false,
                true,
                None,
            ),
            BindingDecision::AdoptCloud => (
                "采用云端内容覆盖本地",
                "本地文件将被云端正文替换；必须先显式确认，库本身不会执行覆盖。".to_owned(),
                true,
                true,
                false,
                None,
            ),
            BindingDecision::KeepCopy => (
                "保留本地文件并另存云端副本",
                format!("本地文件保持原样；云端正文另存为副本：{copy_path}，不覆盖任一侧。"),
                false,
                false,
                false,
                Some(copy_path.clone()),
            ),
        };
    BindingPlan {
        decision,
        action: action.to_owned(),
        detail,
        requires_confirmation,
        overwrites_local,
        pushes_local,
        copy_path: copy,
        same_content,
    }
}

/// 生成"另存副本"的展示名：在扩展名前插入 `.云端副本`，无扩展名时直接追加。
fn format_copy_path(local_path: &str) -> String {
    let last_slash = local_path.rfind('/').map_or(0, |index| index + 1);
    match local_path.rfind('.') {
        Some(dot) if dot > last_slash => {
            format!("{}.云端副本{}", &local_path[..dot], &local_path[dot..])
        }
        _ => format!("{local_path}.云端副本"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{BindingDecision, binding_plan};
    use crate::test_support::TestDir;

    #[test]
    fn three_decisions_are_explicit_and_never_silently_overwrite() {
        let local = "笔记/甲.md";
        let import = binding_plan(BindingDecision::ImportLocal, local, "本地正文", "云端正文");
        assert_eq!(import.decision, BindingDecision::ImportLocal);
        assert!(import.pushes_local);
        assert!(!import.overwrites_local);
        assert!(!import.requires_confirmation);
        assert_eq!(import.copy_path, None);
        assert!(!import.same_content);
        assert!(import.action.contains("导入"));
        assert!(import.detail.contains("不会被覆盖"));

        let adopt = binding_plan(BindingDecision::AdoptCloud, local, "本地正文", "云端正文");
        assert_eq!(adopt.decision, BindingDecision::AdoptCloud);
        assert!(adopt.overwrites_local);
        assert!(adopt.requires_confirmation);
        assert!(!adopt.pushes_local);
        assert!(adopt.action.contains("覆盖"));
        assert!(adopt.detail.contains("显式确认"));

        let keep = binding_plan(BindingDecision::KeepCopy, local, "本地正文", "云端正文");
        assert_eq!(keep.decision, BindingDecision::KeepCopy);
        assert!(!keep.overwrites_local);
        assert!(!keep.pushes_local);
        assert!(!keep.requires_confirmation);
        assert_eq!(keep.copy_path.as_deref(), Some("笔记/甲.云端副本.md"));
        assert!(keep.detail.contains("不覆盖"));
    }

    #[test]
    fn identical_content_is_reported_without_changing_flags() {
        let plan = binding_plan(
            BindingDecision::ImportLocal,
            "a.md",
            "相同\r\n正文",
            "相同\r\n正文",
        );
        assert!(plan.same_content);
        assert!(plan.pushes_local);
        let no_extension = binding_plan(BindingDecision::KeepCopy, "README", "a", "b");
        assert_eq!(no_extension.copy_path.as_deref(), Some("README.云端副本"));
    }

    #[test]
    fn plan_does_not_touch_files() {
        let dir = TestDir::new("binding-plan");
        let path = dir.path().join("甲.md");
        fs::write(&path, b"\xE6\x9C\xAC\xE5\x9C\xB0").unwrap();
        let before = fs::read(&path).unwrap();

        for decision in [
            BindingDecision::ImportLocal,
            BindingDecision::AdoptCloud,
            BindingDecision::KeepCopy,
        ] {
            let _ = binding_plan(decision, "甲.md", "本地", "云端");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(TestDir::names(dir.path()), vec!["甲.md".to_owned()]);
    }
}
