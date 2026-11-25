#!/usr/bin/env bash
# 码札 C1：Local-only / 旧同步清零的静态自动验收（L1/L2/L5/L7 可静态检查部分）。
#
# 只做只读静态检查：不启动服务端、不发网络请求、不连数据库、不访问 Keychain。
# 运行时验收（抓包 / 线程列表 / 状态栏肉眼核对）仍按 docs/CLOUD-INTEGRATION-CHECKLIST.md 手工执行。
# 用法：bash scripts/verify-local-only.sh（从任意工作目录调用均可）。
set -euo pipefail

# 从脚本自身路径推导仓库根，避免依赖调用者的当前目录。
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd -P)"
cd "$REPO_ROOT"

PASS_COUNT=0
FAIL_COUNT=0
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mazha-verify-local-only.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

# 每项输出一行 PASS/FAIL；失败项随后打印具体「文件:行号:内容」。
pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf 'PASS  %s\n' "$1"
}

fail() {
  FAIL_COUNT=$((FAIL_COUNT + 1))
  printf 'FAIL  %s\n' "$1"
  shift
  local detail
  for detail in "$@"; do
    [[ -z "$detail" ]] && continue
    printf '      %s\n' "$detail"
  done
}

# 旧同步模式的硬标识。历史归档文档不在扫描范围内；桌面「旧键忽略」单测按函数范围豁免。
OLD_SYNC_PATTERN='mazha-sync|mazha_sync|MAZHA_SYNC_TOKEN|sync-state\.bin|MZS0|/sync/v0/|validate_sync_inputs'
# L2 的旧状态栏文案与旧命令入口（静态可检部分）。
OLD_UI_PATTERN='同步未配置|立即同步'

# 统一搜索入口：有 rg 用 rg（包含隐藏文件与忽略文件），否则退回 grep -R。
# 两者都输出 file:line:content，便于失败时直接定位文件:行号。
scan_refs() {
  local pattern="$1"
  shift
  if command -v rg >/dev/null 2>&1; then
    rg -n --no-heading --color never --hidden --no-ignore \
      --glob '!target/**' --glob '!**/target/**' \
      -e "$pattern" -- "$@" 2>/dev/null || true
  else
    grep -R -n -I -E "$pattern" --exclude-dir=target -- "$@" 2>/dev/null || true
  fi
}

# settings.rs 的 obsolete_sync_keys_are_ignored 是刻意验证旧键被忽略的单测（L5），
# 其正文含旧配置键字符串，按「函数名所在行 → 同级闭合花括号」范围豁免，不豁免整个文件。
is_exempt_match() {
  local file="$1" line="$2"
  [[ "$file" == "platforms/desktop/src/settings.rs" ]] || return 1

  local start end
  start="$(awk '/fn[[:space:]]+obsolete_sync_keys_are_ignored[[:space:]]*\(/ { print NR; exit }' "$file" 2>/dev/null || true)"
  [[ -n "$start" ]] || return 1
  # 该单测位于 mod tests 内，函数闭合花括号缩进为 4 个空格。
  end="$(awk -v start="$start" 'NR > start && /^    \}/ { print NR; exit }' "$file" 2>/dev/null || true)"
  [[ -n "$end" ]] || return 1
  [[ "$line" -ge "$start" && "$line" -le "$end" ]]
}

# 把命中结果逐行过滤掉豁免范围，写入第二个文件。
filter_exempt() {
  local src="$1" dst="$2" row file rest line
  : > "$dst"
  while IFS= read -r row; do
    [[ -z "$row" ]] && continue
    file="${row%%:*}"
    rest="${row#*:}"
    line="${rest%%:*}"
    file="${file#./}"
    if [[ "$line" =~ ^[0-9]+$ ]] && is_exempt_match "$file" "$line"; then
      continue
    fi
    printf '%s\n' "$row" >> "$dst"
  done < "$src"
}

# 只扫描「活动代码 / Cargo / CI」；历史归档文档（docs/**、SPEC.md、HANDOFF.md）按契约允许保留旧串。
SCAN_TARGETS=()
for path in crates platforms plugins Cargo.toml Cargo.lock .github/workflows; do
  [[ -e "$path" ]] && SCAN_TARGETS+=("$path")
