#!/usr/bin/env python3
"""Duplicate file finder & mover (optimized).

Scans recursively, finds duplicate files by content, keeps the oldest copy,
and moves newer duplicates into a user-chosen folder while preserving their
relative directory structure.

Speed optimizations:
- Group files by size first (only same-size files can be duplicates)
- Use MD5 instead of SHA-256 (faster)
- Partial hash (head+tail) pre-check before full hash
- Parallel hashing with ThreadPoolExecutor
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
import sys
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime
from functools import partial
from pathlib import Path

CHUNK_SIZE = 1024 * 1024  # 1 MiB
PARTIAL_SIZE = 4 * 1024  # 4 KiB head + tail pre-check
MAX_WORKERS = os.cpu_count() or 4


def hash_file(path: Path, full: bool = True) -> str:
    h = hashlib.md5()
    with open(path, "rb") as f:
        if full:
            for chunk in iter(lambda: f.read(CHUNK_SIZE), b""):
                h.update(chunk)
        else:
            size = f.seek(0, os.SEEK_END)
            head_size = min(PARTIAL_SIZE, size)
            f.seek(0)
            h.update(f.read(head_size))
            tail_start = max(0, size - PARTIAL_SIZE)
            f.seek(tail_start)
            h.update(f.read(PARTIAL_SIZE))
    return h.hexdigest()


def collect_files(root: Path, exclude: Path | None = None, verbose: bool = False) -> list[Path]:
    files = []
    exclude_resolved = exclude.resolve() if exclude else None
    for dirpath, dirs, names in os.walk(root):
        # prune the excluded directory so we never scan moved duplicates again
        if exclude_resolved:
            try:
                dp_resolved = Path(dirpath).resolve()
            except OSError:
                dp_resolved = Path(dirpath)
            if dp_resolved == exclude_resolved or exclude_resolved in dp_resolved.parents:
                dirs[:] = []
                continue
            dirs[:] = [
                d
                for d in dirs
                if not (
                    (Path(dirpath) / d).resolve() == exclude_resolved
                    or exclude_resolved in (Path(dirpath) / d).resolve().parents
                )
            ]
        for name in names:
            p = Path(dirpath) / name
            if not p.is_file() or p.is_symlink():
                continue
            if exclude_resolved:
                try:
                    if p.resolve() == exclude_resolved or exclude_resolved in p.resolve().parents:
                        continue
                except OSError:
                    pass
            files.append(p)
            if verbose:
                print(f"[discover] {p}")
    return files


def find_duplicates(root: Path, target_root: Path, verbose: bool = False):
    """Multi-stage duplicate detection: size -> partial hash -> full hash."""
    files = collect_files(root, exclude=target_root, verbose=verbose)
    print(f"[discover done] {len(files)} file(s) found.")

    # Stage 1: group by size
    by_size: dict[int, list[Path]] = defaultdict(list)
    for p in files:
        try:
            by_size[p.stat().st_size].append(p)
        except OSError as exc:
            print(f"[skip] {p}: {exc}")

    size_candidates = {s: ps for s, ps in by_size.items() if len(ps) > 1}
    print(f"[stage 1] {len(size_candidates)} size group(s) with potential duplicates.")

    if not size_candidates:
        print("[scan done] 0 duplicate group(s) found.")
        return {}

    # Stage 2: partial hash (head+tail) within each size group
    partial_groups: dict[str, list[Path]] = defaultdict(list)

    def partial_hash(p: Path) -> tuple[str, Path]:
        try:
            return hash_file(p, full=False), p
        except OSError as exc:
            print(f"[skip] {p}: {exc}")
            return "", p

    with ThreadPoolExecutor(max_workers=MAX_WORKERS) as ex:
        futures = []
        for size, paths in size_candidates.items():
            for p in paths:
                futures.append(ex.submit(partial_hash, p))
        for fut in as_completed(futures):
            digest, p = fut.result()
            if digest:
                partial_groups[digest].append(p)

    partial_candidates = {d: ps for d, ps in partial_groups.items() if len(ps) > 1}
    print(f"[stage 2] {len(partial_candidates)} partial-hash group(s) remaining.")

    if not partial_candidates:
        print("[scan done] 0 duplicate group(s) found.")
        return {}

    # Stage 3: full hash on remaining candidates, in parallel
    full_groups: dict[str, list[Path]] = defaultdict(list)

    full_candidates = [p for ps in partial_candidates.values() for p in ps]

    def full_hash(p: Path) -> tuple[str, Path]:
        try:
            return hash_file(p, full=True), p
        except OSError as exc:
            print(f"[skip] {p}: {exc}")
            return "", p

    with ThreadPoolExecutor(max_workers=MAX_WORKERS) as ex:
        futures = [ex.submit(full_hash, p) for p in full_candidates]
        for fut in as_completed(futures):
            digest, p = fut.result()
            if digest:
                full_groups[digest].append(p)

    groups = {
        h: sorted(ps, key=lambda p: p.stat().st_mtime)
        for h, ps in full_groups.items()
        if len(ps) > 1
    }
    print(f"[scan done] {len(files)} file(s) processed, {len(groups)} duplicate group(s) found.")
    return groups


def move_duplicate(src: Path, root: Path, target_root: Path) -> Path:
    rel = src.relative_to(root)
    dest = target_root / rel
    dest.parent.mkdir(parents=True, exist_ok=True)

    if dest.exists():
        stem = dest.stem
        suffix = dest.suffix
        i = 1
        while dest.exists():
            dest = dest.parent / f"{stem} ({i}){suffix}"
            i += 1

    shutil.move(str(src), str(dest))
    return dest


def main() -> int:
    global MAX_WORKERS
    parser = argparse.ArgumentParser(
        description="Find duplicate files and move newer copies to a target folder."
    )
    parser.add_argument("--root", default=None, help="Folder to scan (default: script folder).")
    parser.add_argument("--target", required=True, help="Folder to move newer duplicates into.")
    parser.add_argument("--dry-run", action="store_true", help="Show what would be moved without moving anything.")
    parser.add_argument("--verbose", action="store_true", help="Show detailed step-by-step process.")
    parser.add_argument("--workers", type=int, default=MAX_WORKERS, help="Number of parallel hashing workers.")
    args = parser.parse_args()

    MAX_WORKERS = args.workers

    script_dir = Path(__file__).resolve().parent
    root = Path(args.root).resolve() if args.root else script_dir
    target_root = Path(args.target).resolve()

    if not root.is_dir():
        print(f"[error] root is not a directory: {root}")
        return 1

    target_root.mkdir(parents=True, exist_ok=True)

    print(f"Scanning: {root}")
    print(f"Workers: {MAX_WORKERS}")
    groups = find_duplicates(root, target_root, verbose=args.verbose)

    if not groups:
        print("No duplicates found.")
        return 0

    total_moved = 0
    total_bytes_saved = 0
    group_idx = 0
    print(f"Found {len(groups)} duplicate group(s).\n")

    for digest, paths in sorted(groups.items()):
        group_idx += 1
        keeper = paths[0]
        duplicates = paths[1:]

        size = keeper.stat().st_size
        mtime = datetime.fromtimestamp(keeper.stat().st_mtime).isoformat(timespec="seconds")

        print(f"[group {group_idx}/{len(groups)}] KEEP : {keeper}  ({size} bytes, {mtime})")
        for dup in duplicates:
            dsize = dup.stat().st_size
            print(f"         MOVE: {dup}  ({dsize} bytes)")
            total_bytes_saved += dsize
            if args.dry_run:
                dest_preview = target_root / dup.relative_to(root)
                print(f"         -> would move to: {dest_preview}")
            else:
                print(f"         -> moving to: {target_root / dup.relative_to(root)}")
                dest = move_duplicate(dup, root, target_root)
                print(f"         -> moved to: {dest}")
            total_moved += 1
        print()

    print("=" * 60)
    print(f"Done. Moved {total_moved} file(s), freeing ~{total_bytes_saved} bytes.")
    if args.dry_run:
        print("(Dry run — nothing was actually moved.)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
