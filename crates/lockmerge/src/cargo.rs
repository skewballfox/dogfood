//! Running cargo to bring a lock back in line with the manifests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result};

/// How cargo is run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cargo {
    /// The cargo program.
    pub program: PathBuf,
    /// Extra environment (`CARGO_HOME`, say).
    pub env: BTreeMap<String, String>,
}

impl Default for Cargo {
    fn default() -> Self {
        Self {
            program: "cargo".into(),
            env: BTreeMap::new(),
        }
    }
}

impl Cargo {
    /// Re-resolve the lock of the workspace at `root` against its
    /// manifests (`cargo metadata`). Cargo keeps every locked version that
    /// still fits and resolves only what doesn't, so nothing is upgraded
    /// that the manifests don't ask for.
    ///
    /// # Errors
    /// Cargo cannot be started, or it fails (a manifest doesn't parse, a
    /// git dependency can't be fetched, nothing satisfies a requirement).
    pub fn relock(&self, root: &Path) -> Result<()> {
        let manifest = root.join("Cargo.toml");
        let out = Command::new(&self.program)
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(&manifest)
            .current_dir(root)
            .envs(&self.env)
            .output()
            .map_err(|e| Error::io(&self.program, e))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(Error::Command {
                command: format!("{} metadata", self.program.display()),
                dir: root.to_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            })
        }
    }
}
