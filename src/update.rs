//! GitHub Releases self-update and the 24h background auto-update (on by default).
//!
//! The system `curl` and `tar` only move bytes. This module checks SHA-256 against the release's
//! `SHA256SUMS`, refuses links and unsafe paths before unpacking, proves the new binary runs, and
//! only then swaps it in. Staging lives in the private cache dir, never `/tmp`.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::{
    agents::installed_agents,
    cli::{AutoUpdateMode, is_raw_bypass_env, tool_basename},
    sys, wrapper,
};

type Res<T> = Result<T, String>;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "https://github.com/PedroACFerreira/ZenTest";
const RELEASES: &str = "https://github.com/PedroACFerreira/ZenTest/releases";
const EXE: &str = if cfg!(windows) { "ztest.exe" } else { "ztest" };
const MANAGED: &[&str] =
    &["/nix/store/", "/opt/homebrew/", "/cellar/", "/scoop/", "/chocolatey/", "/winget/"];
const LOCK: &str = "autoupdate.lock";
const LOCK_STALE: Duration = Duration::from_secs(900);
const CHECK_INTERVAL: Duration = Duration::from_secs(86_400);

fn env_str(key: &str) -> Option<String> {
    env::var(key).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn env_is(key: &str, values: &[&str]) -> bool {
    env_str(key).is_some_and(|v| values.iter().any(|x| v.eq_ignore_ascii_case(x)))
}

fn younger_than(path: &Path, age: Duration) -> bool {
    let modified = fs::metadata(path).and_then(|m| m.modified());
    modified.is_ok_and(|t| t.elapsed().is_ok_and(|e| e < age))
}

/// Removes what a killed updater left behind.
fn sweep_stale(dir: &Path, prefix: &str, age: Duration) {
    for path in fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        let ours = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix));
        if ours && !younger_than(&path, age) {
            let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir_all(&path));
        }
    }
}

/// Windows cannot delete a running program, so replaced binaries and shims stay behind as
/// `<tool>.retire.<digits>...` until they have stopped.
fn sweep_retired_binaries(dir: &Path) {
    for ent in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = ent.file_name();
        let is_retired =
            name.to_str().and_then(|n| n.rsplit_once(".retire.")).is_some_and(|(tool, id)| {
                !tool.is_empty()
                    && !id.is_empty()
                    && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'.'))
            });
        if is_retired {
            let _ = fs::remove_file(ent.path());
        }
    }
}

fn config_path() -> Option<PathBuf> {
    Some(sys::user_config_dir()?.join("autoupdate"))
}

/// The environment variable that currently forces auto-update off, if any.
fn env_opt_out() -> Option<&'static str> {
    if env_is("ZTEST_NO_AUTO_UPDATE", &["1", "true", "yes", "on"]) {
        return Some("ZTEST_NO_AUTO_UPDATE");
    }
    env_is("ZTEST_AUTO_UPDATE", &["0", "false", "no", "off"]).then_some("ZTEST_AUTO_UPDATE")
}

pub(crate) fn autoupdate_enabled() -> bool {
    let saved = config_path().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    let is_off = |word: &&str| saved.trim().eq_ignore_ascii_case(word);
    env_opt_out().is_none() && !["off", "false", "0", "disabled"].iter().any(is_off)
}

#[cold]
pub(crate) fn run_auto_update_cmd(mode: AutoUpdateMode) -> i32 {
    let Some(cfg) = config_path() else {
        eprintln!("ztest auto-update: cannot resolve a config directory (is HOME set?)");
        return 1;
    };
    if mode != AutoUpdateMode::Status {
        let body: &[u8] = if mode == AutoUpdateMode::Enable { b"on\n" } else { b"off\n" };
        if let Err(e) = sys::atomic_write_private(&cfg, "cfg", body) {
            eprintln!("ztest auto-update: cannot write {}: {e}", cfg.display());
            return 1;
        }
    }
    let state = if autoupdate_enabled() { "on" } else { "off" };
    let forced = env_opt_out().map_or("none".into(), |key| format!("{key} (forces off)"));
    println!("auto-update: {state}\n  config file:  {}\n  env override: {forced}", cfg.display());
    0
}

#[cold]
pub(crate) fn run_update(check: bool, force: bool, quiet_auto: bool) -> i32 {
    let result = perform_update(check, force);
    if quiet_auto && let Some(root) = sys::cache_base_dir_ref() {
        let _ = fs::remove_file(root.join(LOCK));
    }
    match &result {
        Ok(msg) if !quiet_auto => println!("{msg}"),
        Ok(_) => {}
        Err(e) => eprintln!("ztest update: {e}"),
    }
    i32::from(result.is_err())
}

