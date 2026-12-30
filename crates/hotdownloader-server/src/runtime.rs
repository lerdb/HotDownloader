//! 独立进程组装共享核心。此模块持有任务和调度器，HTTP 连接只借用它们。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use futures_util::future::BoxFuture;
use hotdownloader_core::adapters::local::download_file::LocalDownloadFileOpener;
use hotdownloader_core::adapters::local::file_deleter::LocalFileDeleter;
use hotdownloader_core::adapters::local::postprocess::LocalDownloadPostprocessor;
use hotdownloader_core::adapters::local::task_repository::JsonTaskRepository;
use hotdownloader_core::download::config::{DownloadConfig, DownloadConfigProvider};
use hotdownloader_core::download::context::TaskContext;
use hotdownloader_core::download::engine::{DownloadEngine, DownloadTaskRunner, TaskController};
use hotdownloader_core::download::link::PlatformDownloadLinkProvider;
use hotdownloader_core::download::ports::{
    DownloadProgressSink, DownloadWorkerPorts, NoopCompletionNotifier,
};
use hotdownloader_core::download::worker::download_task;
use hotdownloader_core::platforms::qqmusic::login::FileLoginStore;
use hotdownloader_core::settings::patch::{
    apply_patch, snapshot, SettingsPatch, SettingsPatchError, SettingsScope, SettingsSnapshot,
};
use hotdownloader_core::task::contract::{TaskRecord, TaskStatus};
use hotdownloader_core::task::rules::TaskRules;
use hotdownloader_core::task::service::TaskEnvironment;
use hotdownloader_core::task::state::{TaskEventSink, TaskState};
use serde_json::Value;
use tokio::sync::broadcast;

/// SSE 与任务操作共用一个事件总线。发送端没有订阅者时仍照常执行任务。
#[derive(Clone, Debug)]
pub struct ServerEvent {
    pub name: &'static str,
    pub data: String,
}

pub struct ServerEvents {
    sender: broadcast::Sender<ServerEvent>,
    monitors: Option<Arc<crate::monitor::MonitorService>>,
}

impl Default for ServerEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerEvents {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(512);
        Self {
            sender,
            monitors: None,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.sender.subscribe()
    }

    pub fn send(&self, name: &'static str, data: String) {
        // 没有浏览器订阅是正常情况；下载任务不能依赖事件发送结果。
        let _ = self.sender.send(ServerEvent { name, data });
    }
}

impl TaskEventSink for ServerEvents {
    fn updated(&self, task: TaskRecord) {
        if let Some(monitors) = &self.monitors {
            if let Err(error) = monitors.observe_task(&task) {
                monitors
                    .persistence_failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                log::error!("保存监控台账失败: {error}");
            }
        }
        // 高频进度只走 SSE；稳定的完成和错误状态才写入容器日志。
        match task.status {
            TaskStatus::Completed => log::info!("任务 {} 下载完成", task.id),
            TaskStatus::Error => log::warn!(
                "任务 {} 失败: {}",
                task.id,
                task.error_msg.as_deref().unwrap_or("未知原因")
            ),
            _ => {}
        }
        if let Ok(data) = serde_json::to_string(&task) {
            self.send("task-updated", data);
        }
    }

    fn removed(&self, task_id: &str) {
        log::info!("任务 {} 已删除", task_id);
        self.send("task-removed", serde_json::json!(task_id).to_string());
    }
}

/// 配置从独立服务的数据目录读取一次。任务启动时仍得到自己的配置快照。
pub struct ServerEnvironment {
    settings: RwLock<Value>,
    settings_path: PathBuf,
    default_download_dir: String,
    library_store: Option<Arc<crate::monitor::store::Store>>,
}

