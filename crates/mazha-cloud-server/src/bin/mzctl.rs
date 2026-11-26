//! 码札云空间运维命令行 `mzctl`（C7 自部署加固）。
//!
//! 子命令：
//! - `mzctl migrate`：连接 Postgres 并幂等执行全部只增迁移。
//! - `mzctl check`：只读健康检查（迁移版本、核心表行数、资产目录）。
//! - `mzctl backup <目录>`：用 `pg_dump` 导出自定义格式 dump + 资产副本 + 校验清单。
//! - `mzctl verify <目录>`：纯校验备份完整性，不需要数据库。
//! - `mzctl restore <目录>`：先校验再用 `pg_restore` 恢复数据库与资产。
//! - `mzctl bill <self-hosted|starter|pro|auto>`：按服务端用量输出中文计量诊断（C8），只读不扣费。
//!
//! 所有数据库凭据只从环境变量读取；密码通过 `PGPASSWORD` 传给子进程，
//! 绝不出现在命令行参数、日志或备份清单里。

use mazha_cloud_server::billing::{PlanTier, meter, recommend_tier};
use mazha_cloud_server::config::Config;
use mazha_cloud_server::ops::{
    ASSETS_DIR, BackupManifest, DUMP_NAME, MANIFEST_NAME, hash_assets_dir, redact_database_url,
    split_database_url,
};
use mazha_cloud_server::pg::PgStore;
use mazha_cloud_server::store::CloudStore;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 进程入口；任何子命令失败都打印中文原因并以非零码退出，便于脚本判定。
fn main() {
    if let Err(error) = run() {
        eprintln!("mzctl 失败：{error}");
        std::process::exit(1);
    }
}

/// 分派子命令；参数不足时给出完整用法而不猜测默认值。
fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        return Err(usage());
    };
    match command.as_str() {
        // init 是 migrate 的别名：部署文档早期用 init 引导新库，保留别名避免两套口径。
        "init" | "migrate" => {
            reject_extra(args, &command)?;
            migrate()
        }
        "check" => {
            reject_extra(args, "check")?;
            check()
        }
        "verify" => {
            let dir = single_arg(args, "verify")?;
            verify(&dir)
        }
        "backup" => {
            let dir = single_arg(args, "backup")?;
            backup(&dir)
        }
        "restore" => {
            let dir = single_arg(args, "restore")?;
            restore(&dir)
        }
        "bill" => {
            let tier = single_value(args, "bill")?;
            billing(&tier)
        }
        _ => Err(usage()),
    }
}

/// 读取子命令唯一的值参数（非路径），用于 `bill <档位>`。
fn single_value(mut args: impl Iterator<Item = String>, command: &str) -> Result<String, String> {
    let value = args
        .next()
        .ok_or_else(|| format!("{command} 缺少参数；{}", usage()))?;
    reject_extra(args, command)?;
    Ok(value)
}

/// 解析计费档位字符串；`auto` 表示按用量推荐最小档位。
fn parse_tier(raw: &str) -> Result<PlanTier, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "self-hosted" | "self" => Ok(PlanTier::SelfHosted),
        "starter" => Ok(PlanTier::Starter),
        "pro" => Ok(PlanTier::Pro),
        _ => Err(format!(
            "未知档位 {raw}，只支持 self-hosted / starter / pro / auto"
        )),
    }
}

/// `mzctl bill <档位|auto>`：按当前用量生成中文计量诊断（C8 托管准备）。
///
/// 只读诊断，不做任何扣费或写入；自部署 `self-hosted` 档永不判超额。
fn billing(raw: &str) -> Result<(), String> {
    let url = database_url()?;
    let store = PgStore::connect(&url).map_err(|error| error.to_string())?;
    let usage = store.usage_counts().map_err(|error| error.to_string())?;
    let tier = if raw.trim().eq_ignore_ascii_case("auto") {
        recommend_tier(&usage)
    } else {
        parse_tier(raw)?
    };
    let snapshot = meter(tier, &usage);
    println!("计量档位：{}（{}）", tier.display_name(), tier.as_str());
    println!(
        "用量：知识库 {} / 文档 {} / 附件 {} 字节 / 分享 {} / 历史 {}",
        usage.spaces, usage.documents, usage.assets_bytes, usage.shares, usage.revisions
    );
    if snapshot.is_over() {
        for overage in &snapshot.overages {
            println!("超额：{overage}");
        }
    } else {
        println!("未超额；如需建议档位可执行 mzctl bill auto");
    }
    Ok(())
}

