//! photoflow 的桌面界面后端。
//!
//! 设计上和 Python 版一样：**界面不自己实现任何文件操作**，只是把参数拼成一条
//! 命令行交给自己（`__cli` 隐藏模式），再把输出流回界面。这样界面和 CLI 永远
//! 走同一套逻辑，不会出现「界面上能跑、命令行跑出来不一样」。
//!
//! 为什么不用进程内直接调库：库函数是往 stdout 打印的，界面要的是结构化事件流。
//! 复用现有的 `@@PROGRESS@@` / `@@PLAN@@` 协议，比把八个模块全改成「接受一个输出
//! 接收器」改动小得多，也保住了「同一套代码、两个入口」这条性质。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use photoflow_rs::{config, naming, timefmt};

/// 界面启动时需要的全部状态。
#[derive(Serialize)]
pub struct UiState {
    pub root: String,
    pub batch: String,
    pub dirs: BTreeMap<String, String>,
    /// 四个目录的显示名，免得界面上再写一遍中文
    pub area_names: BTreeMap<String, String>,
    /// 「恢复默认」要用的出厂目录名
    pub default_dirs: BTreeMap<String, String>,
    /// 配置文件位置（「设置」页显示、以及打开所在目录用）
    pub config_path: String,
    /// 查重严格模式（关掉 mtime 快速路径）
    pub strict: bool,
    /// 配置文件损坏时的原因（界面要显示出来，不能只写 stderr）
    pub config_error: Option<String>,
}

#[tauri::command]
pub fn get_state() -> UiState {
    config::load();
    let mut dirs = BTreeMap::new();
    let mut area_names = BTreeMap::new();
    for key in naming::AREA_KEYS {
        dirs.insert(key.to_string(), config::dir_name(key));
        area_names.insert(key.to_string(), naming::area_name(key).to_string());
    }
    let mut default_dirs = BTreeMap::new();
    for (key, value) in [
        ("raw", naming::DEFAULT_RAW),
        ("jpg", naming::DEFAULT_JPG),
        ("ed", naming::DEFAULT_ED),
        ("arc", naming::DEFAULT_ARC),
        ("vid", naming::DEFAULT_VID),
    ] {
        default_dirs.insert(key.to_string(), value.to_string());
    }

    UiState {
        root: config::root().unwrap_or_default(),
        batch: config::batch(),
        dirs,
        area_names,
        default_dirs,
        config_path: config::config_path().to_string_lossy().to_string(),
        strict: config::strict(),
        config_error: config::load_error(),
    }
}

/// 保存「设置」页：根目录、当前批次、四个目录名。
#[tauri::command]
pub fn save_settings(
    root: String,
    batch: String,
    dirs: BTreeMap<String, String>,
    strict: bool,
) -> Result<(), String> {
    for (key, value) in &dirs {
        if let Some(err) = config::check_dir_setting(value) {
            return Err(format!("{}：{err}", naming::area_name(key)));
        }
    }
    // 四个目录必须互不相同：归档就是「原图目录 → 归档目录」，两者撞在一起会把原图删掉。
    if let Some(msg) = config::dirs_conflict_in(&dirs) {
        return Err(msg);
    }

    config::set_dirs(dirs.into_iter().map(|(k, v)| (k, v.trim().to_string())).collect());
    config::set_root(if root.trim().is_empty() {
        None
    } else {
        Some(root.trim().to_string())
    });
    config::set_batch(batch.trim().to_string());
    config::set_strict(strict);
    config::save().map_err(|e| format!("保存失败：{e}"))
}

/// 刷新批次下拉框：四个业务目录里出现过的批次名，去重后倒序（新的在前）。
#[tauri::command]
pub async fn list_batches(root: String) -> Vec<String> {
    tauri::async_runtime::spawn_blocking(move || list_batches_blocking(root))
        .await
        .unwrap_or_default()
}

