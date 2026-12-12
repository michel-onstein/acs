//! Build tasks for acs.
//!
//! `cargo xtask dist [--targets a,b] [--out dir]` builds release binaries for
//! every target (DESIGN §8.1, §9):
//!
//! 1. slim builds — Linux targets with `cargo zigbuild` (static musl), macOS
//!    targets with `cargo build` (on a macOS host only);
//! 2. the payload blob: the Linux slim builds, gzip'd;
//! 3. complete Linux builds: slim + appended blob;
//! 4. complete macOS builds: rebuilt with `--features embed-payloads`, then
//!    ad-hoc signed;
//! 5. a size report, failing over budget (slim 1.21 MB, complete 2.42 MB);
//! 6. `source.stamp`, the fingerprint of the sources it built from
//!    (`scripts/source_stamp.sh`), which `scripts/e2e_ssh.sh --no-build`
//!    checks before it reuses the binaries (acs-gb4), and `channel.stamp`,
//!    the releases URL and release key they were built for, which
//!    `cargo xtask package` checks before it packages them (acs-u3qn).
//!
//! `cargo xtask size` is the size check alone, for the gate (acs-i3vj): the
//! two Linux slim builds and the payload blob of steps 1–2, measured against
//! the same budget as step 5 — x86_64 Linux is the tightest target, slim and
//! complete. `cargo xtask bump` runs the same check on the tree it is about to
//! tag, so nothing is tagged over budget (docs/VERSIONING.md, "The size
//! check"). `ACS_SLIM_BUDGET` / `ACS_COMPLETE_BUDGET` lower the budget, to try
//! the refusal; they cannot raise it.
//!
//! `--targets` takes only the targets acs releases ([`LINUX`], [`MAC`]): a
//! typo is refused up front rather than leaving a `dist/` one platform
//! short (acs-u3qn).
//!
//! `cargo xtask bump` releases the next version, `cargo xtask package` makes
//! the release assets and `cargo xtask formula` the Homebrew formula (see
//! `bump.rs`, `package.rs`, `formula.rs` and docs/VERSIONING.md).

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

// What `ACS_DEFAULT_RELEASES_URL` and `ACS_DEFAULT_RELEASE_KEY` mean, the
// same file `build.rs` includes, so `dist` reads them as the build does.
#[path = "../../src/build_channel.rs"]
mod build_channel;
mod bump;
mod channel;
mod formula;
mod package;
mod upstream;

const LINUX: &[&str] = &["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];
const MAC: &[&str] = &["aarch64-apple-darwin", "x86_64-apple-darwin"];
// Raised from 1.1 MB / 2.1 MB to make room for the copy (acs-hofu.9,
// ACSCP_DESIGN §10.4): measured, it added about 64 KB to the slim x86_64
// Linux build and, carried again in both Linux payloads, about 125 KB to the
// complete one, trimmed to 50 KB and 100 KB since (acs-hofu.10); with phase 2
// it ships at about 57 KB and 115 KB, within the copy's own 100 KB of slim
// (DESIGN decision 13, acs-hofu.11). Raised again from 1.15 MB / 2.3 MB for
// port knocking (acs-fode, DESIGN decision 20): trimmed, it measured
// 1,172,624 B slim and 2,351,876 B complete on x86_64 Linux. DESIGN goal 2
// and §8.1 state the same figures.
const SLIM_BUDGET: u64 = 1_210_000;
const COMPLETE_BUDGET: u64 = 2_420_000;

/// The size budget a build is held to: the release one ([`SLIM_BUDGET`],
/// [`COMPLETE_BUDGET`]), or lower to try the refusal (acs-i3vj).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Budget {
    slim: u64,
    complete: u64,
}

impl Budget {
    const RELEASE: Budget = Budget {
        slim: SLIM_BUDGET,
        complete: COMPLETE_BUDGET,
    };

    /// The budget `ACS_SLIM_BUDGET` and `ACS_COMPLETE_BUDGET` ask for, each
    /// in bytes; either unset keeps the release figure. Only ever lower: a
    /// value above the release budget is refused, so no environment can let
    /// an over-budget build through.
    fn lowered(slim: Option<&str>, complete: Option<&str>) -> Result<Budget, String> {
        let pick = |name: &str, value: Option<&str>, max: u64| -> Result<u64, String> {
            let Some(v) = value else { return Ok(max) };
            let n: u64 = v
                .trim()
                .parse()
                .map_err(|_| format!("{name}={v:?} is not a number of bytes"))?;
            if n > max {
                return Err(format!(
                    "{name}={n} would raise the budget past {max}; it can only lower it"
                ));
            }
            Ok(n)
        };
        Ok(Budget {
            slim: pick("ACS_SLIM_BUDGET", slim, Self::RELEASE.slim)?,
            complete: pick("ACS_COMPLETE_BUDGET", complete, Self::RELEASE.complete)?,
        })
    }