impl ServerEnvironment {
    pub fn load(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join("settings.json");
        let settings = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .map_err(|error| format!("解析 settings.json 失败: {error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::json!({})
            }
            Err(error) => return Err(format!("读取 settings.json 失败: {error}")),
        };
        if !settings.is_object() {
            return Err("settings.json 必须是 JSON 对象".into());
        }
        let download_root = match std::env::var_os("HOTDOWNLOADER_DOWNLOAD_DIR") {
            Some(directory) => PathBuf::from(directory),
            None => data_dir.join("downloads"),
        };
        if !download_root.is_absolute() {
            return Err("独立服务下载目录必须是绝对路径".into());
        }
        std::fs::create_dir_all(&download_root)
            .map_err(|error| format!("创建下载目录失败: {error}"))?;
        let default_download_dir = download_root.to_string_lossy().to_string();
        let mut settings = settings;
        // 网页不能选择容器外任意路径，实际下载目录只由服务启动环境决定。
        settings["downloadDir"] = Value::String(default_download_dir.clone());
        if let Some(object) = settings.as_object_mut() {
            object.remove("safFolderUri");
            object.remove("safFolderName");
        }
        Ok(Self {
            settings: RwLock::new(settings),
            settings_path: path,
            default_download_dir,
            library_store: None,
        })
    }

    pub fn settings_snapshot(&self) -> SettingsSnapshot {
        snapshot(&self.settings.read().unwrap())
    }

    pub fn default_download_dir(&self) -> &str {
        &self.default_download_dir
    }

    pub fn artist_separator(&self) -> String {
        self.settings.read().unwrap()["artistSeparator"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("、")
            .to_string()
    }

    pub fn patch_settings(
        &self,
        patch: SettingsPatch,
    ) -> Result<(SettingsSnapshot, bool), SettingsPatchError> {
        // 写锁覆盖比较原值、合并、写盘和内存更新。两个请求即使同时到达，
        // 后一个也只能基于前一个已提交的状态判断冲突。
        let mut current = self.settings.write().unwrap();
        let applied = apply_patch(&current, patch, SettingsScope::Web)?;
        if applied.changed_fields.is_empty() {
            return Ok((applied.snapshot, false));
        }
        let concurrency_changed = applied
            .changed_fields
            .iter()
            .any(|field| field == "maxConcurrent");
        let bytes = serde_json::to_vec_pretty(&applied.stored)
            .map_err(|error| SettingsPatchError::Invalid(error.to_string()))?;
        let temporary = self.settings_path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes).map_err(|error| {
            SettingsPatchError::Invalid(format!("写入设置临时文件失败: {error}"))
        })?;
        #[cfg(windows)]
        if self.settings_path.exists() {
            std::fs::copy(&temporary, &self.settings_path).map_err(|error| {
                SettingsPatchError::Invalid(format!("更新设置文件失败: {error}"))
            })?;
            let _ = std::fs::remove_file(&temporary);
        } else {
            std::fs::rename(&temporary, &self.settings_path).map_err(|error| {
                SettingsPatchError::Invalid(format!("保存设置文件失败: {error}"))
            })?;
        }
        #[cfg(not(windows))]
        std::fs::rename(&temporary, &self.settings_path)
            .map_err(|error| SettingsPatchError::Invalid(format!("保存设置文件失败: {error}")))?;

        *current = applied.stored;
        Ok((applied.snapshot, concurrency_changed))
    }

    pub fn max_concurrent(&self) -> u32 {
        self.settings.read().unwrap()["maxConcurrent"]
            .as_u64()
            .map(|value| value.clamp(1, 32) as u32)
            .unwrap_or(3)
    }
}

impl DownloadConfigProvider for ServerEnvironment {
    fn current(&self) -> DownloadConfig {
        DownloadConfig::from_settings(&self.settings.read().unwrap(), &self.default_download_dir)
    }
}