fn list_batches_blocking(root: String) -> Vec<String> {
    let root = PathBuf::from(root.trim());
    if root.as_os_str().is_empty() {
        return Vec::new();
    }
    let d = naming::dirs(&root);
    let mut names = BTreeSet::new();
    for folder in [&d.jpg, &d.raw, &d.ed, &d.arc, &d.vid] {
        for n in naming::batch_name_list(folder) {
            names.insert(n);
        }
    }
    let mut v: Vec<String> = names.into_iter().collect();
    v.reverse(); // BTreeSet 是升序，倒过来让最近的在最上面
    v
}

/// 预览里单个文件。路径、大小、日期都原样给前端，界面不自己算。
#[derive(Serialize)]
pub struct BatchFile {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub date: String,
    /// raw / photo / video / other —— 前端用来分组和显示标签
    pub kind: String,
}

/// 一个目录的清单。`total` 是真实总数，`files` 可能被截断。
#[derive(Serialize)]
pub struct DirView {
    pub total: usize,
    pub truncated: bool,
    pub files: Vec<BatchFile>,
}

/// 一个批次的四个目录。
#[derive(Serialize)]
pub struct BatchView {
    pub batch: String,
    pub raw: DirView,
    pub jpg: DirView,
    pub ed: DirView,
    pub arc: DirView,
    pub vid: DirView,
}

/// 单个目录最多返回多少条。批次可能有几千张，一次全塞给前端会把 JSON 和 DOM 都撑爆。
const MAX_PREVIEW_FILES: usize = 2000;

fn dir_view(dir: &Path) -> DirView {
    let (paths, total, truncated) = naming::batch_files(dir, MAX_PREVIEW_FILES);
    let files = paths
        .into_iter()
        .map(|p| {
            let ext = naming::ext_lower(&p);
            let kind = if naming::is_raw_ext(&ext) {
                "raw"
            } else if naming::is_jpg_ext(&ext) {
                "photo"
            } else if naming::is_video_ext(&ext) {
                "video"
            } else {
                "other"
            };
            let md = std::fs::metadata(&p).ok();
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let date = md
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(timefmt::date_of)
                .unwrap_or_default();
            BatchFile {
                name: p
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                path: p.to_string_lossy().to_string(),
                size,
                date,
                kind: kind.to_string(),
            }
        })
        .collect();
    DirView {
        total,
        truncated,
        files,
    }
}

/// 只更新「当前批次」并落盘。界面切换批次时自动调用，避免下次打开又恢复旧值。
#[tauri::command]
pub fn set_batch(batch: String) -> Result<(), String> {
    // 先 load，避免在未初始化的情况下 save 把 root / dirs 覆盖成默认值
    config::load();
    config::set_batch(batch.trim().to_string());
    config::save().map_err(|e| format!("保存配置失败：{e}"))
}

/// 顶部根目录状态：界面只负责显示，判断逻辑放在这里，和 CLI 用同一套目录配置。
#[derive(Serialize)]
pub struct RootStatus {
    /// empty / missing / not_dir / no_raw / ok
    pub state: String,
    pub message: String,
}

#[tauri::command]
pub async fn root_status(root: String) -> RootStatus {
    tauri::async_runtime::spawn_blocking(move || root_status_blocking(root))
        .await
        .unwrap_or_else(|_| RootStatus { state: "missing".into(), message: "读取目录状态失败".into() })
}

fn root_status_blocking(root: String) -> RootStatus {
    let raw = root.trim();
    if raw.is_empty() {
        return RootStatus {
            state: "empty".into(),
            message: String::new(),
        };
    }
    let p = PathBuf::from(raw);
    if !p.exists() {
        return RootStatus {
            state: "missing".into(),
            message: "目录不存在（盘没挂载，或路径打错了）".into(),
        };
    }
    if !p.is_dir() {
        return RootStatus {
            state: "not_dir".into(),
            message: "这个路径是文件，不是目录".into(),
        };
    }
    let d = naming::dirs(&p);
    if !d.raw.is_dir() {
        return RootStatus {
            state: "no_raw".into(),
            message: format!(
                "根目录可用，但还没有 {}（第一次用可以先建批次）",
                config::dir_name("raw")
            ),
        };
    }
    RootStatus {
        state: "ok".into(),
        message: "根目录可用".into(),
    }
}

