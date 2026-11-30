//! Filesystem request runtime adapted from codeg's file_system_runtime.rs.
//! All operations are bounded and routed through the existing FsAccessPolicy.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;

use super::fs_policy::{
    FsAccessPolicy, FsFailure, IO_TIMEOUT, MAX_CONCURRENT_OPS, MAX_READ_RESPONSE_BYTES,
    SLOW_OPERATION_MS,
};

#[derive(Clone)]
pub struct FileSystemRuntime {
    policy: Arc<FsAccessPolicy>,
    operations: Arc<Semaphore>,
}

/// IO 层失败分类（#354）：NotFound 单列（官方 `resource_not_found` 语义），
/// 其余归 `Other`（wire 维持既有 `-32602` 裸消息）。沙箱拒绝已在 policy 检查
/// 处分类，不经过这里。
fn io_failure(path: &Path, error: std::io::Error) -> FsFailure {
    if error.kind() == std::io::ErrorKind::NotFound {
        FsFailure::NotFound {
            uri: path.to_string_lossy().into_owned(),
        }
    } else {
        FsFailure::Other(error.to_string())
    }
}

impl FileSystemRuntime {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            policy: Arc::new(if roots.is_empty() {
                FsAccessPolicy::unrestricted()
            } else {
                // Callers provide already-resolved workspace roots; retain the
                // existing fail-closed behavior if policy construction fails.
                FsAccessPolicy::from_roots(roots)
            }),
            operations: Arc::new(Semaphore::new(MAX_CONCURRENT_OPS)),
        }
    }

    pub fn new_strict(workspace_root: &Path) -> Result<Self, String> {
        Ok(Self {
            policy: Arc::new(FsAccessPolicy::strict(workspace_root)?),
            operations: Arc::new(Semaphore::new(MAX_CONCURRENT_OPS)),
        })
    }

    pub async fn read_text_file(&self, path: &Path) -> Result<String, FsFailure> {
        self.policy.check_read(path)?;
        let started = Instant::now();
        let permit = self
            .operations
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FsFailure::Other("filesystem runtime is closed".to_string()))?;
        let file = tokio::time::timeout(IO_TIMEOUT, tokio::fs::File::open(path))
            .await
            .map_err(|_| FsFailure::Other("filesystem read timed out".into()))?
            .map_err(|error| io_failure(path, error))?;
        let metadata = tokio::time::timeout(IO_TIMEOUT, file.metadata())
            .await
            .map_err(|_| FsFailure::Other("filesystem metadata timed out".into()))?
            .map_err(|error| io_failure(path, error))?;
        if !super::fs_policy::read_size_allowed(metadata.len()) {
            return Err(FsFailure::Other("file exceeds maximum size".into()));
        }
        let response_too_large = || FsFailure::Other("read response exceeds maximum size".into());
        if metadata.len() > MAX_READ_RESPONSE_BYTES as u64 {
            return Err(response_too_large());
        }
        // A file may grow after metadata, or report size zero on a virtual filesystem.
        let file = file.into_std().await;
        let read = tokio::task::spawn_blocking(move || {
            // Keep the permit until the actual read finishes, even on caller timeout.
            let _permit = permit;
            let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
            file.take(MAX_READ_RESPONSE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        });
        let bytes = tokio::time::timeout(IO_TIMEOUT, read)
            .await
            .map_err(|_| FsFailure::Other("filesystem read timed out".into()))?
            .map_err(|error| FsFailure::Other(error.to_string()))?
            .map_err(|error| io_failure(path, error))?;
        if bytes.len() > MAX_READ_RESPONSE_BYTES {
            return Err(response_too_large());
        }
        let content = String::from_utf8(bytes)
            .map_err(|_| FsFailure::Other("stream did not contain valid UTF-8".into()))?;
        if started.elapsed().as_millis() > SLOW_OPERATION_MS {
            tracing::debug!(path = %path.display(), "slow ACP filesystem read");
        }
        Ok(content)
    }

    pub async fn write_text_file(&self, path: &Path, content: &str) -> Result<(), FsFailure> {
        self.policy.check_write(path)?;
        let started = Instant::now();
        if !super::fs_policy::write_size_allowed(content.len()) {
            return Err(FsFailure::Other(
                "write content exceeds maximum size".to_string(),
            ));
        }
        let permit = self
            .operations
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FsFailure::Other("filesystem runtime is closed".to_string()))?;
        tokio::time::timeout(IO_TIMEOUT, tokio::fs::write(path, content))
            .await
            .map_err(|_| FsFailure::Other("filesystem write timed out".to_string()))?
            .map_err(|e| io_failure(path, e))?;
        drop(permit);
        if started.elapsed().as_millis() > SLOW_OPERATION_MS {
            tracing::debug!(path = %path.display(), "slow ACP filesystem write");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "pylon-fs-runtime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn strict_runtime_reads_writes_and_rejects_outside_root() {
        let root = root();
        let runtime = FileSystemRuntime::new(vec![std::fs::canonicalize(&root).unwrap()]);
        let inside = root.join("inside.txt");
        runtime.write_text_file(&inside, "hello").await.unwrap();
        assert_eq!(runtime.read_text_file(&inside).await.unwrap(), "hello");
        let outside = root.with_file_name(format!(
            "{}-outside",
            root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        assert!(runtime
            .read_text_file(&outside.join("x.txt"))
            .await
            .is_err());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[tokio::test]
    async fn strict_constructor_rejects_missing_root_and_outside_writes() {
        let root = root();
        assert!(FileSystemRuntime::new_strict(&root.join("missing")).is_err());
        let runtime = FileSystemRuntime::new_strict(&root.join(".")).unwrap();
        let inside = root.join("inside.txt");
        runtime.write_text_file(&inside, "inside").await.unwrap();
        assert_eq!(runtime.read_text_file(&inside).await.unwrap(), "inside");
        let outside = root.with_file_name(format!(
            "{}-outside.txt",
            root.file_name().unwrap().to_string_lossy()
        ));
        assert!(runtime.write_text_file(&outside, "denied").await.is_err());
        assert!(!outside.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn runtime_enforces_write_limit() {
        let root = root();
        let runtime = FileSystemRuntime::new(Vec::new());
        let content = "x".repeat(crate::fs_policy::MAX_WRITE_BYTES + 1);
        assert!(runtime
            .write_text_file(&root.join("too-large"), &content)
            .await
            .is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn read_limits_distinguish_response_file_and_utf8_errors() {
        let root = root();
        let path = root.join("input");
        let runtime = FileSystemRuntime::new_strict(&root).unwrap();
        std::fs::write(&path, "x".repeat(MAX_READ_RESPONSE_BYTES)).unwrap();
        assert_eq!(
            runtime.read_text_file(&path).await.unwrap().len(),
            MAX_READ_RESPONSE_BYTES
        );
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_READ_RESPONSE_BYTES as u64 + 1).unwrap();
        assert_eq!(
            runtime.read_text_file(&path).await.unwrap_err().message(),
            "read response exceeds maximum size"
        );
        file.set_len(crate::fs_policy::MAX_FILE_SIZE_BYTES + 1)
            .unwrap();
        assert_eq!(
            runtime.read_text_file(&path).await.unwrap_err().message(),
            "file exceeds maximum size"
        );
        drop(file);
        std::fs::write(&path, [0xff]).unwrap();
        assert!(runtime
            .read_text_file(&path)
            .await
            .unwrap_err()
            .message()
            .contains("UTF-8"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #354：运行时负路径分类——缺失文件/缺失父目录 → NotFound（带请求 uri），
    /// roots 之外 → SandboxDenied。even unrestricted 模式下 IO NotFound 也成立。
    #[tokio::test]
    async fn runtime_classifies_missing_as_not_found_and_outside_as_denied() {
        let root = root();
        let runtime = FileSystemRuntime::new(vec![std::fs::canonicalize(&root).unwrap()]);
        let missing = root.join("no-such-file.txt");
        match runtime.read_text_file(&missing).await {
            Err(FsFailure::NotFound { uri }) => {
                assert_eq!(uri, missing.to_string_lossy())
            }
            other => panic!("expected not-found, got {other:?}"),
        }
        let orphan_write = root.join("no-such-dir").join("new.txt");
        assert!(matches!(
            runtime.write_text_file(&orphan_write, "x").await,
            Err(FsFailure::NotFound { .. })
        ));
        let outside = root.with_file_name(format!(
            "{}-outside",
            root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        assert!(matches!(
            runtime.read_text_file(&outside.join("x.txt")).await,
            Err(FsFailure::SandboxDenied { .. })
        ));
        // unrestricted 模式（无 roots）下 IO NotFound 仍成立。
        let unrestricted = FileSystemRuntime::new(Vec::new());
        match unrestricted.read_text_file(&missing).await {
            Err(FsFailure::NotFound { .. }) => {}
            other => panic!("expected not-found, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }
}
