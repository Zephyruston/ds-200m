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
const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
const DEFAULT_LIMIT: u64 = 200_000_000;
const DS_MODEL: &str = "deepseek-v4.1-flash";
const KIMI_MODEL: &str = "kimi-k3.1-pro";
const KIMI_LIMIT: u64 = 5_000_000;
const DEFAULT_MODELS: &[&str] = &[DS_MODEL, "hy4.1-flash-free"];
const PANEL_WIDTH: usize = 64;

/// 内置规则集：每个模型有独立的窗口长度和窗口内 token 额度。
/// 上限为 None 表示官方额度不固定/未公开，只能按官方百分比显示。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelSpec {
    name: String,
    window_ms: i64,
    limit: Option<u64>,
}

fn builtin_models() -> Vec<ModelSpec> {
    vec![
        ModelSpec {
            name: DS_MODEL.to_string(),
            window_ms: DAY_MS,
            limit: Some(DEFAULT_LIMIT),
        },
        ModelSpec {
            name: "hy4.1-flash-free".to_string(),
            window_ms: DAY_MS,
            limit: None,
        },
        ModelSpec {
            name: KIMI_MODEL.to_string(),
            window_ms: 5 * HOUR_MS,
            limit: Some(KIMI_LIMIT),
        },
    ]
}

struct Args {
    models: Vec<ModelSpec>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PercentSource {
    /// 本地 token 累计 / 已知上限
    Local,
    /// provider 返回的官方整数百分比
    Official,
}

struct ModelReport {
    name: String,
    limit: Option<u64>,
    window_ms: i64,
    start: i64,
    end: i64,
    active: bool,
    used: Usage,
    provider_percent: Option<u64>,
    remaining: Option<u64>,
    percent: Option<f64>,
    percent_source: PercentSource,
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
    if let Some(spec) = args.models.iter().find(|m| m.limit == Some(0)) {
        return Err(format!("{} 的上限必须大于 0", spec.name));
    }

    let projects = args.home.join("projects");
    if !projects.is_dir() {
        return Err(format!("找不到 CodeBuddy 会话目录: {}", projects.display()));
    }

    let now = now_ms();
    let mut files = Vec::new();
    collect_jsonl(&projects, &mut files);
    if files.is_empty() {
        return Err(format!("{} 下没有会话记录", projects.display()));
    }

    let mut events: Vec<Vec<Event>> = args.models.iter().map(|_| Vec::new()).collect();
    let mut seen = HashSet::new();
    for path in &files {
        scan_file(path, &args.models, &mut events, &mut seen);
    }

    let reports: Vec<Option<ModelReport>> = args
        .models
        .iter()
        .zip(events.iter())
        .map(|(spec, evs)| build_report(spec, evs, now))
        .collect();

    if args.json {
        print_json(&args, &reports);
    } else {
        print_human(&args, &reports);
    }
    Ok(())
}

fn parse_args() -> Result<Args, String> {
    let mut requested: Vec<String> = Vec::new();
    let mut named_limits: Vec<(String, u64)> = Vec::new();
    let mut plain_limit: Option<u64> = None;
    let mut json = false;
    let mut home = default_home();
    let mut help = false;
    let mut rules_path: Option<PathBuf> = None;

    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => help = true,
            "--json" => json = true,
            "--model" => {
                let raw = it.next().ok_or("--model 需要一个值")?;
                push_model_prefixes(&mut requested, &raw);
            }
            "--limit" => {
                let raw = it.next().ok_or("--limit 需要一个值")?;
                apply_limit_arg(&raw, &mut plain_limit, &mut named_limits)?;
            }
            "--home" => {
                home = PathBuf::from(it.next().ok_or("--home 需要一个值")?);
            }
            "--rules" => {
                rules_path = Some(PathBuf::from(it.next().ok_or("--rules 需要一个值")?));
            }
            other if other.starts_with("--model=") => {
                push_model_prefixes(&mut requested, &other["--model=".len()..]);
            }
            other if other.starts_with("--limit=") => {
                apply_limit_arg(
                    &other["--limit=".len()..],
                    &mut plain_limit,
                    &mut named_limits,
                )?;
            }
            other if other.starts_with("--home=") => {
                home = PathBuf::from(&other["--home=".len()..]);
            }
            other if other.starts_with("--rules=") => {
                rules_path = Some(PathBuf::from(&other["--rules=".len()..]));
            }
            "status" => {}
            other => return Err(format!("未知参数: {other}（用 --help 查看用法）")),
        }
    }

    if help {
        return Ok(Args {
            models: Vec::new(),
            json,
            home,
            help,
        });
    }

    let rules = load_rules(rules_path.as_deref())?;
    let models = resolve_models(&requested, plain_limit, &named_limits, &rules)?;
    Ok(Args {
        models,
        json,
        home,
        help,
    })
}