fn perform_update(check: bool, force: bool) -> Res<String> {
    let tag = latest_tag()?;
    let ver = tag.trim_start_matches('v');
    let latest = parse_semver(ver);
    if latest.is_none() && !force {
        return Err(format!("latest release tag `{tag}` is not a version"));
    }
    if latest.is_some_and(|(_, is_final)| !is_final) && !force {
        return Ok(format!(
            "ztest {VERSION} is up to date (the newest tag, {ver}, is a pre-release; `--force` installs it)"
        ));
    }
    let newer = latest > parse_semver(VERSION);
    if !newer && (check || !force) {
        return Ok(format!("ztest {VERSION} is up to date (latest release: {ver})"));
    }
    if check {
        return Ok(format!("update available: ztest {VERSION} -> {ver} (run `ztest update`)"));
    }
    let os = env::consts::OS;
    if (os.ends_with("bsd") || os == "dragonfly") && env_str("ZTEST_UPDATE_TARGET").is_none() {
        return Err(format!(
            "there are no prebuilt {os} releases; build {ver} from source with `cargo install --locked --git {REPO} --tag {tag}`"
        ));
    }
    let dest = install_target()?;
    let at = dest.display();
    if !force && path_has(&dest, MANAGED) {
        return Err(format!("{at} is package-managed; upgrade it there, or pass `--force`"));
    }
    let base = env_str("ZTEST_UPDATE_BASE_URL").unwrap_or_else(|| format!("{RELEASES}/download"));
    let prefix = format!("{}/{tag}", base.trim_end_matches('/'));
    with_staging(|staging| {
        let sums = staging.join("SHA256SUMS");
        download(&format!("{prefix}/SHA256SUMS"), &sums)?;
        let sums = fs::read_to_string(&sums).map_err(|e| format!("bad SHA256SUMS: {e}"))?;
        for target in target_candidates() {
            let Some(bin) = stage_target(&prefix, &target, &sums, staging)? else { continue };
            let shims = swap_in(&bin, &dest).map_err(|e| format!("cannot replace {at}: {e}"))?;
            // Only agents that have the skill now: a removed one must not come back.
            let agents = installed_agents();
            if !agents.is_empty() && !env_is("ZTEST_SKIP_POST_UPDATE_AGENTS", &["1"]) {
                let mut refresh = Command::new(&dest);
                run(refresh.arg("--agents").args(agents).env("ZTEST_AUTOUPDATE_CHILD", "1"));
            }
            return Ok(format!(
                "updated ztest {VERSION} -> {ver} at {at} ({target}, SHA-256 verified, {shims} copied shim(s) refreshed)"
            ));
        }
        Err(format!("release {ver} has no build that runs on this machine; build from source"))
    })
}

/// `X.Y.Z` plus "is a final release", so `0.2.0-rc.1` sorts below `0.2.0`. Pre-releases are only
/// installed with `--force`, so two of the same version need no order.
fn parse_semver(raw: &str) -> Option<([u64; 3], bool)> {
    let no_build = raw.split('+').next()?;
    let (core, is_final) = no_build.split_once('-').map_or((no_build, true), |(c, _)| (c, false));
    let nums = core.split('.').map(|n| n.parse().ok()).collect::<Option<Vec<u64>>>()?;
    Some((nums.try_into().ok()?, is_final))
}

