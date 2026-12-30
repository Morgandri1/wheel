//! The bounds on what agents may put on disk: a floor on `/data`'s free space,
//! and caps on each node's scratch and on the project's.

use std::path::Path;

const GIB: u64 = 1 << 30;

pub const ENV_NODE_CAP: &str = "WHEEL_SCRATCH_NODE_CAP_BYTES";
pub const ENV_PROJECT_CAP: &str = "WHEEL_SCRATCH_PROJECT_CAP_BYTES";
pub const ENV_DATA_MIN_FREE: &str = "WHEEL_DATA_MIN_FREE_BYTES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub node_cap: u64,
    pub project_cap: u64,
    pub data_min_free: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            node_cap: 8 * GIB,
            project_cap: 48 * GIB,
            data_min_free: GIB / 4,
        }
    }
}

impl Limits {
    pub fn from_env() -> Self {
        Self::read(|name| std::env::var(name).ok())
    }

    /// A value that is not a number keeps the default: a typo must not remove a bound.
    fn read(get: impl Fn(&str) -> Option<String>) -> Self {
        let bytes = |name: &str, default: u64| match get(name) {
            None => default,
            Some(value) => value.trim().parse().unwrap_or_else(|_| {
                tracing::warn!(
                    variable = name,
                    "not a number of bytes; keeping the default"
                );
                default
            }),
        };
        let default = Self::default();
        Self {
            node_cap: bytes(ENV_NODE_CAP, default.node_cap),
            project_cap: bytes(ENV_PROJECT_CAP, default.project_cap),
            data_min_free: bytes(ENV_DATA_MIN_FREE, default.data_min_free),
        }
    }

    /// `Err` with the reason when the filesystem holding `data_dir` is too full to start anything.
    /// A filesystem that cannot be asked is not refused: the write it guards will say why.
    pub fn check_data_free(&self, data_dir: &Path) -> Result<(), String> {
        match free_bytes(data_dir) {
            Ok(free) if free < self.data_min_free => Err(format!(
                "data_disk_low: {free} bytes free under {}, {} needed",
                data_dir.display(),
                self.data_min_free
            )),
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "could not read the free space of the data directory");
                Ok(())
            }
        }
    }
}

/// Bytes an unprivileged process may still write to the filesystem holding `path`.
fn free_bytes(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: a NUL-terminated path and a buffer of the type statvfs fills.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0, so it filled the buffer.
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)] // the fields are narrower on some targets
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_come_from_the_environment_and_a_typo_keeps_the_default() {
        assert_eq!(Limits::read(|_| None), Limits::default());
        let set = Limits::read(|name| {
            Some(match name {
                ENV_NODE_CAP => " 10 ".into(),
                ENV_PROJECT_CAP => "8G".into(),
                _ => "0".into(),
            })
        });
        assert_eq!(set.node_cap, 10);
        assert_eq!(set.project_cap, Limits::default().project_cap);
        assert_eq!(set.data_min_free, 0);
    }

    #[test]
    fn a_full_data_filesystem_refuses_and_names_both_numbers() {
        let dir = std::env::temp_dir();
        let mut limits = Limits {
            data_min_free: 0,
            ..Limits::default()
        };
        assert_eq!(limits.check_data_free(&dir), Ok(()));
        limits.data_min_free = u64::MAX;
        let why = limits.check_data_free(&dir).unwrap_err();
        assert!(why.starts_with("data_disk_low: "), "{why}");
        assert!(why.contains(&u64::MAX.to_string()), "{why}");
    }
}