impl TaskEnvironment for ServerEnvironment {
    fn existing_download(
        &self,
        song: &hotdownloader_core::task::contract::SongInput,
    ) -> Result<Option<String>, String> {
        let Some(store) = &self.library_store else {
            return Ok(None);
        };
        Ok(store
            .downloaded_paths(song)?
            .into_iter()
            .find(|path| Path::new(path).is_file()))
    }
    fn task_rules(&self) -> TaskRules {
        TaskRules::from_settings(&self.settings.read().unwrap())
    }

    fn download_config(&self) -> DownloadConfig {
        self.current()
    }

    fn file_exists(&self, path: &str, is_saf: bool, _saf_folder_uri: Option<&str>) -> bool {
        !is_saf && Path::new(path).exists()
    }

    fn file_len(&self, path: &str, is_saf: bool) -> Option<u64> {
        if is_saf {
            None
        } else {
            std::fs::metadata(path).ok().map(|metadata| metadata.len())
        }
    }
}

/// 进度先更新 TaskState，再由 TaskState 的事件端口广播完整任务记录。
struct ServerProgress {
    tasks: Arc<TaskState>,
    events: Arc<ServerEvents>,
}

impl DownloadProgressSink for ServerProgress {
    fn paused(&self, task_id: &str, reason: &str) {
        if let Err(error) = self.tasks.update(task_id, true, |task| {
            task.status = TaskStatus::Paused;
            task.error_msg = Some(reason.into());
            task.speed = None;
        }) {
            log::error!("保存队列暂停状态失败: {error}");
        }
    }
    fn progress(&self, task_id: &str, downloaded: u64, total: u64, speed: u64) {
        self.tasks.progress(task_id, downloaded, total, speed);
    }

    fn file_complete(
        &self,
        task_id: &str,
        checkpoint: Option<&hotdownloader_core::task::contract::AudioCheckpoint>,
    ) -> Result<(), String> {
        self.tasks.file_complete(task_id, checkpoint)
    }

    fn completed(
        &self,
        task_id: &str,
        final_path: &str,
        _saf_folder_uri: Option<String>,
    ) -> Result<(), String> {
        self.tasks.completed(task_id, final_path)
    }

    fn error(&self, task_id: &str, message: &str) {
        self.tasks.failed(task_id, message, None);
    }

    fn link_expired(&self, task_id: &str, current_offset: u64) {
        self.tasks.failed(task_id, "链接过期", Some(current_offset));
    }

    fn metadata_error(&self, task_id: &str, message: &str) {
        self.events.send(
            "download-metadata-error",
            serde_json::json!({ "taskId": task_id, "errorMsg": message }).to_string(),
        );
    }
}

struct ServerRunner {
    settings: Arc<ServerEnvironment>,
    links: Arc<PlatformDownloadLinkProvider>,
    progress: Arc<ServerProgress>,
}

impl DownloadTaskRunner for ServerRunner {
    fn run(&self, context: TaskContext, controller: TaskController) -> BoxFuture<'static, bool> {
        let config = self.settings.current();
        let links = self.links.clone();
        let progress = self.progress.clone();
        let settings = self.settings.clone();
        Box::pin(async move {
            let fallback = hotdownloader_core::download::fallback::TaskQualityFallback::new(
                &progress.tasks,
                settings.as_ref(),
            );
            let opener = LocalDownloadFileOpener;
            let deleter = LocalFileDeleter;
            let postprocessor = LocalDownloadPostprocessor;
            download_task(
                context,
                controller,
                config,
                DownloadWorkerPorts {
                    quality_fallback: Some(&fallback),
                    link_provider: links.as_ref(),
                    progress_sink: progress.as_ref(),
                    file_opener: &opener,
                    file_deleter: &deleter,
                    postprocessor: &postprocessor,
                },
            )
            .await
        })
    }

    fn report_error(&self, task_id: &str, message: &str) {
        self.progress.error(task_id, message);
    }
}

