use std::collections::HashSet;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anstyle::{AnsiColor, Style};
use jiff::Timestamp;
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

const DAY_MS: i64 = 86_400_000;
const SCAN_MARGIN_MS: i64 = 2 * DAY_MS;
const DEFAULT_LIMIT: u64 = 200_000_000;
const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
const PANEL_WIDTH: usize = 64;

struct Args {
    model: String,
    limit: u64,
    json: bool,
    home: PathBuf,
    help: bool,
}

struct Event {
    ts: i64,
    total: u64,
    input: u64,
    output: u64,
    cache: u64,
    reset: Option<i64>,
    percent: Option<u64>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ds-200m: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if args.help {
        print_help();
        return Ok(());
    }
    if args.limit == 0 {
        return Err("--limit 必须大于 0".to_string());
    }

    let projects = args.home.join("projects");
    if !projects.is_dir() {
        return Err(format!("找不到 CodeBuddy 会话目录: {}", projects.display()));
    }

    let now = now_ms();
    let mut files = Vec::new();
    collect_jsonl(&projects, now, &mut files);
    if files.is_empty() {
        return Err(format!("{} 下没有最近的会话记录", projects.display()));
    }

    let mut events = Vec::new();
    let mut seen = HashSet::new();
    for path in &files {
        scan_file(path, &args.model, &mut events, &mut seen);
    }

    if events.is_empty() {
        println!("没有找到 {} 的用量记录。", args.model);
        return Ok(());
    }

    let Some((start, end, active)) = resolve_window(&events, now) else {
        println!("没有找到 {} 的用量记录。", args.model);
        return Ok(());
    };

    let used = sum_events(&events, start, end);
    let provider_percent = latest_percent(&events, start, end);
    let remaining = if active {
        args.limit.saturating_sub(used.total)
    } else {
        args.limit
    };
    let percent = used.total as f64 / args.limit as f64 * 100.0;

    let report = Report {
        start,
        end,
        active,
        used,
        provider_percent,
        remaining,
        percent,
    };
    if args.json {
        print_json(&args, &report);
    } else {
        print_human(&args, &report);
    }
    Ok(())
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        model: DEFAULT_MODEL.to_string(),
        limit: DEFAULT_LIMIT,
        json: false,
        home: default_home(),
        help: false,
    };

    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => args.help = true,
            "--json" => args.json = true,
            "--model" => {
                args.model = it.next().ok_or("--model 需要一个值")?;
            }
            "--limit" => {
                let raw = it.next().ok_or("--limit 需要一个值")?;
                args.limit = parse_limit(&raw).ok_or_else(|| format!("无法解析 --limit: {raw}"))?;
            }
            "--home" => {
                args.home = PathBuf::from(it.next().ok_or("--home 需要一个值")?);
            }
            other if other.starts_with("--model=") => {
                args.model = other["--model=".len()..].to_string();
            }
            other if other.starts_with("--limit=") => {
                let raw = &other["--limit=".len()..];
                args.limit = parse_limit(raw).ok_or_else(|| format!("无法解析 --limit: {raw}"))?;
            }
            other if other.starts_with("--home=") => {
                args.home = PathBuf::from(&other["--home=".len()..]);
            }
            "status" => {}
            other => return Err(format!("未知参数: {other}（用 --help 查看用法）")),
        }
    }
    Ok(args)
}

fn default_home() -> PathBuf {
    if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home).join(".codebuddy")
    } else {
        PathBuf::from(".codebuddy")
    }
}

fn parse_limit(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(v) = s.strip_suffix('b') {
        (v, 1_000_000_000f64)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 1_000_000f64)
    } else if let Some(v) = s.strip_suffix('k') {
        (v, 1_000f64)
    } else {
        (s.as_str(), 1f64)
    };
    let n = num.replace('_', "").parse::<f64>().ok()?;
    if n.is_finite() && n >= 0.0 {
        Some((n * mult) as u64)
    } else {
        None
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn collect_jsonl(dir: &Path, now: i64, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            if path.file_name().and_then(|s| s.to_str()) == Some("tool-results") {
                continue;
            }
            collect_jsonl(&path, now, out);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            let recent = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64 >= now - SCAN_MARGIN_MS)
                .unwrap_or(true);
            if recent {
                out.push(path);
            }
        }
    }
}