/// 「看板」页签：单批次的流水线统计。字段和 status 命令同源。
#[derive(Serialize)]
pub struct BatchStatus {
    pub batch: String,
    pub raw: usize,
    pub raw_bytes: u64,
    pub jpg: usize,
    pub jpg_bytes: u64,
    pub ed: usize,
    pub ed_bytes: u64,
    pub ed_other: usize,
    pub arc: usize,
    pub arc_bytes: u64,
    pub vid: usize,
    pub pending: usize,
    pub unedited: usize,
}

#[tauri::command]
pub async fn batch_status(root: String, batch: String) -> Result<BatchStatus, String> {
    tauri::async_runtime::spawn_blocking(move || batch_status_blocking(root, batch))
        .await
        .map_err(|e| format!("任务异常：{e}"))?
}

fn batch_status_blocking(root: String, batch: String) -> Result<BatchStatus, String> {
    let root = PathBuf::from(root.trim());
    if root.as_os_str().is_empty() {
        return Err("还没设置照片库根目录".into());
    }
    if batch.trim().is_empty() {
        return Err("还没填批次名".into());
    }
    let s = photoflow_rs::status::batch_stat(&root, batch.trim())?;
    Ok(BatchStatus {
        batch: s.batch,
        raw: s.raw,
        raw_bytes: s.raw_bytes,
        jpg: s.jpg,
        jpg_bytes: s.jpg_bytes,
        ed: s.ed,
        ed_bytes: s.ed_bytes,
        ed_other: s.ed_other,
        arc: s.arc,
        arc_bytes: s.arc_bytes,
        vid: s.vid,
        pending: s.pending,
        unedited: s.unedited,
    })
}

/// 「批次预览」页签：列出一个批次四个目录里的文件。只读。
#[tauri::command]
pub async fn list_batch(root: String, batch: String) -> Result<BatchView, String> {
    tauri::async_runtime::spawn_blocking(move || list_batch_blocking(root, batch))
        .await
        .map_err(|e| format!("任务异常：{e}"))?
}

fn list_batch_blocking(root: String, batch: String) -> Result<BatchView, String> {
    let root = PathBuf::from(root.trim());
    if root.as_os_str().is_empty() {
        return Err("还没设置照片库根目录".into());
    }
    naming::reset_scan_errors();
    let d = naming::dirs(&root);
    // 用 batch_dir 校验批次名，防止 ../ 之类越界
    let raw = naming::batch_dir(&d.raw, &batch)?;
    let jpg = naming::batch_dir(&d.jpg, &batch)?;
    let ed = naming::batch_dir(&d.ed, &batch)?;
    let arc = naming::batch_dir(&d.arc, &batch)?;
    let vid = naming::batch_dir(&d.vid, &batch)?;

    let view = BatchView {
        batch,
        raw: dir_view(&raw),
        jpg: dir_view(&jpg),
        ed: dir_view(&ed),
        arc: dir_view(&arc),
        vid: dir_view(&vid),
    };
    let errors = naming::take_scan_errors();
    if !errors.is_empty() {
        return Err(format!(
            "读取批次时有个目录读不到（{}），结果不可信。",
            errors[0].display()
        ));
    }
    Ok(view)
}

#[derive(Deserialize)]
pub struct RunRequest {
    /// new / ingest / archive / doctor
    pub cmd: String,
    /// 子命令自己的位置参数（批次名、源目录…）
    pub args: Vec<String>,
    pub root: String,
    pub apply: bool,
    /// 预演时拿到的清单指纹；执行时带回去核对
    pub expect_plan: Option<String>,
}

