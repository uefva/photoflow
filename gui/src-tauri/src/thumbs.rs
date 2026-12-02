//! 批次预览缩略图。
//!
//! Windows 上直接用 Shell 的 `IShellItemImageFactory`——也就是资源管理器显示的
//! 那个缩略图，JPG / HEIC / 装了扩展的 RAW 都能出图，不用自己写解码器。
//! 生成结果按「路径 + 大小 + mtime + 尺寸」缓存成 BMP，浏览器可以直接显示。

use std::path::{Path, PathBuf};

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetErrorMode(mode: u32) -> u32;
}

/// 子进程里关掉系统崩溃对话框：Shell 解码器真的崩了就直接退出，
/// 让父进程按“这一批失败”处理，而不是弹一个没人点的错误框把批次卡住。
#[cfg(windows)]
fn hide_crash_dialogs() {
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
}

/// 缩略图算法版本：改了 BMP 行序/编码方式就加一，旧缓存自动失效。
const CACHE_VERSION: u32 = 3;

pub fn cache_path(path: &Path, size: u32) -> Result<PathBuf, String> {
    let md = std::fs::metadata(path).map_err(|e| format!("读不到文件：{e}"))?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key_src = format!(
        "v{CACHE_VERSION}|{}|{}|{}|{}",
        path.to_string_lossy(),
        md.len(),
        mtime,
        size
    );
    let hash = photoflow_rs::sha256::hash_reader(key_src.as_bytes())
        .map(|h| hex(&h))
        .unwrap_or_else(|_| "nohash".into());
    Ok(cache_dir().join(format!("{hash}-{size}.bmp")))
}

/// 确保缓存存在，返回缓存文件路径。前端用 asset 协议直接加载，避免二进制 IPC。
pub fn cached_thumbnail_path(path: &Path, size: u32) -> Result<PathBuf, String> {
    let cache = cache_path(path, size)?;
    if let Ok(md) = std::fs::metadata(&cache) {
        if md.len() > 0 {
            return Ok(cache);
        }
        // 上次可能在 rename 之前就崩了，留下 0 字节文件；先清掉，避免 rename 永远失败
        let _ = std::fs::remove_file(&cache);
    }
    if let Some(parent) = cache.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes = render(path, size)?;
    // 先写临时文件再 rename：子进程中途崩掉也不会留下半截 BMP 被下次当成有效缓存
    let tmp = cache.with_file_name(format!(
        "{}.{}.tmp",
        cache
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "thumb".into()),
        std::process::id()
    ));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("写缓存失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &cache) {
        let _ = std::fs::remove_file(&tmp);
        // 另一个进程可能刚好写好了同一张，缓存存在就以它为准
        if !cache.is_file() {
            return Err(format!("落缓存失败：{e}"));
        }
    }
    Ok(cache)
}

/// 隐藏的 `__thumb` 子进程入口：批量生成缩略图并打印缓存路径。
/// 跑在独立进程里，Shell 解码器崩溃也不会带走 GUI。
pub fn run_helper(args: &[String]) -> i32 {
    #[cfg(windows)]
    hide_crash_dialogs();
    if args.len() < 2 {
        eprintln!("用法：__thumb <尺寸> <文件...>");
        return 2;
    }
    let size: u32 = match args[0].parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("尺寸不合法：{}", args[0]);
            return 2;
        }
    };
    for p in &args[1..] {
        match cached_thumbnail_path(Path::new(p), size) {
            Ok(cache) => println!("OK\t{}\t{}", cache.display(), p),
            Err(e) => println!(
                "ERR\t{}\t{}",
                p,
                e.replace('\t', " ").replace('\n', " ")
            ),
        }
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    0
}

fn cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            // 放在 Tauri 的 app local data 下，asset 协议用 $APPLOCALDATA 就能精确匹配
            return PathBuf::from(base)
                .join("com.photoflow.desktop")
                .join("thumbs");
        }
    }
    std::env::temp_dir().join("photoflow-thumbs")
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(windows)]
fn render(path: &Path, size: u32) -> Result<Vec<u8>, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
    use windows::Win32::System::Com::{CoInitializeEx, IBindCtx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_THUMBNAILONLY,
    };

    let size = size.clamp(64, 1024);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(
            &HSTRING::from(path.to_string_lossy().as_ref()),
            None::<&IBindCtx>,
        )
        .map_err(|e| format!("Shell 打不开这个文件：{e}"))?;
        let hbmp = factory
            .GetImage(
                SIZE {
                    cx: size as i32,
                    cy: size as i32,
                },
                SIIGBF(SIIGBF_THUMBNAILONLY.0),
            )
            .map_err(|e| format!("系统生成不了缩略图（可能缺 HEIC/RAW 扩展）：{e}"))?;
        let out = bmp_from_hbitmap(hbmp);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        out
    }
}

#[cfg(windows)]
unsafe fn bmp_from_hbitmap(
    hbmp: windows::Win32::Graphics::Gdi::HBITMAP,
) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Gdi::{
        GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
        DIB_RGB_COLORS, HDC, HGDIOBJ,
    };

    let mut bm = BITMAP::default();
    let got = GetObjectW(
        HGDIOBJ(hbmp.0),
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bm as *mut _ as *mut _),
    );
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return Err("缩略图尺寸无效".into());
    }
    let w = bm.bmWidth as usize;
    let h = bm.bmHeight as usize;
    let pixels_len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "缩略图尺寸异常".to_string())?;
    if w > 4096 || h > 4096 || pixels_len > 16 * 1024 * 1024 {
        return Err("缩略图尺寸异常（超过 4096×4096）".into());
    }
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: 0,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut pixels = vec![0u8; pixels_len];
    let hdc: HDC = GetDC(None);
    if hdc.0.is_null() {
        return Err("拿不到屏幕 DC".into());
    }
    let lines = GetDIBits(
        hdc,
        hbmp,
        0,
        h as u32,
        Some(pixels.as_mut_ptr() as *mut _),
        &mut bi,
        DIB_RGB_COLORS,
    );
    let _ = ReleaseDC(None, hdc);
    if lines == 0 || lines as usize != h {
        return Err("读取缩略图像素不完整".into());
    }

    // 正高度 GetDIBits 与正高度 BMP 都是自下而上，行序直接照抄。
    // 之前多翻转了一次，导致缩略图上下颠倒。
    let mut bottom_up = vec![0u8; pixels.len()];
    for y in 0..h {
        let src = y * w * 4;
        let dst = y * w * 4;
        bottom_up[dst..dst + w * 4].copy_from_slice(&pixels[src..src + w * 4]);
        for x in 0..w {
            bottom_up[dst + x * 4 + 3] = 255;
        }
    }

    let file_size = 54 + bottom_up.len();
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(bottom_up.len() as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&bottom_up);
    Ok(out)
}

#[cfg(not(windows))]
fn render(_path: &Path, _size: u32) -> Result<Vec<u8>, String> {
    Err("缩略图仅支持 Windows".into())
}
