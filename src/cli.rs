//! 命令行逻辑：参数解析、根目录解析、各个子命令的分发。
//!
//! 放在库里而不是二进制里，是因为图形界面也要用它——Tauri 那侧用一个隐藏的
//! `__cli` 模式直接调用 `cli::run()`，保证「界面和命令行永远走同一套逻辑」，
//! 不会出现两边行为不一致。
//!
//! 返回值就是进程退出码：0 成功，2 出错（和 Python 版的 die 一致）。

use std::path::PathBuf;

use crate::{archive, config, doctor, ingest, newcmd, progress, status, ui};

const DEFAULT_ROOT: &str = r"E:\TMP\outputs";

/// Python 版在没有 --root、配置里也没有时用的默认值，这里保持一致。
fn default_root() -> PathBuf {
    if let Ok(v) = std::env::var("PHOTOFLOW_ROOT") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    PathBuf::from(DEFAULT_ROOT)
}

fn usage() -> String {
    format!(
        "photoflow {}（Rust 版）\n\
         \n\
         用法：\n  \
         photoflow new     <批次> [--apply] [--force]\n  \
         photoflow ingest  <源目录> <批次> [--apply] [--dedupe] [--verify]\n  \
         photoflow archive <批次> [--apply]\n  \
         photoflow status  [<批次>]\n  \
         photoflow doctor\n\
         \n\
         通用参数：\n  \
         --root PATH       照片库根目录（默认读配置文件 config，其次 {DEFAULT_ROOT}）\n  \
         --apply           确认清单后真正执行（不加只预演）\n  \
         --progress        输出机器可读的进度行和计划指纹（图形界面用）\n  \
         --expect-plan X   带上预演时的清单指纹，执行前核对\n  \
         --strict          查重时强制全量 SHA-256（默认允许 mtime 快速路径）\n\
         \n\
         会改动文件的命令默认只预演。\n\
         当前目录设置：RAW={} 原图={} 成品={} 归档={} 视频={}\n",
        env!("CARGO_PKG_VERSION"),
        config::dir_name("raw"),
        config::dir_name("jpg"),
        config::dir_name("ed"),
        config::dir_name("arc"),
        config::dir_name("vid"),
    )
}

struct Args {
    cmd: String,
    positional: Vec<String>,
    root: Option<PathBuf>,
    apply: bool,
    progress: bool,
    expect_plan: Option<String>,
    verify: bool,
    dedupe: bool,
    force: bool,
    strict: bool,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    if argv.is_empty() {
        return Err(usage());
    }
    if matches!(argv[0].as_str(), "-h" | "--help" | "help") {
        return Err(usage());
    }

    let mut a = Args {
        cmd: argv[0].clone(),
        positional: Vec::new(),
        root: None,
        apply: false,
        progress: false,
        expect_plan: None,
        verify: false,
        dedupe: false,
        force: false,
        strict: false,
    };

    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        if let Some(rest) = arg.strip_prefix("--root=") {
            a.root = Some(PathBuf::from(rest));
        } else if let Some(rest) = arg.strip_prefix("--expect-plan=") {
            a.expect_plan = Some(rest.to_string());
        } else {
            match arg.as_str() {
                "--apply" => a.apply = true,
                "--progress" => a.progress = true,
                "--verify" => a.verify = true,
                "--dedupe" => a.dedupe = true,
                "--force" => a.force = true,
                "--strict" => a.strict = true,
                "--root" => {
                    i += 1;
                    a.root = Some(PathBuf::from(
                        argv.get(i).ok_or("--root 后面要跟路径")?.clone(),
                    ));
                }
                "--expect-plan" => {
                    i += 1;
                    a.expect_plan = Some(argv.get(i).ok_or("--expect-plan 后面要跟指纹")?.clone());
                }
                other if other.starts_with('-') => {
                    return Err(format!("未知参数：{other}\n\n{}", usage()));
                }
                _ => a.positional.push(arg.clone()),
            }
        }
        i += 1;
    }
    Ok(a)
}

