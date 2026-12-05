use anyhow::{bail, Context, Result};
use clap::Parser;
use md5::Context as Md5Context;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use walkdir::WalkDir;

const CHUNK_SIZE: u64 = 1024 * 1024; // 1 MiB
const PARTIAL_SIZE: u64 = 4 * 1024; // 4 KiB head + tail pre-check

#[derive(Parser, Debug)]
#[command(author, version, about = "Find duplicate files and move newer copies to a target folder.", long_about = None)]
struct Args {
    /// Folder to scan (default: folder of this executable).
    #[arg(short = 'r', long = "root", value_name = "ROOT")]
    root: Option<PathBuf>,

    /// Folder to move newer duplicates into.
    #[arg(short = 't', long = "target", value_name = "TARGET")]
    target: PathBuf,

    /// Show what would be moved without moving anything.
    #[arg(short = 'n', long = "dry-run")]
    dry_run: bool,

    /// Show detailed step-by-step process.
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Number of parallel hashing workers.
    #[arg(short = 'w', long = "workers", default_value_t = default_workers())]
    workers: usize,
}

fn default_workers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn hash_file(path: &Path, full: bool) -> Result<String> {
    let mut file = File::open(path)?;
    let mut ctx = Md5Context::new();
    let mut buf = vec![0u8; CHUNK_SIZE as usize];
    if full {
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ctx.consume(&buf[..n]);
        }
    } else {
        let mut head = vec![0u8; PARTIAL_SIZE as usize];
        let n = file.read(&mut head)?;
        ctx.consume(&head[..n]);
        let len = file.metadata()?.len();
        let start = len.saturating_sub(PARTIAL_SIZE);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = vec![0u8; PARTIAL_SIZE as usize];
        let n = file.read(&mut tail)?;
        ctx.consume(&tail[..n]);
    }
    let digest = ctx.finalize();
    Ok(format!("{:x}", digest))
}

fn collect_files(root: &Path, exclude: Option<&Path>, verbose: bool) -> Result<Vec<PathBuf>> {
    let exclude = exclude.unwrap_or(root);
    let mut files: Vec<PathBuf> = WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && !e.file_type().is_symlink())
        .filter(|e| {
            let p = e.path();
            p != exclude && !p.starts_with(exclude)
        })
        .map(|e| e.into_path())
        .collect();
    files.sort();
    if verbose {
        for p in &files {
            println!("[discover] {}", p.display());
        }
    }
    Ok(files)
}

fn find_duplicates(root: &Path, target_root: &Path, verbose: bool) -> Result<HashMap<String, Vec<PathBuf>>> {
    let files = collect_files(root, Some(target_root), verbose)?;
    let file_count = files.len();
    println!("[discover done] {} file(s) found.", file_count);

    // Stage 1: group by size.
    let by_size: HashMap<u64, Vec<PathBuf>> = files
        .into_iter()
        .filter_map(|p| fs::metadata(&p).ok().map(|m| (m.len(), p)))
        .fold(HashMap::new(), |mut acc, (size, p)| {
            acc.entry(size).or_default().push(p);
            acc
        });

    let size_candidates: HashMap<u64, Vec<PathBuf>> = by_size
        .into_iter()
        .filter(|(_, ps)| ps.len() > 1)
        .collect();
    println!(
        "[stage 1] {} size group(s) with potential duplicates.",
        size_candidates.len()
    );

    if size_candidates.is_empty() {
        println!("[scan done] 0 duplicate group(s) found.");
        return Ok(HashMap::new());
    }

    // Stage 2: partial hash (head+tail) within each size group.
    let partial_groups: Mutex<HashMap<String, Vec<PathBuf>>> = Mutex::new(HashMap::new());
    let all_partial: Vec<PathBuf> = size_candidates.values().flatten().cloned().collect();

    all_partial.par_iter().with_min_len(1).for_each(|p| {
        match hash_file(p, false) {
            Ok(digest) => {
                partial_groups
                    .lock()
                    .unwrap()
                    .entry(digest)
                    .or_default()
                    .push(p.clone());
            }
            Err(exc) => eprintln!("[skip] {}: {}", p.display(), exc),
        }
    });

    let partial_groups = partial_groups.into_inner().unwrap();
    let partial_candidates: HashMap<String, Vec<PathBuf>> = partial_groups
        .into_iter()
        .filter(|(_, ps)| ps.len() > 1)
        .collect();
    println!(
        "[stage 2] {} partial-hash group(s) remaining.",
        partial_candidates.len()
    );

    if partial_candidates.is_empty() {
        println!("[scan done] 0 duplicate group(s) found.");
        return Ok(HashMap::new());
    }

    // Stage 3: full hash on remaining candidates, in parallel.
    let full_groups: Mutex<HashMap<String, Vec<PathBuf>>> = Mutex::new(HashMap::new());
    let full_candidates: Vec<PathBuf> = partial_candidates.values().flatten().cloned().collect();

    full_candidates.par_iter().with_min_len(1).for_each(|p| {
        match hash_file(p, true) {
            Ok(digest) => {
                full_groups
                    .lock()
                    .unwrap()
                    .entry(digest)
                    .or_default()
                    .push(p.clone());
            }
            Err(exc) => eprintln!("[skip] {}: {}", p.display(), exc),
        }
    });

    let full_groups = full_groups.into_inner().unwrap();
    let groups: HashMap<String, Vec<PathBuf>> = full_groups
        .into_iter()
        .filter(|(_, ps)| ps.len() > 1)
        .map(|(h, mut ps)| {
            ps.sort_by_key(|p| {
                fs::metadata(p)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH)
            });
            (h, ps)
        })
        .collect();

    println!(
        "[scan done] {} file(s) processed, {} duplicate group(s) found.",
        file_count,
        groups.len()
    );
    Ok(groups)
}

