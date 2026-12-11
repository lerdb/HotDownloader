//! 供普通文件和 SAF 共用的下载收尾逻辑。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use lofty::picture::Picture;

use crate::download::config::{DownloadConfig, LyricFormat};
use crate::download::context::TaskContext;
use crate::download::cover::fetch_cover_bytes;
use crate::platforms::lyric::LyricTracks;
use crate::platforms::Platform;

pub const POSTPROCESS_FAILED: &str = "下载收尾失败";

/// 在标签和附属文件写入后，移除已知的 8 字节 FLAC 尾部。
pub fn trim_known_flac_footer(
    audio_path: &str,
    open_audio: impl FnOnce() -> io::Result<File>,
) -> Result<(), String> {
    const FOOTER_LEN: u64 = 8;
    const FOOTER_MAGIC: [u8; 4] = [0x0e, 0x55, 0xff, 0xf0];
    const STREAMINFO_LEN: u8 = 34;

    let is_flac = Path::new(audio_path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("flac"));
    if !is_flac {
        return Ok(());
    }

    let trim = || -> io::Result<()> {
        let mut file = open_audio()?;
        let file_len = file.metadata()?.len();
        let mut header = [0; 8];
        if file_len <= header.len() as u64 + u64::from(STREAMINFO_LEN) + FOOTER_LEN {
            return Ok(());
        }
        file.read_exact(&mut header)?;
        // FLAC 标识后必须是 34 字节的 STREAMINFO 块。首字节最高位是最后一块标志。
        if &header[..4] != b"fLaC" || header[4] & 0x7f != 0 || header[5..] != [0, 0, STREAMINFO_LEN]
        {
            return Ok(());
        }

        let audio_len = file_len - FOOTER_LEN;
        let mut footer = [0; FOOTER_LEN as usize];
        file.seek(SeekFrom::Start(audio_len))?;
        file.read_exact(&mut footer)?;
        if footer.ends_with(&FOOTER_MAGIC) {
            file.set_len(audio_len)?;
        }
        Ok(())
    };

    trim().map_err(|error| format!("清理 FLAC 尾部失败: {error}"))
}

/// 每项资源独立重试，已成功获取的资源不会因另一项失败而重新请求。
pub(crate) async fn retry_asset<T, F, Fut>(name: &str, mut fetch: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
        }
        match fetch().await {
            Ok(value) => return Ok(value),
            Err(error) => last = error,
        }
    }
    Err(format!("获取{name}失败（已尝试 3 次）: {last}"))
}

/// 一次获取的歌词与封面会同时供音频标签及独立文件使用。
#[derive(Default)]
pub struct PostprocessAssets {
    pub embedded_lyrics: Option<String>,
    pub sidecar_lyrics: Option<String>,
    pub cover_bytes: Option<Vec<u8>>,
}

/// 独立歌词沿用音频文件名的 stem；普通路径与 Android SAF 使用同一命名规则。
/// 文件名无法转换为 UTF-8 时沿用 `unknown.lrc`，保持已有下载结果格式。
pub fn lrc_file_name(audio_path: &str) -> String {
    sidecar_file_name(audio_path, "lrc")
}

/// 封面沿用音频文件名的 stem，扩展名根据实际图片格式确定。
pub fn cover_file_name(audio_path: &str, cover_bytes: &[u8]) -> Option<String> {
    let picture = Picture::from_reader(&mut &cover_bytes[..]).ok()?;
    Some(sidecar_file_name(audio_path, picture.mime_type()?.ext()?))
}

fn sidecar_file_name(audio_path: &str, extension: &str) -> String {
    let stem = Path::new(audio_path)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("unknown");
    format!("{stem}.{extension}")
}

/// 所有已启用的资源准备完成后才进入写入阶段。平台明确返回无歌词时允许为空。
pub async fn prepare_assets(
    context: &TaskContext,
    config: &DownloadConfig,
) -> Result<PostprocessAssets, String> {
    prepare_assets_with_lyric(context, config, || async {
        let translation = config.write_metadata || config.download_lrc_translation;
        let romanization = config.lyric_romanization;
        match context.platform {
            Platform::Netease => {
                crate::platforms::netease::lyrics::get_lyric_tracks(
                    context.song_id,
                    translation,
                    romanization,
                )
                .await
            }
            Platform::Kugou => {
                let prefer_krc =
                    translation || romanization || config.download_lrc_format == LyricFormat::Elrc;
                crate::platforms::kugou::lyrics::get_lyric_tracks(&context.song_mid, prefer_krc)
                    .await
            }
            Platform::QqMusic => {
                crate::platforms::qqmusic::lyrics::get_lyric_tracks(
                    context.song_id,
                    translation,
                    romanization,
                )
                .await
            }
            Platform::Kuwo => {
                crate::platforms::kuwo::lyrics::get_lyric_tracks(context.song_id).await
            }
        }
    })
    .await
}

