//! Offline end-to-end self-update tests against a fake `file://` release.

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use common::{TestScratchDir, write_executable, ztest_bin};

const TAG: &str = "v99.0.0";
const TARGET: &str = if cfg!(windows) { "x86_64-pc-windows-msvc" } else { "x86_64-test-unix" };
const EXE: &str = if cfg!(windows) { "ztest.exe" } else { "ztest" };
const SHIM: &str = if cfg!(windows) { "ruff.exe" } else { "ruff" };

struct Fixture {
    sc: TestScratchDir,
    bin: PathBuf,
    release: PathBuf,
}

impl Fixture {
    /// An installed `ztest` plus a copied `ruff` shim, and an empty release folder.
    fn new(label: &str) -> Self {
        let sc = TestScratchDir::new(label);
        let (bin, release) = (sc.path().join("bin"), sc.path().join("releases").join(TAG));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&release).unwrap();
        fs::copy(ztest_bin(), bin.join(EXE)).unwrap();
        fs::copy(ztest_bin(), bin.join(SHIM)).unwrap();
        Self { sc, bin, release }
    }

    fn ztest(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let home = self.sc.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let releases = self.release.parent().unwrap().to_string_lossy().replace('\\', "/");
        let mut cmd = Command::new(self.bin.join(EXE));
        for key in ["ZTEST_AUTO_UPDATE", "ZTEST_NO_AUTO_UPDATE", "ZTEST_CONFIG_DIR", "ZTEST_RAW"] {
            cmd.env_remove(key);
        }
        cmd.args(args)
            .current_dir(self.sc.path())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("config"))
            .env("ZTEST_AGENT_HOME", &home)
            .env("ZTEST_CACHE_DIR", &self.sc.cache_dir)
            .env("TMPDIR", &self.sc.tmp_dir)
            .env("ZTEST_UPDATE_BASE_URL", format!("file:///{}", releases.trim_start_matches('/')))
            .env("ZTEST_UPDATE_LATEST_TAG", TAG)
            .env("ZTEST_UPDATE_TARGET", TARGET)
            .env("ZTEST_SKIP_POST_UPDATE_AGENTS", "1")
            .envs(envs.iter().copied());
        // A concurrent test's fork can briefly hold the just-copied binary open (ETXTBSY).
        for _ in 0..50 {
            match cmd.output() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => return other.expect("run ztest"),
            }
        }
        panic!("{} stayed busy", self.bin.display());
    }

    fn config_file(&self) -> PathBuf {
        self.sc.path().join("home").join("config").join("ztest").join("autoupdate")
    }

    /// Bytes of a runnable "99.0.0" build that differs from the installed one.
    fn write_new_binary(&self, path: &Path) {
        if cfg!(windows) {
            let mut bytes = fs::read(ztest_bin()).unwrap();
            bytes.extend_from_slice(b"fake 99.0.0 build");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        } else {
            write_executable(path, "#!/bin/sh\necho 'ztest 99.0.0'\n");
        }
    }

    fn asset(&self) -> PathBuf {
        let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
        self.release.join(format!("ztest-{TARGET}.{ext}"))
    }

    fn publish_good_release(&self) {
        let stem = format!("ztest-{TARGET}");
        let payload = self.sc.path().join("payload");
        self.write_new_binary(&payload.join(&stem).join(EXE));
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("powershell.exe");
            c.args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg("Compress-Archive -Path $env:SRC -DestinationPath $env:DST")
                .env_remove("PSModulePath")
                .env("SRC", payload.join(&stem))
                .env("DST", self.asset());
            c
        } else {
            let mut c = Command::new("tar");
            c.arg("-czf").arg(self.asset()).arg("-C").arg(&payload).arg(&stem);
            c
        };
        assert!(cmd.status().unwrap().success(), "build release archive");
        self.write_sums();
    }

    /// Uses the system's own SHA-256 tool, so the updater's implementation is checked independently.
    fn write_sums(&self) {
        let asset = self.asset();
        let tools: [(&str, &[&str]); 3] =
            [("sha256sum", &[]), ("shasum", &["-a", "256"]), ("certutil", &["-hashfile"])];
        let hash = tools
            .iter()
            .find_map(|(tool, args)| {
                let mut cmd = Command::new(tool);
                cmd.args(*args).arg(&asset);
                if *tool == "certutil" {
                    cmd.arg("SHA256");
                }
                let out = cmd.output().ok().filter(|o| o.status.success())?;
                String::from_utf8_lossy(&out.stdout)
                    .split_ascii_whitespace()
                    .map(|w| w.trim_start_matches('\\').to_string())
                    .find(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()))
            })
            .expect("a SHA-256 tool");
        let name = asset.file_name().unwrap().to_string_lossy().into_owned();
        fs::write(self.release.join("SHA256SUMS"), format!("{hash}  {name}\n")).unwrap();
    }

    fn assert_untouched(&self, why: &str) {
        let original = fs::read(ztest_bin()).unwrap();
        assert!(fs::read(self.bin.join(EXE)).unwrap() == original, "{why}: ztest changed");
        assert!(fs::read(self.bin.join(SHIM)).unwrap() == original, "{why}: shim changed");
        self.assert_no_leftovers();
    }

    fn assert_no_leftovers(&self) {
        for (dir, prefix) in [(&self.bin, ".ztest.stage."), (&self.sc.cache_dir, "update-stage.")] {
            for ent in fs::read_dir(dir).unwrap().flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with(prefix), "leftover {name} in {}", dir.display());
            }
        }
    }

    fn assert_upgraded(&self) {
        let want =
            fs::read(self.sc.path().join("payload").join(format!("ztest-{TARGET}")).join(EXE));
        let want = want.unwrap();
        assert!(fs::read(self.bin.join(EXE)).unwrap() == want, "ztest was not upgraded");
        assert!(fs::read(self.bin.join(SHIM)).unwrap() == want, "copied shim was not upgraded");
        self.assert_no_leftovers();
    }
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn auto_update_setting_round_trips_and_env_wins() {
    let fx = Fixture::new("upd-cfg");
    let expect = |args: &[&str], envs: &[(&str, &str)], state: &str| {
        let out = fx.ztest(args, envs);
        let s = text(&out);
        assert!(out.status.success(), "{args:?}: {s}");
        assert!(s.contains(&format!("auto-update: {state}\n")), "{args:?} {envs:?}: {s}");
        assert!(s.contains(&*fx.config_file().to_string_lossy()), "{args:?}: {s}");
        s
    };
    expect(&["auto-update", "status"], &[], "on");
    expect(&["auto-update", "off"], &[], "off");
    assert_eq!(fs::read_to_string(fx.config_file()).unwrap(), "off\n");
    expect(&["auto-update"], &[], "off");
    expect(&["auto-update", "on"], &[], "on");
    assert_eq!(fs::read_to_string(fx.config_file()).unwrap(), "on\n");
    for env in [("ZTEST_NO_AUTO_UPDATE", "1"), ("ZTEST_AUTO_UPDATE", "OFF")] {
        let s = expect(&["auto-update", "status"], &[env], "off");
        assert!(s.contains(env.0), "status must name the override: {s}");
    }
}

