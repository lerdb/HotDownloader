//! QQ 音乐单曲搜索、接口回退和分页。

use serde_json::json;

use super::{search_request, SearchApiVersion, SearchError};
use crate::platforms::qqmusic::parser::parse_song;

/// 搜索歌曲，返回包含 `songs` 和 `has_more` 的 JSON 字符串。
///
/// 根据关键字、页码和每页数量请求 QQ 音乐。搜索结果通过 [`parse_song`] 转换为
/// 前端和下载流程共用的格式。
///
/// # 参数
///
/// - `separator` 为多歌手名称的拼接分隔符，透传给 `parse_song`。
/// - `keyword` 为搜索关键字。
/// - `page` 为页码，从 1 开始。
/// - `limit` 为每页歌曲数量。
///
/// # 回退策略
///
/// 依次请求 Desktop、Lite 和 Mobile。首次成功即返回，合法的空结果也视为成功。
/// 全部失败时汇总各接口的错误，三者均触发风控时附上 10 秒后重搜的提示。
pub async fn search_songs(
    separator: &str,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    if page == 0 || limit == 0 {
        return Err("无效的分页参数".into());
    }
    let apis = [
        SearchApiVersion::Desktop,
        SearchApiVersion::Lite,
        SearchApiVersion::Mobile,
    ];
    let mut errors = Vec::with_capacity(apis.len());
    let mut all_rate_limited = true;
    for api in apis {
        let reason = match search_songs_with(api, separator, &keyword, page, limit).await {
            Ok(result) => return Ok(result),
            Err(SearchError::RateLimited(code)) => format!("当前搜索被风控（{code}）"),
            Err(SearchError::Failed(message)) => {
                all_rate_limited = false;
                message
            }
        };
        errors.push(format!("{} 接口: {reason}", api.name()));
    }

    let mut message = format!("搜索歌曲失败，所有接口均不可用: {}", errors.join("；"));
    if all_rate_limited {
        message.push_str("。可在 10 秒后尝试重新发起搜索。");
    }
    Err(message)
}

/// 使用指定接口执行一次单曲搜索。回退由 [`search_songs`] 处理。
async fn search_songs_with(
    api: SearchApiVersion,
    separator: &str,
    keyword: &str,
    page: u32,
    limit: u32,
) -> Result<String, SearchError> {
    let data = search_request(keyword, page, limit, 0, api).await?;
    let body = &data["body"];

    // Desktop 取 `body.song.list`，Lite 和 Mobile 取 `body.item_song`。
    // 缺少列表字段时由上层回退。合法数组中的歌曲逐首解析，跳过无法解析的条目。
    let items = match api {
        SearchApiVersion::Desktop => body["song"]["list"].as_array(),
        SearchApiVersion::Lite | SearchApiVersion::Mobile => body["item_song"].as_array(),
    }
    .ok_or_else(|| SearchError::Failed("未找到歌曲列表".into()))?;

    let songs: Vec<_> = items
        .iter()
        .filter_map(|item| parse_song(item, separator))
        .collect();
    // `meta.nextpage` 为 -1 表示最后一页。按上游字段判断，避免过滤歌曲后误判分页。
    let has_more = data["meta"]["nextpage"].as_i64().unwrap_or(-1) != -1;
    Ok(json!({"songs": songs, "has_more": has_more}).to_string())
}