/// Runs a helper to completion; `Some(stdout)` only when it exits 0.
fn run(cmd: &mut Command) -> Option<String> {
    cmd.env("LC_ALL", "C").env_remove("TAR_OPTIONS").stdin(Stdio::null());
    let out = cmd.output().ok().filter(|out| out.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn curl(url: &str, dest: &Path, extra: &[&str]) -> Option<String> {
    let mut cmd = Command::new("curl");
    cmd.args("-fsSL --proto =https --tlsv1.2 --connect-timeout 10 --max-time 180".split(' '));
    run(cmd.args(extra).arg("-o").arg(dest).arg(url))
}

fn download(url: &str, dest: &Path) -> Res<()> {
    if let Some(local) = url.strip_prefix("file://") {
        let local = if cfg!(windows) { local.trim_start_matches('/') } else { local };
        return fs::copy(local, dest).map(drop).map_err(|e| format!("cannot read {local}: {e}"));
    }
    curl(url, dest, &[]).map(drop).ok_or_else(|| format!("cannot download {url} with `curl`"))
}

/// Follows the web redirect to the newest release: no token, no JSON, and no API rate limit.
fn latest_tag() -> Res<String> {
    if let Some(tag) = env_str("ZTEST_UPDATE_LATEST_TAG") {
        return Ok(tag);
    }
    let null = Path::new(if cfg!(windows) { "NUL" } else { "/dev/null" });
    let url = curl(&format!("{RELEASES}/latest"), null, &["-I", "-w", "%{url_effective}"]);
    let tag = url.as_deref().and_then(|u| u.trim().rsplit_once("/releases/tag/"));
    tag.map(|(_, tag)| tag.to_string())
        .ok_or_else(|| format!("cannot read the latest release from {RELEASES} with `curl`"))
}

/// Release targets for this machine, best first; one that cannot run here gives way to the next.
fn target_candidates() -> Vec<String> {
    if let Some(target) = env_str("ZTEST_UPDATE_TARGET") {
        return vec![target];
    }
    let arch = env::consts::ARCH;
    let libcs = if cfg!(target_env = "musl") { ["musl", "gnu"] } else { ["gnu", "musl"] };
    match env::consts::OS {
        "linux" => libcs.map(|libc| format!("{arch}-unknown-linux-{libc}")).to_vec(),
        "macos" => {
            // An Intel build under Rosetta should move to the native one; a real Intel Mac cannot.
            let mut sysctl = Command::new("sysctl");
            let on_arm = arch != "x86_64"
                || run(sysctl.args(["-n", "sysctl.proc_translated"]))
                    .is_some_and(|s| s.trim() == "1");
            let archs: &[&str] = if on_arm { &["aarch64", "x86_64"] } else { &["x86_64"] };
            archs.iter().map(|a| format!("{a}-apple-darwin")).collect()
        }
        "windows" if arch == "x86_64" => vec!["x86_64-pc-windows-msvc".into()],
        "windows" => vec![format!("{arch}-pc-windows-msvc"), "x86_64-pc-windows-msvc".into()],
        os => vec![format!("{arch}-unknown-{os}")],
    }
}

/// Runs `f` in a private `0700` scratch folder that is removed however `f` ends.
fn with_staging<T>(f: impl FnOnce(&Path) -> Res<T>) -> Res<T> {
    let root = sys::cache_base_dir_ref().ok_or("no private cache directory is available")?;
    sweep_stale(root, "update-stage.", Duration::from_secs(3600));
    let dir =
        root.join(format!("update-stage.{}.{:016x}", std::process::id(), sys::os_csprng_u64()));
    sys::ensure_private_dir_cached(root)
        .and_then(|()| sys::create_private_dir_all(&dir))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let result = f(&dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

/// Downloads, verifies, and unpacks one target. `None` means it is not published or cannot run here,
/// so the next one may; an error (network, checksum, unsafe archive) ends the update.
fn stage_target(prefix: &str, target: &str, sums: &str, dir: &Path) -> Res<Option<PathBuf>> {
    let stem = format!("ztest-{target}");
    let name = format!("{stem}.{}", if target.contains("windows") { "zip" } else { "tar.gz" });
    let listed = sums.lines().find_map(|line| {
        let (hash, file) = line.split_once([' ', '\t'])?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    });
    let Some(want) = listed else { return Ok(None) };
    download(&format!("{prefix}/{name}"), &dir.join(&name))?;
    let got =
        sha256_hex(fs::read(dir.join(&name)).map_err(|e| format!("cannot read {name}: {e}"))?);
    if got != want {
        return Err(format!("SHA-256 mismatch for {name}: expected {want}, got {got}"));
    }
    unpack_binary(dir, &name, &format!("{stem}/{EXE}"))
        .map_err(|e| format!("refusing {name}: {e}"))?;
    let bin = dir.join(stem).join(EXE);
    #[cfg(unix)]
    fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let runs = run(Command::new(&bin).arg("--version")).is_some_and(|o| o.starts_with("ztest "));
    Ok(runs.then_some(bin))
}

fn is_safe_entry(entry: &str) -> bool {
    !entry.is_empty()
        && !entry.starts_with(['/', '\\'])
        && !entry.contains(|c: char| c == ':' || c.is_control())
        && !entry.split(['/', '\\']).any(|seg| seg.trim() == "..")
}

/// Inspects the whole archive, then unpacks only `entry`. Windows ships a `tar` that reads zips.
/// It runs inside the staging dir with relative names: GNU tar reads `:` in a path as a host.
fn unpack_binary(dir: &Path, name: &str, entry: &str) -> Res<()> {
    let tar = |args: &[&str]| run(Command::new("tar").current_dir(dir).args(args));
    let (list, list_long, extract) =
        if name.ends_with(".zip") { ("-tf", "-tvf", "-xof") } else { ("-tzf", "-tvzf", "-xzof") };
    let (Some(names), Some(verbose)) = (tar(&[list, name]), tar(&[list_long, name])) else {
        return Err("corrupt archive, or `tar` is unavailable".into());
    };
    // BSD tar lists hard links as `-... link to ...`; GNU tar marks them `h`.
    let plain = |l: &str| l.starts_with(['-', 'd']) && !l.contains(" link to ");
    if !verbose.lines().all(plain) {
        return Err("it contains links or special files".into());
    }
    if !names.lines().all(is_safe_entry) {
        return Err("it contains unsafe paths".into());
    }
    tar(&[extract, name, entry]).map(drop).ok_or_else(|| format!("cannot unpack {entry} from it"))
}

/// The binary to replace, with symlinks resolved so an update never turns a link into a file.
fn install_target() -> Res<PathBuf> {
    let exe = match env_str("ZTEST_UPDATE_INSTALL_DIR").map(PathBuf::from) {
        Some(dir) => dir.join(EXE),
        None => env::current_exe().map_err(|e| format!("cannot locate ztest: {e}"))?,
    };
    #[cfg(unix)]
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    Ok(exe)
}

/// Case-insensitive, with `/` separators on every OS.
fn path_has(exe: &Path, parts: &[&str]) -> bool {
    let path = exe.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    parts.iter().any(|part| path.contains(part))
}

/// Stages beside `dest`, syncs copied shims first, then swaps. Returns the number of shims synced.
fn swap_in(new_bin: &Path, dest: &Path) -> io::Result<usize> {
    let dir = dest.parent().ok_or(ErrorKind::NotFound)?;
    sweep_stale(dir, ".ztest.stage.", LOCK_STALE);
    sweep_retired_binaries(dir);
    let (pid, nonce) = (std::process::id(), sys::os_csprng_u64() as u32);
    let stage = dir.join(format!(".ztest.stage.{pid}.{nonce:08x}{}", env::consts::EXE_SUFFIX));
    let swap = || -> io::Result<usize> {
        fs::copy(new_bin, &stage)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&stage, fs::Permissions::from_mode(0o755));
        }
        OpenOptions::new().write(true).open(&stage)?.sync_all()?;
        let shims = wrapper::refresh_copied_shims_in_dir(dir, &stage);
        sys::atomic_replace_file(&stage, dest)?;
        Ok(shims)
    };
    swap().inspect_err(|_| drop(fs::remove_file(&stage)))
}

/// The `ztest` binary a background update may replace, or `None` for builds and managed installs.
fn background_exe() -> Option<PathBuf> {
    let mut exe = sys::strip_windows_verbatim(fs::canonicalize(env::current_exe().ok()?).ok()?);
    // A copied shim (`ruff.exe`) would treat `update` as a ruff argument; use the `ztest` beside it.
    let base = tool_basename(exe.file_name()?.to_str()?).to_ascii_lowercase();
    if base != "ztest" && base != "zentest" && !base.starts_with("ztest-") {
        exe = Some(exe.with_file_name(EXE)).filter(|p| p.is_file())?;
    }
    let is_build = path_has(&exe, &["/target/"]) && path_has(&exe, &["/debug/", "/release/"]);
    let ok = env_str("ZTEST_UPDATE_INSTALL_DIR").is_some()
        || (!is_build && !path_has(&exe, MANAGED) && is_replaceable(&exe));
    ok.then_some(exe)
}

fn is_replaceable(exe: &Path) -> bool {
    // The owner check keeps `sudo` from leaving root-owned binaries in a user's folder.
    #[cfg(unix)]
    if !fs::metadata(exe).is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == sys::euid()) {
        return false;
    }
    let probe = exe.with_file_name(format!(".ztest.stage.probe.{}", std::process::id()));
    File::create_new(&probe).is_ok() && fs::remove_file(&probe).is_ok()
}

/// Starts a detached `update --quiet-auto` at most once per interval and never waits for it.
pub(crate) fn maybe_trigger_background_autoupdate() {
    const TEST_ENV: [&str; 5] =
        ["CI", "GITHUB_ACTIONS", "NEXTEST", "RUST_TEST_THREADS", "CARGO_MANIFEST_DIR"];
    let in_test = TEST_ENV.iter().any(|k| env::var_os(k).is_some())
        && !env_is("ZTEST_UPDATE_FORCE_BG_TEST", &["1"]);
    if in_test || is_raw_bypass_env() || env_is("ZTEST_AUTOUPDATE_CHILD", &["1"]) {
        return;
    }
    let Some(root) = sys::cache_base_dir_ref() else { return };
    let (stamp, lock) = (root.join("autoupdate.stamp"), root.join(LOCK));
    // The stamp comes before the config file: on almost every call this `stat` is the whole cost.
    if younger_than(&stamp, CHECK_INTERVAL) || !autoupdate_enabled() {
        return;
    }
    let Some(exe) = background_exe() else { return };
    sweep_stale(root, LOCK, LOCK_STALE);
    if sys::ensure_private_dir_cached(root).is_err() || File::create_new(&lock).is_err() {
        return;
    }
    // Recheck under the lock: another process may have finished a check since the first look.
    let claimed = !younger_than(&stamp, CHECK_INTERVAL)
        && sys::atomic_write_private(&stamp, "stamp", b"checked\n").is_ok();
    if !claimed || spawn_detached_update(&exe, root).is_err() {
        let _ = fs::remove_file(&lock);
    }
}

fn spawn_detached_update(exe: &Path, cwd: &Path) -> io::Result<()> {
    let mut cmd = Command::new(exe);
    // The marker keeps the child from starting a background update of its own.
    cmd.args(["update", "--quiet-auto"]).env("ZTEST_AUTOUPDATE_CHILD", "1").current_dir(cwd);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    sys::restore_file_size_signal();
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
            fn GetHandleInformation(h: *mut core::ffi::c_void, flags: *mut u32) -> i32;
            fn SetHandleInformation(h: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
        }
        // Temporarily clear `HANDLE_FLAG_INHERIT` while spawning the detached updater so it never
        // holds the caller's pipe open, then restore the original inheritance flags for our own
        // foreground child (`direct_exec_tool` / `cmd.status()`)!
        let mut saved: [(*mut core::ffi::c_void, u32, bool); 3] =
            [(core::ptr::null_mut(), 0, false); 3];
        for (slot, id) in saved.iter_mut().zip([-10i32, -11, -12]) {
            let h = unsafe { GetStdHandle(id as u32) };
            let mut flags = 0u32;
            if !h.is_null() && unsafe { GetHandleInformation(h, &mut flags) } != 0 {
                *slot = (h, flags, true);
                if (flags & 1) != 0 {
                    unsafe { SetHandleInformation(h, 1, 0) };
                }
            }
        }
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0200);
        let res = cmd.spawn().map(drop);
        for (h, flags, ok) in saved {
            if ok && (flags & 1) != 0 {
                unsafe { SetHandleInformation(h, 1, 1) };
            }
        }
        res
    }
    #[cfg(not(windows))]
    cmd.spawn().map(drop)
}

