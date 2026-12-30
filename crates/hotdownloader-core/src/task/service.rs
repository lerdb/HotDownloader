use std::sync::Arc;

use tokio::sync::Mutex;

use crate::download::config::DownloadConfig;
use crate::download::context::{SongInfo, TaskContext};
use crate::download::engine::DownloadEngine;
use crate::platforms::Platform;
use crate::task::contract::{
    BatchResult, CreateTaskRequest, CreateTaskResult, DuplicateAction, TaskRecord, TaskStatus,
};
use crate::task::identity::RecordingIdentity;
use crate::task::rules::TaskRules;
use crate::task::state::TaskState;

/// 运行时只提供设置快照和文件系统查询。任务的创建、冲突处理和重试规则留在核心。
/// SAF 的路径解释由 Tauri 实现；普通服务端只需检查本地文件。
pub trait TaskEnvironment: Send + Sync {
    fn task_rules(&self) -> TaskRules;
    fn download_config(&self) -> DownloadConfig;
    fn file_exists(&self, path: &str, is_saf: bool, saf_folder_uri: Option<&str>) -> bool;
    fn file_len(&self, path: &str, is_saf: bool) -> Option<u64>;
    /// 运行时可查询独立于任务历史保存的下载记录；仅返回仍存在的完整文件。
    fn existing_download(
        &self,
        _song: &crate::task::contract::SongInput,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// 每个命令临时借用运行时管理的状态与引擎，不持有窗口或 IPC 句柄。
pub struct TaskService<'a> {
    state: &'a TaskState,
    engine: &'a DownloadEngine,
    environment: &'a dyn TaskEnvironment,
}

/// 路径检查使用一次配置快照，重命名时继续使用同一个 SAF 目录。
struct PathCheck {
    original_path: String,
    exists: bool,
    suggested_path: String,
    is_saf: bool,
    saf_folder_uri: Option<String>,
}

impl<'a> TaskService<'a> {
    pub fn new(
        state: &'a TaskState,
        engine: &'a DownloadEngine,
        environment: &'a dyn TaskEnvironment,
    ) -> Self {
        Self {
            state,
            engine,
            environment,
        }
    }

    // 创建、控制、重试都由这里编排。页面关闭后下载器仍依靠 TaskState
    // 和自身的调度循环继续工作，HTTP 与 IPC 入口都不拥有任务。
    pub fn load_tasks(&self) -> Vec<TaskRecord> {
        self.state.list()
    }

    async fn register_engine_task(&self, task: &TaskRecord) -> Result<(), String> {
        let mut task = task.clone();
        // 旧版失败任务可能已保存超长目标；仅修复尚未创建的文件，不移动已有片段。
        if let Some(saved) = task
            .save_path
            .as_deref()
            .filter(|_| task.audio_checkpoint.is_none())
        {
            let config = self.environment.download_config();
            let is_saf = config.download_dir == "saf://" && cfg!(target_os = "android");
            if !self
                .environment
                .file_exists(saved, is_saf, config.saf_folder_uri.as_deref())
            {
                let path = std::path::Path::new(saved);
                let safe = crate::download::path::bounded_path(
                    path.parent().unwrap_or_else(|| std::path::Path::new(".")),
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .ok_or("无效文件名")?,
                    path.extension()
                        .and_then(|extension| extension.to_str())
                        .unwrap_or(""),
                    "",
                    is_saf,
                )?;
                if safe != saved {
                    let safe =
                        self.unique_path(&safe, &safe, is_saf, config.saf_folder_uri.as_deref())?;
                    task = self.state.update(&task.id, true, |task| {
                        task.path_warning = crate::download::path::truncation_warning(&safe);
                        task.save_path = Some(safe);
                        task.downloaded = 0;
                        task.file_path = None;
                    })?;
                }
            }
        }
        // 持久化记录是下载器上下文的来源。重试旧任务时可用同一记录重建上下文，
        // 无需依赖前端页面保留 URL、路径或下载参数。
        let platform = task.platform.parse::<Platform>()?;
        let context = TaskContext {
            task_id: task.id.clone(),
            platform,
            song_id: task.song_id,
            song_mid: task.song_mid.clone(),
            url: String::new(),
            save_path: task.save_path.clone().unwrap_or_default(),
            quality: task.quality.clone(),
            audio_checkpoint: task.audio_checkpoint.clone(),
            quality_filename: task.filename.clone(),
            key: String::new(),
            file_size: task.file_size,
            downloaded_offset: task.downloaded,
            song_info: SongInfo {
                title: task.song_title.clone(),
                artist: task.artist.clone(),
                album: task.album.clone(),
                quality: task.quality.clone(),
                cover_url: task.cover_url.clone(),
            },
            // 引擎和 worker 共享此路径状态，用于下载完成后删除目标文件。
            final_path: Arc::new(Mutex::new(None)),
        };
        self.engine.add_task(context).await;
        Ok(())
    }

    async fn resume_offset(&self, task: &TaskRecord) -> u64 {
        if let Some(audio) = &task.audio_checkpoint {
            return audio.size;
        }
        // 内存中的 downloaded 可能来自上次进度事件，断点续传必须以实际文件长度为准。
        // SAF 路径不能直接用 std::fs 读取；此处回退到 0，让下载器从头处理。
        let path = match task.save_path.as_deref() {
            Some(path) if std::path::Path::new(path).is_absolute() => Some(path.to_string()),
            _ => self
                .task_path_check(task)
                .await
                .ok()
                .filter(|result| !result.is_saf)
                .map(|result| result.original_path),
        };
        // 文件大小超过预期总量时不能继续追加，否则可能损坏目标文件。
        path.and_then(|path| self.environment.file_len(&path, false))
            .filter(|size| task.file_size == 0 || *size <= task.file_size)
            .unwrap_or(0)
    }

    fn unique_path(
        &self,
        original: &str,
        suggested: &str,
        is_saf: bool,
        saf_folder_uri: Option<&str>,
    ) -> Result<String, String> {
        self.unique_path_in_batch(original, suggested, is_saf, saf_folder_uri, &[])
    }

