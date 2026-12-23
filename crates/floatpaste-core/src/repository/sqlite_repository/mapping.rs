use chrono::{DateTime, Utc};
use rusqlite::{types::ValueRef, Row};
use tracing::warn;

use crate::{
    domain::clip_item::{ClipItemDetail, ClipItemSummary, TextKind},
    services::normalize_service::build_file_preview,
};

/// 列表/详情查询统一的标签聚合子查询：按 NOCASE 排序保证输出顺序确定，
/// 分隔符用 char(31)（SQLite 字符串字面量没有 \x 转义）。
pub(super) const TAG_NAMES_SUBQUERY: &str = "COALESCE((
    SELECT GROUP_CONCAT(tag_name, char(31)) FROM (
      SELECT tag_name FROM clip_item_tags WHERE item_id = ci.id
      ORDER BY tag_name COLLATE NOCASE
    )
  ), '')";

/// Summary 查询统一的列清单。不再携带 `substr(full_text, 1, 3000)` 一类的
/// 全文截断载荷：列表只展示 preview，长文本由前端在悬停时按需请求 detail。
pub(super) fn summary_select_columns() -> String {
    format!(
        "ci.id, ci.type, ci.preview_text, ci.source_app, ci.is_favorited,
       ci.image_path, ci.image_width, ci.image_height, ci.image_format, ci.file_size,
       ci.file_paths, ci.file_count, ci.total_size, ci.directory_count,
       ci.created_at, ci.updated_at, ci.last_used_at,
       {TAG_NAMES_SUBQUERY} AS tag_names, ci.text_kind, EXISTS(SELECT 1 FROM clip_text_formats f WHERE f.item_id = ci.id)"
    )
}

/// 把 char(31) 拼接的标签聚合结果拆为字符串数组。
fn parse_tags(tag_names: String) -> Vec<String> {
    if tag_names.is_empty() {
        Vec::new()
    } else {
        tag_names.split('\u{1f}').map(str::to_string).collect()
    }
}

pub(super) fn prefix(alias: &str) -> String {
    if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    }
}

pub(super) fn activity_order_clause(alias: &str) -> String {
    format!(
        "COALESCE({0}last_used_at, {0}created_at) DESC,
         {0}created_at DESC,
         {0}rowid DESC",
        prefix(alias)
    )
}

pub(super) fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<ClipItemSummary> {
    let r#type: String = row.get(1)?;
    let preview_text: String = row.get(2)?;
    let file_paths = parse_file_paths(row.get::<_, String>(10)?);
    let file_count: i32 = row.get(11)?;
    let stored_total_size: Option<i64> = row.get(12)?;
    let stored_directory_count: i32 = row.get(13)?;
    let resolved_file_fields = resolve_file_clip_fields(
        &r#type,
        &file_paths,
        file_count,
        stored_directory_count,
        stored_total_size,
    );

    Ok(ClipItemSummary {
        has_html: row.get(19)?,
        id: row.get(0)?,
        r#type,
        content_preview: resolved_file_fields.content_preview.unwrap_or(preview_text),
        source_app: row.get(3)?,
        is_favorited: row.get::<_, i64>(4)? == 1,
        file_count: resolved_file_fields.file_count,
        directory_count: resolved_file_fields.directory_count,
        created_at: timestamp_to_iso(row.get_ref(14)?),
        updated_at: timestamp_to_iso(row.get_ref(15)?),
        last_used_at: optional_timestamp_to_iso(row.get_ref(16)?),
        image_path: row.get(5)?,
        image_width: row.get(6)?,
        image_height: row.get(7)?,
        image_format: row.get(8)?,
        file_size: row.get(9)?,
        tags: parse_tags(row.get::<_, String>(17)?),
        text_kind: TextKind::parse(&row.get::<_, String>(18)?),
    })
}

