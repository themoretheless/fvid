//! MCP adapters. Native media operations run directly on bounded blocking workers.
mod tools;
mod transport;
use rmcp::{ErrorData, RoleServer, ServerHandler, model::*, service::RequestContext};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct Server {
    root: Arc<PathBuf>,
    gate: Arc<Semaphore>,
}
impl Server {
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::with_jobs(root, 1)
    }
    /// Bound independent operations across all clones and HTTP sessions.
    pub fn with_jobs(root: impl AsRef<Path>, jobs: usize) -> std::io::Result<Self> {
        if !(1..=32).contains(&jobs) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "jobs must be between 1 and 32",
            ));
        }
        let root = root.as_ref().canonicalize()?;
        if !root.is_dir() {
            return Err(std::io::Error::other("MCP root must be a directory"));
        }
        Ok(Self {
            root: Arc::new(root),
            gate: Arc::new(Semaphore::new(jobs)),
        })
    }
    fn start_job<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<T>, tokio::sync::TryAcquireError> {
        let permit = self.gate.clone().try_acquire_owned()?;
        Ok(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        }))
    }
    fn check_relative<'a>(path: &'a str, err_msg: &'static str) -> Result<&'a Path, String> {
        use std::path::Component;
        if path.is_empty() || path.as_bytes().contains(&0) {
            return Err(err_msg.into());
        }
        let rel = Path::new(path);
        let mut has_normal = false;
        for component in rel.components() {
            match component {
                Component::Normal(_) => has_normal = true,
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(err_msg.into());
                }
            }
        }
        if !has_normal {
            return Err(err_msg.into());
        }
        Ok(rel)
    }
    fn relative_output(&self, resolved: &Path) -> String {
        resolved
            .strip_prefix(self.root.as_path())
            .unwrap_or(resolved)
            .to_string_lossy()
            .into_owned()
    }
    fn input(&self, path: &str) -> Result<PathBuf, String> {
        const ERR: &str = "input must be a regular file within MCP root";
        let rel = Self::check_relative(path, ERR)?;
        let resolved = self.root.join(rel).canonicalize().map_err(|_| ERR.to_owned())?;
        if !resolved.starts_with(self.root.as_path()) || !resolved.is_file() {
            return Err(ERR.into());
        }
        Ok(resolved)
    }
    fn output(&self, path: &str) -> Result<PathBuf, String> {
        const ERR: &str = "output must be within MCP root";
        let rel = Self::check_relative(path, ERR)?;
        let requested = self.root.join(rel);
        let filename = requested.file_name().ok_or("output filename required")?;
        let parent = requested
            .parent()
            .ok_or("output directory required")?
            .canonicalize()
            .map_err(|_| ERR.to_owned())?;
        if !parent.starts_with(self.root.as_path()) {
            return Err(ERR.into());
        }
        let resolved = parent.join(filename);
        if resolved.symlink_metadata().is_ok() {
            return Err("output already exists".into());
        }
        Ok(resolved)
    }
}
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("fvid", env!("CARGO_PKG_VERSION")))
            .with_instructions("Fvid edits local media within its configured root. Outputs must be new files. Native codecs run on CPU; GPU processing is exposed by fvid_process_y4m. Lossless guarantees apply only to documented operations. Concurrent operations are bounded by the server jobs setting; excess calls return busy. Cancellation does not stop an already running native codec. File paths refer to the server host.")
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: tools::catalog().to_vec(),
            ..Default::default()
        })
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools::catalog().iter().find(|t| t.name == name).cloned()
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if !tools::catalog().iter().any(|t| t.name == request.name) {
            return Err(ErrorData::invalid_params("unknown Fvid tool", None));
        }
        let cancel = crate::media_control::CancelFlag::new();
        let cancel_worker = cancel.clone();
        let server = self.clone();
        let job = match self.start_job(move || {
            crate::media::with_standalone_inputs(|| {
                tools::execute_cancellable(
                    &server,
                    &request.name,
                    request.arguments.unwrap_or_default(),
                    Some(cancel_worker),
                )
            })
        }) {
            Ok(job) => job,
            Err(_) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "Fvid is busy; retry after an active operation finishes",
                )])
                .into());
            }
        };
        let cancel_watch = tokio::spawn(async move {
            context.ct.cancelled().await;
            cancel.cancel();
        });
        let result = job
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None));
        cancel_watch.abort();
        let result = result?;
        Ok(match result {
            Ok(value) => CallToolResult::structured(value),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        }
        .into())
    }
}
pub use transport::run;

