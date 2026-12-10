// SPDX-License-Identifier: GPL-3.0-only
//! Signed App search protocol shared with ContentRepository.kt's appSearch.
use super::*;

use crate::web::CatalogPage;

const SEARCH_URL: &str = "https://api5-normal-sinfonlinea.fqnovel.com/reading/bookapi/search/tab/v";
const SHORT_SEARCH_TAB: i64 = 11;
const SEARCH_PAGE_SIZE: u32 = 20;
const MAX_SEARCH_PAGES: u32 = 100;
const SEARCH_CURSOR_TTL_SECS: u64 = 300;
const SEARCH_CURSOR_LIMIT: usize = 100;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SearchCursorKey {
    query: String,
    page: u32,
}

#[derive(Clone)]
pub(crate) struct SearchCursor {
    search_id: String,
    passback: String,
    next_offset: Option<u32>,
    device: Arc<Device>,
}

struct ParsedSearch {
    items: Vec<Series>,
    has_more: bool,
    search_id: String,
    passback: String,
    next_offset: Option<u32>,
}

impl Social {
    pub async fn search(&self, query: &str, page: u32) -> Result<CatalogPage> {
        let query = query.trim();
        ensure!(
            !query.is_empty() && query.chars().count() <= 80,
            "搜索词无效"
        );
        ensure!((1..=MAX_SEARCH_PAGES).contains(&page), "搜索页码无效");

        let previous = self.take_search_cursor(query, page).await;
        let device = match &previous {
            Some(cursor) => cursor.device.clone(),
            None => self.registered.identity().await?,
        };

        let mut values = profile(&device, "72232", "7.2.2.32");
        let default_offset = ((page - 1) * SEARCH_PAGE_SIZE).to_string();
        let tab_type = SHORT_SEARCH_TAB.to_string();
        add(
            &mut values,
            [
                ("query", query),
                ("count", "20"),
                ("offset", default_offset.as_str()),
                ("tab_type", tab_type.as_str()),
                ("bookshelf_search_plan", "4"),
                ("use_correct", "true"),
                ("user_is_login", "0"),
            ],
        );
        if let Some(cursor) = &previous {
            if !cursor.search_id.is_empty() {
                values.insert("search_id".into(), cursor.search_id.clone());
            }
            if !cursor.passback.is_empty() {
                values.insert("passback".into(), cursor.passback.clone());
            }
            if let Some(offset) = cursor.next_offset {
                values.insert("offset".into(), offset.to_string());
            }
        }

        let request = self.signed(SEARCH_URL, values, None, "71332", false)?;
        let root = response(request, "搜索").await?;
        let parsed = parse_app_search(&root, SHORT_SEARCH_TAB, page)?;
        self.save_search_cursor(
            SearchCursorKey {
                query: query.to_owned(),
                page,
            },
            SearchCursor {
                search_id: parsed.search_id,
                passback: parsed.passback,
                next_offset: parsed.next_offset,
                device,
            },
        )
        .await;
        Ok(CatalogPage {
            items: parsed.items,
            page,
            has_more: parsed.has_more,
            topics: Vec::new(),
        })
    }

    async fn take_search_cursor(&self, query: &str, page: u32) -> Option<SearchCursor> {
        let mut rows = self.search_cursors.lock().await;
        rows.retain(|(key, stamp, _)| {
            stamp.elapsed() < Duration::from_secs(SEARCH_CURSOR_TTL_SECS)
                && !(page == 1 && key.query == query)
        });
        if page <= 1 {
            return None;
        }
        let target = SearchCursorKey {
            query: query.to_owned(),
            page: page - 1,
        };
        rows.iter()
            .rev()
            .find(|(key, _, _)| *key == target)
            .map(|(_, _, cursor)| cursor.clone())
    }

    async fn save_search_cursor(&self, key: SearchCursorKey, cursor: SearchCursor) {
        remember(&self.search_cursors, key, cursor, SEARCH_CURSOR_LIMIT).await;
    }
}

fn parse_app_search(root: &Value, tab_type: i64, page: u32) -> Result<ParsedSearch> {
    let tabs = root["search_tabs"]
        .as_array()
        .or_else(|| root["data"]["search_tabs"].as_array())
        .context("搜索响应格式异常")?;
    let tab = tabs
        .iter()
        .find(|row| number(&row["tab_type"]) == Some(tab_type))
        .context("搜索结果暂不可用")?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut had_video_rows = false;
    if let Some(cells) = tab["data"].as_array() {
        for cell in cells {
            collect_search_row(cell, &mut seen, &mut items, &mut had_video_rows);
            if let Some(lynx_raw) = cell["lynx_data"].as_str()
                && let Ok(lynx) = serde_json::from_str::<Value>(lynx_raw)
                && let Some(nested) = lynx["cell_data"].as_array()
            {
                for row in nested {
                    collect_search_row(row, &mut seen, &mut items, &mut had_video_rows);
                }
            }
        }
    }
    ensure!(!had_video_rows || !items.is_empty(), "搜索条目格式已变化");
    let has_more = boolean(&tab["has_more"]) == Some(true) && page < MAX_SEARCH_PAGES;
    let next_offset = unsigned(&tab["next_offset"]).and_then(|value| u32::try_from(value).ok());
    Ok(ParsedSearch {
        items,
        has_more,
        search_id: string(&tab["search_id"]),
        passback: string(&tab["passback"]),
        next_offset,
    })
}