#[test]
fn update_upgrades_binary_and_copied_shim() {
    let fx = Fixture::new("upd-ok");
    fx.publish_good_release();

    let check = fx.ztest(&["update", "--check"], &[]);
    assert!(check.status.success() && text(&check).contains("99.0.0"), "{}", text(&check));
    fx.assert_untouched("--check");

    let same = fx.ztest(&["update"], &[("ZTEST_UPDATE_LATEST_TAG", "v0.0.1")]);
    assert!(same.status.success() && text(&same).contains("up to date"), "{}", text(&same));
    fx.assert_untouched("older release");

    // Updating through a symlink must replace the real binary and keep the link.
    #[cfg(unix)]
    let link = {
        let link = fx.sc.path().join("links").join(EXE);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(fx.bin.join(EXE), &link).unwrap();
        link
    };
    #[cfg(unix)]
    let install_dir = link.parent().unwrap().to_str().unwrap();
    #[cfg(windows)]
    let install_dir = fx.bin.to_str().unwrap();

    let done = fx.ztest(&["update"], &[("ZTEST_UPDATE_INSTALL_DIR", install_dir)]);
    assert!(done.status.success(), "{}", text(&done));
    fx.assert_upgraded();
    #[cfg(unix)]
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
}

#[test]
fn background_check_updates_once_per_interval() {
    let fx = Fixture::new("upd-bg");
    fx.publish_good_release();
    let bg = ("ZTEST_UPDATE_FORCE_BG_TEST", "1");
    let (stamp, lock) =
        (fx.sc.cache_dir.join("autoupdate.stamp"), fx.sc.cache_dir.join("autoupdate.lock"));

    let run = |envs: &[(&str, &str)]| {
        let out = fx.ztest(&["--cache"], envs);
        assert!(out.status.success(), "{}", text(&out));
    };
    run(&[bg, ("ZTEST_NO_AUTO_UPDATE", "1")]);
    assert!(!stamp.exists(), "opted-out runs must not check");
    fs::write(&stamp, "").unwrap();
    run(&[bg]);
    assert!(!lock.exists(), "a fresh stamp must stop the check");
    fx.assert_untouched("fresh stamp");
    fs::remove_file(&stamp).unwrap();

    run(&[bg]);
    assert!(stamp.exists(), "a due check must leave a stamp");
    let deadline = Instant::now() + Duration::from_secs(60);
    while lock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!lock.exists(), "the background child must release its lock");
    fx.assert_upgraded();
}