#[cfg(test)]
mod allocation_tests {
    use super::*;
    #[test]
    fn tools_share_immutable_schemas_across_servers_and_threads() {
        let server = Server::new(".").unwrap();
        let tool = server.get_tool("fvid_process_y4m").unwrap();
        let other = std::thread::spawn(|| {
            Server::new(".")
                .unwrap()
                .get_tool("fvid_process_y4m")
                .unwrap()
        })
        .join()
        .unwrap();
        assert!(Arc::ptr_eq(&tool.input_schema, &other.input_schema));
        assert_eq!(tools::catalog().len(), 13);
        assert!(server.get_tool("missing").is_none());
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn jobs_overlap_and_cancelled_handles_keep_capacity_until_work_finishes() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let server = Server::with_jobs(".", 2).unwrap();
            let clone = server.clone();
            let (started, starts) = mpsc::channel();
            let (release_one, wait_one) = mpsc::channel();
            let (release_two, wait_two) = mpsc::channel();
            let first_started = started.clone();
            let first = server
                .start_job(move || {
                    first_started.send(1).unwrap();
                    wait_one.recv_timeout(Duration::from_secs(5)).unwrap();
                })
                .unwrap();
            let second = clone
                .start_job(move || {
                    started.send(2).unwrap();
                    wait_two.recv_timeout(Duration::from_secs(5)).unwrap();
                })
                .unwrap();
            // Both workers must start before either is allowed to finish.
            starts.recv_timeout(Duration::from_secs(5)).unwrap();
            starts.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(server.start_job(|| ()).is_err());
            first.abort();
            assert!(clone.start_job(|| ()).is_err());
            // Async tasks remain schedulable while both native workers are blocked.
            assert_eq!(tokio::spawn(async { 42 }).await.unwrap(), 42);
            release_one.send(()).unwrap();
            first.await.unwrap();
            assert_eq!(clone.start_job(|| 7).unwrap().await.unwrap(), 7);
            release_two.send(()).unwrap();
            second.await.unwrap();
            assert_eq!(server.gate.available_permits(), 2);
            assert!(
                server
                    .start_job(|| panic!("test worker failure"))
                    .unwrap()
                    .await
                    .is_err()
            );
            assert_eq!(server.gate.available_permits(), 2);
        });
    }
    #[test]
    fn job_limits_are_validated() {
        assert!(Server::with_jobs(".", 0).is_err());
        assert!(Server::with_jobs(".", 33).is_err());
    }
    #[test]
    fn mcp_path_validation_rejects_escape_and_returns_uniform_errors() {
        let dir = std::env::temp_dir().join(format!("fvid-mcp-sandbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir).unwrap();
        let e1 = server.input("/etc/hosts").unwrap_err();
        let e2 = server.input("/nonexistent_secret_path_12345").unwrap_err();
        let e3 = server.input("../outside.y4m").unwrap_err();
        let e4 = server.input("missing_inside.y4m").unwrap_err();
        assert_eq!(e1, e2);
        assert_eq!(e1, e3);
        assert_eq!(e1, e4);
        assert!(!e1.contains(&dir.to_string_lossy().to_string()));
        assert!(server.output("../escape.mkv").is_err());
        assert!(server.output("/tmp/escape.mkv").is_err());
        let ok_out = server.output("clean.mkv").unwrap();
        assert_eq!(server.relative_output(&ok_out), "clean.mkv");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
