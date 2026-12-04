use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Where a run's executors go; absent from a request means nowhere special
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    genlayer_calldata::Decode,
    genlayer_calldata::Encode,
)]
pub struct CgroupRequest {
    /// Absolute path of an existing cgroup v2 directory
    pub path: String,
    pub mode: CgroupMode,
    /// `memory.max` of a leaf in bytes; required with [`CgroupMode::Leaf`], refused otherwise
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[calldata(default = Option::default)]
    pub memory_max: Option<u64>,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    genlayer_calldata::Decode,
    genlayer_calldata::Encode,
)]
#[serde(rename_all = "snake_case")]
pub enum CgroupMode {
    /// Place executors into `path` itself and change nothing in it
    #[calldata(rename = "as_is")]
    AsIs,
    /// Place executors into a fresh child of `path` that the manager sizes and removes
    #[calldata(rename = "leaf")]
    Leaf,
}

/// The cgroup every executor of 1 run joins
pub(super) struct RunCgroup {
    procs: PathBuf,
    leaf: Option<Leaf>,
}

/// A per-run cgroup directory, removed on drop
struct Leaf(PathBuf);

impl RunCgroup {
    pub(super) fn new(req: &CgroupRequest) -> Result<Self> {
        let path = Path::new(&req.path);
        anyhow::ensure!(
            path.is_absolute(),
            "cgroup path must be absolute, got {:?}",
            req.path
        );
        let memory_max = match (req.mode, req.memory_max) {
            (CgroupMode::AsIs, None) => None,
            (CgroupMode::AsIs, Some(_)) => anyhow::bail!("cgroup memory_max requires mode leaf"),
            (CgroupMode::Leaf, None) => anyhow::bail!("cgroup mode leaf requires memory_max"),
            (CgroupMode::Leaf, Some(bytes)) => Some(ceil_to_page(bytes)?),
        };
        ensure_cgroup2(path)?;

        let leaf = memory_max
            .map(|bytes| Leaf::create(path, bytes))
            .transpose()?;
        let procs = leaf
            .as_ref()
            .map_or(path, |leaf| &leaf.0)
            .join("cgroup.procs");

        Ok(Self { procs, leaf })
    }

    /// Whether the kernel OOM-killed any executor; `None` when the cgroup is shared
    pub(super) fn oom_killed(&self) -> Result<Option<bool>> {
        let Some(leaf) = &self.leaf else {
            return Ok(None);
        };
        let events = std::fs::read_to_string(leaf.0.join("memory.events.local"))
            .context("reading memory.events.local")?;
        let count = events
            .lines()
            .find_map(|line| line.strip_prefix("oom_kill "))
            .context("memory.events.local did not report oom_kill")?
            .parse::<u64>()
            .context("invalid oom_kill counter")?;
        Ok(Some(count != 0))
    }

