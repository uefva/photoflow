//! 批次预览缩略图。
//!
//! Windows 上直接用 Shell 的 `IShellItemImageFactory`——也就是资源管理器显示的
//! 那个缩略图，JPG / HEIC / 装了扩展的 RAW 都能出图，不用自己写解码器。
//! 生成结果按「路径 + 大小 + mtime + 尺寸」缓存成 BMP，浏览器可以直接显示。

use std::path::{Path, PathBuf};

/// 缩略图算法版本：改了 BMP 行序/编码方式就加一，旧缓存自动失效。
const CACHE_VERSION: u32 = 3;

pub fn cached_thumbnail(path: &Path, size: u32) -> Result<Vec<u8>, String> {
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
    let dir = cache_dir();
    let cache = dir.join(format!("{hash}-{size}.bmp"));
    if let Ok(bytes) = std::fs::read(&cache) {
        if !bytes.is_empty() {
            return Ok(bytes);
        }
    }
    let _ = std::fs::create_dir_all(&dir);
    let bytes = render(path, size)?;
    let _ = std::fs::write(&cache, &bytes);
    Ok(bytes)
}

fn cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("photoflow").join("thumbs");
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
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_BIGGERSIZEOK,
        SIIGBF_THUMBNAILONLY,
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
                SIIGBF(SIIGBF_BIGGERSIZEOK.0 | SIIGBF_THUMBNAILONLY.0),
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
    let mut pixels = vec![0u8; w * h * 4];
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
    if lines == 0 {
        return Err("读取缩略图像素失败".into());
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
