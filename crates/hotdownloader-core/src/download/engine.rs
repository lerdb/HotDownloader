use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use log;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use futures_util::FutureExt;

use super::context::TaskContext;
use super::ports::{CompletionNotifier, FileDeleter};

/// 引擎中没有对应任务上下文时的错误码。
/// Rust 重试命令据此从持久化任务记录重建下载器上下文。
pub const ERR_TASK_CONTEXT_MISSING: &str = "TASK_CONTEXT_MISSING";

/// 新任务和暂停后恢复的 worker 共享同一并发上限。
struct DownloadSlots {
    active: AtomicU32,
    limit: AtomicU32,
    available: Notify,
    scheduler: Arc<Notify>,
}

impl DownloadSlots {
    fn try_acquire(&self) -> bool {
        let mut active = self.active.load(Ordering::SeqCst);
        while active < self.limit.load(Ordering::SeqCst) {
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(current) => active = current,
            }
        }
        false
    }

    fn wake(&self) {
        self.available.notify_waiters();
        self.scheduler.notify_one();
    }
}

/// 仅正在执行的 worker 持有，暂停和退出（含 panic）都只归还一次。
pub(crate) struct ActiveDownloadGuard {
    slots: Arc<DownloadSlots>,
    held: AtomicBool,
}

impl ActiveDownloadGuard {
    fn release(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            self.slots.active.fetch_sub(1, Ordering::SeqCst);
            self.slots.wake();
        }
    }
}

impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// 从 panic 载荷中提取可读信息，用于上报给前端。
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知 panic".to_string()
    }
}

/// 单个下载任务的执行端口。调度器不关心链接、凭据及文件写入所用的运行时。
/// Tauri 适配器组装端口后调用共享核心的 download_task；独立服务可提供另一套端口。
pub trait DownloadTaskRunner: Send + Sync {
    fn run(&self, context: TaskContext, controller: TaskController) -> BoxFuture<'static, bool>;
    fn report_error(&self, task_id: &str, message: &str);
}

#[derive(Clone)]
pub struct TaskController {
    pub cancel_token: CancellationToken,
    pub pause_flag: Arc<AtomicBool>,
    pub resume_notify: Arc<Notify>,
    pub pause_notify: Arc<Notify>,
    pub(crate) slot: Option<Arc<ActiveDownloadGuard>>,
    /// 取消时是否需要删除文件
    pub delete_file_on_cancel: Arc<AtomicBool>,
    /// 下载线程确定的最终文件路径（供外部删除使用）
    pub final_path: Arc<Mutex<Option<String>>>,
    /// 下载线程保存的歌词与封面文件路径（供外部删除使用）
    pub sidecar_final_paths: Arc<Mutex<Vec<String>>>,
    /// 任务是否已由调度器启动
    pub started: Arc<AtomicBool>,
    /// 任务完成或退出的通知（用于 remove 等待）
    pub done: Arc<Notify>,
}

impl TaskController {
    pub async fn paused(&self) {
        while !self.pause_flag.load(Ordering::SeqCst) {
            self.pause_notify.notified().await;
        }
    }

    /// 先释放并发名额；恢复时与新任务竞争名额，等待期间仍响应取消和再次暂停。
    pub async fn wait_for_resume_or_cancel(&self) -> bool {
        if let Some(slot) = &self.slot {
            slot.release();
        }
        loop {
            if self.cancel_token.is_cancelled() {
                return true;
            }
            if self.pause_flag.load(Ordering::SeqCst) {
                tokio::select! {
                    _ = self.cancel_token.cancelled() => return true,
                    _ = self.resume_notify.notified() => continue,
                }
            }
            let Some(slot) = &self.slot else { return false };
            let available = slot.slots.available.notified();
            if slot.slots.try_acquire() {
                slot.held.store(true, Ordering::SeqCst);
                return false;
            }
            tokio::select! {
                _ = self.cancel_token.cancelled() => return true,
                _ = self.pause_notify.notified() => {},
                _ = available => {},
            }
        }
    }
}