fn resolve_root(a: &Args) -> PathBuf {
    if let Some(r) = &a.root {
        return r.clone();
    }
    if let Some(r) = config::root() {
        return PathBuf::from(r);
    }
    default_root()
}

/// 命令的两种失败：
///   - Fatal：参数、配置或环境问题，整件事没跑成，退出码 2；
///   - Partial：跑完了，但有单项失败（比如某张照片复制失败），退出码 1。
pub enum Failure {
    Fatal(String),
    Partial,
}

/// 父进程关掉管道后，`println!` 会 panic（Broken pipe）。这里把它转成安静退出，
/// 不让 CLI 以 101/panic 收场。
fn install_pipe_guard() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            if msg.contains("Broken pipe") || msg.contains("failed printing to stdout") {
                std::process::exit(130);
            }
            default(info);
        }));
    });
}

/// 跑一次命令行。`argv` 是去掉程序名之后的参数。
pub fn run(argv: Vec<String>) -> i32 {
    install_pipe_guard();
    config::load();

    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            println!("{e}");
            return 2;
        }
    };

    // 配置层面的硬约束：四个目录必须互不相同。会写文件的三个命令一律拒绝执行；
    // doctor 是只读的，留着让人自查。
    if matches!(args.cmd.as_str(), "new" | "ingest" | "archive") {
        if let Some(msg) = config::dirs_conflict() {
            eprintln!("\n{}{}\n", ui::C_ERR, msg);
            return 2;
        }
    }

    progress::enable(args.progress);
    if args.strict || config::strict() {
        // 全局生效：ingest / archive / doctor 的 all same_content 都走全量哈希
        std::env::set_var("PHOTOFLOW_STRICT_HASH", "1");
    }
    let root = resolve_root(&args);

    let result: Result<(), Failure> = match args.cmd.as_str() {
        "new" => match args.positional.as_slice() {
            [batch] => newcmd::run(
                &root,
                batch,
                args.apply,
                args.force,
                args.expect_plan.as_deref(),
            )
            .map_err(Failure::Fatal),
            _ => Err(Failure::Fatal(format!(
                "用法：photoflow new <批次> [--apply] [--force]\n\n{}",
                usage()
            ))),
        },
        "ingest" => match args.positional.as_slice() {
            [src, batch] => ingest::run(
                &root,
                &PathBuf::from(src),
                batch,
                args.apply,
                args.dedupe,
                args.verify,
                args.expect_plan.as_deref(),
            ),
            _ => Err(Failure::Fatal(format!(
                "用法：photoflow ingest <源目录> <批次> [--apply] [--dedupe] [--verify]\n\n{}",
                usage()
            ))),
        },
        "archive" => match args.positional.as_slice() {
            [batch] => archive::run(&root, batch, args.apply, args.expect_plan.as_deref()),
            _ => Err(Failure::Fatal(format!(
                "用法：photoflow archive <批次> [--apply]\n\n{}",
                usage()
            ))),
        },
        "status" => match args.positional.as_slice() {
            [] => status::run(&root, None).map_err(Failure::Fatal),
            [batch] => status::run(&root, Some(batch)).map_err(Failure::Fatal),
            _ => Err(Failure::Fatal(format!(
                "用法：photoflow status [<批次>]\n\n{}",
                usage()
            ))),
        },
        "doctor" => doctor::run(&root).map_err(Failure::Fatal),
        "gui" => Err(Failure::Fatal(
            "这是命令行版。图形界面请用 photoflow-gui（Tauri 那支）。".to_string(),
        )),
        other => Err(Failure::Fatal(format!("未知命令：{other}\n\n{}", usage()))),
    };

    match result {
        Ok(()) => 0,
        // 部分失败：详细错误已经逐条打印过，这里不再重复
        Err(Failure::Partial) => 1,
        Err(Failure::Fatal(msg)) => {
            // 前后各空一行：和 Python 版 die() 的 f"\n{C_ERR}{msg}\n" 对齐
            eprintln!("\n{}{}\n", ui::C_ERR, msg);
            2
        }
    }
}
