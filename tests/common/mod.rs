#![allow(dead_code)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Safe isolated scratch directory rooted strictly under `/home/pedro/.cache/scratch`
/// (or non-`/tmp` `$TMPDIR`). Never touches `/tmp` and `Drop` removes ONLY its own
/// `ztest-it-*` leaf directory.
pub struct TestScratchDir {
    root: PathBuf,
    pub cache_dir: PathBuf,
    pub tmp_dir: PathBuf,
}

impl TestScratchDir {
    pub fn new(label: &str) -> Self {
        let base = env::var_os("TMPDIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && !p.starts_with("/tmp") && !p.starts_with("/var/tmp"))
            .unwrap_or_else(|| {
                if let Some(local) = env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
                    PathBuf::from(local).join("ztest").join("scratch")
                } else if let Some(home) = env::var_os("HOME")
                    .or_else(|| env::var_os("USERPROFILE"))
                    .filter(|s| !s.is_empty())
                {
                    PathBuf::from(home).join(".cache").join("scratch")
                } else {
                    env::current_dir().unwrap().join("target").join("scratch")
                }
            });
        fs::create_dir_all(&base).expect("create scratch base");
        let pid = std::process::id();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir_name = format!("ztest-it-{label}-{pid}-{seq}-{ns:x}");
        let root = base.join(&dir_name);
        let cache_dir = root.join("ztest-cache");
        let tmp_dir = root.join("tmp");
        fs::create_dir_all(&cache_dir).expect("create cache_dir");
        fs::create_dir_all(&tmp_dir).expect("create tmp_dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700));
            let _ = fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o700));
        }
        Self { root, cache_dir, tmp_dir }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(ztest_bin());
        c.env("ZTEST_CACHE_DIR", &self.cache_dir);
        c.env("TMPDIR", &self.tmp_dir);
        c.env_remove("ZTEST_PASSTHROUGH");
        c.env_remove("ZTEST_RAW");
        c.env_remove("ZTEST_BYPASS");
        c.env_remove("ZTEST_SEEN_BINS");
        c.env_remove("ZTEST_OUTER_CACHE_TAG");
        c.env_remove("ZTEST_SLOT_HELD");
        c.env_remove("ZTEST_SLOT_INJECTED");
        c.env_remove("ZTEST_NO_SINGLEFLIGHT");
        c.env_remove("ZTEST_TELEMETRY");
        c.env_remove("ZTEST_NO_STATS");
        c.env("ZTEST_CONFIG_DIR", self.root.join("ztest-config"));
        c.env_remove("CI");
        c
    }
}

impl Drop for TestScratchDir {
    fn drop(&mut self) {
        if let Some(name) = self.root.file_name().and_then(|s| s.to_str())
            && name.starts_with("ztest-it-")
            && self.root.is_dir()
        {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

pub fn ztest_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ztest"))
}

pub fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stage = path.with_extension(format!("tmp-exe-{}-{seq}", std::process::id()));
    fs::write(&stage, content).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }
    fs::rename(&stage, path).expect("atomic rename executable");
}

pub fn prepend_path(bin_dir: &Path) -> String {
    let mut parts = vec![bin_dir.to_path_buf()];
    if let Some(cur) = env::var_os("PATH") {
        parts.extend(env::split_paths(&cur));
    }
    env::join_paths(parts).expect("join PATH").to_string_lossy().into_owned()
}

pub fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    let run = |args: &[&str]| {
        let out: Output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
}

pub fn git_commit_all(dir: &Path, msg: &str) {
    let s1 = Command::new("git").args(["add", "-A"]).current_dir(dir).status().unwrap();
    assert!(s1.success());
    let s2 = Command::new("git")
        .args(["commit", "-m", msg, "--no-gpg-sign"])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(s2.success());
}