#[derive(Clone)]
pub struct DownloadEngine {
    pub queue: Arc<super::queue::QueueControl>,
    runner: Arc<dyn DownloadTaskRunner>,
    file_deleter: Arc<dyn FileDeleter>,
    notifier: Arc<dyn CompletionNotifier>,
    ready_tasks: Arc<Mutex<VecDeque<TaskContext>>>,
    active_controllers: Arc<Mutex<HashMap<String, TaskController>>>,
    slots: Arc<DownloadSlots>,
    scheduler_notify: Arc<Notify>,
    task_contexts: Arc<Mutex<HashMap<String, TaskContext>>>,
    /// 存储任务最终文件路径（普通路径或 SAF URI），用于删除文件
    final_paths: Arc<Mutex<HashMap<String, String>>>,
    /// 存储任务对应的歌词与封面文件路径/URI，用于删除时一并清理
    sidecar_paths: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// 保护任务启动与移除的互斥锁，避免竞态
    start_lock: Arc<Mutex<()>>,
}

impl DownloadEngine {
    /// 记录最终路径。已完成任务的控制器可能已释放，删除文件仍需此路径。
    pub async fn remember_final_path(&self, task_id: &str, path: &str) {
        self.final_paths
            .lock()
            .await
            .insert(task_id.to_string(), path.to_string());
    }

    /// 品质降级后清除旧文件和附属文件路径，避免沿用上一次尝试的目标。
    pub async fn forget_final_path(&self, task_id: &str) {
        self.final_paths.lock().await.remove(task_id);
        self.sidecar_paths.lock().await.remove(task_id);
    }

    /// 等待上一轮 worker 完全退出，再以相同任务 ID 开始重试。
    pub async fn wait_for_task_exit(&self, task_id: &str) {
        let controller = self.active_controllers.lock().await.get(task_id).cloned();
        if let Some(controller) = controller {
            if controller.started.load(Ordering::SeqCst) {
                controller.done.notified().await;
            }
        }
    }

    pub fn new(
        runner: Arc<dyn DownloadTaskRunner>,
        file_deleter: Arc<dyn FileDeleter>,
        notifier: Arc<dyn CompletionNotifier>,
    ) -> Self {
        let scheduler_notify = Arc::new(Notify::new());
        DownloadEngine {
            queue: Arc::new(super::queue::QueueControl::default()),
            runner,
            file_deleter,
            notifier,
            ready_tasks: Arc::new(Mutex::new(VecDeque::new())),
            active_controllers: Arc::new(Mutex::new(HashMap::new())),
            slots: Arc::new(DownloadSlots {
                active: AtomicU32::new(0),
                limit: AtomicU32::new(3),
                available: Notify::new(),
                scheduler: scheduler_notify.clone(),
            }),
            scheduler_notify,
            task_contexts: Arc::new(Mutex::new(HashMap::new())),
            final_paths: Arc::new(Mutex::new(HashMap::new())),
            sidecar_paths: Arc::new(Mutex::new(HashMap::new())),
            start_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_queue_control(mut self, queue: Arc<super::queue::QueueControl>) -> Self {
        self.queue = queue;
        self
    }

    /// 注册已组装的任务上下文，并继承重试时可能保存的最终路径。
    pub async fn add_task(&self, ctx: TaskContext) {
        let task_id = ctx.task_id.clone();
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            pause_notify: Arc::new(Notify::new()),
            slot: None,
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: ctx.final_path.clone(),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(false)),
            done: Arc::new(Notify::new()),
        };

        // 继承可能已有的最终路径（例如任务重试后路径不变）
        if let Some(p) = self.final_paths.lock().await.get(&task_id).cloned() {
            *ctx.final_path.lock().await = Some(p);
        }

        self.task_contexts
            .lock()
            .await
            .insert(task_id.clone(), ctx.clone());
        self.active_controllers
            .lock()
            .await
            .insert(task_id, controller);
        let mut ready = self.ready_tasks.lock().await;
        ready.retain(|queued| queued.task_id != ctx.task_id);
        ready.push_back(ctx);
        drop(ready);
        self.scheduler_notify.notify_one();
    }

