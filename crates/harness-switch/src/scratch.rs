//! The folder of one unit test in the system's temp folder. `harness-switch-api` builds its tests with this file too.

use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Names a folder that the test may create. It is removed on drop.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("hs-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let removed = fs::remove_dir_all(&self.0);
        assert!(
            !self.0.exists() || std::thread::panicking(),
            "{} is left: {removed:?}",
            self.0.display()
        );
    }
}

#[test]
fn a_scratch_folder_is_gone_after_its_test_even_when_that_panics() {
    for panics in [false, true] {
        let mut dir = PathBuf::new();
        let test = std::panic::AssertUnwindSafe(|| {
            let scratch = Scratch::new("scratch");
            dir = scratch.to_path_buf();
            fs::create_dir_all(scratch.join("inner")).expect("mkdir");
            fs::write(scratch.join("inner/file"), "").expect("write");
            if panics {
                std::panic::resume_unwind(Box::new("the test failed"));
            }
        });
        assert_eq!(std::panic::catch_unwind(test).is_err(), panics);
        assert!(dir.is_absolute() && !dir.exists(), "{}", dir.display());
    }
}
