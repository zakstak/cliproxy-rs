//! Opt-in local resource limits for admitting new inference work.

use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde_yaml_ng::Value;

#[derive(Default)]
pub(crate) struct Policy {
    pub(crate) recording: Option<(PathBuf, u64)>,
    pub(crate) memory_bytes: Option<u64>,
}

impl Policy {
    pub(crate) fn parse(document: &Value) -> anyhow::Result<Self> {
        let Some(settings) = document
            .get("server")
            .and_then(|server| server.get("overload"))
            .filter(|value| !value.is_null())
        else {
            return Ok(Self::default());
        };
        ensure!(settings.is_mapping(), "server.overload must be a mapping");
        let bytes = |name: &str| -> anyhow::Result<Option<u64>> {
            settings
                .get(name)
                .filter(|value| !value.is_null())
                .map(|value| {
                    super::go_int(value)
                        .and_then(|number| u64::try_from(number).ok())
                        .filter(|&number| number != 0)
                        .with_context(|| format!("server.overload.{name} must be positive"))
                })
                .transpose()
        };
        let memory_bytes = bytes("max-memory-bytes")?;
        let floor = bytes("min-recording-free-bytes")?;
        let path = settings.get("recording-path").filter(|value| !value.is_null());
        let recording = match (path, floor) {
            (None, None) => None,
            (Some(path), Some(floor)) => {
                let path = path
                    .as_str()
                    .context("server.overload.recording-path must be a string")?;
                ensure!(
                    Path::new(path).is_absolute() && !path.contains('\0'),
                    "server.overload.recording-path must be an absolute path without NUL"
                );
                Some((PathBuf::from(path), floor))
            }
            _ => anyhow::bail!(
                "server.overload requires both recording-path and min-recording-free-bytes for disk admission"
            ),
        };
        Ok(Self {
            recording,
            memory_bytes,
        })
    }
}