    /// 异步更新任务 URL 并移入就绪队列（重试时调用）。
    ///
    /// 若引擎中不存在该任务的上下文（典型场景：应用重启后从磁盘恢复的任务，
    /// 引擎是全新的、没有任何上下文），返回 [`ERR_TASK_CONTEXT_MISSING`] 而不是
    /// 静默返回 —— 否则 Rust 命令会以为入队成功，任务将永远停留在“等待中”。
    /// 调用方收到该错误后可以用任务记录重新注册任务。
    pub async fn enqueue_task(&self, task_id: &str, offset: u64) -> Result<(), String> {
        // 获取任务上下文（克隆后修改）
        let mut ctx = match self.task_contexts.lock().await.get(task_id).cloned() {
            Some(c) => c,
            None => {
                log::warn!("任务 {} 不存在于引擎上下文中，无法入队", task_id);
                return Err(ERR_TASK_CONTEXT_MISSING.to_string());
            }
        };
        ctx.downloaded_offset = offset;
        ctx.url.clear(); // 强制在下载线程中重新获取链接

        // 如果任务之前已经结束，控制器可能已被移除；
        // 为了能让调度器再次启动该任务，需要重新创建一个控制器。
        // 保留与上下文共享的 final_path，确保后续删除文件能找到路径。
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            pause_notify: Arc::new(Notify::new()),
            slot: None,
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: ctx.final_path.clone(), // 共享同一个 final_path
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(false)),
            done: Arc::new(Notify::new()),
        };

        // 保留已有的 final_paths 条目（如果存在）
        if let Some(p) = self.final_paths.lock().await.get(task_id).cloned() {
            *controller.final_path.lock().await = Some(p);
        }

        // 重新插入控制器（覆盖可能存在的旧控制器）
        self.active_controllers
            .lock()
            .await
            .insert(task_id.to_string(), controller);
        // 更新上下文（保存偏移量等修改）
        self.task_contexts
            .lock()
            .await
            .insert(task_id.to_string(), ctx.clone());
        // 放入就绪队列
        self.ready_tasks.lock().await.push_back(ctx);
        self.scheduler_notify.notify_one();
        Ok(())
    }

    /// 异步暂停任务
    pub async fn pause(&self, task_id: &str) {
        if let Some(ctrl) = self.active_controllers.lock().await.get(task_id) {
            ctrl.pause_flag.store(true, Ordering::SeqCst);
            ctrl.pause_notify.notify_one();
        }
    }

    /// 异步恢复任务
    pub async fn resume(&self, task_id: &str) -> Option<bool> {
        if let Some(ctrl) = self.active_controllers.lock().await.get(task_id) {
            ctrl.pause_flag.store(false, Ordering::SeqCst);
            ctrl.resume_notify.notify_one();
            self.scheduler_notify.notify_one();
            return Some(ctrl.started.load(Ordering::SeqCst));
        }
        None
    }

    /// 只移动仍在就绪队列里的任务，选中组和其余任务各自保持原队列顺序。
    pub async fn prioritize(&self, ids: &std::collections::HashSet<&str>) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let _guard = self.start_lock.lock().await;
        let mut ready = self.ready_tasks.lock().await;
        let (mut first, mut rest): (VecDeque<_>, VecDeque<_>) = ready
            .drain(..)
            .partition(|ctx| ids.contains(ctx.task_id.as_str()));
        let moved = first.len();
        first.append(&mut rest);
        *ready = first;
        if moved > 0 {
            self.scheduler_notify.notify_one();
        }
        moved
    }

    /// 设置并发数（同步，无需 Tokio 上下文）
    pub fn set_concurrency(&self, max: u32) {
        self.slots.limit.store(max, Ordering::SeqCst);
        self.slots.wake();
    }

    /// 调度循环（在后台 Tokio 任务中运行）
    pub async fn run_scheduler(&self) {
        loop {
            // 启动尽可能多的就绪任务
            let count = self.ready_tasks.lock().await.len();
            for _ in 0..count {
                // 出队与优先调度共用启动锁，不能将暂时取出的旧队首插回优先任务之前。
                let start = self.start_lock.lock().await;
                if self.queue.status().paused
                    || self.slots.active.load(Ordering::SeqCst)
                        >= self.slots.limit.load(Ordering::SeqCst)
                {
                    break;
                }
                let Some(ctx) = self.ready_tasks.lock().await.pop_front() else {
                    break;
                };

                let mut stale_task_id: Option<String> = None;
                let ctrl = {
                    // 获取控制器（克隆，不持有 active_controllers 锁过久）
                    let ctrl_opt = {
                        let controllers = self.active_controllers.lock().await;
                        controllers.get(&ctx.task_id).cloned()
                    };

                    match ctrl_opt {
                        Some(ctrl) => {
                            if ctrl.cancel_token.is_cancelled() {
                                // 任务已被取消，通知 done 并返回 None
                                ctrl.done.notify_one();
                                None
                            } else if ctrl.started.load(Ordering::SeqCst) {
                                // 该任务已经在下载中，说明就绪队列里存在重复条目，
                                // 直接忽略，避免同一任务被并发下载两次（会互相覆盖文件）
                                log::warn!("任务 {} 已在运行，忽略重复的就绪条目", ctx.task_id);
                                None
                            } else if ctrl.pause_flag.load(Ordering::SeqCst) {
                                // 释放启动锁前放回暂停项，避免移除后又留下失效条目。
                                self.ready_tasks.lock().await.push_back(ctx);
                                continue;
                            } else {
                                // 恢复中的 worker 也会争用名额，必须原子预留。
                                if !self.slots.try_acquire() {
                                    self.ready_tasks.lock().await.push_front(ctx);
                                    break;
                                }
                                ctrl.started.store(true, Ordering::SeqCst);
                                Some(ctrl)
                            }
                        }
                        None => {
                            // 没有控制器，无法启动。记录下来并通知前端，
                            // 否则任务会永远停留在“等待中”且没有任何提示。
                            stale_task_id = Some(ctx.task_id.clone());
                            None
                        }
                    }
                };
                drop(start);

                if let Some(stale_id) = stale_task_id {
                    log::warn!("任务 {} 缺少控制器，已通知前端标记失败", stale_id);
                    self.runner
                        .report_error(&stale_id, "任务已失效，请重新添加或重试");
                    continue;
                }

                if let Some(ctrl) = ctrl {
                    let slot = Arc::new(ActiveDownloadGuard {
                        slots: self.slots.clone(),
                        held: AtomicBool::new(true),
                    });
                    let runner = self.runner.clone();
                    let task_id = ctx.task_id.clone();
                    let engine = self.clone();
                    let mut ctrl_clone = ctrl.clone();
                    ctrl_clone.slot = Some(slot);

                    let notify_song_title = ctx.song_info.title.clone();
                    let notify_artist = ctx.song_info.artist.clone();
                    let notifier = self.notifier.clone();

                    tokio::spawn(async move {
                        // 捕获 download_task 内部的 panic（例如第三方库按字节切分多字节字符串），
                        // 把 panic 转成任务级错误，避免整个应用被 panic = "abort" 直接终止，
                        // 也避免任务永远停在“处理中”。
                        let panic_task_id = task_id.clone();
                        let completed_ok =
                            match std::panic::AssertUnwindSafe(runner.run(ctx, ctrl_clone.clone()))
                                .catch_unwind()
                                .await
                            {
                                Ok(ok) => ok,
                                Err(payload) => {
                                    let msg = panic_payload_message(payload.as_ref());
                                    log::error!("任务 {} 执行中发生 panic: {}", panic_task_id, msg);
                                    runner.report_error(
                                        &panic_task_id,
                                        &format!("任务内部错误: {}", msg),
                                    );
                                    false
                                }
                            };

                        // 提取最终路径并存入 final_paths（在通知 done 之前）
                        let final_path = ctrl_clone.final_path.lock().await.clone();
                        if let Some(p) = final_path {
                            engine.final_paths.lock().await.insert(task_id.clone(), p);
                        }
                        // 保存本次下载生成的歌词与封面文件路径。
                        let paths = ctrl_clone.sidecar_final_paths.lock().await.clone();
                        if !paths.is_empty() {
                            engine
                                .sidecar_paths
                                .lock()
                                .await
                                .insert(task_id.clone(), paths);
                        }

                        // 下载结束（完成/错误），仅移除控制器，保留任务上下文供删除文件使用
                        engine.active_controllers.lock().await.remove(&task_id);
                        // 控制器移除后再通知等待方，避免快速重试覆盖新控制器。
                        ctrl_clone.done.notify_one();

                        if completed_ok {
                            // 平台适配器决定是否发送系统通知，核心调度器不读取 Tauri 设置。
                            notifier.completed(&notify_song_title, &notify_artist);

                            // 任务成功完成后自动清理 task_contexts，减少内存占用
                            engine.task_contexts.lock().await.remove(&task_id);
                        }
                    });
                }
                // 如果 ctrl 不存在，跳过该任务（可能已被取消）
            }

            tokio::select! {
                _ = self.scheduler_notify.notified() => {},
                _ = self.queue.changed.notified() => {},
            }
        }
    }

    /// 移除任务记录，并可选删除文件。返回 Result 以便删除失败时通知用户。
    pub async fn remove(&self, task_id: &str, delete_file: bool) -> Result<(), String> {
        let (controller, should_wait) = {
            // 与调度器的出队、暂停回队共用启动锁，原子移除排队项和控制器。
            let _guard = self.start_lock.lock().await;
            self.ready_tasks
                .lock()
                .await
                .retain(|t| t.task_id != task_id);

            // 移除控制器（所有权转移）
            let controller = self.active_controllers.lock().await.remove(task_id);

            let should_wait = if let Some(ctrl) = &controller {
                ctrl.started.load(Ordering::SeqCst)
            } else {
                false
            };

            (controller, should_wait)
        }; // 锁在此处释放

        // 发送取消信号并唤醒正在等待恢复的 worker。
        if let Some(ctrl) = &controller {
            ctrl.cancel_token.cancel();
            ctrl.resume_notify.notify_one();
            ctrl.pause_notify.notify_one();
        }

        // 如果任务已启动，等待其退出
        if should_wait {
            if let Some(ctrl) = &controller {
                ctrl.done.notified().await;
            }
        }

        // 获取最终文件路径：优先 final_paths，回退到任务上下文（避免嵌套锁）
        let final_path = {
            let paths = self.final_paths.lock().await;
            paths.get(task_id).cloned()
        };
        let final_path = if final_path.is_some() {
            final_path
        } else {
            // 先克隆 Arc，再释放 task_contexts 锁
            let final_path_arc = {
                let ctx_map = self.task_contexts.lock().await;
                ctx_map.get(task_id).map(|ctx| ctx.final_path.clone())
            };
            if let Some(fp) = final_path_arc {
                let guard = fp.lock().await;
                guard.clone()
            } else {
                None
            }
        };

        // 主文件删除失败时仍清理附属文件及路径映射，最后统一返回错误。
        let mut delete_error: Option<String> = None;

        // 删除文件（如果要求）
        if delete_file {
            if let Some(path) = &final_path {
                if let Err(e) = self.file_deleter.remove(path).await {
                    log::error!("删除文件失败 {}: {}", path, e);
                    // 保证附属文件删除与路径映射清理仍会执行。
                    delete_error = Some(e);
                } else {
                    log::info!("已删除文件: {}", path);
                }
            }
        }

        // 无论是否删除文件都清理路径映射；附属文件删除失败只记录日志。
        let sidecar_paths = self
            .sidecar_paths
            .lock()
            .await
            .remove(task_id)
            .unwrap_or_default();
        if delete_file {
            for path in sidecar_paths {
                if let Err(e) = self.file_deleter.remove(&path).await {
                    log::warn!("删除附属文件失败 {path}: {e}");
                } else {
                    log::info!("已删除附属文件: {path}");
                }
            }
        }

        // 清除 final_paths 和 task_contexts
        self.final_paths.lock().await.remove(task_id);
        self.task_contexts.lock().await.remove(task_id);

        if let Some(e) = delete_error {
            Err(e)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::adapters::local::file_deleter::LocalFileDeleter;
    use crate::download::context::SongInfo;
    use crate::platforms::Platform;

    struct StubRunner(Arc<AtomicUsize>);

    impl DownloadTaskRunner for StubRunner {
        fn run(
            &self,
            _context: TaskContext,
            _controller: TaskController,
        ) -> BoxFuture<'static, bool> {
            let runs = self.0.clone();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                true
            })
        }

        fn report_error(&self, _task_id: &str, message: &str) {
            panic!("意外的调度错误: {message}");
        }
    }

    struct StubNotifier {
        hits: Arc<AtomicUsize>,
        done: Arc<Notify>,
    }

    impl CompletionNotifier for StubNotifier {
        fn completed(&self, _song_title: &str, _artist: &str) {
            self.hits.fetch_add(1, Ordering::SeqCst);
            self.done.notify_one();
        }
    }

    #[tokio::test]
    async fn remove_tracks_both_lyrics_and_cover_and_respects_keep_files() {
        for delete_file in [false, true] {
            let engine = DownloadEngine::new(
                Arc::new(StubRunner(Arc::new(AtomicUsize::new(0)))),
                Arc::new(LocalFileDeleter),
                Arc::new(crate::download::ports::NoopCompletionNotifier),
            );
            let directory = std::env::temp_dir().join(format!(
                "hotdownloader-sidecars-{:x}",
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let paths = ["song.flac", "song.lrc", "song.png"].map(|name| directory.join(name));
            for path in &paths {
                std::fs::write(path, b"sentinel").unwrap();
            }
            engine
                .final_paths
                .lock()
                .await
                .insert("task".into(), paths[0].to_string_lossy().into());
            engine.sidecar_paths.lock().await.insert(
                "task".into(),
                paths[1..]
                    .iter()
                    .map(|path| path.to_string_lossy().into())
                    .collect(),
            );
            engine.remove("task", delete_file).await.unwrap();
            assert!(engine.final_paths.lock().await.is_empty());
            assert!(engine.sidecar_paths.lock().await.is_empty());
            for path in paths {
                assert_eq!(path.exists(), !delete_file);
                if !delete_file {
                    assert_eq!(std::fs::read(&path).unwrap(), b"sentinel");
                    std::fs::remove_file(path).unwrap();
                }
            }
            std::fs::remove_dir(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn paused_controller_exits_when_canceled() {
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(true)),
            resume_notify: Arc::new(Notify::new()),
            pause_notify: Arc::new(Notify::new()),
            slot: None,
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: Arc::new(Mutex::new(None)),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(true)),
            done: Arc::new(Notify::new()),
        };

        controller.cancel_token.cancel();
        assert!(controller.wait_for_resume_or_cancel().await);
    }

    fn test_context(id: &str) -> TaskContext {
        TaskContext {
            task_id: id.into(),
            platform: Platform::QqMusic,
            song_id: 1,
            song_mid: "mid".into(),
            url: String::new(),
            save_path: "/tmp/song.mp3".into(),
            quality: "320kmp3".into(),
            audio_checkpoint: None,
            quality_filename: "song.mp3".into(),
            key: String::new(),
            file_size: 100,
            downloaded_offset: 0,
            song_info: SongInfo {
                title: "歌曲".into(),
                artist: "歌手".into(),
                album: "专辑".into(),
                quality: "320kmp3".into(),
                cover_url: String::new(),
            },
            final_path: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn prioritizing_is_stable_and_does_not_unpause_or_duplicate_tasks() {
        let engine = DownloadEngine::new(
            Arc::new(StubRunner(Arc::new(AtomicUsize::new(0)))),
            Arc::new(LocalFileDeleter),
            Arc::new(crate::download::ports::NoopCompletionNotifier),
        );
        engine.queue.pause("test".into());
        for id in ["a", "b", "c", "d"] {
            engine.add_task(test_context(id)).await;
        }
        let selected = ["d", "b", "missing"].into_iter().collect();
        for _ in 0..2 {
            assert_eq!(engine.prioritize(&selected).await, 2);
            let ready = engine.ready_tasks.lock().await;
            assert_eq!(
                ready
                    .iter()
                    .map(|ctx| ctx.task_id.as_str())
                    .collect::<Vec<_>>(),
                ["b", "d", "a", "c"]
            );
        }
        assert!(engine.queue.status().paused);
        assert_eq!(engine.slots.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn removal_waits_for_a_paused_task_to_return_to_the_ready_queue() {
        let engine = DownloadEngine::new(
            Arc::new(StubRunner(Arc::new(AtomicUsize::new(0)))),
            Arc::new(LocalFileDeleter),
            Arc::new(crate::download::ports::NoopCompletionNotifier),
        );
        engine.add_task(test_context("paused")).await;
        engine.pause("paused").await;

        // 固定调度器已出队、尚未将暂停项放回的时间窗口，不依赖 sleep 猜测调度顺序。
        let start = engine.start_lock.lock().await;
        let ctx = engine.ready_tasks.lock().await.pop_front().unwrap();
        let mut removing = Box::pin(engine.remove("paused", false));
        assert!(futures_util::poll!(&mut removing).is_pending());
        engine.ready_tasks.lock().await.push_back(ctx);
        drop(start);
        removing.await.unwrap();
        assert!(engine.ready_tasks.lock().await.is_empty());
        assert!(!engine
            .active_controllers
            .lock()
            .await
            .contains_key("paused"));
    }

    #[tokio::test]
    async fn paused_worker_yields_slot_and_resume_waits_for_capacity() {
        struct PausingRunner(tokio::sync::mpsc::UnboundedSender<String>, Arc<Notify>);
        impl DownloadTaskRunner for PausingRunner {
            fn run(&self, ctx: TaskContext, ctrl: TaskController) -> BoxFuture<'static, bool> {
                let events = self.0.clone();
                let finish = self.1.clone();
                Box::pin(async move {
                    events.send(ctx.task_id.clone()).unwrap();
                    if ctx.task_id == "a" {
                        ctrl.paused().await;
                        if ctrl.wait_for_resume_or_cancel().await {
                            return false;
                        }
                        events.send("resumed".into()).unwrap();
                    } else {
                        finish.notified().await;
                    }
                    true
                })
            }
            fn report_error(&self, _: &str, msg: &str) {
                panic!("{msg}")
            }
        }
        let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
        let finish = Arc::new(Notify::new());
        let engine = DownloadEngine::new(
            Arc::new(PausingRunner(send, finish.clone())),
            Arc::new(LocalFileDeleter),
            Arc::new(crate::download::ports::NoopCompletionNotifier),
        );
        engine.set_concurrency(1);
        engine.add_task(test_context("a")).await;
        engine.add_task(test_context("b")).await;
        let scheduler = tokio::spawn({
            let engine = engine.clone();
            async move { engine.run_scheduler().await }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!(events.recv().await.unwrap(), "a");
            engine.pause("a").await;
            assert_eq!(events.recv().await.unwrap(), "b");
            engine.resume("a").await;
            tokio::task::yield_now().await;
            assert!(events.try_recv().is_err());
            finish.notify_one();
            assert_eq!(events.recv().await.unwrap(), "resumed");
            engine.wait_for_task_exit("a").await;
            assert_eq!(engine.slots.active.load(Ordering::SeqCst), 0);
        })
        .await
        .unwrap();
        scheduler.abort();
    }

    #[tokio::test]
    async fn queue_pause_and_individual_pause_do_not_consume_waiting_slots() {
        let runs = Arc::new(AtomicUsize::new(0));
        let hits = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Notify::new());
        let engine = DownloadEngine::new(
            Arc::new(StubRunner(runs.clone())),
            Arc::new(LocalFileDeleter),
            Arc::new(StubNotifier {
                hits: hits.clone(),
                done: done.clone(),
            }),
        );
        engine.set_concurrency(1);
        engine.queue.pause("test pause".into());
        let scheduler = tokio::spawn({
            let engine = engine.clone();
            async move { engine.run_scheduler().await }
        });
        engine.add_task(test_context("task-1")).await;
        engine.pause("task-1").await;
        let mut second = engine
            .task_contexts
            .lock()
            .await
            .get("task-1")
            .unwrap()
            .clone();
        second.task_id = "task-2".into();
        engine.add_task(second).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "全局暂停期间新增任务也不能启动"
        );
        engine.queue.resume();
        tokio::time::timeout(Duration::from_secs(2), done.notified())
            .await
            .expect("调度器未完成任务");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(!engine
            .active_controllers
            .lock()
            .await
            .get("task-1")
            .unwrap()
            .started
            .load(Ordering::SeqCst));
        engine.resume("task-1").await;
        tokio::time::timeout(Duration::from_secs(2), done.notified())
            .await
            .expect("恢复等待任务后应唤醒调度器");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        scheduler.abort();
    }
}
