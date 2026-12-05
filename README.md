# dedupe_tool

Find duplicate files by content, keep the oldest copy, and move newer duplicates into a target folder while preserving their relative directory structure.

There are two implementations of the same tool:

| File | Language | Best for |
|------|----------|----------|
| `dedupe_tool.py` | Python | Quick scripting, no compilation, runs anywhere Python 3 is available |
| `src/main.rs` | Rust | Large scans, production use, single static binary, no runtime dependencies |

Both use the same three-stage detection strategy so results are consistent:

1. **Group by file size** — only same-size files can be duplicates.
2. **Partial hash (MD5 head + tail)** — cheap pre-check to discard most non-matches.
3. **Full hash (MD5)** — confirm true duplicates, then keep the oldest (by mtime) and move the rest.

## Why both versions?

* **Python version** (`dedupe_tool.py`): Zero build step, trivial to edit, ideal for one-off cleanup tasks and environments where installing a Rust toolchain isn't practical. It uses only the standard library plus `ThreadPoolExecutor` for parallel hashing.
* **Rust version** (`src/main.rs`): Compiles to a single, self-contained binary with no interpreter needed. Faster hashing and lower memory overhead on very large file trees, safer concurrency via Rayon, and easier distribution to other machines.

Use whichever fits your workflow — they accept the same options and behave the same way.

## Usage (both versions)

```
dedupe_tool --target <duplicates-folder> [--root <scan-folder>] [--dry-run] [--verbose] [--workers N]
```

* `--root` — folder to scan recursively (defaults to the script/executable folder).
* `--target` — folder where newer duplicates are moved (required).
* `--dry-run` — print what would be moved without moving anything.
* `--verbose` — show detailed step-by-step progress.
* `--workers` — number of parallel hashing workers (defaults to CPU count).

## Python version

Requires Python 3.

```
python dedupe_tool.py --target ./dupes --dry-run
python dedupe_tool.py --root ~/Photos --target ~/dupes
```

## Rust version

### Build

Requires [Rust](https://rustup.rs/) (cargo).

```
cargo build --release
```

The binary is produced at `target/release/dedupe_tool.exe` (Windows) or `target/release/dedupe_tool` (Unix).

### Run

```
./target/release/dedupe_tool --target ./dupes --dry-run
./target/release/dedupe_tool --root ~/Photos --target ~/dupes
```

### Install (optional)

```
cargo install --path .
```

Then `dedupe_tool` is available on your `PATH`.

## Behavior

* Symlinks are skipped.
* Within each duplicate group, the **oldest** file (by modification time) is kept; newer copies are moved.
* Moved files keep their relative path under `--target`.
* If a destination already exists, a ` name (1).ext` style suffix is added to avoid collisions.
* MD5 is used for speed (not cryptographic security); collisions are astronomically unlikely for dedup purposes.

## License

MIT