pub(crate) async fn prepare_assets_with_lyric<F, Fut>(
    context: &TaskContext,
    config: &DownloadConfig,
    fetch_lyric: F,
) -> Result<PostprocessAssets, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<LyricTracks, String>>,
{
    let mut assets = PostprocessAssets::default();
    if config.write_metadata || config.download_lrc {
        let lyric = retry_asset("歌词", fetch_lyric).await?;
        if config.write_metadata {
            assets.embedded_lyrics = lyric.render(true, true, config.lyric_romanization);
        }
        // 成功响应中没有歌词不等于请求失败，也不一定表示歌曲是纯音乐。
        if config.download_lrc {
            assets.sidecar_lyrics = lyric.render(
                config.download_lrc_format == LyricFormat::Elrc,
                config.download_lrc_translation,
                config.lyric_romanization,
            );
            if assets.sidecar_lyrics.is_none() {
                let placeholder = if lyric.original.instrumental {
                    "[00:00.00]纯音乐，请欣赏\n"
                } else {
                    "[00:00.00]暂无歌词\n"
                };
                assets.sidecar_lyrics = Some(placeholder.into());
                if config.write_metadata && assets.embedded_lyrics.is_none() {
                    assets.embedded_lyrics = Some(placeholder.into());
                }
            }
        }
    }

    // 酷我搜索结果可能缺封面。写标签或单独保存封面时才补取。
    let needs_cover = config.write_metadata || config.download_cover;
    let mut cover_url = context.song_info.cover_url.clone();
    if needs_cover && cover_url.is_empty() && matches!(context.platform, Platform::Kuwo) {
        cover_url = retry_asset("封面地址", || {
            crate::platforms::kuwo::cover::fetch_cover(context.song_id)
        })
        .await?;
    }

    assets.cover_bytes = if needs_cover && !cover_url.is_empty() {
        Some(
            retry_asset("封面", || async {
                fetch_cover_bytes(context.platform, &cover_url, config.cover_quality)
                    .await
                    .ok_or_else(|| "所有封面地址均不可用或返回了无效图片".to_string())
            })
            .await?,
        )
    } else if config.download_cover {
        return Err("歌曲未提供封面地址，无法保存封面".into());
    } else {
        None
    };

    Ok(assets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_known_flac_footer_preserves_unrecognized_data() {
        let flac = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../hotdownloader-server/testdata/audio/silence.flac"
        ));
        let mp3 = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../hotdownloader-server/testdata/audio/silence.mp3"
        ));
        let footer = b"HF<6\x0e\x55\xff\xf0";
        let other_footer = b"a58K\x0e\x55\xff\xf0";
        let directory = std::env::temp_dir().join(format!(
            "hotdownloader-flac-footer-{:x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&directory).unwrap();

        for (name, audio, suffix, should_trim) in [
            ("known.FLAC", flac.as_slice(), footer.as_slice(), true),
            ("other.flac", flac.as_slice(), other_footer.as_slice(), true),
            ("clean.flac", flac.as_slice(), b"", false),
            (
                "unknown.flac",
                flac.as_slice(),
                b"HF<6\x0e\x55\xff\xf1",
                false,
            ),
            (
                "embedded.flac",
                flac.as_slice(),
                b"HF<6\x0e\x55\xff\xf0\0",
                false,
            ),
            ("short.flac", &flac[..42], footer.as_slice(), false),
            ("mislabeled.flac", mp3.as_slice(), footer.as_slice(), false),
            ("other.mp3", mp3.as_slice(), footer.as_slice(), false),
        ] {
            let path = directory.join(name);
            let input = [audio, suffix].concat();
            std::fs::write(&path, &input).unwrap();
            trim_known_flac_footer(path.to_str().unwrap(), || {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
            })
            .unwrap();
            let expected = if should_trim { audio } else { input.as_slice() };
            assert_eq!(std::fs::read(&path).unwrap(), expected, "{name}");
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(directory).unwrap();
    }

    #[tokio::test]
    async fn transient_asset_failure_retries_but_exhaustion_returns_error() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result = retry_asset("歌词", || async {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2 {
                Err("HTTP 429".into())
            } else {
                Ok("lyrics")
            }
        })
        .await;
        assert_eq!(result.unwrap(), "lyrics");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 3);
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result = retry_asset::<(), _, _>("封面", || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err("invalid image".into())
        })
        .await;
        assert!(result.unwrap_err().contains("invalid image"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 3);
    }
}