fn scan_file(path: &Path, model: &str, events: &mut Vec<Event>, seen: &mut HashSet<String>) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let wanted = model.to_ascii_lowercase();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            continue;
        };
        if !line.contains("\"providerData\"") || !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(pd) = v.get("providerData").filter(|x| x.is_object()) else {
            continue;
        };
        let record_model = pd
            .get("model")
            .or_else(|| pd.get("requestModelId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !record_model.to_ascii_lowercase().starts_with(&wanted) {
            continue;
        }
        let Some(u) = pd.get("usage").filter(|x| x.is_object()) else {
            continue;
        };

        let input = u
            .get("inputTokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = u
            .get("outputTokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = u
            .get("totalTokens")
            .or_else(|| u.get("total_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(input.saturating_add(output));
        if total == 0 {
            continue;
        }

        let cache = pd
            .get("rawUsage")
            .and_then(|r| r.get("prompt_cache_hit_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| {
                u.get("inputTokensDetails")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|x| x.get("cached_tokens"))
                    .and_then(Value::as_u64)
            })
            .unwrap_or(0);

        let (reset, percent) = pd
            .get("rawUsage")
            .and_then(|r| r.get("quota"))
            .map(|q| {
                (
                    q.get("reset_at").and_then(parse_i64),
                    q.get("percent").and_then(Value::as_u64),
                )
            })
            .unwrap_or((None, None));

        let ts = v.get("timestamp").and_then(parse_i64).unwrap_or(0);
        if ts == 0 {
            continue;
        }

        let session = v
            .get("sessionId")
            .or_else(|| v.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let message_id = pd
            .get("messageId")
            .or_else(|| pd.get("message_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let record_id = v.get("id").and_then(Value::as_str).unwrap_or("");
        let key = if !message_id.is_empty() {
            format!("{session}:{message_id}")
        } else if !record_id.is_empty() {
            format!("{session}:{record_id}")
        } else {
            format!("{session}:{ts}:{total}")
        };
        if !seen.insert(key) {
            continue;
        }

        events.push(Event {
            ts,
            total,
            input,
            output,
            cache,
            reset,
            percent,
        });
    }
}

fn parse_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn resolve_window(events: &[Event], now: i64) -> Option<(i64, i64, bool)> {
    if events.is_empty() {
        return None;
    }

    let max_reset = events.iter().filter_map(|e| e.reset).max();
    let (mut start, mut end) = if let Some(reset_sec) = max_reset {
        let end = reset_sec.saturating_mul(1000);
        (end - DAY_MS, end)
    } else {
        let mut times: Vec<i64> = events.iter().map(|e| e.ts).collect();
        times.sort_unstable();
        let mut start = times[0];
        for ts in times {
            if ts >= start + DAY_MS {
                start = ts;
            }
        }
        (start, start + DAY_MS)
    };

    while now >= end
        && let Some(first_after) = events.iter().map(|e| e.ts).filter(|ts| *ts >= end).min()
    {
        start = first_after;
        end = first_after + DAY_MS;
    }

    Some((start, end, now < end))
}

#[derive(Default)]
struct Usage {
    total: u64,
    input: u64,
    output: u64,
    cache: u64,
    calls: u64,
}

struct Report {
    start: i64,
    end: i64,
    active: bool,
    used: Usage,
    provider_percent: Option<u64>,
    remaining: u64,
    percent: f64,
}

fn sum_events(events: &[Event], start: i64, end: i64) -> Usage {
    let mut u = Usage::default();
    for e in events.iter().filter(|e| e.ts >= start && e.ts < end) {
        u.total += e.total;
        u.input += e.input;
        u.output += e.output;
        u.cache += e.cache;
        u.calls += 1;
    }
    u
}

/// 缓存命中率: cache_read / input, 无输入时返回 None
fn cache_hit(u: &Usage) -> Option<f64> {
    if u.input == 0 {
        return None;
    }
    Some(u.cache as f64 / u.input as f64 * 100.0)
}

fn detail_text(u: &Usage) -> String {
    let cache = match cache_hit(u) {
        Some(p) => format!("缓存 {}/{p:.1}%", fmt_tokens(u.cache)),
        None => format!("缓存 {}", fmt_tokens(u.cache)),
    };
    format!(
        "{} 次 · 输入 {}({}) · 输出 {}",
        u.calls,
        fmt_tokens(u.input),
        cache,
        fmt_tokens(u.output)
    )
}

fn latest_percent(events: &[Event], start: i64, end: i64) -> Option<u64> {
    events
        .iter()
        .filter(|e| e.ts >= start && e.ts < end)
        .filter_map(|e| e.percent.map(|p| (e.ts, p)))
        .max_by_key(|(ts, _)| *ts)
        .map(|(_, p)| p)
}

fn print_human(args: &Args, r: &Report) {
    let mut s = String::new();
    let title = format!("  {} · 每日 {}", args.model, fmt_limit(args.limit));
    let _ = writeln!(s, "{}", paint(title_style(), &title));
    let _ = writeln!(
        s,
        "{}",
        paint(muted_style(), &format!("  {}", "─".repeat(PANEL_WIDTH - 2)))
    );

    if r.active {
        let left = r.end.saturating_sub(now_ms());
        let _ = writeln!(
            s,
            "{}",
            row(
                "剩余",
                &fmt_tokens(r.remaining),
                "",
                usage_style(r.percent),
                muted_style(),
                PANEL_WIDTH
            )
        );
        let _ = writeln!(s, "{}", bar(r.percent, 40, PANEL_WIDTH));
        let _ = writeln!(
            s,
            "{}",
            row(
                "已用",
                &format!("{} / {}", fmt_tokens(r.used.total), fmt_tokens(args.limit)),
                &r.provider_percent
                    .map(|p| format!("官方 {}%", p))
                    .unwrap_or_default(),
                value_style(),
                muted_style(),
                PANEL_WIDTH
            )
        );
        let time_style = if left < 2 * 3_600_000 {
            warn_style()
        } else {
            muted_style()
        };
        let _ = writeln!(
            s,
            "{}",
            row(
                "窗口",
                &format!("{} → {}", fmt_time_short(r.start), fmt_time_short(r.end)),
                &format!("剩 {}", fmt_duration(left)),
                value_style(),
                time_style,
                PANEL_WIDTH
            )
        );
        let _ = writeln!(
            s,
            "{}",
            row(
                "明细",
                &detail_text(&r.used),
                "",
                value_style(),
                muted_style(),
                PANEL_WIDTH
            )
        );
    } else {
        let _ = writeln!(
            s,
            "{}",
            row(
                "窗口",
                &format!("{} → {}", fmt_time_short(r.start), fmt_time_short(r.end)),
                "已结束",
                value_style(),
                warn_style(),
                PANEL_WIDTH
            )
        );
        let _ = writeln!(
            s,
            "{}",
            row(
                "已用",
                &format!("{} / {}", fmt_tokens(r.used.total), fmt_tokens(args.limit)),
                &format!("{:.2}%", r.percent),
                value_style(),
                usage_style(r.percent),
                PANEL_WIDTH
            )
        );
        let _ = writeln!(
            s,
            "{}",
            row(
                "明细",
                &detail_text(&r.used),
                "",
                value_style(),
                muted_style(),
                PANEL_WIDTH
            )
        );
        if let Some(p) = r.provider_percent {
            let _ = writeln!(
                s,
                "{}",
                row(
                    "官方",
                    &format!("{}%", p),
                    "",
                    muted_style(),
                    muted_style(),
                    PANEL_WIDTH
                )
            );
        }
        let _ = writeln!(s);
        let _ = writeln!(
            s,
            "{}",
            paint(
                muted_style(),
                &format!(
                    "  下次调用后开始新的 24h 窗口，当前可用 {}",
                    fmt_tokens(args.limit)
                )
            )
        );
    }

    let mut out = anstream::stdout();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

fn row(
    label: &str,
    value: &str,
    right: &str,
    value_style: Style,
    right_style: Style,
    width: usize,
) -> String {
    let label_part = format!("  {label}  ");
    let left = format!(
        "{}{}",
        paint(muted_style(), &label_part),
        paint(value_style, value)
    );
    if right.is_empty() {
        return left;
    }
    let pad = width
        .saturating_sub(label_part.width() + value.width() + right.width())
        .max(1);
    format!("{left}{}{}", " ".repeat(pad), paint(right_style, right))
}

fn bar(percent: f64, width: usize, panel_width: usize) -> String {
    let ratio = (percent / 100.0).clamp(0.0, 1.0);
    let mut filled = ((ratio * width as f64).round() as usize).min(width);
    if percent > 0.0 && filled == 0 {
        filled = 1;
    }
    let mut s = String::from("  ");
    if filled > 0 {
        s.push_str(&paint(usage_style(percent), &"█".repeat(filled)));
    }
    if filled < width {
        s.push_str(&paint(muted_style(), &"░".repeat(width - filled)));
    }
    let pct = format!("{:.2}%", percent);
    let pad = panel_width.saturating_sub(2 + width + pct.width()).max(1);
    s.push_str(&" ".repeat(pad));
    s.push_str(&paint(usage_style(percent), &pct));
    s
}

fn paint(style: Style, text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("{}{}{}", style.render(), text, style.render_reset())
    }
}

fn title_style() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Cyan.into()))
}

fn value_style() -> Style {
    Style::new().bold()
}

fn muted_style() -> Style {
    Style::new().fg_color(Some(AnsiColor::BrightBlack.into()))
}

fn good_style() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Green.into()))
}