    fn from_env() -> Result<Budget, String> {
        let var = |k| std::env::var(k).ok();
        Budget::lowered(
            var("ACS_SLIM_BUDGET").as_deref(),
            var("ACS_COMPLETE_BUDGET").as_deref(),
        )
    }

    /// Whether a build of these sizes is over: at the budget is within it.
    fn over(&self, slim: u64, complete: u64) -> bool {
        slim > self.slim || complete > self.complete
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("dist") => dist(&args[1..]),
        Some("size") if args.len() == 1 => {
            if let Err(e) = Budget::from_env().and_then(|b| size_check(&root(), b)) {
                eprintln!("xtask size: {e}");
                exit(1);
            }
        }
        Some("bump") => {
            if let Err(e) = bump::main(&args[1..]) {
                eprintln!("xtask bump: {e}");
                exit(1);
            }
        }
        Some("formula") => {
            if let Err(e) = formula::main(&args[1..]) {
                eprintln!("xtask formula: {e}");
                exit(1);
            }
        }
        Some("package") => {
            if let Err(e) = package::main(&args[1..]) {
                eprintln!("xtask package: {e}");
                exit(1);
            }
        }
        // The release channel this xtask was built for, in the stamp's form:
        // the key `scripts/update-tap.sh vX.Y.Z` checks a published
        // SHA256SUMS.sig against, so a fork's tap trusts the fork's key with
        // no edit to the script (acs-oxl4).
        Some("channel") if args.len() == 1 => print!("{}", channel::Channel::built().stamp()),
        _ => {
            eprintln!(
                "usage: cargo xtask dist [--targets t1,t2] [--out dir]\n       cargo xtask size\n       cargo xtask bump [--dry-run] [--major|--minor|--patch] (see docs/VERSIONING.md)\n       cargo xtask package --dist DIR --version X.Y.Z --out DIR\n       cargo xtask formula --version X.Y.Z --sums SHA256SUMS [--out FILE]\n       cargo xtask channel"
            );
            exit(2);
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn run(cmd: &mut Command) {
    if let Err(e) = try_run(cmd) {
        eprintln!("xtask: {e}");
        exit(1);
    }
}

fn try_run(cmd: &mut Command) -> Result<(), String> {
    eprintln!("+ {cmd:?}");
    let st = cmd
        .status()
        .map_err(|e| format!("cannot run {:?}: {e}", cmd.get_program()))?;
    if !st.success() {
        return Err(format!("{:?} failed ({st})", cmd.get_program()));
    }
    Ok(())
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

/// A release build of acs for `target` from the tree at `src`, into that
/// tree's own `target/`. `dist` builds this tree; `bump` builds the
/// throwaway worktree it is about to tag.
fn build(src: &Path, target: &str, embed: Option<&Path>) -> Result<PathBuf, String> {
    let linux = target.contains("-linux-");
    let target_dir = src.join("target");
    let mut cmd = Command::new(cargo());
    cmd.current_dir(src).env("CARGO_TARGET_DIR", &target_dir);
    if linux {
        cmd.arg("zigbuild");
    } else {
        cmd.arg("build");
    }
    cmd.args(["--release", "-p", "acs", "--target", target]);
    if let Some(blob) = embed {
        cmd.args(["--features", "embed-payloads"]);
        cmd.env("ACS_PAYLOADS_FILE", blob);
    } else {
        cmd.env_remove("ACS_PAYLOADS_FILE");
    }
    try_run(&mut cmd)?;
    Ok(target_dir.join(target).join("release").join("acs"))
}

/// Step 1 of `dist`: the slim build of each target, read back.
fn slim_builds(src: &Path, targets: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut slim = Vec::new();
    for t in targets {
        let bin = build(src, t, None)?;
        let data = std::fs::read(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
        slim.push((t.clone(), data));
    }
    Ok(slim)
}

/// Step 2 of `dist`: the payload blob of the Linux slim builds, and the
/// gzip'd size of each.
fn payload_blob(slim: &[(String, Vec<u8>)]) -> (Vec<u8>, Vec<usize>) {
    let gz: Vec<(String, Vec<u8>, Vec<u8>)> = slim
        .iter()
        .filter(|(t, _)| t.contains("-linux-"))
        .map(|(t, d)| (t.clone(), d.clone(), gzip(d)))
        .collect();
    let inputs: Vec<acs::payload::Input<'_>> = gz
        .iter()
        .map(|(t, raw, g)| acs::payload::Input {
            target: t,
            raw,
            gz: g,
        })
        .collect();
    let blob = acs::payload::build(&inputs);
    (blob, gz.iter().map(|(_, _, g)| g.len()).collect())
}

/// Step 5 of `dist`: the size report, and whether any build is over.
fn report(rows: &[(String, u64, u64)], blob: usize, gz: &[usize], budget: Budget) -> bool {
    eprintln!();
    eprintln!("{:<32} {:>10} {:>10}", "target", "slim", "complete");
    for (t, s, f) in rows {
        eprintln!("{t:<32} {s:>10} {f:>10}");
    }
    let gz_total: usize = gz.iter().sum();
    eprintln!(
        "payload blob: {blob} bytes ({} gzip'd builds, {gz_total} bytes)",
        gz.len()
    );
    eprintln!(
        "budget: slim ≤ {}, complete ≤ {}",
        budget.slim, budget.complete
    );
    rows.iter().any(|(_, s, f)| budget.over(*s, *f))
}

/// The size check (acs-i3vj): steps 1, 2 and 5 of `dist` for the Linux
/// targets, from the tree at `src`. A Linux complete build is its slim build
/// with the blob appended, exactly as `dist` writes it, so this measures
/// the bytes `dist` would. The macOS builds are left out: they are smaller
/// than x86_64 Linux, slim and complete (DESIGN §8.1), and need a macOS
/// host and a rebuild each.
fn size_check(src: &Path, budget: Budget) -> Result<(), String> {
    let targets: Vec<String> = LINUX.iter().map(|s| s.to_string()).collect();
    let slim = slim_builds(src, &targets)?;
    let (blob, gz) = payload_blob(&slim);
    let rows: Vec<(String, u64, u64)> = slim
        .iter()
        .map(|(t, d)| (t.clone(), d.len() as u64, (d.len() + blob.len()) as u64))
        .collect();
    if report(&rows, blob.len(), &gz, budget) {
        return Err("over the size budget (DESIGN §8.1)".into());
    }
    Ok(())
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut child = Command::new("gzip")
        .args(["-9", "-n", "-c"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("gzip");
    let mut stdin = child.stdin.take().unwrap();
    let input = data.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().expect("gzip output");
    writer.join().unwrap().expect("write to gzip");
    assert!(out.status.success(), "gzip failed");
    out.stdout
}

/// The fingerprint of the sources this build comes from, from
/// `scripts/source_stamp.sh`.
fn source_stamp() -> String {
    let script = root().join("scripts/source_stamp.sh");
    let out = Command::new(&script)
        .current_dir(root())
        .output()
        .unwrap_or_else(|e| {
            eprintln!("xtask: cannot run {}: {e}", script.display());
            exit(1)
        });
    if !out.status.success() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        eprintln!("xtask: {} failed ({})", script.display(), out.status);
        exit(1);
    }
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// A `--targets` list: comma-separated, each one a target acs releases,
/// none twice. Anything else is refused before a build starts — a
/// mistyped triple would otherwise build nothing for it and leave a
/// `dist/` silently a platform short (acs-u3qn).
fn parse_targets(list: &str) -> Result<Vec<String>, String> {
    let mut targets: Vec<String> = Vec::new();
    for t in list.split(',').map(str::trim) {
        if !LINUX.contains(&t) && !MAC.contains(&t) {
            return Err(format!(
                "--targets: {t:?} is not a target acs releases; pick from {}",
                [LINUX, MAC].concat().join(", ")
            ));
        }
        if targets.iter().any(|have| have == t) {
            return Err(format!("--targets: {t} is named twice"));
        }
        targets.push(t.to_string());
    }
    Ok(targets)
}

fn dist(args: &[String]) {
    let mut out = root().join("dist");
    let mut targets: Vec<String> = LINUX.iter().map(|s| s.to_string()).collect();
    if cfg!(target_os = "macos") {
        targets.extend(MAC.iter().map(|s| s.to_string()));
    }
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(value) = it.next() else {
            eprintln!("xtask dist: {a} needs a value");
            exit(2);
        };
        match a.as_str() {
            "--out" => out = PathBuf::from(value),
            "--targets" => {
                targets = parse_targets(value).unwrap_or_else(|why| {
                    eprintln!("xtask dist: {why}");
                    exit(2)
                })
            }
            other => {
                eprintln!("xtask dist: unknown argument {other}");
                exit(2);
            }
        }
    }

    // The channel these binaries are for. `build.rs` bakes in whatever the
    // environment says now; `package` will compare the stamp against what
    // *it* was compiled with. An xtask compiled for one channel and run in
    // another's environment (a cached binary) would record the wrong one,
    // so that is refused here (acs-u3qn).
    let channel = channel::Channel::built();
    let env = channel::Channel::from_env(
        std::env::var("ACS_DEFAULT_RELEASES_URL").ok().as_deref(),
        std::env::var("ACS_DEFAULT_RELEASE_KEY").ok().as_deref(),
    )
    .unwrap_or_else(|why| {
        eprintln!("xtask dist: {why}");
        exit(1)
    });
    if channel != env {
        eprintln!(
            "xtask dist: this xtask was built for releases {} (key {}), but the environment \
             builds for {} (key {}); run it through `cargo xtask` so it is rebuilt",
            channel.releases, channel.key, env.releases, env.key
        );
        exit(1);
    }
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();

    // 0. What we are about to build from, read before the first build so it
    //    describes what cargo actually reads. Written at the very end, so a
    //    build that fails leaves no stamp at all.
    let stamp = source_stamp();

    let budget = Budget::from_env().unwrap_or_else(|why| {
        eprintln!("xtask dist: {why}");
        exit(2)
    });

    // 1. Slim builds.
    let slim = slim_builds(&root(), &targets).unwrap_or_else(|e| {
        eprintln!("xtask: {e}");
        exit(1)
    });

    // 2. Payload blob of the Linux slim builds.
    let (blob, gz) = payload_blob(&slim);
    let blob_path = out.join("payloads.bin");
    std::fs::write(&blob_path, &blob).unwrap();
    let blob_path = std::fs::canonicalize(&blob_path).unwrap();

    // 3./4. Complete builds.
    let mut rows = Vec::new();
    for (t, data) in &slim {
        let dir = out.join(t);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("acs");
        if t.contains("-linux-") {
            let mut full = data.clone();
            full.extend_from_slice(&blob);
            std::fs::write(&dest, &full).unwrap();
        } else {
            let bin = build(&root(), t, Some(&blob_path)).unwrap_or_else(|e| {
                eprintln!("xtask: {e}");
                exit(1)
            });
            std::fs::copy(&bin, &dest).unwrap();
            run(Command::new("codesign").args(["-s", "-", "-f"]).arg(&dest));
            run(Command::new("codesign").arg("-v").arg(&dest));
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
        let slim_len = data.len() as u64;
        let full_len = size(&dest);
        rows.push((t.clone(), slim_len, full_len));
    }

    // 5. Report.
    let over = report(&rows, blob.len(), &gz, budget);
    eprintln!("output: {}", out.display());
    if over {
        eprintln!("xtask: over the size budget");
        exit(1);
    }

    // 6. The source stamp, beside the binaries it describes: it goes into the
    //    directory this run wiped and refilled, last, so it cannot outlive
    //    them and a run that failed leaves none. `scripts/e2e_ssh.sh
    //    --no-build` refuses to reuse a dist/ whose stamp is not this tree's
    //    (acs-gb4).
    std::fs::write(out.join("source.stamp"), format!("{stamp}\n")).unwrap();
    eprintln!("source stamp: {stamp}");
    // The channel, the same way: `cargo xtask package` refuses a dist/ that
    // was built for another one (acs-u3qn).
    std::fs::write(out.join(channel::FILE), channel.stamp()).unwrap();
    eprintln!("channel: releases {}", channel.releases);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget in the decimal megabytes the docs write it in: 1.15 MB.
    fn mb(bytes: u64) -> String {
        let s = format!("{:.3}", bytes as f64 / 1e6);
        format!("{} MB", s.trim_end_matches('0').trim_end_matches('.'))
    }

    /// acs-hofu.9: the budget is stated in three places besides the
    /// constants — this file's doc line, DESIGN goal 2 and DESIGN §8.1 — and
    /// a raise that moves the constants alone leaves the docs promising a
    /// limit `dist` no longer enforces.
    #[test]
    fn the_docs_state_the_budget_dist_enforces() {
        let (slim, complete) = (mb(SLIM_BUDGET), mb(COMPLETE_BUDGET));
        assert_eq!(
            (mb(1_150_000), mb(2_100_000)),
            ("1.15 MB".into(), "2.1 MB".into())
        );
        let this = include_str!("main.rs");
        let doc_line = format!("failing over budget (slim {slim}, complete {complete})");
        assert!(this.contains(&doc_line), "xtask doc: {doc_line}");
        let design = include_str!("../../docs/DESIGN.md");
        let goal = format!("Slim build < {slim}; with the embedded Linux payloads < {complete}.");
        assert!(design.contains(&goal), "DESIGN goal 2: {goal}");
        let table = format!("slim ≤ {slim} and complete ≤ {complete}");
        assert!(design.contains(&table), "DESIGN §8.1: {table}");
    }

    /// acs-i3vj: the comparison `dist`, `size` and `bump` share. At the
    /// budget is within it; one byte over either figure is over.
    #[test]
    fn a_build_over_either_budget_is_over_and_one_at_it_is_not() {
        let b = Budget::RELEASE;
        assert!(!b.over(SLIM_BUDGET - 1, COMPLETE_BUDGET - 1), "under");
        assert!(!b.over(SLIM_BUDGET, COMPLETE_BUDGET), "at");
        assert!(b.over(SLIM_BUDGET + 1, COMPLETE_BUDGET), "slim over");
        assert!(b.over(SLIM_BUDGET, COMPLETE_BUDGET + 1), "complete over");
        // 0.24.0's x86_64 Linux build against the budget it failed
        // (decision 23): over on both counts.
        let old = Budget {
            slim: 1_180_000,
            complete: 2_360_000,
        };
        assert!(old.over(1_192_856, 2_392_626));
        assert!(!Budget::RELEASE.over(1_188_000, 2_382_097), "0.24.1");
    }

    /// The environment may lower the budget, to try the refusal, but never
    /// raise it: a raise would let an over-budget release through.
    #[test]
    fn the_environment_can_lower_the_budget_but_not_raise_it() {
        assert_eq!(Budget::lowered(None, None).unwrap(), Budget::RELEASE);
        assert_eq!(
            Budget::lowered(Some("1000000"), None).unwrap(),
            Budget {
                slim: 1_000_000,
                complete: COMPLETE_BUDGET
            }
        );
        assert_eq!(
            Budget::lowered(Some(&SLIM_BUDGET.to_string()), Some("5")).unwrap(),
            Budget {
                slim: SLIM_BUDGET,
                complete: 5
            }
        );
        let why = Budget::lowered(Some(&(SLIM_BUDGET + 1).to_string()), None).unwrap_err();
        assert!(why.contains("can only lower"), "{why}");
        let why = Budget::lowered(None, Some("99999999")).unwrap_err();
        assert!(why.contains("ACS_COMPLETE_BUDGET"), "{why}");
        let why = Budget::lowered(Some("1.1 MB"), None).unwrap_err();
        assert!(why.contains("not a number"), "{why}");
    }

    #[test]
    fn targets_acs_releases_are_taken_in_order() {
        assert_eq!(
            parse_targets("aarch64-apple-darwin,x86_64-unknown-linux-musl").unwrap(),
            ["aarch64-apple-darwin", "x86_64-unknown-linux-musl"]
        );
        let all = [LINUX, MAC].concat().join(",");
        assert_eq!(parse_targets(&all).unwrap().len(), 4);
    }

    /// acs-u3qn: a typo used to build nothing for that target and leave a
    /// dist/ one platform short.
    #[test]
    fn a_target_acs_does_not_release_is_refused() {
        for bad in [
            "x86_64-unknown-linux-mus",
            "x86_64-unknown-linux-musl,aarch64-apple-darwn",
            "x86_64-unknown-linux-gnu",
            "",
            "x86_64-unknown-linux-musl,",
        ] {
            let why = parse_targets(bad).unwrap_err();
            assert!(why.contains("not a target acs releases"), "{bad:?}: {why}");
        }
        let why = parse_targets("aarch64-apple-darwin,aarch64-apple-darwin").unwrap_err();
        assert!(why.contains("named twice"), "{why}");
    }
}