pub(super) fn map_detail_row(row: &Row<'_>) -> rusqlite::Result<ClipItemDetail> {
    let r#type: String = row.get(1)?;
    let preview_text: String = row.get(2)?;
    let file_paths = parse_file_paths(row.get::<_, String>(16)?);
    let file_count: i32 = row.get(17)?;
    let stored_total_size: Option<i64> = row.get(18)?;
    let stored_directory_count: i32 = row.get(19)?;
    let resolved_file_fields = resolve_file_clip_fields(
        &r#type,
        &file_paths,
        file_count,
        stored_directory_count,
        stored_total_size,
    );

    Ok(ClipItemDetail {
        has_html: row.get(22)?,
        html_bytes: row.get(23)?,
        id: row.get(0)?,
        r#type,
        content_preview: resolved_file_fields.content_preview.unwrap_or(preview_text),
        full_text: row.get(3)?,
        search_text: row.get(4)?,
        source_app: row.get(5)?,
        is_favorited: row.get::<_, i64>(6)? == 1,
        created_at: timestamp_to_iso(row.get_ref(7)?),
        updated_at: timestamp_to_iso(row.get_ref(8)?),
        last_used_at: optional_timestamp_to_iso(row.get_ref(9)?),
        hash: row.get(10)?,
        image_path: row.get(11)?,
        image_width: row.get(12)?,
        image_height: row.get(13)?,
        image_format: row.get(14)?,
        file_size: row.get(15)?,
        file_paths,
        file_count: resolved_file_fields.file_count,
        directory_count: resolved_file_fields.directory_count,
        total_size: resolved_file_fields.total_size,
        tags: parse_tags(row.get::<_, String>(20)?),
        text_kind: TextKind::parse(&row.get::<_, String>(21)?),
    })
}

fn parse_file_paths(file_paths_str: String) -> Vec<String> {
    serde_json::from_str(&file_paths_str).unwrap_or_else(|error| {
        warn!("解析 file_paths JSON 失败: {error}");
        Vec::new()
    })
}

#[derive(Debug, Clone)]
struct ResolvedFileClipFields {
    content_preview: Option<String>,
    file_count: i32,
    directory_count: i32,
    total_size: Option<i64>,
}

/// 解析文件条目的展示字段。统计值在录入时已随 `save_file_item` 落库，
/// 读取时不再对每个路径做文件系统探测——剪贴板文件清单在复制时刻就已固定，
/// 事后重算既昂贵（每行多次 stat）也不会产生不同结果。
fn resolve_file_clip_fields(
    clip_type: &str,
    file_paths: &[String],
    stored_file_count: i32,
    stored_directory_count: i32,
    stored_total_size: Option<i64>,
) -> ResolvedFileClipFields {
    if clip_type != "file" {
        return ResolvedFileClipFields {
            content_preview: None,
            file_count: stored_file_count,
            directory_count: stored_directory_count,
            total_size: stored_total_size,
        };
    }

    // 兜底：早期版本入库的行可能缺统计值，用路径清单长度补齐 file_count。
    let file_count = if stored_file_count > 0 {
        stored_file_count
    } else {
        file_paths.len() as i32
    };
    let directory_count = stored_directory_count.clamp(0, file_count);
    let total_size = if directory_count > 0 {
        None
    } else {
        stored_total_size
    };

    ResolvedFileClipFields {
        content_preview: (!file_paths.is_empty()).then(|| build_file_preview(file_paths)),
        file_count,
        directory_count,
        total_size,
    }
}

pub(super) fn timestamp_to_iso(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Integer(timestamp) => {
            if let Some(date) = DateTime::<Utc>::from_timestamp_millis(timestamp) {
                return date.to_rfc3339();
            }
            warn!("遇到非法时间戳: {timestamp}");
            Utc::now().to_rfc3339()
        }
        other => {
            warn!("时间戳字段类型异常: {:?}", other.data_type());
            Utc::now().to_rfc3339()
        }
    }
}

fn optional_timestamp_to_iso(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        _ => Some(timestamp_to_iso(value)),
    }
}

pub(super) fn bool_to_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}