#[derive(Serialize)]
pub struct RunResult {
    pub code: i32,
    /// 过滤掉哨兵行之后的完整输出
    pub text: String,
    /// 预演产生的清单指纹（执行时为 None）
    pub token: Option<String>,
    /// 是否被用户取消（此时 code 不可靠）
    pub cancelled: bool,
}

#[derive(Serialize, Clone)]
struct ProgressEvent {
    done: u64,
    total: u64,
    label: String,
    /// "个" 或 "B"：界面据此决定显示「37/120」还是「1.2GB/4.0GB」
    unit: String,
}


/// Windows：把子进程放进一个「GUI 退出就杀掉」的 Job Object。
/// 即使界面被任务管理器强杀，CLI 子进程也不会留在后台继续搬文件。
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::atomic::{AtomicPtr, Ordering};

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: u32,
            info: *mut c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    static JOB: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

    fn handle() -> *mut c_void {
        let existing = JOB.load(Ordering::Relaxed);
        if !existing.is_null() {
            return existing;
        }
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                return job;
            }
            let mut info = ExtendedLimitInformation::default();
            info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                return std::ptr::null_mut();
            }
            JOB.store(job, Ordering::Relaxed);
            job
        }
    }

    pub fn attach(child: &Child) {
        let job = handle();
        if job.is_null() {
            return;
        }
        unsafe {
            let _ = AssignProcessToJobObject(job, child.as_raw_handle() as *mut c_void);
        }
    }
}

/// 当前正在跑的子进程 PID（0 表示没有），以及「是否被用户取消」。
static RUN_PID: AtomicU32 = AtomicU32::new(0);
static CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn is_running() -> bool {
    RUN_PID.load(Ordering::Relaxed) != 0
}

/// 取消当前任务：Windows 用 taskkill 连子进程树一起结束，Unix 发 SIGTERM。
/// 返回是否真的找到了正在跑的任务。
#[tauri::command]
pub fn cancel_run() -> bool {
    let pid = RUN_PID.load(Ordering::Relaxed);
    if pid == 0 {
        return false;
    }
    CANCELLED.store(true, Ordering::Relaxed);
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    true
}

/// 跑一次 CLI：把自己当成子进程启动（`__cli` 模式），逐行读输出。
#[tauri::command]
pub async fn run_command(app: AppHandle, req: RunRequest) -> Result<RunResult, String> {
    let exe = std::env::current_exe().map_err(|e| format!("定位自身失败：{e}"))?;

    let mut argv: Vec<String> = vec!["__cli".into(), req.cmd];
    argv.extend(req.args.iter().cloned());
    argv.push("--root".into());
    argv.push(req.root.clone());
    argv.push("--progress".into());
    if let Some(t) = &req.expect_plan {
        argv.push("--expect-plan".into());
        argv.push(t.clone());
    }
    if req.apply {
        argv.push("--apply".into());
    }

    tauri::async_runtime::spawn_blocking(move || run_blocking(app, exe, argv))
        .await
        .map_err(|e| format!("任务异常：{e}"))?
}

