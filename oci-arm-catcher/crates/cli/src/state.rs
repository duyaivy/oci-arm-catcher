//! Restart-safe launch journal. State and queued events commit in the same atomic write.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::settings::EnvFile;

#[derive(Deserialize, Serialize)]
pub struct Pending {
    pub token: String,
    pub started: u64,
    pub ad: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Notice {
    pub status: String,
    pub title: String,
    pub summary: String,
}

#[derive(Deserialize, Serialize)]
pub struct State {
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenancy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<crate::resize::Progress>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resize_operation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation: Option<crate::guard::Usage>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    pub run_id: String,
    pub binding: String,
    pub started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_at: Option<u64>,
    pub next: u64,
    pub last_report: u64,
    pub last_billing: u64,
    // Read shutdown journals written before configurable currencies were supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_sample: Option<crate::billing::Sample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_billing_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<String>,
    pub allowance: Option<String>,
    pub attempts: u64,
    pub capacity: u64,
    pub throttles: u64,
    pub consecutive_429: u32,
    pub ad: usize,
    pub pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_rejection: Option<Pending>,
    pub instances: Vec<String>,
    pub ready: usize,
    pub ended: Option<String>,
    pub notices: Vec<Notice>,
}

impl State {
    pub fn new(binding: String, now: u64) -> Self {
        Self {
            version: 1,
            tenancy: None,
            resize: None,
            resize_operation: false,
            reservation: None,
            archived: false,
            run_id: oci_arm_catcher_core::catcher::random_token(),
            binding,
            started: now,
            resumed_at: None,
            next: now,
            last_report: now,
            last_billing: 0,
            billing_usd: None,
            billing_sample: None,
            billing_policy: None,
            resize_billing_required: None,
            subscription: None,
            allowance: None,
            attempts: 0,
            capacity: 0,
            throttles: 0,
            consecutive_429: 0,
            ad: 0,
            pending: None,
            reviewed_rejection: None,
            instances: Vec::new(),
            ready: 0,
            ended: None,
            notices: Vec::new(),
        }
    }

    pub fn notice(&mut self, status: &str, title: &str, summary: String) {
        self.notices.push(Notice {
            status: status.into(),
            title: title.into(),
            summary,
        });
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn sha256_hex(payload: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, payload)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn timestamp(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|s| time::OffsetDateTime::from_unix_timestamp(s).ok())
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "outside representable calendar".into())
}

pub fn directory(file: &EnvFile) -> Result<PathBuf> {
    let base = file
        .get("STATE_DIR")
        .filter(|path| !path.is_empty())
        .map(|path| oci_arm_catcher_core::expand_home(path))
        .or_else(|| {
            std::env::var_os("STATE_DIRECTORY")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| dirs::data_local_dir().map(|path| path.join("oci-arm-catcher")))
        .context("set STATE_DIR to a private persistent directory")?;
    ensure!(base.is_absolute(), "STATE_DIR must be an absolute path");
    mkdir(&base)?;
    Ok(base)
}

pub fn mkdir(path: &Path) -> Result<()> {
    if check_directory(path)? {
        return Ok(());
    }
    let parent = path.parent().context("missing state directory parent")?;
    if !parent.is_dir() {
        mkdir(parent)?;
    }
    let mut options = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        options.mode(0o700);
    }
    options
        .recursive(true)
        .create(path)
        .context("cannot create state directory")?;
    private(path, true)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn operation(base: &Path, id: &str, create: bool) -> Result<PathBuf> {
    if id == "legacy" {
        return Ok(base.join("hunt.json"));
    }
    validate_operation_id(id)?;
    let operations = base.join("operations");
    let dir = operations.join(id);
    if create {
        mkdir(&operations)?;
        mkdir(&dir)?;
    } else {
        check_directory(&operations)?;
        check_directory(&dir)?;
    }
    Ok(dir.join("operation.json"))
}

pub fn validate_operation_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "operation ID must contain 1–64 letters, digits, underscores or hyphens"
    );
    Ok(())
}