    fn unique_path_in_batch(
        &self,
        original: &str,
        suggested: &str,
        is_saf: bool,
        saf_folder_uri: Option<&str>,
        pending: &[TaskRecord],
    ) -> Result<String, String> {
        let reserved = |path: &str| self.state.path_reserved_in_batch(path, pending);
        if !reserved(suggested)
            && !self
                .environment
                .file_exists(suggested, is_saf, saf_folder_uri)
        {
            return Ok(suggested.to_string());
        }
        for n in 1..10_000 {
            let candidate = crate::download::path::numbered_path(original, n, is_saf)?;
            if !reserved(&candidate)
                && !self
                    .environment
                    .file_exists(&candidate, is_saf, saf_folder_uri)
            {
                return Ok(candidate);
            }
        }
        Err("无法生成不重复的文件名".into())
    }

    pub async fn create_download_task(
        &self,
        request: CreateTaskRequest,
    ) -> Result<CreateTaskResult, String> {
        self.create_task(request, false).await
    }

    /// 自动补齐还复用历史任务；明确重下与普通下载仅复用尚未结束的任务。
    pub async fn create_automatic_task(
        &self,
        request: CreateTaskRequest,
        force_download: bool,
    ) -> Result<CreateTaskResult, String> {
        self.create_task(request, !force_download).await
    }

    async fn create_task(
        &self,
        request: CreateTaskRequest,
        reuse_history: bool,
    ) -> Result<CreateTaskResult, String> {
        self.create_batch(vec![request], reuse_history)
            .await?
            .pop()
            .unwrap()
    }

    pub async fn create_download_tasks(
        &self,
        requests: Vec<CreateTaskRequest>,
    ) -> Result<Vec<Result<CreateTaskResult, String>>, String> {
        if requests.is_empty() || requests.len() > 50 {
            return Err("每批应包含 1 至 50 首歌曲".into());
        }
        self.create_batch(requests, false).await
    }

    async fn create_batch(
        &self,
        requests: Vec<CreateTaskRequest>,
        reuse_history: bool,
    ) -> Result<Vec<Result<CreateTaskResult, String>>, String> {
        let _guard = self.state.creation_lock.lock().await;
        let mut pending = Vec::new();
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            let result = self.prepare_task(request, reuse_history, &pending).await;
            if let Ok(CreateTaskResult::Created { task }) = &result {
                pending.push((**task).clone());
            }
            results.push(result);
        }
        // 整批只提交一次，失败时既不广播也不注册下载器。
        self.state.insert_many(&pending)?;
        for result in &mut results {
            if let Ok(CreateTaskResult::Created { task }) = result {
                if task.status == TaskStatus::Waiting {
                    if let Err(e) = self.register_engine_task(task).await {
                        self.state.failed(&task.id, &e, None);
                        *result = Err(e);
                    }
                }
            }
        }
        Ok(results)
    }

    async fn prepare_task(
        &self,
        request: CreateTaskRequest,
        reuse_history: bool,
        pending: &[TaskRecord],
    ) -> Result<CreateTaskResult, String> {
        request.song.platform.parse::<Platform>()?;
        let state = self.state;
        let matches = state.matching(&request.song);
        if let Some(task) = matches
            .iter()
            .chain(pending.iter().filter(|task| {
                RecordingIdentity::from(*task).matches(RecordingIdentity::from(&request.song))
            }))
            .filter(|task| {
                reuse_history || !matches!(task.status, TaskStatus::Completed | TaskStatus::Error)
            })
            .max_by_key(|task| {
                (
                    !matches!(task.status, TaskStatus::Completed | TaskStatus::Error),
                    task.added_at,
                    task.id.clone(),
                )
            })
        {
            return Ok(CreateTaskResult::Existing {
                task: Box::new(task.clone()),
            });
        }
        let rules = self.environment.task_rules();
        let config = self.environment.download_config();
        let action = request
            .duplicate_action
            .or(match rules.duplicate_strategy.as_str() {
                "overwrite" => Some(DuplicateAction::Overwrite),
                "rename" => Some(DuplicateAction::Rename),
                "cancel" => Some(DuplicateAction::Cancel),
                _ => None,
            });
        let completed = matches.iter().any(|task| {
            task.status == TaskStatus::Completed
                && task
                    .file_path
                    .as_deref()
                    .or(task.save_path.as_deref())
                    .is_some_and(|path| {
                        self.environment.file_exists(
                            path,
                            config.download_dir == "saf://",
                            config.saf_folder_uri.as_deref(),
                        )
                    })
        });
        if completed || self.environment.existing_download(&request.song)?.is_some() {
            match action {
                Some(DuplicateAction::Cancel) => return Ok(CreateTaskResult::Cancelled),
                None => {
                    return Ok(CreateTaskResult::NeedsConfirmation {
                        song_title: request.song.title,
                    })
                }
                _ => {}
            }
        }
        let selected = rules
            .initial_quality(&request.desired_quality, &request.song.qualities)
            .cloned();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis() as u64;
        let id = format!("{now:x}-{:x}", rand::random::<u64>());
        // 即使音质不可用，也建立可见的错误任务，供用户查看失败原因。
        let mut task = TaskRecord {
            id,
            platform: request.song.platform,
            song_id: request.song.id,
            song_mid: request.song.mid,
            song_title: request.song.title,
            artist: request.song.artist,
            album: request.song.album,
            cover_url: request.song.cover_url,
            media_mid: request.song.media_mid,
            filename: selected
                .as_ref()
                .map_or_else(String::new, |q| q.filename.clone()),
            quality: selected
                .as_ref()
                .map_or(request.desired_quality, |q| q.quality.clone()),
            status: if selected.is_some() {
                TaskStatus::Waiting
            } else {
                TaskStatus::Error
            },
            error_kind: selected
                .is_none()
                .then_some(super::contract::TaskErrorKind::Quality),
            audio_checkpoint: None,
            error_msg: if selected.is_some() {
                None
            } else {
                Some("所选音质不可用".into())
            },
            file_path: None,
            file_size: selected.as_ref().map_or(0, |q| q.size),
            downloaded: 0,
            retry_count: 0,
            added_at: now,
            available_qualities: Some(request.song.qualities),
            speed: None,
            save_path: None,
            path_warning: None,
        };

        if selected.is_some() {
            let path = self.task_path_check(&task).await?;
            let reserved = state.path_reserved_in_batch(&path.original_path, pending);
            if path.exists || reserved {
                // 请求中的显式选择优先于默认策略；ask 返回结果让 UI 弹窗，
                // 用户决定后再调用同一个命令，不能由 UI 自己计算重命名路径。
                match action {
                    None => {
                        return Ok(CreateTaskResult::NeedsConfirmation {
                            song_title: task.song_title,
                        })
                    }
                    Some(DuplicateAction::Cancel) => return Ok(CreateTaskResult::Cancelled),
                    Some(DuplicateAction::Rename) => {
                        task.save_path = Some(self.unique_path_in_batch(
                            &path.original_path,
                            &path.suggested_path,
                            path.is_saf,
                            path.saf_folder_uri.as_deref(),
                            pending,
                        )?)
                    }
                    Some(DuplicateAction::Overwrite) if reserved => {
                        // 正在使用的目标文件不能覆盖，否则会破坏另一任务的下载。
                        return Err("同名任务正在下载，请选择保留两份".into());
                    }
                    Some(DuplicateAction::Overwrite) => task.save_path = Some(path.original_path),
                }
            } else {
                task.save_path = Some(path.original_path);
            }
        }

        task.path_warning = task
            .save_path
            .as_deref()
            .and_then(crate::download::path::truncation_warning);
        Ok(CreateTaskResult::Created {
            task: Box::new(task),
        })
    }

