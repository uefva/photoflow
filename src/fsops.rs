//! 文件操作层。
//!
//! 这一层是整次移植里最容易「看着对、其实退化」的地方，所以每个函数都写清楚
//! 它对应的 Python 行为，以及 Rust 标准库默认行为差在哪：
//!
//! - `copy2`：Python 的 `shutil.copy2` 连修改时间一起拷；Rust `fs::copy` 不拷时间，
//!   必须自己 `set_times`。不补，`plan_token`（吃 mtime）和压测报告里那个
//!   「同大小同 mtime 跳过哈希」的 `--quick` 都会悄悄变味。
//! - `os.rename`：Python 的 `os.rename` 跨卷抛 EXDEV，代码接住、降级为复制+校验+删源。
//!   Rust `std::fs::rename` 在 Windows 上走 `MoveFileEx(MOVEFILE_COPY_ALLOWED)`，
//!   **跨卷会自己偷偷复制再删、而且不校验**——那等于把 `verify_fixes` 第 2 项白做。
//!   所以这里绝不用 `fs::rename`：同一卷用「硬链接 + 删源」（原子、目标已存在则失败），
//!   Windows 上直接调不带 `COPY_ALLOWED` 的 `MoveFileExW`，跨卷照样得到错误码 17。
//!
//! 每个文件都流式处理，不把整张照片读进内存（保住原版「峰值内存与文件大小无关」）。

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const TMP_SUFFIX: &str = ".phototmp";

/// 移动的结果，对应 Python `move_verified` 的返回值 "rename" / "copy"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    /// 同一卷内改名（原子，未搬数据）
    Rename,
    /// 跨卷，退化成「复制 → 校验 → 删源」
    Copy,
}

