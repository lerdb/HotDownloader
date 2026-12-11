//! 搜索命令路由层

use hotdownloader_core::platforms::{self, Platform};
use tauri::{command, AppHandle};

use crate::utils::settings::get_artist_separator;

#[command]
pub async fn search_songs(
    app: AppHandle,
    platform: String,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let p = platform.parse::<Platform>()?;
    // 只在 IPC 边界读取 Tauri 设置；核心搜索函数只接收普通分隔符文本。
    let separator = get_artist_separator(&app);
    match p {
        Platform::Netease => {
            platforms::netease::search::search_songs(
                &separator,
                keyword,
                page,
                limit,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => {
            platforms::qqmusic::search::search_songs(&separator, keyword, page, limit).await
        }
        Platform::Kuwo => {
            platforms::kuwo::search::search_songs(&separator, keyword, page, limit).await
        }
        Platform::Kugou => {
            platforms::kugou::search::search_songs(&separator, keyword, page, limit).await
        }
    }
}

/// 按歌曲 ID 获取封面 URL（酷我专用）。
///
/// 搜索接口不再并发拉封面，改为按需调用此命令。返回的 URL 可直接用于 `<img :src>`。
/// QQ 音乐场景下歌曲已自带 coverUrl，不应调用此命令。
#[command]
pub async fn fetch_cover(app: AppHandle, platform: String, song_id: u64) -> Result<String, String> {
    let p = platform.parse::<Platform>()?;
    match p {
        Platform::Netease => {
            platforms::netease::cover::fetch_cover(
                song_id,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => Err("QQ 音乐封面已包含在搜索结果中，无需单独获取".into()),
        Platform::Kuwo => platforms::kuwo::cover::fetch_cover(song_id).await,
        Platform::Kugou => Err("酷狗封面已包含在搜索结果中，无需单独获取".into()),
    }
}

#[command]
pub async fn search_albums(
    app: AppHandle,
    platform: String,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    if page == 0 || limit == 0 || limit > 100 {
        return Err("无效的分页参数".into());
    }
    let separator = get_artist_separator(&app);
    match platform.parse::<Platform>()? {
        Platform::Netease => {
            platforms::netease::search::search_albums(
                &separator,
                keyword,
                page,
                limit,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => {
            platforms::qqmusic::search::search_albums(&separator, keyword, page, limit).await
        }
        Platform::Kuwo => {
            platforms::kuwo::search::search_albums(&separator, keyword, page, limit).await
        }
        Platform::Kugou => {
            platforms::kugou::search::search_albums(&separator, keyword, page, limit).await
        }
    }
}

#[command]
pub async fn fetch_album_songs(
    app: AppHandle,
    platform: String,
    id: String,
    page: Option<u32>,
) -> Result<String, String> {
    if page == Some(0) {
        return Err("无效的分页参数".into());
    }
    let separator = get_artist_separator(&app);
    match platform.parse::<Platform>()? {
        Platform::Netease => {
            platforms::netease::album::fetch_album_songs(
                &separator,
                id,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => {
            platforms::qqmusic::album::fetch_album_songs_page(&separator, id, page).await
        }
        Platform::Kuwo => {
            platforms::kuwo::album::fetch_album_songs_page(&separator, id, page).await
        }
        Platform::Kugou => {
            platforms::kugou::album::fetch_album_songs_page(&separator, id, page).await
        }
    }
}

#[command]
pub async fn search_artists(
    app: AppHandle,
    platform: String,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    validate_artist_page(page, limit)?;
    match platform.parse::<Platform>()? {
        Platform::Netease => {
            platforms::netease::search::search_artists(
                keyword,
                page,
                limit,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => platforms::qqmusic::search::search_artists(keyword, page, limit).await,
        Platform::Kuwo => platforms::kuwo::search::search_artists(keyword, page, limit).await,
        Platform::Kugou => platforms::kugou::search::search_artists(keyword, page, limit).await,
    }
}

#[command]
pub async fn fetch_artist_songs(
    app: AppHandle,
    platform: String,
    id: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    validate_artist_page(page, limit)?;
    let separator = get_artist_separator(&app);
    match platform.parse::<Platform>()? {
        Platform::Netease => {
            platforms::netease::artist::fetch_artist_songs(
                &separator,
                id,
                page,
                limit,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => {
            platforms::qqmusic::artist::fetch_artist_songs(&separator, id, page, limit).await
        }
        Platform::Kuwo => {
            platforms::kuwo::artist::fetch_artist_songs(&separator, id, page, limit).await
        }
        Platform::Kugou => {
            platforms::kugou::artist::fetch_artist_songs(&separator, id, page, limit).await
        }
    }
}

#[command]
pub async fn fetch_artist_albums(
    app: AppHandle,
    platform: String,
    id: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    validate_artist_page(page, limit)?;
    let separator = get_artist_separator(&app);
    match platform.parse::<Platform>()? {
        Platform::Netease => {
            platforms::netease::artist::fetch_artist_albums(
                &separator,
                id,
                page,
                limit,
                &super::login::netease_store(&app)?.cookie()?,
            )
            .await
        }
        Platform::QqMusic => {
            platforms::qqmusic::artist::fetch_artist_albums(&separator, id, page, limit).await
        }
        Platform::Kuwo => {
            platforms::kuwo::artist::fetch_artist_albums(&separator, id, page, limit).await
        }
        Platform::Kugou => {
            platforms::kugou::artist::fetch_artist_albums(&separator, id, page, limit).await
        }
    }
}

fn validate_artist_page(page: u32, limit: u32) -> Result<(), String> {
    if page == 0 || limit == 0 || limit > 100 {
        return Err("无效的分页参数".into());
    }
    Ok(())
}