    /// `None` when the cgroup is shared or the kernel predates `memory.peak`
    pub(super) fn memory_peak_bytes(&self) -> Result<Option<u64>> {
        let Some(leaf) = &self.leaf else {
            return Ok(None);
        };
        match std::fs::read_to_string(leaf.0.join("memory.peak")) {
            Ok(value) => Ok(Some(value.trim().parse().context("invalid memory.peak")?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("reading memory.peak"),
        }
    }
}

impl Leaf {
    fn create(parent: &Path, memory_max: u64) -> Result<Self> {
        let controllers = std::fs::read_to_string(parent.join("cgroup.subtree_control"))
            .with_context(|| format!("reading cgroup.subtree_control of {}", parent.display()))?;
        anyhow::ensure!(
            controllers.split_whitespace().any(|c| c == "memory"),
            "cgroup {} does not enable the memory controller for its children",
            parent.display()
        );

        let path = parent.join(format!("genvm-run-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
        let leaf = Self(path);
        // A kill takes the whole run, cross-line children included
        leaf.write("memory.oom.group", "1")?;
        leaf.write("memory.max", &memory_max.to_string())?;
        Ok(leaf)
    }

    fn write(&self, name: &str, value: &str) -> Result<()> {
        std::fs::write(self.0.join(name), value)
            .with_context(|| format!("setting {name} of {}", self.0.display()))
    }
}

impl Drop for Leaf {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir(&self.0) {
            genvm_common::log_warn!(@operator, error:err = error, path = self.0.display().to_string(); "failed to remove run cgroup");
        }
    }
}

/// -1000 is left out: it makes a process unkillable, and `memory.oom.group` then skips it
pub(super) fn check_oom_score_adj(adj: i16) -> Result<()> {
    anyhow::ensure!(cfg!(target_os = "linux"), "oom_score_adj requires Linux");
    anyhow::ensure!(
        (-999..=1000).contains(&adj),
        "oom_score_adj must be within -999..=1000, got {adj}"
    );
    Ok(())
}

/// Makes the spawned executor join `cgroup` and take `oom_score_adj` before exec, or fail to spawn
pub(super) fn place_executor(
    cmd: &mut tokio::process::Command,
    cgroup: Option<&RunCgroup>,
    oom_score_adj: Option<i16>,
) -> Result<()> {
    use std::os::fd::AsRawFd;

    if cgroup.is_none() && oom_score_adj.is_none() {
        return Ok(());
    }
    let procs = cgroup
        .map(|cgroup| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&cgroup.procs)
                .with_context(|| format!("opening {}", cgroup.procs.display()))
        })
        .transpose()?;
    unsafe {
        cmd.pre_exec(move || {
            if let Some(procs) = &procs {
                // Writing 0 moves the writing process
                write_all(procs.as_raw_fd(), b"0")?;
            }
            if let Some(adj) = oom_score_adj {
                let fd = libc::open(
                    c"/proc/self/oom_score_adj".as_ptr(),
                    libc::O_WRONLY | libc::O_CLOEXEC,
                );
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut buf = [0u8; 8];
                let result = write_all(fd, format_i16(adj, &mut buf));
                libc::close(fd);
                result?;
            }
            Ok(())
        });
    }
    Ok(())
}

/// The kernel floors `memory.max` to a page, so ceil first to never undershoot
fn ceil_to_page(bytes: u64) -> Result<u64> {
    anyhow::ensure!(bytes > 0, "cgroup memory.max must be positive");
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    anyhow::ensure!(page_size > 0, "could not determine the host page size");
    let page_size = page_size as u64;
    Ok(bytes.div_ceil(page_size).saturating_mul(page_size))
}

#[cfg(target_os = "linux")]
fn ensure_cgroup2(path: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;

    let dir = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(dir.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("checking the filesystem of {}", path.display()));
    }
    // `f_type` is signed on glibc and unsigned on musl
    #[allow(clippy::unnecessary_cast)]
    let f_type = unsafe { stat.assume_init() }.f_type as u64;
    anyhow::ensure!(
        f_type == libc::CGROUP2_SUPER_MAGIC as u64,
        "{} is not on a cgroup v2 filesystem",
        path.display()
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn ensure_cgroup2(_path: &Path) -> Result<()> {
    anyhow::bail!("cgroups require Linux")
}

/// Formats without allocating, for use between fork and exec
pub(super) fn format_i16(value: i16, buf: &mut [u8; 8]) -> &[u8] {
    let mut magnitude = value.unsigned_abs();
    let mut start = buf.len();
    loop {
        start -= 1;
        buf[start] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        start -= 1;
        buf[start] = b'-';
    }
    &buf[start..]
}

fn write_all(fd: std::os::fd::RawFd, bytes: &[u8]) -> std::io::Result<()> {
    loop {
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written >= 0 {
            return if written as usize == bytes.len() {
                Ok(())
            } else {
                Err(std::io::ErrorKind::WriteZero.into())
            };
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
