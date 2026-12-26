use crate::models::media::{EpisodeInfo, MediaInfo, TimeStatus};
use crate::DATA_JSON;
use actix_web::{http::header, web, HttpRequest, HttpResponse};
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize, Debug, Clone)]
pub struct CalendarQuery {
    pub past_days: Option<i64>,
    pub future_days: Option<i64>,
    pub tracked_only: Option<bool>,
    pub include_specials: Option<bool>,
    pub duration: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct CalendarOptions {
    pub past_days: i64,
    pub future_days: i64,
    pub tracked_only: bool,
    pub include_specials: bool,
    pub duration_minutes: i64,
}

impl From<&CalendarQuery> for CalendarOptions {
    fn from(query: &CalendarQuery) -> Self {
        Self {
            past_days: query.past_days.unwrap_or(30).clamp(0, 3650),
            future_days: query.future_days.unwrap_or(90).clamp(0, 3650),
            tracked_only: query.tracked_only.unwrap_or(true),
            include_specials: query.include_specials.unwrap_or(true),
            duration_minutes: query.duration.unwrap_or(30).clamp(1, 1440),
        }
    }
}

enum EventTiming {
    Timed {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    },
    AllDay {
        start: NaiveDate,
        end: NaiveDate,
    },
}

struct CalendarEvent {
    sort_timestamp: i64,
    tmdbid: u32,
    season_number: i32,
    episode_number: i32,
    uid: String,
    summary: String,
    description: String,
    timing: EventTiming,
}

fn escape_ics_text(value: &str) -> String {
    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn push_folded_line(out: &mut String, line: &str) {
    let mut line_bytes = 0usize;
    for ch in line.chars() {
        let ch_len = ch.len_utf8();
        if line_bytes + ch_len > 75 && line_bytes > 0 {
            out.push_str("\r\n ");
            line_bytes = 1;
        }
        out.push(ch);
        line_bytes += ch_len;
    }
    out.push_str("\r\n");
}

fn build_event(
    media: &MediaInfo,
    ep: &EpisodeInfo,
    opts: &CalendarOptions,
    now_utc: DateTime<Utc>,
    today_local: NaiveDate,
    min_utc: DateTime<Utc>,
    max_utc: DateTime<Utc>,
    min_date: NaiveDate,
    max_date: NaiveDate,
) -> Option<CalendarEvent> {
    let (timing, aired, is_date_only, sort_timestamp) = if matches!(
        ep.airtime.time_status,
        TimeStatus::SourceUtc | TimeStatus::Calculated
    ) {
        let utc = ep
            .airtime
            .air_date_utc
            .as_deref()
            .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
            .map(|d| d.with_timezone(&Utc));
        if let Some(start) = utc {
            if start < min_utc || start > max_utc {
                return None;
            }
            let end = start + Duration::minutes(opts.duration_minutes);
            let aired = now_utc >= start;
            let sort_ts = start.timestamp();
            (EventTiming::Timed { start, end }, aired, false, sort_ts)
        } else {
            return None;
        }
    } else if let Some(date) = ep
        .air_date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    {
        if date < min_date || date > max_date {
            return None;
        }
        let end = date.succ_opt()?;
        let aired = today_local >= date;
        let sort_ts = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp();
        (EventTiming::AllDay { start: date, end }, aired, true, sort_ts)
    } else {
        return None;
    };

    let show_name = if media.display_name.trim().is_empty() {
        media.name.trim()
    } else {
        media.display_name.trim()
    };
    let base_title = format!(
        "{} 第{}季{}集",
        show_name, ep.season_number, ep.episode_number
    );
    let summary = if aired && ep.exists {
        format!("✅ {}", base_title)
    } else if aired && !ep.exists {
        format!("⏳ {}", base_title)
    } else {
        base_title
    };

    let mut desc_lines = vec![format!(
        "剧集: S{:02}E{:02}",
        ep.season_number, ep.episode_number
    )];
    let ep_name = ep.name.trim();
    if !ep_name.is_empty() {
        desc_lines.push(format!("单集标题: {}", ep_name));
    }
    let status_text = if aired && ep.exists {
        "状态: 已播出 · 已入库"
    } else if aired && !ep.exists {
        "状态: 已播出 · 未入库"
    } else {
        "状态: 待播出"
    };
    desc_lines.push(status_text.to_string());
    if is_date_only {
        desc_lines.push("时间说明: 具体播出时间未知".to_string());
    }
    desc_lines.push(format!("TMDB ID: {}", media.tmdbid));

    Some(CalendarEvent {
        sort_timestamp,
        tmdbid: media.tmdbid,
        season_number: ep.season_number,
        episode_number: ep.episode_number,
        uid: format!(
            "ncnc-{}-s{}-e{}@ncnc",
            media.tmdbid, ep.season_number, ep.episode_number
        ),
        summary,
        description: desc_lines.join("\n"),
        timing,
    })
}

pub(crate) fn render_calendar_ics(
    media_list: &[Arc<MediaInfo>],
    opts: &CalendarOptions,
    now_utc: DateTime<Utc>,
    today_local: NaiveDate,
) -> String {
    let min_utc = now_utc - Duration::days(opts.past_days);
    let max_utc = now_utc + Duration::days(opts.future_days);
    let min_date = today_local - Duration::days(opts.past_days);
    let max_date = today_local + Duration::days(opts.future_days);

    let mut events = Vec::new();
    for media in media_list {
        for season in &media.seasons {
            if opts.tracked_only && !season.is_tracked {
                continue;
            }
            if !opts.include_specials && season.season_number == 0 {
                continue;
            }
            for ep in &season.episodes {
                if let Some(event) = build_event(
                    media,
                    ep,
                    opts,
                    now_utc,
                    today_local,
                    min_utc,
                    max_utc,
                    min_date,
                    max_date,
                ) {
                    events.push(event);
                }
            }
        }
    }

    events.sort_by(|a, b| {
        a.sort_timestamp
            .cmp(&b.sort_timestamp)
            .then_with(|| a.tmdbid.cmp(&b.tmdbid))
            .then_with(|| a.season_number.cmp(&b.season_number))
            .then_with(|| a.episode_number.cmp(&b.episode_number))
    });

    let dtstamp = now_utc.format("%Y%m%dT%H%M%SZ").to_string();
    let mut out = String::with_capacity(events.len() * 256 + 256);

    for line in [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//NCNC//Air Calendar//ZH",
        "CALSCALE:GREGORIAN",
        "METHOD:PUBLISH",
        "X-WR-CALNAME:NCNC 播出日历",
        "REFRESH-INTERVAL;VALUE=DURATION:PT1H",
        "X-PUBLISHED-TTL:PT1H",
    ] {
        push_folded_line(&mut out, line);
    }

    for event in events {
        push_folded_line(&mut out, "BEGIN:VEVENT");
        push_folded_line(&mut out, &format!("UID:{}", event.uid));
        push_folded_line(&mut out, &format!("DTSTAMP:{}", dtstamp));
        match event.timing {
            EventTiming::Timed { start, end } => {
                push_folded_line(
                    &mut out,
                    &format!("DTSTART:{}", start.format("%Y%m%dT%H%M%SZ")),
                );
                push_folded_line(
                    &mut out,
                    &format!("DTEND:{}", end.format("%Y%m%dT%H%M%SZ")),
                );
            }
            EventTiming::AllDay { start, end } => {
                push_folded_line(
                    &mut out,
                    &format!("DTSTART;VALUE=DATE:{}", start.format("%Y%m%d")),
                );
                push_folded_line(
                    &mut out,
                    &format!("DTEND;VALUE=DATE:{}", end.format("%Y%m%d")),
                );
            }
        }
        push_folded_line(
            &mut out,
            &format!("SUMMARY:{}", escape_ics_text(&event.summary)),
        );
        push_folded_line(
            &mut out,
            &format!("DESCRIPTION:{}", escape_ics_text(&event.description)),
        );
        push_folded_line(&mut out, "STATUS:CONFIRMED");
        push_folded_line(&mut out, "TRANSP:TRANSPARENT");
        push_folded_line(&mut out, "END:VEVENT");
    }

    push_folded_line(&mut out, "END:VCALENDAR");
    out
}

pub(crate) fn compute_ics_etag(ics: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    let mut hash = FNV_OFFSET;
    for line in ics.split("\r\n") {
        if line.starts_with("DTSTAMP:") {
            continue;
        }
        for byte in line.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= b'\n' as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("\"{:016x}\"", hash)
}

fn if_none_match_matches(req: &HttpRequest, etag: &str) -> bool {
    let Some(header_val) = req.headers().get(header::IF_NONE_MATCH) else {
        return false;
    };
    let Ok(raw) = header_val.to_str() else {
        return false;
    };
    raw.split(',').any(|candidate| {
        let trimmed = candidate.trim();
        trimmed == "*" || trimmed == etag || trimmed.strip_prefix("W/") == Some(etag)
    })
}

/// 公开的 iCalendar (.ics) 播出日历订阅接口
pub async fn get_calendar_ics(req: HttpRequest, query: web::Query<CalendarQuery>) -> HttpResponse {
    let opts = CalendarOptions::from(&query.into_inner());
    let media_list = {
        let data = DATA_JSON.read().await;
        data.media.values().cloned().collect::<Vec<_>>()
    };

    let now_utc = Utc::now();
    let today_local = Local::now().date_naive();
    let ics = render_calendar_ics(&media_list, &opts, now_utc, today_local);
    let etag = compute_ics_etag(&ics);

    if if_none_match_matches(&req, &etag) {
        return HttpResponse::NotModified()
            .insert_header((header::ETAG, etag))
            .insert_header((header::CACHE_CONTROL, "no-cache"))
            .finish();
    }

    HttpResponse::Ok()
        .content_type("text/calendar; charset=utf-8")
        .insert_header((
            header::CONTENT_DISPOSITION,
            "inline; filename=\"ncnc-calendar.ics\"",
        ))
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .insert_header((header::ETAG, etag))
        .body(ics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::media::{EpisodeAirTime, SeasonInfo};
    use chrono::TimeZone;

    fn make_episode(
        season: i32,
        episode: i32,
        name: &str,
        exists: bool,
        air_date: Option<&str>,
        air_date_utc: Option<&str>,
        time_status: TimeStatus,
    ) -> EpisodeInfo {
        EpisodeInfo {
            air_date: air_date.map(str::to_string),
            airtime: EpisodeAirTime {
                air_date_utc: air_date_utc.map(str::to_string),
                time_status,
                time_zone_used: None,
            },
            tvdb_episode_id: None,
            name: name.to_string(),
            exists,
            episode_number: episode,
            absolute_number: episode,
            season_number: season,
            tvdb_season_number: None,
            tvdb_episode_number: None,
        }
    }

    fn sample_media() -> Vec<Arc<MediaInfo>> {
        vec![Arc::new(MediaInfo {
            tmdbid: 1001,
            tvdb_series_id: None,
            name: "测试动画".to_string(),
            original_name: "Test Anime".to_string(),
            name_tw: "測試動畫".to_string(),
            poster_path: None,
            optional_names: vec![],
            filter_names: vec![],
            media_path: "/mnt/8tb/NAS/测试动画".to_string(),
            number_of_seasons: 2,
            display_name: "测试动画 (2026)".to_string(),
            seasons: vec![
                SeasonInfo {
                    name: "Specials".to_string(),
                    episode_count: 1,
                    is_tracked: true,
                    season_number: 0,
                    episodes: vec![make_episode(
                        0,
                        1,
                        "特别篇",
                        false,
                        Some("2026-12-25"),
                        None,
                        TimeStatus::DateOnly,
                    )],
                },
                SeasonInfo {
                    name: "第 1 季".to_string(),
                    episode_count: 4,
                    is_tracked: true,
                    season_number: 1,
                    episodes: vec![
                        make_episode(
                            1,
                            1,
                            "第一集, 序章; 开始",
                            true,
                            Some("2026-12-20"),
                            Some("2026-12-20T14:30:00Z"),
                            TimeStatus::SourceUtc,
                        ),
                        make_episode(
                            1,
                            2,
                            "第二集",
                            false,
                            Some("2026-12-22"),
                            Some("2026-12-22T14:30:00Z"),
                            TimeStatus::Calculated,
                        ),
                        make_episode(
                            1,
                            3,
                            "第三集",
                            false,
                            Some("2026-12-28"),
                            Some("2026-12-28T14:30:00Z"),
                            TimeStatus::SourceUtc,
                        ),
                        make_episode(1, 4, "未定", false, None, None, TimeStatus::DateOnly),
                    ],
                },
                SeasonInfo {
                    name: "第 2 季".to_string(),
                    episode_count: 1,
                    is_tracked: false,
                    season_number: 2,
                    episodes: vec![make_episode(
                        2,
                        1,
                        "未追踪季",
                        false,
                        Some("2026-12-26"),
                        Some("2026-12-26T12:00:00Z"),
                        TimeStatus::SourceUtc,
                    )],
                },
            ],
        })]
    }

    #[test]
    fn renders_tracked_only_with_status_prefixes_and_all_day_events() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let opts = CalendarOptions::from(&CalendarQuery {
            past_days: None,
            future_days: None,
            tracked_only: None,
            include_specials: None,
            duration: None,
        });

        let ics = render_calendar_ics(&sample_media(), &opts, now, today);

        assert!(ics.contains("SUMMARY:✅ 测试动画 (2026) 第1季1集\r\n"));
        assert!(ics.contains("SUMMARY:⏳ 测试动画 (2026) 第1季2集\r\n"));
        assert!(ics.contains("SUMMARY:测试动画 (2026) 第1季3集\r\n"));
        assert!(ics.contains("DTSTART;VALUE=DATE:20261225\r\n"));
        assert!(ics.contains("DTEND;VALUE=DATE:20261226\r\n"));
        assert!(ics.contains("第一集\\, 序章\\; 开始"));
        assert!(!ics.contains("第2季1集"));
        assert!(!ics.contains("第1季4集"));
    }

    #[test]
    fn respects_query_overrides_and_window_bounds() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let opts = CalendarOptions::from(&CalendarQuery {
            past_days: Some(3),
            future_days: Some(1),
            tracked_only: Some(false),
            include_specials: Some(false),
            duration: Some(45),
        });

        let ics = render_calendar_ics(&sample_media(), &opts, now, today);

        assert!(!ics.contains("第0季1集"));
        assert!(!ics.contains("第1季1集"));
        assert!(ics.contains("第1季2集"));
        assert!(!ics.contains("第1季3集"));
        assert!(ics.contains("第2季1集"));
        assert!(ics.contains("DTSTART:20261226T120000Z\r\nDTEND:20261226T124500Z\r\n"));
    }

    #[test]
    fn folds_long_utf8_lines_without_splitting_chars() {
        let mut out = String::new();
        let long_summary = format!("SUMMARY:{}", "测试动画标题".repeat(15));
        push_folded_line(&mut out, &long_summary);
        for segment in out.split("\r\n") {
            assert!(segment.len() <= 75);
        }
        let unfolded = out.replace("\r\n ", "").replace("\r\n", "");
        assert_eq!(unfolded, long_summary);
    }

    #[test]
    fn etag_ignores_dtstamp_but_changes_when_episode_state_changes() {
        let media = sample_media();
        let opts = CalendarOptions::from(&CalendarQuery {
            past_days: None,
            future_days: None,
            tracked_only: None,
            include_specials: None,
            duration: None,
        });
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 26, 12, 5, 0).unwrap();

        let ics1 = render_calendar_ics(&media, &opts, t1, today);
        let ics2 = render_calendar_ics(&media, &opts, t2, today);
        assert_eq!(compute_ics_etag(&ics1), compute_ics_etag(&ics2));

        let t3 = Utc.with_ymd_and_hms(2026, 12, 28, 15, 0, 0).unwrap();
        let ics3 = render_calendar_ics(&media, &opts, t3, today);
        assert_ne!(compute_ics_etag(&ics1), compute_ics_etag(&ics3));
    }
}
