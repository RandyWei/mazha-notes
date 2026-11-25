//! 多级文件夹树的纯函数规则（CLOUD-SPEC §2.1、规划 §4）。
//!
//! 这里只判断「移动是否会形成环」，不执行移动、不访问存储、不做权限校验。
//! 跨空间移动、角色校验与排序冲突由服务端另做检查。

use std::collections::HashSet;

use crate::id::FolderId;
use crate::model::Folder;

/// 判断把 `folder_id` 的父节点改为 `new_parent_id` 是否会形成环。
///
/// 参数：
/// - `folder_id`：待移动的文件夹；
/// - `new_parent_id`：目标父文件夹，`None` 表示移到知识库根目录；
/// - `folders`：同一批待检查的文件夹快照（可包含其它空间的数据）。
///
/// 返回 `true` 表示必须拒绝移动：目标父节点是自身，或位于自身的子树中。
/// 只看 `parent_id` 链，不比较路径字符串——路径可变而 ID 恒定（D120/D121）。
#[must_use]
pub fn would_create_cycle(
    folder_id: &FolderId,
    new_parent_id: Option<&FolderId>,
    folders: &[Folder],
) -> bool {
    let Some(parent_id) = new_parent_id else {
        // 移到根目录不会引入父链，天然无环。
        return false;
    };

    // 把父节点设为自身是最短的环，先短路，避免后续查表开销。
    if parent_id == folder_id {
        return true;
    }

    let target_space = folders
        .iter()
        .find(|f| &f.folder_id == folder_id)
        .map(|f| &f.space_id);
    let parent_space = folders
        .iter()
        .find(|f| &f.folder_id == parent_id)
        .map(|f| &f.space_id);

    // 跨空间的父子关系本身就是非法移动，但不构成本函数要检测的子树环；
    // 若把别的空间的链也算进来，会产生假阳性。合法性由调用方另行拒绝。
    if let (Some(target), Some(parent)) = (target_space, parent_space)
        && target != parent
    {
        return false;
    }
    let space = target_space.or(parent_space);

    let mut current = Some(parent_id);
    // 输入可能已被污染成环；visited 同时充当终止条件，保证本函数不会死循环。
    let mut visited: HashSet<&FolderId> = HashSet::new();
    while let Some(id) = current {
        if id == folder_id {
            return true;
        }
        if !visited.insert(id) {
            break;
        }
        current = folders
            .iter()
            .find(|f| &f.folder_id == id)
            .filter(|f| space.is_none_or(|s| &f.space_id == s))
            .and_then(|f| f.parent_id.as_ref());
    }
    false
}

#[cfg(test)]
mod tests {
    use super::would_create_cycle;
    use crate::id::{FolderId, SpaceId};
    use crate::model::Folder;

    fn id(value: &str) -> FolderId {
        FolderId::new(value).unwrap()
    }

    fn space(value: &str) -> SpaceId {
        SpaceId::new(value).unwrap()
    }

    fn folder(name: &str, parent: Option<&str>, sid: &str) -> Folder {
        Folder {
            folder_id: id(name),
            space_id: space(sid),
            parent_id: parent.map(id),
            name: name.to_owned(),
            sort_order: 0,
        }
    }

    // 测试树：root -> a -> b -> c，另有一个 sibling 与另一个空间的文件夹。
    fn tree() -> Vec<Folder> {
        vec![
            folder("root", None, "s1"),
            folder("a", Some("root"), "s1"),
            folder("b", Some("a"), "s1"),
            folder("c", Some("b"), "s1"),
            folder("sibling", Some("root"), "s1"),
            folder("other", Some("a"), "s2"),
        ]
    }

    #[test]
    fn self_as_parent_is_a_cycle() {
        assert!(would_create_cycle(&id("a"), Some(&id("a")), &tree()));
        // 即使目标文件夹不在快照里，自指也必须拦住。
        assert!(would_create_cycle(
            &id("missing"),
            Some(&id("missing")),
            &tree()
        ));
    }

    #[test]
    fn direct_child_as_parent_is_a_cycle() {
        let folders = tree();
        assert!(would_create_cycle(&id("a"), Some(&id("b")), &folders));
        assert!(would_create_cycle(&id("b"), Some(&id("c")), &folders));
    }

    #[test]
    fn deep_descendant_as_parent_is_a_cycle() {
        let folders = tree();
        assert!(would_create_cycle(&id("root"), Some(&id("c")), &folders));
        assert!(would_create_cycle(&id("a"), Some(&id("c")), &folders));
    }

    #[test]
    fn legal_moves_are_allowed() {
        let folders = tree();
        // 移到根目录。
        assert!(!would_create_cycle(&id("c"), None, &folders));
        // 移到兄弟节点下（a 不在 c 的子树里）。
        assert!(!would_create_cycle(
            &id("c"),
            Some(&id("sibling")),
            &folders
        ));
        // 把深层节点提升到根下。
        assert!(!would_create_cycle(&id("b"), Some(&id("root")), &folders));
    }

    #[test]
    fn different_space_parent_is_not_reported_as_cycle() {
        let folders = tree();
        // "other" 在 s2 且其父链引用了 s1 的 "a"，但空间不同，不算 s1 内的环。
        assert!(!would_create_cycle(&id("a"), Some(&id("other")), &folders));
        assert!(!would_create_cycle(
            &id("root"),
            Some(&id("other")),
            &folders
        ));
    }

    #[test]
    fn unknown_target_is_not_in_known_subtree() {
        let folders = tree();
        // 被移动节点不在快照内时，已知父链不可能命中它；是否允许由服务端按数据完整性另行判定。
        assert!(!would_create_cycle(&id("ghost"), Some(&id("c")), &folders));
    }

    #[test]
    fn already_cyclic_input_does_not_hang() {
        // 父链自身已损坏成环时，visited 必须让遍历终止并给出安全的返回值。
        let folders = vec![
            folder("x", Some("y"), "s1"),
            folder("y", Some("x"), "s1"),
            folder("z", Some("x"), "s1"),
        ];
        assert!(!would_create_cycle(&id("z"), Some(&id("x")), &folders));
        assert!(would_create_cycle(&id("x"), Some(&id("y")), &folders));
    }

    #[test]
    fn empty_snapshot_only_blocks_self_reference() {
        let empty = Vec::new();
        assert!(would_create_cycle(&id("a"), Some(&id("a")), &empty));
        assert!(!would_create_cycle(&id("a"), Some(&id("b")), &empty));
    }
}
