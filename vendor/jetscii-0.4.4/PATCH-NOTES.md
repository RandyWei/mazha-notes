# jetscii 0.4.4 本地补丁说明（码札专用）

## 来源

上游 crate：`jetscii 0.4.4`（MIT OR Apache-2.0，仓库 https://github.com/shepmaster/jetscii）。
本目录是 crates.io 发布包的逐字副本，仅按下节修改 `src/simd.rs`；版本号、公开 API、Cargo 特性与许可证均保持不变。

## 补丁内容

`src/simd.rs` 中 `PackedCompare<C>` 把控制器的 `CONTROL_BYTE`（trait 关联常量）直接作为 `_mm_cmpestrm` / `_mm_cmpestri` SSE4.2 intrinsic 的 immediate 参数传入。
从较新的 rustc（本项目实测 1.98）起，intrinsic 的 immediate 参数是 const generic，`T::CONTROL_BYTE` 这类泛型参数参与的常量表达式被硬错误拒绝（E0401：`generic parameters may not be used in const operations`），导致 x86_64 目标无法编译。
arm64 走 `src/fallback.rs`（`src/lib.rs` 中 `#[cfg(target_arch = "x86_64")] mod simd;` 不成立）不受影响。

修复照搬上游 0.5.3 的做法：把 immediate 提升为 const generic 参数——

- `struct PackedCompare<T, const CONTROL_BYTE: i32>(T);`
- `unsafe fn find<C, const CONTROL_BYTE: i32>(packed: PackedCompare<C, CONTROL_BYTE>, ...)`
- 两处 intrinsic 调用改传 `CONTROL_BYTE`，两个调用点分别写 `PackedCompare::<_, 0>` 与 `PackedCompare::<_, _SIDD_CMP_EQUAL_ORDERED>`。

`PackedCompareControl::CONTROL_BYTE` 及其两个实现保留（仍提供 `needle`/`needle_len`，移除会破坏内部约定）。语义、搜索结果与性能特征不变。

## 影响范围

只影响 `target_arch = "x86_64"` 且编译 jetscii 的构建；其它架构根本不编译 `simd.rs`。
公开 API 零改动，依赖方 `strong-xml 0.5.0`（约束 `jetscii ^0.4.4`）与 `docx 1.1.2` 无需改动，`Cargo.lock` 中版本仍为 0.4.4，仅来源从 crates.io 变为本目录。

## 启用方式

根 `Cargo.toml` 与 `platforms/desktop/Cargo.toml` 均有 `[patch.crates-io] jetscii = { path = ... }`，两个独立 workspace 自动生效，无需临时配置。