fn collect_search_row(
    row: &Value,
    seen: &mut HashSet<String>,
    items: &mut Vec<Series>,
    had_video_rows: &mut bool,
) {
    let Some(video) = row["video_data"].as_array().and_then(|rows| rows.first()) else {
        return;
    };
    *had_video_rows = true;
    let id = first_non_empty(&[
        string(&video["series_id"]),
        string(&row["book_id"]),
        string(&row["search_result_id"]),
    ]);
    let title = first_non_empty(&[
        string(&row["search_high_light"]["title"]["text"]),
        string(&video["title"]),
        string(&row["cell_name"]),
    ]);
    if !valid_id(&id) || title.is_empty() || !seen.insert(id.clone()) {
        return;
    }
    let cover_url = {
        let primary = cover(&string(&video["cover"]));
        if primary.is_empty() {
            cover(&string(&video["cover_url"]))
        } else {
            primary
        }
    };
    let badge = match unsigned(&video["episode_cnt"]).filter(|count| *count > 0) {
        Some(count) => format!("全 {count} 集"),
        None => string(&video["rec_text"]),
    };
    let tags = parse_search_tags(video);
    items.push(Series {
        id,
        title,
        cover: cover_url,
        description: string(&video["video_desc"]),
        badge,
        tags,
    });
}

fn parse_search_tags(video: &Value) -> Vec<String> {
    let category = video["category_schema"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let mut tags: Vec<String> = category
        .as_ref()
        .unwrap_or(&video["category_schema"])
        .as_array()
        .into_iter()
        .flatten()
        .map(|tag| string(&tag["name"]))
        .filter(|tag| !tag.is_empty())
        .take(6)
        .collect();
    if tags.is_empty() {
        let sub = string(&video["sub_title"]);
        if !sub.is_empty() {
            tags = sub
                .split(['·', '|', '/', '、'])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .take(6)
                .map(str::to_owned)
                .collect();
        }
    }
    tags
}

fn first_non_empty(candidates: &[String]) -> String {
    candidates
        .iter()
        .find(|value| !value.is_empty())
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_app_search_tabs_lynx_cells_and_cursor() {
        let payload = json!({
            "code": 0,
            "search_tabs": [
                {"tab_type": 19, "data": []},
                {
                    "tab_type": 11,
                    "has_more": true,
                    "search_id": "sid-1",
                    "passback": "pb-1",
                    "next_offset": "20",
                    "data": [
                        {
                            "search_high_light": {"title": {"text": "初见玫瑰"}},
                            "video_data": [{
                                "series_id": "7412345678901234567",
                                "title": "原标题",
                                "cover": "http://example.com/a.jpg",
                                "video_desc": "简介",
                                "episode_cnt": 80,
                                "sub_title": "都市 · 甜宠"
                            }]
                        },
                        {
                            "lynx_data": "{\"cell_data\":[{\"book_id\":\"7412345678901234567\",\"video_data\":[{\"title\":\"重复项\"}]},{\"book_id\":\"7412345678901234568\",\"video_data\":[{\"title\":\"第二部\",\"cover_url\":\"//example.com/b.jpg\",\"rec_text\":\"热播\",\"category_schema\":\"[{\\\"name\\\":\\\"古装\\\"}]\"}]}]}"
                        }
                    ]
                }
            ]
        });

        let parsed = parse_app_search(&payload, SHORT_SEARCH_TAB, 1).unwrap();
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].id, "7412345678901234567");
        assert_eq!(parsed.items[0].title, "初见玫瑰");
        assert_eq!(parsed.items[0].cover, "https://example.com/a.jpg");
        assert_eq!(parsed.items[0].badge, "全 80 集");
        assert_eq!(parsed.items[0].tags, ["都市", "甜宠"]);
        assert_eq!(parsed.items[1].id, "7412345678901234568");
        assert_eq!(parsed.items[1].cover, "https://example.com/b.jpg");
        assert_eq!(parsed.items[1].badge, "热播");
        assert_eq!(parsed.items[1].tags, ["古装"]);
        assert!(parsed.has_more);
        assert_eq!(parsed.search_id, "sid-1");
        assert_eq!(parsed.passback, "pb-1");
        assert_eq!(parsed.next_offset, Some(20));
    }

    #[test]
    fn supports_nested_data_search_tabs_and_empty_results() {
        let payload = json!({
            "code": 0,
            "data": {
                "search_tabs": [
                    {"tab_type": 11, "has_more": false, "data": []}
                ]
            }
        });
        let parsed = parse_app_search(&payload, SHORT_SEARCH_TAB, 1).unwrap();
        assert!(parsed.items.is_empty());
        assert!(!parsed.has_more);
    }

    #[test]
    fn rejects_changed_video_rows_without_valid_series() {
        let payload = json!({
            "code": 0,
            "search_tabs": [
                {"tab_type": 11, "data": [{"video_data": [{"series_id": "bad", "title": ""}]}]}
            ]
        });
        assert!(parse_app_search(&payload, SHORT_SEARCH_TAB, 1).is_err());
    }
}