fn warn_style() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Yellow.into()))
}

fn bad_style() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Red.into()))
}

fn usage_style(percent: f64) -> Style {
    if percent >= 90.0 {
        bad_style()
    } else if percent >= 70.0 {
        warn_style()
    } else {
        good_style()
    }
}

fn fmt_limit(limit: u64) -> String {
    if limit == DEFAULT_LIMIT {
        "2 亿".to_string()
    } else {
        fmt_tokens(limit)
    }
}

fn fmt_time_short(ms: i64) -> String {
    format_local(ms, "%m-%d %H:%M")
}

fn print_json(args: &Args, r: &Report) {
    let out = json!({
        "model": args.model,
        "window_start_ms": r.start,
        "window_end_ms": r.end,
        "window_start": fmt_time(r.start),
        "window_end": fmt_time(r.end),
        "active": r.active,
        "used_total": r.used.total,
        "used_input": r.used.input,
        "used_output": r.used.output,
        "cache_read": r.used.cache,
        "cache_hit_percent": cache_hit(&r.used).map(|p| (p * 10.0).round() / 10.0),
        "fresh_input": r.used.input.saturating_sub(r.used.cache),
        "calls": r.used.calls,
        "limit": args.limit,
        "remaining": r.remaining,
        "percent": (r.percent * 100.0).round() / 100.0,
        "provider_percent": r.provider_percent,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into())
    );
}