fn run_blocking(app: AppHandle, exe: PathBuf, argv: Vec<String>) -> Result<RunResult, String> {
    CANCELLED.store(false, Ordering::Relaxed);
    RUN_PID.store(0, Ordering::Relaxed);
    let mut child = Command::new(&exe)
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动失败：{e}"))?;
    RUN_PID.store(child.id(), Ordering::Relaxed);
    #[cfg(windows)]
    job::attach(&child);

    // stderr 单独一个线程收：正常路径它基本是空的，只有 die 才会写，
    // 但不能不读——管道写满子进程会卡住。
    let stderr = child.stderr.take();
    let err_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s);
        }
        s
    });

    let stdout = child.stdout.take().ok_or("拿不到子进程输出")?;
    let mut text = String::new();
    let mut token = None;

    for line in BufReader::new(stdout).lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if let Some(rest) = line.strip_prefix("@@PROGRESS@@\t") {
            let bits: Vec<&str> = rest.split('\t').collect();
            if bits.len() >= 3 {
                if let (Ok(done), Ok(total)) = (bits[0].parse::<u64>(), bits[1].parse::<u64>()) {
                    let _ = app.emit(
                        "pf-progress",
                        ProgressEvent {
                            done,
                            total,
                            label: bits[2].to_string(),
                            unit: bits.get(3).copied().unwrap_or("个").to_string(),
                        },
                    );
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@PLAN@@\t") {
            let t = rest.trim().to_string();
            token = Some(t.clone());
            let _ = app.emit("pf-plan", t);
            continue;
        }
        let _ = app.emit("pf-line", line.clone());
        text.push_str(&line);
        text.push('\n');
    }

    let status = child.wait().map_err(|e| format!("等待子进程失败：{e}"))?;
    RUN_PID.store(0, Ordering::Relaxed);
    let cancelled = CANCELLED.load(Ordering::Relaxed);
    let err = err_handle.join().unwrap_or_default();
    if !err.trim().is_empty() {
        let _ = app.emit("pf-line", err.clone());
        text.push_str(&err);
        if !err.ends_with('\n') {
            text.push('\n');
        }
    }

    Ok(RunResult {
        code: status.code().unwrap_or(-1),
        text,
        token,
        cancelled,
    })
}

/// 选一个目录（相机卡或照片库根目录）。
#[tauri::command]
pub fn pick_directory(app: AppHandle, title: String) -> Option<String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = app.dialog().file().set_title(&title).blocking_pick_folder();
    picked.and_then(|p| p.into_path().ok()).map(|p: PathBuf| p.to_string_lossy().to_string())
}

/// 系统通知：任务失败、取消，或窗口不在前台时提示完成。
#[tauri::command]
pub fn notify(app: AppHandle, title: String, body: String) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| format!("通知发送失败：{e}"))
}

#[derive(Serialize)]
pub struct ThumbOutcome {
    pub path: String,
    pub cache: Option<String>,
    pub error: Option<String>,
}

/// 批量缩略图：命中缓存直接返回路径；未命中的交给最多 4 个 `__thumb` 子进程并发生成。
/// 子进程崩溃只会让当前这批变成占位，不会把 GUI 一起带走。
#[tauri::command]
pub async fn thumbnails(paths: Vec<String>, size: u32) -> Result<Vec<ThumbOutcome>, String> {
    tauri::async_runtime::spawn_blocking(move || thumbnails_blocking(paths, size))
        .await
        .map_err(|e| format!("缩略图任务异常：{e}"))?
}