fn push_model_prefixes(out: &mut Vec<String>, raw: &str) {
    for part in raw.split(',') {
        let part = part.trim();
        if !part.is_empty() {
            out.push(part.to_string());
        }
    }
}

fn default_rules_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(dir).join("ds-200m").join("rules.toml")
    } else if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home)
            .join(".config")
            .join("ds-200m")
            .join("rules.toml")
    } else {
        PathBuf::from("rules.toml")
    }
}

/// 内置规则 + 可选 rules.toml。文件按模型名覆盖窗口/额度，未知模型会追加。
fn load_rules(explicit: Option<&Path>) -> Result<Vec<ModelSpec>, String> {
    let mut rules = builtin_models();
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => {
            let path = default_rules_path();
            path.is_file().then_some(path)
        }
    };
    let Some(path) = path else {
        return Ok(rules);
    };
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取规则集 {} 失败: {e}", path.display()))?;
    apply_rules_toml(&mut rules, &text)
        .map_err(|e| format!("解析规则集 {} 失败: {e}", path.display()))?;
    Ok(rules)
}

fn apply_rules_toml(rules: &mut Vec<ModelSpec>, text: &str) -> Result<(), String> {
    let doc: toml::Value = toml::from_str(text).map_err(|e: toml::de::Error| e.to_string())?;
    let Some(models) = doc.get("models") else {
        return Ok(());
    };
    let entries = models.as_array().ok_or("models 必须是数组")?;
    for (i, entry) in entries.iter().enumerate() {
        let table = entry
            .as_table()
            .ok_or_else(|| format!("models[{i}] 必须是表"))?;
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| format!("models[{i}] 缺少 name"))?;
        let window = table
            .get("window")
            .map(|v| {
                let raw = v
                    .as_str()
                    .ok_or("窗口长度应为字符串，如 \"24h\" / \"5h\"")?;
                parse_duration_ms(raw).ok_or_else(|| format!("无法解析窗口长度: {raw}"))
            })
            .transpose()
            .map_err(|e| format!("models[{i}].window: {e}"))?;
        let limit = table
            .get("limit")
            .map(parse_limit_value)
            .transpose()
            .map_err(|e| format!("models[{i}].limit: {e}"))?;

        if let Some(rule) = rules.iter_mut().find(|r| r.name.eq_ignore_ascii_case(name)) {
            if let Some(window) = window {
                rule.window_ms = window;
            }
            if let Some(limit) = limit {
                rule.limit = limit;
            }
        } else {
            rules.push(ModelSpec {
                name: name.to_string(),
                window_ms: window.unwrap_or(DAY_MS),
                limit: limit.unwrap_or(None),
            });
        }
    }
    Ok(())
}

/// 字符串形式支持 "200m" / "2b" / "unknown"；整数按 token 数处理。
fn parse_limit_value(v: &toml::Value) -> Result<Option<u64>, String> {
    match v {
        toml::Value::Integer(n) if *n >= 0 => Ok(Some(*n as u64)),
        toml::Value::String(s)
            if s.eq_ignore_ascii_case("unknown") || s.eq_ignore_ascii_case("none") =>
        {
            Ok(None)
        }
        toml::Value::String(s) => parse_limit(s)
            .map(Some)
            .ok_or_else(|| format!("无法解析额度: {s}")),
        _ => Err("额度应为整数或字符串（如 \"200m\" / \"unknown\"）".to_string()),
    }
}

