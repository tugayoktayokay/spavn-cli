//! Process-global test isolation.
//!
//! `cargo test` runs the whole suite in one process, so a `std::env::set_var` in one test is
//! visible to every other test running concurrently. [`crate::config::spavn_dir`] resolves
//! `SPAVN_HOME` on *every* call, so a prompt built while another test had swapped it silently lost
//! `~/.spavn/PROFILE.md` — `memory::tests::cached_prompt_is_byte_identical_until_invalidated` then
//! failed or passed depending on timing.
//!
//! Two rules keep that impossible:
//! - tests that mutate the environment go through [`with_spavn_home`] / [`with_var`];
//! - tests that assert on environment-derived output take [`lock_env`] first.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// One lock for every environment mutation in the suite. Poisoning is ignored on purpose: a
/// panicking test must not cascade into unrelated failures.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Serializes env mutation against env-dependent assertions.
pub(crate) fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` with `SPAVN_HOME` pointed at `home`, restoring the previous value afterwards — even if
/// `f` panics, so one failure cannot leak the temporary root into the rest of the suite.
pub(crate) fn with_spavn_home<R>(home: &Path, f: impl FnOnce() -> R) -> R {
    with_var("SPAVN_HOME", &home.to_string_lossy(), f)
}

/// [`with_spavn_home`] for any other variable. Takes the same lock, so an env-mutating test can
/// never interleave with a prompt build.
pub(crate) fn with_var<R>(key: &str, value: &str, f: impl FnOnce() -> R) -> R {
    let _guard = lock_env();
    let prev = std::env::var_os(key);
    std::env::set_var(key, value);
    let restore = Restore(key.to_string(), prev);
    let out = f();
    drop(restore);
    out
}

/// Restores one variable on drop, so a panic inside `f` still unwinds the environment.
struct Restore(String, Option<std::ffi::OsString>);

impl Drop for Restore {
    fn drop(&mut self) {
        match self.1.take() {
            Some(v) => std::env::set_var(&self.0, v),
            None => std::env::remove_var(&self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_var_restores_the_previous_value_after_a_panic() {
        let before = std::env::var("SPAVN_TEST_SUPPORT_PROBE").ok();
        let caught = std::panic::catch_unwind(|| {
            with_var("SPAVN_TEST_SUPPORT_PROBE", "inside", || {
                assert_eq!(
                    std::env::var("SPAVN_TEST_SUPPORT_PROBE").as_deref(),
                    Ok("inside")
                );
                panic!("unwind through the restore guard");
            })
        });
        assert!(caught.is_err(), "the probe must actually panic");
        assert_eq!(
            std::env::var("SPAVN_TEST_SUPPORT_PROBE").ok(),
            before,
            "the guard must restore the environment on unwind"
        );
    }

    #[test]
    fn with_spavn_home_points_the_root_at_the_given_directory() {
        let dir = std::env::temp_dir().join(format!("spavn-support-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let resolved = with_spavn_home(&dir, crate::config::spavn_dir);
        assert_eq!(resolved, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