done
if (( ${#SCAN_TARGETS[@]} == 0 )); then
  fail "L1/L2/L5/L7 静态：找不到任何待扫描的代码/Cargo/CI 路径" "仓库根：$REPO_ROOT"
else
  scan_refs "$OLD_SYNC_PATTERN" "${SCAN_TARGETS[@]}" > "$TMP_DIR/refs.raw"
  filter_exempt "$TMP_DIR/refs.raw" "$TMP_DIR/refs.filtered"
  if [[ -s "$TMP_DIR/refs.filtered" ]]; then
    fail "L1/L2/L5/L7 静态：活动代码/Cargo/CI 仍有旧同步引用" \
      "命中位置（文件:行号:内容）：" "$(head -n 30 "$TMP_DIR/refs.filtered")"
  else
    pass "L1/L2/L5/L7 静态：活动代码/Cargo/CI 无旧同步引用（mazha-sync / MAZHA_SYNC_TOKEN / MZS0 / /sync/v0/ / validate_sync_inputs 等）"
  fi
fi

# L7：五个旧 crate 的目录必须已删除。
sync_crates="$(find crates -maxdepth 1 -type d -name 'mazha-sync*' -print 2>/dev/null || true)"
if [[ -n "$sync_crates" ]]; then
  fail "L7：crates/ 下仍有 mazha-sync* 目录" "$sync_crates"
else
  pass "L7：crates/ 下无 mazha-sync* 目录"
fi

# L7：桌面旧同步模块文件必须已删除。
desktop_legacy=""
for file in platforms/desktop/src/sync.rs platforms/desktop/src/token_store.rs; do
  [[ -e "$file" ]] && desktop_legacy+="${file}:1 文件仍存在"$'\n'
done
if [[ -n "$desktop_legacy" ]]; then
  fail "L7：桌面旧同步模块文件未删除" "$desktop_legacy"
else
  pass "L7：desktop/src/sync.rs 与 token_store.rs 均不存在"
fi

# L7：根 Cargo.toml 的 workspace members 不得含旧同步 crate。
members_block="$(awk '
  /^[[:space:]]*members[[:space:]]*=/ { inside=1; print NR ":" $0; next }
  inside { print NR ":" $0; if ($0 ~ /^[[:space:]]*\]/) exit }
' Cargo.toml 2>/dev/null || true)"
if [[ -z "$members_block" ]]; then
  fail "L7：根 Cargo.toml 未找到 workspace members 块" "Cargo.toml:1"
else
  member_hits="$(printf '%s\n' "$members_block" | grep -E 'mazha-sync|mazha_sync' || true)"
  if [[ -n "$member_hits" ]]; then
    fail "L7：根 Cargo.toml workspace members 仍含旧同步 crate" "$member_hits"
  else
    pass "L7：根 Cargo.toml workspace members 不含旧同步 crate"
  fi
fi

# L7：CI 工作流不含旧同步引用（含隐藏目录 .github）。
if [[ ! -d .github/workflows ]]; then
  fail "L7：缺少 .github/workflows 目录，无法核对 CI" ".github/workflows:1 目录不存在"
else
  scan_refs "$OLD_SYNC_PATTERN" .github/workflows > "$TMP_DIR/ci.raw"
  filter_exempt "$TMP_DIR/ci.raw" "$TMP_DIR/ci.filtered"
  if [[ -s "$TMP_DIR/ci.filtered" ]]; then
    fail "L7：CI 工作流仍有旧同步引用" "$(head -n 30 "$TMP_DIR/ci.filtered")"
  else
    pass "L7：CI 工作流无旧同步引用"
  fi
fi

# L7：两份历史文档顶部必须写明「历史/归档/舍弃」，防止误当有效契约。
for file in docs/SYNC-SPEC.md docs/SYNC-INTEGRATION-CHECKLIST.md; do
  if [[ ! -f "$file" ]]; then
    fail "L7：历史文档缺失，无法核对归档声明" "${file}:1 文件不存在"
    continue
  fi
  archive_hits="$(head -n 20 "$file" | grep -n -E '历史|归档|舍弃' || true)"
  if [[ -n "$archive_hits" ]]; then
    pass "L7：$(basename "$file") 顶部含归档声明"
  else
    fail "L7：$(basename "$file") 顶部 20 行未见归档声明" "${file}:1 缺少「历史/归档/舍弃」字样"
  fi
done

# L5 静态：刻意验证旧 settings 键被忽略的单测必须存在（运行时判定仍见清单 L5）。
if [[ -f platforms/desktop/src/settings.rs ]] \
  && grep -q 'fn obsolete_sync_keys_are_ignored' platforms/desktop/src/settings.rs; then
  pass "L5 静态：settings.rs 保留 obsolete_sync_keys_are_ignored 旧键忽略单测"
else
  fail "L5 静态：缺少旧键忽略单测" "platforms/desktop/src/settings.rs:1 未找到 obsolete_sync_keys_are_ignored"
fi

# L2 静态：旧状态栏文案与旧「立即同步」命令不得留在活动代码里。
scan_refs "$OLD_UI_PATTERN" crates platforms plugins > "$TMP_DIR/ui.raw"
if [[ -s "$TMP_DIR/ui.raw" ]]; then
  fail "L2 静态：活动代码仍有旧同步文案/命令入口" "$(head -n 30 "$TMP_DIR/ui.raw")"
else
  pass "L2 静态：活动代码无「同步未配置」「立即同步」等旧同步文案/命令"
fi

printf '\n汇总：PASS %d / FAIL %d\n' "$PASS_COUNT" "$FAIL_COUNT"
if (( FAIL_COUNT > 0 )); then
  printf '结论：未通过。请按上方 FAIL 的文件:行号定位残留，勿在未经确认时改动他人文件。\n' >&2
  exit 1
fi
printf '结论：全部通过。运行时 L1/L2/L5/L7 仍按 docs/CLOUD-INTEGRATION-CHECKLIST.md 手工验收。\n'
exit 0