fn move_duplicate(src: &Path, root: &Path, target_root: &Path) -> Result<PathBuf> {
    let rel = src.strip_prefix(root).context("source is not under root")?;
    let mut dest = target_root.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        let stem = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let suffix = dest.extension().and_then(|s| s.to_str()).unwrap_or("");
        let parent = dest.parent().context("destination has no parent")?;
        let mut i = 1u64;
        loop {
            let ext = if suffix.is_empty() {
                format!(" ({})", i)
            } else {
                format!(" ({}).{}", i, suffix)
            };
            let candidate = parent.join(format!("{}{}", stem, ext));
            if !candidate.exists() {
                dest = candidate;
                break;
            }
            i += 1;
        }
    }
    Ok(dest)
}

fn move_file(src: &Path, dest: &Path) -> Result<()> {
    if let Err(_) = fs::rename(src, dest) {
        // Cross-filesystem fallback: copy then remove source.
        fs::copy(src, dest)?;
        fs::remove_file(src)?;
    }
    Ok(())
}

fn format_timestamp(secs: u64) -> String {
    let days = secs / 86400;
    let sec_of_day = secs % 86400;
    let (y, m, d) = civil_from_days(days as i64);
    let h = sec_of_day / 3600;
    let mi = (sec_of_day % 3600) / 60;
    let s = sec_of_day % 60;
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, m, d, h, mi, s)
}

// Howard Hinnant's civil-from-days algorithm (no external date crate needed).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn main() -> Result<()> {
    let args = Args::parse();
    rayon::ThreadPoolBuilder::new()
        .num_threads(args.workers)
        .build_global()
        .context("failed to build rayon thread pool")?;

    let exe_dir = std::env::current_exe()?
        .parent()
        .context("could not get executable directory")?
        .to_path_buf();
    let root = args.root.unwrap_or_else(|| exe_dir.clone());
    let target_root = args.target.clone();

    if !root.is_dir() {
        bail!("root is not a directory: {}", root.display());
    }
    fs::create_dir_all(&target_root)?;

    println!("Scanning: {}", root.display());
    println!("Workers: {}", args.workers);
    let groups = find_duplicates(&root, &target_root, args.verbose)?;

    if groups.is_empty() {
        println!("No duplicates found.");
        return Ok(());
    }

    let mut total_moved = 0u64;
    let mut total_bytes_saved = 0u64;
    println!("Found {} duplicate group(s).\n", groups.len());

    let mut entries: Vec<(String, Vec<PathBuf>)> = groups.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let total_groups = entries.len();
    let mut group_idx = 0usize;
    for (_digest, paths) in &entries {
        group_idx += 1;
        let keeper = &paths[0];
        let duplicates = &paths[1..];
        let size = fs::metadata(keeper)?.len();
        let mtime_secs = fs::metadata(keeper)?
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs();
        println!(
            "[group {}/{}] KEEP : {}  ({} bytes, {})",
            group_idx,
            total_groups,
            keeper.display(),
            size,
            format_timestamp(mtime_secs)
        );
        for dup in duplicates {
            let dsize = fs::metadata(dup)?.len();
            println!("         MOVE: {}  ({} bytes)", dup.display(), dsize);
            total_bytes_saved += dsize;
            if args.dry_run {
                let dest_preview = target_root
                    .join(dup.strip_prefix(&root).context("strip prefix")?);
                println!("         -> would move to: {}", dest_preview.display());
            } else {
                println!(
                    "         -> moving to: {}",
                    target_root
                        .join(dup.strip_prefix(&root).context("strip prefix")?)
                        .display()
                );
                let dest = move_duplicate(dup, &root, &target_root)?;
                move_file(dup, &dest)?;
                println!("         -> moved to: {}", dest.display());
            }
            total_moved += 1;
        }
        println!();
    }

    println!("{}", "=".repeat(60));
    println!(
        "Done. Moved {} file(s), freeing ~{} bytes.",
        total_moved, total_bytes_saved
    );
    if args.dry_run {
        println!("(Dry run — nothing was actually moved.)");
    }
    Ok(())
}
