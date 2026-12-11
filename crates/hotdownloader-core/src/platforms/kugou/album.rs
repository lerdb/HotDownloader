use super::{
    client::{number, request, validate_id},
    parser,
};
use serde_json::{json, Value};

pub async fn fetch_album_songs(separator: &str, id: String) -> Result<String, String> {
    fetch_album_songs_page(separator, id, None).await
}

pub async fn fetch_album_songs_page(
    separator: &str,
    id: String,
    requested_page: Option<u32>,
) -> Result<String, String> {
    validate_id(&id)?;
    let detail = request(
        "/kmr/v2/albums",
        "openapi.kugou.com",
        json!({}),
        Some(json!({
            "data": [{
                "album_id": id
            }],
            "is_buy": 0,
            "fields": "album_id,album_name,publish_date,sizable_cover,intro,authors,author_name"
        })),
    )
    .await?;
    let raw = detail["data"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or("酷狗专辑不存在")?;
    let mut album = parser::album(raw, separator);
    let mut songs = Vec::<Value>::new();
    let start = u64::from(requested_page.unwrap_or(1));
    let limit = crate::platforms::TRACK_PAGE_SIZE;
    for page in start..start + 1000 {
        let v = request(
            "/v1/album_audio/lite",
            "openapi.kugou.com",
            json!({}),
            Some(json!({
                "album_id": id,
                "is_buy": "",
                "page": page,
                "pagesize": limit
            })),
        )
        .await?;
        let list = v["data"]["songs"]
            .as_array()
            .ok_or("酷狗专辑响应缺少歌曲列表")?;
        songs.extend(list.iter().filter_map(|s| parser::parse_song(s, separator)));
        let total = number(&v["data"]["total"]);
        let has_more = page * limit < total;
        if list.is_empty() && (has_more || (requested_page.is_some() && (page - 1) * limit < total))
        {
            return Err("酷狗专辑分页提前结束".into());
        }
        if requested_page.is_some() || !has_more {
            album["songCount"] = json!(total);
            let mut result = json!({
                "album": album,
                "songs": songs
            });
            if requested_page.is_some() {
                result["has_more"] = json!(has_more);
            }
            return Ok(result.to_string());
        }
    }
    Err("酷狗专辑超过分页上限".into())
}