fn parse_duration_ms(raw: &str) -> Option<i64> {
    let s = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(v) = s.strip_suffix('d') {
        (v, DAY_MS as f64)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, HOUR_MS as f64)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, MINUTE_MS as f64)
    } else {
        let v = s.strip_suffix('s')?;
        (v, 1_000f64)
    };
    let n = num.parse::<f64>().ok()?;
    if n.is_finite() && n > 0.0 {
        Some((n * mult) as i64)
    } else {
        None
    }
}

/// 支持 --limit 200m 和 --limit <模型>=10m 两种写法。
fn apply_limit_arg(
    raw: &str,
    plain: &mut Option<u64>,
    named: &mut Vec<(String, u64)>,
) -> Result<(), String> {
    if let Some((name, value)) = raw.split_once('=') {
        let name = name.trim();
        if name.is_empty() {
            return Err(format!("无法解析 --limit: {raw}"));
        }
        let n = parse_limit(value).ok_or_else(|| format!("无法解析 --limit: {raw}"))?;
        named.push((name.to_string(), n));
    } else {
        *plain = Some(parse_limit(raw).ok_or_else(|| format!("无法解析 --limit: {raw}"))?);
    }
    Ok(())
}

fn resolve_models(
    requested: &[String],
    plain_limit: Option<u64>,
    named: &[(String, u64)],
    rules: &[ModelSpec],
) -> Result<Vec<ModelSpec>, String> {
    let mut models: Vec<ModelSpec> = if requested.is_empty() {
        rules
            .iter()
            .filter(|r| {
                DEFAULT_MODELS
                    .iter()
                    .any(|name| r.name.eq_ignore_ascii_case(name))
            })
            .cloned()
            .collect()
    } else {
        requested
            .iter()
            .map(|prefix| resolve_model(prefix, rules))
            .collect()
    };

    let mut seen = HashSet::new();
    models.retain(|m| seen.insert(m.name.to_ascii_lowercase()));
    if models.is_empty() {
        return Err("--model 至少要指定一个模型".to_string());
    }

    for (name, limit) in named {
        let mut matched = false;
        let wanted = name.to_ascii_lowercase();
        for m in &mut models {
            if m.name.to_ascii_lowercase().starts_with(&wanted) {
                m.limit = Some(*limit);
                matched = true;
            }
        }
        if !matched {
            return Err(format!("--limit 指定的模型不在监控列表中: {name}"));
        }
    }

    if let Some(limit) = plain_limit {
        if requested.is_empty() {
            // 兼容旧用法：不带 --model 时只作用于 deepseek。
            if let Some(m) = models.iter_mut().find(|m| m.name == DS_MODEL) {
                m.limit = Some(limit);
            }
        } else if models.len() == 1 {
            models[0].limit = Some(limit);
        } else {
            return Err("同时监控多个模型时，请用 --limit <模型>=<数量> 指定上限".to_string());
        }
    }

    Ok(models)
}