/// FIPS 180-4 SHA-256.
fn sha256_hex(mut msg: Vec<u8>) -> String {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    #[rustfmt::skip]
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bits = msg.len() as u64 * 8;
    msg.push(0x80);
    msg.resize((msg.len() + 8).next_multiple_of(64) - 8, 0);
    msg.extend(bits.to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let (x, y) = (w[i - 15], w[i - 2]);
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut s = h;
        for (k, w) in K.iter().zip(w) {
            let [a, b, c, d, e, f, g, last] = s;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = [s1, ch, *k, w].into_iter().fold(last, u32::wrapping_add);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            s = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        h = std::array::from_fn(|i| h[i].wrapping_add(s[i]));
    }
    h.iter().map(|w| format!("{w:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_primitives() {
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let million_a = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";
        assert_eq!(sha256_hex(b"abc".to_vec()), abc);
        assert_eq!(sha256_hex(vec![b'a'; 1_000_000]), million_a);
        // 56 bytes is the shortest message whose padding needs a second block.
        assert!(sha256_hex(vec![b'a'; 56]).starts_with("b35439a4ac6f0948b6d6f9e3c6af0f5f"));
        let order = ["0.1.5-rc.2", "0.1.5", "0.1.10+b.1", "1.0.0"];
        assert!(order.windows(2).all(|w| parse_semver(w[0]) < parse_semver(w[1])));
        assert!(["", "1.2", "1.2.3.4", "1.x.3"].into_iter().all(|v| parse_semver(v).is_none()));
        assert!(is_safe_entry("ztest-x86_64-unknown-linux-gnu/ztest"));
        let bad = ["/etc/passwd", "\\x", "a/../../b", "C:\\x", "..", "a\u{7}b", ""];
        assert!(!bad.into_iter().any(is_safe_entry));
        assert!(path_has(Path::new("C:\\Users\\x\\Scoop\\apps\\ztest\\ztest.exe"), MANAGED));
        assert!(!path_has(Path::new("/home/x/.local/bin/ztest"), MANAGED));
    }
}