    pub async fn pause_task(&self, task_id: String) -> Result<(), String> {
        let state = self.state;
        let _creation_guard = state.creation_lock.lock().await;
        self.pause_task_locked(task_id).await
    }

    fn mark_paused(task: &mut TaskRecord) -> bool {
        if !matches!(task.status, TaskStatus::Waiting | TaskStatus::Downloading) {
            return false;
        }
        task.status = TaskStatus::Paused;
        task.speed = None;
        true
    }

    async fn pause_task_locked(&self, task_id: String) -> Result<(), String> {
        let state = self.state;
        let task = state.get(&task_id).ok_or("任务不存在")?;
        if task.status != TaskStatus::Downloading && task.status != TaskStatus::Waiting {
            return Err("只有等待或下载中的任务可以暂停".into());
        }
        // 持久化通过后才改变控制器，写盘失败时 worker 继续原来的工作。
        let changed = state.update_many(std::slice::from_ref(&task_id), Self::mark_paused)?;
        if changed.is_empty() {
            return Err("任务已结束或进入收尾阶段".into());
        }
        self.engine.pause(&task_id).await;
        if self.engine.queue.status().paused {
            self.engine.queue.remember_paused(&task_id);
        }
        Ok(())
    }

    pub async fn resume_task(&self, task_id: String) -> Result<(), String> {
        let state = self.state;
        let _creation_guard = state.creation_lock.lock().await;
        let result = self.resume_many_locked(&[task_id]).await?;
        match result.errors.into_iter().next() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 一次提交所有可恢复任务的等待状态，保存失败时不唤醒任何控制器。
    async fn resume_many_locked(&self, ids: &[String]) -> Result<BatchResult, String> {
        let mut offsets = std::collections::HashMap::new();
        let mut eligible = Vec::new();
        let mut errors = Vec::new();
        for id in ids {
            if self.engine.queue.status().paused {
                // 被拒绝的恢复操作不能把用户主动暂停的任务加入队列恢复名单。
                errors.push("下载队列已暂停，请先恢复队列".to_string());
                continue;
            }
            let Some(task) = self.state.get(id) else {
                errors.push(format!("任务不存在：{id}"));
                continue;
            };
            if !matches!(task.status, TaskStatus::Paused | TaskStatus::Interrupted) {
                errors.push(format!("只有暂停或中断的任务可以恢复：{id}"));
                continue;
            }
            if task.status == TaskStatus::Interrupted
                || task
                    .error_msg
                    .as_deref()
                    .is_some_and(|error| error.starts_with(crate::download::queue::QUEUE_PAUSED))
            {
                self.engine.wait_for_task_exit(id).await;
                offsets.insert(id.clone(), self.resume_offset(&task).await);
            }
            eligible.push(id.clone());
        }
        let resumed = self.state.update_many(&eligible, |task| {
            if !matches!(task.status, TaskStatus::Paused | TaskStatus::Interrupted) {
                return false;
            }
            if let Some(offset) = offsets.get(&task.id) {
                task.downloaded = *offset;
            }
            task.status = TaskStatus::Waiting;
            task.speed = None;
            task.error_msg = None;
            true
        })?;
        if resumed.len() != eligible.len() {
            errors.push(format!(
                "{} 个任务状态已变化",
                eligible.len() - resumed.len()
            ));
        }
        let mut succeeded = 0;
        for task in resumed {
            if offsets.contains_key(&task.id) || self.engine.resume(&task.id).await.is_none() {
                if let Err(error) = self.register_engine_task(&task).await {
                    self.state
                        .failed(&task.id, &format!("启动下载失败: {error}"), None);
                    errors.push(format!("{}: {error}", task.id));
                    continue;
                }
            }
            succeeded += 1;
        }
        Ok(BatchResult {
            succeeded,
            failed: ids.len() - succeeded,
            errors,
        })
    }

    pub async fn cancel_task(&self, task_id: String, delete_file: bool) -> Result<(), String> {
        let state = self.state;
        let _creation_guard = state.creation_lock.lock().await;
        self.cancel_task_locked(task_id, delete_file).await
    }

    async fn cancel_task_locked(&self, task_id: String, delete_file: bool) -> Result<(), String> {
        let task = self.state.get(&task_id).ok_or("任务不存在")?;
        self.cancel_engine_task(&task, delete_file).await?;
        self.state.remove(&task_id)
    }

    async fn cancel_engine_task(&self, task: &TaskRecord, delete_file: bool) -> Result<(), String> {
        let engine = self.engine;
        let state = self.state;
        let task_id = &task.id;
        // 已完成任务可能不在下载器活动表中，删除文件时仍须把最终路径交给引擎。
        if let Some(path) = task.file_path.as_deref().or_else(|| {
            task.save_path
                .as_deref()
                .filter(|path| std::path::Path::new(path).is_absolute())
        }) {
            engine.remember_final_path(&task_id, path).await;
        }
        if let Err(e) = engine.remove(&task_id, delete_file).await {
            if task.status != TaskStatus::Completed {
                state.failed(&task_id, &e, None);
            }
            return Err(e);
        }
        Ok(())
    }

    pub async fn remove_task(&self, task_id: String, delete_file: bool) -> Result<(), String> {
        self.cancel_task(task_id, delete_file).await
    }

    /// 批量移除任务。用于“清除所选”等场景，
    /// 避免前端逐个 invoke（每个任务一次 IPC + 一次整表写盘）导致的卡顿。
    pub async fn remove_tasks(
        &self,
        task_ids: Vec<String>,
        delete_file: bool,
    ) -> Result<BatchResult, String> {
        let _guard = self.state.creation_lock.lock().await;
        self.remove_tasks_locked(task_ids, delete_file).await
    }

    async fn remove_tasks_locked(
        &self,
        task_ids: Vec<String>,
        delete_file: bool,
    ) -> Result<BatchResult, String> {
        let mut errors: Vec<String> = Vec::new();
        // 让前端获得后端真实成功/失败数量，用于清除完成后的准确通知。
        let mut removed = Vec::new();
        let mut failed: usize = 0;
        for task_id in task_ids {
            let outcome = match self.state.get(&task_id) {
                Some(task) => self.cancel_engine_task(&task, delete_file).await,
                None => Err("任务不存在".into()),
            };
            if let Err(e) = outcome {
                log::error!("批量移除任务失败 {}: {}", task_id, e);
                // 批量移除失败时保留 task_id，便于前端/日志定位具体失败任务。
                errors.push(format!("{}: {}", task_id, e));
                failed += 1;
            } else {
                removed.push(task_id);
            }
        }
        let succeeded = self.state.remove_many(&removed)?;
        Ok(BatchResult {
            succeeded,
            failed,
            errors,
        })
    }

    pub async fn retry_task(&self, task_id: String) -> Result<bool, String> {
        self.retry_task_with_quality(task_id, None).await
    }

    pub async fn retry_task_with_quality(
        &self,
        task_id: String,
        desired_quality: Option<String>,
    ) -> Result<bool, String> {
        let state = self.state;
        let _creation_guard = state.creation_lock.lock().await;
        let mut task = state.get(&task_id).ok_or("任务不存在")?;
        if task.status != TaskStatus::Error {
            return Ok(false);
        }
        if state.has_active_duplicate(&task) {
            return Err("此歌曲已有未结束的下载任务".into());
        }
        let engine = self.engine;
        // 上一轮 worker 可能刚发出失败事件但尚未退出；先等待，避免新旧 worker 并发写入。
        engine.wait_for_task_exit(&task_id).await;
        let rules = self.environment.task_rules();
        // 已确认完整的音频仅重新排队收尾，不消耗下载重试次数，也不触发音质降级。
        if task.audio_checkpoint.is_some()
            && desired_quality
                .as_ref()
                .map_or(true, |quality| quality == &task.quality)
        {
            let queued = state.update(&task_id, true, |task| {
                task.error_msg = None;
                task.status = TaskStatus::Waiting;
            })?;
            if let Err(error) = self.register_engine_task(&queued).await {
                state.failed(&task_id, &error, None);
                return Err(error);
            }
            return Ok(true);
        }
        let next_count = task.retry_count.saturating_add(1);
        let postprocess_failed =
            task.error_kind == Some(super::contract::TaskErrorKind::Postprocess);
        if let Some(desired) = desired_quality {
            let available = task
                .available_qualities
                .as_deref()
                .ok_or("任务缺少音质信息，请重新添加下载")?;
            let selected = rules
                .initial_quality(&desired, available)
                .ok_or("所选音质及允许的降级音质不可用")?
                .clone();
            if selected.quality != task.quality {
                task.audio_checkpoint = None;
                task.quality = selected.quality;
                task.filename = selected.filename;
                task.file_size = selected.size;
                task.downloaded = 0;
                task.save_path = None;
                let path = self.task_path_check(&task).await?;
                task.save_path = Some(if path.exists || state.path_reserved(&path.original_path) {
                    self.unique_path(
                        &path.original_path,
                        &path.suggested_path,
                        path.is_saf,
                        path.saf_folder_uri.as_deref(),
                    )?
                } else {
                    path.original_path
                });
            } else {
                task.downloaded = self.resume_offset(&task).await;
            }
            task.retry_count = 0;
        } else if next_count > 3 && !postprocess_failed {
            // 次数耗尽后的行为完全由 Rust 决定；旧任务没有品质列表时不能凭空推断文件名。
            if !rules.auto_downgrade {
                state.update(&task_id, true, |t| {
                    t.retry_count = next_count;
                    t.error_msg = Some("重试次数已用尽".into());
                })?;
                return Ok(false);
            }
            let available = match task.available_qualities.as_deref() {
                Some(available) => available,
                None => {
                    state.update(&task_id, true, |t| {
                        t.retry_count = next_count;
                        t.error_msg = Some("旧任务缺少可用品质信息，请重新添加下载".into());
                    })?;
                    return Ok(false);
                }
            };
            let next = match rules.next_quality(&task.quality, available) {
                Some(next) => next.clone(),
                None => {
                    state.update(&task_id, true, |t| {
                        t.retry_count = next_count;
                        t.error_msg = Some("已无后续可用品质".into());
                    })?;
                    return Ok(false);
                }
            };
            task.quality = next.quality;
            task.filename = next.filename;
            task.file_size = next.size;
            task.downloaded = 0;
            task.retry_count = 0;
            task.save_path = None;
            // 降级后的文件名和大小都已变更，需要重新计算路径并解决冲突。
            let path = self.task_path_check(&task).await?;
            let reserved = state.path_reserved(&path.original_path);
            if path.exists || reserved {
                match rules.duplicate_strategy.as_str() {
                    "cancel" => {
                        state.update(&task_id, true, |t| {
                            t.error_msg = Some("降级目标文件已存在".into());
                        })?;
                        return Ok(false);
                    }
                    "overwrite" if !reserved => task.save_path = Some(path.original_path),
                    // 重试可能由批量操作触发，不能等待浏览器弹窗；ask 时自动保留两份。
                    _ => {
                        task.save_path = Some(self.unique_path(
                            &path.original_path,
                            &path.suggested_path,
                            path.is_saf,
                            path.saf_folder_uri.as_deref(),
                        )?)
                    }
                }
            } else {
                task.save_path = Some(path.original_path);
            }
        } else {
            // 同品质重试保留目标路径，并从磁盘重新测量已下载字节数。
            task.retry_count = next_count;
            task.downloaded = self.resume_offset(&task).await;
        }

        task.path_warning = task
            .save_path
            .as_deref()
            .and_then(crate::download::path::truncation_warning);
        // 先提交等待状态及本次重试参数，前端随后只接收状态快照。
        state.update(&task_id, true, |record| {
            record.audio_checkpoint = task.audio_checkpoint.clone();
            record.quality = task.quality.clone();
            record.filename = task.filename.clone();
            record.file_size = task.file_size;
            record.downloaded = task.downloaded;
            record.retry_count = task.retry_count;
            record.save_path = task.save_path.clone();
            record.path_warning = task.path_warning.clone();
            record.error_msg = None;
            record.status = TaskStatus::Waiting;
        })?;

        engine.forget_final_path(&task_id).await;
        // worker 可在同一次执行中降级；始终从最新持久化记录重建上下文。
        let result = self.register_engine_task(&task).await;
        if let Err(e) = result {
            state.failed(&task_id, &format!("启动下载失败: {e}"), None);
            return Err(e);
        }
        Ok(true)
    }

    pub async fn control_queue(&self, action: &str) -> Result<BatchResult, String> {
        use crate::task::contract::BatchControlRequest;
        match action {
            "pause" => {
                self.engine.queue.pause("已手动暂停下载队列".into());
                self.control_tasks(BatchControlRequest {
                    action: "pause".into(),
                    task_ids: None,
                    statuses: Some(vec![TaskStatus::Waiting, TaskStatus::Downloading]),
                    delete_file: false,
                })
                .await
            }
            "resume" => {
                let ids = self
                    .engine
                    .queue
                    .resume()
                    .into_iter()
                    .filter(|id| {
                        self.state.get(id).is_some_and(|task| {
                            matches!(task.status, TaskStatus::Paused | TaskStatus::Interrupted)
                        })
                    })
                    .collect();
                self.control_tasks(BatchControlRequest {
                    action: "resume".into(),
                    task_ids: Some(ids),
                    statuses: None,
                    delete_file: false,
                })
                .await
            }
            _ => Err("未知队列操作".into()),
        }
    }

    pub async fn control_tasks(
        &self,
        request: crate::task::contract::BatchControlRequest,
    ) -> Result<BatchResult, String> {
        if !matches!(
            request.action.as_str(),
            "pause" | "resume" | "remove" | "prioritize"
        ) {
            return Err("未知批量任务操作".into());
        }
        if request.task_ids.is_some() == request.statuses.is_some() {
            return Err("请指定任务 ID 或任务状态其中一种选择范围".into());
        }
        if request.action == "prioritize" && (request.task_ids.is_none() || request.delete_file) {
            return Err("优先下载仅接受等待任务 ID".into());
        }
        let _guard = self.state.creation_lock.lock().await;
        if request.action == "remove"
            && request
                .statuses
                .as_ref()
                .is_some_and(|states| states.contains(&TaskStatus::Waiting))
        {
            self.engine
                .queue
                .pause("取消等待任务后已暂停队列，可按需恢复".into());
        }
        let ids: Vec<String> = if let Some(ids) = request.task_ids {
            ids.into_iter()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect()
        } else {
            self.state.ids_in(request.statuses.as_deref().unwrap())
        };
        let mut result = BatchResult {
            succeeded: 0,
            failed: 0,
            errors: vec![],
        };
        if request.action == "prioritize" {
            let waiting = ids
                .iter()
                .filter(|id| {
                    self.state
                        .get(id)
                        .is_some_and(|task| task.status == TaskStatus::Waiting)
                })
                .map(String::as_str)
                .collect();
            result.succeeded = self.engine.prioritize(&waiting).await;
            result.failed = ids.len() - result.succeeded;
            if result.failed > 0 {
                result
                    .errors
                    .push(format!("{} 个任务已启动或不在等待队列中", result.failed));
            }
            return Ok(result);
        }
        if request.action == "remove" {
            return self.remove_tasks_locked(ids, request.delete_file).await;
        }
        if request.action == "pause" {
            let paused = self.state.update_many(&ids, Self::mark_paused)?;
            for task in &paused {
                self.engine.pause(&task.id).await;
            }
            if self.engine.queue.status().paused {
                for task in &paused {
                    self.engine.queue.remember_paused(&task.id);
                }
            }
            result.succeeded = paused.len();
            result.failed = ids.len() - paused.len();
            if result.failed > 0 {
                result
                    .errors
                    .push(format!("{} 个任务不存在或已无法暂停", result.failed));
            }
            return Ok(result);
        }
        self.resume_many_locked(&ids).await
    }

    pub fn set_max_concurrent(&self, max: u32) -> Result<(), String> {
        self.engine.set_concurrency(max);
        Ok(())
    }

    async fn task_path_check(&self, task: &TaskRecord) -> Result<PathCheck, String> {
        // quality 参与命名模板，创建任务与 worker 必须使用相同的 SongInfo。
        let song_info = SongInfo {
            title: task.song_title.clone(),
            artist: task.artist.clone(),
            album: task.album.clone(),
            quality: task.quality.clone(),
            cover_url: task.cover_url.clone(),
        };
        // 路径检查与 worker 使用同一套核心配置规则，避免创建和实际下载选择不同的目录。
        let config = self.environment.download_config();
        let (is_saf, download_dir, saf_folder_uri) =
            crate::download::path::resolve_task_path(&config, &song_info, &task.filename)?;

        // 路径解析交给运行时。Android 传入相对文件名，普通文件系统传入完整路径。
        let exists = self
            .environment
            .file_exists(&download_dir, is_saf, saf_folder_uri.as_deref());
        // 建议路径仅供冲突处理；排队任务的路径占用稍后由 unique_path 再次检查。
        if exists {
            for counter in 1..10_000 {
                let new_path =
                    crate::download::path::numbered_path(&download_dir, counter, is_saf)?;
                let new_exists =
                    self.environment
                        .file_exists(&new_path, is_saf, saf_folder_uri.as_deref());
                if !new_exists {
                    // 路径结果在服务层直接使用类型，避免为了内部调用序列化再反序列化。
                    return Ok(PathCheck {
                        original_path: download_dir,
                        exists,
                        suggested_path: new_path,
                        is_saf,
                        saf_folder_uri,
                    });
                }
            }
            return Err("无法生成不重复的文件名".into());
        }

        // 文件不存在时，suggested_path 返回原始路径
        Ok(PathCheck {
            original_path: download_dir.clone(),
            exists,
            suggested_path: download_dir,
            is_saf,
            saf_folder_uri,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_util::future::BoxFuture;

    use super::{TaskEnvironment, TaskService};
    use crate::adapters::local::file_deleter::LocalFileDeleter;
    use crate::download::config::DownloadConfig;
    use crate::download::context::TaskContext;
    use crate::download::engine::{DownloadEngine, DownloadTaskRunner, TaskController};
    use crate::download::ports::NoopCompletionNotifier;
    use crate::task::contract::{
        CreateTaskRequest, CreateTaskResult, DuplicateAction, QualityItem, SongInput, TaskRecord,
        TaskStatus,
    };
    use crate::task::rules::TaskRules;
    use crate::task::state::{TaskEventSink, TaskRepository, TaskState};

    struct MemoryRepository(Mutex<Vec<TaskRecord>>);

    impl TaskRepository for MemoryRepository {
        fn load(&self) -> Result<Vec<TaskRecord>, String> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn save(&self, tasks: &[TaskRecord]) -> Result<(), String> {
            *self.0.lock().unwrap() = tasks.to_vec();
            Ok(())
        }
    }

    struct QuietEvents;

    impl TaskEventSink for QuietEvents {
        fn updated(&self, _task: TaskRecord) {}
        fn removed(&self, _task_id: &str) {}
    }

    struct QuietRunner;

    impl DownloadTaskRunner for QuietRunner {
        fn run(
            &self,
            _context: TaskContext,
            _controller: TaskController,
        ) -> BoxFuture<'static, bool> {
            Box::pin(async { true })
        }

        fn report_error(&self, _task_id: &str, _message: &str) {}
    }

    struct ExistingOriginalPath {
        download_dir: String,
        file_length: Option<u64>,
    }

    impl TaskEnvironment for ExistingOriginalPath {
        fn task_rules(&self) -> TaskRules {
            TaskRules::from_settings(&serde_json::json!({ "duplicateStrategy": "ask" }))
        }

        fn download_config(&self) -> DownloadConfig {
            DownloadConfig::from_settings(&serde_json::json!({}), &self.download_dir)
        }

        fn file_exists(&self, path: &str, _is_saf: bool, _saf_folder_uri: Option<&str>) -> bool {
            // 模拟原名已存在，建议的新路径没有文件。
            path.ends_with("歌曲 - 歌手.mp3")
        }

        fn file_len(&self, _path: &str, _is_saf: bool) -> Option<u64> {
            self.file_length
        }
    }

    fn request(action: Option<DuplicateAction>) -> CreateTaskRequest {
        CreateTaskRequest {
            song: SongInput {
                platform: "qqmusic".into(),
                id: 1,
                mid: "song-mid".into(),
                title: "歌曲".into(),
                artist: "歌手".into(),
                album: String::new(),
                cover_url: String::new(),
                media_mid: String::new(),
                qualities: vec![QualityItem {
                    quality: "320kmp3".into(),
                    filename: "source.mp3".into(),
                    size: 100,
                }],
            },
            desired_quality: "320kmp3".into(),
            duplicate_action: action,
        }
    }

    #[tokio::test]
    async fn batch_reserves_paths_and_reuses_matching_songs_before_persisting() {
        let state = TaskState::load(
            Arc::new(MemoryRepository(Mutex::new(vec![]))),
            Arc::new(QuietEvents),
        )
        .unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let mut other = request(Some(DuplicateAction::Rename));
        other.song.mid = "other".into();
        let mut conflict = request(None);
        conflict.song.mid = "conflict".into();
        let results = service
            .create_download_tasks(vec![
                request(Some(DuplicateAction::Rename)),
                request(None),
                other,
                conflict,
            ])
            .await
            .unwrap();
        assert!(matches!(results[0], Ok(CreateTaskResult::Created { .. })));
        assert!(matches!(results[1], Ok(CreateTaskResult::Existing { .. })));
        assert!(matches!(results[2], Ok(CreateTaskResult::Created { .. })));
        assert!(matches!(
            results[3],
            Ok(CreateTaskResult::NeedsConfirmation { .. })
        ));
        let tasks = state.list();
        assert_eq!(tasks.len(), 2);
        assert_ne!(tasks[0].save_path, tasks[1].save_path);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_reservations_cover_case_variants_within_and_across_batches() {
        let state = TaskState::load(
            Arc::new(MemoryRepository(Mutex::new(vec![]))),
            Arc::new(QuietEvents),
        )
        .unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let input = |title: &str| {
            let mut req = request(Some(DuplicateAction::Rename));
            req.song.mid = title.into();
            req.song.title = title.into();
            req
        };
        let results = service
            .create_download_tasks(vec![input("Mix"), input("mix")])
            .await
            .unwrap();
        assert!(results
            .iter()
            .all(|r| matches!(r, Ok(CreateTaskResult::Created { .. }))));
        service.create_download_task(input("MIX")).await.unwrap();
        let rows = state.list();
        assert_eq!(rows.len(), 3);
        assert!(rows[1]
            .save_path
            .as_ref()
            .unwrap()
            .ends_with("mix - 歌手 (1).mp3"));
        assert!(rows[2]
            .save_path
            .as_ref()
            .unwrap()
            .ends_with("MIX - 歌手 (2).mp3"));
        let alias = rows[0]
            .save_path
            .as_ref()
            .unwrap()
            .to_uppercase()
            .replace('\\', "/");
        assert!(state.path_reserved(&alias));
        state.remove(&rows[0].id).unwrap();
        assert!(!state.path_reserved(&alias));
    }

    #[tokio::test]
    async fn long_name_conflicts_and_legacy_retry_share_the_bounded_path() {
        let state = TaskState::load(
            Arc::new(MemoryRepository(Mutex::new(vec![]))),
            Arc::new(QuietEvents),
        )
        .unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let mut first = request(Some(DuplicateAction::Rename));
        first.song.title = "长歌名🎵".repeat(100);
        let first_title = first.song.title.clone();
        let CreateTaskResult::Created { task: first } =
            service.create_download_task(first).await.unwrap()
        else {
            panic!()
        };
        let mut second = request(Some(DuplicateAction::Rename));
        second.song.mid = "another-recording".into();
        second.song.title = first_title.clone();
        let CreateTaskResult::Created { task: second } =
            service.create_download_task(second).await.unwrap()
        else {
            panic!()
        };
        assert_ne!(first.save_path, second.save_path);
        assert!(first.path_warning.is_some() && second.path_warning.is_some());
        for task in [&first, &second] {
            let path = std::path::Path::new(task.save_path.as_ref().unwrap());
            assert!(path.file_name().unwrap().to_str().unwrap().len() <= 255);
            assert_eq!(task.song_title, first_title);
        }
        state
            .update(&first.id, true, |task| {
                task.status = TaskStatus::Error;
                task.save_path = Some(
                    std::path::Path::new(&environment.download_dir)
                        .join(format!("{}.mp3", "旧超长路径".repeat(100)))
                        .to_string_lossy()
                        .into(),
                );
                task.path_warning = None;
            })
            .unwrap();
        assert!(service.retry_task(first.id.clone()).await.unwrap());
        let repaired = state.get(&first.id).unwrap();
        assert!(repaired.path_warning.is_some());
        assert!(
            std::path::Path::new(repaired.save_path.as_ref().unwrap())
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .len()
                <= 255
        );
    }

    #[tokio::test]
    async fn batch_controls_cover_all_pages_and_keep_manual_pauses() {
        use crate::task::contract::BatchControlRequest;
        let state = TaskState::load(
            Arc::new(MemoryRepository(Mutex::new(vec![]))),
            Arc::new(QuietEvents),
        )
        .unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        for index in 0..125 {
            let mut input = request(Some(DuplicateAction::Rename));
            input.song.mid = format!("batch-{index}");
            input.song.title = format!("song-{index}");
            service.create_download_task(input).await.unwrap();
        }
        let result = service
            .control_tasks(BatchControlRequest {
                action: "pause".into(),
                task_ids: None,
                statuses: Some(vec![TaskStatus::Waiting]),
                delete_file: false,
            })
            .await
            .unwrap();
        assert_eq!(result.succeeded, 125);
        assert_eq!(result.failed, 0);
        let paused_id = state.list()[0].id.clone();
        let repeated = service
            .control_tasks(BatchControlRequest {
                action: "pause".into(),
                task_ids: Some(vec![paused_id.clone(), paused_id, "missing".into()]),
                statuses: None,
                delete_file: false,
            })
            .await
            .unwrap();
        assert_eq!((repeated.succeeded, repeated.failed), (0, 2));
        assert!(!repeated.errors.is_empty());
        assert!(state
            .list()
            .iter()
            .all(|task| task.status == TaskStatus::Paused));
        service.control_queue("pause").await.unwrap();
        assert!(service
            .resume_task(state.list()[0].id.clone())
            .await
            .is_err());
        assert_eq!(
            service.control_queue("resume").await.unwrap().succeeded,
            0,
            "保留此前逐项暂停的决定"
        );
        let result = service
            .control_tasks(BatchControlRequest {
                action: "resume".into(),
                task_ids: None,
                statuses: Some(vec![TaskStatus::Paused]),
                delete_file: false,
            })
            .await
            .unwrap();
        assert_eq!(result.succeeded, 125);
        let result = service
            .control_tasks(BatchControlRequest {
                action: "remove".into(),
                task_ids: None,
                statuses: Some(vec![TaskStatus::Waiting]),
                delete_file: false,
            })
            .await
            .unwrap();
        assert_eq!(result.succeeded, 125);
        assert_eq!(result.failed, 0);
        assert!(state.list().is_empty());
        assert!(engine.queue.status().paused);
    }

    #[tokio::test]
    async fn retry_can_reselect_quality_and_reset_budget_without_creating_another_task() {
        let state = TaskState::load(
            Arc::new(MemoryRepository(Mutex::new(vec![]))),
            Arc::new(QuietEvents),
        )
        .unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let CreateTaskResult::Created { task } = service
            .create_download_task(request(Some(DuplicateAction::Rename)))
            .await
            .unwrap()
        else {
            panic!()
        };
        state
            .update(&task.id, true, |task| {
                task.quality = "48kaac".into();
                task.filename = "lowest.aac".into();
                task.status = TaskStatus::Error;
                task.retry_count = 9;
                task.available_qualities
                    .as_mut()
                    .unwrap()
                    .push(QualityItem {
                        quality: "flac".into(),
                        filename: "lossless.flac".into(),
                        size: 800,
                    });
            })
            .unwrap();
        assert!(service
            .retry_task_with_quality(task.id.clone(), Some("not-a-quality".into()))
            .await
            .is_err());
        assert!(service
            .retry_task_with_quality(task.id.clone(), Some("flac".into()))
            .await
            .unwrap());
        let retried = state.get(&task.id).unwrap();
        assert_eq!(retried.quality, "flac");
        assert_eq!(retried.filename, "lossless.flac");
        assert_eq!(retried.file_size, 800);
        assert_eq!(retried.retry_count, 0);
        assert_eq!(retried.downloaded, 0);
        assert!(retried.save_path.unwrap().ends_with(".flac"));
        assert_eq!(state.list().len(), 1);
    }

    #[tokio::test]
    async fn recording_identity_deduplicates_aliases_and_completed_downloads() {
        let repository = Arc::new(MemoryRepository(Mutex::new(Vec::new())));
        let state = TaskState::load(repository, Arc::new(QuietEvents)).unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let mut original = request(Some(DuplicateAction::Rename));
        original.song.media_mid = "same-recording".into();
        let CreateTaskResult::Created { task } =
            service.create_download_task(original).await.unwrap()
        else {
            panic!()
        };
        let mut alias = request(Some(DuplicateAction::Cancel));
        alias.song.mid = "another-album-mid".into();
        alias.song.media_mid = "same-recording".into();
        alias.song.title = "歌曲（专辑注释）".into();
        alias.song.album = "精选集".into();
        assert!(matches!(
            service.create_download_task(alias).await.unwrap(),
            CreateTaskResult::Existing { .. }
        ));
        state
            .update(&task.id, true, |task| {
                task.status = TaskStatus::Completed;
                task.file_path = Some(format!("{}/歌曲 - 歌手.mp3", environment.download_dir));
            })
            .unwrap();
        let mut same = request(Some(DuplicateAction::Cancel));
        same.song.title = "标题已变更".into();
        assert!(matches!(
            service.create_download_task(same).await.unwrap(),
            CreateTaskResult::Cancelled
        ));
        let mut different = request(Some(DuplicateAction::Rename));
        different.song.mid = "live-recording".into();
        different.song.media_mid = "different-media".into();
        assert!(matches!(
            service.create_download_task(different).await.unwrap(),
            CreateTaskResult::Created { .. }
        ));
        state
            .update(&task.id, true, |task| {
                task.file_path = Some("removed.mp3".into())
            })
            .unwrap();
        let mut missing = request(Some(DuplicateAction::Cancel));
        missing.song.title = "本地文件已删除".into();
        assert!(matches!(
            service.create_download_task(missing).await.unwrap(),
            CreateTaskResult::Created { .. }
        ));
    }

    #[tokio::test]
    async fn duplicate_confirmation_and_rename_stay_in_rust_service() {
        let repository = Arc::new(MemoryRepository(Mutex::new(Vec::new())));
        let state = TaskState::load(repository.clone(), Arc::new(QuietEvents)).unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);

        // ask 只返回待确认结果，不占用任务 ID 或写入任务表。
        let first = service.create_download_task(request(None)).await.unwrap();
        assert!(matches!(first, CreateTaskResult::NeedsConfirmation { .. }));
        assert!(state.list().is_empty());

        // 前端只传用户选择；实际新文件名和任务持久化都在同一服务内完成。
        let second = service
            .create_download_task(request(Some(DuplicateAction::Rename)))
            .await
            .unwrap();
        let CreateTaskResult::Created { task } = second else {
            panic!("重命名应创建任务");
        };
        assert!(task.save_path.unwrap().ends_with("歌曲 - 歌手 (1).mp3"));
        assert_eq!(repository.load().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn concurrent_creation_reuses_one_task_across_qualities_and_sources() {
        let repository = Arc::new(MemoryRepository(Mutex::new(Vec::new())));
        let state = TaskState::load(repository.clone(), Arc::new(QuietEvents)).unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            file_length: None,
        };
        let service = TaskService::new(&state, &engine, &environment);
        let results = futures_util::future::join_all((0..32).map(|i| {
            let service = &service;
            async move {
                let mut input = request(Some(DuplicateAction::Rename));
                if i % 2 == 1 {
                    input.desired_quality = "flac".into();
                }
                if i % 3 == 0 {
                    service.create_automatic_task(input, false).await.unwrap()
                } else {
                    service.create_download_task(input).await.unwrap()
                }
            }
        }))
        .await;
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, CreateTaskResult::Created { .. }))
                .count(),
            1
        );
        let id = state.list()[0].id.clone();
        for result in results {
            let (CreateTaskResult::Created { task } | CreateTaskResult::Existing { task }) = result
            else {
                panic!("应创建或复用任务")
            };
            assert_eq!(task.id, id);
        }
        assert_eq!(repository.load().unwrap().len(), 1);
        // 暂停、中断也占用 MID；历史完成任务允许明确重新下载。
        for status in [
            crate::task::contract::TaskStatus::Paused,
            crate::task::contract::TaskStatus::Interrupted,
        ] {
            state.update(&id, true, |t| t.status = status).unwrap();
            assert!(matches!(
                service
                    .create_download_task(request(Some(DuplicateAction::Rename)))
                    .await
                    .unwrap(),
                CreateTaskResult::Existing { .. }
            ));
        }
        state
            .update(&id, true, |t| {
                t.status = crate::task::contract::TaskStatus::Completed
            })
            .unwrap();
        assert!(matches!(
            service
                .create_automatic_task(request(Some(DuplicateAction::Rename)), false)
                .await
                .unwrap(),
            CreateTaskResult::Existing { .. }
        ));
        assert!(matches!(
            service
                .create_download_task(request(Some(DuplicateAction::Rename)))
                .await
                .unwrap(),
            CreateTaskResult::Created { .. }
        ));
        state
            .update(&id, true, |t| {
                t.status = crate::task::contract::TaskStatus::Error
            })
            .unwrap();
        assert!(service.retry_task(id).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_task_resumes_from_file_without_spending_retry_budget() {
        let mut record: TaskRecord = serde_json::from_value(serde_json::json!({
            "id": "interrupted-1", "platform": "qqmusic", "songId": 1, "songMid": "mid",
            "songTitle": "歌曲", "artist": "歌手", "album": "专辑",
            "filename": "song.mp3", "quality": "320kmp3", "status": "interrupted",
            "fileSize": 100, "downloaded": 0, "retryCount": 3, "addedAt": 1
        }))
        .unwrap();
        record.save_path = Some(
            std::env::temp_dir()
                .join("interrupted-1.mp3")
                .to_string_lossy()
                .into_owned(),
        );
        let repository = Arc::new(MemoryRepository(Mutex::new(vec![record])));
        let state = TaskState::load(repository.clone(), Arc::new(QuietEvents)).unwrap();
        let engine = DownloadEngine::new(
            Arc::new(QuietRunner),
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        );
        let environment = ExistingOriginalPath {
            download_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            file_length: Some(40),
        };
        let service = TaskService::new(&state, &engine, &environment);

        // 已达到普通错误的降级阈值；中断恢复仍保持原品质和计数。
        assert!(!service.retry_task("interrupted-1".into()).await.unwrap());
        service.resume_task("interrupted-1".into()).await.unwrap();
        let resumed = state.get("interrupted-1").unwrap();
        assert_eq!(resumed.status, crate::task::contract::TaskStatus::Waiting);
        assert_eq!(resumed.retry_count, 3);
        assert_eq!(resumed.quality, "320kmp3");
        assert_eq!(resumed.downloaded, 40);
    }
}