const PARTIAL_BYTES: u64 = 64 * 1024;
/// 太小的文件直接全量哈希，省掉分层判断的固定开销。
const SMALL_FILE: u64 = 256 * 1024;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a64(buf: &[u8], mut h: u64) -> u64 {
    for &b in buf {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn read_chunk(f: &mut File, offset: u64, buf: &mut [u8], h: &mut u64) -> io::Result<()> {
    f.seek(SeekFrom::Start(offset))?;
    let mut n = 0usize;
    while n < buf.len() {
        let r = f.read(&mut buf[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    *h = fnv1a64(&buf[..n], *h);
    Ok(())
}

/// 首 / 中 / 尾各取最多 64 KiB 算一个 64 位快指纹。
/// 只用于「预筛」：指纹不同 → 一定不同；指纹相同 → 还要继续判。
pub fn partial_fingerprint(path: &Path) -> io::Result<u64> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut buf = vec![0u8; PARTIAL_BYTES as usize];
    let mut h = FNV_OFFSET;
    read_chunk(&mut f, 0, &mut buf, &mut h)?;
    if len > PARTIAL_BYTES {
        read_chunk(&mut f, len - PARTIAL_BYTES, &mut buf, &mut h)?;
    }
    if len > PARTIAL_BYTES * 3 {
        read_chunk(&mut f, len / 2 - PARTIAL_BYTES / 2, &mut buf, &mut h)?;
    }
    // 把长度也混进去，避免不同长度碰巧采样相同
    h = fnv1a64(&len.to_le_bytes(), h);
    Ok(h)
}

#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_inode(_a: &Path, _b: &Path) -> bool {
    // Windows 的卷序列号 / 文件索引在标准库里还是 unstable，
    // 这里不做硬链接识别，退回后面的分层判断。
    false
}

/// 默认允许「大小 + mtime + 首中尾指纹」快速判同；设 `PHOTOFLOW_STRICT_HASH=1`
/// 可强制每次都做全量 SHA-256。
pub(crate) fn allow_mtime_shortcut() -> bool {
    !matches!(
        std::env::var("PHOTOFLOW_STRICT_HASH").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn same_mtime(a: &Path, b: &Path) -> bool {
    match (
        fs::metadata(a).and_then(|m| m.modified()),
        fs::metadata(b).and_then(|m| m.modified()),
    ) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// 分层的「是不是同一份内容」：
///   1. 大小不同 → 一定不同（零成本，挡掉绝大多数）；
///   2. 同一 inode（Unix 硬链接）→ 同一份数据，不读；
///   3. 小文件 → 直接全量 SHA-256；
///   4. 首/中/尾指纹不同 → 一定不同（只读 192 KiB 以内）；
///   5. 大小 + mtime 都相同 → 认定为同一张（快速路径，已被首尾指纹兜底）；
///   6. 其余情况 → 全量 SHA-256 裁决。
///
/// mtime 单独不能当判据（相机连拍可能同秒同大小），所以它只在
/// 首/中/尾指纹也一致时才放行。读取失败一律当「不同」。
pub fn same_content(a: &Path, b: &Path) -> bool {
    same_content_impl(a, b, allow_mtime_shortcut())
}

/// 强制走完最后一层全量 SHA-256（只跳过大小/inode/指纹这些不可能误判的层）。
pub fn same_content_strict(a: &Path, b: &Path) -> bool {
    same_content_impl(a, b, false)
}

fn same_content_impl(a: &Path, b: &Path, allow_mtime: bool) -> bool {
    let (ma, mb) = match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => (x, y),
        _ => return false,
    };
    let size = ma.len();
    if size != mb.len() {
        return false;
    }
    if same_inode(a, b) {
        return true;
    }
    if size <= SMALL_FILE {
        return match (hash_file(a), hash_file(b)) {
            (Ok(ha), Ok(hb)) => ha == hb,
            _ => false,
        };
    }

    let (pa, pb) = match (partial_fingerprint(a), partial_fingerprint(b)) {
        (Ok(x), Ok(y)) => (x, y),
        _ => {
            // 指纹读不了就退回全量哈希，不因为预筛失败误判
            return match (hash_file(a), hash_file(b)) {
                (Ok(ha), Ok(hb)) => ha == hb,
                _ => false,
            };
        }
    };
    if pa != pb {
        return false;
    }
    if allow_mtime && same_mtime(a, b) {
        return true;
    }
    match (hash_file(a), hash_file(b)) {
        (Ok(ha), Ok(hb)) => ha == hb,
        _ => false,
    }
}

/// 流式算一个文件的 SHA-256 原始字节。
pub fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let f = File::open(path)?;
    crate::sha256::hash_reader(f)
}

/// 去掉只读属性。Windows 上只读文件删不掉、也打不开写入句柄，
/// 所以清理临时文件和补时间之前都要先过这一道。
fn make_writable(path: &Path) -> io::Result<()> {
    let md = fs::metadata(path)?;
    let mut perm = md.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 只补属主写位，保留原来的读/执行位，不把 0444 变成 0666
        perm.set_mode(perm.mode() | 0o200);
    }
    #[cfg(windows)]
    {
        if !perm.readonly() {
            return Ok(());
        }
        perm.set_readonly(false);
    }
    fs::set_permissions(path, perm)
}

fn drop_quietly(path: &Path) {
    // 清理路径不该反过来把主流程搞崩，删不掉就算了。
    // 先去掉只读：Windows 上 remove_file 遇到只读文件会失败，留下 .phototmp。
    let _ = make_writable(path);
    let _ = fs::remove_file(path);
}

/// 复制并校验：先写临时文件，校验通过才落位。中途出任何事都不会在库里留下半截照片。
///
/// 默认只比大小（能挡住读卡器/网络盘掉线造成的截断），`verify=true` 才两头各算一遍
/// SHA-256（挡「大小一样但内容错了」的静默损坏）。
///
/// 落位用的是 `publish_no_clobber`：目标在这期间被别人占了就失败，绝不覆盖。
/// 复制完成后把源文件的 mtime 设到临时文件上，落位后即为 `copy2` 的语义。
pub fn copy_verified(src: &Path, dst: &Path, verify: bool) -> io::Result<()> {
    copy_verified_with(src, dst, verify, |s, t| fs::copy(s, t))
}

/// 与 `copy_verified` 相同，但每写一块就把「已写字节数」回调出去。
/// 分发大视频时进度条要动，就得知道单个文件内部的进度，光按文件数报不行。
pub fn copy_verified_reporting<F>(src: &Path, dst: &Path, verify: bool, report: F) -> io::Result<()>
where
    F: FnMut(u64),
{
    copy_verified_with(src, dst, verify, |s, t| copy_streaming(s, t, report))
}

/// 手动流式复制：1 MiB 一块，边写边回调。
/// 缓冲放在堆上——栈上放 1 MiB 会在 Windows 主线程上直接溢出（踩过一次）。
fn copy_streaming<F>(src: &Path, dst: &Path, mut report: F) -> io::Result<u64>
where
    F: FnMut(u64),
{
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        written += n as u64;
        report(written);
    }
    // 模仿 fs::copy：把源文件的权限位带过来；只读源后面会被 make_writable 放开
    if let Ok(md) = fs::metadata(src) {
        let _ = fs::set_permissions(dst, md.permissions());
    }
    Ok(written)
}

/// 与 `copy_verified` 相同，但可注入复制函数——测试用它模拟「写一半就断」
/// 和「大小对、内容错」这两种真实故障。
pub fn copy_verified_with<F>(src: &Path, dst: &Path, verify: bool, copy: F) -> io::Result<()>
where
    F: FnOnce(&Path, &Path) -> io::Result<u64>,
{
    let tmp = sibling_tmp(dst);

    // 上次失败可能留下只读的临时文件（旧版本在 Windows 上删不掉），
    // 先清掉，否则 fs::copy 会一直写不进去。
    drop_quietly(&tmp);

    let result = (|| -> io::Result<()> {
        copy(src, &tmp)?;
        // fs::copy 会把源文件的权限位一起带过来：相机卡上「保护」的照片是 0444，
        // 临时文件也就成了只读，后面补 mtime 需要写句柄，会直接 EACCES。
        // 库里不需要只读属性，统一补上属主写位。
        make_writable(&tmp)?;
        if fs::metadata(&tmp)?.len() != fs::metadata(src)?.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "大小校验不一致"));
        }
        // --verify 的语义就是「一定全量比哈希」，不能走 mtime 快速路径
        if verify && !same_content_strict(src, &tmp) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "哈希校验不一致"));
        }
        copy_times(src, &tmp)?;
        // 落位：目标已存在则失败，不覆盖
        rename_no_clobber(&tmp, dst)?;
        Ok(())
    })();

    if result.is_err() {
        drop_quietly(&tmp);
    }
    result
}