fn check_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        result => {
            result?;
            private(path, true)?;
            Ok(true)
        }
    }
}

pub fn children(path: &Path) -> Result<Vec<PathBuf>> {
    if !check_directory(path)? {
        return Ok(Vec::new());
    }
    let mut children = Vec::new();
    for entry in fs::read_dir(path)? {
        let child = entry?.path();
        private(&child, true)?;
        children.push(child);
    }
    children.sort();
    Ok(children)
}

pub fn operations(base: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut paths = vec![("legacy".into(), base.join("hunt.json"))];
    for dir in children(&base.join("operations"))? {
        let id = dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid operation directory")?;
        paths.push((id.into(), dir.join("operation.json")));
    }
    Ok(paths)
}

impl State {
    pub fn is_resize(&self) -> bool {
        self.resize_operation || self.resize.is_some()
    }

    pub fn unresolved(&self) -> bool {
        self.pending.is_some()
            || self.ready < self.instances.len()
            || self
                .resize
                .as_ref()
                .is_some_and(|resize| resize.pending.is_some())
    }
}

pub fn check_other_operations(base: &Path, current: &Path, tenancy: &str) -> Result<()> {
    for (id, path) in operations(base)? {
        if path != current
            && let Some(s) = read::<State>(&path)?
            && s.tenancy
                .as_deref()
                .is_none_or(|account| account == tenancy)
        {
            ensure!(s.version == 1, "unsupported operation journal version");
            ensure!(
                s.consecutive_429 == 0 || now() >= s.next,
                "operation {id} has an active OCI rate-limit hold"
            );
            ensure!(
                !s.unresolved(),
                "operation {id} has an unresolved OCI request; reconcile it before another mutation"
            );
        }
    }
    Ok(())
}

pub fn check_reservations(
    base: &Path,
    client: &oci_arm_catcher_core::Client,
    observed: crate::guard::Usage,
) -> Result<()> {
    reservations(base, client, observed, false)
}

// Hold the mutation lock while verifying that OCI has accounted for earlier submissions.
pub fn release_reservations(
    base: &Path,
    client: &oci_arm_catcher_core::Client,
    observed: crate::guard::Usage,
) -> Result<()> {
    reservations(base, client, observed, true)
}

fn reservations(
    base: &Path,
    client: &oci_arm_catcher_core::Client,
    observed: crate::guard::Usage,
    release: bool,
) -> Result<()> {
    for (id, path) in operations(base)? {
        if let Some(mut s) = read::<State>(&path)?
            && s.tenancy.as_deref() == Some(client.tenancy())
            && let Some(expected) = s.reservation
            && !s.unresolved()
        {
            ensure!(
                observed.includes(expected),
                crate::guard::CostRisk("OCI usage has not reconciled a previous mutation")
            );
            if release {
                s.reservation = None;
                write(&path, &s)
                    .with_context(|| format!("could not update reservation for {id}"))?;
            }
        }
    }
    Ok(())
}

pub fn private(path: &Path, directory: bool) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).context("cannot inspect private file or directory")?;
    ensure!(
        if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        },
        "expected a regular private file or directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no arguments and returns the effective UID of this process.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.mode() & 0o077 == 0 && metadata.uid() == uid,
            "private file or directory must be owned by this account and inaccessible to group/other"
        );
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("could not acquire state lock; check for another process")]
pub struct Busy;

pub fn lock(dir: &Path, filename: &str) -> Result<File> {
    let path = dir.join(filename);
    let mut options = OpenOptions::new();
    options.write(true).read(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path)?;
    private(&path, false)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(Busy.into()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    Ok(file)
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => {
            result?;
        }
    }
    private(path, false)?;
    let file = File::open(path)?;
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("persistent state is unreadable or incompatible"))
}

pub fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("missing state parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(file.as_file_mut(), value)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_lock_is_exclusive_and_released_on_close() {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let first = lock(directory.path(), "test.lock").unwrap();
        assert!(lock(directory.path(), "test.lock").is_err());
        drop(first);
        assert!(lock(directory.path(), "test.lock").is_ok());
    }
}