fn fmt_time(ms: i64) -> String {
    format_local(ms, "%Y-%m-%d %H:%M")
}

fn format_local(ms: i64, format: &str) -> String {
    Timestamp::from_millisecond(ms)
        .map(|ts| {
            ts.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime(format)
                .to_string()
        })
        .unwrap_or_else(|_| ms.to_string())
}

fn fmt_duration(ms: i64) -> String {
    if ms <= 0 {
        return "0m".to_string();
    }
    let sec = ms / 1000;
    let h = sec / 3600;
    let m = (sec % 3600) / 60;
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        "<1m".to_string()
    }
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn print_help() {
    println!(
        "ds-200m — 查询 DeepSeek 每日 2 亿 token 配额

用法:
  ds-200m [选项]

选项:
  --model <前缀>   模型前缀，默认 {DEFAULT_MODEL}
  --limit <数量>   每日上限，默认 200M（支持 200m / 2b / 200_000_000）
  --json           输出 JSON
  --home <路径>    CodeBuddy 数据目录，默认 ~/.codebuddy
  -h, --help       显示帮助

数据来源:
  ~/.codebuddy/projects/**/*.jsonl 中每条模型响应的 providerData.usage，
  窗口边界取 providerData.rawUsage.quota.reset_at（首次调用 + 24h）。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limits() {
        assert_eq!(parse_limit("200m"), Some(200_000_000));
        assert_eq!(parse_limit("2b"), Some(2_000_000_000));
        assert_eq!(parse_limit("150_000_000"), Some(150_000_000));
        assert_eq!(parse_limit("nope"), None);
    }

    #[test]
    fn formats_tokens() {
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1_500), "1.5k");
        assert_eq!(fmt_tokens(2_310_000), "2.31M");
        assert_eq!(fmt_tokens(200_000_000), "200.00M");
    }

    #[test]
    fn detail_shows_cache_hit() {
        let u = Usage {
            total: 197_280_000,
            input: 196_780_000,
            output: 496_400,
            cache: 194_150_000,
            calls: 563,
        };
        assert_eq!(
            detail_text(&u),
            "563 次 · 输入 196.78M(缓存 194.15M/98.7%) · 输出 496.4k"
        );
        assert_eq!(cache_hit(&Usage::default()), None);
        assert_eq!(
            detail_text(&Usage::default()),
            "0 次 · 输入 0(缓存 0) · 输出 0"
        );
    }
}