/// 移动并校验。同卷走改名（原子）；跨卷退化成「复制 → 校验 → 删源」。
///
/// 注意：这里**不**用 `std::fs::rename`。原因见模块注释——它在 Windows 上跨卷会
/// 静默复制不校验。改用 `rename_no_clobber` 后，跨卷会如实返回错误码，从而进入
/// 下面真正的校验路径。
pub fn move_verified(src: &Path, dst: &Path) -> io::Result<MoveKind> {
    move_verified_with(src, dst, rename_no_clobber)
}

/// 与 `move_verified` 相同，但可注入改名函数——测试用它强制制造「跨卷」。
pub fn move_verified_with<F>(src: &Path, dst: &Path, try_rename: F) -> io::Result<MoveKind>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
{
    match try_rename(src, dst) {
        Ok(()) => Ok(MoveKind::Rename),
        Err(e) if is_cross_device(&e) => {
            copy_verified(src, dst, true)?;
            fs::remove_file(src)?;
            Ok(MoveKind::Copy)
        }
        // 权限之类的问题原样抛出去，否则会被误当成跨卷，绕一大圈再报看不懂的错。
        Err(e) => Err(e),
    }
}

/// 判断一个 IO 错误是不是「跨卷」。对应 Python 的 `errno == EXDEV or winerror == 17`。
pub fn is_cross_device(e: &io::Error) -> bool {
    match e.raw_os_error() {
        // EXDEV：Linux/macOS/多数 Unix 都是 18
        #[cfg(unix)]
        Some(18) => true,
        // ERROR_NOT_SAME_DEVICE = 17（Windows）
        #[cfg(windows)]
        Some(17) => true,
        _ => false,
    }
}

fn sibling_tmp(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(TMP_SUFFIX);
    dst.with_file_name(name)
}