/// 固定用法文案；同时作为未知子命令的诊断。
fn usage() -> String {
    "用法：mzctl init|migrate | check | backup <目录> | verify <目录> | restore <目录> | bill <档位|auto>".to_owned()
}

/// 拒绝多余参数：运维命令不接受隐式开关，避免误操作变成静默降级。
fn reject_extra(mut args: impl Iterator<Item = String>, command: &str) -> Result<(), String> {
    match args.next() {
        Some(extra) => Err(format!("{command} 不接受额外参数：{extra}；{}", usage())),
        None => Ok(()),
    }
}

/// 读取子命令唯一的位置参数；路径不做规范化，交由文件系统 API 报错。
fn single_arg(mut args: impl Iterator<Item = String>, command: &str) -> Result<PathBuf, String> {
    let value = args
        .next()
        .ok_or_else(|| format!("{command} 缺少目录参数；{}", usage()))?;
    reject_extra(args, command)?;
    Ok(PathBuf::from(value))
}

/// 读取配置里的连接串；内存后端明确拒绝备份（数据不在磁盘上）。
fn database_url() -> Result<String, String> {
    let config = Config::from_env();
    if config.store_backend != "postgres" {
        return Err(format!(
            "备份/恢复/迁移需要 MAZHA_CLOUD_STORE=postgres，当前为 {}",
            config.store_backend
        ));
    }
    Ok(config.database_url)
}

/// `mzctl migrate`：幂等执行迁移并打印已登记版本。
fn migrate() -> Result<(), String> {
    let url = database_url()?;
    println!("连接数据库：{}", redact_database_url(&url));
    let store = PgStore::connect(&url).map_err(|error| error.to_string())?;
    store.migrate().map_err(|error| error.to_string())?;
    let versions = store
        .applied_migrations()
        .map_err(|error| error.to_string())?;
    println!(
        "迁移完成，已登记版本：{}",
        versions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// `mzctl check`：只读诊断，不执行迁移也不修改任何数据。
fn check() -> Result<(), String> {
    let url = database_url()?;
    println!("连接数据库：{}", redact_database_url(&url));
    let store = PgStore::connect(&url).map_err(|error| error.to_string())?;
    let versions = store
        .applied_migrations()
        .map_err(|error| error.to_string())?;
    if versions.is_empty() {
        return Err("数据库尚未迁移，请先执行 mzctl migrate".to_owned());
    }
    println!(
        "已登记迁移版本：{}",
        versions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let counts = store.table_counts().map_err(|error| error.to_string())?;
    for (table, count) in counts {
        println!("{table}：{count}");
    }
    let assets = PathBuf::from(Config::from_env().data_dir).join(ASSETS_DIR);
    println!(
        "资产目录：{}（{}）",
        assets.display(),
        if assets.is_dir() {
            "存在"
        } else {
            "不存在"
        }
    );
    Ok(())
}

/// `mzctl verify`：纯校验备份清单与文件摘要，不需要数据库。
fn verify(dir: &Path) -> Result<(), String> {
    let manifest = read_verified_manifest(dir)?;
    println!(
        "备份校验通过：版本 {}，创建于 {}，资产 {} 个",
        manifest.format_version,
        manifest.created_at,
        manifest.assets.len()
    );
    Ok(())
}

/// 读取并校验备份目录；`verify`/`restore` 共用同一入口，避免两套判定漂移。
fn read_verified_manifest(dir: &Path) -> Result<BackupManifest, String> {
    let manifest_text = fs::read_to_string(dir.join(MANIFEST_NAME))
        .map_err(|error| format!("读取备份清单失败：{error}"))?;
    let manifest: BackupManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("解析备份清单失败：{error}"))?;
    let dump =
        fs::read(dir.join(DUMP_NAME)).map_err(|error| format!("读取数据库 dump 失败：{error}"))?;
    manifest
        .verify(&dump, &dir.join(ASSETS_DIR))
        .map_err(|error| error.to_string())?;
    Ok(manifest)
}

/// `mzctl backup`：导出数据库与资产，写入校验清单后自校验。
fn backup(dir: &Path) -> Result<(), String> {
    prepare_empty_dir(dir)?;
    let url = database_url()?;
    let (clean_url, password) = split_database_url(&url);
    println!("备份数据库：{}", redact_database_url(&url));

    let dump_path = dir.join(DUMP_NAME);
    let mut dump_command = Command::new("pg_dump");
    dump_command
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(&dump_path)
        .arg(&clean_url)
        .stdin(Stdio::null());
    if let Some(secret) = &password {
        dump_command.env("PGPASSWORD", secret);
    }
    run_checked(&mut dump_command, "pg_dump")?;

    // 资产目录按字节复制到备份目录；hash_assets_dir 随后只扫描副本，
    // 因此运行中的服务继续写入原目录也不会破坏本次备份的一致性。
    let source = PathBuf::from(Config::from_env().data_dir).join(ASSETS_DIR);
    let target = dir.join(ASSETS_DIR);
    copy_assets_recursive(&source, &target)?;
    let assets = hash_assets_dir(&target).map_err(|error| error.to_string())?;

    let dump = fs::read(&dump_path).map_err(|error| format!("读取 dump 失败：{error}"))?;
    let manifest = BackupManifest::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs() as i64),
        &dump,
        assets,
        format!("mzctl {}", env!("CARGO_PKG_VERSION")),
    );
    let manifest_text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("序列化清单失败：{error}"))?;
    fs::write(dir.join(MANIFEST_NAME), manifest_text)
        .map_err(|error| format!("写入清单失败：{error}"))?;
    verify(dir)?;
    println!("备份完成：{}", dir.display());
    Ok(())
}