/// 进程级状态。浏览器关闭只会丢弃 HTTP/SSE 连接，不会丢弃这里的引擎。
pub struct ServerRuntime {
    pub monitors: Arc<crate::monitor::MonitorService>,
    pub tasks: Arc<TaskState>,
    pub engine: DownloadEngine,
    pub environment: Arc<ServerEnvironment>,
    pub events: Arc<ServerEvents>,
    pub login_store: Arc<FileLoginStore>,
    pub netease_store: Arc<hotdownloader_core::platforms::netease::login::Store>,
    pub kugou_store: Arc<hotdownloader_core::platforms::kugou::login::Store>,
    pub playback: crate::playback::PlaybackSessions,
    pub playback_links: Arc<PlatformDownloadLinkProvider>,
    pub auth: crate::auth::AccessAuth,
    pub web_dir: PathBuf,
    settings_patch_lock: Mutex<()>,
}

impl ServerRuntime {
    #[cfg(test)]
    pub(crate) fn test_runtime(
        data_dir: &Path,
        monitors: Arc<crate::monitor::MonitorService>,
    ) -> Arc<Self> {
        Self::test_runtime_with_repository(
            data_dir,
            monitors,
            Arc::new(JsonTaskRepository::new(data_dir.join("tasks.json"))),
        )
    }

