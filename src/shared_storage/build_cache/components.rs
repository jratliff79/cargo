//! Diagnostic evidence only. These prefix digests never authorize a hit
//! and are never included in a manifest, index, upload or history event.
//! Direct mapping bounds storage to 4096 small records. A collision or
//! missing record merely loses the more specific explanation.

use super::*;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Components {
    pub(super) compiler: ContentHash,
    pub(super) dependencies: ContentHash,
    pub(super) arguments: ContentHash,
    pub(super) linker: ContentHash,
    pub(super) environment: ContentHash,
    pub(super) sources: ContentHash,
}

#[derive(Serialize, Deserialize)]
struct Record {
    request: ContentHash,
    components: Components,
}

fn slot(store: &Store, request: ContentHash) -> PathBuf {
    store
        .layout
        .root
        .join(".rustc-components-v1")
        .join(&request.to_hex().as_str()[..3])
}

impl Components {
    pub(super) fn remember(&self, store: &Store, request: ContentHash) -> CargoResult<()> {
        let path = slot(store, request);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        super::super::check_directory(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(
            &mut file,
            &Record {
                request,
                components: *self,
            },
        )?;
        file.persist(path)?;
        Ok(())
    }

    pub(super) fn mismatch(&self, store: &Store, request: ContentHash) -> Option<Miss> {
        let bytes = super::super::read_limited(&slot(store, request), 1024).ok()?;
        let record: Record = serde_json::from_slice(&bytes).ok()?;
        if record.request != request {
            return None;
        }
        let previous = record.components;
        Some(if self.compiler != previous.compiler {
            Miss::ToolchainMismatch
        } else if self.dependencies != previous.dependencies {
            Miss::DependencyMismatch
        } else if self.arguments != previous.arguments {
            Miss::ArgumentMismatch
        } else if self.linker != previous.linker {
            Miss::LinkerMismatch
        } else if self.environment != previous.environment {
            Miss::EnvironmentMismatch
        } else if self.sources != previous.sources {
            Miss::SourceMismatch
        } else {
            Miss::GeneratedPathMismatch
        })
    }
}