#[test]
fn tampered_archive_is_rejected() {
    let fx = Fixture::new("upd-sha");
    fx.publish_good_release();
    let mut bytes = fs::read(fx.asset()).unwrap();
    bytes.push(0);
    fs::write(fx.asset(), bytes).unwrap();
    let out = fx.ztest(&["update"], &[]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("SHA-256 mismatch"), "{}", text(&out));
    fx.assert_untouched("tampered archive");
}

/// A glibc build that cannot start here must give way to the static one.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn unrunnable_glibc_build_falls_back_to_musl() {
    let fx = Fixture::new("upd-musl");
    let payload = fx.sc.path().join("payload");
    let mut sums = String::new();
    for (libc, script) in
        [("gnu", "#!/bin/sh\nexit 1\n"), ("musl", "#!/bin/sh\necho 'ztest 99.0.0'\n")]
    {
        let stem = format!("ztest-{}-unknown-linux-{libc}", std::env::consts::ARCH);
        let archive = fx.release.join(format!("{stem}.tar.gz"));
        write_executable(&payload.join(&stem).join(EXE), script);
        let mut tar = Command::new("tar");
        tar.arg("-czf").arg(&archive).arg("-C").arg(&payload).arg(&stem);
        assert!(tar.status().unwrap().success());
        let out = Command::new("sha256sum").arg(&archive).output().unwrap();
        let hash = String::from_utf8_lossy(&out.stdout)[..64].to_string();
        sums += &format!("{hash}  {stem}.tar.gz\n");
    }
    fs::write(fx.release.join("SHA256SUMS"), sums).unwrap();
    let out = fx.ztest(&["update"], &[("ZTEST_UPDATE_TARGET", "")]);
    assert!(out.status.success() && text(&out).contains("linux-musl"), "{}", text(&out));
    assert!(fs::read_to_string(fx.bin.join(EXE)).unwrap().contains("99.0.0"));
    fx.assert_no_leftovers();
}

/// The checksum matches in each case, so only the archive inspection can refuse it.
#[cfg(unix)]
#[test]
fn unsafe_tar_entries_are_rejected_before_unpacking() {
    let stem = format!("ztest-{TARGET}");
    for (case, want) in [("traversal", "unsafe paths"), ("symlink", "links"), ("hardlink", "links")]
    {
        let fx = Fixture::new(&format!("upd-{case}"));
        let payload = fx.sc.path().join("payload");
        let bin = payload.join(&stem).join(EXE);
        fx.write_new_binary(&bin);
        let mut tar = Command::new("tar");
        tar.arg("-czf").arg(fx.asset());
        match case {
            "traversal" => {
                // `-P` keeps the `../` member name exactly as given.
                fs::write(fx.sc.path().join("evil"), "evil").unwrap();
                tar.arg("-P").arg("-C").arg(&payload).args([stem.as_str(), "../evil"]);
            }
            "symlink" => {
                std::os::unix::fs::symlink("/etc", payload.join(&stem).join("etc")).unwrap();
                tar.arg("-C").arg(&payload).arg(&stem);
            }
            _ => {
                fs::hard_link(&bin, payload.join(&stem).join("again")).unwrap();
                tar.arg("-C").arg(&payload).arg(&stem);
            }
        }
        assert!(tar.status().unwrap().success());
        fx.write_sums();
        let out = fx.ztest(&["update"], &[]);
        assert!(!out.status.success(), "{case}: {}", text(&out));
        assert!(text(&out).contains(want), "{case}: {}", text(&out));
        fx.assert_untouched(case);
    }
}