fn resolve_model(prefix: &str, rules: &[ModelSpec]) -> ModelSpec {
    let wanted = prefix.to_ascii_lowercase();
    match rules
        .iter()
        .find(|r| r.name.to_ascii_lowercase().starts_with(&wanted))
    {
        Some(rule) => rule.clone(),
        None => ModelSpec {
            name: prefix.to_string(),
            window_ms: DAY_MS,
            limit: None,
        },
    }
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
        return s.replace('_', "").parse::<u64>().ok();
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

/// 保留全部会话历史：旧文件可能包含当前窗口起点或上一次窗口的 reset_at，
/// 按文件修改时间截断会把窗口起点误判为当前窗口的首次调用。
fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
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
            collect_jsonl(&path, out);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn scan_file(
    path: &Path,
    models: &[ModelSpec],
    events: &mut [Vec<Event>],
    seen: &mut HashSet<String>,
) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let wanted: Vec<String> = models.iter().map(|m| m.name.to_ascii_lowercase()).collect();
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
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(idx) = wanted.iter().position(|p| record_model.starts_with(p)) else {
            continue;
        };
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
            format!("{idx}:{session}:{message_id}")
        } else if !record_id.is_empty() {
            format!("{idx}:{session}:{record_id}")
        } else {
            format!("{idx}:{session}:{ts}:{total}")
        };
        if !seen.insert(key) {
            continue;
        }

        events[idx].push(Event {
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

/// 每个模型独立解析窗口：优先用该模型最新的 reset_at，
/// 没有则用“首次调用 + 规则窗口”，并向前推进已经过期的窗口。
fn resolve_window(events: &[Event], now: i64, window_ms: i64) -> Option<(i64, i64, bool)> {
    if events.is_empty() {
        return None;
    }

    let max_reset = events.iter().filter_map(|e| e.reset).max();
    let (mut start, mut end) = if let Some(reset_sec) = max_reset {
        let end = reset_sec.saturating_mul(1000);
        (end.saturating_sub(window_ms), end)
    } else {
        let mut times: Vec<i64> = events.iter().map(|e| e.ts).collect();
        times.sort_unstable();
        let mut start = times[0];
        for ts in times {
            if ts >= start.saturating_add(window_ms) {
                start = ts;
            }
        }
        (start, start.saturating_add(window_ms))
    };

    while now >= end
        && let Some(first_after) = events.iter().map(|e| e.ts).filter(|ts| *ts >= end).min()
    {
        start = first_after;
        end = first_after.saturating_add(window_ms);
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

fn build_report(spec: &ModelSpec, events: &[Event], now: i64) -> Option<ModelReport> {
    let (start, end, active) = resolve_window(events, now, spec.window_ms)?;
    let used = sum_events(events, start, end);
    let provider_percent = latest_percent(events, start, end);

    let (percent, remaining, percent_source) = match spec.limit {
        Some(limit) => {
            let percent = used.total as f64 / limit as f64 * 100.0;
            let remaining = if active {
                limit.saturating_sub(used.total)
            } else {
                limit
            };
            (Some(percent), Some(remaining), PercentSource::Local)
        }
        None => (
            provider_percent.map(|p| p as f64),
            None,
            PercentSource::Official,
        ),
    };

    Some(ModelReport {
        name: spec.name.clone(),
        limit: spec.limit,
        window_ms: spec.window_ms,
        start,
        end,
        active,
        used,
        provider_percent,
        remaining,
        percent,
        percent_source,
    })
}

fn print_human(args: &Args, reports: &[Option<ModelReport>]) {
    let mut s = String::new();
    let multi = args.models.len() > 1;

    if multi {
        let title = format!("  ds-200m · {} 个模型", args.models.len());
        let _ = writeln!(s, "{}", paint(title_style(), &title));
        let _ = writeln!(
            s,
            "{}",
            paint(muted_style(), &format!("  {}", "═".repeat(PANEL_WIDTH - 2)))
        );
    }

    for (i, report) in reports.iter().enumerate() {
        let spec = &args.models[i];
        let Some(r) = report else {
            if multi {
                let _ = writeln!(s);
                let _ = writeln!(
                    s,
                    "{}",
                    paint(muted_style(), &format!("  {} · 没有用量记录", spec.name))
                );
            } else {
                let _ = writeln!(s, "没有找到 {} 的用量记录。", spec.name);
            }
            continue;
        };

        if multi {
            let _ = writeln!(s);
        }
        let header = format!("  {} · {}", r.name, limit_label(spec));
        let _ = writeln!(s, "{}", paint(title_style(), &header));
        let _ = writeln!(
            s,
            "{}",
            paint(muted_style(), &format!("  {}", "─".repeat(PANEL_WIDTH - 2)))
        );

        match r.limit {
            Some(limit) => render_known(&mut s, r, limit),
            None => render_unknown(&mut s, r),
        }
    }

    let mut out = anstream::stdout();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

fn limit_label(spec: &ModelSpec) -> String {
    let window = window_label(spec.window_ms);
    match spec.limit {
        Some(limit) => format!("{window} {}", fmt_limit(limit)),
        None => format!("{window}额度未知"),
    }
}

fn window_label(ms: i64) -> String {
    if ms == DAY_MS {
        "每日".to_string()
    } else {
        format!("每 {}", fmt_window(ms))
    }
}

fn fmt_window(ms: i64) -> String {
    if ms % HOUR_MS == 0 {
        format!("{}h", ms / HOUR_MS)
    } else if ms % MINUTE_MS == 0 {
        format!("{}m", ms / MINUTE_MS)
    } else {
        format!("{}s", ms / 1000)
    }
}

fn render_known(s: &mut String, r: &ModelReport, limit: u64) {
    if r.active {
        let left = r.end.saturating_sub(now_ms());
        let percent = r.percent.unwrap_or(0.0);
        let _ = writeln!(
            s,
            "{}",
            row(
                "剩余",
                &fmt_tokens(r.remaining.unwrap_or(limit)),
                "",
                usage_style(percent),
                muted_style(),
                PANEL_WIDTH
            )
        );
        let _ = writeln!(
            s,
            "{}",
            bar(r.percent, 40, PANEL_WIDTH, &format!("{percent:.2}%"))
        );
        let _ = writeln!(
            s,
            "{}",
            row(
                "已用",
                &format!("{} / {}", fmt_tokens(r.used.total), fmt_tokens(limit)),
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
                &format!("{} / {}", fmt_tokens(r.used.total), fmt_tokens(limit)),
                &format!("{:.2}%", r.percent.unwrap_or(0.0)),
                value_style(),
                usage_style(r.percent.unwrap_or(0.0)),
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
                    "  下次调用后开始新的 {} 窗口，当前可用 {}",
                    fmt_window(r.window_ms),
                    fmt_tokens(limit)
                )
            )
        );
    }
}

fn render_unknown(s: &mut String, r: &ModelReport) {
    let official = match r.provider_percent {
        Some(p) => format!("官方 {p}%"),
        None => "官方计数不可用".to_string(),
    };

    let _ = writeln!(
        s,
        "{}",
        row(
            "本地",
            &fmt_tokens(r.used.total),
            "",
            value_style(),
            muted_style(),
            PANEL_WIDTH
        )
    );
    let _ = writeln!(s, "{}", bar(r.percent, 40, PANEL_WIDTH, &official));

    if r.active {
        let left = r.end.saturating_sub(now_ms());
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
    }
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
    if !r.active {
        let _ = writeln!(s);
        let _ = writeln!(
            s,
            "{}",
            paint(
                muted_style(),
                &format!(
                    "  下次调用后开始新的 {} 窗口，额度以官方客户端为准",
                    fmt_window(r.window_ms)
                )
            )
        );
    }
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

fn bar(percent: Option<f64>, width: usize, panel_width: usize, suffix: &str) -> String {
    let p = percent.unwrap_or(0.0);
    let ratio = (p / 100.0).clamp(0.0, 1.0);
    let mut filled = ((ratio * width as f64).round() as usize).min(width);
    if p > 0.0 && filled == 0 {
        filled = 1;
    }
    let style = if percent.is_some() {
        usage_style(p)
    } else {
        muted_style()
    };
    let mut s = String::from("  ");
    if filled > 0 {
        s.push_str(&paint(style, &"█".repeat(filled)));
    }
    if filled < width {
        s.push_str(&paint(muted_style(), &"░".repeat(width - filled)));
    }
    let pad = panel_width
        .saturating_sub(2 + width + suffix.width())
        .max(1);
    s.push_str(&" ".repeat(pad));
    s.push_str(&paint(style, suffix));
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

fn print_json(args: &Args, reports: &[Option<ModelReport>]) {
    let models: Vec<Value> = reports
        .iter()
        .enumerate()
        .map(|(i, report)| report_json(&args.models[i], report))
        .collect();
    let out = json!({ "models": models });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into())
    );
}

fn report_json(spec: &ModelSpec, report: &Option<ModelReport>) -> Value {
    let Some(r) = report else {
        return json!({
            "model": spec.name,
            "found": false,
            "window_ms": spec.window_ms,
            "limit": spec.limit,
            "limit_known": spec.limit.is_some(),
        });
    };
    json!({
        "model": r.name,
        "found": true,
        "window_ms": r.window_ms,
        "limit": r.limit,
        "limit_known": r.limit.is_some(),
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
        "remaining": r.remaining,
        "percent": r.percent.map(|p| (p * 100.0).round() / 100.0),
        "percent_source": match r.percent_source {
            PercentSource::Local => "local",
            PercentSource::Official => "official",
        },
        "provider_percent": r.provider_percent,
    })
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
        "ds-200m — 查询各模型的配额窗口（默认看 deepseek、hy4 和 kimi）

用法:
  ds-200m [选项]

默认规则（默认只显示 deepseek 和 hy4）:
  {DS_MODEL}  24h 窗口 / 200M token（本地累计）
  hy4.1-flash-free    24h 窗口 / 额度未知（用官方百分比）
  {KIMI_MODEL}       5h 窗口 / 5M token（用 --model kimi 查看）

选项:
  --model <前缀>          只监控指定模型，可重复或用逗号分隔
  --limit <数量>          覆盖上限（单模型；不带 --model 时作用于 deepseek）
  --limit <模型>=<数量>   给指定模型设上限，如 --limit hy4.1-flash-free=10m
  --rules <路径>          规则集 TOML；默认 ~/.config/ds-200m/rules.toml（存在时）
  --json                  输出 JSON（models 数组）
  --home <路径>           CodeBuddy 数据目录，默认 ~/.codebuddy
  -h, --help              显示帮助

规则集示例:
  [[models]]
  name = \"kimi-k3.1-pro\"
  window = \"5h\"
  limit = \"5m\"          # 省略表示沿用内置；\"unknown\" 表示额度未知

数据来源:
  ~/.codebuddy/projects/**/*.jsonl 中每条模型响应的 providerData.usage，
  窗口边界取 providerData.rawUsage.quota.reset_at（该模型首次调用 + 规则窗口）。
  deepseek 以本地 token 累计为准（官方 1% ≈ 2M，即 200M/24h）；
  hy4 每日免费额度不固定且未公布（实测 11 月约 80M、12 月约 33M），
  同一窗口内 percent 与本地累计 token 大致线性，以官方百分比为准。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: i64, total: u64, reset: Option<i64>) -> Event {
        Event {
            ts,
            total,
            input: total,
            output: 0,
            cache: 0,
            reset,
            percent: None,
        }
    }

    #[test]
    fn parses_limits() {
        assert_eq!(parse_limit("200m"), Some(200_000_000));
        assert_eq!(parse_limit("2b"), Some(2_000_000_000));
        assert_eq!(parse_limit("150_000_000"), Some(150_000_000));
        assert_eq!(parse_limit("1024"), Some(1024));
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

    #[test]
    fn parses_named_and_plain_limits() {
        let mut plain = None;
        let mut named = Vec::new();
        apply_limit_arg("hy4.1-flash-free=10m", &mut plain, &mut named).unwrap();
        assert_eq!(plain, None);
        assert_eq!(named, vec![("hy4.1-flash-free".to_string(), 10_000_000)]);
        apply_limit_arg("150m", &mut plain, &mut named).unwrap();
        assert_eq!(plain, Some(150_000_000));
        assert!(apply_limit_arg("=10m", &mut plain, &mut named).is_err());
        assert!(apply_limit_arg("x=nope", &mut plain, &mut named).is_err());
    }

    #[test]
    fn resolves_model_prefixes_and_defaults() {
        let rules = builtin_models();
        let models = resolve_models(&["hy4".to_string()], None, &[], &rules).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "hy4.1-flash-free");
        assert_eq!(models[0].limit, None);
        assert_eq!(models[0].window_ms, DAY_MS);

        let models = resolve_models(&[], None, &[], &rules).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, DS_MODEL);
        assert_eq!(models[0].limit, Some(DEFAULT_LIMIT));
        assert_eq!(models[1].name, "hy4.1-flash-free");

        let models = resolve_models(&["kimi".to_string()], None, &[], &rules).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, KIMI_MODEL);
        assert_eq!(models[0].window_ms, 5 * HOUR_MS);
        assert_eq!(models[0].limit, Some(KIMI_LIMIT));
    }

    #[test]
    fn parses_window_durations() {
        assert_eq!(parse_duration_ms("24h"), Some(DAY_MS));
        assert_eq!(parse_duration_ms("5h"), Some(5 * HOUR_MS));
        assert_eq!(parse_duration_ms("90m"), Some(90 * MINUTE_MS));
        assert_eq!(parse_duration_ms("1d"), Some(DAY_MS));
        assert_eq!(parse_duration_ms("0h"), None);
        assert_eq!(parse_duration_ms("nope"), None);
    }

    #[test]
    fn rules_toml_overrides_and_extends() {
        let mut rules = builtin_models();
        apply_rules_toml(
            &mut rules,
            r#"
[[models]]
name = "kimi-k3.1-pro"
window = "4h"
limit = "unknown"

[[models]]
name = "glm-5.4"
window = "90m"
limit = "12m"
"#,
        )
        .unwrap();

        let kimi = rules.iter().find(|r| r.name == KIMI_MODEL).unwrap();
        assert_eq!(kimi.window_ms, 4 * HOUR_MS);
        assert_eq!(kimi.limit, None);

        let glm = rules.iter().find(|r| r.name == "glm-5.4").unwrap();
        assert_eq!(glm.window_ms, 90 * MINUTE_MS);
        assert_eq!(glm.limit, Some(12_000_000));
    }

    #[test]
    fn parses_limit_values() {
        assert_eq!(
            parse_limit_value(&toml::Value::Integer(1024)),
            Ok(Some(1024))
        );
        assert_eq!(
            parse_limit_value(&toml::Value::String("5m".to_string())),
            Ok(Some(5_000_000))
        );
        assert_eq!(
            parse_limit_value(&toml::Value::String("unknown".to_string())),
            Ok(None)
        );
        assert!(parse_limit_value(&toml::Value::String("nope".to_string())).is_err());
    }

    #[test]
    fn window_starts_at_first_call_and_is_per_model() {
        let reset = 1_800_000_000i64;
        let end = reset * 1000;
        let events = vec![event(end - 3_600_000, 10, Some(reset))];
        let (start, window_end, active) = resolve_window(&events, end - 1000, DAY_MS).unwrap();
        assert_eq!(start, end - DAY_MS);
        assert_eq!(window_end, end);
        assert!(active);
    }

    #[test]
    fn falls_back_to_first_event_window() {
        let ts = 1_800_000_000_000i64;
        let events = vec![event(ts, 1, None), event(ts + 1000, 1, None)];
        let (start, end, active) = resolve_window(&events, ts + 2000, DAY_MS).unwrap();
        assert_eq!(start, ts);
        assert_eq!(end, ts + DAY_MS);
        assert!(active);
    }

    #[test]
    fn five_hour_window_rolls_forward() {
        let ts = 1_800_000_000_000i64;
        let events = vec![event(ts, 1, None)];
        let (start, end, active) = resolve_window(&events, ts + 4 * HOUR_MS, 5 * HOUR_MS).unwrap();
        assert_eq!(start, ts);
        assert_eq!(end, ts + 5 * HOUR_MS);
        assert!(active);

        let (start, end, active) = resolve_window(&events, ts + 5 * HOUR_MS, 5 * HOUR_MS).unwrap();
        assert_eq!(start, ts);
        assert_eq!(end, ts + 5 * HOUR_MS);
        assert!(!active);
    }

    #[test]
    fn collects_old_jsonl_needed_to_resolve_window() {
        let dir = env::temp_dir().join(format!("ds-200m-collect-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.jsonl");
        fs::write(&path, "").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();

        let mut files = Vec::new();
        collect_jsonl(&dir, &mut files);

        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(files, vec![path]);
    }

    #[test]
    fn unknown_limit_uses_official_percent() {
        let now = 1_800_000_000_000i64;
        let reset_sec = (now + 3_600_000) / 1000;
        let mut e = event(now - 1000, 500, Some(reset_sec));
        e.percent = Some(7);

        let spec = ModelSpec {
            name: "hy4.1-flash-free".to_string(),
            window_ms: DAY_MS,
            limit: None,
        };
        let report = build_report(&spec, &[e], now).unwrap();
        assert_eq!(report.percent, Some(7.0));
        assert_eq!(report.percent_source, PercentSource::Official);
        assert_eq!(report.remaining, None);
    }

    #[test]
    fn known_limit_uses_local_tokens() {
        let now = 1_800_000_000_000i64;
        let reset_sec = (now + 3_600_000) / 1000;
        let e = event(now - 1000, 500, Some(reset_sec));

        let spec = ModelSpec {
            name: DS_MODEL.to_string(),
            window_ms: DAY_MS,
            limit: Some(10_000),
        };
        let report = build_report(&spec, &[e], now).unwrap();
        assert_eq!(report.percent, Some(5.0));
        assert_eq!(report.percent_source, PercentSource::Local);
        assert_eq!(report.remaining, Some(9_500));
    }
}