    #[cfg(test)]
    pub(crate) fn test_runtime_with_repository(
        data_dir: &Path,
        monitors: Arc<crate::monitor::MonitorService>,
        repository: Arc<dyn hotdownloader_core::task::state::TaskRepository>,
    ) -> Arc<Self> {
        struct NoNetworkRunner;
        impl DownloadTaskRunner for NoNetworkRunner {
            fn run(&self, _: TaskContext, _: TaskController) -> BoxFuture<'static, bool> {
                panic!("测试不允许真实下载")
            }
            fn report_error(&self, _: &str, _: &str) {}
        }
        let mut environment = ServerEnvironment::load(data_dir).unwrap();
        environment.library_store = Some(monitors.store.clone());
        let environment = Arc::new(environment);
        let mut events = ServerEvents::new();
        events.monitors = Some(monitors.clone());
        let events = Arc::new(events);
        let tasks = Arc::new(TaskState::load(repository, events.clone()).unwrap());
        Arc::new(Self {
            monitors,
            tasks,
            engine: DownloadEngine::new(
                Arc::new(NoNetworkRunner),
                Arc::new(LocalFileDeleter),
                Arc::new(NoopCompletionNotifier),
            ),
            environment,
            events,
            login_store: Arc::new(FileLoginStore::new(data_dir.join("qq-credentials.json"))),
            netease_store: Arc::new(hotdownloader_core::platforms::netease::login::Store::new(
                data_dir.join("netease-credentials.json"),
            )),
            kugou_store: Arc::new(hotdownloader_core::platforms::kugou::login::Store::new(
                data_dir.join("kugou-credentials.json"),
            )),
            playback: Default::default(),
            playback_links: Arc::new(PlatformDownloadLinkProvider::from_credentials_file(
                data_dir.join("qq-credentials.json"),
            )),
            auth: crate::auth::AccessAuth::None,
            web_dir: data_dir.into(),
            settings_patch_lock: Mutex::new(()),
        })
    }

    pub fn start(data_dir: PathBuf, auth: crate::auth::AccessAuth) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir).map_err(|error| format!("创建数据目录失败: {error}"))?;
        let data_dir = data_dir
            .canonicalize()
            .map_err(|error| format!("解析数据目录失败: {error}"))?;
        let monitors = crate::monitor::MonitorService::open(&data_dir)?;
        let mut environment = ServerEnvironment::load(&data_dir)?;
        environment.library_store = Some(monitors.store.clone());
        let environment = Arc::new(environment);
        // 提前校验环境配置，配置错误应在启动时明确报告。
        crate::monitor::library::roots(
            environment.default_download_dir(),
            &environment.current().naming_template,
            &environment.artist_separator(),
        )?;
        let mut events = ServerEvents::new();
        events.monitors = Some(monitors.clone());
        let events = Arc::new(events);
        let repository = Arc::new(JsonTaskRepository::new(data_dir.join("tasks.json")));
        let tasks = Arc::new(TaskState::load(repository, events.clone())?);
        let progress = Arc::new(ServerProgress {
            tasks: tasks.clone(),
            events: events.clone(),
        });
        let netease_store = Arc::new(hotdownloader_core::platforms::netease::login::Store::new(
            data_dir.join("netease-credentials.json"),
        ));
        let kugou_store = Arc::new(hotdownloader_core::platforms::kugou::login::Store::new(
            data_dir.join("kugou-credentials.json"),
        ));
        let queue = Arc::new(hotdownloader_core::download::queue::QueueControl::default());
        let links = Arc::new(
            PlatformDownloadLinkProvider::from_credentials_file(
                data_dir.join("qq-credentials.json"),
            )
            .with_queue_control(queue.clone())
            .with_kugou_store(kugou_store.clone())
            .with_netease_store(netease_store.clone()),
        );
        let login_store = Arc::new(FileLoginStore::new(data_dir.join("qq-credentials.json")));
        let runner = Arc::new(ServerRunner {
            settings: environment.clone(),
            links: links.clone(),
            progress,
        });
        let engine = DownloadEngine::new(
            runner,
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        )
        .with_queue_control(queue);
        engine.set_concurrency(environment.max_concurrent());
        let runtime = Arc::new(Self {
            monitors,
            tasks,
            engine: engine.clone(),
            environment,
            events,
            login_store,
            kugou_store,
            netease_store,
            playback: Default::default(),
            playback_links: links,
            settings_patch_lock: Mutex::new(()),
            auth,
            web_dir: std::env::var_os("HOTDOWNLOADER_WEB_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./dist")),
        });
        tokio::spawn(async move {
            // 每个下载任务在引擎内独立结束；一个任务的失败不会终止调度循环。
            engine.run_scheduler().await;
        });
        crate::monitor::start(&runtime);
        Ok(runtime)
    }

    pub fn patch_settings(
        &self,
        patch: SettingsPatch,
    ) -> Result<SettingsSnapshot, SettingsPatchError> {
        // 事件与调度器更新也按提交顺序执行，订阅者不会先收到较新的修订。
        let _guard = self.settings_patch_lock.lock().unwrap();
        let before = self.environment.settings_snapshot().revision;
        let (saved, concurrency_changed) = self.environment.patch_settings(patch)?;
        if concurrency_changed {
            self.engine
                .set_concurrency(self.environment.max_concurrent());
        }
        if saved.revision != before {
            self.events
                .send("settings-updated", serde_json::to_string(&saved).unwrap());
        }
        Ok(saved)
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use serde_json::{json, Map};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn concurrent_field_updates_are_merged_and_persisted() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("hotdownloader-settings-{nonce}"));
        std::fs::create_dir_all(&directory).unwrap();
        let environment = Arc::new(ServerEnvironment::load(&directory).unwrap());

        // 两个页面都从旧快照出发，但修改不同字段；写锁应让两次持久化都保留。
        let handles: Vec<_> = [
            ("maxConcurrent", json!(5)),
            ("namingTemplate", json!("{artist}")),
        ]
        .into_iter()
        .map(|(field, value)| {
            let environment = environment.clone();
            std::thread::spawn(move || {
                environment
                    .patch_settings(SettingsPatch {
                        changes: Map::from_iter([(field.to_string(), value)]),
                        expected: Map::from_iter([(field.to_string(), Value::Null)]),
                    })
                    .unwrap();
            })
        })
        .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let saved: Value =
            serde_json::from_slice(&std::fs::read(directory.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(saved["maxConcurrent"], 5);
        assert_eq!(saved["namingTemplate"], "{artist}");
        assert_eq!(saved["_settingsRevision"], 2);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
