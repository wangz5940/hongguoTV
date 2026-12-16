// SPDX-License-Identifier: GPL-3.0-only
//! Anonymous signed App detail metadata (`multi-detail/v1`) and full episode directory.
use super::*;

use crate::web::{Detail, Episode};

impl Social {
    /// Fetch series metadata via the signed App `multi-detail/v1` API without requiring login.
    pub async fn series(&self, id: &str) -> Result<Series> {
        ensure!(valid_id(id), "剧集编号无效");
        self.series_metadata(id).await
    }

    /// Fetch full series detail (metadata + complete playable episode list) via signed App APIs.
    pub async fn detail(&self, id: &str) -> Result<Detail> {
        ensure!(valid_id(id), "剧集编号无效");
        let (mut series, ids) =
            tokio::try_join!(self.series_metadata(id), self.episode_directory(id, 0))?;
        if !ids.is_empty() {
            series.badge = format!("全 {} 集", ids.len());
        }
        let episodes = ids
            .into_iter()
            .enumerate()
            .map(|(index, episode_id)| Episode {
                id: episode_id,
                number: index + 1,
                available: true,
                full: true,
            })
            .collect();
        Ok(Detail {
            series,
            episodes,
            related: Vec::new(),
            reviews: Vec::new(),
        })
    }

    async fn series_metadata(&self, id: &str) -> Result<Series> {
        let device = self.registered.identity().await?;
        let mut values = profile(&device, "72232", "7.2.2.32");
        add(&mut values, [("book_id", id), ("book_type", "2")]);
        let mut failure = anyhow!("剧集资料接口未返回数据");
        for origin in [ACCOUNT_ORIGIN, COMMENTS_ORIGIN] {
            let url = format!("{origin}/reading/bookapi/multi-detail/v1/");
            let request = self.signed(&url, values.clone(), None, "72232", false)?;
            match response(request, "剧集资料").await {
                Ok(root) => match parse_multi_detail(&root, id) {
                    Ok(series) => return Ok(series),
                    Err(error) => failure = error,
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        ProviderErrorKind::RetryLater
                            | ProviderErrorKind::HttpStatus(401 | 403 | 429)
                    ) =>
                {
                    return Err(error.into());
                }
                Err(error) => failure = error.into(),
            }
        }
        Err(failure).context("剧集资料暂不可用，请稍后重试")
    }
}

fn parse_multi_detail(root: &Value, expected_id: &str) -> Result<Series> {
    let rows = root["data"].as_array().context("剧集资料响应格式异常")?;
    let row = rows
        .iter()
        .find(|row| {
            let row_id = first(&[&row["book_id"], &row["series_id"]]);
            row_id == expected_id
        })
        .context("剧集资料未包含目标剧集")?;
    let title = first(&[&row["book_name"], &row["series_name"], &row["title"]]);
    ensure!(!title.is_empty(), "剧集资料缺少标题");
    let thumbnail = first(&[
        &row["thumb_url"],
        &row["detail_page_thumb_url"],
        &row["expand_thumb_url"],
        &row["series_cover"],
        &row["cover"],
    ]);
    let description = first(&[&row["abstract"], &row["series_intro"], &row["video_desc"]]);
    let count = [
        &row["serial_count"],
        &row["episode_cnt"],
        &row["episode_count"],
        &row["drama_chapter_number"],
    ]
    .into_iter()
    .filter_map(unsigned)
    .find(|n| *n > 0);
    let badge = count.map_or_else(String::new, |n| format!("全 {n} 集"));
    let tags = parse_detail_tags(row);
    Ok(Series {
        id: expected_id.to_owned(),
        title,
        cover: cover(&thumbnail),
        description,
        badge,
        tags,
    })
}

fn push_tag(tags: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && tags.len() < 5 && seen.insert(trimmed.to_owned()) {
        tags.push(trimmed.to_owned());
    }
}

fn parse_detail_tags(row: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tags = Vec::new();

    if let Some(raw_cat) = row["category_v2"].as_str()
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_cat)
    {
        for item in &items {
            let name = first(&[&item["Name"], &item["name"]]);
            push_tag(&mut tags, &mut seen, &name);
        }
    } else if let Some(items) = row["category_v2"].as_array() {
        for item in items {
            let name = first(&[&item["Name"], &item["name"]]);
            push_tag(&mut tags, &mut seen, &name);
        }
    }

    match &row["tags"] {
        Value::String(raw) => {
            for part in raw.split([',', '，', '、', '·', '|', '/']) {
                push_tag(&mut tags, &mut seen, part);
            }
        }
        Value::Array(items) => {
            for item in items {
                let name = first(&[&item["Name"], &item["name"], item]);
                push_tag(&mut tags, &mut seen, &name);
            }
        }
        _ => {}
    }

    if tags.is_empty() {
        let category = string(&row["category"]);
        for part in category.split([',', '，', '、', '·', '|', '/']) {
            push_tag(&mut tags, &mut seen, part);
        }
    }

    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_detail_metadata_and_tags() {
        let payload = json!({
            "code": 0,
            "data": [{
                "book_id": "7671282768965323838",
                "book_name": "标签造神第一季海大篇",
                "thumb_url": "http://example.com/poster.jpg",
                "abstract": "开局绑定标签系统。",
                "serial_count": "316",
                "category_v2": r#"[{"CategoryId":1,"Name":"都市"},{"Name":"脑洞"}]"#,
                "tags": "都市,系统,逆袭"
            }]
        });
        let series = parse_multi_detail(&payload, "7671282768965323838").unwrap();
        assert_eq!(series.id, "7671282768965323838");
        assert_eq!(series.title, "标签造神第一季海大篇");
        assert_eq!(series.cover, "https://example.com/poster.jpg");
        assert_eq!(series.description, "开局绑定标签系统。");
        assert_eq!(series.badge, "全 316 集");
        assert_eq!(series.tags, vec!["都市", "脑洞", "系统", "逆袭"]);
    }

    #[test]
    fn rejects_mismatched_or_missing_multi_detail_entry() {
        let payload = json!({
            "code": 0,
            "data": [{"book_id": "111", "book_name": "其他剧"}]
        });
        assert!(parse_multi_detail(&payload, "222").is_err());

        let untitled = json!({
            "code": 0,
            "data": [{"book_id": "222", "book_name": "   "}]
        });
        assert!(parse_multi_detail(&untitled, "222").is_err());
    }
}