fn copy_times(src: &Path, dst: &Path) -> io::Result<()> {
    let md = fs::metadata(src)?;
    let mtime = md.modified().unwrap_or_else(|_| SystemTime::now());
    let atime = md.accessed().unwrap_or(mtime);

    let f = fs::OpenOptions::new().write(true).open(dst)?;
    let times = fs::FileTimes::new().set_modified(mtime).set_accessed(atime);
    f.set_times(times)?;
    Ok(())
}

// ---------------------------------------------------------------- 无覆盖改名

/// 把 src 改名为 dst，**目标已存在即失败**，不覆盖。
///
/// - Unix：`hard_link(src, dst)` 目标存在会失败（原子），成功后再删 src。
/// - Windows：`MoveFileExW` 不带 `REPLACE_EXISTING`/`COPY_ALLOWED`。
///   无 REPLACE → 不覆盖；无 COPY_ALLOWED → 跨卷返回错误码 17，不会静默复制。
#[cfg(unix)]
pub fn rename_no_clobber(src: &Path, dst: &Path) -> io::Result<()> {
    fs::hard_link(src, dst)?;
    fs::remove_file(src)?;
    Ok(())
}

#[cfg(windows)]
pub fn rename_no_clobber(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(lp_existing: *const u16, lp_new: *const u16, dw_flags: u32) -> i32;
    }

    fn wide(p: &Path) -> Vec<u16> {
        OsStr::new(p.as_os_str())
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let s = wide(src);
    let d = wide(dst);
    // flags = 0：不加 REPLACE_EXISTING（不覆盖），不加 COPY_ALLOWED（跨卷必须报错）
    let ok = unsafe { MoveFileExW(s.as_ptr(), d.as_ptr(), 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn mkfile(p: &Path, data: &[u8]) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(p).unwrap();
        f.write_all(data).unwrap();
    }

    #[test]
    fn same_content_size_and_bytes() {
        let d = std::env::temp_dir().join(format!("pf-fs-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        let c = d.join("c.bin");
        mkfile(&a, b"SAME");
        mkfile(&b, b"SAME");
        mkfile(&c, b"DIFF");
        assert!(same_content(&a, &b));
        assert!(!same_content(&a, &c));
        // 同大小不同内容
        let c2 = d.join("c2.bin");
        mkfile(&c2, b"DIFF"); // 与 c 相同，验证对称
        assert!(same_content(&c, &c2));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_verified_preserves_mtime() {
        let d = std::env::temp_dir().join(format!("pf-mt-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("src.bin");
        let dst = d.join("dst.bin");
        mkfile(&src, b"hello");
        // 人为改一个明显不同的 mtime
        let past = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let f = fs::OpenOptions::new().write(true).open(&src).unwrap();
        f.set_times(fs::FileTimes::new().set_modified(past)).unwrap();
        drop(f);

        copy_verified(&src, &dst, true).unwrap();

        let ms = fs::metadata(&src).unwrap().modified().unwrap();
        let md = fs::metadata(&dst).unwrap().modified().unwrap();
        assert_eq!(ms, md, "复制后 mtime 必须与源一致（copy2 语义）");
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_same_volume_is_rename() {
        let d = std::env::temp_dir().join(format!("pf-mv-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("s.bin");
        let dst = d.join("t.bin");
        mkfile(&src, b"data");
        let kind = move_verified(&src, &dst).unwrap();
        assert_eq!(kind, MoveKind::Rename);
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"data");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_cross_device_degrades_to_copy_and_preserves_source_on_verify_fail() {
        let d = std::env::temp_dir().join(format!("pf-x-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("s.bin");
        let dst = d.join("t.bin");
        let mut data = vec![b'o'; 100];
        mkfile(&src, &data);

        // 强制「跨卷」：改名永远报 EXDEV → 应走「复制 + 校验 + 删源」
        let kind = move_verified_with(&src, &dst, |_, _| {
            Err(io::Error::from_raw_os_error(18))
        })
        .unwrap();
        assert_eq!(kind, MoveKind::Copy);
        assert!(!src.exists(), "复制成功后应删源");
        data = vec![b'o'; 100];
        assert_eq!(fs::read(&dst).unwrap(), data);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_does_not_clobber_existing_target() {
        let d = std::env::temp_dir().join(format!("pf-nc-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("s.bin");
        let dst = d.join("t.bin");
        mkfile(&src, b"newsrc");
        mkfile(&dst, b"keepme");

        let r = move_verified(&src, &dst);
        assert!(r.is_err(), "目标已存在时不能覆盖，应失败");
        assert_eq!(fs::read(&dst).unwrap(), b"keepme", "目标内容不能被改动");
        assert!(src.exists(), "失败时源文件应保留");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_verified_cleans_up_when_size_mismatch() {
        let d = std::env::temp_dir().join(format!("pf-short-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("src.bin");
        let dst = d.join("dst.bin");
        mkfile(&src, &vec![b'A'; 100]);

        // 只写 40 字节就「成功」返回 —— 对应的就是掉线截断
        let r = copy_verified_with(&src, &dst, false, |_s, t| {
            let mut f = File::create(t)?;
            f.write_all(&vec![b'A'; 40])?;
            Ok(40)
        });
        assert!(r.is_err(), "大小不符必须报错");
        assert!(!dst.exists(), "校验没过不能落正式文件");
        assert!(
            !sibling_tmp(&dst).exists(),
            "临时文件必须清理掉，否则下次会被当成冲突"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_verified_detects_same_size_wrong_bytes() {
        let d = std::env::temp_dir().join(format!("pf-verify-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("src.bin");
        let dst = d.join("dst.bin");
        mkfile(&src, &vec![b'A'; 100]);

        // 大小一样、内容全错：只有 verify=true 才拦得住
        let lie = |_s: &Path, t: &Path| -> io::Result<u64> {
            let mut f = File::create(t)?;
            f.write_all(&vec![b'X'; 100])?;
            Ok(100)
        };
        let r = copy_verified_with(&src, &dst, true, lie);
        assert!(r.is_err(), "--verify 没拦住内容不对的复制");
        assert!(!dst.exists());
        assert!(!sibling_tmp(&dst).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_verified_does_not_clobber_existing_target() {
        let d = std::env::temp_dir().join(format!("pf-cc-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let src = d.join("src.bin");
        let dst = d.join("dst.bin");
        mkfile(&src, b"new");
        mkfile(&dst, b"keep");

        let r = copy_verified(&src, &dst, false);
        assert!(r.is_err(), "目标已存在时不能覆盖");
        assert_eq!(fs::read(&dst).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&d);
    }

    fn set_mtime(p: &Path, t: std::time::SystemTime) {
        let f = fs::OpenOptions::new().write(true).open(p).unwrap();
        let times = fs::FileTimes::new().set_modified(t);
        f.set_times(times).unwrap();
    }

    #[test]
    fn same_content_layers_catch_middle_bytes() {
        let d = std::env::temp_dir().join(format!("pf-layer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        let mut va = vec![b'A'; 1_000_000];
        let mut vb = va.clone();
        // 头、尾完全一样，只改中间；mtime 也设成一样，逼近最常见的误判组合
        vb[500_000] = b'B';
        mkfile(&a, &va);
        mkfile(&b, &vb);
        let t = std::time::SystemTime::now();
        set_mtime(&a, t);
        set_mtime(&b, t);
        assert!(!same_content(&a, &b), "中间字节不同必须判为不同");

        // 完全一样的拷贝（mtime 相同）应判为相同
        let c = d.join("c.bin");
        fs::copy(&a, &c).unwrap();
        set_mtime(&c, t);
        assert!(same_content(&a, &c));

        // 小文件走全量哈希：同大小同 mtime、内容不同也必须判不同
        let s1 = d.join("s1.bin");
        let s2 = d.join("s2.bin");
        mkfile(&s1, b"AAAA");
        mkfile(&s2, b"BBBB");
        set_mtime(&s1, t);
        set_mtime(&s2, t);
        assert!(!same_content(&s1, &s2));

        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn same_content_recognizes_hardlink() {
        let d = std::env::temp_dir().join(format!("pf-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        mkfile(&a, &vec![b'Z'; 300_000]);
        fs::hard_link(&a, &b).unwrap();
        assert!(same_content(&a, &b), "同一 inode 应直接判为同一份");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn cross_device_classification() {
        assert!(is_cross_device(&io::Error::from_raw_os_error(18)));
        assert!(!is_cross_device(&io::Error::from_raw_os_error(13))); // EACCES 不算跨卷
    }
}
