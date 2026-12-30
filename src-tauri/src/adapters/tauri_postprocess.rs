//! Tauri 收尾适配器：共享核心决定获取和写入内容，这里只桥接 Android SAF。

use futures_util::future::BoxFuture;
use hotdownloader_core::adapters::local::postprocess::LocalDownloadPostprocessor;
use hotdownloader_core::download::ports::{
    DownloadPostprocessor, DownloadProgressSink, PostprocessRequest,
};
use hotdownloader_core::download::postprocess::{
    cover_file_name, lrc_file_name, prepare_assets, trim_known_flac_footer,
};
use hotdownloader_core::task::contract::AudioCheckpoint;
use tauri::AppHandle;
use tauri_plugin_android_fs::{AndroidFsExt, FileAccessMode, FsUri};

use crate::download::task_metadata::write_saf_metadata;
use crate::download::task_sidecar::write_saf_sidecar_file;

pub struct TauriDownloadPostprocessor {
    app: AppHandle,
}

impl TauriDownloadPostprocessor {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl DownloadPostprocessor for TauriDownloadPostprocessor {
    fn inspect_audio(&self, path: &str, folder: Option<&str>) -> Result<AudioCheckpoint, String> {
        let Some(folder) = folder else {
            return AudioCheckpoint::local(path);
        };
        let api = self.app.android_fs();
        let parent = FsUri::from_json_str(folder).map_err(|e| e.to_string())?;
        let uri = api
            .resolve_file_uri(&parent, std::path::Path::new(path))
            .map_err(|e| e.to_string())?;
        let file = api
            .open_file(&uri, FileAccessMode::Read)
            .map_err(|e| e.to_string())?;
        AudioCheckpoint::from_metadata(
            file.metadata().map_err(|e| e.to_string())?,
            Some(uri.uri.clone()),
        )
    }

    fn process<'a>(
        &'a self,
        request: PostprocessRequest<'a>,
        progress_sink: &'a dyn DownloadProgressSink,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            if !request.is_saf {
                return LocalDownloadPostprocessor
                    .process(request, progress_sink)
                    .await;
            }
            let context = request.context;
            let config = request.config;
            let assets = prepare_assets(context, config).await?;
            let mut paths = Vec::new();

            if let Some(expected) = &context.audio_checkpoint {
                if self
                    .inspect_audio(request.audio_path, request.saf_folder_uri)
                    .as_ref()
                    .ok()
                    != Some(expected)
                {
                    return Err("资源获取期间 SAF 音频文件已变更，已停止写入".into());
                }
            }

            if config.download_cover {
                if let Some(bytes) = assets.cover_bytes.as_deref() {
                    if request.is_saf {
                        if let Some(name) = cover_file_name(request.audio_path, bytes) {
                            paths.push(
                                write_saf_sidecar_file(
                                    &self.app,
                                    &name,
                                    bytes,
                                    request.saf_folder_uri,
                                )
                                .ok_or("保存 SAF 封面失败")?,
                            );
                        }
                    }
                } else {
                    log::info!("无可用封面，跳过封面文件创建");
                }
            }

            if let Some(lyrics) = assets.sidecar_lyrics.as_deref() {
                paths.push(
                    write_saf_sidecar_file(
                        &self.app,
                        &lrc_file_name(request.audio_path),
                        lyrics.as_bytes(),
                        request.saf_folder_uri,
                    )
                    .ok_or("保存 SAF 歌词失败")?,
                );
            }
            if config.write_metadata {
                write_saf_metadata(
                    &self.app,
                    context,
                    request.audio_path,
                    request.saf_file_uri,
                    &assets,
                )?;
            }
            trim_known_flac_footer(request.audio_path, || {
                let uri = request
                    .saf_file_uri
                    .ok_or_else(|| std::io::Error::other("SAF 文件 URI 缺失"))?;
                self.app
                    .android_fs()
                    .open_file(&FsUri::from_uri(uri.to_string()), FileAccessMode::ReadWrite)
                    .map_err(|error| std::io::Error::other(error.to_string()))
            })?;
            Ok(paths)
        })
    }
}