/// `mzctl restore`：先完整校验，再恢复数据库与资产。
fn restore(dir: &Path) -> Result<(), String> {
    let manifest = read_verified_manifest(dir)?;
    println!(
        "恢复备份：版本 {}，创建于 {}，资产 {} 个",
        manifest.format_version,
        manifest.created_at,
        manifest.assets.len()
    );
    let url = database_url()?;
    let (clean_url, password) = split_database_url(&url);
    println!("恢复目标数据库：{}", redact_database_url(&url));

    let dump_path = dir.join(DUMP_NAME);
    let mut restore_command = Command::new("pg_restore");
    restore_command
        .arg("--clean")
        .arg("--if-exists")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--dbname")
        .arg(&clean_url)
        .arg(&dump_path)
        .stdin(Stdio::null());
    if let Some(secret) = &password {
        restore_command.env("PGPASSWORD", secret);
    }
    run_checked(&mut restore_command, "pg_restore")?;

    let target = PathBuf::from(Config::from_env().data_dir).join(ASSETS_DIR);
    copy_assets_recursive(&dir.join(ASSETS_DIR), &target)?;
    println!("恢复完成；请执行 mzctl check 复核行数。");
    Ok(())
}

/// 备份目录必须不存在或为空：静默混入旧文件会让恢复读到非本清单资产。
fn prepare_empty_dir(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        let mut entries =
            fs::read_dir(dir).map_err(|error| format!("读取备份目录失败：{error}"))?;
        if entries.next().is_some() {
            return Err(format!("备份目录非空，拒绝覆盖：{}", dir.display()));
        }
    } else {
        fs::create_dir_all(dir).map_err(|error| format!("创建备份目录失败：{error}"))?;
    }
    Ok(())
}

/// 递归复制普通文件；遇到符号链接直接拒绝，避免备份把宿主文件带进归档。
fn copy_assets_recursive(source: &Path, target: &Path) -> Result<(), String> {
    if !source.exists() {
        return Ok(());
    }
    if source.is_symlink() || target.is_symlink() {
        return Err(format!("拒绝复制符号链接：{}", source.display()));
    }
    fs::create_dir_all(target).map_err(|error| format!("创建目录失败：{error}"))?;
    for entry in fs::read_dir(source).map_err(|error| format!("读取目录失败：{error}"))? {
        let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取文件类型失败：{error}"))?;
        if file_type.is_symlink() {
            return Err(format!("拒绝复制符号链接：{}", entry.path().display()));
        }
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_assets_recursive(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &destination)
                .map_err(|error| format!("复制 {} 失败：{error}", entry.path().display()))?;
        } else {
            return Err(format!("不支持的特殊文件：{}", entry.path().display()));
        }
    }
    Ok(())
}

/// 执行外部命令并给出中文诊断；stdout/stderr 直接继承，便于运维查看进度。
fn run_checked(command: &mut Command, label: &str) -> Result<(), String> {
    let status = command.status().map_err(|error| {
        format!("执行 {label} 失败：{error}（请确认已安装 PostgreSQL 客户端工具）")
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{label} 退出码 {status}，备份/恢复已中止"))
    }
}
