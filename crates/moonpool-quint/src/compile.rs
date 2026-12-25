//! From a `.qnt` file to the compiled form that the follower reads.

use std::fmt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Why a model could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The program `quint` did not start. In the nix dev shell it is there.
    NoQuint(String),
    /// `quint` refused the model, with its message.
    Refused(String),
    /// The compiled model cannot be followed.
    Model(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoQuint(why) => write!(
                f,
                "cannot run `quint` (it is in the nix dev shell; MOONPOOL_QUINT names another one): {why}"
            ),
            Self::Refused(why) => write!(f, "`quint compile` refused the model:\n{why}"),
            Self::Model(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LoadError {}

/// Compile the model at `path`. The model is compiled at each load, so a
/// test never judges the code with an old form of it.
pub(crate) fn compile(path: &Path) -> Result<String, LoadError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let program = std::env::var("MOONPOOL_QUINT").unwrap_or_else(|_| "quint".to_owned());
    // Quint loses the end of a large output on a pipe, so it writes a file.
    let out = std::env::temp_dir().join(format!(
        "moonpool-quint-{}-{}.json",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let output = Command::new(&program)
        .arg("compile")
        .arg(path)
        .args(["--flatten", "false", "--out"])
        .arg(&out)
        .output()
        .map_err(|error| LoadError::NoQuint(format!("{program}: {error}")))?;
    let compiled = std::fs::read_to_string(&out);
    // Best effort: a file left in the temporary directory changes no verdict.
    let _ = std::fs::remove_file(&out);
    if !output.status.success() {
        return Err(LoadError::Refused(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    compiled.map_err(|error| LoadError::Refused(format!("it wrote no model: {error}")))
}
