use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::Ordering;

use super::decryption;
use super::fallback::{FallbackOutcome, QUALITY_EXHAUSTED};
use crate::download::config::DownloadConfig;
use crate::download::context::TaskContext;
use crate::download::engine::TaskController;
use crate::download::link::fetch_download_link_with_retry;
use crate::download::path::resolve_task_path;
use crate::download::ports::{DownloadWorkerPorts, FileOpenRequest, PostprocessRequest};
use crate::download::transfer::{
    classify_http_response, request_download_response, write_response_stream, ResponseAction,
    StreamOutcome, StreamWriteContext,
};

/// 仅重试任务记录写入，避免再次下载或重复执行标签处理。
async fn save_transition(mut save: impl FnMut() -> Result<(), String>) -> Result<(), String> {
    if save().is_err() {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        save()?;
    }
    Ok(())
}

/// 与 Tauri 无关的完整下载任务循环。运行时提供设置、链接、文件、状态和收尾端口。
/// 返回任务是否成功完成，供调度器决定是否清理任务上下文。
pub async fn download_task(
    mut ctx: TaskContext,
    controller: TaskController,
    config: DownloadConfig,
    ports: DownloadWorkerPorts<'_>,
) -> bool {
    let DownloadWorkerPorts {
        quality_fallback,
        link_provider,
        progress_sink,
        file_opener,
        file_deleter,
        postprocessor,
    } = ports;
    // 1. 构建初始保存路径；降级后使用新品质已持久化的路径。
    // 创建任务时已经确定目标路径；Android SAF 任务需保留 URI 上下文，
    // 否则重试时会把相对文件名当成本地文件系统路径。
    let (is_saf, mut download_dir, saf_folder_uri) = if !ctx.save_path.is_empty() {
        if config.download_dir == "saf://"
            && cfg!(target_os = "android")
            && config.saf_folder_uri.is_some()
        {
            (true, ctx.save_path.clone(), config.saf_folder_uri.clone())
        } else {
            (false, ctx.save_path.clone(), None)
        }
    } else {
        match resolve_task_path(&config, &ctx.song_info, &ctx.quality_filename) {
            Ok(path) => path,
            Err(error) => {
                progress_sink.error(&ctx.task_id, &error);
                return false;
            }
        }
    };

    log::info!("任务 {} 开始下载，文件路径: {}", ctx.task_id, download_dir);

    if !is_saf {
        if let Some(parent) = std::path::Path::new(&download_dir).parent() {
            if let Err(error) = super::path::check_subdirectories(
                std::path::Path::new(&config.download_dir),
                parent,
            ) {
                progress_sink.error(&ctx.task_id, &error);
                return false;
            }
        }
    }

    // 2. 创建目录并验证（仅普通模式需要）
    if ctx.audio_checkpoint.is_none() && !is_saf {
        if let Err(error) = file_opener.prepare_parent(&download_dir) {
            log::error!("创建下载目录失败: {}", error);
            progress_sink.error(
                &ctx.task_id,
                &crate::adapters::local::download_file::describe_io_error(
                    &error,
                    "下载目录无法访问",
                ),
            );
            return false;
        }
    }

    // 3. 初始化已下载偏移量
    let mut downloaded = ctx.downloaded_offset;

    // 4. 链接与解密密钥（每次循环可能重新获取）
    let mut url = String::new();
    let mut key = String::new();

    // 5. 文件句柄（使用 BufWriter 提升写入性能）
    let mut file: Option<BufWriter<File>> = None;

    let mut saf_file_uri: Option<String> = None;

    // 流错误重试计数跨重新获取链接保留，防止持续断流造成无限重试。
    let mut stream_retries: u32 = 0;

    let mut completed_ok = false; // 标记下载是否真正完成
    let mut attempted = std::collections::HashSet::from([ctx.quality.clone()]);

    // 有完整音频的重试直接进入收尾，不取链、不打开写入器，也不发 Range 请求。
    if let Some(expected) = &ctx.audio_checkpoint {
        let inspected = postprocessor.inspect_audio(&download_dir, saf_folder_uri.as_deref());
        if inspected.as_ref().ok() != Some(expected) {
            let reason = inspected
                .err()
                .unwrap_or_else(|| "文件大小、修改时间或位置已变化".into());
            progress_sink.error(
                &ctx.task_id,
                &format!("无法复用音频：{reason}。请恢复原文件或重新添加任务"),
            );
            return false;
        }
        saf_file_uri = expected.saf_uri.clone();
        *controller.final_path.lock().await =
            Some(saf_file_uri.clone().unwrap_or_else(|| download_dir.clone()));
        completed_ok = true;
    }

    'download: while !completed_ok {
        // 检查取消
        if controller.cancel_token.is_cancelled() {
            break 'download;
        }

        // 初始暂停等待（使用统一的辅助函数）
        while controller.pause_flag.load(Ordering::SeqCst) {
            if controller.wait_for_resume_or_cancel().await {
                break 'download; // 任务被取消
            }
        }

        // 如果没有有效链接，实时获取（首次进入或暂停恢复后）
        if url.is_empty() {
            let link_result = tokio::select! {
                biased;
                _ = controller.cancel_token.cancelled() => break 'download,
                _ = controller.paused() => continue 'download,
                result = fetch_download_link_with_retry(
                    link_provider,
                    &ctx.song_mid,
                    &ctx.quality_filename,
                    &ctx.task_id,
                    ctx.platform,
                ) => result,
            };
            match link_result {
                Ok((new_url, new_key)) => {
                    url = new_url;
                    key = new_key;
                    log::info!("任务 {} 获取到新下载链接", ctx.task_id);
                }
                Err(e) => {
                    if e.starts_with(super::queue::QUEUE_PAUSED) {
                        if let Some(queue) = link_provider.queue_control() {
                            queue.remember_paused(&ctx.task_id);
                        }
                        progress_sink.paused(&ctx.task_id, &e);
                        break 'download;
                    }
                    if controller.pause_flag.load(Ordering::SeqCst)
                        && controller.wait_for_resume_or_cancel().await
                    {
                        break 'download;
                    }
                    if let Some(fallback) = quality_fallback.filter(|_| {
                        !e.contains("凭据")
                            && !e.contains("凭证")
                            && !e.contains("登录")
                            && !crate::download::link::is_retryable_link_error(&e)
                            && !e.starts_with("取链接口 HTTP 错误")
                    }) {
                        // 关闭旧文件后才能切换品质；旧片段保留，下一品质从零另存。
                        drop(file.take());
                        let result = tokio::select! {
                            biased;
                            _ = controller.cancel_token.cancelled() => break 'download,
                            result = fallback.next(&ctx, &config) => result,
                        };
                        match result {
                            Ok(FallbackOutcome::Next(next)) => {
                                if !attempted.insert(next.quality.clone()) {
                                    progress_sink
                                        .error(&ctx.task_id, "音质降级出现重复候选，已停止");
                                    break 'download;
                                }
                                log::info!(
                                    "任务 {} 获取 {} 链接失败，降级至 {}",
                                    ctx.task_id,
                                    ctx.quality,
                                    next.quality
                                );
                                ctx = *next;
                                download_dir = ctx.save_path.clone();
                                downloaded = 0;
                                stream_retries = 0;
                                saf_file_uri = None;
                                *controller.final_path.lock().await = None;
                                if !is_saf && file_opener.prepare_parent(&download_dir).is_err() {
                                    progress_sink.error(&ctx.task_id, "下载目录无法访问");
                                    break 'download;
                                }
                                continue 'download;
                            }
                            Ok(FallbackOutcome::Exhausted) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!(
                                        "{QUALITY_EXHAUSTED}，最后音质 {} 获取链接失败: {e}",
                                        ctx.quality
                                    ),
                                );
                                break 'download;
                            }
                            Err(error) => {
                                progress_sink.error(
                                    &ctx.task_id,
                                    &format!("切换音质失败: {error}；原错误: {e}"),
                                );
                                break 'download;
                            }
                            Ok(FallbackOutcome::Disabled) => {}
                        }
                    }
                    // 将具体错误信息发送到前端，便于用户了解失败原因
                    log::error!("任务 {} 最终获取下载链接失败: {}", ctx.task_id, e);
                    progress_sink.error(&ctx.task_id, &format!("获取下载链接失败: {}", e));
                    break 'download;
                }
            }
        }

        // 文件名和 ekey 一并交给核心，续传时解密器仍按绝对字节偏移工作。
        let decrypt_ctx = decryption::init_for_filename(&ctx.quality_filename, &key);

        // 打开/续传文件
        if file.is_none() {
            let request = FileOpenRequest {
                task_id: &ctx.task_id,
                file_path: &download_dir,
                is_saf,
                saf_folder_uri: saf_folder_uri.as_deref(),
                downloaded,
            };
            match file_opener.open(request, progress_sink).await {
                Some(opened) => {
                    // 文件可能比持久化偏移短，适配器会清空文件并把偏移重置为零。
                    downloaded = opened.downloaded;
                    saf_file_uri = opened.saf_file_uri;
                    file = Some(opened.writer);

                    // 更新 final_path：SAF 模式为 URI，普通模式为普通路径
                    if is_saf {
                        if let Some(uri) = saf_file_uri.clone() {
                            *controller.final_path.lock().await = Some(uri);
                        }
                    } else {
                        *controller.final_path.lock().await = Some(download_dir.clone());
                    }
                }
                None => break 'download,
            }
        }

        // 请求重试、Range 头及响应校验均由核心处理；这里执行需要文件适配器的动作。
        let request_result = tokio::select! {
            biased;
            _ = controller.cancel_token.cancelled() => break 'download,
            _ = controller.paused() => {
                file = None;
                url.clear();
                key.clear();
                continue 'download;
            }
            result = request_download_response(&url, downloaded, &ctx.task_id) => result,
        };
        let response = match request_result {
            Ok(response) => response,
            Err(error) => {
                log::error!("任务 {} 最终下载请求失败: {}", ctx.task_id, error);
                progress_sink.error(&ctx.task_id, &format!("下载请求失败: {}", error));
                break 'download;
            }
        };

        let total = match classify_http_response(&response, downloaded, ctx.file_size) {
            ResponseAction::RestartFromBeginning { total } => {
                // 部分 CDN 忽略 Range 并返回完整文件。不能将完整响应追加到已有片段，
                // 因此重新打开目标文件并从 0 开始写入。
                log::warn!("任务 {} 的服务器忽略续传范围，改为从头下载", ctx.task_id);
                file.take();
                downloaded = 0;
                let request = FileOpenRequest {
                    task_id: &ctx.task_id,
                    file_path: &download_dir,
                    is_saf,
                    saf_folder_uri: saf_folder_uri.as_deref(),
                    downloaded,
                };
                let Some(opened) = file_opener.open(request, progress_sink).await else {
                    break 'download;
                };
                downloaded = opened.downloaded;
                saf_file_uri = opened.saf_file_uri;
                file = Some(opened.writer);
                // SAF 插件可能重建了文件，删除任务时应使用最新的真实 URI。
                if is_saf {
                    *controller.final_path.lock().await = saf_file_uri.clone();
                }
                // 这个响应是完整文件，重新打开后仍需正常读取流和写入。
                total
            }
            ResponseAction::InvalidRange => {
                progress_sink.error(&ctx.task_id, "续传响应范围不匹配，请重试");
                break 'download;
            }
            ResponseAction::AlreadyComplete => {
                // 416 沿用原有完成语义，先把缓冲区写入磁盘。
                if let Some(ref mut writer) = file {
                    if let Err(error) = writer.flush() {
                        log::error!("刷新文件缓冲区失败: {}", error);
                        progress_sink
                            .error(&ctx.task_id, &format!("刷新文件缓冲区失败: {}", error));
                        break 'download;
                    }
                }
                completed_ok = true;
                break 'download;
            }
            ResponseAction::LinkExpired => {
                progress_sink.link_expired(&ctx.task_id, downloaded);
                break 'download;
            }
            ResponseAction::HttpError(status) => {
                log::error!("任务 {} 服务器错误: {}", ctx.task_id, status);
                progress_sink.error(&ctx.task_id, &format!("服务器错误: HTTP {}", status));
                break 'download;
            }
            ResponseAction::Stream { total } => total,
        };

        // 流读取、解密、写入和速度采样在共享核心中执行；writer 可以来自普通路径或 SAF。
        let Some(writer) = file.as_mut() else {
            progress_sink.error(&ctx.task_id, "下载文件句柄已失效");
            break 'download;
        };
        let outcome = write_response_stream(
            response,
            writer,
            &mut downloaded,
            &mut stream_retries,
            StreamWriteContext {
                total,
                decrypt_context: &decrypt_ctx,
                controller: &controller,
                progress_sink,
                task_id: &ctx.task_id,
            },
        )
        .await;
        match outcome {
            StreamOutcome::Completed => {
                log::info!("下载完成: {}", download_dir);
                completed_ok = true;
                break 'download;
            }
            StreamOutcome::Paused => {
                if let Err(error) = writer.flush() {
                    progress_sink.error(&ctx.task_id, &format!("刷新文件缓冲区失败: {error}"));
                    break 'download;
                }
                file = None;
                url.clear();
                key.clear();
                if controller.wait_for_resume_or_cancel().await {
                    break 'download;
                }
                continue 'download;
            }
            StreamOutcome::Retry => {
                // 断流后旧链接可能已过期，下一轮重新请求链接再续传。
                url.clear();
                key.clear();
                file = None;
                continue 'download;
            }
            StreamOutcome::Canceled | StreamOutcome::Failed => break 'download,
        }
    }

    // 显式关闭文件句柄，释放资源
    drop(file);

    // 下载成功后，根据设置决定是否写入 metadata（歌词/封面）
    if completed_ok {
        if controller.cancel_token.is_cancelled() {
            return false;
        }
        if ctx.audio_checkpoint.is_none() {
            // 采用文件关闭后的实际长度和时间，取链返回的预估大小可能不准确。
            ctx.audio_checkpoint = postprocessor
                .inspect_audio(&download_dir, saf_folder_uri.as_deref())
                .ok()
                .filter(|stamp| stamp.size == downloaded && stamp.saf_uri == saf_file_uri);
        }
        if let Err(error) = save_transition(|| {
            progress_sink.file_complete(&ctx.task_id, ctx.audio_checkpoint.as_ref())
        })
        .await
        {
            progress_sink.error(
                &ctx.task_id,
                &format!("音频已保存，无法记录处理状态：{error}"),
            );
            return false;
        }

        // 只有资源获取、标签和附属文件均完成后才发布成功。
        let postprocess_request = PostprocessRequest {
            context: &ctx,
            audio_path: &download_dir,
            is_saf,
            saf_file_uri: saf_file_uri.as_deref(),
            saf_folder_uri: saf_folder_uri.as_deref(),
            config: &config,
        };
        let result = tokio::select! {
            biased;
            _ = controller.cancel_token.cancelled() => None,
            result = postprocessor.process(postprocess_request, progress_sink) => Some(result),
        };
        match result {
            Some(Ok(paths)) => *controller.sidecar_final_paths.lock().await = paths,
            Some(Err(error)) => {
                progress_sink.metadata_error(&ctx.task_id, &error);
                progress_sink.error(
                    &ctx.task_id,
                    &format!("{}: {error}", super::postprocess::POSTPROCESS_FAILED),
                );
                completed_ok = false;
            }
            None => completed_ok = false,
        }

        // 全部处理完成，发送下载完成事件
        let final_display_path = if is_saf {
            saf_file_uri.clone().unwrap_or_else(|| download_dir.clone())
        } else {
            download_dir.clone()
        };
        if completed_ok {
            if let Err(error) = save_transition(|| {
                progress_sink.completed(&ctx.task_id, &final_display_path, saf_folder_uri.clone())
            })
            .await
            {
                progress_sink.error(
                    &ctx.task_id,
                    &format!("文件已保存至 {final_display_path}，无法记录完成状态：{error}"),
                );
                completed_ok = false;
            }
        }
    }

    // 如果任务被取消且用户要求删除文件，通过平台文件接口清理普通路径或 SAF URI。
    if controller.cancel_token.is_cancelled()
        && controller.delete_file_on_cancel.load(Ordering::SeqCst)
    {
        let path_to_delete = if is_saf {
            saf_file_uri.as_deref()
        } else {
            Some(download_dir.as_str())
        };
        if let Some(path) = path_to_delete {
            if let Err(error) = file_deleter.remove(path).await {
                log::error!("删除文件失败: {}", error);
            } else {
                log::info!("文件已成功删除: {}", path);
            }
        } else {
            // SAF 文件可能尚未创建；此时没有有效 URI，也就没有可删除的文件。
            log::warn!("任务 {} 取消时未记录 SAF 文件 URI，无法删除", ctx.task_id);
        }
    }

    completed_ok
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use futures_util::future::BoxFuture;
    use tokio::sync::{Mutex, Notify};
    use tokio_util::sync::CancellationToken;

    use super::download_task;
    use crate::adapters::local::download_file::LocalDownloadFileOpener;
    use crate::adapters::local::file_deleter::LocalFileDeleter;
    use crate::download::config::DownloadConfig;
    use crate::download::context::{SongInfo, TaskContext};
    use crate::download::engine::TaskController;
    use crate::download::link::DownloadLinkProvider;
    use crate::download::ports::{
        DownloadProgressSink, DownloadWorkerPorts, NoopDownloadPostprocessor, PostprocessRequest,
    };
    use crate::platforms::Platform;

    struct RejectedLink;

    impl DownloadLinkProvider for RejectedLink {
        fn fetch<'a>(
            &'a self,
            _platform: Platform,
            _song_mid: &'a str,
            _filename: &'a str,
        ) -> BoxFuture<'a, Result<(String, String), String>> {
            Box::pin(async { Err("平台拒绝".to_string()) })
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        errors: StdMutex<Vec<String>>,
        file_completions: AtomicUsize,
        completions: AtomicUsize,
        reject_completion: bool,
    }

    impl DownloadProgressSink for RecordingSink {
        fn progress(&self, _task_id: &str, _downloaded: u64, _total: u64, _speed: u64) {}
        fn file_complete(
            &self,
            _task_id: &str,
            _checkpoint: Option<&crate::task::contract::AudioCheckpoint>,
        ) -> Result<(), String> {
            self.file_completions.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn completed(
            &self,
            _task_id: &str,
            _final_path: &str,
            _saf_folder_uri: Option<String>,
        ) -> Result<(), String> {
            self.completions.fetch_add(1, Ordering::Relaxed);
            if self.reject_completion {
                return Err("写盘失败".into());
            }
            Ok(())
        }
        fn error(&self, _task_id: &str, message: &str) {
            self.errors.lock().unwrap().push(message.to_string());
        }
        fn link_expired(&self, _task_id: &str, _current_offset: u64) {}
        fn metadata_error(&self, _task_id: &str, _message: &str) {}
    }

    #[tokio::test]
    async fn worker_reports_link_rejection_without_tauri() {
        let file_path = std::env::temp_dir().join("hotdownloader-worker-test.mp3");
        let context = TaskContext {
            task_id: "test-task".into(),
            platform: Platform::QqMusic,
            song_mid: "song-mid".into(),
            song_id: 1,
            url: String::new(),
            save_path: file_path.to_string_lossy().to_string(),
            quality: "320kmp3".into(),
            key: String::new(),
            file_size: 100,
            downloaded_offset: 0,
            song_info: SongInfo {
                title: "歌曲".into(),
                artist: "歌手".into(),
                album: String::new(),
                quality: "320kmp3".into(),
                cover_url: String::new(),
            },
            audio_checkpoint: None,
            quality_filename: "song.mp3".into(),
            final_path: Arc::new(Mutex::new(None)),
        };
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            pause_notify: Arc::new(Notify::new()),
            slot: None,
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: Arc::new(Mutex::new(None)),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(true)),
            done: Arc::new(Notify::new()),
        };
        let config = DownloadConfig {
            download_dir: std::env::temp_dir().to_string_lossy().to_string(),
            directory_template: String::new(),
            naming_template: "{song} - {artist}".into(),
            saf_folder_uri: None,
            write_metadata: false,
            cover_quality: Default::default(),
            download_lrc: false,
            download_lrc_format: Default::default(),
            download_lrc_translation: false,
            lyric_romanization: false,
            download_cover: false,
        };
        let sink = RecordingSink::default();

        // 文件和链接端口均使用与 Tauri 无关的实现，验证核心能独立执行失败状态流转。
        let completed = download_task(
            context,
            controller,
            config,
            DownloadWorkerPorts {
                quality_fallback: None,
                link_provider: &RejectedLink,
                progress_sink: &sink,
                file_opener: &LocalDownloadFileOpener,
                file_deleter: &LocalFileDeleter,
                postprocessor: &NoopDownloadPostprocessor,
            },
        )
        .await;
        assert!(!completed);
        assert_eq!(
            sink.errors.lock().unwrap().as_slice(),
            ["获取下载链接失败: 平台拒绝"]
        );
    }

    struct LocalLink(String);
    impl DownloadLinkProvider for LocalLink {
        fn fetch<'a>(
            &'a self,
            _: Platform,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(String, String), String>> {
            Box::pin(async { Ok((self.0.clone(), String::new())) })
        }
    }

    struct ReadOnlyFile {
        capacity: usize,
    }
    impl crate::download::ports::DownloadFileOpener for ReadOnlyFile {
        fn prepare_parent(&self, _: &str) -> std::io::Result<()> {
            Ok(())
        }
        fn open<'a>(
            &'a self,
            request: crate::download::ports::FileOpenRequest<'a>,
            _: &'a dyn DownloadProgressSink,
        ) -> BoxFuture<'a, Option<crate::download::ports::OpenedDownloadFile>> {
            Box::pin(async move {
                Some(crate::download::ports::OpenedDownloadFile {
                    writer: std::io::BufWriter::with_capacity(
                        self.capacity,
                        std::fs::File::open(request.file_path).unwrap(),
                    ),
                    downloaded: 0,
                    saf_file_uri: None,
                })
            })
        }
    }

    struct FailedPostprocessor;
    impl crate::download::ports::DownloadPostprocessor for FailedPostprocessor {
        fn process<'a>(
            &'a self,
            _: PostprocessRequest<'a>,
            _: &'a dyn DownloadProgressSink,
        ) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async { Err("封面请求失败: HTTP 503".into()) })
        }
    }

    async fn assert_worker_failure(
        capacity: Option<usize>,
        expected: &str,
        reject_completion: bool,
    ) {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir().join(format!(
            "hotdownloader-readonly-{:x}.mp3",
            rand::random::<u64>()
        ));
        std::fs::write(&path, b"original sentinel").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/synthetic.mp3", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("local HTTP accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut bytes = [0u8; 1024];
                let count = stream.read(&mut bytes).unwrap();
                assert!(count > 0 && request.len() < 16 * 1024);
                request.extend_from_slice(&bytes[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest")
                .unwrap();
        });
        let context = TaskContext {
            task_id: "write-failure".into(),
            platform: Platform::QqMusic,
            song_mid: "syntheticMid".into(),
            song_id: 1,
            url: String::new(),
            save_path: path.to_string_lossy().into(),
            quality: "320kmp3".into(),
            key: String::new(),
            file_size: 4,
            downloaded_offset: 0,
            song_info: SongInfo {
                title: "Synthetic".into(),
                artist: "Fixture".into(),
                album: String::new(),
                quality: "320kmp3".into(),
                cover_url: String::new(),
            },
            audio_checkpoint: None,
            quality_filename: "synthetic.mp3".into(),
            final_path: Arc::new(Mutex::new(None)),
        };
        let controller = TaskController {
            cancel_token: CancellationToken::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            pause_notify: Arc::new(Notify::new()),
            slot: None,
            delete_file_on_cancel: Arc::new(AtomicBool::new(false)),
            final_path: Arc::new(Mutex::new(None)),
            sidecar_final_paths: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(AtomicBool::new(true)),
            done: Arc::new(Notify::new()),
        };
        let sink = RecordingSink {
            reject_completion,
            ..RecordingSink::default()
        };
        let readonly = ReadOnlyFile {
            capacity: capacity.unwrap_or(1),
        };
        let completed = tokio::time::timeout(
            Duration::from_secs(5),
            download_task(
                context,
                controller,
                DownloadConfig {
                    download_dir: std::env::temp_dir().to_string_lossy().into(),
                    directory_template: String::new(),
                    naming_template: "{song}".into(),
                    saf_folder_uri: None,
                    write_metadata: false,
                    cover_quality: Default::default(),
                    download_lrc: false,
                    download_lrc_format: Default::default(),
                    download_lrc_translation: false,
                    lyric_romanization: false,
                    download_cover: false,
                },
                DownloadWorkerPorts {
                    quality_fallback: None,
                    link_provider: &LocalLink(url),
                    progress_sink: &sink,
                    file_opener: if capacity.is_some() {
                        &readonly
                    } else {
                        &LocalDownloadFileOpener
                    },
                    file_deleter: &LocalFileDeleter,
                    postprocessor: if reject_completion {
                        &NoopDownloadPostprocessor
                    } else {
                        &FailedPostprocessor
                    },
                },
            ),
        )
        .await
        .unwrap();
        server.join().unwrap();
        let contents = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!completed);
        assert_eq!(
            contents,
            if capacity.is_some() {
                b"original sentinel".as_slice()
            } else {
                b"test".as_slice()
            }
        );
        assert_eq!(
            sink.file_completions.load(Ordering::Relaxed),
            usize::from(capacity.is_none())
        );
        assert_eq!(
            sink.completions.load(Ordering::Relaxed),
            if reject_completion { 2 } else { 0 }
        );
        let errors = sink.errors.lock().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].starts_with(expected),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[tokio::test]
    async fn worker_does_not_complete_after_os_write_failure() {
        assert_worker_failure(Some(1), "写入文件失败", false).await;
    }

    #[tokio::test]
    async fn worker_does_not_complete_after_buffer_flush_failure() {
        assert_worker_failure(Some(1024), "刷新文件缓冲区失败", false).await;
    }

    #[tokio::test]
    async fn worker_retries_completion_write_without_reporting_false_success() {
        assert_worker_failure(None, "文件已保存至", true).await;
    }

    #[tokio::test]
    async fn worker_keeps_audio_and_reports_error_when_postprocess_fails() {
        assert_worker_failure(None, super::super::postprocess::POSTPROCESS_FAILED, false).await;
    }
}