fn thumbnails_blocking(paths: Vec<String>, size: u32) -> Result<Vec<ThumbOutcome>, String> {
    let mut results: Vec<Option<ThumbOutcome>> = (0..paths.len()).map(|_| None).collect();
    let mut missing: Vec<(usize, String)> = Vec::new();

    for (i, p) in paths.iter().enumerate() {
        if let Ok(cache) = crate::thumbs::cache_path(Path::new(p), size) {
            if cache.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                results[i] = Some(ThumbOutcome {
                    path: p.clone(),
                    cache: Some(cache.to_string_lossy().to_string()),
                    error: None,
                });
                continue;
            }
        }
        missing.push((i, p.clone()));
    }
    if missing.is_empty() {
        return Ok(results.into_iter().flatten().collect());
    }

    let exe = std::env::current_exe().map_err(|e| format!("定位自身失败：{e}"))?;
    let per = (missing.len() + 3) / 4;
    let mut children: Vec<(Vec<(usize, String)>, std::process::Child)> = Vec::new();
    for chunk in missing.chunks(per.max(1)) {
        let chunk = chunk.to_vec();
        let mut cmd = Command::new(&exe);
        cmd.arg("__thumb")
            .arg(size.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (_, p) in &chunk {
            cmd.arg(p);
        }
        match cmd.spawn() {
            Ok(child) => {
                #[cfg(windows)]
                job::attach(&child);
                children.push((chunk, child));
            }
            Err(e) => {
                for (i, p) in chunk {
                    results[i] = Some(ThumbOutcome {
                        path: p,
                        cache: None,
                        error: Some(format!("启动缩略图进程失败：{e}")),
                    });
                }
            }
        }
    }

    for (chunk, child) in children {
        // Shell/RAW 解码器偶尔会挂住。给每个子进程一个 30 秒上限，
        // 超时就 taskkill，避免一个坏文件把整批缩略图永远卡在“加载中”。
        let pid = child.id();
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        std::thread::spawn(move || {
            for _ in 0..300 {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            #[cfg(windows)]
            {
                let pid = pid.to_string();
                let _ = Command::new("taskkill")
                    .args(["/PID", pid.as_str(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(not(windows))]
            let _ = pid;
        });
        let waited = child.wait_with_output();
        done.store(true, Ordering::Relaxed);
        let output = match waited {
            Ok(o) => o,
            Err(e) => {
                for (i, p) in chunk {
                    results[i] = Some(ThumbOutcome {
                        path: p,
                        cache: None,
                        error: Some(format!("缩略图进程失败：{e}")),
                    });
                }
                continue;
            }
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut map: std::collections::HashMap<String, (Option<String>, Option<String>)> =
            std::collections::HashMap::new();
        for line in text.lines() {
            let mut bits = line.splitn(3, '\t');
            match (bits.next(), bits.next(), bits.next()) {
                (Some("OK"), Some(cache), Some(src)) => {
                    map.insert(src.to_string(), (Some(cache.to_string()), None));
                }
                (Some("ERR"), Some(src), Some(msg)) => {
                    map.insert(src.to_string(), (None, Some(msg.to_string())));
                }
                _ => {}
            }
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        for (i, p) in chunk {
            let (cache, error) = match map.remove(&p) {
                Some((cache, error)) => (cache, error),
                None => (
                    None,
                    Some(if stderr.is_empty() {
                        format!("缩略图子进程异常退出（{}）", output.status)
                    } else {
                        format!("缩略图子进程异常退出：{stderr}")
                    }),
                ),
            };
            results[i] = Some(ThumbOutcome {
                path: p,
                cache,
                error,
            });
        }
    }

    Ok(results.into_iter().flatten().collect())
}

/// 在资源管理器里选中这个文件（不是打开它）。
#[tauri::command]
pub async fn reveal_path(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || reveal_path_blocking(path))
        .await
        .map_err(|e| format!("任务异常：{e}"))?
}

fn reveal_path_blocking(path: String) -> Result<(), String> {
    let p = Path::new(&path);
    if p.as_os_str().is_empty() {
        return Err("路径是空的".into());
    }
    if !p.exists() {
        return Err(format!("路径不存在：{}", p.display()));
    }
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let pidl = ILCreateFromPathW(&HSTRING::from(path.as_str()));
            if pidl.is_null() {
                return Err(format!("无法解析路径：{}", p.display()));
            }
            let result = SHOpenFolderAndSelectItems(pidl, None, 0);
            ILFree(Some(pidl as *const _));
            return result.map_err(|e| format!("打不开资源管理器：{e}"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(p)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打不开：{e}"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(p.parent().unwrap_or(p))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打不开：{e}"))
    }
}

/// 在文件管理器里打开一个路径。
#[tauri::command]
pub async fn open_path(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || open_path_blocking(path))
        .await
        .map_err(|e| format!("任务异常：{e}"))?
}

fn open_path_blocking(path: String) -> Result<(), String> {
    let p = Path::new(&path);
    if p.as_os_str().is_empty() {
        return Err("路径是空的".into());
    }
    if !p.exists() {
        return Err(format!("路径不存在：{}", p.display()));
    }
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let result = unsafe {
            ShellExecuteW(
                None,
                &HSTRING::from("open"),
                &HSTRING::from(path.as_str()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        let code = result.0 as isize;
        if code <= 32 {
            return Err(format!("打不开（ShellExecute 返回 {code}）：{}", p.display()));
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(p)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打不开：{e}"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(p)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打不开：{e}"))
    }
}
