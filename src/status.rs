//! `status`：单批次的流水线视图。只读，不写任何文件。
//!
//! doctor 是全局审计，回答「整个库有没有问题」；status 回答的是
//! 「这个批次走到哪一步了、下一步该干什么」，全部从目录内容推出来，
//! 不需要数据库，也不需要额外状态文件。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::naming::{
    self, batch_dir, batch_name_list, ext_lower, human, is_jpg_ext, is_photo_ext, is_raw_ext,
    is_video_ext, iter_files, stem_lower, stem_raw, strip_ed,
};
use crate::{archive, ui};

#[derive(Default, Clone)]
pub struct BatchStat {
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
    /// 成品目录里有 -ed 成品、原图目录里还留着同格式原图的数量
    pub pending: usize,
    /// 原图目录里没有任何成品指向的照片数
    pub unedited: usize,
}

fn size_of(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn stat_batch(d: &naming::Dirs, batch: &str) -> BatchStat {
    let mut s = BatchStat {
        batch: batch.to_string(),
        ..Default::default()
    };

    for f in iter_files(&d.raw.join(batch)) {
        if is_raw_ext(&ext_lower(&f)) {
            s.raw += 1;
            s.raw_bytes += size_of(&f);
        }
    }

    // 原图索引：主名 -> 扩展名列表，给下面的「已修未归档」判定用
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for f in iter_files(&d.jpg.join(batch)) {
        if is_jpg_ext(&ext_lower(&f)) {
            s.jpg += 1;
            s.jpg_bytes += size_of(&f);
            index.entry(stem_lower(&f)).or_default().push(f);
        }
    }

    let mut referenced: HashSet<String> = HashSet::new();
    // 同一张原图可能导出了 -ed 和 -ed2 两个成品，待归档只算一张
    let mut pending_keys: HashSet<(String, String)> = HashSet::new();
    for f in iter_files(&d.ed.join(batch)) {
        let ext = ext_lower(&f);
        let base = match strip_ed(&stem_raw(&f)) {
            Some(b) if archive::is_image_ext(&ext) => b,
            _ => {
                s.ed_other += 1;
                continue;
            }
        };
        s.ed += 1;
        s.ed_bytes += size_of(&f);
        referenced.insert(base.to_lowercase());
        if let Some(cands) = index.get(&base.to_lowercase()) {
            // 扩展名对得上才算「这张原图还没归档」；只剩别的格式说明已经归档过了
            if cands.iter().any(|c| ext_lower(c) == ext) {
                pending_keys.insert((base.to_lowercase(), ext));
            }
        }
    }

    s.pending = pending_keys.len();

    s.unedited = index
        .keys()
        .filter(|stem| !referenced.contains(*stem))
        .count();

    for f in iter_files(&d.arc.join(batch)) {
        if is_photo_ext(&ext_lower(&f)) {
            s.arc += 1;
            s.arc_bytes += size_of(&f);
        }
    }

    for f in iter_files(&d.vid.join(batch)) {
        if is_video_ext(&ext_lower(&f)) {
            s.vid += 1;
        }
    }

    s
}

/// 一个批次的统计。批次名先过路径安全校验。
pub fn batch_stat(root: &Path, batch: &str) -> Result<BatchStat, String> {
    naming::reset_scan_errors();
    let d = naming::check_root(root)?;
    // 只借 batch_dir 做校验，不要求目录真的存在
    batch_dir(&d.raw, batch)?;
    let stat = stat_batch(&d, batch);
    let errors = naming::take_scan_errors();
    if !errors.is_empty() {
        return Err(format!(
            "读取批次时有个目录读不到（{}），结果不可信；请检查网络盘或目录权限。",
            errors[0].display()
        ));
    }
    Ok(stat)
}

/// 所有出现过的批次，从新到旧。
pub fn list_stats(root: &Path) -> Result<Vec<BatchStat>, String> {
    naming::reset_scan_errors();
    let d = naming::check_root(root)?;
    let mut names: BTreeSet<String> = BTreeSet::new();
    for folder in [&d.raw, &d.jpg, &d.ed, &d.arc, &d.vid] {
        names.extend(batch_name_list(folder));
    }
    let mut out: Vec<BatchStat> = names.iter().map(|n| stat_batch(&d, n)).collect();
    let errors = naming::take_scan_errors();
    if !errors.is_empty() {
        return Err(format!(
            "读取批次列表时有个目录读不到（{}），结果不可信；请检查网络盘或目录权限。",
            errors[0].display()
        ));
    }
    out.reverse(); // BTreeSet 升序，倒过来让最近的在前面
    Ok(out)
}

fn hint(s: &BatchStat) -> String {
    if s.raw == 0 && s.jpg == 0 && s.ed == 0 && s.arc == 0 {
        return format!("下一步：photoflow ingest <源目录> {} --apply", s.batch);
    }
    if s.ed == 0 {
        return format!(
            "下一步：选片修图，导出成品（文件名加 -ed）到成品目录，然后跑 photoflow archive {} --apply",
            s.batch
        );
    }
    if s.pending > 0 {
        return format!(
            "下一步：photoflow archive {} --apply（把已修照片的原图移进归档目录）",
            s.batch
        );
    }
    let mut out = String::from("已修照片的原图都已归档。");
    if s.unedited > 0 {
        out.push_str(&format!(
            "原图目录还有 {} 张未修，继续在相册里可见。",
            s.unedited
        ));
    }
    out
}

fn print_one(s: &BatchStat) {
    println!("== 批次 {} ==\n", s.batch);
    println!("已导入（原图） {:>6} 张   {}", s.jpg, human(s.jpg_bytes));
    println!("已修（成品）   {:>6} 张   {}", s.ed, human(s.ed_bytes));
    println!("已归档         {:>6} 张   {}", s.arc, human(s.arc_bytes));
    println!("RAW 底片       {:>6} 个   {}", s.raw, human(s.raw_bytes));
    println!("视频           {:>6} 个", s.vid);
    if s.pending > 0 {
        println!(
            "{}待归档         {:>6} 张   ← 已修，但原图还在原图目录里",
            ui::C_WARN, s.pending
        );
    } else {
        println!("待归档         {:>6} 张", s.pending);
    }
    if s.ed_other > 0 {
        println!(
            "{}成品目录里另有 {} 个认不出的文件（不带 -ed 或不是图片），见 doctor",
            ui::C_INFO, s.ed_other
        );
    }
    if s.jpg == 0 && s.raw > 0 {
        println!(
            "{}只有 RAW、没有原图：相册时间线看的是原图目录，记得把 JPG 也导进来。",
            ui::C_INFO
        );
    }
    println!("\n{}", hint(s));
}

fn print_all(v: &[BatchStat]) {
    if v.is_empty() {
        println!("还没有任何批次。先建一个：photoflow new <批次> --apply");
        return;
    }
    println!("批次\tRAW\t原图\t成品\t归档\t待归档");
    for s in v {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            s.batch, s.raw, s.jpg, s.ed, s.arc, s.pending
        );
    }
    let pending: usize = v.iter().map(|s| s.pending).sum();
    if pending > 0 {
        println!("\n{}共 {} 张已修未归档，挑对应批次跑 archive。", ui::C_WARN, pending);
    }
}

pub fn run(root: &Path, batch: Option<&str>) -> Result<(), String> {
    match batch {
        Some(b) => {
            let s = batch_stat(root, b)?;
            print_one(&s);
        }
        None => {
            let v = list_stats(root)?;
            print_all(&v);
        }
    }
    Ok(())
}
